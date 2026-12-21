//! paddle-manga over three AOTInductor packages (vision once per crop, decoder prefill,
//! decoder step with the KV cache as inputs), the model loaded in the package precision
//! as 0.5.2 loaded it. Host side as bunko-vlm's ONNX recognizer: `smart_resize` + Pillow
//! bicubic, patchify, the constant chat prompt, M-RoPE positions, left padding, and a
//! batched greedy decode with a token cap per row.

use std::path::Path;
use std::sync::Mutex;

use bunko_vlm::Rgb;
use bunko_vlm::detok::Detokenizer;
use bunko_vlm::npy::Npy;
use bunko_vlm::paddle::{
    BATCH, DEFAULT_MAX_NEW_TOKENS, EOS, MROPE, PATCH, PREFIX, SIDE, SUFFIX, T_HD, V_HALF,
    smart_resize,
};
use bunko_vlm::pyfmt::py_strip;
use bunko_vlm::resample::{Filter, resize};
use tch::{Kind, Tensor};

use crate::TorchError;
use crate::aoti::{Aoti, Placement, TPrec, dev_f32, dev_i64, host_i64};
use crate::package::{PackageSet, Weights, split_decoder_out};

/// How often the GPU-resident decode loop polls whether every row is done.
const SYNC_STRIDE: usize = 4;

/// Exact lookup table for `(f32::from(v) / 255.0 - 0.5) / 0.5`.
const NORM_LUT: [f32; 256] = {
    let mut lut = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = (i as f32 / 255.0 - 0.5) / 0.5;
        i += 1;
    }
    lut
};

/// The host files of paddle-manga (the graphs come as a [`PackageSet`]).
pub struct PaddleFiles<'a> {
    /// The input embedding table, f32 (or f16), cast to the package precision on load
    /// (the published fp32 table cast like this is bit-identical to the model's own).
    /// Not needed when the packages' weights carry it (`bunko.alias.host.embed_tokens`).
    pub embeddings: Option<&'a Path>,
    pub tokenizer: &'a Path,
}

/// The vision graph's host inputs for one crop.
struct VisionPrep {
    n: usize,
    pixels: Vec<f32>,
    pos_idx: Vec<i64>,
    pos_w: Vec<f32>,
    cos: Vec<f32>,
    sin: Vec<f32>,
    merge: Vec<i64>,
    hb2: usize,
    wb2: usize,
}

pub struct TorchPaddle {
    vision: Aoti,
    prefill: Aoti,
    step: Aoti,
    io: u32,
    // The packages' shared weights (bound in place: kept alive with them). Declared
    // after the packages: dropping `Weights` frees their memory, once the packages are gone.
    _weights: Option<Weights>,
    dev: tch::Device,
    prec: TPrec,
    embed: Tensor,
    pre_e: Tensor,
    suf_e: Tensor,
    pad_row: Tensor,
    d_model: i64,
    detok: Detokenizer,
    text_inv: [f32; T_HD / 2],
    gpu_lock: Mutex<()>,
}

// SAFETY: as `TorchHayai`: tensors are read-only after load, device work is under
// `gpu_lock`.
unsafe impl Send for TorchPaddle {}
unsafe impl Sync for TorchPaddle {}

