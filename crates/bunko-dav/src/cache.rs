//! `Depth: infinity` PROPFIND cache (spec §10).
//!
//! Observable behaviour kept from 0.5.2: `Depth: infinity` is cached, keyed by the
//! normalised path (changed: a missing `Depth` or any spelling of `infinity` means the
//! same and is answered from the same cache; 0.5.2 walked those live, which let parallel
//! requests each hold a whole-library listing); the shared entry is generated anonymously
//! and always answers `allprop`; an authenticated caller of `/` or `/mokuro-reader` gets their own
//! progress files appended, and of any cached collection its own correction layers below it
//! (D27: the walk sets the cloud-root owner's physical ones aside in the entry); `gzip` is served when `Accept-Encoding` mentions it; entries
//! are fresh for `ttl`, then served stale while one background refresh runs, until
//! `stale_ttl`.
//!
//! Changed: a DAV write invalidates the affected entries AFTER it commits (0.5.2 refreshed
//! before the write and could cache the pre-write listing as fresh), a generation that
//! raced an invalidation is not stored, and the cache is bounded by bytes (LRU), not by
//! entry count alone. Entries are stored gzip-compressed: the multistatus prefix is
//! deflated once with a sync flush, so a per-user tail can be appended as a fresh deflate
//! stream and the gzip trailer computed with a CRC combine — no recompression per hit.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use futures_util::stream;
use http::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, VARY};
use http::{Response, StatusCode};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::propfind::{self, Mode, PropCtx};
use crate::resource::Roots;
use crate::xml::{MULTISTATUS_CLOSE, MULTISTATUS_OPEN};

#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// Total compressed bytes held (LRU beyond it).
    pub budget_bytes: usize,
    pub ttl: Duration,
    pub stale_ttl: Duration,
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            budget_bytes: 16 * 1024 * 1024,
            ttl: Duration::from_secs(120),
            stale_ttl: Duration::from_secs(86_400),
            max_entries: 32,
        }
    }
}

/// One compressed listing: gzip header + non-final deflate blocks of everything before
/// `</D:multistatus>`.
#[derive(Clone)]
struct Entry {
    gz_prefix: Bytes,
    crc: crc32fast::Hasher,
    raw_len: u64,
    /// The physical personal files the anonymous walk hid (D27), rendered: appended to
    /// the answer for the cloud-root owner only.
    owner_tail: Arc<str>,
    generated: Instant,
    last_used: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    bytes: usize,
    tick: u64,
    epoch: u64,
    refreshing: HashSet<String>,
    stopped: bool,
    debounce: Option<JoinHandle<()>>,
}

pub struct PropfindCache {
    cfg: CacheConfig,
    roots: Roots,
    state: Mutex<State>,
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    runtime: Option<Handle>,
    /// Listings generated at once for requests (cache fills and live Depth: 1 walks).
    /// Each holds a directory's member list plus its compressed output; without a bound,
    /// N parallel requests for N different folders would hold N of those.
    slots: Arc<tokio::sync::Semaphore>,
    /// The same bound for background refreshes, kept apart so a burst of them (every
    /// library change refreshes every cached listing) never makes a request wait.
    refresh_slots: Arc<tokio::sync::Semaphore>,
}

/// How many listings are generated at the same time for requests (see
/// [`PropfindCache`]`::slots`).
const GENERATION_SLOTS: usize = 4;

/// How many background refreshes run at the same time.
const REFRESH_SLOTS: usize = 2;

const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// A raw deflate stream compressed as it is fed and ended with a sync flush: byte-aligned
/// and without a final block, so another deflate stream may follow it.
///
/// Not `flate2::write::DeflateEncoder::flush`: that asks for the sync flush once, into
/// whatever is left of its 32 KiB buffer, then drains with `FlushCompress::None`. When the
/// flush must first write out a whole block (the encoder's block filled up while it
/// compressed the last few KiB it holds back) and that block does not fit, miniz stops
/// mid-flush and the `None` calls never finish it: the held-back input (up to 4 KiB of the
/// listing) was lost and the stream ended mid-block, so an identity answer came out short
/// of its Content-Length and a gzip one was corrupt.
struct SyncDeflate {
    raw: flate2::Compress,
    out: Vec<u8>,
}

impl SyncDeflate {
    /// Output room offered per call.
    const ROOM: usize = 32 * 1024;

    fn new(level: Compression) -> Self {
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(&GZIP_HEADER);
        Self {
            raw: flate2::Compress::new(level, false),
            out,
        }
    }

