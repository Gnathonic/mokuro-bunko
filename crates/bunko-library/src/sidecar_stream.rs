//! Streaming sidecar compile: extract the fields [`crate::compiler::compile_volume`]
//! needs and hash the exact JSON bytes in one pass without building the JSON tree.
//!
//! A dense manga volume's `.mokuro` can be tens of MiB of text whose parsed
//! [`crate::pyjson::JsonValue`] tree is ~10x larger; reading and parsing it whole on a
//! cold metadata pass blows past the server's 256 MiB peak memory budget
//! (ARCHITECTURE.md §4). Every acceptance, rejection, UTF-8, BOM, gzip, number and
//! duplicate-key rule here matches [`crate::sidecar::load_sidecar`] and
//! [`crate::pyjson::parse`] so compiled output and hashes stay byte-identical.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use bunko_store::fs;
use sha2::{Digest, Sha256};

use crate::compat::{count_chars, is_counted};
use crate::pyjson::{self, JsonNum};
use crate::pyunicode;
use crate::sidecar::MAX_SIDECAR_BYTES;

/// Read buffer size per streaming compile (64 KiB).
const BUF_CAP: usize = 64 * 1024;

/// What [`crate::compiler::compile_volume`] needs from a sidecar.
#[derive(Debug, Clone)]
pub struct CompiledSidecar {
    /// Non-empty (after `pyunicode::strip`) `volume_uuid`, if present as a string.
    pub volume_uuid: Option<String>,
    /// `version` if present as a string, else empty.
    pub mokuro_version: String,
    /// `chars` if present as a positive integer (`is_int() && is_positive()`).
    pub chars: Option<JsonNum>,
    /// `spine_width` if present as a positive number (`is_positive()`).
    pub spine_width: Option<JsonNum>,
    /// Extracted from `pages` when `pages` was a JSON array (`None` if absent or not an array).
    pub pages: Option<CompiledPages>,
    /// Lowercase hex SHA-256 of the stored JSON bytes (after gunzip, BOM included).
    pub sha256: String,
}

/// Page counts, `img_path` list and character total extracted from `pages`.
#[derive(Debug, Clone)]
pub struct CompiledPages {
    pub count: usize,
    /// Each page's non-empty `img_path`, or `None` overall when no page named one.
    pub paths: Option<Vec<Option<String>>>,
    /// Total counted Japanese characters across `pages[*].blocks[*].lines[*]`.
    pub char_count: u64,
}

/// Stream a `.mokuro` / `.mokuro.gz` file and return the fields needed to compile it,
/// or `None` when the file is missing, unreadable, over [`MAX_SIDECAR_BYTES`], invalid
/// UTF-8, invalid JSON, or not a JSON object.
pub fn compile_sidecar(path: &Path) -> Option<CompiledSidecar> {
    compile_sidecar_capped(path, MAX_SIDECAR_BYTES)
}

/// [`compile_sidecar`] with an explicit byte cap (tests).
pub fn compile_sidecar_capped(path: &Path, cap: u64) -> Option<CompiledSidecar> {
    let mut file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > cap {
        return None;
    }
    // Declare the whole-file read so a remote store spools it in one request (or reads
    // ahead immediately when the spool is full) instead of sixteen 256 KiB probes.
    // No-op on local files.
    file.will_read(0, u64::MAX);
    compile_sidecar_from(file, crate::sidecar::is_gz(path), cap)
}

/// [`compile_sidecar_capped`] of what `file` gives (`gz`: compressed, as its name says).
/// `None` for a read that fails, too.
pub fn compile_sidecar_from(file: impl Read, gz: bool, cap: u64) -> Option<CompiledSidecar> {
    if gz {
        let raw = CappedReader::new(file, cap);
        let reader = PythonGzReader::new(BufReader::with_capacity(BUF_CAP, raw));
        compile_sidecar_reader(reader, cap)
    } else {
        compile_sidecar_reader(file, cap)
    }
}

/// [`compile_sidecar_from`] of a text in memory. `None` also with more than `max_pages`
/// pages: a page that says nothing takes more memory in the list than in the text.
pub fn compile_text(text: &str, max_pages: usize) -> Option<CompiledSidecar> {
    let mut scan = Scanner::new(text.as_bytes(), u64::MAX);
    scan.max_pages = max_pages;
    scan.parse_root().ok()
}

/// Parse and hash a raw (already gunzipped) sidecar byte stream within `cap` bytes.
pub(crate) fn compile_sidecar_reader<R: Read>(reader: R, cap: u64) -> Option<CompiledSidecar> {
    Scanner::new(reader, cap).parse_root().ok()
}