impl TorchPaddle {
    pub fn load(
        pkgs: PackageSet,
        files: &PaddleFiles<'_>,
        prec: TPrec,
        at: Placement,
    ) -> Result<Self, TorchError> {
        let dev = at.dev;
        if let Some(pr) = pkgs.metadata("bunko.prompt") {
            let v: serde_json::Value = serde_json::from_str(&pr)
                .map_err(|e| TorchError::Load(format!("bad bunko.prompt: {e}")))?;
            let ids = |k: &str| -> Vec<i64> {
                v[k].as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                    .unwrap_or_default()
            };
            if ids("prefix") != PREFIX || ids("suffix") != SUFFIX {
                return Err(TorchError::Load(format!(
                    "the package's prompt {pr} is not paddle-manga's"
                )));
            }
        }
        let PackageSet {
            vision,
            prefill,
            step,
            io,
            weights,
        } = pkgs;
        let embed = match weights.as_ref().and_then(|w| w.alias("host.embed_tokens")) {
            // Already the model's table in the model dtype, on the device.
            Some(t) => t.shallow_clone(),
            None => {
                let path = files.embeddings.ok_or_else(|| {
                    TorchError::Arg(
                        "paddle-manga needs `embeddings` (no table in the weights)".into(),
                    )
                })?;
                let e = Npy::load(path)?;
                let (vocab, d_model) = match e.shape[..] {
                    [a, b] => (a as i64, b as i64),
                    _ => return Err(TorchError::Load("paddle embeddings are not 2-D".into())),
                };
                // Cast on the host, then move: no f32 copy of the table on the device.
                let table = Tensor::from_slice(&e.into_f32_widened()?)
                    .view([vocab, d_model])
                    .to_kind(prec.kind());
                crate::copies::to_device(&table, dev)
            }
        };
        if embed.kind() != prec.kind() {
            return Err(TorchError::Load(format!(
                "paddle embeddings are {:?}, the packages are {}",
                embed.kind(),
                prec.as_str()
            )));
        }
        let d_model = embed.size().get(1).copied().unwrap_or(0);
        let pre_ids = dev_i64(&PREFIX, &[PREFIX.len() as i64], dev);
        let suf_ids = dev_i64(&SUFFIX, &[SUFFIX.len() as i64], dev);
        let pre_e = embed.index_select(0, &pre_ids);
        let suf_e = embed.index_select(0, &suf_ids);
        let pad_row = embed.get(0).view([1, d_model]);
        let detok = Detokenizer::from_file(files.tokenizer)?;
        let text_inv = std::array::from_fn(|i| 1.0 / 500_000f32.powf((2 * i) as f32 / T_HD as f32));
        Ok(Self {
            vision,
            prefill,
            step,
            io,
            _weights: weights,
            dev,
            prec,
            embed,
            pre_e,
            suf_e,
            pad_row,
            d_model,
            detok,
            text_inv,
            gpu_lock: Mutex::new(()),
        })
    }

    pub fn batch(&self) -> usize {
        BATCH
    }

    fn mrope(&self, t: i64, h: i64, w: i64, cos: &mut Vec<f32>, sin: &mut Vec<f32>) {
        let start = cos.len();
        let pos = [t as f32, h as f32, w as f32];
        let mut o = 0;
        for (axis, &sz) in MROPE.iter().enumerate() {
            let p = pos[axis];
            for &inv in &self.text_inv[o..o + sz] {
                let a = p * inv;
                cos.push(a.cos());
                sin.push(a.sin());
            }
            o += sz;
        }
        cos.extend_from_within(start..start + T_HD / 2);
        sin.extend_from_within(start..start + T_HD / 2);
    }

