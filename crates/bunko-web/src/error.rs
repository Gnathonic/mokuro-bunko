//! `bunko-ocr`'s error type without the ONNX Runtime variant (models run in JavaScript).

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot decode image: {0}")]
    Decode(String),
    #[error("unexpected model output: {0}")]
    ModelOutput(String),
    #[error("model run failed: {0}")]
    Model(String),
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    #[allow(dead_code)]
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
