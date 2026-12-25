//! paddle-manga on ONNX Runtime (feature `onnx-vlm`; deferred in 0.7, see
//! `docs/rust-port/TORCH-BACKEND.md`). Host side: `smart_resize` + Pillow bicubic,
//! patchify, the vision graph once per crop, the constant chat prompt, M-RoPE positions,
//! left padding, and a batched greedy decode with a token cap per row (the runner's
//! truncation, ER:1913-1919).

use half::f16;
use ort::value::DynValue;

use super::{
    BASE_REPO, BASE_REVISION, BATCH, DEFAULT_MAX_NEW_TOKENS, EOS, IMAGE_TOKEN, KV_HEADS, LORA_REPO,
    LORA_REVISION, MROPE, PATCH, PREFIX, PaddleAssets, SIDE, SUFFIX, T_HD, V_HALF, smart_resize,
};
use crate::crop::{LINE_MARGIN_EM, Quad, SECOND_MARGIN_EM, paddle_quad_crop};
use crate::detok::Detokenizer;
use crate::image::{Bgr, Rgb};
use crate::npy::{Npy, NpyDtype};
use crate::pyfmt::py_strip;
use crate::resample::{Filter, resize};
use crate::runtime::{SessionFactory, SessionOptions, SharedSession};
use crate::tensor::{FloatKind, argmax_tensor, floats, halfs, i64s, to_f32};
use crate::{CropSet, Precision, Recognizer, RecognizerInfo, VlmError, read_flat};

/// Input slots of the decoder graph.
#[derive(Clone, Copy, Debug)]
enum DecIn {
    Embeds,
    Cos,
    Sin,
    Bias,
    Past(usize),
}

/// One crop ready for the vision graph.
struct Prepped {
    pixels: Vec<f32>,
    gh: usize,
    gw: usize,
}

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

/// Token embedding table stored in native precision (keeps f16 tables at 212 MB instead of
/// widening to 424 MB f32 when the decoder itself runs in f16).
enum EmbedTable {
    F32(Vec<f32>),
    F16(Vec<f16>),
}

/// The paddle-manga recognizer. One instance (two sessions) serves every thread.
pub struct PaddleManga {
    vision: SharedSession,
    decoder: SharedSession,
    vis_in: Vec<&'static str>,
    pix_kind: FloatKind,
    vis_aux_kind: FloatKind,
    dec_kind: FloatKind,
    dec_in: Vec<DecIn>,
    n_kv: usize,
    embed: EmbedTable,
    d_model: usize,
    vocab: usize,
    detok: Detokenizer,
    text_inv: [f32; T_HD / 2],
    info: RecognizerInfo,
}

