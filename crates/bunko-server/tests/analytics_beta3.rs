//! `analytics.sqlite` is written, kept up and read as 0.8.0-beta.3 does it: the same
//! data gives the same tables, the same rows and the same answers to what the admin
//! pages ask, before the upkeep and after it. A file of either build opens in the other.
//!
//! `golden/analytics_beta3.txt` was made by this file on beta.3's sources, with the test
//! below that writes it. A change that is meant to alter an answer or a table makes it
//! anew, and says so.

use bunko_db::analytics::clients::ClientDims;
use bunko_db::analytics::crawl::{EpisodeRow, STATUS_CLOSED};
use bunko_db::analytics::host::HostMinute;
use bunko_db::analytics::library::LibraryDay;
use bunko_db::analytics::reading::{
    Attribution, HistoryEvent, HistoryKind, PositionEntry, ProgressRecord,
};
use bunko_db::analytics::traffic::*;
use bunko_db::analytics::{AnalyticsDb, AnalyticsTx, FILE_NAME, Retention, keys};
use bunko_server::analytics::api::RangeSpec;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;

const DAY: i64 = 86_400;
/// The first day with data; the last one is [`TODAY`].
const FIRST: i64 = 20_000;
const TODAY: i64 = FIRST + 1200;
const NOW: i64 = TODAY * DAY + 40_000;
const RANGES: [&str; 6] = ["24h", "7d", "30d", "90d", "365d", "all"];

/// Days with data: every age at which an answer or the upkeep changes its mind, which is
/// the first and last day of each range and of the one before it, and their neighbours.
fn days() -> Vec<i64> {
    [
        1200, 1100, 800, 731, 730, 729, 400, 366, 365, 364, 180, 179, 100, 90, 89, 60, 59, 31, 30,
        29, 15, 14, 8, 7, 6, 2, 1, 0,
    ]
    .map(|age| TODAY - age)
    .to_vec()
}

/// The same for the ranges that count hours (24 of them, and 168).
fn hours() -> Vec<i64> {
    [336, 335, 168, 167, 48, 47, 24, 23, 1, 0]
        .map(|age| NOW / 3600 - age)
        .to_vec()
}

/// What an hour has. `n` tells the hours apart in every sum.
fn an_hour(tx: &AnalyticsTx<'_>, hour: i64, n: u64) -> bunko_db::Result<()> {
    for (k, category, status_class) in [(1, "volume", 2), (2, "listing", 2), (3, "volume", 4)] {
        let dims = TrafficDims {
            protocol: "dav",
            method: "GET",
            category,
            detail: "",
            status_class,
        };
        let c = TrafficCounts {
            requests: k + n,
            bytes_out: 1000 * k + n,
            ..TrafficCounts::default()
        };
        tx.add_traffic(hour, &dims, &c)?;
    }
    let kind = KindDims {
        protocol: "dav",
        method: "GET",
        category: "volume",
    };
    let (mut headers, mut total) = (Histogram::default(), Histogram::default());
    headers[latency_bucket(5)] = n + 1;
    total[latency_bucket(50 * (1 + n % 7))] = n + 1;
    tx.add_latency(hour, &kind, &headers, &total)?;
    tx.add_errors(hour, &kind, 404, 3 + n)?;
    tx.add_auth_failures(hour, &format!("192.0.2.{}", 9 + n % 3), "guess", 2 + n)?;
    tx.put_host_minute(&HostMinute {
        minute: hour * 60 + 5,
        rss_avg: Some(100 + n),
        rss_max: Some(200 + n),
        cpu_pct: Some(1.5),
        connections_max: 3,
        inflight_max: 2,
    })?;
    tx.roll_host_hour(hour)?;
    // At the hour's first and last second.
    let slow = [hour * 3600, hour * 3600 + 3599].map(|at| SlowRequest {
        at,
        method: "GET".into(),
        path: format!("/library/{n}"),
        status: 200,
        ms: 9000 + n,
        principal: "u:alice".into(),
        ip: "192.0.2.0".into(),
    });
    tx.add_slow(&slow)
}

