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
/// `</D:multistatus>` (`full_gz[..prefix_len]`), followed by the rest of the answer with
/// no injected tail: `</D:multistatus>` deflated at level 6 and the gzip trailer, the
/// bytes [`respond`] would build for it. A hit without a tail is served as `full_gz`.
#[derive(Clone)]
struct Entry {
    full_gz: Bytes,
    prefix_len: usize,
    crc: crc32fast::Hasher,
    raw_len: u64,
    /// The physical personal files the anonymous walk hid (D27), rendered: appended to
    /// the answer for the cloud-root owner only.
    owner_tail: Arc<str>,
    generated: Instant,
    last_used: u64,
}

impl Entry {
    pub(super) fn from_prefix(mut gz: Vec<u8>, crc: crc32fast::Hasher, raw_len: u64) -> Self {
        let prefix_len = gz.len();
        let close_deflated = deflated_close();
        let mut final_crc = crc.clone();
        final_crc.update(MULTISTATUS_CLOSE.as_bytes());
        let final_len = raw_len + MULTISTATUS_CLOSE.len() as u64;
        gz.reserve(close_deflated.len() + 8);
        gz.extend_from_slice(&close_deflated);
        gz.extend_from_slice(&final_crc.finalize().to_le_bytes());
        gz.extend_from_slice(&(final_len as u32).to_le_bytes());
        Entry {
            full_gz: Bytes::from(gz),
            prefix_len,
            crc,
            raw_len,
            owner_tail: Arc::from(""),
            generated: Instant::now(),
            last_used: 0,
        }
    }

    fn gz_prefix(&self) -> Bytes {
        self.full_gz.slice(..self.prefix_len)
    }

    /// What the entry holds, for the cache's byte budget.
    fn byte_len(&self) -> usize {
        self.full_gz.len()
    }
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
    flights: Flights,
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
    Some(Entry::from_prefix(gz, crc, raw_len))
}

/// Maximum raw XML size buffered directly for a live identity (`Depth: 1`) response
/// before spilling into the streaming deflate path in the same walk.
pub(super) const LIVE_IDENTITY_CAP: usize = 256 * 1024;

enum LiveIdentity {
    Raw(String),
    Compressed(Entry),
}