    /// The vision graph's host inputs for one crop (no device work: runs in parallel).
    fn vision_prep(crop: &Rgb) -> Result<VisionPrep, TorchError> {
        let (hb, wb) = smart_resize(crop.height, crop.width)?;
        let img = resize(crop, wb, hb, Filter::Bicubic);
        let (gh, gw) = (hb / PATCH, wb / PATCH);
        let n = gh * gw;
        const PLANE: usize = PATCH * PATCH;
        let mut pixels = vec![0f32; n * 3 * PLANE];
        for r in 0..gh {
            for c in 0..gw {
                let base = (r * gw + c) * 3 * PLANE;
                let (p0, rest) = pixels[base..base + 3 * PLANE].split_at_mut(PLANE);
                let (p1, p2) = rest.split_at_mut(PLANE);
                for iy in 0..PATCH {
                    let src_start = ((r * PATCH + iy) * wb + c * PATCH) * 3;
                    let src_row = &img.data[src_start..src_start + PATCH * 3];
                    let dst_off = iy * PATCH;
                    for ix in 0..PATCH {
                        p0[dst_off + ix] = NORM_LUT[usize::from(src_row[ix * 3])];
                        p1[dst_off + ix] = NORM_LUT[usize::from(src_row[ix * 3 + 1])];
                        p2[dst_off + ix] = NORM_LUT[usize::from(src_row[ix * 3 + 2])];
                    }
                }
            }
        }
        let taps = |pos: usize, len: usize| -> (usize, usize, f64) {
            let src = if len > 1 {
                pos as f64 * (SIDE - 1) as f64 / (len - 1) as f64
            } else {
                0.0
            };
            let fl = src.floor();
            let i0 = (fl.max(0.0) as usize).min(SIDE - 1);
            (i0, (i0 + 1).min(SIDE - 1), src - fl)
        };
        const Q: usize = V_HALF / 2;
        let inv: [f32; Q] =
            std::array::from_fn(|i| 1.0 / 10000f32.powf((2 * i) as f32 / V_HALF as f32));
        let col_taps: Vec<(usize, usize, f64)> = (0..gw).map(|c| taps(c, gw)).collect();
        let mut r_cos = Vec::with_capacity(gh * Q);
        let mut r_sin = Vec::with_capacity(gh * Q);
        for r in 0..gh {
            let rf = r as f32;
            for &f in &inv {
                let a = rf * f;
                r_cos.push(a.cos());
                r_sin.push(a.sin());
            }
        }
        let mut c_cos = Vec::with_capacity(gw * Q);
        let mut c_sin = Vec::with_capacity(gw * Q);
        for c in 0..gw {
            let cf = c as f32;
            for &f in &inv {
                let a = cf * f;
                c_cos.push(a.cos());
                c_sin.push(a.sin());
            }
        }
        let mut pos_idx = Vec::with_capacity(n * 4);
        let mut pos_w = Vec::with_capacity(n * 4);
        let mut cos = Vec::with_capacity(n * 2 * V_HALF);
        let mut sin = Vec::with_capacity(n * 2 * V_HALF);
        for r in 0..gh {
            let (r0, r1, fr) = taps(r, gh);
            let (rw0, rw1) = (1.0 - fr, fr);
            let rc = &r_cos[r * Q..(r + 1) * Q];
            let rs = &r_sin[r * Q..(r + 1) * Q];
            for (c, &(c0, c1, fc)) in col_taps.iter().enumerate() {
                pos_idx.extend_from_slice(&[
                    (r0 * SIDE + c0) as i64,
                    (r0 * SIDE + c1) as i64,
                    (r1 * SIDE + c0) as i64,
                    (r1 * SIDE + c1) as i64,
                ]);
                let (cw0, cw1) = (1.0 - fc, fc);
                pos_w.extend_from_slice(&[
                    (rw0 * cw0) as f32,
                    (rw0 * cw1) as f32,
                    (rw1 * cw0) as f32,
                    (rw1 * cw1) as f32,
                ]);
                let start = cos.len();
                cos.extend_from_slice(rc);
                cos.extend_from_slice(&c_cos[c * Q..(c + 1) * Q]);
                cos.extend_from_within(start..start + V_HALF);
                sin.extend_from_slice(rs);
                sin.extend_from_slice(&c_sin[c * Q..(c + 1) * Q]);
                sin.extend_from_within(start..start + V_HALF);
            }
        }
        let (hb2, wb2) = (gh / 2, gw / 2);
        let mut merge = Vec::with_capacity(n);
        for bi in 0..hb2 {
            for bj in 0..wb2 {
                merge.extend(
                    [
                        (2 * bi) * gw + 2 * bj,
                        (2 * bi) * gw + 2 * bj + 1,
                        (2 * bi + 1) * gw + 2 * bj,
                        (2 * bi + 1) * gw + 2 * bj + 1,
                    ]
                    .map(|v| v as i64),
                );
            }
        }
        Ok(VisionPrep {
            n,
            pixels,
            pos_idx,
            pos_w,
            cos,
            sin,
            merge,
            hb2,
            wb2,
        })
    }

