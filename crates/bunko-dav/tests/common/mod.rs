//! Shared helpers for the bunko-dav integration tests: a temp storage tree, a recording
//! `DavHooks`, request builders and archive makers.
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use bunko_core::{Role, StorageLayout};
use bunko_dav::{AuditEvent, Dav, DavConfig, DavContext, DavHooks, HookGuard, PutFollowUp};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::BodyExt;
use parking_lot::Mutex;

/// Every hook call, as text, in order.
#[derive(Default)]
pub struct Recorder {
    pub calls: Mutex<Vec<String>>,
    pub audits: Mutex<Vec<AuditEvent>>,
    pub follow_up: Mutex<Option<PutFollowUp>>,
    /// `ocr_sidecar_staged` calls, as `<parent>/<name>` of the destination (kept apart
    /// from `calls`, whose exact lists other tests compare).
    pub staged: Mutex<Vec<String>>,
    /// An archive MOVE's notices, in order (apart from `calls` too): `moving a b` before
    /// the rename, `moved a b` (the hook after it), `over a b` when the notice's guard
    /// is dropped.
    pub moves: Arc<Mutex<Vec<String>>>,
    /// `archive_moving` removes the source first: the rename that follows fails.
    pub fail_moves: std::sync::atomic::AtomicBool,
    /// The volumes the server has a record of, the library they are looked for in, and
    /// whether it cannot say.
    pub known: Mutex<Vec<String>>,
    pub library: Mutex<PathBuf>,
    pub silent: std::sync::atomic::AtomicBool,
    /// Is the place there of what the library does not list? Unset: only when nothing that is
    /// known is missing.
    pub there: Mutex<Option<bool>>,
    /// How long the record of a new series folder's owner takes.
    pub slow_owner: Mutex<std::time::Duration>,
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

impl Recorder {
    pub fn moves(&self) -> Vec<String> {
        self.moves.lock().clone()
    }
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
    pub fn has(&self, needle: &str) -> bool {
        self.calls.lock().iter().any(|c| c == needle)
    }
    pub fn audits(&self) -> Vec<AuditEvent> {
        self.audits.lock().clone()
    }
    fn push(&self, s: String) {
        self.calls.lock().push(s);
    }
    pub fn know(&self, volumes: &[&str]) {
        *self.known.lock() = volumes.iter().map(|v| v.to_string()).collect();
    }
    fn forget(&self, gone: impl Fn(&str) -> bool) {
        self.known.lock().retain(|v| !gone(v));
    }
}

impl DavHooks for Recorder {
    fn audit(&self, event: AuditEvent) {
        self.push(format!(
            "audit {} {} {}",
            event.action, event.target_type, event.target_path
        ));
        self.audits.lock().push(event);
    }
    fn record_volume_upload(&self, rel: &str, actor: &str, existed_before: bool) {
        self.push(format!(
            "record_volume_upload {rel} {actor} {existed_before}"
        ));
        if rel.ends_with(".cbz") {
            self.known.lock().push(rel.to_string());
        }
    }
    fn forget_volume_upload(&self, rel: &str) {
        self.push(format!("forget_volume_upload {rel}"));
        self.forget(|v| v == rel);
    }
    fn forget_volume_uuid(&self, rel: &str) {
        self.push(format!("forget_volume_uuid {rel}"));
    }
    fn forget_ocr_sidecars_of_volume(&self, rel: &str) {
        self.push(format!("forget_ocr_sidecars_of_volume {rel}"));
    }
    fn forget_ocr_sidecar(&self, rel: &str) {
        self.push(format!("forget_ocr_sidecar {rel}"));
    }
    fn rename_volume_upload(&self, old: &str, new: &str, _out_of_sight: bool) {
        self.push(format!("rename_volume_upload {old} {new}"));
    }
    fn forget_volume_uploads_under_prefix(&self, p: &str) {
        self.push(format!("forget_volume_uploads_under_prefix {p}"));
        self.forget(|v| v.starts_with(&format!("{p}/")));
    }
    fn hidden_volumes(&self, rel: &str) -> Option<Vec<String>> {
        let library = self.library.lock().clone();
        let silent = self.silent.load(std::sync::atomic::Ordering::SeqCst);
        if silent || bunko_store::fs::read_dir(&library).is_err() {
            return None;
        }
        // The archive of a name like `S/V.edit.mokuro`, and all below a folder.
        let name = rel.rfind('/').map_or(0, |at| at + 1);
        let stem = rel[name..].split('.').next().unwrap_or_default();
        let (archive, below) = (format!("{}{stem}.cbz", &rel[..name]), format!("{rel}/"));
        let mut hidden = self.known.lock().clone();
        hidden.retain(|v| *v == archive || v.starts_with(&below));
        hidden.retain(|v| !bunko_store::fs::exists(library.join(v)));
        Some(hidden)
    }
    fn is_gone(&self, rel: &str) -> bool {
        let there = *self.there.lock();
        match there {
            Some(there) => there && bunko_store::fs::read_dir(&*self.library.lock()).is_ok(),
            None => self.hidden_volumes(rel).is_some_and(|v| v.is_empty()),
        }
    }
    fn left_by_a_delete(&self, rel: &str, left: &[PathBuf]) -> bool {
        let now = bunko_dav::left_versions(left);
        let target = format!("/mokuro-reader/{rel}");
        let is_its = |e: &AuditEvent| {
            let left = e.details.as_ref().and_then(|details| details.get("left"));
            let its = |(name, version)| left.is_some_and(|left| left.get(name) == Some(version));
            e.action == "delete" && e.target_path == target && now.iter().all(its)
        };
        now.len() == left.len()
            && !self.known.lock().iter().any(|v| v == rel)
            && self.audits.lock().iter().any(is_its)
    }
    fn forget_ocr_sidecars_under_prefix(&self, p: &str) {
        self.push(format!("forget_ocr_sidecars_under_prefix {p}"));
    }
    fn forget_volume_uuids_under_prefix(&self, p: &str) {
        self.push(format!("forget_volume_uuids_under_prefix {p}"));
    }
    fn forget_other_spellings(&self, rels: &[String]) {
        self.push(format!("forget_other_spellings {}", rels.join(", ")));
    }
    fn rename_ocr_sidecars_under_prefix(&self, o: &str, n: &str) {
        self.push(format!("rename_ocr_sidecars_under_prefix {o} {n}"));
    }
    fn rename_volume_uuids_under_prefix(&self, o: &str, n: &str) {
        self.push(format!("rename_volume_uuids_under_prefix {o} {n}"));
    }
    fn series_folder_created(&self, rel: &str, actor: &str) {
        self.push(format!("series_folder_created {rel} {actor}"));
        let slow = *self.slow_owner.lock();
        std::thread::sleep(slow);
    }
    fn series_folder_removed(&self, rel: &str) {
        self.push(format!("series_folder_removed {rel}"));
    }
    fn series_folder_moved(&self, old: &str, new: &str, _joins: bool) {
        self.push(format!("series_folder_moved {old} {new}"));
    }
    fn primary_sidecar_leaving(&self, rel: &str, _sidecar: &Path, _cbz: &Path) {
        self.push(format!("primary_sidecar_leaving {rel}"));
    }
    fn archives_removed(&self, paths: &[PathBuf]) {
        for p in paths {
            self.push(format!(
                "archives_removed {}",
                p.file_name().unwrap().to_string_lossy()
            ));
        }
    }
    fn archive_arrived(&self, cbz: &Path) {
        self.push(format!(
            "archive_arrived {}",
            cbz.file_name().unwrap().to_string_lossy()
        ));
    }
    fn archive_moving(&self, from: &Path, to: &Path) -> HookGuard {
        let pair = format!("{} {}", file_name(from), file_name(to));
        self.moves.lock().push(format!("moving {pair}"));
        if self.fail_moves.load(std::sync::atomic::Ordering::SeqCst) {
            std::fs::remove_file(from).unwrap();
        }
        struct Over(Arc<Mutex<Vec<String>>>, String);
        impl Drop for Over {
            fn drop(&mut self) {
                self.0.lock().push(format!("over {}", self.1));
            }
        }
        HookGuard::new(Over(self.moves.clone(), pair))
    }
    fn archive_moved(&self, from: &Path, to: &Path) {
        self.moves
            .lock()
            .push(format!("moved {} {}", file_name(from), file_name(to)));
    }
    fn put_follow_up(&self, _cbz: &Path, series: &str, volume: &str) -> Option<PutFollowUp> {
        self.push(format!("put_follow_up {series} {volume}"));
        self.follow_up.lock().clone()
    }
    fn library_changed(&self, _paths: &[PathBuf]) {
        self.push("library_changed".to_string());
    }
    fn ocr_sidecar_staged(&self, dest: &Path, _staged: &Path) {
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        self.staged
            .lock()
            .push(format!("{}/{}", name(dest.parent().unwrap()), name(dest)));
    }
}

pub struct Env {
    pub dir: tempfile::TempDir,
    pub base: PathBuf,
    pub dav: Dav,
    pub hooks: Arc<Recorder>,
}

impl Env {
    /// The fixture of `tests/integration/test_webdav_ops.py` (without its empty
    /// `library/thumbnails/`, which a start removes since 0.8).
    pub fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        std::fs::create_dir_all(base.join("library")).unwrap();
        std::fs::create_dir_all(base.join("inbox")).unwrap();
        std::fs::create_dir_all(base.join("users/reader")).unwrap();
        std::fs::create_dir_all(base.join("users/uploader")).unwrap();
        std::fs::write(base.join("library/manga1.cbz"), b"fake cbz content 1").unwrap();
        std::fs::write(base.join("library/manga2.cbz"), b"fake cbz content 2").unwrap();
        std::fs::create_dir_all(base.join("library/series")).unwrap();
        std::fs::write(base.join("library/series/vol1.cbz"), b"volume 1").unwrap();
        std::fs::write(
            base.join("users/reader/volume-data.json"),
            b"reader progress",
        )
        .unwrap();
        Self::with_base(dir, base)
    }