impl std::fmt::Debug for PaddleManga {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaddleManga")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl PaddleManga {
    pub fn load(
        factory: &dyn SessionFactory,
        assets: &PaddleAssets,
        opts: &SessionOptions,
    ) -> Result<Self, VlmError> {
        let vision = factory.open(&assets.vision, opts)?;
        let mut vis_in = Vec::new();
        let mut pix_kind = FloatKind::F32;
        let mut vis_aux_kind = FloatKind::F32;
        for (i, n) in vision.input_names().enumerate() {
            let name = match n {
                "pixel_values" => {
                    pix_kind = FloatKind::of(vision.input_type(i), "paddle pixel_values")?;
                    "pixel_values"
                }
                "pos_idx" => "pos_idx",
                "pos_w" => {
                    vis_aux_kind = FloatKind::of(vision.input_type(i), "paddle pos_w")?;
                    "pos_w"
                }
                "cos" => "cos",
                "sin" => "sin",
                "merge_idx" => "merge_idx",
                other => {
                    return Err(VlmError::Asset(format!(
                        "paddle vision: unknown input {other}"
                    )));
                }
            };
            vis_in.push(name);
        }
        let (decoder, dec_in, n_kv, dec_kind) = {
            let decoder = factory.open(&assets.decoder, opts)?;
            let outs: Vec<String> = decoder.output_names().map(str::to_owned).collect();
            if outs.first().map(String::as_str) != Some("logits") {
                return Err(VlmError::Asset(
                    "paddle decoder: first output is not logits".into(),
                ));
            }
            let mut dec_in = Vec::new();
            for n in decoder.input_names() {
                dec_in.push(match n {
                    "inputs_embeds" => DecIn::Embeds,
                    "cos" => DecIn::Cos,
                    "sin" => DecIn::Sin,
                    "bias" => DecIn::Bias,
                    p if p.starts_with("past_") => {
                        let want = p.replacen("past_", "present_", 1);
                        let j = outs.iter().position(|o| *o == want).ok_or_else(|| {
                            VlmError::Asset(format!("paddle decoder: no output {want}"))
                        })?;
                        DecIn::Past(j)
                    }
                    other => {
                        return Err(VlmError::Asset(format!(
                            "paddle decoder: unknown input {other}"
                        )));
                    }
                });
            }
            let n_kv = dec_in
                .iter()
                .filter(|d| matches!(d, DecIn::Past(_)))
                .count();
            let dec_kind = FloatKind::of(decoder.input_type(0), "paddle decoder input")?;
            (decoder, dec_in, n_kv, dec_kind)
        };
        let emb = Npy::load(&assets.embed)?;
        let (vocab, d_model) = match emb.shape[..] {
            [a, b] => (a, b),
            _ => return Err(VlmError::Asset("embed.npy is not 2-D".into())),
        };
        // Keep f16 embedding tables in f16 when the decoder is f16 (saves ~212 MB RSS and
        // avoids per-step f32->f16 conversion); otherwise widen or keep f32 as is.
        let embed = if dec_kind == FloatKind::F16 && emb.dtype == NpyDtype::F16 {
            EmbedTable::F16(emb.into_f16()?)
        } else {
            EmbedTable::F32(emb.into_f32_widened()?)
        };
        let detok = Detokenizer::from_file(&assets.tokenizer)?;
        let text_inv: [f32; T_HD / 2] =
            std::array::from_fn(|i| 1.0 / 500_000f32.powf((2 * i) as f32 / T_HD as f32));
        let precision = match dec_kind {
            FloatKind::F32 => Precision::Fp32,
            FloatKind::F16 => Precision::Fp16,
        };
        let info = RecognizerInfo {
            engine: "paddle-manga",
            recognizer: LORA_REPO,
            repos: vec![(BASE_REPO, BASE_REVISION), (LORA_REPO, LORA_REVISION)],
            precision,
            device: opts.device,
            second_read: true,
            token_caps: true,
            default_max_tokens: DEFAULT_MAX_NEW_TOKENS,
            batch: BATCH,
            patch_budget: None,
        };
        tracing::info!(device = %opts.device, %precision, kv = n_kv, specials = detok.special_count(), "paddle-manga loaded");
        Ok(Self {
            vision,
            decoder,
            vis_in,
            pix_kind,
            vis_aux_kind,
            dec_kind,
            dec_in,
            n_kv,
            embed,
            d_model,
            vocab,
            detok,
            text_inv,
            info,
        })
    }

    fn prep(crop: &Rgb) -> Result<Prepped, VlmError> {
        let (hb, wb) = smart_resize(crop.height, crop.width)?;
        let img = resize(crop, wb, hb, Filter::Bicubic);
        let (gh, gw) = (hb / PATCH, wb / PATCH);
        const PLANE: usize = PATCH * PATCH;
        let mut pixels = vec![0f32; gh * gw * 3 * PLANE];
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
        Ok(Prepped { pixels, gh, gw })
    }