    fn write(&mut self, mut input: &[u8]) -> std::io::Result<()> {
        while !input.is_empty() {
            self.out.reserve(Self::ROOM);
            let (before_in, before_out) = (self.raw.total_in(), self.out.len());
            self.raw
                .compress_vec(input, &mut self.out, flate2::FlushCompress::None)
                .map_err(std::io::Error::other)?;
            let taken = (self.raw.total_in() - before_in) as usize;
            if taken == 0 && self.out.len() == before_out {
                return Err(std::io::Error::other("deflate made no progress"));
            }
            input = &input[taken..];
        }
        Ok(())
    }

    /// Sync-flush and hand back the stream. A sync call that leaves output room unused may
    /// only have drained what the previous call could not fit (miniz returns right after
    /// draining), so the flush is complete once two calls in a row leave room: the second
    /// had nothing to drain, so it compressed everything held back and wrote the sync
    /// marker (an extra, empty one when the first call had already finished).
    fn finish_sync(mut self) -> std::io::Result<Vec<u8>> {
        let mut roomy = 0;
        while roomy < 2 {
            self.out.reserve(Self::ROOM);
            self.raw
                .compress_vec(&[], &mut self.out, flate2::FlushCompress::Sync)
                .map_err(std::io::Error::other)?;
            roomy = if self.out.len() < self.out.capacity() {
                roomy + 1
            } else {
                0
            };
        }
        Ok(self.out)
    }
}

/// `MULTISTATUS_OPEN` plus whatever `body` writes, deflated as it is produced into a
/// gzip prefix without its final block. Blocking.
fn compress(level: Compression, body: impl FnOnce(&mut dyn FnMut(&str))) -> Option<Entry> {
    let mut crc = crc32fast::Hasher::new();
    let mut raw_len = 0u64;
    let mut enc = SyncDeflate::new(level);
    let mut failed = false;
    let mut feed = |chunk: &str| {
        crc.update(chunk.as_bytes());
        raw_len += chunk.len() as u64;
        if !failed && enc.write(chunk.as_bytes()).is_err() {
            failed = true;
        }
    };
    feed(MULTISTATUS_OPEN);
    body(&mut feed);
    if failed {
        return None;
    }
    let gz = enc.finish_sync().ok()?;
    Some(Entry {
        gz_prefix: Bytes::from(gz),
        crc,
        raw_len,
        owner_tail: Arc::from(""),
        generated: Instant::now(),
        last_used: 0,
    })
}

/// Largest identity `Depth: 1` response kept uncompressed before spilling into
/// [`SyncDeflate`] + `inflate_stream`. Covers a ~2,000-series root listing (~460 KiB for
/// 1,100 series) without paying deflate + inflate on an identity client, while capping a
/// 30k-member folder to its compressed size.
const LIVE_RAW_CAP: usize = 1024 * 1024;

enum LiveBody {
    Raw(Vec<u8>),
    Compressed(Entry),
}

/// Build an identity `Depth: 1` listing directly into a buffer up to [`LIVE_RAW_CAP`],
/// spilling transparently into [`SyncDeflate`] if it grows larger. Blocking.
fn collect_live_identity(body: impl FnOnce(&mut dyn FnMut(&str))) -> Option<LiveBody> {
    enum State {
        Raw(String),
        Spilled {
            enc: SyncDeflate,
            crc: crc32fast::Hasher,
            raw_len: u64,
            failed: bool,
        },
    }
    let mut initial = String::with_capacity(64 * 1024);
    initial.push_str(MULTISTATUS_OPEN);
    let mut state = State::Raw(initial);
    let mut feed = |chunk: &str| match &mut state {
        State::Raw(raw) => {
            if raw.len() + chunk.len() + MULTISTATUS_CLOSE.len() <= LIVE_RAW_CAP {
                raw.push_str(chunk);
            } else {
                let prev = std::mem::take(raw);
                let mut crc = crc32fast::Hasher::new();
                let mut enc = SyncDeflate::new(Compression::fast());
                crc.update(prev.as_bytes());
                crc.update(chunk.as_bytes());
                let raw_len = (prev.len() + chunk.len()) as u64;
                let failed =
                    enc.write(prev.as_bytes()).is_err() || enc.write(chunk.as_bytes()).is_err();
                state = State::Spilled {
                    enc,
                    crc,
                    raw_len,
                    failed,
                };
            }
        }
        State::Spilled {
            enc,
            crc,
            raw_len,
            failed,
        } => {
            crc.update(chunk.as_bytes());
            *raw_len += chunk.len() as u64;
            if !*failed && enc.write(chunk.as_bytes()).is_err() {
                *failed = true;
            }
        }
    };
    body(&mut feed);
    match state {
        State::Raw(mut raw) => {
            raw.push_str(MULTISTATUS_CLOSE);
            Some(LiveBody::Raw(raw.into_bytes()))
        }
        State::Spilled {
            enc,
            crc,
            raw_len,
            failed,
        } => {
            if failed {
                return None;
            }
            let gz = enc.finish_sync().ok()?;
            Some(LiveBody::Compressed(Entry {
                gz_prefix: Bytes::from(gz),
                crc,
                raw_len,
                owner_tail: Arc::from(""),
                generated: Instant::now(),
                last_used: 0,
            }))
        }
    }
}

