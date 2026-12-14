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

fn dims_of(obj: &JsValue) -> Result<Vec<usize>> {
    let dims: Array = field(obj, "dims")?
        .dyn_into()
        .map_err(|_| Error::ModelOutput("dims is not an array".into()))?;
    Ok(dims
        .iter()
        .map(|d| d.as_f64().unwrap_or(0.0) as usize)
        .collect())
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

    async fn call(&self, shape: &[usize], data: Vec<f32>) -> Result<JsValue> {
        let dims: Array = shape.iter().map(|&d| JsValue::from_f64(d as f64)).collect();
        let input = Float32Array::from(&data[..]);
        drop(data);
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
        let out = self.call(shape, data).await?;
        let data: Float32Array = field(&out, "data")?
            .dyn_into()
            .map_err(|_| Error::ModelOutput("detector data is not a Float32Array".into()))?;
        Ok((dims_of(&out)?, data.to_vec()))
    }

    /// Recognizer: `([n, T, classes], reduced steps)`.
    pub async fn run_steps(&self, shape: &[usize], data: Vec<f32>) -> Result<(Vec<usize>, Steps)> {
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
        let steps = Steps {
            cls: cls.to_vec().into_iter().map(|c| c as u32).collect(),
            conf: conf.to_vec(),
            blank: blank.to_vec(),
        };
        let n = dims.first().copied().unwrap_or(0) * dims.get(1).copied().unwrap_or(0);
        if steps.cls.len() != n || steps.conf.len() != n || steps.blank.len() != n {
            return Err(Error::ModelOutput(format!(
                "recognizer returned {} steps for dims {dims:?}",
                steps.cls.len()
            )));
        }
        Ok((dims, steps))
    }
}
