//! bunko's `ppocr-manga` page reader and line layout for the browser.
//!
//! The reader is `bunko-ocr`'s own code (see `build.rs`): detection with the
//! fine-pass and tiling policy, DB post-processing, OpenCV-exact crops, windowed
//! CTC decoding, then the page passes (column joins, end probes, votes) driven by
//! `bunko-layout`, and finally `finish_page` — the same steps as the server's line
//! road (`bunko-engines/src/page.rs`). Only the two model runs differ: JavaScript
//! does them (`runtime.rs`).
//!
//! ```js
//! import init, { PageReader } from './bunko_web.js';
//! await init();
//! const reader = new PageReader(runDetector, runRecognizer, dictText);
//! const { page, raw } = JSON.parse(await reader.read_page(bgrBytes, width, height));
//! ```

use std::collections::BTreeSet;
use std::sync::Arc;

use bunko_layout::json::{Separators, Value};
use bunko_layout::layout::{PageLayout, column_pieces, layout_page};
use bunko_layout::records::{RawLine as LayoutLine, RawPage as LayoutPage};
use bunko_layout::sidecar::{MOKURO_FORMAT_VERSION, finish_page, layout_page_dict};
use wasm_bindgen::prelude::*;

mod error;
#[path = "../../bunko-ocr/src/lines.rs"]
mod lines;
#[path = "../../bunko-ocr/src/py.rs"]
#[allow(dead_code)]
mod py;
mod runtime;

// bunko-ocr's own code, linted there (where its `pub` API exempts it from lints private
// code gets, such as `wrong_self_convention`)
#[allow(dead_code, unused_imports, clippy::all)]
mod image {
    include!(concat!(env!("OUT_DIR"), "/image.rs"));
}

#[allow(dead_code, unused_imports, clippy::all)]
mod ppocr {
    include!(concat!(env!("OUT_DIR"), "/ppocr.rs"));
}

/// The pinned upstream revision the server's sidecars name: bunko-ocr's
/// `PPOCR_REPO` and `PPOCR_REVISION` (`bunko-ocr/src/models.rs`), copied by `build.rs`.
#[allow(dead_code)]
mod models {
    include!(concat!(env!("OUT_DIR"), "/models.rs"));
}

pub use error::{Error, Result};

use crate::image::BgrImage;
use crate::lines::RawPage as OcrRawPage;
use crate::ppocr::{LayoutHooks, Line, PpOcr, PpocrPageReader};
use crate::runtime::Model;

// -- layout ---------------------------------------------------------------

/// Lays out one `ppocr-lines/1` record as bunko's runner does (`layout_page_dict`,
/// `json.dump` separators). `round` applies the reader's rounding first, as for
/// lines fresh from a reader. Returns the page dict as JSON text (no `img_path`), or
/// `error: …`.
#[wasm_bindgen]
pub fn layout_page_json(raw_json: &str, round: bool) -> String {
    match Value::parse(raw_json) {
        Ok(v) => {
            let page = LayoutPage::from_value(&v);
            let page = if round { page.rounded() } else { page };
            let (dict, _) = layout_page_dict(&page, MOKURO_FORMAT_VERSION);
            dict.to_value(None).dumps(Separators::Default)
        }
        Err(e) => format!("error: {e}"),
    }
}

/// The mokuro format version bunko stamps on pages.
#[wasm_bindgen]
pub fn mokuro_format_version() -> String {
    MOKURO_FORMAT_VERSION.to_string()
}

/// The line layout behind the page passes (`bunko-engines`' `LayoutBridge`).
struct LayoutBridge;

fn layout_lines(raw: &OcrRawPage) -> Vec<LayoutLine> {
    raw.lines
        .iter()
        .map(|l| LayoutLine {
            quad: l.quad.to_vec(),
            score: l.score,
            text: l.text.clone(),
            conf: l.conf,
            vertical: l.vertical,
            angle: l.angle,
            char_confs: l.char_confs.clone(),
        })
        .collect()
}

impl LayoutHooks for LayoutBridge {
    type Layout = PageLayout;

    fn column_pieces(&self, raw: &OcrRawPage) -> Vec<Vec<usize>> {
        column_pieces(&layout_lines(raw))
    }

    fn layout(&self, raw: &OcrRawPage) -> PageLayout {
        layout_page(&LayoutPage::new(
            i64::from(raw.width),
            i64::from(raw.height),
            layout_lines(raw),
        ))
    }

    fn ruby_lines(&self, layout: &PageLayout) -> BTreeSet<usize> {
        layout.ruby_lines()
    }

    fn body_lines(&self, layout: &PageLayout) -> BTreeSet<usize> {
        layout.body_members()
    }
}

/// A reader line as the layout sees it (`bunko-engines`' `to_layout_line`).
fn to_layout_line(l: &Line) -> LayoutLine {
    LayoutLine {
        quad: l.quad.iter().map(|p| [p[0] as f64, p[1] as f64]).collect(),
        score: l.score,
        text: l.text.clone(),
        conf: l.conf,
        vertical: l.vertical(),
        angle: l.angle(),
        char_confs: l.char_confs.clone(),
    }
}

