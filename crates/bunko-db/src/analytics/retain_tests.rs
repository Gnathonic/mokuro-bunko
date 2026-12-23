use super::super::host::HostMinute;
use super::super::testutil::temp_db;
use super::super::traffic::{IpCounts, PrincipalCounts, TrafficCounts, TrafficDims};
use super::super::{AnalyticsDb, Retention, maintain, reading};
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const DAY: i64 = 86_400;
/// The day the tests start on, and a moment well inside the last one.
const START: i64 = 21_000;
const NOW: i64 = (START + 500) * DAY + 13 * 3600 + 1234;

fn texts(db: &AnalyticsDb, sql: &str) -> Vec<String> {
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

fn int_of(db: &AnalyticsDb, sql: &str) -> i64 {
    db.read(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .unwrap()
}

/// A table nobody decided about would grow for ever unnoticed.
#[test]
fn every_table_says_how_long_it_keeps_a_row() {
    let (_d, db) = temp_db();
    let tables: BTreeSet<String> = db
        .read(|c| {
            let mut st = c.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )?;
            let names = st.query_map([], |r| r.get(0))?;
            Ok(names.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    let ruled: BTreeSet<String> = RULES.iter().map(|r| r.table.to_string()).collect();
    assert_eq!(ruled.len(), RULES.len(), "one rule per table");
    assert_eq!(tables, ruled);
    for r in RULES {
        let undated = matches!(r.keep, Keep::State(_));
        assert_eq!(r.at.is_none(), undated, "{}: what dates its rows?", r.table);
    }
}

/// Put one row into `table`, its date column (when it has one) at `at` and every other
/// column made up, the text ones from `seed`.
fn put_row(conn: &Connection, table: &str, date: Option<(&str, i64)>, seed: i64) {
    let mut st = conn
        .prepare(&format!(
            "SELECT name, type FROM pragma_table_info('{table}')"
        ))
        .unwrap();
    let columns: Vec<(String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let values: Vec<String> = columns
        .iter()
        .map(|(name, kind)| match date {
            Some((column, at)) if column == name => at.to_string(),
            _ if kind == "TEXT" => format!("'[{seed}]'"),
            // `id`: a key SQLite numbers itself, except the one-row tables'.
            _ if name == "id" && date.is_some() => "NULL".into(),
            _ => "1".into(),
        })
        .collect();
    let names: Vec<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();
    conn.execute(
        &format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        ),
        [],
    )
    .unwrap_or_else(|e| panic!("{table}: {e}"));
}

/// The upkeep of a file does what [`RULES`] says of each table, to the day: a prune that
/// runs without its rule, or a rule nothing acts on, fails here.
#[test]
fn the_upkeep_does_what_the_rules_say() {
    // All different, so that no rule passes for another.
    let retention = Retention {
        ip_days: 11,
        hourly_days: 17,
        host_minute_days: 5,
        crawl_days: 23,
    };
    const DAYS: i64 = 410;
    let (_d, db) = temp_db();
    db.write(|tx| {
        for r in RULES {
            match r.at {
                Some((column, unit)) => {
                    for age in 0..=DAYS {
                        let at = unit.of(NOW - age * DAY);
                        put_row(tx.conn, r.table, Some((column, at)), age);
                    }
                }
                None if r.table == "meta" => {}
                None => put_row(tx.conn, r.table, None, 0),
            }
        }
        Ok(())
    })
    .unwrap();
    let state = |db: &AnalyticsDb| -> BTreeMap<&str, Vec<String>> {
        RULES
            .iter()
            .filter(|r| r.at.is_none() && r.table != "meta")
            .map(|r| (r.table, texts(db, &format!("SELECT * FROM {}", r.table))))
            .collect()
    };
    let before = state(&db);
    db.maintain(NOW, &retention).unwrap();
    assert_eq!(state(&db), before, "present state is not the upkeep's");
    for r in RULES {
        let Some((column, unit)) = r.at else {
            continue;
        };
        let days = match r.keep {
            Keep::HourlyDays => 17,
            Keep::IpDays => 11,
            Keep::SlowDays => i64::from(maintain::SLOW_DAYS),
            Keep::HostMinuteDays => 5,
            Keep::CrawlDays => 23,
            Keep::PassDays => reading::PASS_KEEP_DAYS,
            Keep::Forever(_) => DAYS,
            Keep::State(_) => unreachable!("{} has a date", r.table),
        };
        let oldest = int_of(&db, &format!("SELECT MIN({column}) FROM {}", r.table));
        assert_eq!(
            oldest,
            unit.of(NOW - days * DAY),
            "{}: the oldest row left is not {days} days old",
            r.table
        );
        let left = int_of(
            &db,
            &format!("SELECT COUNT(DISTINCT {column}) FROM {}", r.table),
        );
        assert_eq!(left, days + 1, "{}: rows inside its days", r.table);
    }
}

fn pages(db: &AnalyticsDb) -> i64 {
    int_of(
        db,
        "SELECT page_count - freelist_count FROM pragma_page_count, pragma_freelist_count",
    )
}

/// Three times the days need no more memory, and what is left is a day or two of rows.
fn stays_small(a_day: impl Fn(&AnalyticsDb, i64), dated: &[&str]) {
    const N: i64 = 30;
    let after = |days: i64| {
        let db = AnalyticsDb::open_in_memory().unwrap();
        for d in 0..days {
            a_day(&db, START + d);
            // The configured retention does not apply.
            db.maintain((START + d + 1) * DAY + 60, &Retention::default())
                .unwrap();
        }
        for table in dated {
            let r = RULES.iter().find(|r| r.table == *table).unwrap();
            let (column, unit) = r.at.unwrap();
            let oldest = int_of(&db, &format!("SELECT MIN({column}) FROM {table}"));
            // The last two complete days keep their hours for the rollup.
            assert!(oldest >= unit.of((START + days - 2) * DAY), "{table}");
        }
        pages(&db)
    };
    let (once, thrice) = (after(N), after(3 * N));
    assert!(thrice <= once + 4, "{once} pages, then {thrice}");
}

/// An idle server's sampler writes the host's hours without any traffic to roll up.
#[test]
fn in_memory_host_hours_alone_stay_small() {
    let a_day = |db: &AnalyticsDb, day: i64| {
        db.write(|tx| {
            for hour in day * 24..(day + 1) * 24 {
                for minute in (0..60).step_by(10) {
                    tx.put_host_minute(&HostMinute {
                        minute: hour * 60 + minute,
                        ..HostMinute::default()
                    })?;
                }
                tx.roll_host_hour(hour)?;
            }
            Ok(())
        })
        .unwrap();
    };
    stays_small(a_day, &["host_minute", "host_hourly"]);
}

#[test]
fn in_memory_traffic_stays_small() {
    let a_day = |db: &AnalyticsDb, day: i64| {
        db.write(|tx| {
            for i in 0..200 {
                let ip = format!("2001:db8:{:x}:{i:x}::1", day - START);
                let who = format!("a:{:012x}", day * 1000 + i);
                let c = PrincipalCounts {
                    requests: 1,
                    ..Default::default()
                };
                tx.add_principal(day, &who, "volume", &c)?;
                tx.see_principal(&who, day * DAY, day * DAY)?;
                tx.add_anon_ip(day, &who, &ip, 1)?;
                let c = IpCounts {
                    requests: 1,
                    ..IpCounts::default()
                };
                tx.add_ip(day, &ip, &c)?;
                tx.add_auth_failures(day * 24, &ip, "admin", 1)?;
                tx.add_origin(day, &format!("https://o{i}.example.com"), 1)?;
            }
            for hour in day * 24..(day + 1) * 24 {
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
                tx.add_traffic(hour, &dims, &c)?;
            }
            Ok(())
        })
        .unwrap();
    };
    stays_small(
        a_day,
        &[
            "traffic_hourly",
            "traffic_daily",
            "principal_daily",
            "principal_seen",
            "ip_daily",
            "auth_failures",
            "origins_daily",
        ],
    );
}