    /// Image embeddings of one prepared crop on the device, `(gh/2*gw/2, 1024)` in the
    /// model dtype.
    fn vision_embeds(&self, v: &VisionPrep) -> Result<(Tensor, usize, usize), TorchError> {
        let ni = v.n as i64;
        let dev = self.dev;
        let out = self.vision.run(&[
            &dev_f32(&v.pixels, &[ni, 3, PATCH as i64, PATCH as i64], dev)
                .to_kind(self.prec.kind()),
            &dev_i64(&v.pos_idx, &[ni, 4], dev),
            &dev_f32(&v.pos_w, &[ni, 4], dev),
            &dev_f32(&v.cos, &[ni, 2 * V_HALF as i64], dev),
            &dev_f32(&v.sin, &[ni, 2 * V_HALF as i64], dev),
            &dev_i64(&v.merge, &[ni], dev),
        ])?;
        Ok((
            out.into_iter()
                .next()
                .ok_or_else(|| TorchError::Run("no vision output".into()))?,
            v.hb2,
            v.wb2,
        ))
    }

    pub fn generate_ids(&self, crops: &[&Rgb], caps: &[u32]) -> Result<Vec<Vec<u32>>, TorchError> {
        let _g = self.gpu_lock.lock().unwrap_or_else(|p| p.into_inner());
        let _ng = tch::no_grad_guard();
        let b = crops.len();
        let dev = self.dev;
        let kind = self.prec.kind();
        let dm = self.d_model;
        let neg = self.prec.finfo_min();
        let mut rows: Vec<(Tensor, Vec<[i64; 3]>)> = Vec::with_capacity(b);
        // Crops are prepared on persistent host pool threads while the device runs the
        // vision graph of the ones before (bounded sliding window caps host memory).
        let helpers = if self.dev == tch::Device::Cpu { 8 } else { 2 };
        crate::par::map_ordered(
            crops,
            helpers,
            |crop| Self::vision_prep(crop),
            |_, prep| {
                let (img, hb, wb) = self.vision_embeds(&prep?)?;
                let e = Tensor::cat(&[&self.pre_e, &img.to_kind(kind), &self.suf_e], 0);
                let mut pos = Vec::with_capacity(PREFIX.len() + hb * wb + SUFFIX.len());
                for j in 0..PREFIX.len() {
                    pos.push([j as i64; 3]);
                }
                let p0 = PREFIX.len() as i64;
                for bi in 0..hb {
                    for bj in 0..wb {
                        pos.push([p0, p0 + bi as i64, p0 + bj as i64]);
                    }
                }
                let next = p0 + hb.max(wb) as i64;
                for m in 0..SUFFIX.len() {
                    pos.push([next + m as i64; 3]);
                }
                rows.push((e, pos));
                Ok::<(), TorchError>(())
            },
        )?;
        let s = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
        let mut xs = Vec::with_capacity(b);
        let mut cos = Vec::with_capacity(b * s * T_HD);
        let mut sin = Vec::with_capacity(b * s * T_HD);
        let mut pads = Vec::with_capacity(b);
        let mut base = vec![0i64; b];
        for (i, (e, pos)) in rows.iter().enumerate() {
            let pad = s - pos.len();
            pads.push(pad as i64);
            if pad > 0 {
                xs.push(Tensor::cat(
                    &[&self.pad_row.expand([pad as i64, dm], false), e],
                    0,
                ));
                for _ in 0..pad {
                    self.mrope(0, 0, 0, &mut cos, &mut sin);
                }
            } else {
                xs.push(e.shallow_clone());
            }
            for p in pos {
                self.mrope(p[0], p[1], p[2], &mut cos, &mut sin);
            }
            base[i] = pos
                .iter()
                .flat_map(|p| p.iter().copied())
                .max()
                .unwrap_or(0)
                + 1;
        }
        drop(rows);
        let x = Tensor::stack(&xs, 0).contiguous();
        drop(xs);
        let (bi, si) = (b as i64, s as i64);
        let bias = prefill_bias(&pads, si, neg, kind, dev);
        let out = self.prefill.run(&[
            &x,
            &dev_f32(&cos, &[bi, si, T_HD as i64], dev).to_kind(kind),
            &dev_f32(&sin, &[bi, si, T_HD as i64], dev).to_kind(kind),
            &bias,
        ])?;
        drop(bias);
        let (first, _, mut past) = split_decoder_out(out, self.io)?;
        let max_new = caps.iter().copied().max().unwrap_or(DEFAULT_MAX_NEW_TOKENS) as usize;
        let step_bias = step_bias_table(&pads, s + max_new, neg, kind, dev);
        let mut cs = Vec::with_capacity(b * T_HD);
        let mut sn = Vec::with_capacity(b * T_HD);
        decode(
            first,
            caps,
            max_new,
            s,
            &step_bias,
            self.io >= 2,
            |step, ids, bb, live| {
                let xs = self.embed.index_select(0, ids).view([bi, 1, dm]);
                cs.clear();
                sn.clear();
                for &b0 in &base {
                    let p = b0 + step as i64;
                    self.mrope(p, p, p, &mut cs, &mut sn);
                }
                let c = dev_f32(&cs, &[bi, 1, T_HD as i64], dev).to_kind(kind);
                let sv = dev_f32(&sn, &[bi, 1, T_HD as i64], dev).to_kind(kind);
                let mut ins: Vec<&Tensor> = Vec::with_capacity(5 + past.len());
                ins.push(&xs);
                ins.push(&c);
                ins.push(&sv);
                ins.push(bb);
                if let Some(l) = live {
                    ins.push(l);
                }
                ins.extend(past.iter());
                let o = self.step.run(&ins)?;
                drop(ins);
                let (next, _, p) = split_decoder_out(o, self.io)?;
                past = p;
                Ok(next)
            },
        )
    }