/// What a text holds, by the rules of [`compile_sidecar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonText {
    /// One whole object.
    Object,
    /// One whole object, and more behind it.
    ObjectAndMore,
    /// JSON that is no object (`null`, `[]`).
    Other,
    /// Not JSON, cut, or nested deeper than Bunko reads.
    Broken,
}

/// What `text` holds. Nothing is kept of it.
pub fn judge_text(text: &str) -> JsonText {
    let mut scan = Scanner::new(text.as_bytes(), u64::MAX);
    let object = scan.skip_ws().is_ok() && scan.peek_byte() == Ok(Some(b'{'));
    if scan.skip_value().is_err() {
        return JsonText::Broken;
    }
    let ends = scan.skip_ws().is_ok() && scan.peek_byte() == Ok(None);
    match (object, ends) {
        (true, true) => JsonText::Object,
        (true, false) => JsonText::ObjectAndMore,
        (false, true) => JsonText::Other,
        (false, false) => JsonText::Broken,
    }
}

/// Enforces `cap` bytes on an underlying reader (used on raw `.gz` files so a file that
/// grows past the cap after `metadata()` is refused before inflation, matching
/// [`crate::sidecar::read_capped`]).
struct CappedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R> CappedReader<R> {
    fn new(inner: R, cap: u64) -> Self {
        Self {
            inner,
            remaining: cap,
        }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "sidecar larger than cap",
                )),
            };
        }
        let max = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Streaming equivalent of [`crate::sidecar::gunzip_members`]: concatenated gzip
/// members, zero padding between/after members tolerated, anything else after a member
/// is an error.
struct PythonGzReader<R: BufRead> {
    decoder: Option<flate2::bufread::GzDecoder<R>>,
    inner: Option<R>,
}

impl<R: BufRead> PythonGzReader<R> {
    fn new(inner: R) -> Self {
        Self {
            decoder: None,
            inner: Some(inner),
        }
    }
}

fn fill_buf_retry<R: BufRead>(reader: &mut R) -> io::Result<&[u8]> {
    loop {
        let empty = match reader.fill_buf() {
            Ok(buf) => buf.is_empty(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if empty {
            return Ok(&[]);
        }
        return reader.fill_buf();
    }
}

impl<R: BufRead> Read for PythonGzReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(decoder) = self.decoder.as_mut() {
                let n = match decoder.read(out) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if n > 0 {
                    return Ok(n);
                }
                // Member finished cleanly (flate2 verified CRC32 and ISIZE).
                let Some(decoder) = self.decoder.take() else {
                    return Ok(0);
                };
                let mut inner = decoder.into_inner();
                // Skip the zero padding gzip allows after a member.
                loop {
                    let buf = fill_buf_retry(&mut inner)?;
                    if buf.is_empty() {
                        self.inner = Some(inner);
                        return Ok(0);
                    }
                    let zeros = buf.iter().take_while(|&&b| b == 0).count();
                    if zeros > 0 {
                        inner.consume(zeros);
                        continue;
                    }
                    break;
                }
                self.inner = Some(inner);
            }

            let Some(mut inner) = self.inner.take() else {
                return Ok(0);
            };
            let buf = fill_buf_retry(&mut inner)?;
            if buf.is_empty() {
                self.inner = Some(inner);
                return Ok(0);
            }
            // Non-gzip header (when 2+ bytes are buffered we check both magic bytes;
            // if only 0x1f is buffered, GzDecoder checks the next byte and rejects invalid headers).
            if buf[0] != 0x1f || (buf.len() >= 2 && buf[1] != 0x8b) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Not a gzipped file",
                ));
            }
            self.decoder = Some(flate2::bufread::GzDecoder::new(inner));
        }
    }
}

#[derive(Clone, Copy)]
enum SkipFrame {
    Object,
    Array,
}

enum RootKey {
    VolumeUuid,
    Version,
    Chars,
    SpineWidth,
    Pages,
    Other,
}

enum PageKey {
    ImgPath,
    Blocks,
    Other,
}

enum BlockKey {
    Lines,
    Other,
}

trait StringSink {
    fn push_str(&mut self, s: &str);
    fn push_char(&mut self, c: char);
}

impl StringSink for String {
    #[inline]
    fn push_str(&mut self, s: &str) {
        String::push_str(self, s);
    }

    #[inline]
    fn push_char(&mut self, c: char) {
        String::push(self, c);
    }
}

struct CharCounter(u64);

