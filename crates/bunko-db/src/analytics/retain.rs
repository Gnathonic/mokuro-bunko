//! How long each table of `analytics.sqlite` keeps its rows ([`RULES`]: a table without
//! an entry fails a test), and what happens to rows too old to be shown one by one.
//!
//! The admin's views reach back to the first record (`range=all`), so a daily row that
//! still counts there is never just deleted. What an old row adds to is kept, and the
//! row goes ([`fold`]):
//!
//! - **Anonymous visitors.** Their ids change with the salt, so one not seen for
//!   [`VISITOR_DAYS`] never comes back, and only `range=all` still reads its rows: as
//!   sums, as one of a day's visitors, and in the list of the heaviest visitors. That
//!   list shows at most [`LISTED_MAX`], so those keep their rows; the others become one
//!   row per day and category (`anon_daily`) and a count per day (`anon_days`).
//! - **Their downloads** ([`DOWNLOAD_DAYS`]: the `365d` range also reads the year before
//!   it) become one row per volume (`old_downloads`), with the distinct downloaders of
//!   each volume, of each series and of the server counted at that moment
//!   (`old_downloaders`). An id is folded once, with every row it has, so no visitor is
//!   counted twice.
//! - **Origins** older than [`ORIGIN_DAYS`] become one row per origin (`old_origins`).
//!
//! A folded row cannot be taken apart again, so the clock's word alone is not enough
//! ([`cut`]): one that runs ahead for a while folds nothing.

use super::traffic::ANON_OTHER;
use super::{AnalyticsDb, AnalyticsTx, uint};
use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// Most principals the admin's usage lists show.
pub const LISTED_MAX: usize = 500;
/// The `365d` range reads its last 365 days.
const VISITOR_DAYS: i64 = 366;
const ORIGIN_DAYS: i64 = 366;
/// The popular series compare a range with the one before it: 730 days.
const DOWNLOAD_DAYS: i64 = 731;

/// Recorded days asked for beyond the ones a fold waits for ([`cut`]).
const CLOCK_MARGIN_DAYS: i64 = 30;

/// Distinct anonymous visitors folded so far.
pub(crate) const OLD_VISITORS: &str = "old_visitors";
/// The UTC day [`fold`] last ran.
const FOLDED_ON: &str = "folded_on_day";

