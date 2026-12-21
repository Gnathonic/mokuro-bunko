use super::super::testutil::temp_db;
use super::super::traffic::{
    ANON_GROUP, AnonRows, DownloadRow, IpCounts, KindDims, PrincipalCounts, TrafficCounts,
    TrafficDims,
};
use super::super::{AnalyticsTx, FILE_NAME, Retention};
use super::*;
use std::collections::BTreeSet;

/// 2027-01-15.
const START: i64 = 20_833;
const KEEP_ALL: Retention = Retention {
    ip_days: 30,
    hourly_days: 90,
    host_minute_days: 7,
    crawl_days: 90,
    forever_days: None,
};

fn int_of(db: &AnalyticsDb, sql: &str) -> i64 {
    db.read(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .unwrap()
}

/// Every row of `sql`, as text.
fn dump(db: &AnalyticsDb, sql: &str) -> Vec<String> {
    db.read(|c| {
        let mut st = c.prepare(sql)?;
        let n = st.column_count();
        let rows = st
            .query_map([], |r| {
                (0..n)
                    .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|v| v.join("|"))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    })
    .unwrap()
}

/// A table nobody decided about would grow for ever unnoticed.
#[test]
fn every_table_says_how_long_it_keeps_a_row() {
    let (_d, db) = temp_db();
    let tables: BTreeSet<String> = dump(
        &db,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .into_iter()
    .collect();
    let named = |t: &str| format!("{:?}", rusqlite::types::ValueRef::Text(t.as_bytes()));
    let ruled: BTreeSet<String> = RULES.iter().map(|r| named(r.table)).collect();
    assert_eq!(ruled.len(), RULES.len(), "one rule per table");
    assert_eq!(tables, ruled);
    for r in RULES {
        if let Some((column, _)) = r.at {
            dump(&db, &format!("SELECT MAX({column}) FROM {}", r.table));
        }
        assert!(
            r.at.is_some() || matches!(r.keep, Keep::State(_)),
            "{}: nothing dates its rows",
            r.table
        );
    }
}

/// Traffic was recorded on each of `days`.
fn recorded(db: &AnalyticsDb, days: std::ops::Range<i64>) {
    db.write(|tx| {
        for day in days {
            tx.conn.execute(
                "INSERT OR IGNORE INTO traffic_daily \
                 (day, protocol, method, category, detail, status_class) \
                 VALUES (?1, 'dav', 'GET', 'volume', '', 2)",
                [day],
            )?;
        }
        Ok(())
    })
    .unwrap();
}

/// What a year and more of traffic writes on `day`: accounts, a processor, the shared
/// `a:other`, and `visitors` new anonymous ones who come back some days later.
fn a_day(tx: &AnalyticsTx<'_>, day: i64, visitors: i64) -> Result<()> {
    let seen = |who: &str, n: i64, vols: &[i64]| -> Result<()> {
        for (cat, by) in [("volume", 1000), ("listing", 10)] {
            let c = PrincipalCounts {
                requests: n as u64,
                bytes_out: (n * by) as u64,
                bytes_in: 7,
            };
            tx.add_principal(day, who, cat, &c)?;
        }
        tx.see_principal(who, day * 86_400 + n, day * 86_400 + 60 + n)?;
        for v in vols {
            let series = v % 7;
            // Volume 6 of 7 is in no series; a third of the downloads break off.
            let key = if series == 6 {
                String::new()
            } else {
                format!("s{series}")
            };
            tx.add_download(&DownloadRow {
                day,
                principal: who,
                volume_key: &format!("v{v}"),
                series_key: &key,
                series_title: &format!("Series {series}"),
                bytes: if (v + n) % 3 == 0 { 40 } else { 100 },
                size: 100,
            })?;
        }
        Ok(())
    };
    seen("u:alice", 5 + day % 3, &[day % 11])?;
    seen("p:worker", 3, &[day % 5])?;
    seen("a:other", 2, &[day % 13])?;
    for back in [0, 1, 19] {
        for i in 0..visitors {
            let (born, n) = (day - back, (day * 31 + i * 17) % 97);
            if born >= START && (back == 0 || (born + i) % 3 == back % 3) {
                seen(&format!("a:{born:06}{i:06}"), n, &[n % 13, n % 4])?;
            }
        }
    }
    for o in [day % 5, 9] {
        tx.add_origin(day, &format!("https://o{o}.example.com"), 3)?;
    }
    Ok(())
}

/// Every answer the admin's views take from the folded tables.
fn answers(db: &AnalyticsDb, since: i64, today: i64) -> Vec<String> {
    let mut out = Vec::new();
    for (name, d0, d1) in [
        ("24h", today - 1, today),
        ("30d", today - 29, today),
        ("365d", today - 364, today),
        ("the 365d before", today - 729, today - 365),
        ("all", since, today),
    ] {
        out.push(format!("{name} series {:?}", db.series_downloads(d0, d1)));
        out.push(format!("{name} totals {:?}", db.download_totals(d0, d1)));
        // Only the series are compared with the period before.
        if d1 < today {
            continue;
        }
        out.push(format!("{name} kinds {:?}", db.principal_kinds(d0, d1)));
        out.push(format!("{name} active {:?}", db.active_principals(d0, d1)));
        out.push(format!("{name} per day {:?}", db.active_per_day(d0, d1)));
        out.push(format!("{name} origins {:?}", db.top_origins(d0, d1, 50)));
        for anon in [AnonRows::Grouped, AnonRows::Each, AnonRows::Only] {
            for limit in [5, LISTED_MAX] {
                let mut l = db.principals_with(d0, d1, limit, anon).unwrap();
                for p in &mut l {
                    p.by_category.sort_by(|a, b| a.0.cmp(&b.0));
                }
                out.push(format!("{name} {anon:?} {limit} {l:?}"));
            }
        }
    }
    let mut by_series = db.downloaders_by_series().unwrap();
    by_series.sort();
    out.push(format!("downloaders {by_series:?}"));
    for s in 0..7 {
        let mut v = db.downloaders_by_volume(&format!("s{s}")).unwrap();
        v.sort();
        let title = db.series_title_of(&format!("s{s}")).unwrap();
        out.push(format!("s{s} {title:?} {v:?}"));
    }
    out
}

/// The rows go, and no view at any range answers anything else than a database that
/// kept them all; what belongs to an account is not touched.
#[test]
fn folding_old_days_changes_no_answer() {
    let (_d, db) = temp_db();
    let (_k, kept) = temp_db();
    const PER_DAY: i64 = 3;
    let mut folded = 0;
    for day in START..START + 1100 {
        for db in [&db, &kept] {
            db.write(|tx| a_day(tx, day, PER_DAY)).unwrap();
        }
        recorded(&db, day..day + 1);
        // Some days the server is off.
        if day % 7 == 0 {
            folded += db.maintain(day * 86_400 + 3600, &KEEP_ALL).unwrap().pruned;
        }
        if [300, 500, 800, 1099].contains(&(day - START)) {
            let today = db.maintain(day * 86_400 + 7200, &KEEP_ALL).unwrap();
            folded += today.pruned;
            for (a, b) in answers(&db, START, day)
                .iter()
                .zip(answers(&kept, START, day))
            {
                assert_eq!(*a, b, "day {}", day - START);
            }
        }
    }
    assert!(folded > 10_000, "{folded} rows went");
    for (table, who) in [
        ("principal_daily", "principal"),
        ("principal_seen", "principal"),
        ("volume_downloads", "principal"),
    ] {
        let of_accounts = format!("SELECT * FROM {table} WHERE {who} < 'a' OR {who} >= 'b'");
        let a = dump(&db, &of_accounts);
        assert!(!a.is_empty());
        assert_eq!(a, dump(&kept, &of_accounts), "{table}");
        // And nothing a shorter range lists.
        if table != "principal_seen" {
            let recent = format!("SELECT * FROM {table} WHERE day >= {}", START + 1099 - 365);
            assert_eq!(dump(&db, &recent), dump(&kept, &recent), "{table}");
        }
    }
}

/// An old day costs the same however many visitors it had.
#[test]
fn an_old_days_rows_do_not_grow_with_its_visitors() {
    let mut rows = Vec::new();
    for n in [1_000i64, 3_000] {
        let (_d, db) = temp_db();
        db.write(|tx| {
            for i in 0..n {
                let who = format!("a:{i:012}");
                let c = PrincipalCounts {
                    requests: 2,
                    bytes_out: 10,
                    bytes_in: 0,
                };
                tx.add_principal(START, &who, "volume", &c)?;
                tx.see_principal(&who, START * 86_400, START * 86_400)?;
                tx.add_download(&DownloadRow {
                    day: START,
                    principal: &who,
                    volume_key: &format!("v{}", i % 20),
                    series_key: "s",
                    series_title: "S",
                    bytes: 1,
                    size: 1,
                })?;
                tx.add_origin(START, &format!("https://o{i}.example.com"), 1)?;
            }
            Ok(())
        })
        .unwrap();
        let at = |days: i64| (START + days) * 86_400;
        recorded(&db, START..START + 800);
        // Not while a range still lists them.
        db.maintain(at(366), &KEEP_ALL).unwrap();
        assert_eq!(int_of(&db, "SELECT COUNT(*) FROM principal_daily"), n);
        db.maintain(at(731), &KEEP_ALL).unwrap();
        assert_eq!(int_of(&db, "SELECT COUNT(*) FROM volume_downloads"), n);
        db.maintain(at(732), &KEEP_ALL).unwrap();
        let g = db
            .principals_with(START, START + 732, 5, AnonRows::Grouped)
            .unwrap();
        assert_eq!(
            (g.len(), g[0].principal.as_str(), g[0].totals.requests),
            (1, ANON_GROUP, 2 * n as u64)
        );
        let m = n as u64;
        assert_eq!(db.principal_kinds(START, START).unwrap(), (0, m, 0));
        assert_eq!(db.download_totals(START, START).unwrap(), (m, m));
        let origins = db.top_origins(START, START, 5_000).unwrap();
        assert_eq!(origins.iter().map(|o| o.1).sum::<u64>(), m);
        rows.push(
            [
                "principal_daily",
                "principal_seen",
                "volume_downloads",
                "origins_daily",
                "anon_daily",
                "anon_days",
                "old_downloads",
                "old_downloaders",
                "old_origins",
            ]
            .map(|t| int_of(&db, &format!("SELECT COUNT(*) FROM {t}"))),
        );
    }
    let listed = LISTED_MAX as i64;
    let origins = super::super::clients::ORIGINS_PER_DAY + 1;
    assert_eq!(rows[0], [listed, listed, 0, 0, 1, 1, 20, 2, origins]);
    assert_eq!(rows[1], rows[0]);
}

/// An id can come back for as long as its salt lives, so it is not folded before.
#[test]
fn a_visitor_is_not_folded_while_its_salt_lives() {
    let (_d, db) = temp_db();
    db.write(|tx| a_day(tx, START, 600)).unwrap();
    recorded(&db, START..START + 1100);
    let before = dump(&db, "SELECT * FROM principal_daily");
    let long = Retention {
        ip_days: 1000,
        ..KEEP_ALL
    };
    db.maintain((START + 1001) * 86_400, &long).unwrap();
    assert_eq!(dump(&db, "SELECT * FROM principal_daily"), before);
    assert_eq!(int_of(&db, "SELECT COUNT(*) FROM old_downloads"), 0);
    db.maintain((START + 1002) * 86_400, &long).unwrap();
    assert!(dump(&db, "SELECT * FROM principal_daily").len() < before.len());
}

/// A clock that runs years ahead for some weeks folds nothing, and the lists are whole
/// when it is right again; a server that is seldom on folds later, not never.
#[test]
fn a_clock_that_runs_ahead_folds_nothing() {
    let (_d, db) = temp_db();
    for day in START..START + 400 {
        db.write(|tx| a_day(tx, day, 3)).unwrap();
    }
    recorded(&db, START..START + 366);
    let tables = [
        "principal_daily",
        "principal_seen",
        "volume_downloads",
        "origins_daily",
    ];
    let all = || tables.map(|t| dump(&db, &format!("SELECT * FROM {t}")));
    let before = all();
    let ahead = START + 5_000;
    for day in ahead..ahead + 30 {
        recorded(&db, day..day + 1);
        db.maintain(day * 86_400, &KEEP_ALL).unwrap();
        assert!(all() == before, "day {}", day - ahead);
    }
    // Real days go on; the first one's rows are old by both counts.
    recorded(&db, START + 366..START + 400);
    db.maintain((START + 400) * 86_400, &KEEP_ALL).unwrap();
    assert!(all() != before);
    let left = "SELECT COUNT(*) FROM origins_daily WHERE day <";
    assert_eq!(int_of(&db, &format!("{left} {}", START + 33)), 0);
    assert_eq!(int_of(&db, &format!("{left} {}", START + 34)), 2);
}

/// A file a release before this wrote is changed in place, and its rows count on.
#[test]
fn an_older_file_is_upgraded_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
            .unwrap();
        c.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .unwrap();
        for sql in super::super::traffic::DDL
            .iter()
            .chain(super::super::clients::DDL)
        {
            c.execute_batch(sql).unwrap();
        }
        c.execute_batch(
            "INSERT INTO meta VALUES ('schema_version', '1'), ('tracking_since', '1800000000')",
        )
        .unwrap();
        let tx = AnalyticsTx { conn: &c };
        c.execute_batch("BEGIN").unwrap();
        a_day(&tx, START, 700).unwrap();
        c.execute_batch("COMMIT").unwrap();
    }
    let (_k, kept) = temp_db();
    kept.write(|tx| a_day(tx, START, 700)).unwrap();
    let db = AnalyticsDb::open(&path).unwrap();
    recorded(&db, START..START + 800);
    db.maintain((START + 800) * 86_400, &KEEP_ALL).unwrap();
    assert!(int_of(&db, "SELECT COUNT(*) FROM old_downloads") > 0);
    assert_eq!(
        answers(&db, START, START + 800),
        answers(&kept, START, START + 800)
    );
    shrinks_after_a_flood(&db, &path);
}

#[test]
fn a_new_file_gives_a_floods_space_back() {
    let (dir, db) = temp_db();
    db.write(|tx| a_day(tx, START, 100)).unwrap();
    shrinks_after_a_flood(&db, &dir.path().join(FILE_NAME));
}

fn shrinks_after_a_flood(db: &AnalyticsDb, path: &std::path::Path) {
    let len = || {
        db.checkpoint().unwrap();
        std::fs::metadata(path).unwrap().len()
    };
    let rest = |db: &AnalyticsDb| {
        let mut all = dump(db, "SELECT * FROM principal_daily");
        all.extend(dump(db, "SELECT * FROM volume_downloads"));
        all
    };
    let (before, rows) = (len(), rest(db));
    // Little to give back is left for the rows to come.
    assert_eq!(db.give_back_space().unwrap(), 0);
    let agent = "x".repeat(1000);
    for round in 0..2 {
        db.write(|tx| {
            for i in 0..40_000 {
                let c = IpCounts {
                    requests: 1,
                    user_agent: Some(agent.clone()),
                    ..IpCounts::default()
                };
                tx.add_ip(START, &format!("198.51.100.{i}"), &c)?;
            }
            Ok(())
        })
        .unwrap();
        let full = len();
        assert!(full > before + (32 << 20), "{before} to {full}");
        db.maintain((START + 40) * 86_400, &KEEP_ALL).unwrap();
        assert_eq!(len(), full, "a prune alone frees nothing");
        assert!(db.give_back_space().unwrap() > 0);
        assert!(len() < before + (2 << 20), "round {round}: {} left", len());
    }
    assert_eq!(rest(db), rows);
    assert_eq!(dump(db, "PRAGMA quick_check(1)").len(), 1);
}

/// Without its file the database is all memory: it holds a day or two of everything,
/// however long the server runs.
#[test]
fn a_database_in_memory_stays_small() {
    let db = AnalyticsDb::open_in_memory().unwrap();
    let size = |db: &AnalyticsDb| int_of(db, "PRAGMA page_count") * int_of(db, "PRAGMA page_size");
    let mut most = [0i64; 2];
    for d in 0..90 {
        let day = START + d;
        db.write(|tx| {
            a_day(tx, day, 0)?;
            for i in 0..500 {
                let ip = format!("2001:db8:{d:x}:{i:x}::1");
                let who = format!("a:{:012x}", d * 1000 + i);
                let c = PrincipalCounts {
                    requests: 1,
                    ..Default::default()
                };
                tx.add_principal(day, &who, "volume", &c)?;
                tx.see_principal(&who, day * 86_400, day * 86_400)?;
                tx.add_anon_ip(day, &who, &ip, 1)?;
                let c = IpCounts {
                    requests: 1,
                    ..IpCounts::default()
                };
                tx.add_ip(day, &ip, &c)?;
                tx.add_auth_failures(day * 24, &ip, "admin", 1)?;
            }
            for h in 0..24 {
                let dims = TrafficDims {
                    protocol: "dav",
                    method: "GET",
                    category: "volume",
                    detail: "",
                    status_class: 2,
                };
                let c = TrafficCounts {
                    requests: 1,
                    ..TrafficCounts::default()
                };
                tx.add_traffic(day * 24 + h, &dims, &c)?;
                let kind = KindDims {
                    protocol: "dav",
                    method: "GET",
                    category: "volume",
                };
                tx.add_errors(day * 24 + h, &kind, 500, 1)?;
            }
            Ok(())
        })
        .unwrap();
        // The configured retention does not apply.
        db.maintain((day + 1) * 86_400 + 60, &KEEP_ALL).unwrap();
        let half = usize::from(d >= 30);
        most[half] = most[half].max(size(&db));
    }
    assert!(most[1] <= most[0] + (64 << 10), "{most:?}");
    assert!(most[1] < 4 << 20, "{most:?}");
    // Yesterday and today still read.
    let today = START + 90;
    assert_eq!(db.principal_kinds(today - 1, today).unwrap(), (1, 501, 1));
    assert_eq!(db.principal_kinds(START, today - 2).unwrap(), (0, 0, 0));
}
