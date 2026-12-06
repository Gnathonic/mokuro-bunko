//! Differential test: the streaming sidecar compile ([`crate::sidecar_stream`]) against
//! the tree compile it replaced ([`sidecar::load_sidecar`] + [`pyjson`]), on generated
//! sidecar-shaped documents, their mutations, and gzip framings of both.
//!
//! The oracle is the pre-streaming code itself: `read_sidecar_bytes_capped` (the bytes
//! `load_sidecar` reads), `pyjson::parse(strip_bom(..))`, and the field extraction the
//! old `compile_volume` did (`page_paths`, `count_page_chars`). The streaming side is
//! fed through a reader that hands out random chunk sizes (1 byte .. past 64 KiB), so
//! every token, escape, BOM and UTF-8 sequence lands on a read boundary somewhere.
//!
//! `streaming_compile_agrees_with_tree_compile_on_generated_documents` runs a few
//! thousand cases on every `cargo test`; the `_long` variant (ignored) runs 200,000:
//! `cargo test --release -p bunko-library stream_differential -- --ignored`.
//! `BUNKO_DIFF_CASES` / `BUNKO_DIFF_SEED` override the long run's size and seed.

use std::io::{self, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{compile_volume, compile_volume_from_tree, entry_json, page_paths};
use crate::compat::count_page_chars;
use crate::fsutil;
use crate::pyjson::{self, JsonNum, JsonValue};
use crate::pyunicode;
use crate::sidecar::{self, CompiledSidecar, MAX_SIDECAR_BYTES};
use crate::sidecar_stream::compile_sidecar_reader;

// ---------------------------------------------------------------------------
// Deterministic randomness (no new dev-dependency).
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        let mut r = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len())]
    }
}

// ---------------------------------------------------------------------------
// The compared facts.
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum NumKey {
    Int(i64),
    Big(String),
    Float(u64),
}

fn num_key(n: &JsonNum) -> NumKey {
    match n {
        JsonNum::Int(v) => NumKey::Int(*v),
        JsonNum::BigInt(t) => NumKey::Big(t.to_string()),
        JsonNum::Float(f) => NumKey::Float(f.to_bits()),
    }
}

/// `(len, page_paths, count_page_chars)` of a `pages` array.
type PageFacts = (usize, Option<Vec<Option<String>>>, u64);

#[derive(Debug, PartialEq)]
struct Facts {
    volume_uuid: Option<String>,
    version: String,
    chars: Option<NumKey>,
    spine_width: Option<NumKey>,
    /// `(len, page_paths, count_page_chars)` when `pages` is an array.
    pages: Option<PageFacts>,
    sha256: String,
}

/// What the old `compile_volume` read from a parsed sidecar, on the bytes
/// `load_sidecar` hashed and parsed.
fn tree_facts(raw: &[u8]) -> Option<Facts> {
    let text = std::str::from_utf8(raw).ok()?;
    let JsonValue::Object(data) = pyjson::parse(pyjson::strip_bom(text)).ok()? else {
        return None;
    };
    let pages = data.get("pages");
    let volume_uuid = match data.get("volume_uuid") {
        Some(JsonValue::Str(uuid)) if !pyunicode::strip(uuid).is_empty() => Some(uuid.clone()),
        _ => None,
    };
    let version = data
        .get("version")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let chars = match data.get("chars") {
        Some(JsonValue::Num(num)) if num.is_int() && num.is_positive() => Some(num_key(num)),
        _ => None,
    };
    let spine_width = match data.get("spine_width") {
        Some(JsonValue::Num(num)) if num.is_positive() => Some(num_key(num)),
        _ => None,
    };
    let pages = match pages {
        Some(JsonValue::Array(items)) => {
            Some((items.len(), page_paths(pages), count_page_chars(pages)))
        }
        _ => None,
    };
    Some(Facts {
        volume_uuid,
        version,
        chars,
        spine_width,
        pages,
        sha256: hex::encode(Sha256::digest(raw)),
    })
}

fn stream_facts(c: CompiledSidecar) -> Facts {
    Facts {
        volume_uuid: c.volume_uuid,
        version: c.mokuro_version,
        chars: c.chars.as_ref().map(num_key),
        spine_width: c.spine_width.as_ref().map(num_key),
        pages: c.pages.map(|p| (p.count, p.paths, p.char_count)),
        sha256: c.sha256,
    }
}

// ---------------------------------------------------------------------------
// A reader that hands out random chunk sizes (and the odd `Interrupted`).
// ---------------------------------------------------------------------------

struct ChunkReader<'a> {
    data: &'a [u8],
    pos: usize,
    rng: Rng,
    /// Fixed chunk size, or 0 for a random size on every read.
    step: usize,
    interrupts: bool,
    /// Fail with an I/O error once this many bytes were handed out.
    fail_at: Option<usize>,
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.interrupts && self.rng.one_in(7) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if self.fail_at.is_some_and(|at| self.pos >= at) {
            return Err(io::Error::other("injected read error"));
        }
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let step = if self.step == 0 {
            match self.rng.below(6) {
                0 => 1,
                1 => 1 + self.rng.below(4),
                2 => 1 + self.rng.below(64),
                3 => 1 + self.rng.below(4096),
                _ => 1 + self.rng.below(70_000),
            }
        } else {
            self.step
        };
        let mut n = (self.data.len() - self.pos).min(step).min(buf.len());
        if let Some(at) = self.fail_at {
            n = n.min(at.saturating_sub(self.pos)).max(1);
        }
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Sidecar-shaped JSON generator.
// ---------------------------------------------------------------------------