pub(crate) const DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS anon_daily (
        day INTEGER NOT NULL, category TEXT NOT NULL,
        requests INTEGER NOT NULL DEFAULT 0, bytes_out INTEGER NOT NULL DEFAULT 0,
        bytes_in INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (day, category)
    ) WITHOUT ROWID",
    // `last_seen`: the latest of that day's folded visitors (epoch seconds).
    "CREATE TABLE IF NOT EXISTS anon_days (
        day INTEGER PRIMARY KEY, visitors INTEGER NOT NULL DEFAULT 0, last_seen INTEGER
    )",
    // `downloaders`: distinct folded visitors with a whole download; `other`: the shared
    // `a:other` had one too (it lives on, so it is not among them).
    "CREATE TABLE IF NOT EXISTS old_downloads (
        series_key TEXT NOT NULL, volume_key TEXT NOT NULL, series_title TEXT NOT NULL,
        downloads INTEGER NOT NULL, downloaders INTEGER NOT NULL, other INTEGER NOT NULL,
        bytes INTEGER NOT NULL, first_day INTEGER NOT NULL, last_day INTEGER NOT NULL,
        PRIMARY KEY (series_key, volume_key)
    ) WITHOUT ROWID",
    // The same per series, and for the whole server in the row of series ''.
    "CREATE TABLE IF NOT EXISTS old_downloaders (
        series_key TEXT PRIMARY KEY, downloaders INTEGER NOT NULL, other INTEGER NOT NULL,
        first_day INTEGER NOT NULL, last_day INTEGER NOT NULL
    ) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS old_origins (
        origin TEXT PRIMARY KEY, requests INTEGER NOT NULL,
        first_day INTEGER NOT NULL, last_day INTEGER NOT NULL
    ) WITHOUT ROWID",
];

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
    /// `retention.ip_days`.
    IpDays,
    /// `retention.ip_days`, at most [`super::maintain::SLOW_DAYS`].
    SlowDays,
    /// `retention.host_minute_days`.
    HostMinuteDays,
    /// `retention.crawl_days`.
    CrawlDays,
    /// [`super::reading::PASS_KEEP_DAYS`].
    PassDays,
    /// For ever: `range=all` shows it. The text says what bounds a day's rows.
    Forever(&'static str),
    /// No log but the present state of something, replaced in place. The text says of
    /// what.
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

const FIXED_NAMES: Keep = Keep::Forever("names from fixed lists");
const PER_ACCOUNT: Keep = Keep::Forever("a row per account");
const ONE_ROW: Keep = Keep::Forever("one row a day");
const READING: Keep = Keep::Forever("super::reading::NEW_ROWS_PER_DAY new ones per account");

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
        Keep::Forever("ANON_PER_DAY visitors, folded once old; a row per account"),
    ),
    rule(
        "principal_seen",
        "last_seen",
        Unit::Second,
        Keep::Forever("goes with the visitor's last principal_daily row"),
    ),
    rule(
        "volume_downloads",
        "day",
        Unit::Day,
        Keep::Forever("DayCaps::downloads of visitors, folded once old; what accounts took"),
    ),
    rule(
        "origins_daily",
        "day",
        Unit::Day,
        Keep::Forever("ORIGINS_PER_DAY, folded once old"),
    ),
    rule("anon_daily", "day", Unit::Day, FIXED_NAMES),
    rule("anon_days", "day", Unit::Day, ONE_ROW),
    rule("uploads_daily", "day", Unit::Day, PER_ACCOUNT),
    rule("reading_daily", "day", Unit::Day, READING),
    state("old_downloads", "the volumes ever downloaded"),
    state("old_downloaders", "the series ever downloaded"),
    state(
        "old_origins",
        "the origins ever seen, ORIGINS_PER_DAY new ones a day at most",
    ),
    // Rows the file no longer lists go after POSITIONS_KEEP_MS (`ingest_positions`).
    state("read_positions", "each account's positions.json"),
    // What keeps an upload seen before from counting twice: a device's month may be
    // uploaded again at any time.
    state(
        "history_cursor",
        "each account's history files, new ones within NEW_ROWS_PER_DAY",
    ),
    state("volume_progress", "each account's volume-data.json"),
    state("devices", "at most DEVICES_PER_USER devices of an account"),
    state("reading_allowance", "the accounts"),
    state("library_scan", "the latest scan"),
    state("library_series", "the library"),
    state("archive_pages", "the library"),
];

/// Fold the rows no view reads one by one any more (see the module docs), once a UTC
/// day. Returns the rows that went.
pub(crate) fn fold(conn: &Connection, now_s: i64, ip_days: u32) -> Result<u64> {
    let tx = AnalyticsTx { conn };
    let today = Unit::Day.of(now_s);
    let done = tx.meta_get(FOLDED_ON)?.and_then(|v| v.parse::<i64>().ok());
    if done == Some(today) {
        return Ok(0);
    }
    // An id can come back while the salt that made it lives.
    let salt_days = i64::from(ip_days) + 1;
    let mut n = 0;
    if let Some(cut) = cut(conn, today, VISITOR_DAYS.max(salt_days))? {
        n += fold_visitors(&tx, cut)?;
    }
    if let Some(cut) = cut(conn, today, DOWNLOAD_DAYS.max(salt_days))? {
        n += fold_downloads(&tx, cut)?;
    }
    if let Some(cut) = cut(conn, today, ORIGIN_DAYS)? {
        n += fold_origins(&tx, cut)?;
    }
    tx.meta_set(FOLDED_ON, &today.to_string())?;
    Ok(n)
}

/// Rows before this day are more than `days` old by the clock, and the server has
/// recorded traffic on that many later days and [`CLOCK_MARGIN_DAYS`] more. A clock that
/// jumps ahead adds one recorded day per real day, so it must stay wrong for a month
/// before a row could go early. `None`: not that many days are recorded yet.
fn cut(conn: &Connection, today: i64, days: i64) -> Result<Option<i64>> {
    let recorded: Option<i64> = conn
        .prepare_cached(
            "SELECT DISTINCT day FROM traffic_daily ORDER BY day DESC LIMIT 1 OFFSET ?1",
        )?
        .query_row([days + CLOCK_MARGIN_DAYS], |r| r.get(0))
        .optional()?;
    Ok(recorded.map(|day| day.min(today - days)))
}