    pub fn read_crops(&self, crops: &[&Rgb], caps: &[u32]) -> Result<Vec<String>, TorchError> {
        let mut order: Vec<usize> = (0..crops.len()).collect();
        let area = |i: usize| (crops[i].width * crops[i].height) as f64;
        order.sort_by(|&a, &b| {
            caps[a]
                .cmp(&caps[b])
                .then(area(a).total_cmp(&area(b)))
                .then(a.cmp(&b))
        });
        let mut texts = vec![String::new(); crops.len()];
        for group in order.chunks(BATCH) {
            let gc: Vec<&Rgb> = group.iter().map(|&i| crops[i]).collect();
            let gcaps: Vec<u32> = group.iter().map(|&i| caps[i]).collect();
            for (&i, ids) in group.iter().zip(self.generate_ids(&gc, &gcaps)?) {
                texts[i] = py_strip(&self.detok.decode(&ids)).to_owned();
            }
        }
        Ok(texts)
    }
}

/// The prefill attention bias `[b, 1, s, s]`, built on `dev` in `kind`: 0 where query `q`
/// may see key `k` (`k <= q` and past the row's left pad, or `k == q`), `neg` elsewhere.
/// Built on the device so no host mask (up to 81 MB of f32 per batch) is uploaded.
fn prefill_bias(pads: &[i64], s: i64, neg: f32, kind: Kind, dev: tch::Device) -> Tensor {
    let b = pads.len() as i64;
    let idx = Tensor::arange(s, (Kind::Int64, dev));
    let pads_t = dev_i64(pads, &[b, 1, 1], dev);
    let q_idx = idx.view([1, s, 1]);
    let k_idx = idx.view([1, 1, s]);
    let allow = k_idx
        .le_tensor(&q_idx)
        .logical_and(&k_idx.ge_tensor(&pads_t))
        .logical_or(&k_idx.eq_tensor(&q_idx));
    let zero = Tensor::zeros([], (kind, dev));
    let neg_t = Tensor::full([], f64::from(neg), (kind, dev));
    zero.where_self(&allow, &neg_t).unsqueeze(1).contiguous()
}

