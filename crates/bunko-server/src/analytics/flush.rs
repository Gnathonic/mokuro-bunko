//! Flushing and upkeep (design §4.6): every `analytics.flush_seconds` the window is
//! swapped out and written in ONE transaction of upserts (the crawl detector writes its
//! episodes in the same one); once an hour, and at start, complete days are rolled up
//! and old rows pruned. A crash loses at most one window.

use super::Analytics;
use super::collector::Window;
use super::principal::PrincipalKind;
use bunko_db::analytics::AnalyticsTx;
use bunko_db::analytics::clients::ClientDims;
use bunko_db::analytics::keys;
use bunko_db::analytics::traffic::{
    ANON_OTHER, DayCaps, DownloadRow, IpCounts, KindDims, OTHER_IP, SlowRequest, TrafficDims,
};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How often the rollup and pruning run.
pub const MAINTAIN_EVERY: Duration = Duration::from_secs(3600);

/// The flush task: until `stop` (whose final flush is [`Analytics::stop`]'s).
pub(crate) async fn run(a: Analytics, stop: CancellationToken) {
    maintain(&a).await;
    a.refresh_popular().await;
    let mut maintained = Instant::now();
    let mut flushed = Instant::now();
    loop {
        let every = Duration::from_secs(u64::from(a.config().flush_seconds.max(1)));
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep_until((flushed + every).into()) => {}
            // A new `flush_seconds` counts from the last flush, not from the next one.
            _ = a.0.flush_wake.notified() => continue,
        }
        flushed = Instant::now();
        if let Err(e) = a.flush_now().await {
            let damaged = e
                .downcast_ref::<bunko_db::DbError>()
                .is_some_and(bunko_db::DbError::is_corrupt);
            if damaged {
                tracing::error!(
                    "[ANALYTICS] flush failed (this window is lost): {e}; the file is damaged and is moved aside at the next start"
                );
            } else {
                tracing::warn!("[ANALYTICS] flush failed (this window is lost): {e}");
            }
        }
        if maintained.elapsed() >= MAINTAIN_EVERY {
            maintain(&a).await;
            maintained = Instant::now();
            a.refresh_popular().await;
        } else if a.popularity().day() != Some(super::now_s().div_euclid(86400)) {
            // A new UTC day: the oldest day leaves the order's window.
            a.refresh_popular().await;
        }
    }
}

async fn maintain(a: &Analytics) {
    match a.maintain_at(super::now_s()).await {
        Ok(stats) => tracing::debug!(
            days = stats.days_rolled,
            pruned = stats.pruned,
            "[ANALYTICS] rollup and pruning done"
        ),
        Err(e) => tracing::warn!("[ANALYTICS] rollup and pruning failed: {e}"),
    }
}

/// The window's anonymous `(day, principal)` pairs that are new on a day which already
/// has `cap` anonymous principals: they are written as [`ANON_OTHER`] (design §3), so
/// made-up addresses cannot add rows without bound to the tables kept forever.
fn anon_overflow(
    tx: &AnalyticsTx<'_>,
    w: &Window,
    cap: u64,
) -> bunko_db::Result<HashSet<(i64, Arc<str>)>> {
    let mut pairs: Vec<(i64, Arc<str>)> = w
        .principals
        .keys()
        .map(|(d, p, _)| (*d, p.clone()))
        .chain(w.downloads.keys().map(|(d, p, _)| (*d, p.clone())))
        .chain(
            w.client_principals
                .keys()
                .map(|(d, _, _, p)| (*d, p.clone())),
        )
        .filter(|(_, p)| PrincipalKind::of(p) == PrincipalKind::Anon && &**p != ANON_OTHER)
        .collect();
    pairs.sort();
    pairs.dedup();
    let mut per_day: HashMap<i64, u64> = HashMap::new();
    let mut over = HashSet::new();
    for (day, p) in pairs {
        if tx.principal_known_on(day, &p)? {
            continue;
        }
        let n = match per_day.entry(day) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => v.insert(tx.anon_principals_on(day)?),
        };
        if *n < cap {
            *n += 1;
        } else {
            over.insert((day, p));
        }
    }
    Ok(over)
}

/// What is left of a day's [`DayCaps`] for each key (a day, or a visitor's day): the
/// rows it has are counted once per flush.
struct Room<K> {
    cap: u64,
    used: HashMap<K, u64>,
}

impl<K: std::hash::Hash + Eq> Room<K> {
    fn new(cap: u64) -> Room<K> {
        Room {
            cap,
            used: HashMap::new(),
        }
    }

    fn left(
        &mut self,
        key: K,
        count: impl FnOnce() -> bunko_db::Result<u64>,
    ) -> bunko_db::Result<Slot<'_>> {
        let used = match self.used.entry(key) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => v.insert(count()?),
        };
        let free = *used < self.cap;
        Ok(Slot { used, free })
    }
}

/// Room for one more row, when `free`.
struct Slot<'a> {
    used: &'a mut u64,
    free: bool,
}

