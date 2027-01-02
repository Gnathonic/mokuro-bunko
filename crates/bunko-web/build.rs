//! Generates the browser's PP-OCR reader from `bunko-ocr`'s own sources.
//!
//! The browser runs the models in JavaScript (onnxruntime-web), which only answers
//! asynchronously. Everything else — the page policy, detector post-processing,
//! crops, CTC decoding — is `bunko-ocr`'s code, unchanged. So instead of a copy that
//! would drift, this script rewrites `ppocr/mod.rs` and `ppocr/reader.rs` at build
//! time with exactly these edits:
//!
//! * the functions on the path to a model call become `async`, and their calls
//!   (and the two model calls) get `.await`;
//! * the recognizer returns the reduced CTC steps (argmax, its probability, the
//!   blank's probability — computed in the ONNX graph) instead of `[n, T, classes]`
//!   probabilities, so the `reduce_rows` call is replaced by building the `Step`s;
//! * module paths point back into `bunko-ocr/src`, and `image` drops decoding and
//!   thumbnails (the browser decodes pages itself).
//!
//! Any edit that no longer applies (bunko changed the code it targets) fails the
//! build, naming the edit, instead of producing a reader that silently differs.

use std::path::{Path, PathBuf};

/// Functions that (transitively) run a model.
const ASYNC_FNS: &[&str] = &[
    "detect_region",
    "detect_tiled",
    "detect",
    "recognize_crops",
    "recognize_quads",
    "recognize_tensors",
    "read_page",
    "join_lines",
    "recover_clipped_ends",
    "second_opinions",
    "read_lines",
];

/// What [`asyncify`] does to each file: `(file, functions made async, calls awaited)`.
/// The edit is text, not syntax, so a bunko-ocr change it misreads (a call in a string
/// or comment, a new caller, a renamed function) moves a count, and the build fails
/// instead of shipping a reader that differs. After such a change, check the generated
/// file in OUT_DIR and update the numbers.
const EXPECTED_ASYNC: &[(&str, usize, usize)] = &[("ppocr/mod.rs", 11, 15), ("reader.rs", 1, 4)];

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ocr = manifest
        .join("../bunko-ocr/src")
        .canonicalize()
        .expect("bunko-ocr sources");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    for f in [
        "ppocr/mod.rs",
        "ppocr/reader.rs",
        "image/mod.rs",
        "models.rs",
    ] {
        println!("cargo:rerun-if-changed={}", ocr.join(f).display());
    }

    let ppocr = gen_ppocr(&read(&ocr.join("ppocr/mod.rs")), &ocr, &out);
    std::fs::write(out.join("ppocr.rs"), ppocr).unwrap();
    let reader = asyncify(&read(&ocr.join("ppocr/reader.rs")), "reader.rs");
    std::fs::write(out.join("reader.rs"), strip_inner_docs(&reader)).unwrap();
    let image = gen_image(&read(&ocr.join("image/mod.rs")), &ocr);
    std::fs::write(out.join("image.rs"), image).unwrap();
    let models = gen_models(&read(&ocr.join("models.rs")));
    std::fs::write(out.join("models.rs"), models).unwrap();
}

