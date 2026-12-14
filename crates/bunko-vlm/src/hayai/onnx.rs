//! hayai-nova on ONNX Runtime (feature `onnx-vlm`; deferred in 0.7, see
//! `docs/rust-port/TORCH-BACKEND.md`). Host side of the exported graphs: NaFlex
//! preprocessing (Pillow bilinear to the patch budget), the position-table resize,
//! projector gather indices, interleaved-pair RoPE tables, masks, and the greedy decode
//! loop of `nova_generate` (ER:1644) with the KV cache passed from one step to the next as
//! ONNX Runtime values.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ort::value::DynValue;

use super::{
    BATCH, BOS, D_AXIS, EOS, HEAD_DIM, HayaiAssets, KV_HEADS, MAX_NEW_TOKENS, NEG, PAD, PATCH,
    PATCH_DIM, REPO, REVISION, VISION_REPO, VISION_REVISION, freqs, size_for_budget,
};
use crate::crop::{Quad, hayai_line_crops};
use crate::detok::Detokenizer;
use crate::image::{Bgr, Rgb};
use crate::npy::Npy;
use crate::pyfmt::py_strip;
use crate::resample::{Filter, aa_weights, resize};
use crate::runtime::{SessionFactory, SessionOptions, SharedSession};
use crate::tensor::{FloatKind, argmax_tensor, floats, i64s, to_f32};
use crate::{CropSet, Precision, Recognizer, RecognizerInfo, VlmError, read_flat};

type PosCache = Mutex<HashMap<(usize, usize), Arc<Vec<f32>>>>;

/// Bound on cached resized position tables (most grids repeat across pages).
const POS_CACHE_MAX: usize = 32;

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

/// Builds prefill 2-D vision RoPE + BOS text RoPE tables with hoisted row/col trig.
pub(super) fn prefill_rope(
    outs: &[(usize, usize, usize, usize)],
    l0: usize,
    m: usize,
    text_cos: &[f32],
    text_sin: &[f32],
) -> (Vec<f32>, Vec<f32>) {
    let b = outs.len();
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
        y_cos.reserve(ho * 16);
        y_sin.reserve(ho * 16);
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
        x_cos.reserve(wo * 16);
        x_sin.reserve(wo * 16);
        for x in 0..wo {
            let xf = x as f32;
            for &fk in &f {
                let a = xf * fk;
                x_cos.push(a.cos());
                x_sin.push(a.sin());
            }
        }
        let lim = (ho * wo).min(m);
        for t in 0..lim {
            let (y, x) = (t / wo, t % wo);
            let row = (i * l0 + t) * D_AXIS;
            cos[row..row + 16].copy_from_slice(&y_cos[y * 16..(y + 1) * 16]);
            sin[row..row + 16].copy_from_slice(&y_sin[y * 16..(y + 1) * 16]);
            cos[row + 16..row + 32].copy_from_slice(&x_cos[x * 16..(x + 1) * 16]);
            sin[row + 16..row + 32].copy_from_slice(&x_sin[x * 16..(x + 1) * 16]);
        }
        let row = (i * l0 + m) * D_AXIS;
        cos[row..row + D_AXIS].copy_from_slice(&text_cos[..D_AXIS]);
        sin[row..row + D_AXIS].copy_from_slice(&text_sin[..D_AXIS]);
    }
    (cos, sin)
}

/// Which decoder input a graph slot is.
#[derive(Clone, Copy, Debug)]
enum DecIn {
    Embeds,
    Mask,
    Cos,
    Sin,
    /// past KV, fed from decoder output `.0`
    Past(usize),
}