/// A cache answer, before per-user injection.
pub(crate) struct Hit {
    entry: Entry,
}

impl Hit {
    /// The cloud-root owner's own corrections below the cached path, rendered.
    pub(crate) fn owner_tail(&self) -> &str {
        &self.entry.owner_tail
    }
}

impl PropfindCache {
    pub(crate) fn new(cfg: CacheConfig, roots: Roots) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            roots,
            state: Mutex::new(State::default()),
            flights: Mutex::new(HashMap::new()),
            runtime: Handle::try_current().ok(),
            slots: Arc::new(tokio::sync::Semaphore::new(GENERATION_SLOTS)),
            refresh_slots: Arc::new(tokio::sync::Semaphore::new(REFRESH_SLOTS)),
        })
    }

    /// Generate the anonymous allprop listing of `key`, compressed. Blocking. `None` when
    /// the path is not a resource (not cached; the live path answers it).
    fn generate(roots: &Roots, key: &str) -> Option<Entry> {
        let res = roots.lookup(key, None)?;
        let hidden = std::cell::RefCell::new(String::new());
        let mut entry = {
            let ctx = PropCtx {
                caller: None,
                locks: None,
                dead: None,
                hidden_personal: Some(&hidden),
            };
            compress(Compression::new(6), |feed| {
                propfind::walk(roots, &res, None, &Mode::AllProp, &ctx, feed)
            })?
        };
        entry.owner_tail = Arc::from(hidden.into_inner());
        Some(entry)
    }

    /// Run `body` (which writes the `<D:response>` elements of a listing) on a blocking
    /// thread, one of the bounded generation slots, and answer the 207 response.
    ///
    /// Gzip clients always compress while generating; identity clients keep small/medium
    /// listings (up to [`LIVE_RAW_CAP`]) uncompressed to avoid deflating and immediately
    /// inflating them, spilling to compressed streaming for huge folders.
    pub(crate) async fn live_response(
        &self,
        gzip: bool,
        body: impl FnOnce(&mut dyn FnMut(&str)) + Send + 'static,
    ) -> Option<Response<Body>> {
        let _slot = self.slots.clone().acquire_owned().await.ok()?;
        let built = bunko_core::mem::spawn_blocking(move || {
            if gzip {
                compress(Compression::fast(), body).map(LiveBody::Compressed)
            } else {
                collect_live_identity(body)
            }
        })
        .await
        .ok()
        .flatten()?;
        Some(match built {
            LiveBody::Compressed(entry) => respond(Hit { entry }, "", gzip),
            LiveBody::Raw(raw) => {
                let total = raw.len() as u64;
                let mut resp = Response::new(Body::from(raw));
                *resp.status_mut() = StatusCode::MULTI_STATUS;
                resp.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/xml; charset=utf-8"),
                );
                resp.headers_mut()
                    .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
                resp.headers_mut()
                    .insert(CONTENT_LENGTH, HeaderValue::from(total));
                resp.extensions_mut().insert(crate::ListingInfo {
                    raw_len: total,
                    gzip: false,
                });
                resp
            }
        })
    }

    fn insert(&self, key: &str, mut entry: Entry, epoch: u64) {
        let mut st = self.state.lock();
        if st.stopped || st.epoch != epoch {
            return; // an invalidation raced this generation: it may predate the write
        }
        let size = entry.gz_prefix.len();
        if size > self.cfg.budget_bytes {
            return;
        }
        if let Some(old) = st.entries.remove(key) {
            st.bytes -= old.gz_prefix.len();
        }
        while (st.bytes + size > self.cfg.budget_bytes || st.entries.len() >= self.cfg.max_entries)
            && !st.entries.is_empty()
        {
            let Some(victim) = st
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = st.entries.remove(&victim) {
                st.bytes -= old.gz_prefix.len();
            }
        }
        st.tick += 1;
        entry.last_used = st.tick;
        st.bytes += size;
        st.entries.insert(key.to_string(), entry);
    }

    /// Look the key up, generating it when absent or past `stale_ttl`; `None` when the
    /// path is not a resource.
    pub(crate) async fn get(self: &Arc<Self>, key: &str) -> Option<Hit> {
        if let Some(hit) = self.lookup_fresh(key) {
            return Some(hit);
        }
        let flight = self
            .flights
            .lock()
            .entry(key.to_string())
            .or_default()
            .clone();
        let _guard = flight.lock().await;
        if let Some(hit) = self.lookup_fresh(key) {
            return Some(hit);
        }
        let slot = self.slots.clone().acquire_owned().await.ok();
        let epoch = self.state.lock().epoch;
        let roots = self.roots.clone();
        let k = key.to_string();
        let entry = bunko_core::mem::spawn_blocking(move || Self::generate(&roots, &k))
            .await
            .ok()
            .flatten();
        drop(slot);
        if let Some(e) = &entry {
            self.insert(key, e.clone(), epoch);
        }
        self.flights.lock().remove(key);
        entry.map(|entry| Hit { entry })
    }

    /// A fresh or stale-but-servable entry (starting one background refresh when stale).
    fn lookup_fresh(self: &Arc<Self>, key: &str) -> Option<Hit> {
        let mut st = self.state.lock();
        st.tick += 1;
        let tick = st.tick;
        let entry = st.entries.get_mut(key)?;
        let age = entry.generated.elapsed();
        if age >= self.cfg.stale_ttl {
            return None;
        }
        entry.last_used = tick;
        let entry = entry.clone();
        if age >= self.cfg.ttl && !st.refreshing.contains(key) {
            st.refreshing.insert(key.to_string());
            drop(st);
            self.spawn_refresh(key.to_string());
        }
        Some(Hit { entry })
    }

    fn spawn_refresh(self: &Arc<Self>, key: String) {
        let Some(rt) = self.runtime.clone() else {
            self.state.lock().refreshing.remove(&key);
            return;
        };
        let this = Arc::clone(self);
        rt.spawn(async move {
            let slot = this.refresh_slots.clone().acquire_owned().await.ok();
            let epoch = this.state.lock().epoch;
            let roots = this.roots.clone();
            let k = key.clone();
            if let Ok(Some(entry)) =
                bunko_core::mem::spawn_blocking(move || Self::generate(&roots, &k)).await
            {
                this.insert(&key, entry, epoch);
            }
            drop(slot);
            this.state.lock().refreshing.remove(&key);
        });
    }

    /// Drop every entry whose listing contains (or is contained in) one of `paths`
    /// (virtual, normalised). Called after a DAV write commits.
    pub fn invalidate_paths(&self, paths: &[String]) {
        let mut st = self.state.lock();
        st.epoch += 1;
        let doomed: Vec<String> = st
            .entries
            .keys()
            .filter(|k| {
                paths.iter().any(|p| {
                    crate::paths::is_equal_or_child(k, p) || crate::paths::is_equal_or_child(p, k)
                })
            })
            .cloned()
            .collect();
        for k in doomed {
            if let Some(e) = st.entries.remove(&k) {
                st.bytes -= e.gz_prefix.len();
            }
        }
    }

    /// Clear everything.
    pub fn invalidate(&self) {
        let mut st = self.state.lock();
        st.epoch += 1;
        st.entries.clear();
        st.bytes = 0;
    }

    /// Background-refresh every cached key (stale entries stay servable meanwhile).
    pub fn refresh_all(self: &Arc<Self>) {
        let keys: Vec<String> = {
            let mut st = self.state.lock();
            let keys: Vec<String> = st
                .entries
                .keys()
                .filter(|k| !st.refreshing.contains(*k))
                .cloned()
                .collect();
            for k in &keys {
                st.refreshing.insert(k.clone());
            }
            keys
        };
        for k in keys {
            self.spawn_refresh(k);
        }
    }

    /// Debounced [`refresh_all`](Self::refresh_all): fires after `delay` of quiet (the
    /// filesystem watcher and the metadata publisher call this). A no-op after
    /// [`stop`](Self::stop). Without a tokio runtime it simply clears the cache.
    pub fn schedule_refresh(self: &Arc<Self>, delay: Duration) {
        let mut st = self.state.lock();
        if st.stopped {
            return;
        }
        if let Some(h) = st.debounce.take() {
            h.abort();
        }
        let Some(rt) = self.runtime.clone() else {
            drop(st);
            self.invalidate();
            return;
        };
        let this = Arc::clone(self);
        st.debounce = Some(rt.spawn(async move {
            tokio::time::sleep(delay).await;
            tracing::debug!("PROPFIND cache: debounced refresh");
            this.refresh_all();
        }));
    }

    /// Generate `path`'s entry in the background (server start-up).
    pub fn warm(self: &Arc<Self>, path: &str) {
        let key = crate::paths::normalize(path);
        let Some(rt) = self.runtime.clone() else {
            return;
        };
        let this = Arc::clone(self);
        rt.spawn(async move {
            let started = Instant::now();
            if let Some(hit) = this.get(&key).await {
                tracing::info!(
                    path = %key,
                    raw_mb = hit.entry.raw_len as f64 / 1048576.0,
                    gzip_kb = hit.entry.gz_prefix.len() as f64 / 1024.0,
                    secs = started.elapsed().as_secs_f64(),
                    "PROPFIND cache warmed"
                );
            }
        });
    }

    /// Cancel the debounce timer and refuse future ones (shutdown).
    pub fn stop(&self) {
        let mut st = self.state.lock();
        st.stopped = true;
        if let Some(h) = st.debounce.take() {
            h.abort();
        }
    }

    /// `(entries, compressed bytes)` held.
    pub fn usage(&self) -> (usize, usize) {
        let st = self.state.lock();
        (st.entries.len(), st.bytes)
    }
}