/// The pinned PP-OCR source the reader code names (`crate::models::PPOCR_*`): bunko-ocr's
/// own constants, so the two cannot differ.
fn gen_models(src: &str) -> String {
    let mut out = String::new();
    for name in ["PPOCR_REPO", "PPOCR_REVISION"] {
        let start = format!("pub const {name}: &str = ");
        let lines: Vec<&str> = src
            .lines()
            .filter(|l| l.starts_with(&start) && l.ends_with("\";"))
            .collect();
        match lines.as_slice() {
            [line] => {
                out.push_str(line);
                out.push('\n');
            }
            _ => panic!(
                "bunko-web build.rs: expected one `{start}\"…\";` line in bunko-ocr's models.rs, found {}",
                lines.len()
            ),
        }
    }
    out
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// `include!` refuses inner doc comments and inner attributes.
fn strip_inner_docs(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//!"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn replace_once(src: &str, from: &str, to: &str, what: &str) -> String {
    match src.matches(from).count() {
        1 => src.replacen(from, to, 1),
        n => panic!(
            "bunko-web build.rs: edit `{what}` expects exactly one match, found {n}:\n{from}"
        ),
    }
}

fn gen_ppocr(src: &str, ocr: &Path, out: &Path) -> String {
    let mut s = strip_inner_docs(src);
    // submodules: bunko-ocr's files, except reader (generated) and the cfg(test) golden
    for m in ["contours", "ctc", "detect", "fillpoly", "marks", "minrect"] {
        s = replace_once(
            &s,
            &format!("\nmod {m};"),
            &format!(
                "\n#[path = {:?}]\nmod {m};",
                ocr.join(format!("ppocr/{m}.rs"))
            ),
            &format!("mod {m}"),
        );
    }
    for m in ["difflib", "geometry"] {
        s = replace_once(
            &s,
            &format!("\npub mod {m};"),
            &format!(
                "\n#[path = {:?}]\npub mod {m};",
                ocr.join(format!("ppocr/{m}.rs"))
            ),
            &format!("pub mod {m}"),
        );
    }
    s = replace_once(&s, "#[cfg(test)]\nmod cv_golden;", "", "drop cv_golden");
    s = replace_once(
        &s,
        "\nmod reader;",
        &format!("\n#[path = {:?}]\nmod reader;", out.join("reader.rs")),
        "mod reader",
    );
    // The native gate on huge detector runs is a lock: held across an await it would
    // stall the browser's one thread, and a page there runs one detector at a time.
    for line in [
        "    /// Serializes huge fine-pass DBNet runs (`> 1.5M px`) so multiple workers do not\n    /// simultaneously hold 200+ MiB activation peaks while others can still run `rec`/decode.\n    fine_gate: Arc<parking_lot::Mutex<()>>,\n",
        "            fine_gate: Arc::new(parking_lot::Mutex::new(())),\n",
        "        let _fine_guard = (size.0 * size.1 > 1_500_000).then(|| self.fine_gate.lock());\n",
    ] {
        s = replace_once(&s, line, "", line);
    }
    // the recognizer answers with reduced steps (see the module docs)
    s = replace_once(
        &s,
        ".run_f32_ref_with(&[n, 3, REC_HEIGHT, bw], input_slice, |shape, out| {",
        ".run_steps_with(&[n, 3, REC_HEIGHT, bw], input_slice, |shape, out| {",
        "recognizer call",
    );
    s = replace_once(
        &s,
        "let base = row * tt * cc;\n                        probs[k] = ctc::reduce_rows(&out[base..base + steps * cc], cc);",
        "probs[k] = (row * tt..row * tt + steps)\n                            .map(|t| Step { cls: out.cls[t], conf: out.conf[t], blank: out.blank[t] })\n                            .collect();",
        "reduce_rows",
    );
    // the comic-text-detector route is a server feature (GPL weights, its own session)
    s = replace_once(
        &s,
        "#[cfg(feature = \"gpl-models\")]\npub mod ctd;\n",
        "",
        "drop ctd",
    );
    let s = asyncify(&s, "ppocr/mod.rs");
    // `LineDetector::detect` shares a name with `PpOcr::detect` but runs no browser
    // model: nothing here sets one, and an async method would end `dyn LineDetector`
    let s = replace_once(
        &s,
        "    async fn detect(&self, bgr: &BgrImage) -> Result<(Vec<(Quad, f64)>, DetectorInfo)>;",
        "    fn detect(&self, bgr: &BgrImage) -> Result<(Vec<(Quad, f64)>, DetectorInfo)>;",
        "LineDetector::detect stays sync",
    );
    replace_once(
        &s,
        "let (found, info) = other.detect(bgr).await?;",
        "let (found, info) = other.detect(bgr)?;",
        "LineDetector call stays sync",
    )
}

/// `fn f(` -> `async fn f(` for [`ASYNC_FNS`], and `.await` after every call of them
/// and of the model's run functions.
fn asyncify(src: &str, file: &str) -> String {
    let mut s = src.to_string();
    let mut made_async = 0;
    for f in ASYNC_FNS {
        for prefix in ["pub fn ", "fn "] {
            let def = format!("{prefix}{f}(");
            let def_generic = format!("{prefix}{f}<");
            for d in [def, def_generic] {
                let mut from = 0;
                while let Some(i) = s[from..].find(&d).map(|i| i + from) {
                    let before = &s[..i];
                    // `pub fn` was already handled when prefix is `fn `
                    if prefix == "fn " && before.ends_with("pub ") || before.ends_with("async ") {
                        from = i + d.len();
                        continue;
                    }
                    s.insert_str(i + prefix.len() - 3, "async ");
                    made_async += 1;
                    from = i + d.len() + 6;
                }
            }
        }
    }
    let mut calls = ASYNC_FNS.to_vec();
    calls.extend(["run_f32_with", "run_steps_with"]);
    let mut awaited = 0;
    for f in calls {
        let pat = format!(".{f}(");
        let mut from = 0;
        while let Some(i) = s[from..].find(&pat).map(|i| i + from) {
            let open = i + pat.len() - 1;
            let close = matching_paren(&s, open)
                .unwrap_or_else(|| panic!("bunko-web build.rs: unbalanced call of {f} in {file}"));
            if !s[close + 1..].starts_with(".await") {
                s.insert_str(close + 1, ".await");
                awaited += 1;
            }
            from = close + 1;
        }
    }
    let expected = EXPECTED_ASYNC
        .iter()
        .find(|(f, _, _)| *f == file)
        .map(|&(_, a, w)| (a, w));
    assert_eq!(
        expected,
        Some((made_async, awaited)),
        "bunko-web build.rs: asyncify of {file} made {made_async} functions async and \
         awaited {awaited} calls, EXPECTED_ASYNC says otherwise: check the generated file"
    );
    s
}

fn matching_paren(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, c) in s[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + k);
                }
            }
            _ => {}
        }
    }
    None
}

fn gen_image(src: &str, ocr: &Path) -> String {
    let mut s = strip_inner_docs(src);
    s = replace_once(&s, "mod decode;\n", "", "drop decode");
    for m in ["resize", "warp"] {
        s = replace_once(
            &s,
            &format!("mod {m};\n"),
            &format!(
                "#[path = {:?}]\nmod {m};\n",
                ocr.join(format!("image/{m}.rs"))
            ),
            &format!("image mod {m}"),
        );
    }
    s = replace_once(
        &s,
        "pub use decode::{decode_bgr, decode_size};\n",
        "",
        "drop decode exports",
    );
    // the cover thumbnail (bunko-thumb) is the server's business
    let start = s
        .find("// The cover thumbnail moved")
        .expect("thumbnail block");
    let end = s.find("pub use warp::{").expect("warp exports");
    s.replace_range(start..end, "");
    // cfg(test) code reaches for decode and fixtures that are not here
    if let Some(t) = s.find("#[cfg(test)]") {
        s.truncate(t);
    }
    s
}