/// The hayai-nova recognizer. One instance (two sessions) serves every thread.
pub struct HayaiNova {
    vision: SharedSession,
    /// The exported decoder; None when the GPU-resident graphs replace it.
    decoder: Option<SharedSession>,
    gpu: Option<super::gpu::GpuDecode>,
    vis_in: Vec<&'static str>,
    vis_kind: FloatKind,
    /// Crops per vision-graph run on a GPU ([`HayaiNova::set_gpu_vision_rows`]).
    gpu_vision_rows: usize,
    dec_kind: FloatKind,
    dec_in: Vec<DecIn>,
    n_kv: usize,
    pos_grid: Vec<f32>,
    grid: usize,
    pos_dim: usize,
    pos_cache: PosCache,
    pub(super) emb: Vec<f32>,
    pub(super) d_model: usize,
    vocab: usize,
    pub(super) detok: Detokenizer,
    budget: usize,
    pub(super) text_cos: Vec<f32>,
    pub(super) text_sin: Vec<f32>,
    info: RecognizerInfo,
}

impl std::fmt::Debug for HayaiNova {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HayaiNova")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// Crops per vision-graph run on the CPU. The vision working set grows with the crops
/// of a run (SigLIP2 attention scores over up to 512 patches, 12 heads, per crop) and
/// the CPU arena keeps its high-water mark: 16-crop runs left hayai-nova at 3.25 GB
/// peak RSS, 4-crop runs at 1.9 GB, at the same speed (20-page volume, fp32). Rows are
/// independent (each crop attends to its own patches, and every run keeps the batch's
/// token count `m`), so the output is byte-identical. GPUs keep whole batches.
const VISION_ROWS_CPU: usize = 4;

impl HayaiNova {
    /// Loads both graphs and the host tables. `budget` is `max_num_patches` (256, 384, 512).
    pub fn load(
        factory: &dyn SessionFactory,
        assets: &HayaiAssets,
        opts: &SessionOptions,
        budget: usize,
    ) -> Result<Self, VlmError> {
        if !(16..=4096).contains(&budget) {
            return Err(VlmError::Config(format!(
                "patch budget {budget} out of range"
            )));
        }
        let gpu_graphs = match opts.device {
            crate::Device::Gpu(_) => assets.gpu.as_ref(),
            crate::Device::Cpu => None,
        };
        let vision = factory.open(gpu_graphs.map_or(&assets.vision, |g| &g.vision), opts)?;

        let mut vis_in = Vec::new();
        for n in vision.input_names() {
            vis_in.push(match n {
                "pixel_values" => "pixel_values",
                "pixel_mask" => "pixel_mask",
                "pos" => "pos",
                "gather_idx" => "gather_idx",
                "tok_valid" => "tok_valid",
                other => {
                    return Err(VlmError::Asset(format!(
                        "hayai vision: unknown input {other}"
                    )));
                }
            });
        }
        let vis_kind = FloatKind::of(vision.input_type(0), "hayai vision input")?;

        let (decoder, gpu, dec_in, n_kv, dec_kind) = match gpu_graphs {
            Some(g) => {
                let d = super::gpu::GpuDecode::load(factory, &g.decoder, opts)?;
                let kind = d.kind();
                (None, Some(d), Vec::new(), 0, kind)
            }
            None => {
                let decoder = factory.open(&assets.decoder, opts)?;
                let outs: Vec<String> = decoder.output_names().map(str::to_owned).collect();
                let mut dec_in = Vec::new();
                for n in decoder.input_names() {
                    dec_in.push(match n {
                        "embeds" => DecIn::Embeds,
                        "mask" => DecIn::Mask,
                        "cos" => DecIn::Cos,
                        "sin" => DecIn::Sin,
                        p if p.starts_with("past_") => {
                            let want = p.replacen("past_", "present_", 1);
                            let j = outs.iter().position(|o| *o == want).ok_or_else(|| {
                                VlmError::Asset(format!("hayai decoder: no output {want}"))
                            })?;
                            DecIn::Past(j)
                        }
                        other => {
                            return Err(VlmError::Asset(format!(
                                "hayai decoder: unknown input {other}"
                            )));
                        }
                    });
                }
                let n_kv = dec_in
                    .iter()
                    .filter(|d| matches!(d, DecIn::Past(_)))
                    .count();
                let dec_kind = FloatKind::of(decoder.input_type(0), "hayai decoder input")?;
                if outs.first().map(String::as_str) != Some("logits") {
                    return Err(VlmError::Asset(
                        "hayai decoder: first output is not logits".into(),
                    ));
                }
                (Some(decoder), None, dec_in, n_kv, dec_kind)
            }
        };

        let pos = Npy::load(&assets.pos_table)?;
        let (np, pos_dim) = match pos.shape[..] {
            [a, b] => (a, b),
            _ => return Err(VlmError::Asset("pos_table is not 2-D".into())),
        };
        let grid = (np as f64).sqrt() as usize;
        if grid * grid != np {
            return Err(VlmError::Asset(format!(
                "pos_table has {np} rows, not a square"
            )));
        }
        let pos_grid = pos.into_f32()?;
        let emb = Npy::load(&assets.token_embeddings)?;
        let (vocab, d_model) = match emb.shape[..] {
            [a, b] => (a, b),
            _ => return Err(VlmError::Asset("token_embeddings is not 2-D".into())),
        };
        let emb = emb.into_f32()?;
        let detok = Detokenizer::from_file(&assets.tokenizer)?;

        let f = freqs();
        let mut text_cos = Vec::with_capacity((MAX_NEW_TOKENS + 1) * D_AXIS);
        let mut text_sin = Vec::with_capacity((MAX_NEW_TOKENS + 1) * D_AXIS);
        for n in 0..=MAX_NEW_TOKENS {
            for _half in 0..2 {
                for fi in f {
                    let a = n as f32 * fi;
                    text_cos.push(a.cos());
                    text_sin.push(a.sin());
                }
            }
        }

        let precision = match vis_kind {
            FloatKind::F32 => Precision::Fp32,
            FloatKind::F16 => Precision::Fp16,
        };
        let info = RecognizerInfo {
            engine: "hayai-nova",
            recognizer: REPO,
            repos: vec![(REPO, REVISION), (VISION_REPO, VISION_REVISION)],
            precision,
            device: opts.device,
            second_read: false,
            token_caps: false,
            default_max_tokens: MAX_NEW_TOKENS as u32,
            batch: BATCH,
            patch_budget: Some(budget as u32),
        };
        tracing::info!(
            device = %opts.device, %precision, budget, vision_inputs = ?vis_in, kv = n_kv,
            "hayai-nova loaded"
        );
        Ok(Self {
            vision,
            decoder,
            gpu,
            vis_in,
            vis_kind,
            gpu_vision_rows: BATCH,
            dec_kind,
            dec_in,
            n_kv,
            pos_grid,
            grid,
            pos_dim,
            pos_cache: Mutex::new(HashMap::new()),
            emb,
            d_model,
            vocab,
            detok,
            budget,
            text_cos,
            text_sin,
            info,
        })
    }

