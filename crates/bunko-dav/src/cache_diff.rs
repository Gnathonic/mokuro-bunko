//! Differential test: [`PropfindCache::live`] + [`respond`] (with the in-place gzip
//! header in [`SyncDeflate`]) against the a8150c0f `compress` + `respond` path, for both
//! identity and gzip requests, asserting identical status, headers (including header
//! order), `ListingInfo` and body bytes across sizes and chunkings.

use std::io::Read;

use http_body_util::BodyExt;

use super::*;
use crate::diff_gen::{self, Rng};

/// `compress` at a8150c0f (deflate into a separate `Vec`, then copy after `GZIP_HEADER`).
fn old_compress(level: Compression, body: impl FnOnce(&mut dyn FnMut(&str))) -> Option<Entry> {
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
    Some(Entry {
        gz_prefix: Bytes::from(gz),
        crc,
        raw_len,
        owner_tail: Arc::from(""),
        generated: Instant::now(),
        last_used: 0,
    })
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
            for gzip in [false, true] {
                let p_old = pieces.clone();
                let entry = old_compress(Compression::fast(), move |feed| {
                    for p in &p_old {
                        feed(p);
                    }
                })
                .unwrap();
                let old = seen(respond(Hit { entry }, "", gzip)).await;
                let p_new = pieces.clone();
                let hit = cache
                    .live(move |feed| {
                        for p in &p_new {
                            feed(p);
                        }
                    })
                    .await
                    .unwrap();
                let new = seen(respond(hit, "", gzip)).await;
                let label = format!("size={size} gzip={gzip} chunking={chunking:?}");
                assert_eq!(new.status, old.status, "{label}");
                assert_eq!(new.info, old.info, "{label}");
                assert_eq!(new.headers, old.headers, "{label} (headers and order)");
                assert_eq!(new.body, old.body, "{label}");
                if gzip {
                    assert_eq!(gunzip(&new.body), gunzip(&old.body), "{label}");
                } else {
                    let want = format!("{MULTISTATUS_OPEN}{body}{MULTISTATUS_CLOSE}");
                    assert_eq!(new.body, want.as_bytes(), "{label}");
                }
                cases += 1;
            }
        }
    }
    eprintln!("live: {cases} responses identical (body, status, ListingInfo and header order)");
}
