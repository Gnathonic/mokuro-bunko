//! paddle-manga on the WebGPU backend's graphs (`tools/webgpu_export`, `paddle.py`):
//! the vision tower run layer by layer, and the shared decoder graph (`crate::gpudec`).
//!
//! ONNX Runtime's WebGPU EP frees a run's buffers only when the run ends, so one graph
//! holds every layer's attention scores at once: one vision graph peaked at 12 GB on a
//! 2592-patch crop. Here every vision layer is its own run (its weights are graph inputs,
//! uploaded once and kept on the device), crops over `whole_max` patches run their
//! attention per query chunk, the prompt is prefilled in chunks, and batches of big crops
//! are split by rows x prompt^2. None of this changes a value: rows are independent and
//! every query still sees exactly its keys.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use ort::memory::Allocator;
use ort::value::DynValue;

use super::{KV_HEADS, N_LAYERS, T_HD, smart_resize};
use crate::VlmError;
use crate::gpudec::SharedDecoder;
use crate::runtime::{SessionFactory, SessionOptions, SharedSession, WebGpuGuard};
use crate::tensor::{self, FloatKind, floats, i64s, to_f32};

/// The vision graphs' file name for `part`.
pub fn file(part: &str) -> String {
    format!("paddle-manga_webgpu_{part}_fp32.onnx")
}

/// The layered vision tower's settings (`paddle-manga_webgpu_vision.json`).
pub const META: &str = "paddle-manga_webgpu_vision.json";

/// Elements (rows x heads x tokens x keys) one prefill call may hold per layer: ~1 GB
/// over the 18 layers of a run.
const ATTN_ELEMS: usize = 2_300_000;
/// rows x prompt^2 of one decode batch (a batch of big crops is split).
pub(crate) const BATCH_COST: usize = 12 * 256 * 256;

/// Prompt tokens of a crop of `h` x `w` pixels (prefix + image + suffix).
pub(crate) fn prompt_len(h: usize, w: usize) -> usize {
    smart_resize(h, w).map_or(usize::MAX, |(rh, rw)| 5 + (rh / 28) * (rw / 28) + 8)
}

/// Prompt tokens per prefill call for `rows` rows and `keys` keys per row.
pub(crate) fn prefill_chunk(rows: usize, keys: usize) -> usize {
    (ATTN_ELEMS / (rows * 16 * keys).max(1)).max(16)
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    Own(usize),
    Weight(usize),
}

struct Graph {
    s: SharedSession,
    /// Pre-resolved input slots: 1 entry for shared graphs (`layer = None`), or `layers`
    /// entries for per-layer graphs (zero `format!`/`HashMap` work per forward pass).
    slots: Vec<Vec<Slot>>,
}

impl Graph {
    fn open(
        factory: &dyn SessionFactory,
        dir: &Path,
        part: &str,
        opts: &SessionOptions,
        own_names: &[&str],
        weight_idx: &HashMap<String, usize>,
        layers: Option<usize>,
    ) -> Result<Self, VlmError> {
        let s = factory.open(&dir.join(file(part)), opts)?;
        let ins: Vec<String> = s.input_names().map(str::to_owned).collect();
        let resolve_for = |layer: Option<usize>| -> Result<Vec<Slot>, VlmError> {
            ins.iter()
                .map(|n| {
                    if let Some(pos) = own_names.iter().position(|&k| k == n) {
                        Ok(Slot::Own(pos))
                    } else if let Some(idx) =
                        layer.and_then(|i| weight_idx.get(&format!("L{i}.{n}")).copied())
                    {
                        Ok(Slot::Weight(idx))
                    } else if let Some(&idx) = weight_idx.get(n) {
                        Ok(Slot::Weight(idx))
                    } else {
                        Err(VlmError::Asset(format!(
                            "paddle vision ({part}): no value for input {n}"
                        )))
                    }
                })
                .collect()
        };
        let slots = match layers {
            None => vec![resolve_for(None)?],
            Some(n) => (0..n)
                .map(|i| resolve_for(Some(i)))
                .collect::<Result<Vec<_>, _>>()?,
        };
        Ok(Self { s, slots })
    }
}