impl StringSink for CharCounter {
    #[inline]
    fn push_str(&mut self, s: &str) {
        self.0 += count_chars(s);
    }

    #[inline]
    fn push_char(&mut self, c: char) {
        if is_counted(c) {
            self.0 += 1;
        }
    }
}

/// Chunked UTF-8 + SHA-256 + LL(1) `pyjson` scanner.
///
/// Invariant: `buf[pos..len]` is always complete valid UTF-8, so any split at an ASCII
/// byte (`< 0x80`) or chunk boundary is a valid UTF-8 char boundary.
struct Scanner<R: Read> {
    reader: R,
    cap: u64,
    max_pages: usize,
    bytes_read: u64,
    hasher: Sha256,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    utf8_pending: [u8; 4],
    utf8_pending_len: usize,
    eof: bool,
    depth: usize,
    scratch: String,
    skip_stack: Vec<SkipFrame>,
}

impl<R: Read> Scanner<R> {
    fn new(reader: R, cap: u64) -> Self {
        Self {
            reader,
            cap,
            max_pages: usize::MAX,
            bytes_read: 0,
            hasher: Sha256::new(),
            buf: vec![0u8; BUF_CAP + 4],
            pos: 0,
            len: 0,
            utf8_pending: [0u8; 4],
            utf8_pending_len: 0,
            eof: false,
            depth: 0,
            scratch: String::new(),
            skip_stack: Vec::new(),
        }
    }

