//! `analytics.sqlite` is written, kept up and read as 0.8.0-beta.3 does it: the same
//! data gives the same tables, the same rows and the same answers to what the admin
//! pages ask, before the upkeep and after it. A file of either build opens in the other.
//!
//! `golden/analytics_beta3.txt` was made by this file run on beta.3's sources
//! (`BUNKO_WRITE_GOLDEN=1`). A change that is meant to alter an answer or a table makes
//! it anew, and says so.

use bunko_db::analytics::host::HostMinute;
use bunko_db::analytics::library::LibraryDay;
use bunko_db::analytics::reading::{
    Attribution, HistoryEvent, HistoryKind, PositionEntry, ProgressRecord,
};
use bunko_db::analytics::traffic::*;
use bunko_db::analytics::{AnalyticsDb, FILE_NAME, Retention, keys};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

const DAY: i64 = 86_400;
/// The first day with data; the last one is [`TODAY`].
const FIRST: i64 = 20_000;
const TODAY: i64 = FIRST + 1200;
const NOW: i64 = TODAY * DAY + 40_000;

/// Days with data: every age at which an answer or the upkeep changes its mind.
fn days() -> Vec<i64> {
    [
        1200, 1100, 800, 731, 730, 400, 366, 365, 364, 100, 90, 60, 31, 30, 29, 8, 7, 2, 1, 0,
    ]
    .map(|age| TODAY - age)
    .to_vec()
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
        for hour in [day * 24 + 3, day * 24 + 20] {
            for (n, category, status_class) in
                [(1, "volume", 2), (2, "listing", 2), (3, "volume", 4)]
            {
                let dims = TrafficDims {
                    protocol: "dav",
                    method: "GET",
                    category,
                    detail: "",
                    status_class,
                };
                let c = TrafficCounts {
                    requests: n + day as u64 % 3,
                    bytes_out: 1000 * n,
                    ..TrafficCounts::default()
                };
                tx.add_traffic(hour, &dims, &c)?;
            }
            let kind = KindDims {
                protocol: "dav",
                method: "GET",
                category: "volume",
            };
            tx.add_errors(hour, &kind, 404, 3)?;
            tx.add_auth_failures(hour, "192.0.2.9", "guess", 2)?;
            tx.put_host_minute(&HostMinute {
                minute: hour * 60 + 5,
                rss_avg: Some(100),
                rss_max: Some(200),
                cpu_pct: Some(1.5),
                connections_max: 3,
                inflight_max: 2,
            })?;
            tx.roll_host_hour(hour)?;
        }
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
        tx.add_slow(&[SlowRequest {
            at: day * DAY + 7000,
            method: "GET".into(),
            path: "/library/x".into(),
            status: 200,
            ms: 9000,
            principal: "u:alice".into(),
            ip: "192.0.2.0".into(),
        }])?;
        for o in [day % 3, 9] {
            tx.add_origin(day, &format!("https://o{o}.example.com"), 3)?;
        }
        tx.add_geo(day, "JP", 4, 500)?;
        tx.add_uploads(day, "alice", 1, 5000)?;
        tx.set_library_day(&LibraryDay {
            day,
            series: 2,
            volumes: 4,
            bytes: 4000,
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
    for (name, from) in [
        ("24h", TODAY - 1),
        ("7d", TODAY - 6),
        ("30d", TODAY - 29),
        ("90d", TODAY - 89),
        ("365d", TODAY - 364),
        ("all", FIRST),
    ] {
        let to = TODAY;
        let granularity = if name == "24h" {
            Granularity::Hour
        } else {
            Granularity::Day
        };
        let unit = if name == "24h" { 24 } else { 1 };
        let span = Span {
            granularity,
            from: from * unit,
            to: to * unit + unit - 1,
        };
        let any = TrafficFilter::default();
        for by in [
            None,
            Some(TrafficDim::Category),
            Some(TrafficDim::StatusClass),
        ] {
            let mut rows = db.traffic(&span, by, false, &any).unwrap();
            rows.sort_by(|a, b| a.key.cmp(&b.key));
            say(&format!("{name} traffic by {by:?}"), format!("{rows:?}"));
        }
        say(
            &format!("{name} errors"),
            format!("{:?}", db.errors(&span, 20).unwrap()),
        );
        say(
            &format!("{name} failed sign-ins"),
            format!(
                "{:?} {:?} {:?}",
                db.auth_failure_total(&span).unwrap(),
                db.auth_failure_top_ips(from, to, 10).unwrap(),
                db.auth_failure_top_usernames(from, to, 10).unwrap()
            ),
        );
        let (s0, s1) = span.seconds();
        say(
            &format!("{name} slow"),
            format!("{:?}", db.slow_requests(s0, s1, 20).unwrap().len()),
        );
        say(
            &format!("{name} kinds"),
            format!("{:?}", db.principal_kinds(from, to).unwrap()),
        );
        say(
            &format!("{name} active"),
            format!("{:?}", db.active_principals(from, to).unwrap()),
        );
        say(
            &format!("{name} active a day"),
            format!("{:?}", db.active_per_day(from, to).unwrap()),
        );
        for anon in [AnonRows::Grouped, AnonRows::Each, AnonRows::Only] {
            let mut list = db.principals_with(from, to, 100, anon).unwrap();
            for p in &mut list {
                p.by_category.sort_by(|a, b| a.0.cmp(&b.0));
            }
            say(&format!("{name} principals {anon:?}"), format!("{list:?}"));
        }
        say(
            &format!("{name} downloads"),
            format!("{:?}", db.download_totals(from, to).unwrap()),
        );
        // A range is compared with the one before it.
        let before = (from - (to - from + 1), from - 1);
        for (a, b) in [(from, to), before] {
            say(
                &format!("{name} series {a}"),
                format!("{:?}", db.series_downloads(a, b).unwrap()),
            );
        }
        say(
            &format!("{name} origins"),
            format!("{:?}", db.top_origins(from, to, 50).unwrap()),
        );
        say(
            &format!("{name} countries"),
            format!("{:?}", db.countries(from, to).unwrap()),
        );
        say(
            &format!("{name} reading"),
            format!("{:?}", db.reading_totals(from, to).unwrap()),
        );
        say(
            &format!("{name} reading a day"),
            format!("{:?}", db.reading_days(from, to).unwrap()),
        );
        say(
            &format!("{name} readers"),
            format!("{:?}", db.top_readers(from, to, 10).unwrap()),
        );
        say(
            &format!("{name} volumes read"),
            format!("{:?}", db.top_volumes(from, to, 10).unwrap()),
        );
        say(
            &format!("{name} library"),
            format!("{}", db.library_days(from, to).unwrap().len()),
        );
        say(
            &format!("{name} uploads"),
            format!("{}", db.uploads_between(from, to).unwrap().len()),
        );
        let host = db.host_hours(from * 24, to * 24 + 23).unwrap();
        say(&format!("{name} host hours"), format!("{}", host.len()));
    }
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

#[test]
fn the_file_and_its_answers_are_beta_3s() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let db = AnalyticsDb::open(&path).unwrap();
    // The salt is random otherwise, and names a crawler whose address is let go.
    db.meta_set(keys::SALT, &"5a".repeat(32)).unwrap();
    db.meta_set(keys::TRACKING_SINCE, &(FIRST * DAY).to_string())
        .unwrap();
    for day in days() {
        a_day(&db, day);
    }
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

    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/analytics_beta3.txt");
    if std::env::var_os("BUNKO_WRITE_GOLDEN").is_some() {
        std::fs::write(&golden, &out).unwrap();
    }
    let want = std::fs::read_to_string(&golden)
        .unwrap()
        .replace("\r\n", "\n");
    for (i, (got, want)) in out.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "line {}", i + 1);
    }
    assert_eq!(out.lines().count(), want.lines().count());
}
