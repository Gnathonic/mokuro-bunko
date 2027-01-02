//! The two models, run by JavaScript (onnxruntime-web on WebGPU or WASM).
//!
//! A model is a JS function `(dims: number[], data: Float32Array) => Promise<...>`:
//!
//! * detector: resolves to `{dims: number[], data: Float32Array}` (the probability map);
//! * recognizer: resolves to `{dims: [n, T, classes], cls: Int32Array, conf: Float32Array,
//!   blank: Float32Array}` — per timestep the argmax class (first maximum), its
//!   probability and the blank's (class 0) probability, i.e. `ctc::reduce_rows` done
//!   in the graph so the page never reads back `[n, T, 18710]` probabilities.

use std::path::Path;

use js_sys::{Array, Float32Array, Function, Int32Array, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::error::{Error, Result};

/// Kept for `PpOcr::load`'s signature; the browser hands models in from JavaScript.
#[derive(Debug, Default)]
pub struct RuntimeOptions;

pub struct Model {
    run: Function,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Model(js)")
    }
}

/// The recognizer's reduced output, one entry per (row, timestep).
pub struct Steps {
    pub cls: Vec<u32>,
    pub conf: Vec<f32>,
    pub blank: Vec<f32>,
}

fn js_err(e: JsValue) -> Error {
    Error::Model(e.as_string().unwrap_or_else(|| format!("{e:?}")))
}

fn field(obj: &JsValue, key: &str) -> Result<JsValue> {
    Reflect::get(obj, &JsValue::from_str(key)).map_err(js_err)
}

/// The most elements a model output may have (wasm32 has 4 GiB of memory).
const MAX_ELEMENTS: usize = 1 << 28;

/// `dims`: whole numbers from 0 to `u32::MAX`, nothing coerced.
fn dims_of(obj: &JsValue) -> Result<Vec<usize>> {
    let dims: Array = field(obj, "dims")?
        .dyn_into()
        .map_err(|_| Error::ModelOutput("dims is not an array".into()))?;
    dims.iter()
        .map(|d| match d.as_f64() {
            Some(v) if v >= 0.0 && v.fract() == 0.0 && v <= f64::from(u32::MAX) => Ok(v as usize),
            _ => Err(Error::ModelOutput(format!("dims holds {d:?}"))),
        })
        .collect()
}

/// The element count of `dims`, without overflow and at most [`MAX_ELEMENTS`].
fn elements(dims: &[usize]) -> Result<usize> {
    dims.iter()
        .try_fold(1usize, |n, &d| n.checked_mul(d))
        .filter(|&n| n <= MAX_ELEMENTS)
        .ok_or_else(|| Error::ModelOutput(format!("output dims {dims:?} are too large")))
}

/// A typed array's length, which must be `want`: checked before anything is copied.
fn expect_len(what: &str, len: u32, want: usize) -> Result<()> {
    if len as usize == want {
        Ok(())
    } else {
        Err(Error::ModelOutput(format!(
            "{what} has {len} values, its dims say {want}"
        )))
    }
}

/// The detector's output dims for an input of `shape` (`[1, 3, h, w]`): `[1, 1, ph, pw]`.
fn check_detector_dims(shape: &[usize], dims: &[usize]) -> Result<usize> {
    match dims {
        [b, 1, _, _] if Some(b) == shape.first() => elements(dims),
        _ => Err(Error::ModelOutput(format!(
            "detector output dims {dims:?} for input {shape:?}"
        ))),
    }
}

/// The recognizer's output dims for a batch of `shape[0]` lines: `[n, T, classes]`;
/// returns `n * T`, the steps that come back (the `n * T * classes` probabilities stay
/// in JavaScript).
fn check_recognizer_dims(shape: &[usize], dims: &[usize]) -> Result<usize> {
    match dims {
        [n, t, c] if Some(n) == shape.first() && *c > 0 => elements(&[*n, *t]),
        _ => Err(Error::ModelOutput(format!(
            "recognizer output dims {dims:?} for a batch of {}",
            shape.first().copied().unwrap_or(0)
        ))),
    }
}

impl Model {
    pub fn from_js(run: Function) -> Model {
        Model { run }
    }

    pub fn load(_path: &Path, _opts: &RuntimeOptions) -> Result<Model> {
        Err(Error::Invalid(
            "bunko-web runs models in JavaScript; build PpOcr with from_models".into(),
        ))
    }

    async fn call(&self, shape: &[usize], data: &[f32]) -> Result<JsValue> {
        let dims: Array = shape.iter().map(|&d| JsValue::from_f64(d as f64)).collect();
        let input = Float32Array::from(data);
        let promise: Promise = self
            .run
            .call2(&JsValue::NULL, &dims, &input)
            .map_err(js_err)?
            .dyn_into()
            .map_err(|_| Error::Model("the model function did not return a Promise".into()))?;
        JsFuture::from(promise).await.map_err(js_err)
    }