const JP_LITERALS: &[&str] = &[
    "あいう",
    "カタカナ",
    "漢字",
    "日本語のテスト",
    "ー",
    "、。！？",
    "「」",
    "０１２",
    "ＡＢＣ",
    "ｱｲｳﾞﾟ",
    "ｰ",
    "々〇〻",
    "ゝゞゟ",
    "ヷヺ・ヽヾヿ",
    "○◯",
    "㋐㌀",
    "𠀀𪛟𪜀",
    "😀",
    "é",
    "\u{3000}",
    "\u{feff}",
    "\u{fffd}",
    "\u{2028}",
    "\u{7f}",
    "𛀀𛄢𛄲",
    "\u{16fe2}\u{16ff0}",
    "\u{1f200}\u{1f201}",
    "\u{33479}\u{3347a}",
];

const SIMPLE_ESCAPES: &[&str] = &["\\\"", "\\\\", "\\/", "\\b", "\\f", "\\n", "\\r", "\\t"];

/// Code points at the edges of the counted ranges, and a few ordinary ones.
const EDGE_BMP: &[u32] = &[
    0x0041, 0x00e9, 0x25CB, 0x25CC, 0x25EF, 0x2E80, 0x2E9A, 0x3000, 0x3004, 0x3005, 0x3007, 0x3008,
    0x3041, 0x3096, 0x3097, 0x309D, 0x309F, 0x30A0, 0x30A1, 0x30FA, 0x30FB, 0x30FC, 0x30FF, 0x4E00,
    0x9FFF, 0xA000, 0xF900, 0xFA6E, 0xFF65, 0xFF66, 0xFF70, 0xFF71, 0xFF9D, 0xFF9E, 0xFEFF, 0xFFFD,
    0xFFFF, 0x0000, 0x001F, 0x007F,
];

const EDGE_SUPP: &[u32] = &[
    0x10000, 0x16FE2, 0x16FE4, 0x1B000, 0x1B122, 0x1B123, 0x1F600, 0x20000, 0x2A6DF, 0x2A6E0,
    0x2F800, 0x33479, 0x3347A, 0x10FFFF,
];

const KEYS: &[&str] = &[
    "volume_uuid",
    "version",
    "chars",
    "spine_width",
    "pages",
    "img_path",
    "blocks",
    "lines",
    "title",
    "seal",
    "x",
    "",
];

const NUMBERS: &[&str] = &[
    "0",
    "-0",
    "1",
    "7",
    "42",
    "4242",
    "-5",
    "12.5",
    "12.0",
    "0.0",
    "-0.0",
    "1e3",
    "1E+2",
    "2e-3",
    "-1.5e10",
    "1e400",
    "-1e400",
    "0e0",
    "5e-324",
    "123456789012345678901234567890",
    "-123456789012345678901234567890",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "NaN",
    "Infinity",
    "-Infinity",
    "1.0e0",
    "0.000001",
];

struct Gen<'r> {
    r: &'r mut Rng,
    out: Vec<u8>,
    depth: usize,
    big: bool,
}