    /// Image embeddings of one crop, `(gh/2 * gw/2, 1024)` as f32 (spec §6.4, §6.5).
    fn vision_embeds(&self, p: Prepped) -> Result<Vec<f32>, VlmError> {
        let (gh, gw) = (p.gh, p.gw);
        let n = gh * gw;
        let taps = |pos: usize, len: usize| -> (usize, usize, f64) {
            let src = if len > 1 {
                pos as f64 * (SIDE - 1) as f64 / (len - 1) as f64
            } else {
                0.0
            };
            let fl = src.floor();
            let i0 = (fl.max(0.0) as usize).min(SIDE - 1);
            let i1 = (i0 + 1).min(SIDE - 1);
            (i0, i1, src - fl)
        };
        const Q: usize = V_HALF / 2;
        let inv: [f32; Q] =
            std::array::from_fn(|i| 1.0 / 10000f32.powf((2 * i) as f32 / V_HALF as f32));
        // Precompute per-row and per-col taps & trig once (O(gh + gw) instead of O(gh * gw)).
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
        let (hb, wb) = (gh / 2, gw / 2);
        let mut merge = Vec::with_capacity(n);
        for bi in 0..hb {
            for bj in 0..wb {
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
        let vision = &self.vision;
        let mut pixels = Some(p.pixels);
        let mut pos_idx = Some(pos_idx);
        let mut pos_w = Some(pos_w);
        let mut cos = Some(cos);
        let mut sin = Some(sin);
        let mut merge = Some(merge);
        let mut feeds = Vec::with_capacity(6);
        for name in &self.vis_in {
            let ak = self.vis_aux_kind;
            feeds.push(match *name {
                "pixel_values" => floats(
                    self.pix_kind,
                    &[n, 3, PATCH, PATCH],
                    pixels.take().unwrap_or_default(),
                )?,
                "pos_idx" => i64s(&[n, 4], pos_idx.take().unwrap_or_default())?,
                "pos_w" => floats(ak, &[n, 4], pos_w.take().unwrap_or_default())?,
                "cos" => floats(ak, &[n, 2 * V_HALF], cos.take().unwrap_or_default())?,
                "sin" => floats(ak, &[n, 2 * V_HALF], sin.take().unwrap_or_default())?,
                _ => i64s(&[n], merge.take().unwrap_or_default())?,
            });
        }
        let refs: Vec<&DynValue> = feeds.iter().collect();
        let out = to_f32(&vision.run(&refs, Vec::new())?[0])?;
        if out.len() != (n / 4) * self.d_model {
            return Err(VlmError::Runtime(format!(
                "vision returned {} values for {} patches",
                out.len(),
                n
            )));
        }
        Ok(out)
    }

    fn embed_row(&self, id: usize, out: &mut Vec<f32>) {
        let start = id * self.d_model;
        let end = start + self.d_model;
        match &self.embed {
            EmbedTable::F32(v) => out.extend_from_slice(&v[start..end]),
            EmbedTable::F16(v) => out.extend(v[start..end].iter().map(|h| h.to_f32())),
        }
    }

    fn embed_step(&self, ids: &[usize]) -> Result<DynValue, VlmError> {
        let b = ids.len();
        let dm = self.d_model;
        match (self.dec_kind, &self.embed) {
            (FloatKind::F16, EmbedTable::F16(v)) => {
                let mut xs = Vec::with_capacity(b * dm);
                for &id in ids {
                    xs.extend_from_slice(&v[id * dm..(id + 1) * dm]);
                }
                halfs(&[b, 1, dm], xs)
            }
            (dk, _) => {
                let mut xs = Vec::with_capacity(b * dm);
                for &id in ids {
                    self.embed_row(id, &mut xs);
                }
                floats(dk, &[b, 1, dm], xs)
            }
        }
    }

    /// Half-width cos/sin rows (64 each) for M-RoPE position (t, h, w).
    fn mrope_half(&self, t: i64, h: i64, w: i64, cos: &mut Vec<f32>, sin: &mut Vec<f32>) {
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
    }

    /// cos/sin rows (128 each) for M-RoPE position (t, h, w) (spec §6.7).
    fn mrope(&self, t: i64, h: i64, w: i64, cos: &mut Vec<f32>, sin: &mut Vec<f32>) {
        let start = cos.len();
        self.mrope_half(t, h, w, cos, sin);
        cos.extend_from_within(start..start + T_HD / 2);
        sin.extend_from_within(start..start + T_HD / 2);
    }

    /// One batch: greedy decode with a token cap per row; texts stripped, batch order.
    fn generate(&self, crops: &[&Rgb], caps: &[u32]) -> Result<Vec<String>, VlmError> {
        let b = crops.len();
        let dm = self.d_model;
        let neg = match self.dec_kind {
            FloatKind::F32 => f32::MIN,
            FloatKind::F16 => -65504.0,
        };
        // host preprocessing first: another engine thread may run on the GPU meanwhile
        let prepped = crops
            .iter()
            .map(|c| Self::prep(c))
            .collect::<Result<Vec<_>, _>>()?;
        // per-row prompt embeddings and positions
        let mut rows: Vec<(Vec<f32>, Vec<[i64; 3]>)> = Vec::with_capacity(b);
        for p in prepped {
            let (hb, wb) = (p.gh / 2, p.gw / 2);
            let img = self.vision_embeds(p)?;
            let n_img = hb * wb;
            let mut e = Vec::with_capacity((PREFIX.len() + n_img + SUFFIX.len()) * dm);
            let mut pos = Vec::with_capacity(PREFIX.len() + n_img + SUFFIX.len());
            for (j, &id) in PREFIX.iter().enumerate() {
                self.embed_row(id as usize, &mut e);
                pos.push([j as i64; 3]);
            }
            e.extend_from_slice(&img);
            let p0 = PREFIX.len() as i64;
            for bi in 0..hb {
                for bj in 0..wb {
                    pos.push([p0, p0 + bi as i64, p0 + bj as i64]);
                }
            }
            let next = p0 + hb.max(wb) as i64;
            for (m, &id) in SUFFIX.iter().enumerate() {
                self.embed_row(id as usize, &mut e);
                pos.push([next + m as i64; 3]);
            }
            debug_assert_eq!(IMAGE_TOKEN, 100_295);
            rows.push((e, pos));
        }
        let s = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
        let mut x = Vec::with_capacity(b * s * dm);
        let mut cos = Vec::with_capacity(b * s * T_HD);
        let mut sin = Vec::with_capacity(b * s * T_HD);
        let mut pads = Vec::with_capacity(b);
        let mut base = vec![0i64; b];
        for (i, (e, pos)) in rows.iter().enumerate() {
            let pad = s - pos.len();
            pads.push(pad);
            for _ in 0..pad {
                self.embed_row(0, &mut x);
                self.mrope(0, 0, 0, &mut cos, &mut sin);
            }
            x.extend_from_slice(e);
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
        let decoder = &self.decoder;
        let mut bias = vec![0f32; b * s * s];
        for i in 0..b {
            let pad = pads[i];
            for q in 0..s {
                let row = &mut bias[(i * s + q) * s..(i * s + q + 1) * s];
                for (k, cell) in row.iter_mut().enumerate() {
                    let allow = (k <= q && k >= pad) || k == q;
                    if !allow {
                        *cell = neg;
                    }
                }
            }
        }

        let dk = self.dec_kind;
        // Device-resident KV where the EP has a device allocator (CUDA).
        let alloc = decoder.device_allocator()?;
        let mut past: Vec<DynValue> = Vec::with_capacity(self.n_kv);
        for _ in 0..self.n_kv {
            past.push(floats(dk, &[b, KV_HEADS, 0, T_HD], Vec::new())?);
        }
        let run = |inp: [&DynValue; 4],
                   past: &mut Vec<DynValue>,
                   total: usize|
         -> Result<Vec<u32>, VlmError> {
            let feeds: Vec<&DynValue> = self
                .dec_in
                .iter()
                .map(|d| match d {
                    DecIn::Embeds => inp[0],
                    DecIn::Cos => inp[1],
                    DecIn::Sin => inp[2],
                    DecIn::Bias => inp[3],
                    DecIn::Past(j) => &past[*j - 1],
                })
                .collect();
            let mut pre: Vec<Option<DynValue>> = vec![None];
            if let Some(a) = &alloc {
                for _ in 0..self.n_kv {
                    pre.push(Some(crate::tensor::alloc(
                        a,
                        dk,
                        &[b, KV_HEADS, total, T_HD],
                    )?));
                }
            }
            let mut out = decoder.run(&feeds, pre)?;
            drop(feeds);
            let next = argmax_tensor(&out[0], b, self.vocab)?;
            *past = out.split_off(1);
            Ok(next)
        };

        let inputs = [
            floats(dk, &[b, s, dm], x)?,
            floats(dk, &[b, s, T_HD], cos)?,
            floats(dk, &[b, s, T_HD], sin)?,
            floats(dk, &[b, 1, s, s], bias)?,
        ];
        let mut tok = run(
            [&inputs[0], &inputs[1], &inputs[2], &inputs[3]],
            &mut past,
            s,
        )?;
        drop(inputs);
        let max_new = caps.iter().copied().max().unwrap_or(DEFAULT_MAX_NEW_TOKENS) as usize;
        let mut out: Vec<Vec<u32>> = vec![Vec::new(); b];
        let mut done: Vec<bool> = caps.iter().map(|&c| c == 0).collect();
        let mut step_ids = vec![0usize; b];
        let mut total = s;
        for step in 0..max_new {
            for i in 0..b {
                if done[i] {
                    continue;
                }
                if tok[i] == EOS {
                    done[i] = true;
                } else {
                    out[i].push(tok[i]);
                    // Tokens past a row's own cap are discarded (ER:1916), so the row can stop.
                    if out[i].len() >= caps[i] as usize {
                        done[i] = true;
                    }
                }
            }
            if done.iter().all(|&d| d) || step + 1 == max_new {
                break;
            }
            total += 1;
            let mut cs = Vec::with_capacity(b * T_HD);
            let mut sn = Vec::with_capacity(b * T_HD);
            let mut nb = vec![0.0f32; b * total];
            for i in 0..b {
                step_ids[i] = if done[i] { 0 } else { tok[i] as usize };
                let p = base[i] + step as i64;
                self.mrope(p, p, p, &mut cs, &mut sn);
                nb[i * total..i * total + pads[i]].fill(neg);
            }
            let inputs = [
                self.embed_step(&step_ids)?,
                floats(dk, &[b, 1, T_HD], cs)?,
                floats(dk, &[b, 1, T_HD], sn)?,
                floats(dk, &[b, 1, 1, total], nb)?,
            ];
            tok = run(
                [&inputs[0], &inputs[1], &inputs[2], &inputs[3]],
                &mut past,
                total,
            )?;
        }
        Ok(out
            .into_iter()
            .zip(caps)
            .map(|(mut t, &cap)| {
                t.truncate(cap as usize);
                py_strip(&self.detok.decode(&t)).to_owned()
            })
            .collect())
    }

    /// Reads crops with one token cap each: sorted by (cap, area, index), batches of
    /// [`BATCH`], results in input order (spec §6.11).
    pub fn read_crops(&self, crops: &[&Rgb], caps: &[u32]) -> Result<Vec<String>, VlmError> {
        if caps.len() != crops.len() {
            return Err(VlmError::Config(format!(
                "{} token caps for {} crops",
                caps.len(),
                crops.len()
            )));
        }
        let mut order: Vec<usize> = (0..crops.len()).collect();
        let area = |i: usize| (crops[i].width * crops[i].height) as f64;
        order.sort_by(|&a, &b| {
            caps[a]
                .cmp(&caps[b])
                .then(area(a).total_cmp(&area(b)))
                .then(a.cmp(&b))
        });
        let mut texts = vec![String::new(); crops.len()];
        for batch in order.chunks(BATCH) {
            let bc: Vec<&Rgb> = batch.iter().map(|&i| crops[i]).collect();
            let bcaps: Vec<u32> = batch.iter().map(|&i| caps[i]).collect();
            for (&i, t) in batch.iter().zip(self.generate(&bc, &bcaps)?) {
                texts[i] = t;
            }
        }
        Ok(texts)
    }
}

impl Recognizer for PaddleManga {
    fn info(&self) -> &RecognizerInfo {
        &self.info
    }

    fn crop(&self, page: &Bgr, quad: &Quad, _vertical: bool) -> CropSet {
        CropSet::one(paddle_quad_crop(page, quad, LINE_MARGIN_EM))
    }

    fn second_crop(&self, page: &Bgr, quad: &Quad, _vertical: bool) -> Option<CropSet> {
        Some(CropSet::one(paddle_quad_crop(page, quad, SECOND_MARGIN_EM)))
    }

    fn read(&self, lines: &[CropSet], caps: Option<&[u32]>) -> Result<Vec<String>, VlmError> {
        read_flat(lines, caps, DEFAULT_MAX_NEW_TOKENS, |crops, caps| {
            self.read_crops(crops, caps)
        })
    }
}