impl Slot<'_> {
    fn take(self) {
        *self.used += 1;
    }
}

/// The rows of a map keyed by what a client chooses, the most used first (then by key):
/// they are the ones a day's cap has room for.
fn heaviest<K: Ord, V>(m: &HashMap<K, V>, n: impl Fn(&V) -> u64) -> Vec<(&K, &V)> {
    let mut rows: Vec<_> = m.iter().collect();
    rows.sort_by(|a, b| n(b.1).cmp(&n(a.1)).then_with(|| a.0.cmp(b.0)));
    rows
}

/// Write one window (blocking). `now`: epoch seconds, for the crawl episodes.
pub(crate) fn write_window(a: &Analytics, w: Window, now: i64) -> bunko_db::Result<()> {
    let dropped = w.dropped_total();
    if dropped > 0 {
        tracing::warn!(
            "[ANALYTICS] {dropped} record(s) did not fit this flush window ({}); they are counted as dropped",
            w.dropped
                .iter()
                .map(|(m, n)| format!("{m}: {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // The crawl episodes ride this transaction; the detector applies what it wrote only
    // once it commits.
    let mut crawl = a.crawl().begin_flush(now);
    let caps = *a.0.day_caps.lock();
    let out = a
        .db()
        .write(|tx| write_tx(tx, &w, dropped, &caps, &mut crawl));
    crawl.finish(out.is_ok());
    out
}

fn write_tx(
    tx: &AnalyticsTx<'_>,
    w: &Window,
    dropped: u64,
    caps: &DayCaps,
    crawl: &mut super::crawl::CrawlFlush<'_>,
) -> bunko_db::Result<()> {
    {
        let over = anon_overflow(tx, w, caps.anon)?;
        if !over.is_empty() {
            tracing::debug!(
                n = over.len(),
                "[ANALYTICS] anonymous visitors past the day's {} are counted as one",
                caps.anon
            );
        }
        let over_ids: HashSet<&Arc<str>> = over.iter().map(|(_, p)| p).collect();
        let who = |day: i64, p: &Arc<str>| -> Arc<str> {
            if !over_ids.is_empty() && over.contains(&(day, p.clone())) {
                Arc::from(ANON_OTHER)
            } else {
                p.clone()
            }
        };
        for (k, c) in &w.traffic {
            let d = TrafficDims {
                protocol: k.protocol,
                method: k.method,
                category: k.category,
                detail: k.detail,
                status_class: k.status_class,
            };
            tx.add_traffic(k.hour, &d, c)?;
        }
        for (k, (h, t)) in &w.latency {
            let d = KindDims {
                protocol: k.protocol,
                method: k.method,
                category: k.category,
            };
            tx.add_latency(k.hour, &d, h, t)?;
        }
        for ((k, status), n) in &w.errors {
            let d = KindDims {
                protocol: k.protocol,
                method: k.method,
                category: k.category,
            };
            tx.add_errors(k.hour, &d, *status, *n)?;
        }
        for ((day, p, cat), c) in &w.principals {
            tx.add_principal(*day, &who(*day, p), cat, c)?;
        }
        for (p, (first, last)) in &w.seen {
            if !over_ids.contains(p) {
                tx.see_principal(p, *first, *last)?;
            }
        }
        let mut of_day = Room::new(caps.anon_ips);
        let mut of_anon = Room::new(caps.ips_per_anon);
        for ((day, p, ip), n) in heaviest(&w.anon_ips, |n| *n) {
            // The address itself is in `ip_daily` (kept `ip_days`) all the same.
            if over_ids.contains(p) {
                continue;
            }
            if !tx.any(
                "anon_ips WHERE day = ?1 AND principal = ?2 AND ip = ?3",
                (day, &**p, &**ip),
            )? {
                let day_row = of_day.left(*day, || tx.count("anon_ips WHERE day = ?1", [day]))?;
                let anon_row = of_anon.left((*day, p), || {
                    tx.count("anon_ips WHERE day = ?1 AND principal = ?2", (day, &**p))
                })?;
                if !(day_row.free && anon_row.free) {
                    continue;
                }
                day_row.take();
                anon_row.take();
            }
            tx.add_anon_ip(*day, p, ip, *n)?;
        }
        let mut of_day = Room::new(caps.ips);
        for ((day, ip), agg) in heaviest(&w.ips, |a| a.requests) {
            let mut ip: &str = ip;
            if !tx.any("ip_daily WHERE day = ?1 AND ip = ?2", (day, ip))? {
                let row = of_day.left(*day, || {
                    tx.count("ip_daily WHERE day = ?1 AND ip != ?2", (day, OTHER_IP))
                })?;
                if row.free {
                    row.take();
                } else {
                    ip = OTHER_IP;
                }
            }
            if ip == OTHER_IP {
                // Many addresses: whose they were, and from where, says nothing of it.
                let c = IpCounts {
                    requests: agg.requests,
                    bytes_out: agg.bytes_out,
                    errors: agg.errors,
                    auth_failures: agg.auth_failures,
                    ..IpCounts::default()
                };
                tx.add_ip(*day, ip, &c)?;
                continue;
            }
            let c = IpCounts {
                requests: agg.requests,
                bytes_out: agg.bytes_out,
                errors: agg.errors,
                auth_failures: agg.auth_failures,
                principals: {
                    let mut ps: Vec<String> = Vec::with_capacity(agg.principals.len());
                    for p in &agg.principals {
                        let p = who(*day, p).to_string();
                        if !ps.contains(&p) {
                            ps.push(p);
                        }
                    }
                    ps
                },
                user_agent: agg.user_agent.clone(),
                country: agg.country.map(|c| c.as_str().to_string()),
            };
            tx.add_ip(*day, ip, &c)?;
        }
        let mut of_day = Room::new(caps.downloads);
        let mut of_anon = Room::new(caps.downloads_per_anon);
        for ((day, p, vk), d) in heaviest(&w.downloads, |d| d.bytes) {
            let mut p = who(*day, p);
            if PrincipalKind::of(&p) == PrincipalKind::Anon
                && &*p != ANON_OTHER
                && !tx.any(
                    "volume_downloads WHERE day = ?1 AND principal = ?2 AND volume_key = ?3",
                    (day, &*p, &**vk),
                )?
            {
                let day_row = of_day.left(*day, || {
                    tx.count(
                        "volume_downloads WHERE day = ?1 \
                         AND principal >= 'a:' AND principal < 'a;' AND principal != ?2",
                        (day, ANON_OTHER),
                    )
                })?;
                let anon_row = of_anon.left((*day, p.clone()), || {
                    tx.count(
                        "volume_downloads WHERE day = ?1 AND principal = ?2",
                        (day, &*p),
                    )
                })?;
                if day_row.free && anon_row.free {
                    day_row.take();
                    anon_row.take();
                } else {
                    p = Arc::from(ANON_OTHER);
                }
            }
            tx.add_download(&DownloadRow {
                day: *day,
                principal: &p,
                volume_key: vk,
                series_key: &d.series_key,
                series_title: &d.series_title,
                bytes: d.bytes,
                size: d.size,
            })?;
        }
        let mut named = Room::new(caps.failures);
        let mut unnamed = Room::new(caps.failures + caps.failure_ips);
        for ((hour, ip, user), n) in heaviest(&w.auth_failures, |n| *n) {
            const ROW: &str =
                "auth_failures WHERE hour = ?1 AND ip = ?2 AND attempted_username = ?3";
            let day = hour.div_euclid(24);
            let rows = || {
                tx.count(
                    "auth_failures WHERE hour >= ?1 AND hour < ?2",
                    (day * 24, day * 24 + 24),
                )
            };
            let (mut ip, mut user): (&str, &str) = (ip, user);
            if !tx.any(ROW, (hour, ip, user))? {
                // Both rooms count every row of the day.
                let a = named.left(day, rows)?;
                let b = unnamed.left(day, rows)?;
                if !a.free {
                    user = "";
                    if !b.free && !tx.any(ROW, (hour, ip, user))? {
                        ip = OTHER_IP;
                    }
                }
                if !tx.any(ROW, (hour, ip, user))? {
                    a.take();
                    b.take();
                }
            }
            tx.add_auth_failures(*hour, ip, user, *n)?;
        }
        let slow: Vec<SlowRequest> = w.slow.values().flatten().cloned().collect();
        if !slow.is_empty() {
            tx.add_slow(&slow)?;
        }
        for ((day, ci, protocol), (requests, bytes)) in &w.clients {
            let d = ClientDims {
                app: ci.app,
                client: ci.client,
                browser: ci.browser,
                os: ci.os,
                protocol,
            };
            tx.add_client(*day, &d, *requests, *bytes)?;
        }
        for (day, ci, protocol, p) in w.client_principals.keys() {
            let p = &who(*day, p);
            tx.add_client_principal(*day, ci.app, p)?;
            let d = ClientDims {
                app: ci.app,
                client: ci.client,
                browser: ci.browser,
                os: ci.os,
                protocol,
            };
            tx.add_client_mix_principal(*day, &d, p)?;
        }
        for ((day, origin), n) in &w.origins {
            tx.add_origin(*day, origin, *n)?;
        }
        for ((day, user), (volumes, bytes)) in &w.uploads {
            tx.add_uploads(*day, user, *volumes, *bytes)?;
        }
        for ((day, country), (requests, bytes)) in &w.geo {
            tx.add_geo(*day, country.as_str(), *requests, *bytes)?;
        }
        if let Some(first) = w.first_at {
            tx.meta_set_once(keys::TRACKING_SINCE, &first.to_string())?;
        }
        if dropped > 0 {
            tx.meta_add(
                keys::DROPPED_TOTAL,
                i64::try_from(dropped).unwrap_or(i64::MAX),
            )?;
        }
    }
    crawl.write(tx)
}