impl Gen<'_> {
    fn raw(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }

    fn ws(&mut self) {
        if self.r.one_in(3) {
            for _ in 0..=self.r.below(3) {
                let c = self.r.pick(b" \t\n\r");
                self.out.push(c);
            }
        }
    }

    fn hex_escape(&mut self, unit: u32) {
        if self.r.one_in(2) {
            self.raw(&format!("\\u{unit:04x}"));
        } else {
            self.raw(&format!("\\u{unit:04X}"));
        }
    }

    fn pair_escape(&mut self, cp: u32) {
        let v = cp - 0x10000;
        self.hex_escape(0xD800 + (v >> 10));
        self.hex_escape(0xDC00 + (v & 0x3FF));
    }

    fn piece(&mut self) {
        match self.r.below(16) {
            0 => {
                let s = self.r.pick(&[
                    "abc",
                    "p001.jpg",
                    "0.2.2",
                    " ",
                    "x y",
                    "uuid-1234",
                    "\u{3000}",
                ]);
                self.raw(s);
            }
            1..=3 => {
                let s = self.r.pick(JP_LITERALS);
                self.raw(s);
            }
            4 => {
                let s = self.r.pick(SIMPLE_ESCAPES);
                self.raw(s);
            }
            5 => {
                let cp = self.r.below(0x10000) as u32;
                self.hex_escape(cp);
            }
            6 => {
                let cp = self.r.pick(EDGE_BMP);
                self.hex_escape(cp);
            }
            7 => {
                let cp = self.r.pick(EDGE_SUPP);
                self.pair_escape(cp);
            }
            8 => {
                let unit = 0xD800 + self.r.below(0x400) as u32;
                self.hex_escape(unit);
            }
            9 => {
                let unit = 0xDC00 + self.r.below(0x400) as u32;
                self.hex_escape(unit);
            }
            10 => {
                // High, then a full pair: the first high is lone.
                self.hex_escape(0xD840);
                let cp = self.r.pick(EDGE_SUPP);
                self.pair_escape(cp);
            }
            11 => {
                // Pair split by a literal / a simple escape: both halves lone.
                self.hex_escape(0xD83D);
                if self.r.one_in(2) {
                    self.raw("あ");
                } else {
                    let s = self.r.pick(SIMPLE_ESCAPES);
                    self.raw(s);
                }
                self.hex_escape(0xDE00);
            }
            12 => {
                let s = self.r.pick(&["\\u0000", "\\u001f", "\\u0020", "\\u007f"]);
                self.raw(s);
            }
            13 => {
                let cp = self.r.pick(EDGE_SUPP);
                let c = char::from_u32(cp).unwrap();
                self.out.extend(c.to_string().as_bytes());
            }
            14 if self.big && self.r.one_in(8) => {
                // A long run so the scan of one string crosses whole 64 KiB buffers.
                let n = 20_000 + self.r.below(30_000);
                for i in 0..n {
                    if i % 97 == 0 {
                        self.raw("\\u3042");
                    } else if i % 3 == 0 {
                        self.raw("漢");
                    } else {
                        self.out.push(b'a' + (i % 26) as u8);
                    }
                }
            }
            _ => {
                let s = self
                    .r
                    .pick(&["ﾃｽﾄ", "テスト", "test", "\u{30fb}", "\u{ff70}"]);
                self.raw(s);
            }
        }
    }

    fn string(&mut self) {
        self.out.push(b'"');
        let pieces = if self.r.one_in(5) {
            0
        } else {
            1 + self.r.below(6)
        };
        for _ in 0..pieces {
            self.piece();
        }
        self.out.push(b'"');
    }

    /// A key, sometimes spelled with an escape (`"pag\u0065s"` is `pages`).
    fn key(&mut self, key: &str) {
        self.out.push(b'"');
        if !key.is_empty() && self.r.one_in(8) {
            let at = self.r.below(key.len());
            for (i, c) in key.chars().enumerate() {
                if i == at {
                    self.hex_escape(c as u32);
                } else {
                    self.out.extend(c.to_string().as_bytes());
                }
            }
        } else {
            self.raw(key);
        }
        self.out.push(b'"');
        self.ws();
        self.out.push(b':');
        self.ws();
    }

    fn number(&mut self) {
        match self.r.below(4) {
            0 => {
                let n = self.r.below(1_000_000);
                self.raw(&n.to_string());
            }
            1 => {
                let a = self.r.below(1000);
                let b = self.r.below(1000);
                let sign = if self.r.one_in(4) { "-" } else { "" };
                self.raw(&format!("{sign}{a}.{b}"));
            }
            _ => {
                let s = self.r.pick(NUMBERS);
                self.raw(s);
            }
        }
    }

    fn scalar(&mut self) {
        match self.r.below(6) {
            0 | 1 => self.string(),
            2 | 3 => self.number(),
            4 => {
                let s = self.r.pick(&["null", "true", "false"]);
                self.raw(s);
            }
            _ => {
                let s = self.r.pick(&["NaN", "Infinity", "-Infinity"]);
                self.raw(s);
            }
        }
    }

    fn open(&mut self, c: u8) {
        self.out.push(c);
        self.depth += 1;
        self.ws();
    }

    fn close(&mut self, c: u8) {
        self.ws();
        self.out.push(c);
        self.depth -= 1;
    }

    fn comma(&mut self) {
        self.ws();
        self.out.push(b',');
        self.ws();
    }

    /// Nesting that ends at a total depth of 510..=514 (pyjson refuses past 512).
    fn deep(&mut self) {
        let target = 510 + self.r.below(5);
        let n = target.saturating_sub(self.depth);
        let mut closes = Vec::with_capacity(n);
        for _ in 0..n {
            if self.r.one_in(3) {
                self.out.extend_from_slice(b"{\"k\":");
                closes.push(b'}');
            } else {
                self.out.push(b'[');
                closes.push(b']');
            }
        }
        if self.r.one_in(2) {
            self.scalar();
        } else if let Some(last) = closes.last_mut() {
            // Innermost container empty: `[]` / `{"k":{}}`.
            if *last == b']' {
                // `[` already written; leave empty.
            } else {
                self.out.extend_from_slice(b"{}");
            }
        }
        for c in closes.into_iter().rev() {
            self.out.push(c);
        }
    }

    fn value(&mut self, budget: usize) {
        if self.r.one_in(400) {
            self.deep();
            return;
        }
        let choice = if budget == 0 || self.depth > 8 {
            0
        } else {
            self.r.below(4)
        };
        match choice {
            1 => {
                self.open(b'[');
                let n = self.r.below(4);
                for i in 0..n {
                    if i > 0 {
                        self.comma();
                    }
                    self.value(budget - 1);
                }
                self.close(b']');
            }
            2 => {
                self.open(b'{');
                let n = self.r.below(4);
                for i in 0..n {
                    if i > 0 {
                        self.comma();
                    }
                    let k = self.r.pick(KEYS);
                    self.key(k);
                    self.value(budget - 1);
                }
                self.close(b'}');
            }
            _ => self.scalar(),
        }
    }

    fn lines(&mut self) {
        if self.r.one_in(6) {
            self.value(2);
            return;
        }
        self.open(b'[');
        let n = self.r.below(5);
        for i in 0..n {
            if i > 0 {
                self.comma();
            }
            if self.r.one_in(6) {
                self.value(2);
            } else {
                self.string();
            }
        }
        self.close(b']');
    }

    fn block(&mut self) {
        if self.r.one_in(8) {
            self.value(2);
            return;
        }
        self.open(b'{');
        let mut keys: Vec<&str> = vec!["lines"];
        for _ in 0..self.r.below(4) {
            keys.push(
                self.r
                    .pick(&["box", "vertical", "font_size", "lines_coords", "lines", "x"]),
            );
        }
        // Shuffle.
        for i in (1..keys.len()).rev() {
            let j = self.r.below(i + 1);
            keys.swap(i, j);
        }
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                self.comma();
            }
            self.key(k);
            if *k == "lines" {
                self.lines();
            } else {
                self.value(2);
            }
        }
        self.close(b'}');
    }

    fn blocks(&mut self) {
        if self.r.one_in(6) {
            self.value(2);
            return;
        }
        self.open(b'[');
        let n = if self.big {
            self.r.below(8)
        } else {
            self.r.below(4)
        };
        for i in 0..n {
            if i > 0 {
                self.comma();
            }
            self.block();
        }
        self.close(b']');
    }

    fn page(&mut self) {
        if self.r.one_in(8) {
            self.value(2);
            return;
        }
        self.open(b'{');
        let mut keys: Vec<&str> = Vec::new();
        if !self.r.one_in(5) {
            keys.push("img_path");
        }
        if !self.r.one_in(5) {
            keys.push("blocks");
        }
        for _ in 0..self.r.below(3) {
            keys.push(
                self.r
                    .pick(&["img_path", "blocks", "img_width", "img_height", "version"]),
            );
        }
        for i in (1..keys.len()).rev() {
            let j = self.r.below(i + 1);
            keys.swap(i, j);
        }
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                self.comma();
            }
            self.key(k);
            match *k {
                "img_path" => {
                    if self.r.one_in(6) {
                        self.value(1);
                    } else {
                        let p = self.r.pick(&[
                            "\"p000.jpg\"",
                            "\"p001.jpg\"",
                            "\"P002.JPG\"",
                            "\"sub/p000.jpg\"",
                            "\"\"",
                            "\"x.png\"",
                            "\"p\\u0030\\u00300.jpg\"",
                        ]);
                        self.raw(p);
                    }
                }
                "blocks" => self.blocks(),
                _ => self.value(2),
            }
        }
        self.close(b'}');
    }

    fn pages(&mut self) {
        if self.r.one_in(8) {
            self.value(2);
            return;
        }
        self.open(b'[');
        let n = if self.big {
            100 + self.r.below(300)
        } else {
            self.r.below(6)
        };
        for i in 0..n {
            if i > 0 {
                self.comma();
            }
            self.page();
        }
        self.close(b']');
    }

    fn root_value(&mut self, key: &str) {
        let odd = self.r.one_in(6);
        match key {
            "volume_uuid" if !odd => {
                let s = self.r.pick(&[
                    "\"u-1\"",
                    "\"\"",
                    "\"   \"",
                    "\" \\u3000 \"",
                    "\"\\t\\n\"",
                    "\" keep \"",
                    "\"id-\\ud83d\\ude00-\\ud800\"",
                    "\"\\u00a0\"",
                    "\"\\u2028\"",
                    "\"\\u001c\\u001d\\u001e\\u001f\"",
                    "\"\\u0085\"",
                ]);
                if self.r.one_in(3) {
                    self.string();
                } else {
                    self.raw(s);
                }
            }
            "version" if !odd => self.string(),
            "chars" | "spine_width" if !odd => self.number(),
            "pages" if !odd => self.pages(),
            _ => self.value(3),
        }
    }

    fn document(&mut self) {
        if self.r.one_in(6) {
            self.raw("\u{feff}");
            if self.r.one_in(15) {
                self.raw("\u{feff}");
            }
        }
        self.ws();
        if self.r.one_in(30) {
            self.value(2);
            self.ws();
            return;
        }
        self.open(b'{');
        let mut keys: Vec<&str> = Vec::new();
        for k in ["version", "volume_uuid", "pages"] {
            if !self.r.one_in(4) {
                keys.push(k);
            }
        }
        for _ in 0..self.r.below(5) {
            keys.push(self.r.pick(&[
                "chars",
                "spine_width",
                "pages",
                "volume_uuid",
                "version",
                "title",
                "seal",
                "ocr_engine",
                "x",
            ]));
        }
        for i in (1..keys.len()).rev() {
            let j = self.r.below(i + 1);
            keys.swap(i, j);
        }
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                self.comma();
            }
            self.key(k);
            self.root_value(k);
        }
        self.close(b'}');
        self.ws();
    }
}