/// Build the 207 answer of a hit with `tail_xml` (injected responses) appended.
pub(crate) fn respond(hit: Hit, tail_xml: &str, gzip: bool) -> Response<Body> {
    let mut tail = String::with_capacity(tail_xml.len() + MULTISTATUS_CLOSE.len());
    tail.push_str(tail_xml);
    tail.push_str(MULTISTATUS_CLOSE);
    let total = hit.entry.raw_len + tail.len() as u64;
    let mut resp = if gzip {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
        let tail_deflated = enc
            .write_all(tail.as_bytes())
            .and_then(|_| enc.finish())
            .unwrap_or_default();
        let mut crc = hit.entry.crc.clone();
        crc.update(tail.as_bytes());
        let mut trailer = Vec::with_capacity(8);
        trailer.extend_from_slice(&crc.finalize().to_le_bytes());
        trailer.extend_from_slice(&(total as u32).to_le_bytes());
        let len = hit.entry.gz_prefix.len() + tail_deflated.len() + trailer.len();
        let parts: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(hit.entry.gz_prefix.clone()),
            Ok(Bytes::from(tail_deflated)),
            Ok(Bytes::from(trailer)),
        ];
        let mut r = Response::new(Body::from_stream(stream::iter(parts)));
        r.headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        r.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(len));
        r
    } else {
        let body = inflate_stream(
            hit.entry.gz_prefix.slice(GZIP_HEADER.len()..),
            Bytes::from(tail),
        );
        let mut r = Response::new(body);
        r.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(total));
        r
    };
    *resp.status_mut() = StatusCode::MULTI_STATUS;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    // For the request accounting: what the listing is before compression.
    resp.extensions_mut().insert(crate::ListingInfo {
        raw_len: total,
        gzip,
    });
    resp
}

