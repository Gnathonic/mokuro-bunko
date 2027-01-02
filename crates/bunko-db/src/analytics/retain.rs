//! How long each table of `analytics.sqlite` keeps its rows, table by table: [`RULES`] says
//! what the upkeep ([`super::maintain`]) does today, and why the tables it leaves alone
//! are kept for good. The tests fail for a table without an entry, and for an entry the
//! upkeep does not act on.
//!
//! In memory (the file could not be opened) a dated row goes after [`IN_MEMORY_DAYS`]
//! whatever its entry says ([`prune_in_memory`]).

use crate::error::Result;
use rusqlite::Connection;

/// Whole days kept, besides today, of analytics that live in memory only.
pub(crate) const IN_MEMORY_DAYS: u32 = 1;

/// What the numbers of a time column count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    Day,
    Hour,
    Minute,
    Second,
    Milli,
}

impl Unit {
    /// Epoch seconds as this unit.
    pub fn of(self, s: i64) -> i64 {
        match self {
            Unit::Day => s.div_euclid(86_400),
            Unit::Hour => s.div_euclid(3600),
            Unit::Minute => s.div_euclid(60),
            Unit::Second => s,
            Unit::Milli => s.saturating_mul(1000),
        }
    }
}

/// How long a table keeps a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// `retention.hourly_days`, and never a day the rollup may still rebuild.
    HourlyDays,
    /// `retention.ip_days`: the row names an address.
    IpDays,
    /// `retention.ip_days`, at most [`super::maintain::SLOW_DAYS`].
    SlowDays,
    /// `retention.host_minute_days`.
    HostMinuteDays,
    /// `retention.crawl_days`.
    CrawlDays,
    /// [`super::reading::PASS_KEEP_DAYS`].
    PassDays,
    /// For good. The text says what shows it, and what bounds a day's rows.
    Forever(&'static str),
    /// No log but the present state of something, replaced in place: the upkeep never
    /// deletes it. The text says of what.
    State(&'static str),
}

pub(crate) struct Rule {
    pub table: &'static str,
    /// The column that dates a row, when it has one.
    pub at: Option<(&'static str, Unit)>,
    pub keep: Keep,
}

const fn rule(table: &'static str, column: &'static str, unit: Unit, keep: Keep) -> Rule {
    Rule {
        table,
        at: Some((column, unit)),
        keep,
    }
}

const fn state(table: &'static str, of: &'static str) -> Rule {
    Rule {
        table,
        at: None,
        keep: Keep::State(of),
    }
}

const FIXED_NAMES: Keep = Keep::Forever("the charts at every range; names from fixed lists");
const PER_ACCOUNT: Keep = Keep::Forever("the charts at every range; a row per account");
const ONE_ROW: Keep = Keep::Forever("the charts at every range; one row a day");

/// Every table of the file, and how long it keeps a row.
pub(crate) const RULES: &[Rule] = &[
    state("meta", "the file"),
    rule("traffic_hourly", "hour", Unit::Hour, Keep::HourlyDays),
    rule("latency_hourly", "hour", Unit::Hour, Keep::HourlyDays),
    rule("errors_hourly", "hour", Unit::Hour, Keep::HourlyDays),
    rule("host_hourly", "hour", Unit::Hour, Keep::HourlyDays),
    rule("traffic_daily", "day", Unit::Day, FIXED_NAMES),
    rule("latency_daily", "day", Unit::Day, FIXED_NAMES),
    rule("errors_daily", "day", Unit::Day, FIXED_NAMES),
    rule("clients_daily", "day", Unit::Day, FIXED_NAMES),
    rule("geo_daily", "day", Unit::Day, FIXED_NAMES),
    rule("auth_failures_daily", "day", Unit::Day, ONE_ROW),
    rule("library_daily", "day", Unit::Day, ONE_ROW),
    rule("ip_daily", "day", Unit::Day, Keep::IpDays),
    rule("anon_ips", "day", Unit::Day, Keep::IpDays),
    rule("client_principals", "day", Unit::Day, Keep::IpDays),
    rule("client_mix_principals", "day", Unit::Day, Keep::IpDays),
    rule("auth_failures", "hour", Unit::Hour, Keep::IpDays),
    rule("slow_requests", "at", Unit::Second, Keep::SlowDays),
    rule("crawl_episodes", "last_at", Unit::Second, Keep::CrawlDays),
    rule("host_minute", "minute", Unit::Minute, Keep::HostMinuteDays),
    // The pages a reading pass credited: kept while its volume may still see views of
    // that pass (a device syncing late), not with the reading rows.
    rule("reading_pages", "last_ms", Unit::Milli, Keep::PassDays),
    rule(
        "principal_daily",
        "day",
        Unit::Day,
        Keep::Forever(
            "distinct visitors and the list of the heaviest, at every range; a row per \
             category for each account and for ANON_PER_DAY visitors",
        ),
    ),
    rule(
        "principal_seen",
        "last_seen",
        Unit::Second,
        Keep::Forever("when a listed visitor was first and last here; a row per id"),
    ),
    rule(
        "volume_downloads",
        "day",
        Unit::Day,
        Keep::Forever(
            "downloads and distinct downloaders at every range, and the funnel; a row per \
             volume each of the day's visitors took",
        ),
    ),
    rule(
        "origins_daily",
        "day",
        Unit::Day,
        Keep::Forever("the top origins at every range; ORIGINS_PER_DAY"),
    ),
    rule("uploads_daily", "day", Unit::Day, PER_ACCOUNT),
    rule(
        "reading_daily",
        "day",
        Unit::Day,
        Keep::Forever("reading at every range; a row per volume an account read that day"),
    ),
    // Rows the file no longer lists go after POSITIONS_KEEP_MS (`ingest_positions`).
    state("read_positions", "each account's positions.json"),
    // What keeps an upload seen before from counting twice: a device's month may be
    // uploaded again at any time.
    state("history_cursor", "each account's history files"),
    state("volume_progress", "each account's volume-data.json"),
    state("devices", "at most DEVICES_PER_USER devices of an account"),
    state("library_scan", "the latest scan"),
    state("library_series", "the library"),
    state("archive_pages", "the library"),
];

/// Delete the dated rows older than [`IN_MEMORY_DAYS`] that the ordinary prune keeps:
/// what is kept for good on disk, and the host's hours, which that prune keeps until the
/// rollup has passed them (it has nothing to do without traffic). Reading state without a
/// date (cursors, positions) and the reading passes stay: letting them go would count an
/// upload seen before a second time.
pub(super) fn prune_in_memory(conn: &Connection, now_s: i64) -> Result<u64> {
    let day_start = Unit::Day.of(now_s) * 86_400;
    let cut_s = day_start - i64::from(IN_MEMORY_DAYS) * 86_400;
    let mut n = 0;
    for r in RULES {
        let Some((column, unit)) = r.at else {
            continue;
        };
        if matches!(r.keep, Keep::Forever(_)) || r.table == "host_hourly" {
            n += conn.execute(
                &format!("DELETE FROM {} WHERE {column} < ?1", r.table),
                [unit.of(cut_s)],
            )? as u64;
        }
    }
    Ok(n)
}

#[cfg(test)]
#[path = "retain_tests.rs"]
mod tests;