/// The vision tower, layer by layer, its weights resident on the device.
pub(crate) struct LayeredVision {
    // Field order matters: the weights drop before their allocator.
    weights: Vec<DynValue>,
    alloc: Mutex<Option<Allocator>>,
    embed: Graph,
    layer: Graph,
    qkv: Graph,
    attn: Graph,
    post: Graph,
    tail: Graph,
    layers: usize,
    whole_max: usize,
    chunk: usize,
}

impl Drop for LayeredVision {
    fn drop(&mut self) {
        // device tensors go back to the shared WebGPU context: under its lock
        let _g = WebGpuGuard::lock();
        self.weights.clear();
        if let Ok(mut a) = self.alloc.lock() {
            a.take();
        }
    }
}

impl LayeredVision {
    pub(crate) fn load(
        factory: &dyn SessionFactory,
        dir: &Path,
        opts: &SessionOptions,
    ) -> Result<Self, VlmError> {
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.join(META))
                .map_err(|e| VlmError::Io(dir.join(META).display().to_string(), e))?,
        )
        .map_err(|e| VlmError::Asset(format!("{META}: {e}")))?;
        let num = |k: &str| -> Result<usize, VlmError> {
            meta[k]
                .as_u64()
                .map(|v| v as usize)
                .ok_or_else(|| VlmError::Asset(format!("{META}: no {k}")))
        };
        let (layers, whole_max, chunk) = (num("layers")?, num("whole_max")?, num("chunk")?);
        let embed_s = factory.open(&dir.join(file("embed")), opts)?;
        // upload: one run of the weights graph, every output preallocated on the device
        // from a long-lived session's allocator; the weights session (and its own copy of
        // the weights) is dropped right after
        let _g = WebGpuGuard::lock();
        let alloc = embed_s.device_allocator()?;
        let wg = factory.open(&dir.join(file("weights")), opts)?;
        let names: Vec<String> = wg.output_names().map(str::to_owned).collect();
        let slots = match &alloc {
            Some(a) => wg
                .session()
                .outputs()
                .iter()
                .map(|o| {
                    let dims: Vec<usize> = o
                        .dtype()
                        .tensor_shape()
                        .map(|s| s.iter().map(|&d| d.max(0) as usize).collect())
                        .unwrap_or_default();
                    tensor::alloc(a, FloatKind::F32, &dims).map(Some)
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        let weights = wg.run(&[], slots)?;
        drop(wg);
        let weight_idx: HashMap<String, usize> = names
            .into_iter()
            .enumerate()
            .map(|(i, n)| (n, i))
            .collect();
        let embed_own = ["pixel_values", "pos_idx", "pos_w"];
        let embed_slots = embed_s
            .input_names()
            .map(|n| {
                if let Some(pos) = embed_own.iter().position(|&k| k == n) {
                    Ok(Slot::Own(pos))
                } else if let Some(&idx) = weight_idx.get(n) {
                    Ok(Slot::Weight(idx))
                } else {
                    Err(VlmError::Asset(format!(
                        "paddle vision (embed): no value for input {n}"
                    )))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let embed = Graph {
            s: embed_s,
            slots: vec![embed_slots],
        };
        let layer = Graph::open(
            factory,
            dir,
            "layer",
            opts,
            &["x", "cos", "sin"],
            &weight_idx,
            Some(layers),
        )?;
        let qkv = Graph::open(
            factory,
            dir,
            "qkv",
            opts,
            &["x", "cos", "sin"],
            &weight_idx,
            Some(layers),
        )?;
        let attn = Graph::open(
            factory,
            dir,
            "attn",
            opts,
            &["q", "kT", "v", "start", "end"],
            &weight_idx,
            None,
        )?;
        let post = Graph::open(
            factory,
            dir,
            "post",
            opts,
            &["x", "o"],
            &weight_idx,
            Some(layers),
        )?;
        let tail = Graph::open(
            factory,
            dir,
            "tail",
            opts,
            &["x", "merge_idx"],
            &weight_idx,
            None,
        )?;
        Ok(Self {
            weights,
            alloc: Mutex::new(alloc),
            embed,
            layer,
            qkv,
            attn,
            post,
            tail,
            layers,
            whole_max,
            chunk,
        })
    }

    /// Runs `g` using pre-resolved input slots for `layer` (0 when shared).
    fn run(
        &self,
        g: &Graph,
        own: &[&DynValue],
        layer: usize,
        out_shapes: &[Option<&[usize]>],
    ) -> Result<Vec<DynValue>, VlmError> {
        let feeds: Vec<&DynValue> = g.slots[layer]
            .iter()
            .map(|&slot| match slot {
                Slot::Own(i) => own[i],
                Slot::Weight(i) => &self.weights[i],
            })
            .collect();
        let a = self.alloc.lock().unwrap_or_else(|p| p.into_inner());
        let slots = match a.as_ref() {
            Some(a) => out_shapes
                .iter()
                .map(|s| s.map(|s| tensor::alloc(a, FloatKind::F32, s)).transpose())
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        drop(a);
        g.s.run(&feeds, slots)
    }

    /// Image embeddings `(n/4, 1024)` of one crop of `n` patches. The caller holds the
    /// WebGPU lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn forward(
        &self,
        n: usize,
        pixels: Vec<f32>,
        pos_idx: Vec<i64>,
        pos_w: Vec<f32>,
        cos: Vec<f32>,
        sin: Vec<f32>,
        merge: Vec<i64>,
    ) -> Result<Vec<f32>, VlmError> {
        const D: usize = 1152;
        let k = FloatKind::F32;
        let pv = floats(k, &[n, 3, 14, 14], pixels)?;
        let pi = i64s(&[n, 4], pos_idx)?;
        let pw = floats(k, &[n, 4], pos_w)?;
        let cos = floats(k, &[n, 72], cos)?;
        let sin = floats(k, &[n, 72], sin)?;
        let xs_shape = [n, D];
        let xs = Some(xs_shape.as_slice());
        let mut x = self
            .run(&self.embed, &[&pv, &pi, &pw], 0, std::slice::from_ref(&xs))?
            .remove(0);
        for i in 0..self.layers {
            x = if n <= self.whole_max {
                self.run(&self.layer, &[&x, &cos, &sin], i, std::slice::from_ref(&xs))?
                    .remove(0)
            } else {
                let q_shape = [16, n, 72];
                let kt_shape = [16, 72, n];
                let mut qkv = self
                    .run(
                        &self.qkv,
                        &[&x, &cos, &sin],
                        i,
                        &[
                            Some(q_shape.as_slice()),
                            Some(kt_shape.as_slice()),
                            Some(q_shape.as_slice()),
                        ],
                    )?
                    .into_iter();
                let (q, kt, v) = (qkv.next(), qkv.next(), qkv.next());
                let (Some(q), Some(kt), Some(v)) = (q, kt, v) else {
                    return Err(VlmError::Runtime(
                        "paddle vision: qkv returned too few outputs".into(),
                    ));
                };
                let mut o = Vec::with_capacity(n * D);
                for a in (0..n).step_by(self.chunk) {
                    let s = i64s(&[1], vec![a as i64])?;
                    let e = i64s(&[1], vec![(a + self.chunk).min(n) as i64])?;
                    let r = self.run(&self.attn, &[&q, &kt, &v, &s, &e], 0, &[None])?;
                    o.extend(to_f32(&r[0])?);
                }
                drop((q, kt, v));
                let o = floats(k, &[n, D], o)?;
                self.run(&self.post, &[&x, &o], i, std::slice::from_ref(&xs))?
                    .remove(0)
            };
        }
        let merge = i64s(&[n], merge)?;
        let out = self.run(&self.tail, &[&x, &merge], 0, &[None])?;
        to_f32(&out[0])
    }
}

/// paddle-manga's WebGPU graphs: the layered vision tower and the shared decoder.
pub(crate) struct PaddleGpu {
    pub(crate) vision: LayeredVision,
    pub(crate) decoder: SharedDecoder,
}

impl PaddleGpu {
    pub(crate) fn load(
        factory: &dyn SessionFactory,
        dir: &Path,
        opts: &SessionOptions,
    ) -> Result<Self, VlmError> {
        let decoder = SharedDecoder::load(
            factory,
            &dir.join(file("decoder")),
            opts,
            N_LAYERS,
            KV_HEADS,
            T_HD,
        )?;
        let vision = LayeredVision::load(factory, dir, opts)?;
        tracing::info!(dir = %dir.display(), "paddle-manga: WebGPU graphs (layered vision, shared decoder)");
        Ok(Self { vision, decoder })
    }
}
