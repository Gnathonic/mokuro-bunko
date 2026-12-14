//! The shared decoder graph of the WebGPU recognizers (`tools/webgpu_export`, `graph.py`):
//! one graph serves the prefill call and every decode step, with the KV cache in device
//! memory the whole time.
//!
//! Two KV regions per layer: `ctx` (the prompt's keys/values, written by the prefill
//! call, then read in place) and `gen` (the generated tokens', grown by one column per
//! step). A region that would be empty holds a one-key zero dummy, masked out by its
//! bias. Per call only the new tokens' embeddings, their RoPE tables and the biases go
//! to the device, and only the next token ids come back.

use std::path::Path;

use half::f16;
use ort::memory::Allocator;
use ort::value::DynValue;

use crate::VlmError;
use crate::runtime::{SessionFactory, SessionOptions, SharedSession};
use crate::tensor::{self, FloatKind, floats, halfs, i64s};

/// A layer's keys (transposed) and values of one region, stored in the decoder's
/// `outputs[1..]` order so `run()` and `into_ctx()` do zero `HashMap` lookups or
/// `String` allocations.
pub(crate) struct Kv {
    tensors: Vec<DynValue>,
    len: usize,
}

#[derive(Clone, Copy, Debug)]
enum InSlot {
    X,
    Cos,
    Sin,
    Pos,
    CtxBias,
    GenBias,
    CtxKv(usize),
    GenKv(usize),
}

pub(crate) struct SharedDecoder {
    session: SharedSession,
    in_slots: Vec<InSlot>,
    /// For each entry in `outputs[1..]`: `true` for `gen_kT*`, `false` for `gen_v*`.
    out_is_kt: Vec<bool>,
    kind: FloatKind,
    layers: usize,
    kv_heads: usize,
    head_dim: usize,
}

impl std::fmt::Debug for SharedDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedDecoder")
            .field("layers", &self.layers)
            .finish_non_exhaustive()
    }
}

/// Embedding input to a decoder call: either `f32` (converted to `kind`) or pre-packed
/// `f16` (used directly when the decoder is `f16`).
pub(crate) enum XInput {
    F32(Vec<f32>),
    F16(Vec<f16>),
}

impl XInput {
    fn len(&self) -> usize {
        match self {
            XInput::F32(v) => v.len(),
            XInput::F16(v) => v.len(),
        }
    }
}

/// `ctx_bias` input: either host `f32` data (uploaded per call) or a pre-built tensor
/// reused across every decode step.
pub(crate) enum BiasInput<'a> {
    Host(Vec<f32>),
    Pre(&'a DynValue),
}

/// One call's inputs (`s` tokens per row).
pub(crate) struct Call<'a> {
    pub b: usize,
    pub s: usize,
    /// (b, s, d) embeddings.
    pub x: XInput,
    /// (b, s, R) RoPE cos / sin, R = head_dim / 2.
    pub cos: Vec<f32>,
    pub sin: Vec<f32>,
    /// Optional pre-built `(b, s)` position tensor (`0..b*s`) reused across decode steps.
    pub pos: Option<&'a DynValue>,
    pub ctx: &'a Kv,
    /// (b, 1, s, C).
    pub ctx_bias: BiasInput<'a>,
    pub grow: &'a Kv,
    /// (b, 1, s, t + s).
    pub gen_bias: Vec<f32>,
}