/// CTC classes from the dictionary text: blank first, a space last (`load_vocab`).
fn vocab_from_text(text: &str) -> Vec<String> {
    let mut symbols: Vec<String> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if symbols.last().is_some_and(|s| s.is_empty()) {
        symbols.pop();
    }
    let mut vocab = Vec::with_capacity(symbols.len() + 2);
    vocab.push(String::new());
    vocab.extend(symbols);
    vocab.push(" ".to_string());
    vocab
}

// -- the page reader ----------------------------------------------------------

/// The longest page side read (a 600 dpi double-page spread is about 10000 px wide).
const MAX_SIDE: usize = 1 << 15;
/// The most pixels a page may have (its BGR bytes: 192 MiB).
const MAX_PIXELS: usize = 1 << 26;

/// A page of `width` x `height` with `len` BGR bytes: both sides positive and within
/// [`MAX_SIDE`], at most [`MAX_PIXELS`], and `len == width * height * 3` (computed
/// without overflow on wasm32's 32-bit `usize`).
fn check_page(len: usize, width: usize, height: usize) -> std::result::Result<(), String> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!(
            "page size {width} x {height}: each side must be 1 to {MAX_SIDE}"
        ));
    }
    let pixels = width
        .checked_mul(height)
        .filter(|&p| p <= MAX_PIXELS)
        .ok_or_else(|| format!("page size {width} x {height}: more than {MAX_PIXELS} pixels"))?;
    match pixels.checked_mul(3) {
        Some(n) if n == len => Ok(()),
        _ => Err(format!(
            "bgr has {len} bytes, a {width} x {height} page needs {pixels} x 3"
        )),
    }
}

/// bunko's PP-OCR page reader with JavaScript-run models.
#[wasm_bindgen]
pub struct PageReader {
    reader: PpocrPageReader,
    classes: usize,
}

#[wasm_bindgen]
impl PageReader {
    /// `detector` and `recognizer` are the model functions described in `runtime.rs`;
    /// `dictionary` is the recognizer's dictionary file (one symbol per line).
    #[wasm_bindgen(constructor)]
    pub fn new(
        detector: js_sys::Function,
        recognizer: js_sys::Function,
        dictionary: &str,
    ) -> PageReader {
        let vocab = vocab_from_text(dictionary);
        let classes = vocab.len();
        let engine = PpOcr::from_models(
            Arc::new(Model::from_js(detector)),
            Arc::new(Model::from_js(recognizer)),
            Arc::new(vocab),
        )
        // wasm32 has no threads: crops and tensors are prepared in line
        .with_prep_threads(1);
        PageReader {
            reader: PpocrPageReader::new(engine, true),
            classes,
        }
    }

    /// Number of CTC classes the recognizer must output (dictionary + blank + space).
    #[wasm_bindgen(getter)]
    pub fn classes(&self) -> usize {
        self.classes
    }

    /// Reads one page from interleaved BGR bytes. Resolves to JSON text
    /// `{"page": <mokuro page dict>, "raw": <ppocr-lines/1 record with ruby>}`.
    pub fn read_page(&self, bgr: Vec<u8>, width: usize, height: usize) -> js_sys::Promise {
        let reader = self.reader.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            check_page(bgr.len(), width, height).map_err(|e| JsValue::from_str(&e))?;
            let img = BgrImage::from_raw(width, height, bgr)
                .ok_or_else(|| JsValue::from_str("bgr length is not width * height * 3"))?;
            let read = reader
                .read_lines(&img, &LayoutBridge)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let lines: Vec<LayoutLine> = read.lines.iter().map(to_layout_line).collect();
            let done = finish_page(
                &lines,
                width as i64,
                height as i64,
                None,
                MOKURO_FORMAT_VERSION,
            );
            let out = Value::Object(vec![
                ("page".into(), done.page.to_value(None)),
                ("raw".into(), done.raw),
            ]);
            Ok(JsValue::from_str(&out.dumps(Separators::Default)))
        })
    }
}

#[cfg(test)]
mod tests {
    /// The pinned revision is bunko-ocr's (build.rs copies it).
    #[test]
    fn pinned_models_match_bunko_ocr() {
        assert_eq!(super::models::PPOCR_REPO, bunko_ocr::models::PPOCR_REPO);
        assert_eq!(
            super::models::PPOCR_REVISION,
            bunko_ocr::models::PPOCR_REVISION
        );
    }

    #[test]
    fn page_sizes() {
        use super::{MAX_PIXELS, MAX_SIDE, check_page};
        check_page(128 * 128 * 3, 128, 128).unwrap();
        check_page(MAX_SIDE * 2048 * 3, MAX_SIDE, 2048).unwrap();
        assert!(check_page(1, 128, 128).is_err());
        assert!(check_page(0, 0, 128).is_err());
        assert!(check_page(0, 128, 0).is_err());
        assert!(check_page(3 * MAX_SIDE + 3, MAX_SIDE + 1, 1).is_err());
        assert!(check_page(MAX_PIXELS * 3 + 3, MAX_SIDE, MAX_SIDE).is_err());
        // what would overflow a 32-bit width * height * 3
        assert!(check_page(0, usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn vocab_has_blank_first_and_space_last() {
        let v = super::vocab_from_text("a\r\nb\n");
        assert_eq!(v, ["", "a", "b", " "]);
    }
}
