//! Differential test: [`PropfindCache::live`] + [`respond`] (with the in-place gzip
//! header in [`SyncDeflate`]) against the a8150c0f `compress` + `respond` path, for both
//! identity and gzip requests, asserting identical status, headers (including header
//! order), `ListingInfo` and body bytes across sizes and chunkings.

use std::io::Read;

use http_body_util::BodyExt;

use super::*;
use crate::diff_gen::{self, Rng};

/// `compress` at a8150c0f (deflate into a separate `Vec`, then copy after `GZIP_HEADER`).
fn old_compress(
    level: Compression,
    body: impl FnOnce(&mut dyn FnMut(&str)),
) -> Option<(Bytes, crc32fast::Hasher, u64)> {
    let mut crc = crc32fast::Hasher::new();
    let mut raw_len = 0u64;
    let mut raw = flate2::Compress::new(level, false);
    let mut deflated = Vec::with_capacity(64 * 1024);
    let mut failed = false;
    let mut feed = |chunk: &str| {
        crc.update(chunk.as_bytes());
        raw_len += chunk.len() as u64;
        if failed {
            return;
        }
        let mut input = chunk.as_bytes();
        while !input.is_empty() {
            deflated.reserve(32 * 1024);
            let (before_in, before_out) = (raw.total_in(), deflated.len());
            if raw
                .compress_vec(input, &mut deflated, flate2::FlushCompress::None)
                .is_err()
            {
                failed = true;
                return;
            }
            let taken = (raw.total_in() - before_in) as usize;
            if taken == 0 && deflated.len() == before_out {
                failed = true;
                return;
            }
            input = &input[taken..];
        }
    };
    feed(MULTISTATUS_OPEN);
    body(&mut feed);
    if failed {
        return None;
    }
    let mut roomy = 0;
    while roomy < 2 {
        deflated.reserve(32 * 1024);
        raw.compress_vec(&[], &mut deflated, flate2::FlushCompress::Sync)
            .ok()?;
        roomy = if deflated.len() < deflated.capacity() {
            roomy + 1
        } else {
            0
        };
    }
    let mut gz = Vec::with_capacity(GZIP_HEADER.len() + deflated.len());
    gz.extend_from_slice(&GZIP_HEADER);
    gz.extend_from_slice(&deflated);
    Some((Bytes::from(gz), crc, raw_len))
}