/// One-pass live identity collector: buffers raw XML up to [`LIVE_IDENTITY_CAP`]
/// (including `MULTISTATUS_CLOSE`), avoiding deflate + reinflation for normal folders;
/// on first overflow, feeds the accumulated prefix and crossing chunk once into
/// [`SyncDeflate`] and finishes the same walk compressed.
fn compress_identity(body: impl FnOnce(&mut dyn FnMut(&str))) -> Option<LiveIdentity> {
    enum Acc {
        Raw(String),
        Deflate {
            crc: crc32fast::Hasher,
            raw_len: u64,
            enc: SyncDeflate,
            failed: bool,
        },
    }
    let mut acc = Acc::Raw(String::from(MULTISTATUS_OPEN));
    let mut feed = |chunk: &str| match &mut acc {
        Acc::Raw(buf) => {
            if buf.len() + chunk.len() + MULTISTATUS_CLOSE.len() <= LIVE_IDENTITY_CAP {
                buf.push_str(chunk);
            } else {
                let prefix = std::mem::take(buf);
                let mut crc = crc32fast::Hasher::new();
                let mut raw_len = 0u64;
                let mut enc = SyncDeflate::new(Compression::fast());
                let mut failed = false;
                for piece in [prefix.as_bytes(), chunk.as_bytes()] {
                    crc.update(piece);
                    raw_len += piece.len() as u64;
                    if !failed && enc.write(piece).is_err() {
                        failed = true;
                    }
                }
                drop(prefix);
                acc = Acc::Deflate {
                    crc,
                    raw_len,
                    enc,
                    failed,
                };
            }
        }
        Acc::Deflate {
            crc,
            raw_len,
            enc,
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
    match acc {
        Acc::Raw(mut buf) => {
            buf.push_str(MULTISTATUS_CLOSE);
            Some(LiveIdentity::Raw(buf))
        }
        Acc::Deflate {
            crc,
            raw_len,
            enc,
            failed,
        } => {
            if failed {
                return None;
            }
            let gz = enc.finish_sync().ok()?;
            Some(LiveIdentity::Compressed(Entry::from_prefix(
                gz, crc, raw_len,
            )))
        }
    }
}

/// The listings being generated, by key: requests for one listing take turns, so the
/// first generates it and the rest find it cached. One that could not be cached (the
/// library changed meanwhile) helps nobody who waits: its entry goes at once
/// ([`Flight::retire`]), and whoever comes later does not stand behind them.
type Flights = Mutex<HashMap<String, Turns>>;

#[derive(Default)]
struct Turns {
    turn: Arc<tokio::sync::Mutex<()>>,
    /// The requests in it, counted under the map's lock.
    here: usize,
}

/// One request's part in a [`Flights`] entry. The last to leave takes the entry with it,
/// also when its request is given up while it waits. The entry under the key can be a
/// later one than this request's: only its own is counted down or taken.
struct Flight<'a> {
    flights: &'a Flights,
    key: &'a str,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl<'a> Flight<'a> {
    fn join(flights: &'a Flights, key: &'a str) -> Self {
        let mut map = flights.lock();
        let turns = map.entry(key.to_string()).or_default();
        turns.here += 1;
        let turn = turns.turn.clone();
        Self { flights, key, turn }
    }

    fn leave(&self) {
        let mut map = self.flights.lock();
        if let Some(turns) = map.get_mut(self.key)
            && Arc::ptr_eq(&turns.turn, &self.turn)
        {
            turns.here -= 1;
            if turns.here == 0 {
                map.remove(self.key);
            }
        }
    }

    /// Take the entry out while others still wait in it: they go on taking turns among
    /// themselves, and the next to come starts a new one.
    fn retire(&self) {
        let mut map = self.flights.lock();
        if map
            .get(self.key)
            .is_some_and(|turns| Arc::ptr_eq(&turns.turn, &self.turn))
        {
            map.remove(self.key);
        }
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.leave();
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
    /// thread, one of the bounded generation slots, and answer the result like a cache
    /// hit: compressed while generated, so a huge `Depth: 1` folder costs its compressed
    /// size per request, not its XML size.
    pub(crate) async fn live(
        &self,
        body: impl FnOnce(&mut dyn FnMut(&str)) + Send + 'static,
    ) -> Option<Hit> {
        let slot = self.slots.clone().acquire_owned().await.ok()?;
        let entry = bunko_core::mem::spawn_blocking(move || {
            let _slot = slot;
            compress(Compression::fast(), body)
        })
        .await
        .ok()
        .flatten()?;
        Some(Hit { entry })
    }

    /// Run `body` under one bounded generation slot and build the 207 response without
    /// caching it. Gzip answers use the streaming compressor; identity answers stay raw
    /// up to [`LIVE_IDENTITY_CAP`] and spill into the same compressor on overflow in a
    /// single walk.
    pub(crate) async fn live_respond(
        &self,
        gzip: bool,
        body: impl FnOnce(&mut dyn FnMut(&str)) + Send + 'static,
    ) -> Option<Response<Body>> {
        if gzip {
            let hit = self.live(body).await?;
            return Some(respond(hit, String::new(), true));
        }
        let slot = self.slots.clone().acquire_owned().await.ok()?;
        let out = bunko_core::mem::spawn_blocking(move || {
            let _slot = slot;
            compress_identity(body)
        })
        .await
        .ok()
        .flatten()?;
        match out {
            LiveIdentity::Raw(xml) => {
                let total = xml.len() as u64;
                let mut r = Response::new(Body::from(xml));
                r.headers_mut()
                    .insert(CONTENT_LENGTH, HeaderValue::from(total));
                Some(finalize_response(r, total, false))
            }
            LiveIdentity::Compressed(entry) => Some(respond(Hit { entry }, String::new(), false)),
        }
    }

    /// Whether the entry was taken.
    fn insert(&self, key: &str, mut entry: Entry, epoch: u64) -> bool {
        let mut st = self.state.lock();
        if st.stopped || st.epoch != epoch {
            return false; // an invalidation raced this generation: it may predate the write
        }
        let size = entry.byte_len();
        if size > self.cfg.budget_bytes {
            return false;
        }
        if let Some(old) = st.entries.remove(key) {
            st.bytes -= old.byte_len();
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
                st.bytes -= old.byte_len();
            }
        }
        st.tick += 1;
        entry.last_used = st.tick;
        st.bytes += size;
        st.entries.insert(key.to_string(), entry);
        true
    }

    /// Look the key up, generating it when absent or past `stale_ttl`; `None` when the
    /// path is not a resource.
    pub(crate) async fn get(self: &Arc<Self>, key: &str) -> Option<Hit> {
        if let Some(hit) = self.lookup_fresh(key) {
            return Some(hit);
        }
        let flight = Flight::join(&self.flights, key);
        let _turn = flight.turn.lock().await;
        if let Some(hit) = self.lookup_fresh(key) {
            return Some(hit);
        }
        let slot = self.slots.clone().acquire_owned().await.ok();
        let epoch = self.state.lock().epoch;
        let roots = self.roots.clone();
        let k = key.to_string();
        let entry = bunko_core::mem::spawn_blocking(move || {
            let _slot = slot;
            Self::generate(&roots, &k)
        })
        .await
        .ok()
        .flatten();
        let cached = entry
            .as_ref()
            .is_some_and(|e| self.insert(key, e.clone(), epoch));
        if !cached {
            flight.retire();
        }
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
            if let Ok(Some(entry)) = bunko_core::mem::spawn_blocking(move || {
                let _slot = slot;
                Self::generate(&roots, &k)
            })
            .await
            {
                this.insert(&key, entry, epoch);
            }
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
                st.bytes -= e.byte_len();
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
                    gzip_kb = hit.entry.byte_len() as f64 / 1024.0,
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

/// `MULTISTATUS_CLOSE` deflated at level 6 by a fresh encoder: what [`respond`] deflates
/// for a hit with no injected tail, built once.
fn deflated_close() -> Bytes {
    static CLOSE: std::sync::OnceLock<Bytes> = std::sync::OnceLock::new();
    CLOSE
        .get_or_init(|| {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
            let bytes = enc
                .write_all(MULTISTATUS_CLOSE.as_bytes())
                .and_then(|_| enc.finish())
                .unwrap_or_default();
            Bytes::from(bytes)
        })
        .clone()
}

/// Bounded pool of level-6 raw deflate encoders for per-user PROPFIND tails.
///
/// Initializing `DeflateEncoder::new(_, Compression::new(6))` allocates and zeroes a
/// ~320 KiB compressor state; reusing up to `MAX_TAIL_ENCODERS` reset encoders avoids
/// that per personalized cache hit while keeping peak retained memory bounded and
/// producing byte-identical level-6 output. `reset(Vec::new())` swaps out the finished
/// output buffer so an oversized tail never stays pinned in the pool.
const MAX_TAIL_ENCODERS: usize = 4;

fn tail_encoder_pool() -> &'static Mutex<Vec<DeflateEncoder<Vec<u8>>>> {
    static POOL: std::sync::OnceLock<Mutex<Vec<DeflateEncoder<Vec<u8>>>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

fn deflate_tail_level6(input: &[u8]) -> Vec<u8> {
    let mut enc = tail_encoder_pool()
        .lock()
        .pop()
        .unwrap_or_else(|| DeflateEncoder::new(Vec::new(), Compression::new(6)));
    match enc.write_all(input).and_then(|_| enc.reset(Vec::new())) {
        Ok(out) => {
            let mut pool = tail_encoder_pool().lock();
            if pool.len() < MAX_TAIL_ENCODERS {
                pool.push(enc);
            }
            out
        }
        Err(_) => Vec::new(),
    }
}

/// Build the 207 answer of a hit with `tail_xml` (injected responses) appended.
pub(crate) fn respond(hit: Hit, mut tail_xml: String, gzip: bool) -> Response<Body> {
    let total = hit.entry.raw_len + (tail_xml.len() + MULTISTATUS_CLOSE.len()) as u64;
    let resp = if gzip {
        if tail_xml.is_empty() {
            let len = hit.entry.full_gz.len();
            let mut r = Response::new(Body::from(hit.entry.full_gz));
            r.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            r.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from(len));
            r
        } else {
            tail_xml.push_str(MULTISTATUS_CLOSE);
            let mut tail_and_trailer = deflate_tail_level6(tail_xml.as_bytes());
            let mut crc = hit.entry.crc.clone();
            crc.update(tail_xml.as_bytes());
            tail_and_trailer.reserve(8);
            tail_and_trailer.extend_from_slice(&crc.finalize().to_le_bytes());
            tail_and_trailer.extend_from_slice(&(total as u32).to_le_bytes());
            let prefix = hit.entry.gz_prefix();
            let len = prefix.len() + tail_and_trailer.len();
            let parts: [Result<Bytes, std::io::Error>; 2] =
                [Ok(prefix), Ok(Bytes::from(tail_and_trailer))];
            let mut r = Response::new(Body::from_stream(stream::iter(parts)));
            r.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            r.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from(len));
            r
        }
    } else {
        let tail = if tail_xml.is_empty() {
            Bytes::from_static(MULTISTATUS_CLOSE.as_bytes())
        } else {
            tail_xml.push_str(MULTISTATUS_CLOSE);
            Bytes::from(tail_xml)
        };
        let body = inflate_stream(hit.entry.gz_prefix().slice(GZIP_HEADER.len()..), tail);
        let mut r = Response::new(body);
        r.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(total));
        r
    };
    finalize_response(resp, total, gzip)
}