    pub fn with_base(dir: tempfile::TempDir, base: PathBuf) -> Env {
        Self::with_config(dir, base, DavConfig::default())
    }

    pub fn with_config(dir: tempfile::TempDir, base: PathBuf, config: DavConfig) -> Env {
        let dav = Dav::new(&StorageLayout::new(&base), config).unwrap();
        let hooks = Recorder::default();
        *hooks.library.lock() = std::fs::canonicalize(base.join("library")).unwrap_or_default();
        Env {
            dir,
            base,
            dav,
            hooks: Arc::new(hooks),
        }
    }

    pub fn lib(&self, rel: &str) -> PathBuf {
        self.base.join("library").join(rel)
    }

    pub fn ctx(&self, user: Option<&str>) -> DavContext {
        let hooks: Arc<dyn DavHooks> = self.hooks.clone();
        match user {
            None => DavContext::anonymous(hooks),
            Some(u) => {
                let role = match u {
                    "reader" => Role::Registered,
                    "uploader" => Role::Uploader,
                    "editor" => Role::Editor,
                    _ => Role::Admin,
                };
                DavContext::user(u, role, hooks)
            }
        }
    }

    pub async fn send(&self, user: Option<&str>, req: Request<Body>) -> Resp {
        let resp = self.dav.handle(req, self.ctx(user)).await;
        Resp::read(resp).await
    }