/// How many of the visitors of days `from..=to` are no longer kept one by one (one with
/// more than one of those days counts once; exact when all their days are inside).
pub(super) fn old_visitors(conn: &Connection, from_day: i64, to_day: i64) -> Result<u64> {
    let days: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(visitors), 0) FROM anon_days WHERE day >= ?1 AND day <= ?2",
        )?
        .query_row(params![from_day, to_day], |r| r.get(0))?;
    let all = super::meta_get(conn, OLD_VISITORS)?.and_then(|v| v.parse::<i64>().ok());
    Ok(uint(days.min(all.unwrap_or(0))))
}

/// Put the anonymous ids of `table` last seen before day `cut` into `temp.folding`
/// (never [`ANON_OTHER`], which lives on). Returns how many.
fn select_old_ids(conn: &Connection, table: &str, cut: i64, but: &str) -> Result<u64> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS folding (principal TEXT PRIMARY KEY) WITHOUT ROWID; \
         DELETE FROM temp.folding;",
    )?;
    Ok(conn.execute(
        &format!(
            "INSERT INTO temp.folding SELECT principal FROM {table} \
             WHERE principal >= 'a:' AND principal < 'a;' AND principal != ?2 \
             GROUP BY principal HAVING MAX(day) < ?1 {but}"
        ),
        params![cut, ANON_OTHER],
    )? as u64)
}

fn fold_visitors(tx: &AnalyticsTx<'_>, cut: i64) -> Result<u64> {
    let conn = tx.conn;
    // The heaviest visitors of all time stay: the list of them shows no others, and
    // an id this old gains no more bytes.
    let old = select_old_ids(
        conn,
        "principal_daily",
        cut,
        &format!(
            "AND principal NOT IN (SELECT principal FROM (\
             SELECT principal, SUM(bytes_out) AS b FROM principal_daily \
             WHERE principal >= 'a:' AND principal < 'a;' \
             GROUP BY principal ORDER BY b DESC, principal ASC LIMIT {LISTED_MAX}))"
        ),
    )?;
    let mut n = 0;
    if old > 0 {
        conn.execute(
            "INSERT INTO anon_days (day, visitors, last_seen) \
             SELECT d.day, COUNT(DISTINCT d.principal), MAX(s.last_seen) FROM principal_daily d \
             LEFT JOIN principal_seen s ON s.principal = d.principal \
             WHERE d.day < ?1 AND d.principal IN (SELECT principal FROM temp.folding) \
             GROUP BY d.day \
             ON CONFLICT (day) DO UPDATE SET visitors = visitors + excluded.visitors, \
             last_seen = MAX(COALESCE(last_seen, excluded.last_seen), \
             COALESCE(excluded.last_seen, last_seen))",
            [cut],
        )?;
        conn.execute(
            "INSERT INTO anon_daily (day, category, requests, bytes_out, bytes_in) \
             SELECT day, category, SUM(requests), SUM(bytes_out), SUM(bytes_in) \
             FROM principal_daily \
             WHERE day < ?1 AND principal IN (SELECT principal FROM temp.folding) \
             GROUP BY day, category \
             ON CONFLICT (day, category) DO UPDATE SET \
             requests = requests + excluded.requests, bytes_out = bytes_out + excluded.bytes_out, \
             bytes_in = bytes_in + excluded.bytes_in",
            [cut],
        )?;
        n += conn.execute(
            "DELETE FROM principal_daily \
             WHERE day < ?1 AND principal IN (SELECT principal FROM temp.folding)",
            [cut],
        )? as u64;
        tx.meta_add(OLD_VISITORS, super::int(old))?;
    }
    // Their last-seen times, and any other a full flush window left without a day row.
    n += conn.execute(
        "DELETE FROM principal_seen WHERE principal >= 'a:' AND principal < 'a;' \
         AND last_seen < ?1 AND principal NOT IN (SELECT principal FROM principal_daily \
         WHERE principal >= 'a:' AND principal < 'a;')",
        [cut * 86_400],
    )? as u64;
    Ok(n)
}