fn a_day(db: &AnalyticsDb, day: i64) {
    let who = |i: i64| match i {
        0 => "u:alice".to_string(),
        1 => "u:bob".to_string(),
        2 => "p:worker".to_string(),
        3 => "a:other".to_string(),
        // One comes back on every day, the others are new each time.
        4 => "a:00000000beef".to_string(),
        i => format!("a:{:012x}", day * 100 + i),
    };
    db.write(|tx| {
        // Its first and its last hour.
        let n = 2 * (TODAY - day) as u64;
        an_hour(tx, day * 24, n)?;
        an_hour(tx, day * 24 + 23, n + 1)?;
        for i in 0..8 {
            let id = who(i);
            let c = PrincipalCounts {
                requests: 2 + i as u64,
                bytes_out: 100 * (i as u64 + 1) + day as u64 % 7,
                bytes_in: 5,
            };
            tx.add_principal(day, &id, "volume", &c)?;
            tx.add_principal(day, &id, "listing", &c)?;
            tx.see_principal(&id, day * DAY + i, day * DAY + 600 + i)?;
            let ip = format!("192.0.2.{i}");
            if id.starts_with("a:") && i > 3 {
                tx.add_anon_ip(day, &id, &ip, 2)?;
            }
            let c = IpCounts {
                requests: 2,
                bytes_out: 50,
                ..IpCounts::default()
            };
            tx.add_ip(day, &ip, &c)?;
            tx.add_client_principal(day, "reader", &id)?;
            let client = ClientDims {
                app: "reader",
                client: ["chrome", "firefox"][i as usize % 2],
                browser: ["Chrome", "Firefox"][i as usize % 2],
                os: "linux",
                protocol: "dav",
            };
            tx.add_client(day, &client, 2 + i as u64, 100)?;
            tx.add_client_mix_principal(day, &client, &id)?;
            let volume = (day + i) % 4;
            tx.add_download(&DownloadRow {
                day,
                principal: &id,
                volume_key: &format!("S{}/v{volume}.cbz", volume % 2),
                series_key: &format!("s{}", volume % 2),
                series_title: &format!("S{}", volume % 2),
                bytes: if i % 3 == 0 { 40 } else { 100 },
                size: 100,
            })?;
        }
        for o in [day % 3, 9] {
            tx.add_origin(day, &format!("https://o{o}.example.com"), 3)?;
        }
        tx.add_geo(day, "JP", 4, 500)?;
        tx.add_uploads(day, "alice", 1, 5000 + (TODAY - day) as u64)?;
        tx.put_crawl_episode(&EpisodeRow {
            ip: format!("192.0.2.{}", 60 + day % 3),
            principals: vec!["u:bob".into()],
            kind: "download".into(),
            started_at: day * DAY,
            last_at: day * DAY + 500,
            series: 2,
            bytes_out: 700,
            requests: 9,
            status: STATUS_CLOSED.into(),
            ..EpisodeRow::default()
        })?;
        tx.set_library_day(&LibraryDay {
            day,
            series: 2,
            volumes: 4,
            bytes: 4000 + day as u64,
            json: Some("{}".into()),
        })?;
        Ok(())
    })
    .unwrap();
}

fn reading(db: &AnalyticsDb) {
    let known: HashMap<String, Attribution> = (0..4)
        .map(|v| {
            let a = Attribution {
                volume_key: Some(format!("S{}/v{v}.cbz", v % 2)),
                series_key: format!("s{}", v % 2),
                series_title: Some(format!("S{}", v % 2)),
                volume_title: Some(format!("v{v}")),
            };
            (format!("uuid-{v}"), a)
        })
        .collect();
    let uuids: Vec<String> = (0..4).map(|v| format!("uuid-{v}")).collect();
    db.write(|tx| {
        for (seq, day) in days().into_iter().enumerate() {
            let events: Vec<HistoryEvent<'_>> = (0..3)
                .map(|n| HistoryEvent {
                    cursor_device: "phone",
                    seq: seq as i64 * 10 + n + 1,
                    t_ms: (day * DAY + 100 * n) * 1000,
                    volume_uuid: &uuids[seq % 4],
                    kind: HistoryKind::Page {
                        first_page: n,
                        page_chars: &[30.0],
                        dwell_ms: Some(20_000),
                        skip: false,
                    },
                })
                .collect();
            tx.ingest_history("alice", &format!("2026-{}", seq / 5), &events, &known)?;
        }
        let entries: Vec<PositionEntry> = (0..4)
            .map(|v| PositionEntry {
                volume_uuid: uuids[v].clone(),
                t_ms: (NOW - 50_000 * (v as i64 + 1)) * 1000,
                page: 10 + v as i64,
                chars: 300,
                device: "tablet".into(),
            })
            .collect();
        tx.ingest_positions("bob", &entries, &known, NOW * 1000)?;
        let progress: Vec<ProgressRecord> = (0..3)
            .map(|v| ProgressRecord {
                volume_uuid: uuids[v].clone(),
                series_uuid: None,
                attribution: known[&uuids[v]].clone(),
                progress: 20,
                chars: 900,
                completed: v == 0,
                completed_at: (v == 0).then_some(NOW - 5000),
                time_read_min: 12.5,
                last_progress_update: Some(NOW - 4000),
            })
            .collect();
        tx.replace_volume_progress("alice", &progress, NOW)?;
        Ok(())
    })
    .unwrap();
}