fn finalize_response(mut resp: Response<Body>, raw_len: u64, gzip: bool) -> Response<Body> {
    *resp.status_mut() = StatusCode::MULTI_STATUS;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    // For the request accounting: what the listing is before compression.
    resp.extensions_mut()
        .insert(crate::ListingInfo { raw_len, gzip });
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
                let (len, ident) = body_of(respond(hit, String::new(), false)).await;
                assert_eq!(len, Some(want.len() as u64), "{case}");
                if ident != want.as_bytes() {
                    wrong.push(format!(
                        "identity, {case}: {} of {}",
                        ident.len(),
                        want.len()
                    ));
                }

                let (len, gz) = body_of(respond(Hit { entry }, String::new(), true)).await;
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

    /// A request given up while its listing waits or is made leaves no entry behind,
    /// and the requests that wait beside it still take turns.
    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn a_listing_given_up_leaves_no_flight() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["library/a", "library/b", "users"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let roots = Roots {
            library: dir.path().join("library"),
            users: dir.path().join("users"),
            history: Default::default(),
        };
        let cache = PropfindCache::new(CacheConfig::default(), roots);
        let slots = cache.slots.available_permits() as u32;
        for rounds in [1, 3] {
            let held = cache.slots.clone().acquire_many_owned(slots).await.unwrap();
            for _ in 0..rounds {
                for key in ["/mokuro-reader/a", "/mokuro-reader/b"] {
                    let mut first = Box::pin(cache.get(key));
                    let mut second = Box::pin(cache.get(key));
                    assert!(futures_util::poll!(&mut first).is_pending());
                    assert!(futures_util::poll!(&mut second).is_pending());
                    drop(first);
                    assert_eq!(cache.flights.lock().len(), 1, "one still waits");
                    drop(second);
                    assert_eq!(cache.flights.lock().len(), 0);
                }
            }
            drop(held);
            assert!(cache.get("/mokuro-reader").await.is_some());
            assert_eq!(cache.flights.lock().len(), 0);
        }
    }

    /// The last two leave together: the second is out of the map before the first has let
    /// go of what it holds. One that joins between them still finds the entry.
    #[test]
    fn two_that_leave_a_listing_together_leave_no_flight() {
        let flights = Flights::default();
        let join = || Flight::join(&flights, "/a");
        let (first, second) = (join(), join());
        // As if neither had let go of it yet.
        let held = [first.turn.clone(), second.turn.clone()];
        drop(first);
        let third = join();
        assert!(Arc::ptr_eq(&held[0], &third.turn));
        drop(second);
        assert_eq!(flights.lock().len(), 1, "the third still waits");
        drop(third);
        assert_eq!(flights.lock().len(), 0);
    }

    /// While library writes keep a listing from being cached, whoever comes after one
    /// that was refused starts a new flight and generates beside those who still wait in
    /// the old one, and neither flight takes or leaves the other's entry.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_listing_that_was_not_cached_holds_up_nobody_who_comes_later() {
        // The one blocking thread is held when a listing must not get done yet.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let hold = || {
            let (release, held) = std::sync::mpsc::channel::<()>();
            runtime.spawn_blocking(move || held.recv());
            release
        };
        let dir = tempfile::tempdir().unwrap();
        for sub in ["library/a", "users"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let roots = Roots {
            library: dir.path().join("library"),
            users: dir.path().join("users"),
            history: Default::default(),
        };
        let key = "/mokuro-reader/a";
        runtime.block_on(async {
            let cache = PropfindCache::new(CacheConfig::default(), roots);
            let here = || cache.flights.lock().get(key).map(|turns| turns.here);
            let generating = || GENERATION_SLOTS - cache.slots.available_permits();

            let release = hold();
            let mut first = Box::pin(cache.get(key));
            let mut second = Box::pin(cache.get(key));
            let mut third = Box::pin(cache.get(key));
            for waits in [&mut first, &mut second, &mut third] {
                assert!(futures_util::poll!(waits).is_pending());
            }
            assert_eq!((here(), generating()), (Some(3), 1));
            // A library write while the first is made: it is answered, not cached.
            cache.invalidate_paths(&["/mokuro-reader/b".to_string()]);
            drop(release);
            assert!(first.await.is_some());
            assert_eq!(here(), None, "two still wait, and nobody joins them");

            let release = hold();
            assert!(futures_util::poll!(&mut second).is_pending());
            let mut later = Box::pin(cache.get(key));
            let mut last = Box::pin(cache.get(key));
            assert!(futures_util::poll!(&mut later).is_pending());
            assert!(futures_util::poll!(&mut last).is_pending());
            assert_eq!((here(), generating()), (Some(2), 2), "side by side");
            // The old flight's end, one given up and one refused, is not the new one's.
            drop(third);
            assert_eq!(here(), Some(2));
            cache.invalidate_paths(&["/mokuro-reader/b".to_string()]);
            drop(release);
            assert!(second.await.is_some());
            assert_eq!(here(), Some(2));
            assert!(later.await.is_some());
            assert_eq!(here(), None);
            assert!(last.await.is_some());
            assert_eq!((here(), generating()), (None, 0));
            assert!(cache.lookup_fresh(key).is_some(), "the last one is cached");
        });
    }
}

#[cfg(test)]
#[path = "cache_diff.rs"]
mod diff;