/// `respond` at the trunk (906d3183), verbatim but for reading the entry's three fields
/// as arguments: every gzip answer deflates the tail and `</D:multistatus>` at level 6.
fn old_respond(
    (gz_prefix, entry_crc, raw_len): (Bytes, crc32fast::Hasher, u64),
    tail_xml: &str,
    gzip: bool,
) -> Response<Body> {
    let mut tail = String::with_capacity(tail_xml.len() + MULTISTATUS_CLOSE.len());
    tail.push_str(tail_xml);
    tail.push_str(MULTISTATUS_CLOSE);
    let total = raw_len + tail.len() as u64;
    let mut resp = if gzip {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
        let tail_deflated = enc
            .write_all(tail.as_bytes())
            .and_then(|_| enc.finish())
            .unwrap_or_default();
        let mut crc = entry_crc.clone();
        crc.update(tail.as_bytes());
        let mut trailer = Vec::with_capacity(8);
        trailer.extend_from_slice(&crc.finalize().to_le_bytes());
        trailer.extend_from_slice(&(total as u32).to_le_bytes());
        let len = gz_prefix.len() + tail_deflated.len() + trailer.len();
        let parts: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(gz_prefix.clone()),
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
        let body = inflate_stream(gz_prefix.slice(GZIP_HEADER.len()..), Bytes::from(tail));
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
    resp.extensions_mut().insert(crate::ListingInfo {
        raw_len: total,
        gzip,
    });
    resp
}

struct Seen {
    status: StatusCode,
    headers: Vec<(String, Vec<u8>)>,
    info: Option<crate::ListingInfo>,
    body: Vec<u8>,
}

async fn seen(resp: Response<Body>) -> Seen {
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
        .collect();
    let info = resp.extensions().get::<crate::ListingInfo>().copied();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Seen {
        status,
        headers,
        info,
        body,
    }
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// XML-ish text: compressible like a real listing, with some noise.
fn payload(rng: &mut Rng, len: usize) -> String {
    let mut s = String::with_capacity(len);
    while s.len() < len {
        if rng.below(3) == 0 {
            s.push(*rng.pick(&['a', 'Z', '0', '<', '/', '>', ' ']));
        } else {
            s.push_str("<D:response><D:href>/x</D:href></D:response>");
        }
    }
    s.truncate(len);
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_matches_the_old_live_path() {
    let dir = tempfile::tempdir().unwrap();
    let roots = Roots {
        library: dir.path().to_path_buf(),
        users: dir.path().to_path_buf(),
        history: Default::default(),
    };
    let cache = PropfindCache::new(CacheConfig::default(), roots);
    let mut rng = Rng::new(0xCAC4E);
    let mut sizes: Vec<usize> = vec![0, 1, 1000, 64 * 1024, 200_000, 1024 * 1024];
    for _ in 0..6 * diff_gen::scale() {
        sizes.push(rng.below(1_200_000));
    }
    sizes.push(3 * 1024 * 1024);
    let mut cases = 0usize;
    for &size in &sizes {
        let body = payload(&mut rng, size);
        // Chunkings: walk's 64 KiB buffers, one piece, random pieces.
        let mut chunkings: Vec<Vec<usize>> = vec![vec![64 * 1024], vec![usize::MAX]];
        for _ in 0..3 {
            chunkings.push((0..8).map(|_| 1 + rng.below(150_000)).collect());
        }
        for chunking in chunkings {
            let pieces: Vec<String> = {
                let mut out = Vec::new();
                let mut rest = body.as_str();
                let mut i = 0;
                while !rest.is_empty() {
                    let n = chunking[i % chunking.len()].min(rest.len());
                    out.push(rest[..n].to_string());
                    rest = &rest[n..];
                    i += 1;
                }
                out
            };
            // No tail, a small per-user tail, and one past a stored block's 64 KiB.
            let big_tail = "<D:response>x</D:response>".repeat(3000);
            for tail in [
                "",
                "<D:response><D:href>/p</D:href></D:response>",
                big_tail.as_str(),
            ] {
                for gzip in [false, true] {
                    let p_old = pieces.clone();
                    let parts = old_compress(Compression::fast(), move |feed| {
                        for p in &p_old {
                            feed(p);
                        }
                    })
                    .unwrap();
                    let old = seen(old_respond(parts, tail, gzip)).await;
                    let p_new = pieces.clone();
                    let hit = cache
                        .live(move |feed| {
                            for p in &p_new {
                                feed(p);
                            }
                        })
                        .await
                        .unwrap();
                    let new = seen(respond(hit, tail.to_string(), gzip)).await;
                    let label = format!(
                        "size={size} gzip={gzip} tail={} chunking={chunking:?}",
                        tail.len()
                    );
                    assert_eq!(new.status, old.status, "{label}");
                    assert_eq!(new.info, old.info, "{label}");
                    assert_eq!(new.headers, old.headers, "{label} (headers and order)");
                    assert_eq!(new.body, old.body, "{label}");
                    let want = format!("{MULTISTATUS_OPEN}{body}{tail}{MULTISTATUS_CLOSE}");
                    if gzip {
                        assert_eq!(gunzip(&new.body), want.as_bytes(), "{label}");
                    } else {
                        assert_eq!(new.body, want.as_bytes(), "{label}");
                    }
                    cases += 1;
                }
            }
        }
    }
    eprintln!("live: {cases} responses identical (body, status, ListingInfo and header order)");
}

/// S8 proving test: totals across the 65,534–65,536 byte boundary (including
/// `MULTISTATUS_CLOSE`) and alternating per-user tails on reused storage produce
/// byte-identical gzip and identity responses, ordered headers and `ListingInfo`
/// compared to the trunk's fresh level-6 `old_respond`, with no cross-user leakage.
#[tokio::test]
async fn tail_boundaries_and_alternating_users_match_old_respond_exactly() {
    let body = "<D:response><D:href>/mokuro-reader/series/</D:href></D:response>";
    let close_len = MULTISTATUS_CLOSE.len();
    let make_tail = |tag: &str, total_with_close: usize| -> String {
        let target = total_with_close - close_len;
        let mut s = format!("<D:response><D:href>/mokuro-reader/{tag}/</D:href>");
        while s.len() + 13 < target {
            s.push_str("<D:p>0123456789abcdef</D:p>");
        }
        s.truncate(target.saturating_sub(13));
        while s.len() + 13 < target {
            s.push('x');
        }
        s.push_str("</D:response>");
        assert_eq!(s.len() + close_len, total_with_close);
        s
    };

    let tails = [
        String::new(),
        "<D:response><D:href>/mokuro-reader/alice/goals.json</D:href></D:response>".to_string(),
        "<D:response><D:href>/mokuro-reader/bob/volume-data.json</D:href></D:response>".to_string(),
        make_tail("user-a-65534", 65_534),
        make_tail("user-b-65535", 65_535),
        make_tail("user-c-65536", 65_536),
        make_tail("user-d-big", 140_000),
        "<D:response><D:href>/mokuro-reader/alice-again/goals.json</D:href></D:response>"
            .to_string(),
    ];

    let entry = compress(Compression::new(6), |feed| feed(body)).unwrap();
    let old_parts = old_compress(Compression::new(6), |feed| feed(body)).unwrap();

    for (idx, tail) in tails.iter().enumerate() {
        for gzip in [true, false] {
            let old = seen(old_respond(old_parts.clone(), tail, gzip)).await;
            let hit = Hit {
                entry: entry.clone(),
            };
            let new = seen(respond(hit, tail.clone(), gzip)).await;
            let label = format!("case={idx} total={} gzip={gzip}", tail.len() + close_len);
            assert_eq!(new.status, old.status, "{label}");
            assert_eq!(new.info, old.info, "{label}");
            assert_eq!(new.headers, old.headers, "{label} (headers and order)");
            assert_eq!(new.body, old.body, "{label} (wire bytes)");
            let want = format!("{MULTISTATUS_OPEN}{body}{tail}{MULTISTATUS_CLOSE}");
            if gzip {
                assert_eq!(gunzip(&new.body), want.as_bytes(), "{label}");
            } else {
                assert_eq!(new.body, want.as_bytes(), "{label}");
            }
        }
    }
}

/// S5 proving test: `live_respond` across the 256 KiB ±1 cap boundary, both encodings,
/// multiple chunkings, single-walk verification, and bounded concurrent generation permits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_respond_matches_old_across_cap_boundaries_and_concurrent_permits() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let roots = Roots {
        library: dir.path().to_path_buf(),
        users: dir.path().to_path_buf(),
        history: Default::default(),
    };
    let cache = PropfindCache::new(CacheConfig::default(), roots);
    let mut rng = Rng::new(0x5555);
    let overhead = MULTISTATUS_OPEN.len() + MULTISTATUS_CLOSE.len();
    let body_sizes = [
        0usize,
        1,
        1024,
        LIVE_IDENTITY_CAP - overhead - 1,
        LIVE_IDENTITY_CAP - overhead,
        LIVE_IDENTITY_CAP - overhead + 1,
        LIVE_IDENTITY_CAP + 40_000,
    ];
    for &size in &body_sizes {
        let body = payload(&mut rng, size);
        for chunk_len in [usize::MAX, 64 * 1024, 4096] {
            let pieces: Vec<String> = if body.is_empty() {
                Vec::new()
            } else {
                let mut out = Vec::new();
                let mut rest = body.as_str();
                while !rest.is_empty() {
                    let n = chunk_len.min(rest.len());
                    out.push(rest[..n].to_string());
                    rest = &rest[n..];
                }
                out
            };
            for gzip in [false, true] {
                let p_old = pieces.clone();
                let parts = old_compress(Compression::fast(), move |feed| {
                    for p in &p_old {
                        feed(p);
                    }
                })
                .unwrap();
                let old = seen(old_respond(parts, "", gzip)).await;

                let walks = Arc::new(AtomicUsize::new(0));
                let walks2 = Arc::clone(&walks);
                let p_new = pieces.clone();
                let resp = cache
                    .live_respond(gzip, move |feed| {
                        walks2.fetch_add(1, Ordering::SeqCst);
                        for p in &p_new {
                            feed(p);
                        }
                    })
                    .await
                    .unwrap();
                assert_eq!(walks.load(Ordering::SeqCst), 1, "must walk exactly once");
                let new = seen(resp).await;
                let label = format!("size={size} chunk={chunk_len} gzip={gzip}");
                assert_eq!(new.status, old.status, "{label}");
                assert_eq!(new.info, old.info, "{label}");
                assert_eq!(new.headers, old.headers, "{label} (headers and order)");
                assert_eq!(new.body, old.body, "{label}");
            }
        }
    }
    assert_eq!(cache.usage().0, 0, "live_respond must never populate cache");

    // Simultaneous identity requests respect GENERATION_SLOTS.
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total_walks = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..12 {
        let cache = Arc::clone(&cache);
        let active = Arc::clone(&active);
        let peak = Arc::clone(&peak);
        let total_walks = Arc::clone(&total_walks);
        handles.push(tokio::spawn(async move {
            let resp = cache
                .live_respond(false, move |feed| {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    total_walks.fetch_add(1, Ordering::SeqCst);
                    feed("<D:response><D:href>/x</D:href></D:response>");
                    std::thread::yield_now();
                    active.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::MULTI_STATUS);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(total_walks.load(Ordering::SeqCst), 12);
    assert!(
        peak.load(Ordering::SeqCst) <= GENERATION_SLOTS,
        "peak {} exceeded GENERATION_SLOTS {}",
        peak.load(Ordering::SeqCst),
        GENERATION_SLOTS
    );
    assert_eq!(cache.usage().0, 0);
}

/// I3: Dropping/cancelling `GENERATION_SLOTS` awaiting `live_respond` futures (both
/// identity and gzip) while their blocking walks are still running must NOT release the
/// generation permits until those blocking workers finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_live_requests_hold_generation_permits_until_workers_exit() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let roots = Roots {
        library: tmp.path().to_path_buf(),
        users: tmp.path().to_path_buf(),
        history: Default::default(),
    };
    let cache = PropfindCache::new(CacheConfig::default(), roots);

    for gzip in [false, true] {
        let (entered_tx, entered_rx) = mpsc::channel();
        let release = Arc::new(Barrier::new(GENERATION_SLOTS + 1));

        let mut tasks = Vec::new();
        for _ in 0..GENERATION_SLOTS {
            let cache = Arc::clone(&cache);
            let tx = entered_tx.clone();
            let barrier = Arc::clone(&release);
            tasks.push(tokio::spawn(async move {
                let _ = cache
                    .live_respond(gzip, move |feed| {
                        let _ = tx.send(());
                        barrier.wait();
                        feed("<D:response><D:href>/slow</D:href></D:response>");
                    })
                    .await;
            }));
        }

        // Wait until all GENERATION_SLOTS blocking workers are actively inside their walks.
        bunko_core::mem::spawn_blocking(move || {
            for _ in 0..GENERATION_SLOTS {
                entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("worker did not enter");
            }
        })
        .await
        .unwrap();

        // Cancel every awaiting request future while the blocking workers are still blocked.
        for t in &tasks {
            t.abort();
        }
        for t in tasks {
            let _ = t.await;
        }

        // Start a fifth request: it must NOT enter its blocking walk while the four
        // cancelled workers are still running.
        let fifth_entered = Arc::new(AtomicUsize::new(0));
        let fifth_entered2 = Arc::clone(&fifth_entered);
        let cache5 = Arc::clone(&cache);
        let fifth = tokio::spawn(async move {
            cache5
                .live_respond(gzip, move |feed| {
                    fifth_entered2.fetch_add(1, Ordering::SeqCst);
                    feed("<D:response><D:href>/fifth</D:href></D:response>");
                })
                .await
                .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        let entered_early = fifth_entered.load(Ordering::SeqCst);

        // Always release the barrier before asserting so blocked workers exit cleanly even
        // on failure.
        let release2 = Arc::clone(&release);
        bunko_core::mem::spawn_blocking(move || {
            release2.wait();
        })
        .await
        .unwrap();

        assert_eq!(
            entered_early, 0,
            "gzip={gzip}: fifth worker entered while {GENERATION_SLOTS} cancelled walks were still running"
        );
        let resp = fifth.await.unwrap();
        assert_eq!(resp.status(), StatusCode::MULTI_STATUS);
        assert_eq!(fifth_entered.load(Ordering::SeqCst), 1);
    }
}