/// FNV-1a: enough to tell that a text differs.
fn sum(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What the admin pages ask, at each range they offer.
fn answers(db: &AnalyticsDb, out: &mut String) {
    // A long answer: how it starts, and a sum over all of it.
    let mut say = |what: &str, answer: String| {
        let start: String = answer.chars().take(160).collect();
        if start == answer {
            writeln!(out, "{what} = {answer}").unwrap();
        } else {
            writeln!(out, "{what} = {start}... {:016x}", sum(&answer)).unwrap();
        }
    };
    for name in RANGES {
        // As the pages do it (`analytics/api`).
        let range = RangeSpec::parse(Some(name), NOW, Some(FIRST * DAY)).unwrap();
        let span = range.span;
        let ((d0, d1), (h0, h1)) = (range.days(), range.hours());
        let (s0, s1) = (range.from, range.to + 1);
        let any = TrafficFilter::default();
        for by in [
            None,
            Some(TrafficDim::Category),
            Some(TrafficDim::StatusClass),
        ] {
            for per_bucket in [false, true] {
                let mut rows = db.traffic(&span, by, per_bucket, &any).unwrap();
                rows.sort_by(|a, b| (a.bucket, &a.key).cmp(&(b.bucket, &b.key)));
                say(
                    &format!("{name} traffic by {by:?}, per bucket {per_bucket}"),
                    format!("{rows:?}"),
                );
            }
        }
        let mut one = |what: &str, answer: &dyn std::fmt::Debug| {
            say(&format!("{name} {what}"), format!("{answer:?}"));
        };
        one("errors", &db.errors(&span, 20).unwrap());
        one("latency", &db.latency(&span).unwrap());
        one("failed sign-ins", &db.auth_failure_total(&span).unwrap());
        one(
            "failed sign-ins, when",
            &db.auth_failure_series(&span).unwrap(),
        );
        one("failing ips", &db.auth_failure_top_ips(h0, h1, 10).unwrap());
        one(
            "failing names",
            &db.auth_failure_top_usernames(h0, h1, 10).unwrap(),
        );
        one("slow", &db.slow_requests(s0, s1, 50).unwrap());
        one("kinds", &db.principal_kinds(d0, d1).unwrap());
        one("active", &db.active_principals(d0, d1).unwrap());
        one("active accounts", &db.active_accounts(d0, d1).unwrap());
        one("active a day", &db.active_per_day(d0, d1).unwrap());
        for anon in [AnonRows::Grouped, AnonRows::Each, AnonRows::Only] {
            let mut list = db.principals_with(d0, d1, 100, anon).unwrap();
            for p in &mut list {
                p.by_category.sort_by(|a, b| a.0.cmp(&b.0));
            }
            one(&format!("principals {anon:?}"), &list);
        }
        one("downloads", &db.download_totals(d0, d1).unwrap());
        one("series", &db.series_downloads(d0, d1).unwrap());
        // `all` is compared with nothing.
        if let Some((p0, p1)) = range.previous().map(|p| p.days()) {
            one("series before", &db.series_downloads(p0, p1).unwrap());
        }
        one("clients", &db.client_mix(d0, d1).unwrap());
        let c = db.client_principal_counts_all(d0, d1, "dav").unwrap();
        let by_client: Vec<BTreeMap<_, _>> = [
            c.apps,
            c.clients,
            c.browsers,
            c.oses,
            c.protocols,
            c.dav_clients,
            c.dav_apps,
        ]
        .map(|m| m.into_iter().collect())
        .into();
        one("who by client", &by_client);
        one("origins", &db.top_origins(d0, d1, 50).unwrap());
        one("countries", &db.countries(d0, d1).unwrap());
        one("crawls", &db.crawl_episodes(s0, s1, 500).unwrap());
        one("crawls by ip", &db.crawl_episodes_by_ip(s0, s1).unwrap());
        one("crawls a day", &db.crawl_episodes_per_day(d0, d1).unwrap());
        one("crawl count", &db.crawl_episodes_between(s0, s1).unwrap());
        one("reading", &db.reading_totals(d0, d1).unwrap());
        one("reading a day", &db.reading_days(d0, d1).unwrap());
        one("reading sources", &db.reading_sources(d0, d1).unwrap());
        one("readers", &db.top_readers(d0, d1, 10).unwrap());
        one("volumes read", &db.top_volumes(d0, d1, 10).unwrap());
        one("library", &db.library_days(d0, d1).unwrap());
        one("uploads", &db.uploads_between(d0, d1).unwrap());
        one("host minutes", &db.host_minutes(s0 / 60, NOW / 60).unwrap());
        one("host hours", &db.host_hours(s0 / 3600, NOW / 3600).unwrap());
    }
    say(
        "active lately",
        format!(
            "{:?} {:?}",
            db.active_principals_windows(TODAY).unwrap(),
            db.active_accounts_windows(TODAY).unwrap()
        ),
    );
    let mut series = db.downloaders_by_series().unwrap();
    series.sort();
    say("downloaders by series", format!("{series:?}"));
    for s in ["s0", "s1"] {
        let mut volumes = db.downloaders_by_volume(s).unwrap();
        volumes.sort();
        say(&format!("downloaders of {s}"), format!("{volumes:?}"));
    }
    say(
        "progress",
        format!("{:?}", db.progress_counts("alice").unwrap()),
    );
}

/// Every table's definition and how many rows it holds, with a sum over their text.
fn tables(path: &Path, out: &mut String) {
    let c = rusqlite::Connection::open(path).unwrap();
    let mut st = c
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .unwrap();
    let all: Vec<(String, String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for (kind, name, sql) in all {
        let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        if kind != "table" {
            writeln!(out, "{sql}").unwrap();
            continue;
        }
        let mut st = c.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
        let n = st.column_count();
        let mut rows: Vec<String> = st
            .query_map([], |r| {
                (0..n)
                    .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|v| v.join("|"))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.sort();
        writeln!(
            out,
            "{sql}\n  {} rows, {:016x}",
            rows.len(),
            sum(&rows.join("\n"))
        )
        .unwrap();
    }
}

/// The text the golden holds.
fn written_kept_up_and_read() -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let db = AnalyticsDb::open(&path).unwrap();
    // The salt is random otherwise, and names a crawler whose address is let go. An open
    // reads it.
    db.meta_set(keys::SALT, &"5a".repeat(32)).unwrap();
    drop(db);
    let db = AnalyticsDb::open(&path).unwrap();
    db.meta_set(keys::TRACKING_SINCE, &(FIRST * DAY).to_string())
        .unwrap();
    for day in days() {
        a_day(&db, day);
    }
    db.write(|tx| {
        for (i, hour) in hours().into_iter().enumerate() {
            an_hour(tx, hour, 1000 << i)?;
        }
        Ok(())
    })
    .unwrap();
    reading(&db);
    let mut out = String::new();
    out.push_str("== before the upkeep\n");
    answers(&db, &mut out);
    let retention = Retention::default();
    db.maintain(NOW, &retention).unwrap();
    db.maintain(NOW + 3600, &retention).unwrap();
    out.push_str("== after the upkeep\n");
    answers(&db, &mut out);
    drop(db);
    let db = AnalyticsDb::open(&path).unwrap();
    out.push_str("== the file\n");
    drop(db);
    tables(&path, &mut out);

    out
}

#[test]
fn the_file_and_its_answers_are_beta_3s() {
    let out = written_kept_up_and_read();
    let want = include_str!("golden/analytics_beta3.txt").replace("\r\n", "\n");
    for (i, (got, want)) in out.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "line {}", i + 1);
    }
    assert_eq!(out.lines().count(), want.lines().count());
}

/// Makes a golden, on the sources this file is compiled with, as a new file:
/// `GOLDEN_OUT=<path> cargo test -p bunko-server --test analytics_beta3 -- --ignored`.
#[test]
#[ignore = "writes a file: a command, not a check"]
fn write_a_golden() {
    let to = std::env::var_os("GOLDEN_OUT").expect("GOLDEN_OUT: the file to make");
    let mut file = bunko_store::fs::File::create_new(to).unwrap();
    std::io::Write::write_all(&mut file, written_kept_up_and_read().as_bytes()).unwrap();
}