/// Stream the inflated prefix in 64 KiB chunks, then the tail (identity clients).
fn inflate_stream(deflated: Bytes, tail: Bytes) -> Body {
    struct St {
        input: Bytes,
        pos: usize,
        dec: flate2::Decompress,
        tail: Option<Bytes>,
        done: bool,
    }
    let st = St {
        input: deflated,
        pos: 0,
        dec: flate2::Decompress::new(false),
        tail: Some(tail),
        done: false,
    };
    let s = stream::unfold(st, |mut st| async move {
        if !st.done {
            let mut out = Vec::with_capacity(64 * 1024);
            // Not done when the input runs out: a decompressor may still hold output then
            // (miniz does not with these chunk sizes; other flate2 backends may).
            while out.len() < out.capacity() {
                let (before_in, before_out) = (st.dec.total_in(), out.len());
                let res = st.dec.decompress_vec(
                    &st.input[st.pos..],
                    &mut out,
                    flate2::FlushDecompress::Sync,
                );
                st.pos += (st.dec.total_in() - before_in) as usize;
                match res {
                    Err(e) => {
                        return Some((
                            Err(std::io::Error::other(e)),
                            St {
                                done: true,
                                tail: None,
                                ..st
                            },
                        ));
                    }
                    // No progress either way: everything is out.
                    Ok(_) if st.dec.total_in() == before_in && out.len() == before_out => {
                        st.done = true;
                        break;
                    }
                    Ok(_) => {}
                }
            }
            if !out.is_empty() {
                return Some((Ok(Bytes::from(out)), st));
            }
        }
        let tail = st.tail.take()?;
        Some((Ok(tail), st))
    });
    Body::from_stream(s)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use http_body_util::BodyExt;

    use super::*;

    /// Deterministic text deflate barely shrinks (all literals), so the encoder ends a
    /// block every ~60 KB of it at both levels.
    fn noise(len: usize) -> String {
        const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut seed = 1u64;
        (0..len)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ALNUM[((seed >> 33) % ALNUM.len() as u64) as usize] as char
            })
            .collect()
    }

    async fn body_of(resp: Response<Body>) -> (Option<u64>, Vec<u8>) {
        let len = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse().ok());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (len, body.to_vec())
    }

    /// Regression (an identity `Depth: 1` answer came out 1113 bytes short of its
    /// Content-Length): ending a listing's deflate stream could need to write out a whole
    /// block first, and when that block did not fit the encoder's buffer the rest of the
    /// flush was dropped with up to 4 KiB of the listing. Sizes 97 bytes apart (less than
    /// either level's lookahead) from 50 to 100 KB cross a block boundary at both levels in
    /// use, so some of them end a block inside the final flush.
    #[tokio::test]
    async fn listings_round_trip_at_every_size() {
        let text = noise(100_000);
        let mut wrong = Vec::new();
        for level in [Compression::fast(), Compression::new(6)] {
            for n in (50_000..text.len()).step_by(97) {
                let entry = compress(level, |feed| feed(&text[..n])).unwrap();
                let mut want = String::from(MULTISTATUS_OPEN);
                want.push_str(&text[..n]);
                want.push_str(MULTISTATUS_CLOSE);
                let case = format!("level {}, {n} bytes", level.level());

                let hit = Hit {
                    entry: entry.clone(),
                };
                let (len, ident) = body_of(respond(hit, "", false)).await;
                assert_eq!(len, Some(want.len() as u64), "{case}");
                if ident != want.as_bytes() {
                    wrong.push(format!(
                        "identity, {case}: {} of {}",
                        ident.len(),
                        want.len()
                    ));
                }

                let (len, gz) = body_of(respond(Hit { entry }, "", true)).await;
                assert_eq!(len, Some(gz.len() as u64), "{case}");
                let mut unzipped = Vec::new();
                let read = flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut unzipped);
                if read.is_err() || unzipped != want.as_bytes() {
                    wrong.push(format!("gzip, {case}: {read:?}"));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong answers, e.g. {:#?}",
            wrong.len(),
            &wrong[..wrong.len().min(6)]
        );
    }

    #[tokio::test]
    async fn live_identity_matches_compressed_below_and_above_raw_cap() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            library: dir.path().to_path_buf(),
            users: dir.path().to_path_buf(),
            history: Default::default(),
        };
        let cache = PropfindCache::new(CacheConfig::default(), roots);
        for size in [1_000usize, 200_000, LIVE_RAW_CAP + 4096] {
            let payload = noise(size);
            let want = format!("{MULTISTATUS_OPEN}{payload}{MULTISTATUS_CLOSE}");
            let p_for_live = payload.clone();
            let resp = cache
                .live_response(false, move |feed| {
                    for chunk in p_for_live.as_bytes().chunks(64 * 1024) {
                        feed(std::str::from_utf8(chunk).unwrap());
                    }
                })
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::MULTI_STATUS);
            assert_eq!(
                resp.headers().get(CONTENT_TYPE).unwrap(),
                "application/xml; charset=utf-8"
            );
            assert_eq!(resp.headers().get(VARY).unwrap(), "Accept-Encoding");
            assert!(resp.headers().get(CONTENT_ENCODING).is_none());
            let (len, got) = body_of(resp).await;
            assert_eq!(len, Some(want.len() as u64), "size={size}");
            assert_eq!(got, want.as_bytes(), "size={size}");
        }
    }
}

#[cfg(test)]
#[path = "cache_diff.rs"]
mod diff;
