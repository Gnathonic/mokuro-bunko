//! Differential test: [`PropfindCache::live_response`] against the a8150c0f live path
//! (`compress(Compression::fast(), body)` answered by `respond(hit, "", gzip)`), for
//! identity and gzip requests, with listings below, at and above [`LIVE_RAW_CAP`] and
//! fed in chunks that cross it at every alignment the generator reaches.

use std::io::Read;

use http_body_util::BodyExt;

use super::*;
use crate::diff_gen::{self, Rng};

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
async fn live_response_matches_the_old_live_path() {
    let dir = tempfile::tempdir().unwrap();
    let roots = Roots {
        library: dir.path().to_path_buf(),
        users: dir.path().to_path_buf(),
        history: Default::default(),
    };
    let cache = PropfindCache::new(CacheConfig::default(), roots);
    let frame = MULTISTATUS_OPEN.len() + MULTISTATUS_CLOSE.len();
    let mut rng = Rng::new(0xCAC4E);
    let mut sizes: Vec<usize> = vec![0, 1, 1000, 200_000];
    // Totals (with the multistatus frame) of cap - 1, cap, cap + 1 and around.
    for total in [
        LIVE_RAW_CAP - 1,
        LIVE_RAW_CAP,
        LIVE_RAW_CAP + 1,
        LIVE_RAW_CAP + 2,
    ] {
        sizes.push(total - frame);
    }
    for _ in 0..6 * diff_gen::scale() {
        sizes.push(LIVE_RAW_CAP - frame - 70_000 + rng.below(140_000));
    }
    sizes.push(3 * LIVE_RAW_CAP);
    let (mut cases, mut raw, mut spilled, mut order_differs) = (0usize, 0usize, 0usize, 0usize);
    for &size in &sizes {
        let body = payload(&mut rng, size);
        // Chunkings: walk's 64 KiB buffers, one piece, random pieces, and a split right
        // at the cap.
        let mut chunkings: Vec<Vec<usize>> = vec![vec![64 * 1024], vec![usize::MAX]];
        for _ in 0..3 {
            chunkings.push((0..8).map(|_| 1 + rng.below(150_000)).collect());
        }
        let at_cap = LIVE_RAW_CAP
            .saturating_sub(MULTISTATUS_OPEN.len() + MULTISTATUS_CLOSE.len())
            .max(1);
        chunkings.push(vec![at_cap, 1]);
        chunkings.push(vec![at_cap - 1, 2]);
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
                let entry = compress(Compression::fast(), move |feed| {
                    for p in &p_old {
                        feed(p);
                    }
                })
                .unwrap();
                let old = seen(respond(Hit { entry }, "", gzip)).await;
                let p_new = pieces.clone();
                let new = seen(
                    cache
                        .live_response(gzip, move |feed| {
                            for p in &p_new {
                                feed(p);
                            }
                        })
                        .await
                        .unwrap(),
                )
                .await;
                let label = format!("size={size} gzip={gzip} chunking={chunking:?}");
                assert_eq!(new.status, old.status, "{label}");
                assert_eq!(new.info, old.info, "{label}");
                let mut old_sorted = old.headers.clone();
                let mut new_sorted = new.headers.clone();
                old_sorted.sort();
                new_sorted.sort();
                assert_eq!(new_sorted, old_sorted, "{label}");
                if gzip {
                    // The gzip path is the old one: the same bytes.
                    assert_eq!(new.body, old.body, "{label}");
                    assert_eq!(new.headers, old.headers, "{label} (header order)");
                    assert_eq!(gunzip(&new.body), gunzip(&old.body), "{label}");
                } else {
                    assert_eq!(new.body, old.body, "{label}");
                    let want = format!("{MULTISTATUS_OPEN}{body}{MULTISTATUS_CLOSE}");
                    assert_eq!(new.body, want.as_bytes(), "{label}");
                    if want.len() <= LIVE_RAW_CAP {
                        raw += 1;
                    } else {
                        spilled += 1;
                    }
                    if new.headers != old.headers {
                        if order_differs == 0 {
                            eprintln!(
                                "header order differs ({label}): old {:?} new {:?}",
                                old.headers.iter().map(|h| &h.0).collect::<Vec<_>>(),
                                new.headers.iter().map(|h| &h.0).collect::<Vec<_>>()
                            );
                        }
                        order_differs += 1;
                    }
                }
                cases += 1;
            }
        }
    }
    eprintln!(
        "live_response: {cases} responses identical ({raw} identity raw, {spilled} identity spilled; \
         header order differs in {order_differs})"
    );
}