    /// Detector: `(output shape, output data)`.
    pub async fn run_f32(&self, shape: &[usize], data: Vec<f32>) -> Result<(Vec<usize>, Vec<f32>)> {
        let out = self.call(shape, &data).await?;
        drop(data);
        let data: Float32Array = field(&out, "data")?
            .dyn_into()
            .map_err(|_| Error::ModelOutput("detector data is not a Float32Array".into()))?;
        let dims = dims_of(&out)?;
        expect_len(
            "detector data",
            data.length(),
            check_detector_dims(shape, &dims)?,
        )?;
        Ok((dims, data.to_vec()))
    }

    /// Recognizer: `([n, T, classes], reduced steps)`.
    pub async fn run_steps(&self, shape: &[usize], data: &[f32]) -> Result<(Vec<usize>, Steps)> {
        let out = self.call(shape, data).await?;
        let dims = dims_of(&out)?;
        let cls: Int32Array = field(&out, "cls")?
            .dyn_into()
            .map_err(|_| Error::ModelOutput("recognizer cls is not an Int32Array".into()))?;
        let conf: Float32Array = field(&out, "conf")?
            .dyn_into()
            .map_err(|_| Error::ModelOutput("recognizer conf is not a Float32Array".into()))?;
        let blank: Float32Array = field(&out, "blank")?
            .dyn_into()
            .map_err(|_| Error::ModelOutput("recognizer blank is not a Float32Array".into()))?;
        let n = check_recognizer_dims(shape, &dims)?;
        expect_len("recognizer cls", cls.length(), n)?;
        expect_len("recognizer conf", conf.length(), n)?;
        expect_len("recognizer blank", blank.length(), n)?;
        let classes = dims[2];
        let cls = cls
            .to_vec()
            .into_iter()
            .map(|c| match usize::try_from(c) {
                Ok(k) if k < classes => Ok(k as u32),
                _ => Err(Error::ModelOutput(format!(
                    "recognizer class {c} is not one of {classes}"
                ))),
            })
            .collect::<Result<Vec<u32>>>()?;
        let steps = Steps {
            cls,
            conf: conf.to_vec(),
            blank: blank.to_vec(),
        };
        Ok((dims, steps))
    }

    /// [`Model::run_f32`] handed to `f`, as bunko-ocr's detector call is written.
    pub async fn run_f32_with<R>(
        &self,
        shape: &[usize],
        data: Vec<f32>,
        f: impl FnOnce(&[usize], &[f32]) -> Result<R>,
    ) -> Result<R> {
        let (dims, prob) = self.run_f32(shape, data).await?;
        f(&dims, &prob)
    }

    /// [`Model::run_steps`] handed to `f`, as bunko-ocr's recognizer call is written.
    pub async fn run_steps_with<R>(
        &self,
        shape: &[usize],
        data: &[f32],
        f: impl FnOnce(&[usize], &Steps) -> Result<R>,
    ) -> Result<R> {
        let (dims, steps) = self.run_steps(shape, data).await?;
        f(&dims, &steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_dims() {
        assert_eq!(
            check_detector_dims(&[1, 3, 64, 32], &[1, 1, 64, 32]).unwrap(),
            2048
        );
        // another batch, channels, rank
        assert!(check_detector_dims(&[1, 3, 64, 32], &[2, 1, 64, 32]).is_err());
        assert!(check_detector_dims(&[1, 3, 64, 32], &[1, 2, 64, 32]).is_err());
        assert!(check_detector_dims(&[1, 3, 64, 32], &[64, 32]).is_err());
        // overflow and size
        assert!(check_detector_dims(&[1, 3, 1, 1], &[1, 1, usize::MAX, 2]).is_err());
        assert!(check_detector_dims(&[1, 3, 1, 1], &[1, 1, 1 << 15, 1 << 14]).is_err());

        assert_eq!(
            check_recognizer_dims(&[3, 3, 48, 320], &[3, 40, 5]).unwrap(),
            120
        );
        // the batch must be the one sent
        assert!(check_recognizer_dims(&[3, 3, 48, 320], &[2, 40, 5]).is_err());
        assert!(check_recognizer_dims(&[3, 3, 48, 320], &[3, 40, 0]).is_err());
        assert!(check_recognizer_dims(&[3, 3, 48, 320], &[3, 40]).is_err());
        assert!(check_recognizer_dims(&[3, 3, 48, 320], &[3, 1 << 30, 5]).is_err());
        // a large batch of the real dictionary's 18710 classes is fine
        assert_eq!(
            check_recognizer_dims(&[64, 3, 48, 3200], &[64, 400, 18710]).unwrap(),
            25600
        );

        assert!(expect_len("x", 4, 4).is_ok());
        assert!(expect_len("x", 3, 4).is_err());
    }
}