/// The decode steps' key bias for every length up to `max_total`, `[b, max_total]`: keys
/// left of the row's pad are `neg`, every prompt and generated key after it 0. Step `n`
/// reads the first `s + n + 1` columns.
fn step_bias_table(
    pads: &[i64],
    max_total: usize,
    neg: f32,
    kind: Kind,
    dev: tch::Device,
) -> Tensor {
    let b = pads.len() as i64;
    let max_total = max_total as i64;
    let k = Tensor::arange(max_total, (Kind::Int64, dev)).view([1, max_total]);
    let pads_t = dev_i64(pads, &[b, 1], dev);
    let zero = Tensor::zeros([], (kind, dev));
    let neg_t = Tensor::full([], f64::from(neg), (kind, dev));
    zero.where_self(&k.ge_tensor(&pads_t), &neg_t).contiguous()
}

/// Greedy decode from the prefill's first tokens `first` (`[b]`). `run(step, ids, bias,
/// live)` runs one decoder step and returns the next tokens: `ids` are the tokens fed
/// (0 for finished rows), `bias` the `[b, 1, 1, total]` key bias, `live` the rows still
/// generating when the graph takes one (I/O v2). A row ends at EOS or at its cap; the
/// tokens and the done mask stay on the device, `done.all()` is read only every
/// `SYNC_STRIDE` steps, so a batch can run a few steps past its last row. Those steps
/// feed every row as finished and their tokens are never read.
fn decode<F>(
    first: Tensor,
    caps: &[u32],
    max_new: usize,
    s: usize,
    step_bias: &Tensor,
    with_live: bool,
    mut run: F,
) -> Result<Vec<Vec<u32>>, TorchError>
where
    F: FnMut(usize, &Tensor, &Tensor, Option<&Tensor>) -> Result<Tensor, TorchError>,
{
    let b = caps.len();
    let bi = b as i64;
    let dev = first.device();
    let caps_i64: Vec<i64> = caps.iter().map(|&c| i64::from(c)).collect();
    let cap_t = dev_i64(&caps_i64, &[bi], dev);
    let zero_i64 = Tensor::zeros([], (Kind::Int64, dev));
    let mut done_t = cap_t.le(0);
    let mut tok_t = first;
    let mut cols: Vec<Tensor> = Vec::with_capacity(max_new);
    let mut total = s;
    for step in 0..max_new {
        if crate::runtime::shutting_down() {
            return Err(TorchError::Run("the process is exiting".into()));
        }
        cols.push(tok_t.shallow_clone());
        done_t = done_t
            .logical_or(&tok_t.eq(i64::from(EOS)))
            .logical_or(&cap_t.le((step + 1) as i64));
        if step + 1 == max_new {
            break;
        }
        if (step == 0 || (step + 1) % SYNC_STRIDE == 0)
            && bool::try_from(&done_t.all()).unwrap_or(false)
        {
            break;
        }
        let ids = zero_i64.where_self(&done_t, &tok_t);
        total += 1;
        let bb = step_bias
            .narrow(1, 0, total as i64)
            .contiguous()
            .view([bi, 1, 1, total as i64]);
        let live_t = with_live.then(|| done_t.logical_not());
        tok_t = run(step, &ids, &bb, live_t.as_ref())?;
    }
    let n_steps = cols.len();
    if n_steps == 0 {
        return Ok(vec![Vec::new(); b]);
    }
    let flat = host_i64(&Tensor::stack(&cols, 1).reshape([-1]))?;
    Ok((0..b)
        .map(|i| {
            let cap = caps[i] as usize;
            let mut row = Vec::new();
            for &t in &flat[i * n_steps..(i + 1) * n_steps] {
                if row.len() >= cap || t as u32 == EOS {
                    break;
                }
                row.push(t as u32);
            }
            row
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aoti::host_f32;

    /// The trunk's host masks: `valid[k] = k >= pad`; prefill allows `(k <= q && valid) || k == q`.
    fn trunk_prefill_bias(pads: &[i64], s: usize, neg: f32) -> Vec<f32> {
        let mut bias = vec![0f32; pads.len() * s * s];
        for (i, &pad) in pads.iter().enumerate() {
            for q in 0..s {
                for k in 0..s {
                    let allow = (k <= q && k as i64 >= pad) || k == q;
                    if !allow {
                        bias[(i * s + q) * s + k] = neg;
                    }
                }
            }
        }
        bias
    }

    /// One decoder step as the graph sees it: tokens fed, key bias rows, live rows.
    #[derive(Debug, PartialEq)]
    struct Call {
        step: usize,
        ids: Vec<i64>,
        bias: Vec<Vec<f32>>,
        live: Vec<bool>,
    }

    /// The trunk's decode loop (host done mask, host key mask), transcribed: the reference
    /// for which tokens and masks every step is fed and which ids come out.
    fn trunk_decode(
        script: &[Vec<i64>],
        caps: &[u32],
        pads: &[i64],
        s: usize,
        neg: f32,
    ) -> (Vec<Vec<u32>>, Vec<Call>) {
        let b = caps.len();
        let max_new = caps.iter().copied().max().unwrap() as usize;
        let mut tok: Vec<i64> = script.iter().map(|r| r[0]).collect();
        let mut out: Vec<Vec<u32>> = vec![Vec::new(); b];
        let mut done: Vec<bool> = caps.iter().map(|&c| c == 0).collect();
        let mut keyvalid: Vec<Vec<bool>> = pads
            .iter()
            .map(|&p| (0..s).map(|k| k as i64 >= p).collect())
            .collect();
        let mut calls = Vec::new();
        for step in 0..max_new {
            for i in 0..b {
                if done[i] {
                    continue;
                }
                if tok[i] as u32 == EOS {
                    done[i] = true;
                } else {
                    out[i].push(tok[i] as u32);
                    if out[i].len() >= caps[i] as usize {
                        done[i] = true;
                    }
                }
            }
            if done.iter().all(|&d| d) || step + 1 == max_new {
                break;
            }
            let ids = (0..b).map(|i| if done[i] { 0 } else { tok[i] }).collect();
            let bias = keyvalid
                .iter()
                .map(|kv| {
                    let mut row: Vec<f32> = kv.iter().map(|&v| if v { 0.0 } else { neg }).collect();
                    row.push(0.0);
                    row
                })
                .collect();
            for kv in &mut keyvalid {
                kv.push(true);
            }
            calls.push(Call {
                step,
                ids,
                bias,
                live: done.iter().map(|d| !d).collect(),
            });
            tok = script.iter().map(|r| r[step + 1]).collect();
        }
        for (t, &c) in out.iter_mut().zip(caps) {
            t.truncate(c as usize);
        }
        (out, calls)
    }

    fn device_decode(
        script: &[Vec<i64>],
        caps: &[u32],
        pads: &[i64],
        s: usize,
        neg: f32,
    ) -> (Vec<Vec<u32>>, Vec<Call>) {
        let dev = tch::Device::Cpu;
        let b = caps.len();
        let max_new = caps.iter().copied().max().unwrap() as usize;
        let first: Vec<i64> = script.iter().map(|r| r[0]).collect();
        let table = step_bias_table(pads, s + max_new, neg, Kind::Float, dev);
        let mut calls = Vec::new();
        let out = decode(
            dev_i64(&first, &[b as i64], dev),
            caps,
            max_new,
            s,
            &table,
            true,
            |step, ids, bb, live| {
                let total = bb.size()[3] as usize;
                let flat = host_f32(bb).unwrap();
                let live = Vec::<bool>::try_from(live.expect("an I/O v2 step gets the live rows"))
                    .unwrap();
                calls.push(Call {
                    step,
                    ids: host_i64(ids).unwrap(),
                    bias: flat.chunks(total).map(<[f32]>::to_vec).collect(),
                    live,
                });
                let next: Vec<i64> = script.iter().map(|r| r[step + 1]).collect();
                Ok(dev_i64(&next, &[b as i64], dev))
            },
        )
        .unwrap();
        (out, calls)
    }

    /// The device decode gives the trunk's ids and feeds every step the trunk's tokens,
    /// key bias and live rows; any step past the trunk's last one (the `done.all()` poll
    /// runs every `SYNC_STRIDE` steps) has every row finished: all fed 0, none live.
    fn assert_decodes_as_the_trunk(script: &[Vec<i64>], caps: &[u32], pads: &[i64], s: usize) {
        let neg = TPrec::Fp32.finfo_min();
        let (want, want_calls) = trunk_decode(script, caps, pads, s, neg);
        let (got, got_calls) = device_decode(script, caps, pads, s, neg);
        assert_eq!(got, want, "decoded ids");
        assert!(
            got_calls.len() >= want_calls.len(),
            "{} steps, trunk ran {}",
            got_calls.len(),
            want_calls.len()
        );
        assert_eq!(
            got_calls[..want_calls.len()],
            want_calls[..],
            "the steps the trunk ran"
        );
        for extra in &got_calls[want_calls.len()..] {
            assert!(
                extra.ids.iter().all(|&t| t == 0) && extra.live.iter().all(|l| !l),
                "{extra:?}"
            );
        }
        assert!(got_calls.len() < want_calls.len() + SYNC_STRIDE);
    }

    const E: i64 = EOS as i64;

    #[test]
    fn mixed_prompt_lengths_caps_and_early_eos_decode_as_the_trunk() {
        // Row 0 runs to its cap; row 1 stops at EOS before its cap; row 2 has cap 0;
        // row 3 opens with EOS; row 4 hits EOS exactly at its cap. Tokens after a row's
        // end (99) must never be read or fed.
        let script = vec![
            vec![10, 11, 12, 13, 14, 15, 16, 17, 18, 19],
            vec![20, 21, E, 99, 99, 99, 99, 99, 99, 99],
            vec![30, 31, 32, 33, 34, 35, 36, 37, 38, 39],
            vec![E, 99, 99, 99, 99, 99, 99, 99, 99, 99],
            vec![50, 51, 52, E, 99, 99, 99, 99, 99, 99],
        ];
        assert_decodes_as_the_trunk(&script, &[6, 9, 0, 3, 3], &[0, 3, 7, 1, 5], 10);
    }

    #[test]
    fn a_batch_that_ends_between_polls_decodes_as_the_trunk() {
        // Every row ends by step 2, before the next `done.all()` poll: the extra steps
        // must not change any row.
        let script = vec![
            vec![10, E, 99, 99, 99, 99, 99, 99, 99, 99],
            vec![20, 21, E, 99, 99, 99, 99, 99, 99, 99],
        ];
        assert_decodes_as_the_trunk(&script, &[9, 9], &[2, 0], 6);
        // And a single row capped mid-poll.
        assert_decodes_as_the_trunk(&[vec![1, 3, 4, 5, 6, 7, 8, 9, 10]], &[2], &[0], 4);
    }

    #[test]
    fn the_device_masks_are_the_trunks_host_masks() {
        let pads = [0i64, 3, 7, 1];
        let s = 10usize;
        for prec in [TPrec::Fp32, TPrec::Bf16, TPrec::Fp16] {
            let neg = prec.finfo_min();
            let got = prefill_bias(&pads, s as i64, neg, prec.kind(), tch::Device::Cpu);
            assert_eq!(got.size(), [4, 1, s as i64, s as i64]);
            assert_eq!(got.kind(), prec.kind());
            let want = trunk_prefill_bias(&pads, s, neg);
            let got = host_f32(&got).unwrap();
            assert_eq!(got, want, "{prec:?} prefill bias");

            let table = step_bias_table(&pads, s + 5, neg, prec.kind(), tch::Device::Cpu);
            let got = host_f32(&table).unwrap();
            for (i, &pad) in pads.iter().enumerate() {
                let row: Vec<f32> = (0..s + 5)
                    .map(|k| if (k as i64) < pad { neg } else { 0.0 })
                    .collect();
                assert_eq!(
                    got[i * (s + 5)..(i + 1) * (s + 5)],
                    row[..],
                    "{prec:?} step row {i}"
                );
            }
        }
    }
}