fn fold_downloads(tx: &AnalyticsTx<'_>, cut: i64) -> Result<u64> {
    let conn = tx.conn;
    select_old_ids(conn, "volume_downloads", cut, "")?;
    // `a:other` is one downloader for ever: its old rows go day by day.
    const OLD: &str = "day < ?1 AND (principal = ?2 \
         OR principal IN (SELECT principal FROM temp.folding))";
    const DOWNLOADERS: &str = "COUNT(DISTINCT CASE WHEN completed AND principal != ?2 THEN principal END), \
         MAX(completed AND principal = ?2)";
    const ADD_DOWNLOADERS: &str = "downloaders = downloaders + excluded.downloaders, \
         other = MAX(other, excluded.other), first_day = MIN(first_day, excluded.first_day), \
         last_day = MAX(last_day, excluded.last_day)";
    conn.execute(
        &format!(
            "INSERT INTO old_downloads (series_key, volume_key, downloaders, other, \
             series_title, downloads, bytes, first_day, last_day) \
             SELECT series_key, volume_key, {DOWNLOADERS}, \
             (SELECT t.series_title FROM volume_downloads t WHERE t.series_key = v.series_key \
             ORDER BY t.day DESC LIMIT 1), SUM(completed), \
             SUM(bytes), MIN(day), MAX(day) FROM volume_downloads v WHERE {OLD} \
             GROUP BY series_key, volume_key \
             ON CONFLICT (series_key, volume_key) DO UPDATE SET {ADD_DOWNLOADERS}, \
             series_title = excluded.series_title, downloads = downloads + excluded.downloads, \
             bytes = bytes + excluded.bytes"
        ),
        params![cut, ANON_OTHER],
    )?;
    for (key, group) in [
        ("series_key", "AND series_key != '' GROUP BY series_key"),
        ("''", "GROUP BY 1"),
    ] {
        conn.execute(
            &format!(
                "INSERT INTO old_downloaders (series_key, downloaders, other, first_day, last_day) \
                 SELECT {key}, {DOWNLOADERS}, MIN(day), MAX(day) FROM volume_downloads \
                 WHERE {OLD} {group} \
                 ON CONFLICT (series_key) DO UPDATE SET {ADD_DOWNLOADERS}"
            ),
            params![cut, ANON_OTHER],
        )?;
    }
    Ok(conn.execute(
        &format!("DELETE FROM volume_downloads WHERE {OLD}"),
        params![cut, ANON_OTHER],
    )? as u64)
}

fn fold_origins(tx: &AnalyticsTx<'_>, cut: i64) -> Result<u64> {
    let conn = tx.conn;
    const ADD: &str = "ON CONFLICT (origin) DO UPDATE SET \
         requests = requests + excluded.requests, \
         first_day = MIN(first_day, excluded.first_day), \
         last_day = MAX(last_day, excluded.last_day)";
    conn.execute(
        &format!(
            "INSERT INTO old_origins (origin, requests, first_day, last_day) \
             SELECT origin, SUM(requests), MIN(day), MAX(day) FROM origins_daily \
             WHERE day < ?1 GROUP BY origin {ADD}"
        ),
        [cut],
    )?;
    Ok(conn.execute("DELETE FROM origins_daily WHERE day < ?1", [cut])? as u64)
}

/// Free space worth rewriting the file for.
const SPARE_BYTES: u64 = 16 << 20;

impl AnalyticsDb {
    /// Give the disk back what a prune freed: SQLite keeps free pages in the file, so a
    /// flood pruned weeks ago would hold its space for good. The file is rewritten when
    /// more than half of it, and [`SPARE_BYTES`], is free: less is filled again by the
    /// next days' rows, and the copy needs no more room than it then frees. One
    /// transaction to every other connection; when it fails the file is as it was.
    /// Returns the pages given back.
    pub fn give_back_space(&self) -> Result<u64> {
        let conn = self.writer.lock();
        let pragma = |name: &str| -> Result<u64> {
            Ok(uint(conn.query_row(
                &format!("PRAGMA {name}"),
                [],
                |r| r.get(0),
            )?))
        };
        let (pages, free) = (pragma("page_count")?, pragma("freelist_count")?);
        if free * 2 <= pages || free * pragma("page_size")? < SPARE_BYTES {
            return Ok(0);
        }
        conn.execute_batch("VACUUM")?;
        Ok(pages.saturating_sub(pragma("page_count")?))
    }
}

#[cfg(test)]
#[path = "retain_tests.rs"]
mod tests;