    /// Crops per vision-graph run on a GPU (default: the whole batch). The vision
    /// working set grows with it (attention scores over 512 patches per crop): a 4 GB
    /// card wants 4. Rows are independent, so the texts do not change.
    pub fn set_gpu_vision_rows(&mut self, rows: usize) {
        self.gpu_vision_rows = rows.clamp(1, BATCH);
    }

    /// The resized position table for an (hp, wp) patch grid, `(hp*wp, 768)` (spec §5.4).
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

    /// One generation call over up to [`BATCH`] crops; texts stripped, in order.
    fn generate(&self, crops: &[&Rgb]) -> Result<Vec<String>, VlmError> {
        // `_webgpu`: the WebGPU lock from the vision run on (see `vision_tokens`), held
        // across every device tensor of this call and dropped last.
        let (vis, outs, valid, m, _webgpu) = self.vision_tokens(crops)?;
        match &self.gpu {
            Some(g) => g.decode(self, crops.len(), vis, &outs, &valid, m),
            None => self.decode(crops.len(), vis, &outs, &valid, m),
        }
    }

    /// §5.3–§5.6: preprocessing and the vision graph. Returns the vision tokens (b, m, d),
    /// each crop's (hp, wp, ho, wo) grid, its valid token count and m.
    #[allow(clippy::type_complexity)]
    fn vision_tokens(
        &self,
        crops: &[&Rgb],
    ) -> Result<
        (
            Vec<f32>,
            Vec<(usize, usize, usize, usize)>,
            Vec<usize>,
            usize,
            Option<crate::runtime::WebGpuGuard>,
        ),
        VlmError,
    > {
        let b = crops.len();
        let p = self.budget;
        let dm = self.d_model;
        let pd = self.pos_dim;

        // §5.3–§5.5 shapes & resizing first (small u8 RGBs; done before WebGPU lock so
        // another engine thread can prepare its batch while the GPU runs).
        let mut resized = Vec::with_capacity(b);
        let mut outs = Vec::with_capacity(b);
        let mut valid = Vec::with_capacity(b);
        for crop in crops {
            let (th, tw) = size_for_budget(crop.height, crop.width, p);
            let img = resize(crop, tw, th, Filter::Bilinear);
            let (hp, wp) = (th / PATCH, tw / PATCH);
            let (ho, wo) = (hp.div_ceil(2), wp.div_ceil(2));
            resized.push((img, th, tw));
            outs.push((hp, wp, ho, wo));
            valid.push(ho * wo);
        }
        let m = valid.iter().copied().max().unwrap_or(0);

        // vision graph, in row chunks (see `VISION_ROWS_CPU`): building pixel_values, pos,
        // and gather per chunk cuts peak host working set 4x on CPU and avoids slice clones.
        // WebGPU: one context per process, not thread-safe (see `runtime::WebGpuGuard`).
        let webgpu = (self.vision.provider() == crate::runtime::Provider::WebGpu)
            .then(crate::runtime::WebGpuGuard::lock);
        let vk = self.vis_kind;
        let chunk = match self.info.device {
            crate::Device::Cpu => VISION_ROWS_CPU,
            crate::Device::Gpu(_) => self.gpu_vision_rows,
        }
        .clamp(1, b.max(1));
        let mut vis: Vec<f32> = Vec::with_capacity(b * m * dm);
        for r0 in (0..b).step_by(chunk) {
            let r1 = (r0 + chunk).min(b);
            let n = r1 - r0;
            let mut pv = vec![0f32; n * p * PATCH_DIM];
            let mut pmask = vec![0f32; n * p];
            let mut pos = vec![0f32; n * p * pd];
            let mut gather = vec![0i64; n * m * 4];
            let mut tok_valid = vec![0f32; n * m];
            for local in 0..n {
                let idx = r0 + local;
                let (ref img, _th, tw) = resized[idx];
                let (hp, wp, ho, wo) = outs[idx];
                for py in 0..hp {
                    for px in 0..wp {
                        let patch = py * wp + px;
                        let base = (local * p + patch) * PATCH_DIM;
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
                let n_patches = hp * wp;
                pmask[local * p..local * p + n_patches].fill(1.0);
                let r = self.pos_for(hp, wp);
                let pdst = &mut pos[local * p * pd..(local + 1) * p * pd];
                pdst[..n_patches * pd].copy_from_slice(&r);
                for k in n_patches..p {
                    pdst[k * pd..(k + 1) * pd].copy_from_slice(&r[..pd]);
                }
                for t in 0..ho * wo {
                    let (y, x) = (t / wo, t % wo);
                    let gbase = (local * m + t) * 4;
                    let y0 = (2 * y).min(hp - 1) * wp;
                    let y1 = (2 * y + 1).min(hp - 1) * wp;
                    let x0 = (2 * x).min(wp - 1);
                    let x1 = (2 * x + 1).min(wp - 1);
                    gather[gbase] = (y0 + x0) as i64;
                    gather[gbase + 1] = (y0 + x1) as i64;
                    gather[gbase + 2] = (y1 + x0) as i64;
                    gather[gbase + 3] = (y1 + x1) as i64;
                    tok_valid[local * m + t] = 1.0;
                }
            }
            let mut pv = Some(pv);
            let mut pmask = Some(pmask);
            let mut pos = Some(pos);
            let mut gather = Some(gather);
            let mut tok_valid = Some(tok_valid);
            let mut feeds: Vec<DynValue> = Vec::with_capacity(5);
            for name in &self.vis_in {
                feeds.push(match *name {
                    "pixel_values" => {
                        floats(vk, &[n, p, PATCH_DIM], pv.take().unwrap_or_default())?
                    }
                    "pixel_mask" => floats(vk, &[n, p], pmask.take().unwrap_or_default())?,
                    "pos" => floats(vk, &[n, p, pd], pos.take().unwrap_or_default())?,
                    "gather_idx" => i64s(&[n, m, 4], gather.take().unwrap_or_default())?,
                    _ => floats(vk, &[n, m], tok_valid.take().unwrap_or_default())?,
                });
            }
            let refs: Vec<&DynValue> = feeds.iter().collect();
            vis.extend(to_f32(&self.vision.run(&refs, Vec::new())?[0])?);
        }
        drop(resized);
        if vis.len() != b * m * dm {
            return Err(VlmError::Runtime(format!(
                "vision returned {} values, expected {}",
                vis.len(),
                b * m * dm
            )));
        }

        Ok((vis, outs, valid, m, webgpu))
    }

    /// §5.7–§5.9 on the exported decoder: prefill, then the greedy loop with the KV cache
    /// passed from step to step.
    fn decode(
        &self,
        b: usize,
        vis: Vec<f32>,
        outs: &[(usize, usize, usize, usize)],
        valid: &[usize],
        m: usize,
    ) -> Result<Vec<String>, VlmError> {
        let dm = self.d_model;
        let decoder = self
            .decoder
            .as_ref()
            .ok_or_else(|| VlmError::Runtime("hayai decoder not loaded".into()))?;
        // §5.7/§5.8 prefill inputs
        let l0 = m + 1;
        let mut x = vec![0f32; b * l0 * dm];
        let bos = &self.emb[BOS as usize * dm..(BOS as usize + 1) * dm];
        for i in 0..b {
            x[i * l0 * dm..(i * l0 + m) * dm].copy_from_slice(&vis[i * m * dm..(i + 1) * m * dm]);
            x[(i * l0 + m) * dm..(i * l0 + m + 1) * dm].copy_from_slice(bos);
        }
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
        let (cos, sin) = prefill_rope(outs, l0, m, &self.text_cos, &self.text_sin);

        let dk = self.dec_kind;
        let mut past: Vec<DynValue> = Vec::with_capacity(self.n_kv);
        for _ in 0..self.n_kv {
            past.push(floats(dk, &[b, KV_HEADS, 0, HEAD_DIM], Vec::new())?);
        }
        // Device-resident KV for CUDA only: on WebGPU this loop's growing presents are
        // left to ONNX Runtime (the GPU-resident graphs in `gpu.rs` replace it there).
        let alloc = if decoder.provider() == crate::runtime::Provider::WebGpu {
            None
        } else {
            decoder.device_allocator()?
        };
        let mut seqlen = 0usize; // past length
        let mut step_in = (
            floats(dk, &[b, l0, dm], x)?,
            floats(dk, &[b, 1, l0, l0], mask)?,
            floats(dk, &[b, l0, D_AXIS], cos)?,
            floats(dk, &[b, l0, D_AXIS], sin)?,
        );
        let mut s = l0;
        let run_step = |inp: &(DynValue, DynValue, DynValue, DynValue),
                        past: &mut Vec<DynValue>,
                        seqlen: usize,
                        s: usize|
         -> Result<Vec<u32>, VlmError> {
            let feeds: Vec<&DynValue> = self
                .dec_in
                .iter()
                .map(|d| match d {
                    DecIn::Embeds => &inp.0,
                    DecIn::Mask => &inp.1,
                    DecIn::Cos => &inp.2,
                    DecIn::Sin => &inp.3,
                    DecIn::Past(j) => &past[*j - 1],
                })
                .collect();
            let mut pre: Vec<Option<DynValue>> = vec![None];
            if let Some(a) = &alloc {
                for _ in 0..self.n_kv {
                    pre.push(Some(crate::tensor::alloc(
                        a,
                        dk,
                        &[b, KV_HEADS, seqlen + s, HEAD_DIM],
                    )?));
                }
            }
            let mut out = decoder.run(&feeds, pre)?;
            drop(feeds);
            let next = argmax_tensor(&out[0], b, self.vocab)?;
            *past = out.split_off(1);
            Ok(next)
        };

        // the greedy loop (§5.9)
        let mut nxt = run_step(&step_in, &mut past, seqlen, s)?;
        seqlen += s;
        let mut toks: Vec<Vec<u32>> = nxt.iter().map(|&t| vec![t]).collect();
        let mut live: Vec<bool> = nxt.iter().map(|&t| t != EOS && t != PAD).collect();
        s = 1;
        for step in 1..MAX_NEW_TOKENS {
            if !live.iter().any(|&l| l) {
                break;
            }
            let mut xs = Vec::with_capacity(b * dm);
            for &t in &nxt {
                xs.extend_from_slice(&self.emb[t as usize * dm..(t as usize + 1) * dm]);
            }
            let mut m_step = vec![0f32; b * (seqlen + 1)];
            for i in 0..b {
                m_step[i * (seqlen + 1)..i * (seqlen + 1) + m]
                    .copy_from_slice(&key_bias[i * m..(i + 1) * m]);
            }
            let row = step * D_AXIS;
            let cs: Vec<f32> = (0..b)
                .flat_map(|_| self.text_cos[row..row + D_AXIS].iter().copied())
                .collect();
            let sn: Vec<f32> = (0..b)
                .flat_map(|_| self.text_sin[row..row + D_AXIS].iter().copied())
                .collect();
            step_in = (
                floats(dk, &[b, 1, dm], xs)?,
                floats(dk, &[b, 1, 1, seqlen + 1], m_step)?,
                floats(dk, &[b, 1, D_AXIS], cs)?,
                floats(dk, &[b, 1, D_AXIS], sn)?,
            );
            let got = run_step(&step_in, &mut past, seqlen, s)?;
            seqlen += 1;
            for i in 0..b {
                nxt[i] = if live[i] { got[i] } else { PAD };
                if live[i] {
                    toks[i].push(nxt[i]);
                }
                live[i] = live[i] && nxt[i] != EOS && nxt[i] != PAD;
            }
        }
        Ok(toks
            .into_iter()
            .map(|t| {
                let ids: Vec<u32> = t.into_iter().filter(|&t| t != EOS && t != PAD).collect();
                py_strip(&self.detok.decode(&ids)).to_owned()
            })
            .collect())
    }

    /// Reads crops (not line sets) in consecutive batches of [`BATCH`], input order.
    pub fn read_crops(&self, crops: &[&Rgb]) -> Result<Vec<String>, VlmError> {
        let mut out = Vec::with_capacity(crops.len());
        for chunk in crops.chunks(BATCH) {
            out.extend(self.generate(chunk)?);
        }
        Ok(out)
    }
}

impl Recognizer for HayaiNova {
    fn info(&self) -> &RecognizerInfo {
        &self.info
    }

    fn crop(&self, page: &Bgr, quad: &Quad, vertical: bool) -> CropSet {
        CropSet {
            crops: hayai_line_crops(page, quad, vertical),
        }
    }

    fn second_crop(&self, _page: &Bgr, _quad: &Quad, _vertical: bool) -> Option<CropSet> {
        None
    }

    fn read(&self, lines: &[CropSet], caps: Option<&[u32]>) -> Result<Vec<String>, VlmError> {
        // hayai-nova takes no token caps (ER:1591): every crop may use all 96 tokens.
        let _ = caps;
        read_flat(lines, None, MAX_NEW_TOKENS as u32, |crops, _| {
            self.read_crops(crops)
        })
    }
}
