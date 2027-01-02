//! The reference the browser build is checked against: bunko's own native line road
//! (`PpocrPageReader::read_lines` with the layout passes, then `finish_page`), as
//! `bunko-engines/src/page.rs` runs it, writing `{"page", "raw"}` per image — the
//! same JSON `PageReader.read_page` resolves to.
//!
//! `cargo run -p bunko-web --release --example native_pages -- <models dir> <out dir> <images…>`

use std::collections::BTreeSet;
use std::path::PathBuf;

use bunko_layout::json::{Separators, Value};
use bunko_layout::layout::{PageLayout, column_pieces, layout_page};
use bunko_layout::records::{RawLine, RawPage};
use bunko_layout::sidecar::{MOKURO_FORMAT_VERSION, finish_page};
use bunko_ocr::image::decode_bgr;
use bunko_ocr::lines::RawPage as OcrRawPage;
use bunko_ocr::models::{Manifest, ModelStore, StoreOptions};
use bunko_ocr::ppocr::{LayoutHooks, Line, PpOcr, PpocrPageReader};
use bunko_ocr::runtime::RuntimeOptions;

struct LayoutBridge;

fn layout_lines(raw: &OcrRawPage) -> Vec<RawLine> {
    raw.lines
        .iter()
        .map(|l| RawLine {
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
        layout_page(&RawPage::new(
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

fn to_layout_line(l: &Line) -> RawLine {
    RawLine {
        quad: l.quad.iter().map(|p| [p[0] as f64, p[1] as f64]).collect(),
        score: l.score,
        text: l.text.clone(),
        conf: l.conf,
        vertical: l.vertical(),
        angle: l.angle(),
        char_confs: l.char_confs.clone(),
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let models = PathBuf::from(&args[1]);
    let out = PathBuf::from(&args[2]);
    std::fs::create_dir_all(&out)?;
    let store = ModelStore::new(
        StoreOptions {
            root: std::env::temp_dir().join("bunko-web-example-models"),
            override_dir: Some(models),
            download: false,
        },
        Manifest::builtin(),
    );
    let files = store.ppocr()?;
    let engine = PpOcr::load(
        &files.detector,
        &files.recognizer,
        &files.dictionary,
        &RuntimeOptions::default(),
    )?;
    let reader = PpocrPageReader::new(engine, true);
    for path in &args[3..] {
        let path = PathBuf::from(path);
        let img = decode_bgr(&std::fs::read(&path)?)?;
        let t = std::time::Instant::now();
        let read = reader.read_lines(&img, &LayoutBridge)?;
        let lines: Vec<RawLine> = read.lines.iter().map(to_layout_line).collect();
        let done = finish_page(
            &lines,
            img.width() as i64,
            img.height() as i64,
            None,
            MOKURO_FORMAT_VERSION,
        );
        let json = Value::Object(vec![
            ("page".into(), done.page.to_value(None)),
            ("raw".into(), done.raw),
        ]);
        let name = path.file_stem().unwrap().to_string_lossy();
        std::fs::write(
            out.join(format!("{name}.json")),
            json.dumps(Separators::Default),
        )?;
        eprintln!(
            "{name}: {} lines, {} blocks, {:.0} ms",
            read.lines.len(),
            done.page.blocks.len(),
            t.elapsed().as_secs_f64() * 1e3
        );
    }
    Ok(())
}