    /// Refill `buf` with valid UTF-8 bytes when empty; returns `Ok(false)` at true EOF.
    fn refill(&mut self) -> Result<bool, ()> {
        if self.pos < self.len {
            return Ok(true);
        }
        if self.eof {
            return Ok(false);
        }
        loop {
            let pending = self.utf8_pending_len;
            self.buf[..pending].copy_from_slice(&self.utf8_pending[..pending]);
            let n = loop {
                match self.reader.read(&mut self.buf[pending..pending + BUF_CAP]) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return Err(()),
                }
            };
            if n == 0 {
                if pending > 0 {
                    return Err(());
                }
                self.eof = true;
                self.pos = 0;
                self.len = 0;
                return Ok(false);
            }
            self.bytes_read = self.bytes_read.checked_add(n as u64).ok_or(())?;
            if self.bytes_read > self.cap {
                return Err(());
            }
            self.hasher.update(&self.buf[pending..pending + n]);
            let total = pending + n;
            match std::str::from_utf8(&self.buf[..total]) {
                Ok(_) => {
                    self.utf8_pending_len = 0;
                    self.pos = 0;
                    self.len = total;
                    return Ok(true);
                }
                Err(err) => {
                    if err.error_len().is_some() {
                        return Err(());
                    }
                    let valid = err.valid_up_to();
                    let tail = total - valid;
                    self.utf8_pending[..tail].copy_from_slice(&self.buf[valid..total]);
                    self.utf8_pending_len = tail;
                    if valid > 0 {
                        self.pos = 0;
                        self.len = valid;
                        return Ok(true);
                    }
                }
            }
        }
    }

    #[inline]
    fn peek_byte(&mut self) -> Result<Option<u8>, ()> {
        if self.pos < self.len {
            return Ok(Some(self.buf[self.pos]));
        }
        if self.refill()? {
            Ok(Some(self.buf[self.pos]))
        } else {
            Ok(None)
        }
    }

    #[inline]
    fn bump(&mut self) {
        self.pos += 1;
    }

    #[inline]
    fn next_byte(&mut self) -> Result<Option<u8>, ()> {
        let b = self.peek_byte()?;
        if b.is_some() {
            self.pos += 1;
        }
        Ok(b)
    }

    #[inline]
    fn skip_ws(&mut self) -> Result<(), ()> {
        loop {
            while self.pos < self.len {
                if matches!(self.buf[self.pos], b' ' | b'\t' | b'\n' | b'\r') {
                    self.pos += 1;
                } else {
                    return Ok(());
                }
            }
            if !self.refill()? {
                return Ok(());
            }
        }
    }

    #[inline]
    fn enter(&mut self) -> Result<(), ()> {
        self.depth += 1;
        if self.depth > pyjson::MAX_DEPTH {
            return Err(());
        }
        Ok(())
    }

    fn expect_bytes(&mut self, literal: &[u8]) -> Result<(), ()> {
        for &expected in literal {
            if self.next_byte()? != Some(expected) {
                return Err(());
            }
        }
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, ()> {
        let mut value = 0u32;
        for _ in 0..4 {
            let b = self.next_byte()?.ok_or(())?;
            let nibble = match b {
                b'0'..=b'9' => u32::from(b - b'0'),
                b'a'..=b'f' => u32::from(b - b'a' + 10),
                b'A'..=b'F' => u32::from(b - b'A' + 10),
                _ => return Err(()),
            };
            value = value * 16 + nibble;
        }
        Ok(value)
    }

    /// Scan a JSON string, delivering unescaped runs and decoded escape characters.
    fn scan_string(&mut self, sink: &mut impl StringSink) -> Result<(), ()> {
        if self.peek_byte()? != Some(b'"') {
            return Err(());
        }
        self.bump();
        let mut pending_high: Option<u32> = None;
        loop {
            if self.pos >= self.len && !self.refill()? {
                return Err(());
            }
            let start = self.pos;
            while self.pos < self.len {
                let b = self.buf[self.pos];
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > start {
                if pending_high.take().is_some() {
                    sink.push_char('\u{fffd}');
                }
                let chunk = std::str::from_utf8(&self.buf[start..self.pos]).map_err(|_| ())?;
                sink.push_str(chunk);
            }
            if self.pos >= self.len {
                continue;
            }
            match self.buf[self.pos] {
                b'"' => {
                    self.pos += 1;
                    if pending_high.take().is_some() {
                        sink.push_char('\u{fffd}');
                    }
                    return Ok(());
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.next_byte()?.ok_or(())?;
                    if esc == b'u' {
                        let unit = self.hex4()?;
                        if let Some(high) = pending_high.take() {
                            if (0xDC00..0xE000).contains(&unit) {
                                let cp = 0x10000 + ((high - 0xD800) << 10) + (unit - 0xDC00);
                                sink.push_char(char::from_u32(cp).unwrap_or('\u{fffd}'));
                                continue;
                            }
                            sink.push_char('\u{fffd}');
                        }
                        if (0xD800..0xDC00).contains(&unit) {
                            pending_high = Some(unit);
                        } else {
                            sink.push_char(char::from_u32(unit).unwrap_or('\u{fffd}'));
                        }
                    } else {
                        if pending_high.take().is_some() {
                            sink.push_char('\u{fffd}');
                        }
                        let ch = match esc {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            _ => return Err(()),
                        };
                        sink.push_char(ch);
                    }
                }
                _ => return Err(()),
            }
        }
    }

    fn read_string(&mut self) -> Result<String, ()> {
        let mut out = String::new();
        self.scan_string(&mut out)?;
        Ok(out)
    }

    /// Read an object key into the reusable scratch buffer and classify it without
    /// allocating a fresh `String` per key.
    fn read_key_as<T>(&mut self, classify: impl FnOnce(&str) -> T) -> Result<T, ()> {
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        let res = self.scan_string(&mut buf);
        let kind = res.map(|()| classify(&buf));
        self.scratch = buf;
        kind
    }

    fn count_string_chars(&mut self) -> Result<u64, ()> {
        let mut counter = CharCounter(0);
        self.scan_string(&mut counter)?;
        Ok(counter.0)
    }

    /// Validate and skip a JSON string without copying or decoding text (UTF-8 is
    /// already validated on refill).
    fn skip_string(&mut self) -> Result<(), ()> {
        if self.peek_byte()? != Some(b'"') {
            return Err(());
        }
        self.bump();
        loop {
            if self.pos >= self.len && !self.refill()? {
                return Err(());
            }
            while self.pos < self.len {
                let b = self.buf[self.pos];
                if b == b'"' {
                    self.pos += 1;
                    return Ok(());
                }
                if b == b'\\' {
                    self.pos += 1;
                    let esc = self.next_byte()?.ok_or(())?;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let _ = self.hex4()?;
                        }
                        _ => return Err(()),
                    }
                    break;
                }
                if b < 0x20 {
                    return Err(());
                }
                self.pos += 1;
            }
        }
    }

    fn scan_digits(&mut self, mut out: Option<&mut String>) -> Result<(), ()> {
        loop {
            let start = self.pos;
            while self.pos < self.len && self.buf[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if let Some(lit) = out.as_deref_mut()
                && self.pos > start
            {
                let digits = std::str::from_utf8(&self.buf[start..self.pos]).map_err(|_| ())?;
                lit.push_str(digits);
            }
            if self.pos < self.len || !self.refill()? {
                return Ok(());
            }
        }
    }

    /// Scan a JSON number or `-Infinity`, optionally collecting its text into `out`
    /// (`"-inf"` for `-Infinity` so `f64::from_str` parses it directly). Returns `true`
    /// for a float / `-Infinity` and `false` for an integer.
    fn scan_number_or_neg_inf(&mut self, mut out: Option<&mut String>) -> Result<bool, ()> {
        if self.peek_byte()? == Some(b'-') {
            self.bump();
            if self.peek_byte()? == Some(b'I') {
                self.expect_bytes(b"Infinity")?;
                if let Some(lit) = out.as_deref_mut() {
                    lit.push_str("-inf");
                }
                return Ok(true);
            }
            if let Some(lit) = out.as_deref_mut() {
                lit.push('-');
            }
        }
        match self.peek_byte()? {
            Some(b'0') => {
                self.bump();
                if let Some(lit) = out.as_deref_mut() {
                    lit.push('0');
                }
            }
            Some(b @ b'1'..=b'9') => {
                self.bump();
                if let Some(lit) = out.as_deref_mut() {
                    lit.push(b as char);
                }
                self.scan_digits(out.as_deref_mut())?;
            }
            _ => return Err(()),
        }
        let mut is_float = false;
        if self.peek_byte()? == Some(b'.') {
            self.bump();
            if let Some(lit) = out.as_deref_mut() {
                lit.push('.');
            }
            if !matches!(self.peek_byte()?, Some(b'0'..=b'9')) {
                return Err(());
            }
            self.scan_digits(out.as_deref_mut())?;
            is_float = true;
        }
        if let Some(e @ (b'e' | b'E')) = self.peek_byte()? {
            self.bump();
            if let Some(lit) = out.as_deref_mut() {
                lit.push(e as char);
            }
            if let Some(sign @ (b'+' | b'-')) = self.peek_byte()? {
                self.bump();
                if let Some(lit) = out.as_deref_mut() {
                    lit.push(sign as char);
                }
            }
            if !matches!(self.peek_byte()?, Some(b'0'..=b'9')) {
                return Err(());
            }
            self.scan_digits(out)?;
            is_float = true;
        }
        Ok(is_float)
    }

    fn skip_number_or_neg_inf(&mut self) -> Result<(), ()> {
        self.scan_number_or_neg_inf(None).map(|_| ())
    }

    fn parse_num_value(&mut self) -> Result<JsonNum, ()> {
        match self.peek_byte()? {
            Some(b'N') => {
                self.expect_bytes(b"NaN")?;
                return Ok(JsonNum::Float(f64::NAN));
            }
            Some(b'I') => {
                self.expect_bytes(b"Infinity")?;
                return Ok(JsonNum::Float(f64::INFINITY));
            }
            _ => {}
        }
        let mut lit = std::mem::take(&mut self.scratch);
        lit.clear();
        let res = self.scan_number_or_neg_inf(Some(&mut lit));
        let parsed = res.and_then(|is_float| {
            if is_float {
                lit.parse::<f64>().map(JsonNum::Float).map_err(|_| ())
            } else {
                Ok(pyjson::int_from_literal(&lit))
            }
        });
        self.scratch = lit;
        parsed
    }

    fn expect_object_key_and_colon(&mut self) -> Result<(), ()> {
        self.skip_string()?;
        self.skip_ws()?;
        if self.peek_byte()? != Some(b':') {
            return Err(());
        }
        self.bump();
        self.skip_ws()
    }

    /// Validate and discard any JSON value iteratively, enforcing `pyjson::MAX_DEPTH`.
    fn skip_value(&mut self) -> Result<(), ()> {
        self.skip_stack.clear();
        loop {
            match self.peek_byte()? {
                Some(b'"') => self.skip_string()?,
                Some(b'n') => self.expect_bytes(b"null")?,
                Some(b't') => self.expect_bytes(b"true")?,
                Some(b'f') => self.expect_bytes(b"false")?,
                Some(b'N') => self.expect_bytes(b"NaN")?,
                Some(b'I') => self.expect_bytes(b"Infinity")?,
                Some(b'-' | b'0'..=b'9') => self.skip_number_or_neg_inf()?,
                Some(b'{') => {
                    self.enter()?;
                    self.bump();
                    self.skip_ws()?;
                    if self.peek_byte()? == Some(b'}') {
                        self.bump();
                        self.depth -= 1;
                    } else {
                        self.skip_stack.push(SkipFrame::Object);
                        self.expect_object_key_and_colon()?;
                        continue;
                    }
                }
                Some(b'[') => {
                    self.enter()?;
                    self.bump();
                    self.skip_ws()?;
                    if self.peek_byte()? == Some(b']') {
                        self.bump();
                        self.depth -= 1;
                    } else {
                        self.skip_stack.push(SkipFrame::Array);
                        continue;
                    }
                }
                _ => return Err(()),
            }

            loop {
                let Some(&frame) = self.skip_stack.last() else {
                    return Ok(());
                };
                self.skip_ws()?;
                match (frame, self.peek_byte()?) {
                    (SkipFrame::Object, Some(b',')) => {
                        self.bump();
                        self.skip_ws()?;
                        self.expect_object_key_and_colon()?;
                        break;
                    }
                    (SkipFrame::Object, Some(b'}')) => {
                        self.bump();
                        self.depth -= 1;
                        self.skip_stack.pop();
                    }
                    (SkipFrame::Array, Some(b',')) => {
                        self.bump();
                        self.skip_ws()?;
                        break;
                    }
                    (SkipFrame::Array, Some(b']')) => {
                        self.bump();
                        self.depth -= 1;
                        self.skip_stack.pop();
                    }
                    _ => return Err(()),
                }
            }
        }
    }

    fn parse_root(mut self) -> Result<CompiledSidecar, ()> {
        // Strip at most one leading UTF-8 BOM; the hash already covered the raw bytes.
        if self.refill()? && self.buf[self.pos..self.len].starts_with(b"\xef\xbb\xbf") {
            self.pos += 3;
        }
        self.skip_ws()?;
        if self.peek_byte()? != Some(b'{') {
            return Err(());
        }
        self.enter()?;
        self.bump();

        let mut volume_uuid: Option<String> = None;
        let mut mokuro_version = String::new();
        let mut chars: Option<JsonNum> = None;
        let mut spine_width: Option<JsonNum> = None;
        let mut pages: Option<CompiledPages> = None;

        self.skip_ws()?;
        if self.peek_byte()? == Some(b'}') {
            self.bump();
            self.depth -= 1;
        } else {
            loop {
                let key = self.read_key_as(|k| match k {
                    "volume_uuid" => RootKey::VolumeUuid,
                    "version" => RootKey::Version,
                    "chars" => RootKey::Chars,
                    "spine_width" => RootKey::SpineWidth,
                    "pages" => RootKey::Pages,
                    _ => RootKey::Other,
                })?;
                self.skip_ws()?;
                if self.peek_byte()? != Some(b':') {
                    return Err(());
                }
                self.bump();
                self.skip_ws()?;
                match key {
                    RootKey::VolumeUuid => {
                        if self.peek_byte()? == Some(b'"') {
                            let uuid = self.read_string()?;
                            volume_uuid = (!pyunicode::strip(&uuid).is_empty()).then_some(uuid);
                        } else {
                            self.skip_value()?;
                            volume_uuid = None;
                        }
                    }
                    RootKey::Version => {
                        if self.peek_byte()? == Some(b'"') {
                            mokuro_version = self.read_string()?;
                        } else {
                            self.skip_value()?;
                            mokuro_version.clear();
                        }
                    }
                    RootKey::Chars => {
                        if matches!(self.peek_byte()?, Some(b'N' | b'I' | b'-' | b'0'..=b'9')) {
                            let num = self.parse_num_value()?;
                            chars = (num.is_int() && num.is_positive()).then_some(num);
                        } else {
                            self.skip_value()?;
                            chars = None;
                        }
                    }
                    RootKey::SpineWidth => {
                        if matches!(self.peek_byte()?, Some(b'N' | b'I' | b'-' | b'0'..=b'9')) {
                            let num = self.parse_num_value()?;
                            spine_width = num.is_positive().then_some(num);
                        } else {
                            self.skip_value()?;
                            spine_width = None;
                        }
                    }
                    RootKey::Pages => {
                        if self.peek_byte()? == Some(b'[') {
                            pages = Some(self.parse_pages_array()?);
                        } else {
                            self.skip_value()?;
                            pages = None;
                        }
                    }
                    RootKey::Other => self.skip_value()?,
                }
                self.skip_ws()?;
                match self.peek_byte()? {
                    Some(b',') => {
                        self.bump();
                        self.skip_ws()?;
                    }
                    Some(b'}') => {
                        self.bump();
                        self.depth -= 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }

        // Drain through trailing whitespace to true EOF so trailing UTF-8, gzip CRC/junk,
        // cap checks and the full-file SHA-256 are all verified.
        self.skip_ws()?;
        if self.peek_byte()?.is_some() {
            return Err(());
        }
        Ok(CompiledSidecar {
            volume_uuid,
            mokuro_version,
            chars,
            spine_width,
            pages,
            sha256: hex::encode(self.hasher.finalize()),
        })
    }

    fn parse_pages_array(&mut self) -> Result<CompiledPages, ()> {
        self.enter()?;
        self.bump(); // '['
        let mut count = 0usize;
        let mut paths: Option<Vec<Option<String>>> = None;
        let mut char_count = 0u64;

        self.skip_ws()?;
        if self.peek_byte()? == Some(b']') {
            self.bump();
            self.depth -= 1;
            return Ok(CompiledPages {
                count,
                paths,
                char_count,
            });
        }
        loop {
            if self.peek_byte()? == Some(b'{') {
                let (page_path, page_chars) = self.parse_page_object()?;
                char_count += page_chars;
                if let Some(path) = page_path {
                    paths
                        .get_or_insert_with(|| vec![None; count])
                        .push(Some(path));
                } else if let Some(vec) = &mut paths {
                    vec.push(None);
                }
            } else {
                self.skip_value()?;
                if let Some(vec) = &mut paths {
                    vec.push(None);
                }
            }
            count += 1;
            if count > self.max_pages {
                return Err(());
            }
            self.skip_ws()?;
            match self.peek_byte()? {
                Some(b',') => {
                    self.bump();
                    self.skip_ws()?;
                }
                Some(b']') => {
                    self.bump();
                    self.depth -= 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        Ok(CompiledPages {
            count,
            paths,
            char_count,
        })
    }

    fn parse_page_object(&mut self) -> Result<(Option<String>, u64), ()> {
        self.enter()?;
        self.bump(); // '{'
        let mut img_path: Option<String> = None;
        let mut chars = 0u64;

        self.skip_ws()?;
        if self.peek_byte()? == Some(b'}') {
            self.bump();
            self.depth -= 1;
            return Ok((img_path, chars));
        }
        loop {
            let key = self.read_key_as(|k| match k {
                "img_path" => PageKey::ImgPath,
                "blocks" => PageKey::Blocks,
                _ => PageKey::Other,
            })?;
            self.skip_ws()?;
            if self.peek_byte()? != Some(b':') {
                return Err(());
            }
            self.bump();
            self.skip_ws()?;
            match key {
                PageKey::ImgPath => {
                    if self.peek_byte()? == Some(b'"') {
                        let s = self.read_string()?;
                        img_path = (!s.is_empty()).then_some(s);
                    } else {
                        self.skip_value()?;
                        img_path = None;
                    }
                }
                PageKey::Blocks => {
                    // Duplicate key: last value wins.
                    chars = 0;
                    if self.peek_byte()? == Some(b'[') {
                        chars = self.parse_blocks_array()?;
                    } else {
                        self.skip_value()?;
                    }
                }
                PageKey::Other => self.skip_value()?,
            }
            self.skip_ws()?;
            match self.peek_byte()? {
                Some(b',') => {
                    self.bump();
                    self.skip_ws()?;
                }
                Some(b'}') => {
                    self.bump();
                    self.depth -= 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        Ok((img_path, chars))
    }

    fn parse_blocks_array(&mut self) -> Result<u64, ()> {
        self.enter()?;
        self.bump(); // '['
        let mut total = 0u64;
        self.skip_ws()?;
        if self.peek_byte()? == Some(b']') {
            self.bump();
            self.depth -= 1;
            return Ok(0);
        }
        loop {
            if self.peek_byte()? == Some(b'{') {
                total += self.parse_block_object()?;
            } else {
                self.skip_value()?;
            }
            self.skip_ws()?;
            match self.peek_byte()? {
                Some(b',') => {
                    self.bump();
                    self.skip_ws()?;
                }
                Some(b']') => {
                    self.bump();
                    self.depth -= 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        Ok(total)
    }

    fn parse_block_object(&mut self) -> Result<u64, ()> {
        self.enter()?;
        self.bump(); // '{'
        let mut chars = 0u64;
        self.skip_ws()?;
        if self.peek_byte()? == Some(b'}') {
            self.bump();
            self.depth -= 1;
            return Ok(0);
        }
        loop {
            let key = self.read_key_as(|k| match k {
                "lines" => BlockKey::Lines,
                _ => BlockKey::Other,
            })?;
            self.skip_ws()?;
            if self.peek_byte()? != Some(b':') {
                return Err(());
            }
            self.bump();
            self.skip_ws()?;
            match key {
                BlockKey::Lines => {
                    // Duplicate key: last value wins.
                    chars = 0;
                    if self.peek_byte()? == Some(b'[') {
                        chars = self.parse_lines_array()?;
                    } else {
                        self.skip_value()?;
                    }
                }
                BlockKey::Other => self.skip_value()?,
            }
            self.skip_ws()?;
            match self.peek_byte()? {
                Some(b',') => {
                    self.bump();
                    self.skip_ws()?;
                }
                Some(b'}') => {
                    self.bump();
                    self.depth -= 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        Ok(chars)
    }

    fn parse_lines_array(&mut self) -> Result<u64, ()> {
        self.enter()?;
        self.bump(); // '['
        let mut total = 0u64;
        self.skip_ws()?;
        if self.peek_byte()? == Some(b']') {
            self.bump();
            self.depth -= 1;
            return Ok(0);
        }
        loop {
            if self.peek_byte()? == Some(b'"') {
                total += self.count_string_chars()?;
            } else {
                self.skip_value()?;
            }
            self.skip_ws()?;
            match self.peek_byte()? {
                Some(b',') => {
                    self.bump();
                    self.skip_ws()?;
                }
                Some(b']') => {
                    self.bump();
                    self.depth -= 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    /// A reader that yields at most `step` bytes per `read` call, forcing every token,
    /// escape, BOM and multi-byte UTF-8 character across chunk boundaries.
    struct TrickleReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
    }

    impl Read for TrickleReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - self.pos).min(self.step).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn one_byte_chunks_parse_utf8_bom_surrogates_and_constants() {
        let raw = "\u{feff}{\"version\":\"0.2.2\",\"volume_uuid\":\"日本語-\u{1f600}\",\"spine_width\":12.5,\"extra\":[-Infinity,Infinity,NaN,1.25e+2],\"pages\":[{\"img_path\":\"ページ1.jpg\",\"blocks\":[{\"lines\":[\"あいう\\ud840\\udc00\\ud800\\u3042\"]}]}]} \n";
        let want_sha = hex::encode(Sha256::digest(raw.as_bytes()));
        for step in [1, 2, 3, 7, 64] {
            let reader = TrickleReader {
                data: raw.as_bytes(),
                pos: 0,
                step,
            };
            let compiled = compile_sidecar_reader(reader, MAX_SIDECAR_BYTES)
                .unwrap_or_else(|| panic!("step={step} failed"));
            assert_eq!(compiled.mokuro_version, "0.2.2");
            assert_eq!(compiled.volume_uuid.as_deref(), Some("日本語-\u{1f600}"));
            assert!(matches!(
                compiled.spine_width,
                Some(JsonNum::Float(v)) if v == 12.5
            ));
            let pages = compiled.pages.unwrap();
            assert_eq!(pages.count, 1);
            assert_eq!(pages.paths, Some(vec![Some("ページ1.jpg".to_owned())]));
            // あ, い, う, U+20000 (CJK Ext B), あ = 5 counted chars (lone \ud800 -> U+FFFD = 0).
            assert_eq!(pages.char_count, 5);
            assert_eq!(compiled.sha256, want_sha);
        }
        // Truncated UTF-8 at EOF is rejected even at 1-byte chunks.
        let truncated = b"{\"a\":\"\xe3\x81\"}";
        assert!(
            compile_sidecar_reader(
                TrickleReader {
                    data: truncated,
                    pos: 0,
                    step: 1,
                },
                MAX_SIDECAR_BYTES
            )
            .is_none()
        );
    }

    #[test]
    fn streaming_enforces_plain_and_inflated_caps() {
        let dir = tempfile::tempdir().unwrap();
        let exact = br#"{"pages":[]}"#;
        let plain = dir.path().join("v.mokuro");
        fs::write(&plain, exact).unwrap();
        assert!(compile_sidecar_capped(&plain, exact.len() as u64).is_some());
        assert!(compile_sidecar_capped(&plain, exact.len() as u64 - 1).is_none());

        // Gzip bomb: tiny compressed file that inflates to 8 MiB of trailing whitespace.
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(b"{\"pages\":[]}").unwrap();
        let spaces = vec![b' '; 1 << 20];
        for _ in 0..8 {
            enc.write_all(&spaces).unwrap();
        }
        let bomb = enc.finish().unwrap();
        assert!(bomb.len() < 64 * 1024);
        let gz = dir.path().join("bomb.mokuro.gz");
        fs::write(&gz, &bomb).unwrap();
        assert!(compile_sidecar_capped(&gz, 4 << 20).is_none());
        assert!(compile_sidecar_capped(&gz, 9 << 20).is_some());

        // Raw compressed size over cap is rejected too (e.g. cap smaller than gz file).
        assert!(compile_sidecar_capped(&gz, (bomb.len() as u64) - 1).is_none());
    }
}