fn generate(r: &mut Rng, big: bool) -> Vec<u8> {
    let mut g = Gen {
        r,
        out: Vec::new(),
        depth: 0,
        big,
    };
    g.document();
    g.out
}

const INTERESTING: &[u8] = &[
    b'"', b'\\', b'{', b'}', b'[', b']', b',', b':', 0x00, 0x1f, b' ', 0x7f, 0x80, 0xBF, 0xC0,
    0xC3, 0xE3, 0xED, 0xEF, 0xF0, 0xF4, 0xF5, 0xFF, b'u', b'e', b'E', b'.', b'-', b'+', b'0', b'9',
    b'N', b'I', b'n', b't', b'f', b'\n', b'\t', 0x0b, 0x0c,
];

const GARBAGE: &[&[u8]] = &[
    b"\xef\xbb\xbf",
    b"\\",
    b"\\u",
    b"\\ud800",
    b"\\udc00",
    b"\\u12",
    b"\\x",
    b",",
    b",]",
    b",}",
    b"}",
    b"]",
    b"NaN",
    b"-",
    b"1e",
    b"1.",
    b"01",
    b"-Inf",
    b"nul",
    b"\xc0\x80",
    b"\xed\xa0\x80",
    b"\xed\xbf\xbf",
    b"\xf4\x90\x80\x80",
    b"\xe3\x81",
    b"\xf0\x9f\x98",
    b"\x80",
    b" ",
    b"\x0b",
    b"\x0c",
    b"\xc2\xa0",
    b"null",
    b"{}",
    b"[]",
    b"\"pages\":[],",
    b"\"chars\":5,",
    b"\"volume_uuid\":\"dup\",",
    b"\"lines\":[\"\xe3\x81\x82\"],",
    b"\x00",
];