impl SharedDecoder {
    pub(crate) fn load(
        factory: &dyn SessionFactory,
        path: &Path,
        opts: &SessionOptions,
        layers: usize,
        kv_heads: usize,
        head_dim: usize,
    ) -> Result<Self, VlmError> {
        let session = factory.open(path, opts)?;
        let inputs: Vec<String> = session.input_names().map(str::to_owned).collect();
        let outputs: Vec<String> = session.output_names().map(str::to_owned).collect();
        let want_in = 6 + 4 * layers;
        if outputs.first().map(String::as_str) != Some("next")
            || outputs.len() != 1 + 2 * layers
            || inputs.len() != want_in
        {
            return Err(VlmError::Asset(format!(
                "{}: not a WebGPU decoder graph of {layers} layers",
                path.display()
            )));
        }
        let kv_names: Vec<&str> = outputs[1..]
            .iter()
            .map(|n| n.trim_end_matches("_o"))
            .collect();
        let mut out_is_kt = Vec::with_capacity(kv_names.len());
        for n in &kv_names {
            if n.starts_with("gen_kT") {
                out_is_kt.push(true);
            } else if n.starts_with("gen_v") {
                out_is_kt.push(false);
            } else {
                return Err(VlmError::Asset(format!(
                    "{}: unexpected decoder output {n}",
                    path.display()
                )));
            }
        }
        let mut in_slots = Vec::with_capacity(inputs.len());
        for n in &inputs {
            let slot = match n.as_str() {
                "x" => InSlot::X,
                "cos" => InSlot::Cos,
                "sin" => InSlot::Sin,
                "pos" => InSlot::Pos,
                "ctx_bias" => InSlot::CtxBias,
                "gen_bias" => InSlot::GenBias,
                other if other.starts_with("gen_") => {
                    let idx = kv_names.iter().position(|&k| k == other).ok_or_else(|| {
                        VlmError::Asset(format!("{}: no output for input {other}", path.display()))
                    })?;
                    InSlot::GenKv(idx)
                }
                other if other.starts_with("ctx_") => {
                    let tail = &other[4..];
                    let idx = kv_names
                        .iter()
                        .position(|&k| k.strip_prefix("gen_") == Some(tail))
                        .ok_or_else(|| {
                            VlmError::Asset(format!(
                                "{}: no output for input {other}",
                                path.display()
                            ))
                        })?;
                    InSlot::CtxKv(idx)
                }
                other => {
                    return Err(VlmError::Asset(format!(
                        "{}: unknown decoder input {other}",
                        path.display()
                    )));
                }
            };
            in_slots.push(slot);
        }
        let kind = FloatKind::of(session.input_type(0), "decoder input")?;
        Ok(Self {
            session,
            in_slots,
            out_is_kt,
            kind,
            layers,
            kv_heads,
            head_dim,
        })
    }

    pub(crate) fn kind(&self) -> FloatKind {
        self.kind
    }

    /// The EP's device allocator. Every device tensor taken from it must be dropped
    /// before it (a tensor keeps only a raw pointer to its OrtAllocator).
    pub(crate) fn allocator(&self) -> Result<Option<Allocator>, VlmError> {
        self.session.device_allocator()
    }

    /// Pre-builds a `(b, 1, s, c)` bias tensor in the decoder's float format so it can be
    /// reused across every decode step via [`BiasInput::Pre`].
    pub(crate) fn make_bias(
        &self,
        b: usize,
        s: usize,
        c: usize,
        data: Vec<f32>,
    ) -> Result<DynValue, VlmError> {
        floats(self.kind, &[b, 1, s, c], data)
    }

    /// Pre-builds the `(b, s)` position tensor (`0..b*s`) reused across decode steps.
    pub(crate) fn make_pos(&self, b: usize, s: usize) -> Result<DynValue, VlmError> {
        i64s(&[b, s], (0..(b * s) as i64).collect())
    }

    /// A region holding the masked one-key dummy, in host memory (ONNX Runtime uploads it).
    pub(crate) fn dummy(&self, b: usize) -> Result<Kv, VlmError> {
        let (kh, hd) = (self.kv_heads, self.head_dim);
        let mut tensors = Vec::with_capacity(self.out_is_kt.len());
        for &is_kt in &self.out_is_kt {
            let shape = if is_kt {
                [b, kh, hd, 1]
            } else {
                [b, kh, 1, hd]
            };
            tensors.push(floats(self.kind, &shape, vec![0.0; b * kh * hd])?);
        }
        Ok(Kv { tensors, len: 1 })
    }

    /// Length of a region (keys per row).
    pub(crate) fn len(kv: &Kv) -> usize {
        kv.len
    }

