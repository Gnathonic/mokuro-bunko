//! hayai-nova over three AOTInductor packages (vision, decoder prefill, decoder step with
//! the KV cache as inputs). Host preprocessing is bunko-vlm's ONNX recognizer's (NaFlex
//! resize, patchify, position-table resize, projector gather, RoPE tables, masks); the
//! KV cache, embeddings and argmax stay on the device. Graphs are traced from the 0.5.2
//! torch modules under `torch.autocast` (`tools/torch_export`), so every precision reads
//! what 0.5.2 read on the same device.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bunko_vlm::Rgb;
use bunko_vlm::detok::Detokenizer;
use bunko_vlm::hayai::{
    BATCH, BOS, D_AXIS, EOS, MAX_NEW_TOKENS, NEG, PAD, PATCH, PATCH_DIM, check_budget, freqs,
    size_for_budget,
};
use bunko_vlm::npy::Npy;
use bunko_vlm::pyfmt::py_strip;
use bunko_vlm::resample::{Filter, aa_weights, resize};
use tch::{Kind, Tensor};

use crate::TorchError;
use crate::aoti::{Aoti, Placement, TPrec, dev_f32, dev_i64, host_bool, host_i64};
use crate::package::{PackageSet, Weights, split_decoder_out};

const BOS_I: i64 = BOS as i64;
const EOS_I: i64 = EOS as i64;
const PAD_I: i64 = PAD as i64;

/// The patches per crop the packages are compiled for (the vision graph's patch axis is
/// static). A smaller patch budget resizes the crop for it and leaves the rest of the
/// axis masked ([`check_budget`]).
pub const PACKAGE_BUDGET: usize = 512;

/// The host files of hayai-nova (the graphs come as a [`PackageSet`]).
pub struct HayaiFiles<'a> {
    pub pos_table: &'a Path,
    pub token_embeddings: &'a Path,
    pub tokenizer: &'a Path,
}

/// Resized position tables by (hp, wp) patch grid.
type PosCache = Mutex<HashMap<(usize, usize), Arc<Vec<f32>>>>;

/// Bound on cached resized position tables.
const POS_CACHE_MAX: usize = 64;

/// How often the GPU-resident I/O v2 decode loop polls whether every row has finished.
const SYNC_STRIDE: usize = 4;

/// Exact lookup table for `(v * ((1.0f64 / 255.0) as f32) - 0.5) / 0.5`.
const NORM_LUT: [f32; 256] = {
    let inv255 = (1.0f64 / 255.0) as f32;
    let mut lut = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = (i as f32 * inv255 - 0.5) / 0.5;
        i += 1;
    }
    lut
};

pub struct TorchHayai {
    vision: Aoti,
    prefill: Aoti,
    step: Aoti,
    io: u32,
    // The packages' shared weights (bound in place: kept alive with them). Declared
    // after the packages: dropping `Weights` frees their memory, once the packages are gone.
    _weights: Option<Weights>,
    dev: tch::Device,
    emb: Tensor,
    pos_grid: Vec<f32>,
    grid: usize,
    pos_dim: usize,
    pos_cache: PosCache,
    d_model: i64,
    detok: Detokenizer,
    /// The crops' patch budget (at most [`PACKAGE_BUDGET`]).
    budget: usize,
    text_cos: Tensor,
    text_sin: Tensor,
    gpu_lock: Mutex<()>,
}

// SAFETY: every tensor field is read-only after load and only used under `gpu_lock`
// (libtorch tensors are reference-counted handles; reads from several threads are fine).
unsafe impl Send for TorchHayai {}
unsafe impl Sync for TorchHayai {}