fn mutate(r: &mut Rng, doc: &mut Vec<u8>) {
    for _ in 0..=r.below(3) {
        let len = doc.len();
        let at = r.below(len + 1);
        match r.below(8) {
            0 if len > 0 => doc[at.min(len - 1)] = r.pick(INTERESTING),
            1 => doc.truncate(at),
            2 => {
                let g = r.pick(GARBAGE);
                doc.splice(at..at, g.iter().copied());
            }
            3 if len > 0 => {
                let end = (at + 1 + r.below(16)).min(len);
                doc.drain(at.min(len - 1)..end);
            }
            4 if len > 0 => {
                let start = r.below(len);
                let end = (start + 1 + r.below(32)).min(len);
                let copy = doc[start..end].to_vec();
                doc.splice(end..end, copy);
            }
            5 if len > 0 => doc[at.min(len - 1)] ^= 1 << r.below(8),
            6 => {
                // Swap a value's type: replace an opening bracket/quote run with a scalar.
                if let Some(p) = (0..len)
                    .map(|i| (at + i) % len.max(1))
                    .find(|&i| matches!(doc.get(i), Some(b'[' | b'{' | b'"')))
                {
                    let rep = r.pick(&[&b"null,"[..], b"1,", b"\"s\",", b"true,", b"[],", b"{},"]);
                    doc.splice(p..p, rep.iter().copied());
                }
            }
            _ => {
                let g = r.pick(GARBAGE);
                doc.extend_from_slice(g);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// gzip framings.
// ---------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut c = flate2::Crc::new();
    c.update(data);
    c.sum()
}

/// One gzip member over `data`, with random header flags (FTEXT, FHCRC, FEXTRA,
/// FNAME, FCOMMENT) and compression level.
fn gz_member(r: &mut Rng, data: &[u8]) -> Vec<u8> {
    let mut flg = 0u8;
    let ftext = r.one_in(6);
    let fhcrc = r.one_in(5);
    let fextra = r.one_in(4);
    let fname = r.one_in(3);
    let fcomment = r.one_in(4);
    if ftext {
        flg |= 1;
    }
    if fhcrc {
        flg |= 2;
    }
    if fextra {
        flg |= 4;
    }
    if fname {
        flg |= 8;
    }
    if fcomment {
        flg |= 16;
    }
    let mut out = vec![0x1f, 0x8b, 8, flg, 1, 2, 3, 4, 0, 3];
    if fextra {
        let n = r.below(24);
        out.extend((n as u16).to_le_bytes());
        for i in 0..n {
            out.push((i * 7) as u8);
        }
    }
    if fname {
        out.extend_from_slice("v\u{3042}.mokuro\0".as_bytes());
    }
    if fcomment {
        out.extend_from_slice(b"comment\0");
    }
    if fhcrc {
        let c = (crc32(&out) & 0xffff) as u16;
        out.extend(c.to_le_bytes());
    }
    let level = r.below(10) as u32;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(level));
    enc.write_all(data).unwrap();
    out.extend(enc.finish().unwrap());
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

fn gz_frame(r: &mut Rng, json: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // Split into 1..=4 members (some possibly empty), zero padding between some.
    let members = 1 + r.below(4);
    let mut cuts: Vec<usize> = (1..members).map(|_| r.below(json.len() + 1)).collect();
    cuts.sort_unstable();
    let mut prev = 0;
    for cut in cuts.into_iter().chain([json.len()]) {
        out.extend(gz_member(r, &json[prev..cut]));
        prev = cut;
        if r.one_in(4) {
            out.extend(std::iter::repeat_n(0u8, 1 + r.below(5)));
        }
    }
    if r.one_in(5) {
        out.extend(gz_member(r, b""));
    }
    // Damage, sometimes.
    match r.below(24) {
        0 => out.push(r.pick(&[1u8, 0x1f, 0x8b, b'{', b' '])),
        1 => out.extend_from_slice(&[0x1f]),
        2 => out.extend_from_slice(&[0x1f, 0x8b]),
        3 => {
            let at = r.below(out.len() + 1);
            out.truncate(at);
        }
        4 if !out.is_empty() => {
            let at = r.below(out.len());
            out[at] ^= 1 << r.below(8);
        }
        5 if out.len() >= 8 => {
            // Wrong trailer CRC or ISIZE of the last member.
            let at = out.len() - 1 - r.below(8);
            out[at] = out[at].wrapping_add(1);
        }
        6 => out.extend(std::iter::repeat_n(0u8, 1 + r.below(3))),
        _ => {}
    }
    out
}

// ---------------------------------------------------------------------------
// Running one case.
// ---------------------------------------------------------------------------

/// The streaming answer and the oracle's on in-memory bytes (as a plain sidecar).
fn plain_pair(
    raw: &[u8],
    step: usize,
    seed: u64,
    cap: u64,
    interrupts: bool,
    fail_at: Option<usize>,
) -> (Option<Facts>, Option<Facts>) {
    let reader = ChunkReader {
        data: raw,
        pos: 0,
        rng: Rng::new(seed),
        step,
        interrupts,
        fail_at,
    };
    let streamed = compile_sidecar_reader(reader, cap).map(stream_facts);
    // The scanner reads to EOF, so an injected error anywhere refuses the sidecar.
    let oracle = if raw.len() as u64 > cap || fail_at.is_some() {
        None
    } else {
        tree_facts(raw)
    };
    (streamed, oracle)
}

fn file_pair(path: &Path, cap: u64) -> (Option<Facts>, Option<Facts>) {
    let streamed = sidecar::compile_sidecar_capped(path, cap).map(stream_facts);
    let oracle = sidecar::read_sidecar_bytes_capped(path, cap)
        .ok()
        .and_then(|raw| tree_facts(&raw));
    (streamed, oracle)
}

/// Shrink `raw` while `still_fails` holds (greedy chunk removal).
fn minimise(mut raw: Vec<u8>, still_fails: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut chunk = raw.len().max(1) / 2;
    while chunk >= 1 {
        let mut i = 0;
        let mut progressed = false;
        while i < raw.len() {
            let end = (i + chunk).min(raw.len());
            let mut trial = raw.clone();
            trial.drain(i..end);
            if still_fails(&trial) {
                raw = trial;
                progressed = true;
            } else {
                i += chunk;
            }
        }
        if !progressed {
            chunk /= 2;
        }
    }
    raw
}

fn show(bytes: &[u8]) -> String {
    let shown: Vec<u8> = bytes.iter().copied().take(600).collect();
    format!(
        "{:?} (hex {})",
        String::from_utf8_lossy(&shown),
        hex::encode(&shown)
    )
}

struct Stats {
    cases: usize,
    plain_ok: usize,
    plain_err: usize,
    file_checks: usize,
    gz_ok: usize,
    gz_err: usize,
    entry_checks: usize,
    bytes: usize,
    /// Parsed outcomes that exercised each extracted field.
    cov: [usize; 9],
    failures: Vec<String>,
}

const COV_NAMES: [&str; 9] = [
    "uuid",
    "version",
    "chars",
    "spine",
    "pages",
    "paths",
    "counted>0",
    "bigint/float",
    "nan/inf",
];

fn cover(stats: &mut Stats, f: &Facts) {
    let c = &mut stats.cov;
    c[0] += usize::from(f.volume_uuid.is_some());
    c[1] += usize::from(!f.version.is_empty());
    c[2] += usize::from(f.chars.is_some());
    c[3] += usize::from(f.spine_width.is_some());
    c[4] += usize::from(f.pages.is_some());
    c[5] += usize::from(f.pages.as_ref().is_some_and(|p| p.1.is_some()));
    c[6] += usize::from(f.pages.as_ref().is_some_and(|p| p.2 > 0));
    let odd = |n: &Option<NumKey>| matches!(n, Some(NumKey::Big(_) | NumKey::Float(_)));
    c[7] += usize::from(odd(&f.chars) || odd(&f.spine_width));
    c[8] += usize::from(
        matches!(f.spine_width, Some(NumKey::Float(b)) if !f64::from_bits(b).is_finite()),
    );
}

struct Fixture {
    dir: tempfile::TempDir,
    cbz: std::path::PathBuf,
    bad_cbz: std::path::PathBuf,
}

fn stored_zip(entries: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for name in entries {
        let offset = out.len() as u32;
        let n = name.len() as u16;
        out.extend(b"PK\x03\x04");
        for v in [20u16, 0, 0, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        for v in [0u32, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        out.extend(n.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        central.extend(b"PK\x01\x02");
        central.extend([20u8, 3, 20, 0]);
        for v in [0u16, 0, 0, 0] {
            central.extend(v.to_le_bytes());
        }
        for v in [0u32, 0, 0] {
            central.extend(v.to_le_bytes());
        }
        for v in [n, 0, 0, 0, 0] {
            central.extend(v.to_le_bytes());
        }
        central.extend(0u32.to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend(central);
    out.extend(b"PK\x05\x06");
    let count = entries.len() as u16;
    for v in [0u16, 0, count, count] {
        out.extend(v.to_le_bytes());
    }
    out.extend(cd_size.to_le_bytes());
    out.extend(cd_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let cbz = dir.path().join("Vol 01.cbz");
    bunko_store::fs::write(
        &cbz,
        stored_zip(&["p000.jpg", "p001.jpg", "P002.JPG", "sub/p000.jpg"]),
    )
    .unwrap();
    let bad_cbz = dir.path().join("Broken.cbz");
    bunko_store::fs::write(&bad_cbz, b"not a zip").unwrap();
    Fixture { dir, cbz, bad_cbz }
}

fn run_case(seed: u64, fx: &Fixture, stats: &mut Stats) {
    let mut r = Rng::new(seed);
    let big = r.one_in(150);
    let mut raw = generate(&mut r, big);
    let mutated = r.one_in(5) || (!big && r.one_in(2));
    if mutated {
        mutate(&mut r, &mut raw);
    }
    stats.cases += 1;
    stats.bytes += raw.len();

    // 1. In memory, random chunking, random cap, interrupts, injected read errors.
    let step = if big {
        r.pick(&[0usize, 61, 4093, 65535, 65536, 65537])
    } else {
        r.pick(&[0usize, 0, 0, 1, 2, 3, 4, 5, 7, 13, 64, 65535, 65536])
    };
    let cap = match r.below(12) {
        0 => (raw.len() as u64).saturating_sub(1),
        1 => raw.len() as u64,
        2 => raw.len() as u64 / 2,
        _ => MAX_SIDECAR_BYTES,
    };
    let interrupts = r.one_in(10);
    let fail_at = r.one_in(40).then(|| r.below(raw.len() + 1));
    let chunk_seed = r.next();
    let (s, o) = plain_pair(&raw, step, chunk_seed, cap, interrupts, fail_at);
    if let Some(f) = &o {
        cover(stats, f);
        stats.plain_ok += 1;
    } else {
        stats.plain_err += 1;
    }
    if s != o {
        let min = minimise(raw.clone(), |b| {
            let (s, o) = plain_pair(b, step, chunk_seed, cap, interrupts, None);
            s != o
        });
        let (ms, mo) = plain_pair(&min, step, chunk_seed, cap, interrupts, None);
        stats.failures.push(format!(
            "plain seed={seed} step={step} cap={cap} interrupts={interrupts} fail_at={fail_at:?}\n  input: {}\n  streamed: {s:?}\n  oracle:   {o:?}\n  minimised: {}\n  min streamed: {ms:?}\n  min oracle:   {mo:?}",
            show(&raw),
            show(&min)
        ));
        return;
    }

    // 2. On disk, gzip framings (and the odd misnamed file), through the real open path.
    if r.one_in(3) {
        let gz_bytes = gz_frame(&mut r, &raw);
        let (name, bytes) = match r.below(20) {
            0 => ("c.mokuro.gz", raw.clone()),      // plain bytes, .gz name
            1 => ("c.mokuro", gz_bytes.clone()),    // gzip bytes, plain name
            2 => ("c.MOKURO.GZ", gz_bytes.clone()), // name case
            _ => ("c.mokuro.gz", gz_bytes.clone()),
        };
        let path = fx.dir.path().join(name);
        bunko_store::fs::write(&path, &bytes).unwrap();
        let inflated = sidecar::read_sidecar_bytes_capped(&path, MAX_SIDECAR_BYTES).ok();
        let cap = match (r.below(10), &inflated) {
            (0, Some(i)) => i.len() as u64,
            (1, Some(i)) => (i.len() as u64).saturating_sub(1),
            (2, _) => bytes.len() as u64,
            (3, _) => (bytes.len() as u64).saturating_sub(1),
            _ => MAX_SIDECAR_BYTES,
        };
        let (s, o) = file_pair(&path, cap);
        stats.file_checks += 1;
        if o.is_some() {
            stats.gz_ok += 1;
        } else {
            stats.gz_err += 1;
        }
        if s != o {
            stats.failures.push(format!(
                "file seed={seed} name={name} cap={cap}\n  json: {}\n  file: {}\n  streamed: {s:?}\n  oracle:   {o:?}",
                show(&raw),
                show(&bytes)
            ));
            return;
        }
        if cap == MAX_SIDECAR_BYTES {
            let sha_new = sidecar::sidecar_sha256(&path);
            let sha_old = sidecar::load_sidecar(&path).sha256;
            if sha_new != sha_old {
                stats.failures.push(format!(
                    "sidecar_sha256 seed={seed} name={name}: new {sha_new:?} old {sha_old:?}\n  file: {}",
                    show(&bytes)
                ));
            }
        }
        let _ = bunko_store::fs::remove_file(&path);
    }

    // 3. Whole entries, now and then: `compile_volume` against the tree compile.
    if r.one_in(12) {
        let path = fx.dir.path().join("e.mokuro");
        bunko_store::fs::write(&path, &raw).unwrap();
        let meta = fsutil::stat(&path);
        for cbz in [&fx.cbz, &fx.bad_cbz] {
            let (a, ac) = compile_volume("S", cbz, Some(&path), meta.as_ref());
            let (b, bc) = compile_volume_from_tree("S", cbz, Some(&path), meta.as_ref());
            stats.entry_checks += 1;
            if ac != bc || format!("{a:?}") != format!("{b:?}") || entry_json(&a) != entry_json(&b)
            {
                stats.failures.push(format!(
                    "entry seed={seed}\n  json: {}\n  streamed: {a:?}\n  tree:     {b:?}",
                    show(&raw)
                ));
            }
        }
        let _ = bunko_store::fs::remove_file(&path);
    }
}

fn run(cases: usize, seed0: u64) -> Stats {
    let fx = fixture();
    let mut stats = Stats {
        cases: 0,
        plain_ok: 0,
        plain_err: 0,
        file_checks: 0,
        gz_ok: 0,
        gz_err: 0,
        entry_checks: 0,
        bytes: 0,
        cov: [0; 9],
        failures: Vec::new(),
    };
    for i in 0..cases {
        run_case(
            seed0 ^ (i as u64).wrapping_mul(0x9E37_79B9),
            &fx,
            &mut stats,
        );
        if stats.failures.len() >= 20 {
            break;
        }
    }
    eprintln!(
        "stream differential: {} cases ({} MiB generated): plain {} parsed / {} refused; \
         files {} ({} parsed / {} refused); whole entries {}; disagreements {}",
        stats.cases,
        stats.bytes / (1024 * 1024),
        stats.plain_ok,
        stats.plain_err,
        stats.file_checks,
        stats.gz_ok,
        stats.gz_err,
        stats.entry_checks,
        stats.failures.len()
    );
    let cov: Vec<String> = COV_NAMES
        .iter()
        .zip(stats.cov)
        .map(|(n, c)| format!("{n} {c}"))
        .collect();
    eprintln!("  parsed documents with: {}", cov.join(", "));
    stats
}

fn assert_clean(stats: &Stats) {
    assert!(
        stats.failures.is_empty(),
        "{} disagreement(s):\n{}",
        stats.failures.len(),
        stats.failures.join("\n\n")
    );
    // The generator must exercise both outcomes in volume.
    assert!(stats.plain_ok * 5 > stats.cases, "too few documents parsed");
    assert!(
        stats.plain_err * 10 > stats.cases,
        "too few documents refused"
    );
}

#[test]
fn streaming_compile_agrees_with_tree_compile_on_generated_documents() {
    let stats = run(3_000, 0x5eed_0001);
    assert_clean(&stats);
}

#[test]
#[ignore = "long: 200,000 generated cases; run in release with --ignored"]
fn streaming_compile_agrees_with_tree_compile_on_generated_documents_long() {
    let cases = std::env::var("BUNKO_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    let seed = std::env::var("BUNKO_DIFF_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x5eed_2026);
    let stats = run(cases, seed);
    assert_clean(&stats);
}

/// Every truncation of a few documents, and every single-byte substitution from a set of
/// structural bytes, at 1-byte and 64 KiB reads.
#[test]
fn streaming_compile_agrees_at_every_truncation_and_substitution() {
    let docs: Vec<Vec<u8>> = vec![
        "\u{feff}{\"version\":\"0.2.2\",\"volume_uuid\":\"id-\\ud83d\\ude00\\ud800x\",\"chars\":-0,\"spine_width\":1.5e1,\"x\":[NaN,-Infinity,{\"a\":null}],\"pages\":[{\"img_path\":\"p000.jpg\",\"blocks\":[{\"lines\":[\"あ\\u3042\\ud840\\udc00\",1,\"\\ud800\\n\"]}]},null,{\"img_path\":\"\"}]}\n".as_bytes().to_vec(),
        br#"{"pages":[{"blocks":[{"lines":["a"],"lines":["\u30a2"]}],"blocks":null}],"pages":[{"img_path":"p001.jpg"}],"chars":123456789012345678901234567890}"#.to_vec(),
    ];
    let mut checked = 0usize;
    let mut failures = Vec::new();
    for doc in &docs {
        let mut variants: Vec<Vec<u8>> = (0..=doc.len()).map(|n| doc[..n].to_vec()).collect();
        for at in 0..doc.len() {
            for &b in INTERESTING {
                let mut v = doc.clone();
                v[at] = b;
                variants.push(v);
            }
        }
        for v in &variants {
            for step in [1usize, 2, 3, 65536] {
                let (s, o) = plain_pair(v, step, 1, MAX_SIDECAR_BYTES, false, None);
                checked += 1;
                if s != o && failures.len() < 20 {
                    failures.push(format!(
                        "step={step} input {}\n  streamed {s:?}\n  oracle   {o:?}",
                        show(v)
                    ));
                }
            }
        }
    }
    eprintln!(
        "truncations/substitutions: {checked} checks, {} disagreements",
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Tokens straddling the 64 KiB read buffer: a padding string of every length around the
/// edge puts each later byte of a fixed tail on the boundary.
#[test]
fn streaming_compile_agrees_with_tokens_on_the_64k_edge() {
    let tail = "\"version\":\"v\\u3042\\ud83d\\ude00\",\"chars\":-Infinity,\"spine_width\":12.5e-1,\"pages\":[{\"img_path\":\"日本.jpg\",\"blocks\":[{\"lines\":[\"漢字𠀀\\ud800\",true,NaN]}]}],\"z\":[null,false,1e400]}";
    let mut checked = 0;
    for pad in (64 * 1024usize - 200)..(64 * 1024 + 8) {
        for lead in ["", "\u{feff}"] {
            let mut doc = format!("{lead}{{\"pad\":\"");
            let fill = pad.saturating_sub(doc.len());
            // Mix in 3-byte characters so a UTF-8 sequence also sits on the edge.
            for i in 0..fill {
                doc.push(if i % 5 == 0 && fill - i >= 3 {
                    'あ'
                } else {
                    'a'
                });
            }
            doc.push_str("\",");
            doc.push_str(tail);
            for step in [0usize, 65536] {
                let (s, o) = plain_pair(
                    doc.as_bytes(),
                    step,
                    pad as u64,
                    MAX_SIDECAR_BYTES,
                    false,
                    None,
                );
                checked += 1;
                assert!(o.is_some(), "oracle refused pad={pad}");
                assert_eq!(s, o, "pad={pad} lead={lead:?} step={step}");
            }
        }
    }
    eprintln!("64 KiB edge: {checked} checks");
}

/// The harness's own gzip writer: every header-flag combination inflates back (so the
/// framings above are refused only where they are damaged), on both paths.
#[test]
fn generated_gzip_members_inflate_on_both_paths() {
    let fx = fixture();
    let json = "{\"version\":\"0.2.2\",\"pages\":[{\"img_path\":\"p000.jpg\",\"blocks\":[{\"lines\":[\"あ\"]}]}]}";
    let mut parsed = 0;
    for seed in 0..400u64 {
        let mut r = Rng::new(seed);
        let member = gz_member(&mut r, json.as_bytes());
        let path = fx.dir.path().join("m.mokuro.gz");
        bunko_store::fs::write(&path, &member).unwrap();
        let (s, o) = file_pair(&path, MAX_SIDECAR_BYTES);
        assert_eq!(s, o, "seed {seed} flags {:#04x}", member[3]);
        assert!(o.is_some(), "seed {seed} flags {:#04x} refused", member[3]);
        parsed += 1;
    }
    assert_eq!(parsed, 400);
}

/// Nesting to a total depth of 511, 512 and 513 (pyjson's limit is 512) at every place
/// the streaming compile treats differently: a skipped root value, a page, a page's
/// skipped value, a block, a block's skipped value, a line — as arrays and as objects.
#[test]
fn streaming_compile_agrees_at_the_depth_limit_everywhere() {
    // (prefix, suffix, depth of the hole in the document)
    let places: &[(&str, &str, usize)] = &[
        ("{\"x\":", "}", 1),
        ("{\"pages\":[", "]}", 2),
        ("{\"pages\":[{\"img_path\":\"p.jpg\",\"x\":", "}]}", 3),
        ("{\"pages\":[{\"blocks\":[", "]}]}", 4),
        (
            "{\"pages\":[{\"blocks\":[{\"lines\":[\"あ\"],\"x\":",
            "}]}]}",
            5,
        ),
        ("{\"pages\":[{\"blocks\":[{\"lines\":[\"あ\",", "]}]}]}", 6),
        ("{\"pages\":", "}", 1),
        ("{\"pages\":[{\"blocks\":", "}]}", 3),
        ("{\"pages\":[{\"blocks\":[{\"lines\":", "}]}]}", 5),
    ];
    let mut checked = 0;
    let mut refused = 0;
    for &(prefix, suffix, hole) in places {
        for total in 510..=514usize {
            let n = total - hole;
            for shape in 0..3 {
                let mut doc = String::from(prefix);
                let mut closes = Vec::new();
                for i in 0..n {
                    let obj = match shape {
                        0 => false,
                        1 => true,
                        _ => i % 2 == 1,
                    };
                    if obj {
                        doc.push_str("{\"k\":");
                        closes.push('}');
                    } else {
                        doc.push('[');
                        closes.push(']');
                    }
                }
                doc.push_str("\"\\u3042\"");
                for c in closes.into_iter().rev() {
                    doc.push(c);
                }
                doc.push_str(suffix);
                for step in [1usize, 65536] {
                    let (s, o) =
                        plain_pair(doc.as_bytes(), step, 7, MAX_SIDECAR_BYTES, false, None);
                    checked += 1;
                    refused += usize::from(o.is_none());
                    assert_eq!(
                        s, o,
                        "hole {hole} total {total} shape {shape} step {step}: {prefix}"
                    );
                    assert_eq!(o.is_some(), total <= 512, "oracle at total {total}");
                }
            }
        }
    }
    eprintln!("depth limit: {checked} checks, {refused} refused by both");
}