    /// Runs one call; returns each row's next token and the grown `gen` region.
    pub(crate) fn run(
        &self,
        alloc: Option<&Allocator>,
        c: Call<'_>,
        d_model: usize,
    ) -> Result<(Vec<i64>, Kv), VlmError> {
        let (b, s, k) = (c.b, c.s, self.kind);
        let (kh, hd) = (self.kv_heads, self.head_dim);
        let n_ctx = c.ctx.len;
        let t = c.grow.len;
        let check = |what: &str, got: usize, want: usize| {
            (got == want).then_some(()).ok_or_else(|| {
                VlmError::Runtime(format!(
                    "decoder call: {what} has {got} values, expected {want}"
                ))
            })
        };
        check("x", c.x.len(), b * s * d_model)?;
        check("cos", c.cos.len(), b * s * hd / 2)?;
        check("gen_bias", c.gen_bias.len(), b * s * (t + s))?;
        let x_val = match (k, c.x) {
            (FloatKind::F16, XInput::F16(h)) => halfs(&[b, s, d_model], h)?,
            (FloatKind::F32, XInput::F16(h)) => {
                floats(k, &[b, s, d_model], h.into_iter().map(f32::from).collect())?
            }
            (_, XInput::F32(v)) => floats(k, &[b, s, d_model], v)?,
        };
        let cos_val = floats(k, &[b, s, hd / 2], c.cos)?;
        let sin_val = floats(k, &[b, s, hd / 2], c.sin)?;
        let owned_pos = match c.pos {
            Some(_) => None,
            None => Some(self.make_pos(b, s)?),
        };
        let pos_val = c.pos.unwrap_or_else(|| owned_pos.as_ref().unwrap());
        let owned_ctx_bias;
        let ctx_bias_val = match c.ctx_bias {
            BiasInput::Pre(v) => v,
            BiasInput::Host(v) => {
                check("ctx_bias", v.len(), b * s * n_ctx)?;
                owned_ctx_bias = floats(k, &[b, 1, s, n_ctx], v)?;
                &owned_ctx_bias
            }
        };
        let gen_bias_val = floats(k, &[b, 1, s, t + s], c.gen_bias)?;

        let feeds: Vec<&DynValue> = self
            .in_slots
            .iter()
            .map(|&slot| match slot {
                InSlot::X => &x_val,
                InSlot::Cos => &cos_val,
                InSlot::Sin => &sin_val,
                InSlot::Pos => pos_val,
                InSlot::CtxBias => ctx_bias_val,
                InSlot::GenBias => &gen_bias_val,
                InSlot::CtxKv(i) => &c.ctx.tensors[i],
                InSlot::GenKv(i) => &c.grow.tensors[i],
            })
            .collect();
        let slots: Vec<Option<DynValue>> = match alloc {
            None => Vec::new(),
            Some(a) => {
                let mut v = Vec::with_capacity(1 + self.out_is_kt.len());
                v.push(None);
                for &is_kt in &self.out_is_kt {
                    let shape = if is_kt {
                        [b, kh, hd, t + s]
                    } else {
                        [b, kh, t + s, hd]
                    };
                    v.push(Some(tensor::alloc(a, k, &shape)?));
                }
                v
            }
        };
        let mut out = self.session.run(&feeds, slots)?;
        drop(feeds);
        let tensors = out.split_off(1);
        let next = out
            .pop()
            .ok_or_else(|| VlmError::Runtime("decoder returned nothing".into()))?;
        let next = next
            .try_extract_tensor::<i64>()
            .map_err(|e| VlmError::Runtime(e.to_string()))?
            .1
            .to_vec();
        if next.len() != b {
            return Err(VlmError::Runtime(format!(
                "decoder returned {} tokens for {b} rows",
                next.len()
            )));
        }
        Ok((
            next,
            Kv {
                tensors,
                len: t + s,
            },
        ))
    }

    /// The prefill's grown `gen` region becomes the batch's `ctx`.
    pub(crate) fn into_ctx(grow: Kv) -> Kv {
        grow
    }
}