impl TorchHayai {
    pub fn load(
        pkgs: PackageSet,
        files: &HayaiFiles<'_>,
        _prec: TPrec,
        at: Placement,
        budget: usize,
    ) -> Result<Self, TorchError> {
        check_budget(budget, PACKAGE_BUDGET).map_err(TorchError::Arg)?;
        let dev = at.dev;
        if let Some(sp) = pkgs.metadata("bunko.special") {
            let v: serde_json::Value = serde_json::from_str(&sp)
                .map_err(|e| TorchError::Load(format!("bad bunko.special: {e}")))?;
            if v["eos"] != EOS_I || v["pad"] != PAD_I {
                return Err(TorchError::Load(format!(
                    "the package's special tokens {sp} are not hayai-nova's"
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
        let pos = Npy::load(files.pos_table)?;
        let (np, pos_dim) = match pos.shape[..] {
            [a, b] => (a, b),
            _ => return Err(TorchError::Load("pos_table is not 2-D".into())),
        };
        let grid = (np as f64).sqrt() as usize;
        if grid * grid != np {
            return Err(TorchError::Load(format!(
                "pos_table has {np} rows, not a square"
            )));
        }
        let pos_grid = pos.into_f32()?;
        let e = Npy::load(files.token_embeddings)?;
        let (vocab, d_model) = match e.shape[..] {
            [a, b] => (a as i64, b as i64),
            _ => return Err(TorchError::Load("token_embeddings is not 2-D".into())),
        };
        let emb = dev_f32(&e.into_f32()?, &[vocab, d_model], dev);
        let detok = Detokenizer::from_file(files.tokenizer)?;
        let f = freqs();
        let mut tc = Vec::new();
        let mut ts = Vec::new();
        for n in 0..=MAX_NEW_TOKENS {
            for _ in 0..2 {
                for fi in f {
                    tc.push((n as f32 * fi).cos());
                    ts.push((n as f32 * fi).sin());
                }
            }
        }
        let rows = (MAX_NEW_TOKENS + 1) as i64;
        // Pre-expand to [rows, BATCH, 1, D_AXIS] once so each decode step takes a
        // zero-copy contiguous `narrow(0, 0, b)` view without `.expand().contiguous()`.
        let text_cos = dev_f32(&tc, &[rows, 1, 1, D_AXIS as i64], dev)
            .expand([rows, BATCH as i64, 1, D_AXIS as i64], false)
            .contiguous();
        let text_sin = dev_f32(&ts, &[rows, 1, 1, D_AXIS as i64], dev)
            .expand([rows, BATCH as i64, 1, D_AXIS as i64], false)
            .contiguous();
        Ok(Self {
            vision,
            prefill,
            step,
            io,
            _weights: weights,
            dev,
            emb,
            pos_grid,
            grid,
            pos_dim,
            pos_cache: Mutex::new(HashMap::new()),
            d_model,
            detok,
            budget,
            text_cos,
            text_sin,
            gpu_lock: Mutex::new(()),
        })
    }

    pub fn batch(&self) -> usize {
        BATCH
    }

    /// The resized position table for an (hp, wp) patch grid, `(hp*wp, 768)`.
    fn pos_for(&self, hp: usize, wp: usize) -> Arc<Vec<f32>> {
        if let Some(v) = self
            .pos_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(hp, wp))
        {
            return Arc::clone(v);
        }
        let (g, d) = (self.grid, self.pos_dim);
        let wy = aa_weights(g, hp);
        let wx = aa_weights(g, wp);
        let mut r = vec![0f32; hp * wp * d];
        for h in 0..hp {
            for w in 0..wp {
                let out = &mut r[(h * wp + w) * d..(h * wp + w + 1) * d];
                for y in 0..g {
                    let a = wy[h * g + y];
                    if a == 0.0 {
                        continue;
                    }
                    for x in 0..g {
                        let b = wx[w * g + x];
                        if b == 0.0 {
                            continue;
                        }
                        let row = &self.pos_grid[(y * g + x) * d..(y * g + x + 1) * d];
                        for (o, &gv) in out.iter_mut().zip(row) {
                            *o += a * gv * b;
                        }
                    }
                }
            }
        }
        let r = Arc::new(r);
        let mut cache = self.pos_cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.len() >= POS_CACHE_MAX {
            cache.clear();
        }
        cache.insert((hp, wp), Arc::clone(&r));
        r
    }

    /// The text RoPE rows of decode `step` for a batch of `bi` crops, `[bi, 1, D_AXIS]`:
    /// a view of the tables pre-expanded to [`BATCH`] rows, or the one row expanded
    /// when a caller passes more crops than that (any batch the graph takes works, as
    /// before the tables were pre-expanded).
    fn text_rope(&self, step: usize, bi: i64) -> (Tensor, Tensor) {
        let row = |t: &Tensor| {
            let r = t.get(step as i64);
            if bi <= BATCH as i64 {
                r.narrow(0, 0, bi)
            } else {
                r.narrow(0, 0, 1)
                    .expand([bi, 1, D_AXIS as i64], false)
                    .contiguous()
            }
        };
        (row(&self.text_cos), row(&self.text_sin))
    }

    /// Returns generated token ids per crop (EOS_I/PAD_I removed).
    pub fn generate_ids(&self, crops: &[&Rgb]) -> Result<Vec<Vec<u32>>, TorchError> {
        let b = crops.len();
        // The graphs' patch axis; a crop fills at most `budget` of it, the rest is masked.
        let p = PACKAGE_BUDGET;
        let budget = self.budget;
        let pd = self.pos_dim;
        let dev = self.dev;
        // §5.3 preprocessing (bunko-vlm hayai.rs, verbatim), one crop per task: the
        // resize + patchify and the position-table rows of a crop only touch that crop's
        // slices, so the crops run in parallel and the bytes are the same as in order.
        let mut pv = vec![0f32; b * p * PATCH_DIM];
        let mut pmask = vec![0f32; b * p];
        let mut pos = vec![0f32; b * p * pd];
        let mut shapes = vec![(0usize, 0usize); b];
        let tasks: Vec<_> = crops
            .iter()
            .zip(pv.chunks_mut(p * PATCH_DIM))
            .zip(pmask.chunks_mut(p))
            .zip(pos.chunks_mut(p * pd))
            .zip(shapes.iter_mut())
            .collect();
        crate::par::for_each(tasks, |((((crop, pv), pmask), pos), shape)| {
            let (th, tw) = size_for_budget(crop.height, crop.width, budget);
            let img = resize(crop, tw, th, Filter::Bilinear);
            let (hp, wp) = (th / PATCH, tw / PATCH);
            for py in 0..hp {
                for px in 0..wp {
                    let base = (py * wp + px) * PATCH_DIM;
                    let dst_patch = &mut pv[base..base + PATCH_DIM];
                    for iy in 0..PATCH {
                        let s0 = ((py * PATCH + iy) * tw + px * PATCH) * 3;
                        let src_row = &img.data[s0..s0 + PATCH * 3];
                        let dst_row = &mut dst_patch[iy * PATCH * 3..(iy + 1) * PATCH * 3];
                        for (o, &v) in dst_row.iter_mut().zip(src_row) {
                            *o = NORM_LUT[usize::from(v)];
                        }
                    }
                }
            }
            pmask[..hp * wp].fill(1.0);
            let r = self.pos_for(hp, wp);
            let n = hp * wp;
            pos[..n * pd].copy_from_slice(&r);
            for k in n..p {
                pos[k * pd..(k + 1) * pd].copy_from_slice(&r[..pd]);
            }
            *shape = (hp, wp);
        });
        let outs: Vec<(usize, usize, usize, usize)> = shapes
            .iter()
            .map(|&(hp, wp)| (hp, wp, hp.div_ceil(2), wp.div_ceil(2)))
            .collect();
        let m = outs.iter().map(|o| o.2 * o.3).max().unwrap_or(0);
        let mut gather = vec![0i64; b * m * 4];
        let mut tok_valid = vec![0f32; b * m];
        let mut valid = vec![0usize; b];
        for (i, &(hp, wp, ho, wo)) in outs.iter().enumerate() {
            for t in 0..ho * wo {
                let (y, x) = (t / wo, t % wo);
                for (k, (dy, dx)) in [(0, 0), (0, 1), (1, 0), (1, 1)].into_iter().enumerate() {
                    gather[(i * m + t) * 4 + k] =
                        ((2 * y + dy).min(hp - 1) * wp + (2 * x + dx).min(wp - 1)) as i64;
                }
                tok_valid[i * m + t] = 1.0;
            }
            valid[i] = ho * wo;
        }
        let l0 = m + 1;
        let key_bias: Vec<f32> = (0..b)
            .flat_map(|i| (0..m).map(move |j| (i, j)))
            .map(|(i, j)| if j >= valid[i] { NEG } else { 0.0 })
            .collect();
        let mut mask = vec![0f32; b * l0 * l0];
        for i in 0..b {
            let mi = &mut mask[i * l0 * l0..(i + 1) * l0 * l0];
            for q in 0..l0 {
                if q < m {
                    mi[q * l0 + m] = NEG;
                }
                for j in 0..m {
                    mi[q * l0 + j] += key_bias[i * m + j];
                }
            }
        }
        let f = freqs();
        let mut cos = vec![1f32; b * l0 * D_AXIS];
        let mut sin = vec![0f32; b * l0 * D_AXIS];
        let mut y_cos = Vec::new();
        let mut y_sin = Vec::new();
        let mut x_cos = Vec::new();
        let mut x_sin = Vec::new();
        for (i, &(_, _, ho, wo)) in outs.iter().enumerate() {
            y_cos.clear();
            y_sin.clear();
            for y in 0..ho {
                let yf = y as f32;
                for &fk in &f {
                    let a = yf * fk;
                    y_cos.push(a.cos());
                    y_sin.push(a.sin());
                }
            }
            x_cos.clear();
            x_sin.clear();
            for x in 0..wo {
                let xf = x as f32;
                for &fk in &f {
                    let a = xf * fk;
                    x_cos.push(a.cos());
                    x_sin.push(a.sin());
                }
            }
            for t in 0..(ho * wo).min(m) {
                let (y, x) = (t / wo, t % wo);
                let row = (i * l0 + t) * D_AXIS;
                cos[row..row + 16].copy_from_slice(&y_cos[y * 16..(y + 1) * 16]);
                sin[row..row + 16].copy_from_slice(&y_sin[y * 16..(y + 1) * 16]);
                cos[row + 16..row + 32].copy_from_slice(&x_cos[x * 16..(x + 1) * 16]);
                sin[row + 16..row + 32].copy_from_slice(&x_sin[x * 16..(x + 1) * 16]);
            }
        }

        let _g = self.gpu_lock.lock().unwrap_or_else(|p| p.into_inner());
        let _ng = tch::no_grad_guard();
        let (bi, pi, mi, dm) = (b as i64, p as i64, m as i64, self.d_model);
        let vis = self.vision.run(&[
            &dev_f32(&pv, &[bi, pi, PATCH_DIM as i64], dev),
            &dev_f32(&pmask, &[bi, pi], dev),
            &dev_f32(&pos, &[bi, pi, pd as i64], dev),
            &dev_i64(&gather, &[bi, mi, 4], dev),
            &dev_f32(&tok_valid, &[bi, mi], dev),
        ])?;
        let vis = vis[0].to_kind(Kind::Float);
        let bos = self
            .emb
            .get(BOS_I)
            .view([1, 1, dm])
            .expand([bi, 1, dm], false);
        let x = Tensor::cat(&[vis, bos], 1).contiguous();
        let l0i = l0 as i64;
        let out = self.prefill.run(&[
            &x,
            &dev_f32(&mask, &[bi, 1, l0i, l0i], dev),
            &dev_f32(&cos, &[bi, l0i, D_AXIS as i64], dev),
            &dev_f32(&sin, &[bi, l0i, D_AXIS as i64], dev),
        ])?;
        let (first, mut live_t, mut past) = split_decoder_out(out, self.io)?;
        let mut seqlen = l0;
        let kb = dev_f32(&key_bias, &[bi, mi], dev);
        // Pre-allocate full step attention mask [b, l0 + MAX_NEW_TOKENS] once on device.
        let step_mask = Tensor::zeros([bi, (l0 + MAX_NEW_TOKENS) as i64], (Kind::Float, dev));
        step_mask.narrow(1, 0, mi).copy_(&kb);
        drop(kb);

        if self.io >= 2 {
            // I/O v2: keep token ids and live mask on device throughout decode, polling
            // `live.any()` every `SYNC_STRIDE` steps and doing one D2H transfer at the end.
            let mut nxt_t = first;
            let mut cols: Vec<Tensor> = Vec::with_capacity(MAX_NEW_TOKENS);
            cols.push(nxt_t.shallow_clone());
            for step in 1..MAX_NEW_TOKENS {
                if crate::runtime::shutting_down() {
                    return Err(TorchError::Run("the process is exiting".into()));
                }
                if (step == 1 || step % SYNC_STRIDE == 0)
                    && let Some(l) = &live_t
                    && !host_bool(&l.any()).unwrap_or(true)
                {
                    break;
                }
                let xs = self.emb.index_select(0, &nxt_t).view([bi, 1, dm]);
                let ms = step_mask
                    .narrow(1, 0, (seqlen + 1) as i64)
                    .contiguous()
                    .view([bi, 1, 1, (seqlen + 1) as i64]);
                let (cs, sn) = self.text_rope(step, bi);
                let mut ins: Vec<&Tensor> = Vec::with_capacity(5 + past.len());
                ins.push(&xs);
                ins.push(&ms);
                ins.push(&cs);
                ins.push(&sn);
                if let Some(l) = &live_t {
                    ins.push(l);
                }
                ins.extend(past.iter());
                let out = self.step.run(&ins)?;
                drop(ins);
                let (got, lt, p) = split_decoder_out(out, self.io)?;
                (live_t, past) = (lt, p);
                seqlen += 1;
                cols.push(got.shallow_clone());
                nxt_t = got;
            }
            let n_steps = cols.len();
            let flat = host_i64(&Tensor::stack(&cols, 1).reshape([-1]))?;
            return Ok((0..b)
                .map(|i| {
                    let mut out = Vec::new();
                    for &t in &flat[i * n_steps..(i + 1) * n_steps] {
                        if t == EOS_I || t == PAD_I {
                            break;
                        }
                        out.push(t as u32);
                    }
                    out
                })
                .collect());
        }

        // Legacy I/O v1 fallback (host-tracked live mask).
        let mut nxt = host_i64(&first)?;
        let mut toks: Vec<Vec<u32>> = nxt.iter().map(|&t| vec![t as u32]).collect();
        let mut live: Vec<bool> = nxt.iter().map(|&t| t != EOS_I && t != PAD_I).collect();
        for step in 1..MAX_NEW_TOKENS {
            if crate::runtime::shutting_down() {
                return Err(TorchError::Run("the process is exiting".into()));
            }
            if !live.iter().any(|&l| l) {
                break;
            }
            let ids = dev_i64(&nxt, &[bi], dev);
            let xs = self.emb.index_select(0, &ids).view([bi, 1, dm]);
            let ms = step_mask
                .narrow(1, 0, (seqlen + 1) as i64)
                .contiguous()
                .view([bi, 1, 1, (seqlen + 1) as i64]);
            let (cs, sn) = self.text_rope(step, bi);
            let mut ins: Vec<&Tensor> = Vec::with_capacity(4 + past.len());
            ins.push(&xs);
            ins.push(&ms);
            ins.push(&cs);
            ins.push(&sn);
            ins.extend(past.iter());
            let out = self.step.run(&ins)?;
            drop(ins);
            let (got, _lt, p) = split_decoder_out(out, self.io)?;
            past = p;
            seqlen += 1;
            let got = host_i64(&got)?;
            for i in 0..b {
                nxt[i] = if live[i] { got[i] } else { PAD_I };
                if live[i] {
                    toks[i].push(nxt[i] as u32);
                }
                live[i] = live[i] && nxt[i] != EOS_I && nxt[i] != PAD_I;
            }
        }
        Ok(toks
            .into_iter()
            .map(|t| {
                t.into_iter()
                    .filter(|&t| t as i64 != EOS_I && t as i64 != PAD_I)
                    .collect()
            })
            .collect())
    }

    pub fn read_crops(&self, crops: &[&Rgb]) -> Result<Vec<String>, TorchError> {
        let mut out = Vec::with_capacity(crops.len());
        for chunk in crops.chunks(BATCH) {
            for ids in self.generate_ids(chunk)? {
                out.push(py_strip(&self.detok.decode(&ids)).to_owned());
            }
        }
        Ok(out)
    }
}