    pub async fn send_ctx(&self, ctx: DavContext, req: Request<Body>) -> Resp {
        Resp::read(self.dav.handle(req, ctx).await).await
    }

    /// Request with optional headers and body (Content-Length set from the body unless
    /// a header overrides it; `content_length: Some(None)` removes it, like chunked).
    pub async fn req(
        &self,
        user: Option<&str>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Resp {
        self.send(user, request(method, path, headers, body)).await
    }
}

pub fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8080");
    let mut has_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_len = true;
            if v.is_empty() {
                continue;
            }
        }
        b = b.header(*k, *v);
    }
    if !has_len && !body.is_empty() {
        b = b.header("content-length", body.len().to_string());
    }
    b.body(Body::from(body.to_vec())).unwrap()
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Resp {
    pub async fn read(resp: Response<Body>) -> Resp {
        let (parts, body) = resp.into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        Resp {
            status: parts.status,
            headers: parts.headers,
            body,
        }
    }
    pub fn code(&self) -> u16 {
        self.status.as_u16()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.text()))
    }
}

/// A zip like Python's `zipfile.ZipFile(..., "w")` writes (deflate), one page per index.
pub fn cbz_bytes(pages: usize) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for i in 0..pages {
            zw.start_file(format!("{i:03}.jpg"), opts).unwrap();
            zw.write_all(format!("fake image bytes {i}").as_bytes())
                .unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

/// Two stored members `000.jpg` (A*4000) and `001.jpg` (B*4000).
pub fn cbz_ab() -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("000.jpg", opts).unwrap();
        zw.write_all(&[b'A'; 4000]).unwrap();
        zw.start_file("001.jpg", opts).unwrap();
        zw.write_all(&[b'B'; 4000]).unwrap();
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn flip_in(mut data: Vec<u8>, needle: u8) -> Vec<u8> {
    let at = data
        .windows(100)
        .position(|w| w.iter().all(|b| *b == needle))
        .unwrap();
    data[at + 50] ^= 0xFF;
    data
}

/// Directory intact, `001.jpg` fails its CRC.
pub fn damaged_cbz() -> Vec<u8> {
    flip_in(cbz_ab(), b'B')
}

/// Directory intact, `000.jpg` fails its CRC.
pub fn damaged_cbz_other() -> Vec<u8> {
    flip_in(cbz_ab(), b'A')
}

/// Every central-directory entry claims `uncompressed` bytes.
pub fn declaring(mut data: Vec<u8>, uncompressed: u32) -> Vec<u8> {
    let mut i = 0;
    while i + 4 <= data.len() {
        if &data[i..i + 4] == b"PK\x01\x02" {
            data[i + 24..i + 28].copy_from_slice(&uncompressed.to_le_bytes());
        }
        i += 1;
    }
    data
}

/// A stored zip whose member says it is bzip2 (method 12) everywhere.
pub fn bzip2_cbz() -> Vec<u8> {
    let mut data = cbz_ab();
    let mut i = 0;
    while i + 4 <= data.len() {
        if &data[i..i + 4] == b"PK\x03\x04" {
            data[i + 8..i + 10].copy_from_slice(&12u16.to_le_bytes());
        }
        if &data[i..i + 4] == b"PK\x01\x02" {
            data[i + 10..i + 12].copy_from_slice(&12u16.to_le_bytes());
        }
        i += 1;
    }
    data
}

pub fn digest_header(body: &[u8], algo: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    let raw = if algo == "sha-512" {
        sha2::Sha512::digest(body).to_vec()
    } else {
        sha2::Sha256::digest(body).to_vec()
    };
    format!(
        "{algo}=:{}:",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

/// Dotfiles left in a folder (staging leftovers).
pub fn leftovers(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    v.sort();
    v
}

pub fn decode_gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// Does `dir` hold two entries after writing both spellings of a name? A fixture
/// capability check (only a case-sensitive filesystem can), for the few assertions
/// about a state an insensitive disk cannot hold. Never used by production code.
pub fn holds_two_spellings(dir: &Path, a: &str, b: &str) -> bool {
    let names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.iter().any(|n| n == a) && names.iter().any(|n| n == b)
}
