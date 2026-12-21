//! Reading (design §6): positions, per-day reading, history cursors, the reader's own
//! progress records and devices. The reading worker (bunko-server `analytics::reading`)
//! parses the per-user files the reader uploads and hands the results to the
//! statements here, one write transaction per file; the admin API reads them back.
//!
//! - A *read* is one `(day, username, volume_uuid)` row of `reading_daily`; *readers*
//!   are distinct users; *minutes* are `dwell_ms / 60000`.
//! - `positions.json` sets `opens` and, while no history covers that row, adds the
//!   page and character deltas between two positions ([`AnalyticsTx::ingest_positions`]).
//! - A history segment's new events (`seq` past the cursor) add dwell, and pages and
//!   characters as the reader's stats engine credits them: a page once per pass of a
//!   volume, to the first view that read it (`reading_pages` keeps what each pass has
//!   credited, across uploads and devices). The first page events for a row replace
//!   what the positions estimated there, since the history is the exact log
//!   ([`AnalyticsTx::ingest_history`]).
//! - `volume-data.json` replaces the user's `volume_progress` rows
//!   ([`AnalyticsTx::replace_volume_progress`]), which the completion funnel reads.
//!
//! `series_key` is the fold of the library series folder (`fold_series_title_key`), or
//! of the reader's own `series_title` for a volume the library does not know; `''` is a
//! volume of no known series (left out of the per-series tables).

use super::{AnalyticsDb, AnalyticsTx, int, uint};
use crate::Database;
use crate::error::Result;
use rusqlite::{OptionalExtension, ToSql, params, params_from_iter};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) const DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS read_positions (
        username TEXT NOT NULL, volume_uuid TEXT NOT NULL, t_ms INTEGER NOT NULL,
        page INTEGER NOT NULL DEFAULT 0, chars INTEGER NOT NULL DEFAULT 0, device TEXT,
        PRIMARY KEY (username, volume_uuid)
    ) WITHOUT ROWID",
    // `sources`: bit 1 positions.json, bit 2 history.
    "CREATE TABLE IF NOT EXISTS reading_daily (
        day INTEGER NOT NULL, username TEXT NOT NULL, volume_uuid TEXT NOT NULL,
        volume_key TEXT, series_key TEXT NOT NULL DEFAULT '', series_title TEXT,
        volume_title TEXT, opens INTEGER NOT NULL DEFAULT 0, pages INTEGER NOT NULL DEFAULT 0,
        chars INTEGER NOT NULL DEFAULT 0, dwell_ms INTEGER NOT NULL DEFAULT 0,
        sources INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (day, username, volume_uuid)
    ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS idx_reading_daily_series ON reading_daily (series_key, day)",
    // A user's rows of one volume, whatever the day: a later volume-data.json names the
    // series of reads the positions could not place.
    "CREATE INDEX IF NOT EXISTS idx_reading_daily_user ON reading_daily (username, volume_uuid)",
    "CREATE TABLE IF NOT EXISTS history_cursor (
        username TEXT NOT NULL, device TEXT NOT NULL, segment TEXT NOT NULL,
        last_seq INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (username, device, segment)
    ) WITHOUT ROWID",
    // The pages each pass of a user's volume has credited (design §6): `pass_t` 0 is
    // the reading before any restart, else the restart's time; `pages` is a bitmap (bit
    // `p % 8` of byte `p / 8` for page `p`), at most `PASS_MAX_PAGES / 8` bytes.
    // `last_ms`: the newest view or restart it saw (the upkeep prunes by it).
    "CREATE TABLE IF NOT EXISTS reading_pages (
        username TEXT NOT NULL, volume_uuid TEXT NOT NULL, pass_t INTEGER NOT NULL,
        pages BLOB NOT NULL DEFAULT x'', last_ms INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (username, volume_uuid, pass_t)
    ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS idx_reading_pages_last ON reading_pages (last_ms)",
    "CREATE TABLE IF NOT EXISTS volume_progress (
        username TEXT NOT NULL, volume_uuid TEXT NOT NULL, series_uuid TEXT,
        series_key TEXT NOT NULL DEFAULT '', series_title TEXT, volume_title TEXT,
        progress INTEGER NOT NULL DEFAULT 0, chars INTEGER NOT NULL DEFAULT 0,
        completed INTEGER NOT NULL DEFAULT 0, completed_at INTEGER,
        time_read_min REAL NOT NULL DEFAULT 0, last_progress_update INTEGER,
        updated_at INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (username, volume_uuid)
    ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS idx_volume_progress_series ON volume_progress (series_key)",
    "CREATE TABLE IF NOT EXISTS devices (
        username TEXT NOT NULL, device_id TEXT NOT NULL, label TEXT,
        first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, source TEXT NOT NULL,
        PRIMARY KEY (username, device_id)
    ) WITHOUT ROWID",
    // The rows an account's uploads added on the UTC day `day` ([`NEW_ROWS_PER_DAY`]).
    "CREATE TABLE IF NOT EXISTS reading_allowance (
        username TEXT PRIMARY KEY, day INTEGER NOT NULL, rows INTEGER NOT NULL
    ) WITHOUT ROWID",
];

/// `reading_daily.sources` bits.
pub const SOURCE_POSITIONS: i64 = 1;
pub const SOURCE_HISTORY: i64 = 2;

/// A position seen for the first time counts as a read only this close to now: the
/// first upload of `positions.json` carries up to 30 days of older positions.
pub const FIRST_SEEN_WINDOW_MS: i64 = 48 * 3600 * 1000;
/// `read_positions` rows the file no longer lists are dropped once this old: the
/// reader keeps 30 days in the file, and an entry seen again after that is older than
/// [`FIRST_SEEN_WINDOW_MS`], so it never counts twice.
pub const POSITIONS_KEEP_MS: i64 = 35 * 86_400_000;
/// One history page view counts for at most this long (a book left open).
pub const DWELL_CAP_MS: i64 = 15 * 60 * 1000;
/// New rows an account's uploads may add per UTC day to the tables kept forever (what it
/// has already is still updated): years of heavy reading, uploaded at once, fit many
/// times over. A segment past it is not counted at all, a position past it is left
/// for later: neither is marked as seen, so the file's next upload counts it.
pub const NEW_ROWS_PER_DAY: u64 = 20_000;
/// Devices kept per account (the reader's ids come from files the account writes).
pub const DEVICES_PER_USER: i64 = 64;
/// A page view faster than this many characters a minute is a skip (the reader's
/// `SKIP_CPM`): its time counts, it credits no page.
pub const SKIP_CPM: f64 = 1500.0;
/// Pages a pass can credit: page numbers `0..PASS_MAX_PAGES` (a 1 KiB bitmap); a view
/// of a page past it credits nothing for that page.
pub const PASS_MAX_PAGES: i64 = 8192;
/// Passes kept per (user, volume): a restart past this forgets the oldest pass (a view
/// older than every pass kept then starts a pass of its own again, its pages credited
/// anew).
pub const PASSES_PER_VOLUME: usize = 16;
/// `reading_pages` rows that saw no view or restart for this long are pruned by the
/// hourly upkeep (a page of so old a pass, read again, counts again).
pub const PASS_KEEP_DAYS: i64 = 400;

/// Is a view of `chars` characters on screen for `dwell_ms` a skip (the reader's
/// `prepareVolume`: faster than [`SKIP_CPM`], or no time at all for some text)? An
/// unknown dwell never is.
pub fn is_skip(chars: f64, dwell_ms: Option<f64>) -> bool {
    match dwell_ms {
        Some(d) if chars > 0.0 => d <= 0.0 || chars / d * 60_000.0 > SKIP_CPM,
        _ => false,
    }
}

const MS_PER_DAY: i64 = 86_400_000;

/// Where a volume's reading is attributed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attribution {
    /// The library archive (`Series/Vol 1.cbz`, on-disk spelling).
    pub volume_key: Option<String>,
    /// `fold_series_title_key` of the series folder; `''` when unknown.
    pub series_key: String,
    pub series_title: Option<String>,
    pub volume_title: Option<String>,
}

/// One `positions.json` entry: `"<volume_uuid>": [t_ms, page, chars, "<device>"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionEntry {
    pub volume_uuid: String,
    pub t_ms: i64,
    pub page: i64,
    pub chars: i64,
    pub device: String,
}

/// What one `positions.json` did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PositionsOutcome {
    /// Entries that counted as reading (a new `t`).
    pub observations: u64,
    /// Entries seen for the first time and stored as a baseline only.
    pub baselines: u64,
    /// Entries with the `t` already stored (other devices' merged copies).
    pub unchanged: u64,
    /// Pages the deltas added (rows with no history only).
    pub pages: u64,
    /// Entries past [`NEW_ROWS_PER_DAY`], left as if not uploaded.
    pub refused: u64,
}

/// What a decoded history event adds (bunko-server's codec maps the reader's kinds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HistoryKind<'a> {
    /// A page view: pages `first_page..first_page + page_chars.len()` on screen, each
    /// with its characters.
    Page {
        first_page: i64,
        page_chars: &'a [f64],
        dwell_ms: Option<i64>,
        /// A skip ([`is_skip`]): its time counts, it credits no page.
        skip: bool,
    },
    /// A manual stat edit.
    Adjust {
        time_delta_ms: i64,
        chars_delta: i64,
    },
    /// A new pass of the volume: its pages can be read again.
    Restart,
    /// forget, position, resolve: nothing to add.
    Other,
}

/// One event of a history segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryEvent<'a> {
    /// The cursor's device: the segment's own device, or `legacy:<volume>` for a
    /// legacy segment (every converting device uploads the same events under it).
    pub cursor_device: &'a str,
    pub seq: i64,
    pub t_ms: i64,
    pub volume_uuid: &'a str,
    pub kind: HistoryKind<'a>,
}

/// What one history segment did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryOutcome {
    /// Events past the cursor.
    pub new_events: u64,
    /// Events at or before the cursor (an upload seen before).
    pub seen_events: u64,
    /// `(day, volume)` rows written.
    pub rows: u64,
    /// Adjust-only days with no read to adjust.
    pub adjust_skipped: u64,
    /// Pages credited (each page once per pass).
    pub pages: u64,
    /// Page views that were skips.
    pub skips: u64,
    /// Past [`NEW_ROWS_PER_DAY`]: nothing of the segment was written.
    pub refused: bool,
}

/// One `volume-data.json` record, as the reader wrote it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProgressRecord {
    pub volume_uuid: String,
    pub series_uuid: Option<String>,
    pub attribution: Attribution,
    /// The page reached.
    pub progress: i64,
    pub chars: i64,
    pub completed: bool,
    /// Epoch seconds.
    pub completed_at: Option<i64>,
    pub time_read_min: f64,
    /// Epoch seconds.
    pub last_progress_update: Option<i64>,
}

/// A device seen in a user's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSeen<'a> {
    pub device_id: &'a str,
    /// A generated label (from `device.json`): it only fills a device that has none
    /// (the user's own name, [`AnalyticsTx::name_device`], wins).
    pub label: Option<&'a str>,
    /// Epoch seconds.
    pub first_seen: i64,
    pub last_seen: i64,
    /// `positions` or `history`.
    pub source: &'a str,
}

fn day_of_ms(t_ms: i64) -> i64 {
    t_ms.div_euclid(MS_PER_DAY)
}

/// What a `reading_daily` row holds before a write.
struct DayRow {
    sources: i64,
    pages: i64,
    chars: i64,
    dwell_ms: i64,
}

/// One `(day, volume)` of a segment's new events.
#[derive(Default)]
struct DayAgg {
    pages: i64,
    chars: i64,
    dwell_ms: i64,
    page_events: bool,
    adjust_dwell_ms: i64,
    adjust_chars: i64,
}

/// One pass of a volume (`reading_pages`): the pages it has credited.
struct Pass {
    t: i64,
    bits: Vec<u8>,
    last_ms: i64,
    dirty: bool,
}

impl Pass {
    fn new(t: i64, last_ms: i64) -> Pass {
        Pass {
            t,
            bits: Vec::new(),
            last_ms,
            dirty: true,
        }
    }

    /// Credit the pages of a view at `t_ms` this pass has not credited yet: how many,
    /// and their characters.
    fn credit(&mut self, first_page: i64, page_chars: &[f64], t_ms: i64) -> (i64, f64) {
        let (mut pages, mut chars) = (0i64, 0f64);
        for (i, c) in page_chars.iter().enumerate() {
            let Some(page) = i64::try_from(i)
                .ok()
                .and_then(|i| first_page.checked_add(i))
            else {
                break;
            };
            if !(0..PASS_MAX_PAGES).contains(&page) {
                continue;
            }
            let (byte, bit) = ((page / 8) as usize, 1u8 << (page % 8));
            if self.bits.len() <= byte {
                self.bits.resize(byte + 1, 0);
            }
            if self.bits[byte] & bit != 0 {
                continue;
            }
            self.bits[byte] |= bit;
            pages += 1;
            if c.is_finite() && *c > 0.0 {
                chars += c;
            }
        }
        if pages > 0 || t_ms > self.last_ms {
            self.dirty = true;
        }
        self.last_ms = self.last_ms.max(t_ms);
        (pages, chars)
    }
}

/// The passes of one (user, volume), oldest first, as stored and as this ingest
/// changed them.
#[derive(Default)]
struct Passes {
    list: Vec<Pass>,
    /// Passes forgotten (past [`PASSES_PER_VOLUME`]): their rows go.
    dropped: Vec<i64>,
    /// How many were stored.
    stored: usize,
}

impl Passes {
    /// The pass a view at `t_ms` belongs to: the latest one started by then (the one
    /// before any restart when none was).
    fn at(&mut self, t_ms: i64) -> &mut Pass {
        let i = match self.list.iter().rposition(|p| p.t <= t_ms) {
            Some(i) => i,
            None => {
                self.list.insert(0, Pass::new(0, t_ms));
                0
            }
        };
        &mut self.list[i]
    }

    /// A restart at `t_ms`: a new pass from then on.
    fn restart(&mut self, t_ms: i64) {
        match self.list.binary_search_by_key(&t_ms, |p| p.t) {
            Ok(i) => {
                let p = &mut self.list[i];
                p.dirty |= t_ms > p.last_ms;
                p.last_ms = p.last_ms.max(t_ms);
            }
            Err(i) => self.list.insert(i, Pass::new(t_ms, t_ms)),
        }
        while self.list.len() > PASSES_PER_VOLUME {
            let old = self.list.remove(0);
            self.dropped.push(old.t);
        }
    }
}

/// The counters of a `reading_daily` write.
struct DayCounts {
    opens: i64,
    pages: i64,
    chars: i64,
    dwell_ms: i64,
    sources: i64,
}

impl AnalyticsTx<'_> {
    /// The stored passes of `username`'s `uuid`.
    fn load_passes(&self, username: &str, uuid: &str) -> Result<Passes> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT pass_t, pages, last_ms FROM reading_pages \
             WHERE username = ?1 AND volume_uuid = ?2 ORDER BY pass_t",
        )?;
        let list = stmt
            .query_map(params![username, uuid], |r| {
                let mut bits: Vec<u8> = r.get(1)?;
                bits.truncate((PASS_MAX_PAGES / 8) as usize);
                Ok(Pass {
                    t: r.get(0)?,
                    bits,
                    last_ms: r.get(2)?,
                    dirty: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Passes {
            stored: list.len(),
            list,
            dropped: Vec::new(),
        })
    }

    /// Write back what an ingest changed in `uuid`'s passes.
    fn store_passes(&self, username: &str, uuid: &str, passes: &Passes) -> Result<()> {
        for t in &passes.dropped {
            self.conn
                .prepare_cached(
                    "DELETE FROM reading_pages \
                     WHERE username = ?1 AND volume_uuid = ?2 AND pass_t = ?3",
                )?
                .execute(params![username, uuid, t])?;
        }
        for p in passes.list.iter().filter(|p| p.dirty) {
            self.conn
                .prepare_cached(
                    "INSERT INTO reading_pages (username, volume_uuid, pass_t, pages, last_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT (username, volume_uuid, pass_t) DO UPDATE SET \
                     pages = excluded.pages, last_ms = MAX(last_ms, excluded.last_ms)",
                )?
                .execute(params![username, uuid, p.t, p.bits, p.last_ms])?;
        }
        Ok(())
    }

    /// The new rows `username` may still add today ([`NEW_ROWS_PER_DAY`]).
    fn allowance(&self, username: &str, now_ms: i64) -> Result<u64> {
        let used: Option<i64> = self
            .conn
            .prepare_cached("SELECT rows FROM reading_allowance WHERE username = ?1 AND day = ?2")?
            .query_row(params![username, day_of_ms(now_ms)], |r| r.get(0))
            .optional()?;
        Ok(NEW_ROWS_PER_DAY.saturating_sub(uint(used.unwrap_or(0))))
    }

    fn use_allowance(&self, username: &str, now_ms: i64, rows: u64) -> Result<()> {
        if rows > 0 {
            self.conn
                .prepare_cached(
                    "INSERT INTO reading_allowance (username, day, rows) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (username) DO UPDATE SET \
                     rows = excluded.rows + CASE WHEN day = excluded.day THEN rows ELSE 0 END, \
                     day = excluded.day",
                )?
                .execute(params![username, day_of_ms(now_ms), int(rows)])?;
        }
        Ok(())
    }

    fn day_row(&self, day: i64, username: &str, uuid: &str) -> Result<Option<DayRow>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT sources, pages, chars, dwell_ms FROM reading_daily \
                 WHERE day = ?1 AND username = ?2 AND volume_uuid = ?3",
            )?
            .query_row(params![day, username, uuid], |r| {
                Ok(DayRow {
                    sources: r.get(0)?,
                    pages: r.get(1)?,
                    chars: r.get(2)?,
                    dwell_ms: r.get(3)?,
                })
            })
            .optional()?)
    }

    /// The attribution of `uuid` for `username`: the library's (`known`), else the
    /// series the user's own `volume-data.json` named, else none.
    fn attribution_of(
        &self,
        username: &str,
        uuid: &str,
        known: &HashMap<String, Attribution>,
    ) -> Result<Attribution> {
        if let Some(a) = known.get(uuid) {
            return Ok(a.clone());
        }
        let own = self
            .conn
            .prepare_cached(
                "SELECT series_key, series_title, volume_title FROM volume_progress \
                 WHERE username = ?1 AND volume_uuid = ?2",
            )?
            .query_row(params![username, uuid], |r| {
                Ok(Attribution {
                    volume_key: None,
                    series_key: r.get(0)?,
                    series_title: r.get(1)?,
                    volume_title: r.get(2)?,
                })
            })
            .optional()?;
        Ok(own.unwrap_or_default())
    }

    /// Write a `reading_daily` row: the counters as given (the caller computed them from
    /// the stored row), `opens` kept at its highest, `sources` OR-ed, the attribution
    /// filled where the row had none.
    fn put_day_row(
        &self,
        (day, username, uuid): (i64, &str, &str),
        a: &Attribution,
        n: &DayCounts,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO reading_daily (day, username, volume_uuid, volume_key, series_key, \
                 series_title, volume_title, opens, pages, chars, dwell_ms, sources) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
                 ON CONFLICT (day, username, volume_uuid) DO UPDATE SET \
                 volume_key = COALESCE(reading_daily.volume_key, excluded.volume_key), \
                 series_title = CASE WHEN reading_daily.series_key = '' \
                   THEN excluded.series_title ELSE reading_daily.series_title END, \
                 series_key = CASE WHEN reading_daily.series_key = '' \
                   THEN excluded.series_key ELSE reading_daily.series_key END, \
                 volume_title = COALESCE(reading_daily.volume_title, excluded.volume_title), \
                 opens = MAX(reading_daily.opens, excluded.opens), \
                 pages = excluded.pages, chars = excluded.chars, dwell_ms = excluded.dwell_ms, \
                 sources = reading_daily.sources | excluded.sources",
            )?
            .execute(params![
                day,
                username,
                uuid,
                a.volume_key,
                a.series_key,
                a.series_title,
                a.volume_title,
                n.opens,
                n.pages,
                n.chars,
                n.dwell_ms,
                n.sources
            ])?;
        Ok(())
    }

    /// Diff one `positions.json` against `read_positions` (design §6): a new `t` is a
    /// read on `day(t)` (`opens` = 1; the page and character deltas while no history
    /// covers that row); a first-seen entry is a baseline, and a read only within
    /// [`FIRST_SEEN_WINDOW_MS`] of `now_ms`; an unchanged `t` is another device's merged
    /// copy. A page-0 position is a reset (un-read, restart), never a read. Rows the
    /// file dropped are forgotten once [`POSITIONS_KEEP_MS`] old. An entry that needs a
    /// new row past the account's [`NEW_ROWS_PER_DAY`] is left as if not uploaded.
    pub fn ingest_positions(
        &self,
        username: &str,
        entries: &[PositionEntry],
        known: &HashMap<String, Attribution>,
        now_ms: i64,
    ) -> Result<PositionsOutcome> {
        let mut stored: HashMap<String, (i64, i64, i64)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT volume_uuid, t_ms, page, chars FROM read_positions WHERE username = ?1",
            )?;
            let rows = stmt.query_map([username], |r| {
                Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
            })?;
            for row in rows {
                let (uuid, v) = row?;
                stored.insert(uuid, v);
            }
        }
        let mut out = PositionsOutcome::default();
        let allowance = self.allowance(username, now_ms)?;
        let mut added = 0u64;
        let mut listed: HashSet<&str> = HashSet::with_capacity(entries.len());
        for e in entries {
            listed.insert(e.volume_uuid.as_str());
            let day = day_of_ms(e.t_ms);
            let known_position = stored.get(&e.volume_uuid);
            let delta = match known_position {
                Some(&(t, page, chars)) => {
                    if e.t_ms <= t {
                        out.unchanged += 1;
                        continue;
                    }
                    Some(((e.page - page).max(0), (e.chars - chars).max(0)))
                }
                None => (now_ms - e.t_ms <= FIRST_SEEN_WINDOW_MS).then_some((0, 0)),
            }
            .filter(|_| e.page > 0);
            let row = match delta {
                Some(_) => self.day_row(day, username, &e.volume_uuid)?,
                None => None,
            };
            let new_rows =
                u64::from(known_position.is_none()) + u64::from(delta.is_some() && row.is_none());
            if added + new_rows > allowance && new_rows > 0 {
                out.refused += 1;
                continue;
            }
            added += new_rows;
            out.baselines += u64::from(known_position.is_none());
            self.conn
                .prepare_cached(
                    "INSERT INTO read_positions (username, volume_uuid, t_ms, page, chars, device) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                     ON CONFLICT (username, volume_uuid) DO UPDATE SET t_ms = excluded.t_ms, \
                     page = excluded.page, chars = excluded.chars, device = excluded.device",
                )?
                .execute(params![
                    username,
                    e.volume_uuid,
                    e.t_ms,
                    e.page,
                    e.chars,
                    e.device
                ])?;
            let Some((pages, chars)) = delta else {
                continue;
            };
            let a = self.attribution_of(username, &e.volume_uuid, known)?;
            let (old_pages, old_chars, old_dwell, history) = row.map_or((0, 0, 0, false), |r| {
                (
                    r.pages,
                    r.chars,
                    r.dwell_ms,
                    r.sources & SOURCE_HISTORY != 0,
                )
            });
            let (add_pages, add_chars) = if history { (0, 0) } else { (pages, chars) };
            self.put_day_row(
                (day, username, &e.volume_uuid),
                &a,
                &DayCounts {
                    opens: 1,
                    pages: old_pages.saturating_add(add_pages),
                    chars: old_chars.saturating_add(add_chars),
                    dwell_ms: old_dwell,
                    sources: SOURCE_POSITIONS,
                },
            )?;
            out.observations += 1;
            out.pages += uint(add_pages);
        }
        self.use_allowance(username, now_ms, added)?;
        let cutoff = now_ms - POSITIONS_KEEP_MS;
        for (uuid, (t, _, _)) in &stored {
            if *t < cutoff && !listed.contains(uuid.as_str()) {
                self.conn
                    .prepare_cached(
                        "DELETE FROM read_positions WHERE username = ?1 AND volume_uuid = ?2",
                    )?
                    .execute(params![username, uuid])?;
            }
        }
        Ok(out)
    }

    /// Add one segment's events past each cursor (`history_cursor` per (user, device,
    /// segment)), per `(day(t), volume)`, as the reader's stats engine counts them: a
    /// view's dwell (at most [`DWELL_CAP_MS`]) always; its pages and their characters
    /// only for the pages the view's pass of the volume has not credited yet, and none
    /// for a skip ([`is_skip`]); a restart starts a new pass. The passes are kept in
    /// `reading_pages`, so a page is credited once whichever upload or device brings its
    /// views, on the day of the view that credited it. A day's first page events
    /// replace what the positions estimated for that row (the history is the exact
    /// log); adjust deltas apply to a row that holds a read (clamped at zero), never
    /// make one. All of it or, past the account's [`NEW_ROWS_PER_DAY`], nothing: the
    /// cursors stay, so the segment's next upload is read from where they are.
    pub fn ingest_history(
        &self,
        username: &str,
        segment: &str,
        events: &[HistoryEvent<'_>],
        known: &HashMap<String, Attribution>,
        now_ms: i64,
    ) -> Result<HistoryOutcome> {
        let mut out = HistoryOutcome::default();
        let mut added = 0u64;
        // device → (stored last_seq, highest seq ingested now)
        let mut cursors: HashMap<&str, (i64, i64)> = HashMap::new();
        let mut fresh: Vec<&HistoryEvent<'_>> = Vec::new();
        for e in events {
            let cursor = match cursors.get_mut(e.cursor_device) {
                Some(c) => c,
                None => {
                    let last: Option<i64> = self
                        .conn
                        .prepare_cached(
                            "SELECT last_seq FROM history_cursor \
                             WHERE username = ?1 AND device = ?2 AND segment = ?3",
                        )?
                        .query_row(params![username, e.cursor_device, segment], |r| r.get(0))
                        .optional()?;
                    added += u64::from(last.is_none());
                    let last = last.unwrap_or(0);
                    cursors.entry(e.cursor_device).or_insert((last, last))
                }
            };
            if e.seq <= cursor.0 {
                out.seen_events += 1;
                continue;
            }
            cursor.1 = cursor.1.max(e.seq);
            out.new_events += 1;
            fresh.push(e);
        }
        // In the reader's order (time, then device, then seq): a restart starts the
        // pass of the views after it, and the first view of a page credits it.
        fresh.sort_by(|a, b| {
            (a.t_ms, a.cursor_device, a.seq).cmp(&(b.t_ms, b.cursor_device, b.seq))
        });
        let mut passes: HashMap<&str, Passes> = HashMap::new();
        let mut days: BTreeMap<(i64, &str), DayAgg> = BTreeMap::new();
        for e in fresh {
            let volume = match passes.entry(e.volume_uuid) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(self.load_passes(username, e.volume_uuid)?)
                }
            };
            match e.kind {
                HistoryKind::Page {
                    first_page,
                    page_chars,
                    dwell_ms,
                    skip,
                } => {
                    let agg = days.entry((day_of_ms(e.t_ms), e.volume_uuid)).or_default();
                    agg.page_events = true;
                    if let Some(d) = dwell_ms.filter(|d| *d >= 0) {
                        agg.dwell_ms = agg.dwell_ms.saturating_add(d.min(DWELL_CAP_MS));
                    }
                    if skip {
                        out.skips += 1;
                        continue;
                    }
                    let (pages, chars) = volume.at(e.t_ms).credit(first_page, page_chars, e.t_ms);
                    agg.pages = agg.pages.saturating_add(pages);
                    agg.chars = agg.chars.saturating_add(chars.round() as i64);
                    out.pages += uint(pages);
                }
                HistoryKind::Adjust {
                    time_delta_ms,
                    chars_delta,
                } => {
                    let agg = days.entry((day_of_ms(e.t_ms), e.volume_uuid)).or_default();
                    agg.adjust_dwell_ms = agg.adjust_dwell_ms.saturating_add(time_delta_ms);
                    agg.adjust_chars = agg.adjust_chars.saturating_add(chars_delta);
                }
                HistoryKind::Restart => volume.restart(e.t_ms),
                HistoryKind::Other => {}
            }
        }
        days.retain(|_, a| a.page_events || a.adjust_dwell_ms != 0 || a.adjust_chars != 0);
        let mut rows = Vec::with_capacity(days.len());
        for ((day, uuid), agg) in &days {
            let row = self.day_row(*day, username, uuid)?;
            added += u64::from(row.is_none() && agg.page_events);
            rows.push(row);
        }
        added += passes
            .values()
            .map(|p| p.list.len().saturating_sub(p.stored) as u64)
            .sum::<u64>();
        if added > 0 && added > self.allowance(username, now_ms)? {
            return Ok(HistoryOutcome {
                refused: true,
                ..HistoryOutcome::default()
            });
        }
        self.use_allowance(username, now_ms, added)?;
        for (uuid, p) in &passes {
            self.store_passes(username, uuid, p)?;
        }
        for (((day, uuid), agg), row) in days.iter().zip(rows) {
            let Some(base) = row.or_else(|| {
                agg.page_events.then_some(DayRow {
                    sources: 0,
                    pages: 0,
                    chars: 0,
                    dwell_ms: 0,
                })
            }) else {
                out.adjust_skipped += 1;
                continue;
            };
            let history = base.sources & SOURCE_HISTORY != 0;
            // Positions-only counts give way to the history's first page events.
            let (pages, chars) = if agg.page_events && !history {
                (0, 0)
            } else {
                (base.pages, base.chars)
            };
            let a = self.attribution_of(username, uuid, known)?;
            self.put_day_row(
                (*day, username, uuid),
                &a,
                &DayCounts {
                    opens: 0,
                    pages: pages.saturating_add(agg.pages),
                    chars: chars
                        .saturating_add(agg.chars)
                        .saturating_add(agg.adjust_chars)
                        .max(0),
                    dwell_ms: base
                        .dwell_ms
                        .saturating_add(agg.dwell_ms)
                        .saturating_add(agg.adjust_dwell_ms)
                        .max(0),
                    sources: if agg.page_events { SOURCE_HISTORY } else { 0 },
                },
            )?;
            out.rows += 1;
        }
        for (device, (last, new)) in &cursors {
            if new > last {
                self.conn
                    .prepare_cached(
                        "INSERT INTO history_cursor (username, device, segment, last_seq) \
                         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (username, device, segment) \
                         DO UPDATE SET last_seq = MAX(last_seq, excluded.last_seq)",
                    )?
                    .execute(params![username, device, segment, new])?;
            }
        }
        Ok(out)
    }

    /// Replace `username`'s `volume_progress` with `records` (records absent from the
    /// file, or tombstoned by the reader, are the caller's to leave out). Reads that
    /// had no series yet take the one a record names. Returns the rows written.
    pub fn replace_volume_progress(
        &self,
        username: &str,
        records: &[ProgressRecord],
        now_s: i64,
    ) -> Result<u64> {
        let existing: HashSet<String> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT volume_uuid FROM volume_progress WHERE username = ?1")?;
            stmt.query_map([username], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut keep: HashSet<&str> = HashSet::with_capacity(records.len());
        let mut written = 0u64;
        for p in records {
            keep.insert(p.volume_uuid.as_str());
            let a = &p.attribution;
            written += self
                .conn
                .prepare_cached(
                    "INSERT INTO volume_progress (username, volume_uuid, series_uuid, series_key, \
                     series_title, volume_title, progress, chars, completed, completed_at, \
                     time_read_min, last_progress_update, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
                     ON CONFLICT (username, volume_uuid) DO UPDATE SET \
                     series_uuid = excluded.series_uuid, series_key = excluded.series_key, \
                     series_title = excluded.series_title, volume_title = excluded.volume_title, \
                     progress = excluded.progress, chars = excluded.chars, \
                     completed = excluded.completed, completed_at = excluded.completed_at, \
                     time_read_min = excluded.time_read_min, \
                     last_progress_update = excluded.last_progress_update, \
                     updated_at = excluded.updated_at \
                     WHERE series_uuid IS NOT excluded.series_uuid \
                     OR series_key IS NOT excluded.series_key \
                     OR series_title IS NOT excluded.series_title \
                     OR volume_title IS NOT excluded.volume_title \
                     OR progress IS NOT excluded.progress OR chars IS NOT excluded.chars \
                     OR completed IS NOT excluded.completed \
                     OR completed_at IS NOT excluded.completed_at \
                     OR time_read_min IS NOT excluded.time_read_min \
                     OR last_progress_update IS NOT excluded.last_progress_update",
                )?
                .execute(params![
                    username,
                    p.volume_uuid,
                    p.series_uuid,
                    a.series_key,
                    a.series_title,
                    a.volume_title,
                    p.progress,
                    p.chars,
                    p.completed,
                    p.completed_at,
                    p.time_read_min,
                    p.last_progress_update,
                    now_s
                ])? as u64;
            if !a.series_key.is_empty() {
                self.conn
                    .prepare_cached(
                        "UPDATE reading_daily SET series_key = ?3, series_title = ?4, \
                         volume_key = COALESCE(volume_key, ?5), \
                         volume_title = COALESCE(volume_title, ?6) \
                         WHERE username = ?1 AND volume_uuid = ?2 AND series_key = ''",
                    )?
                    .execute(params![
                        username,
                        p.volume_uuid,
                        a.series_key,
                        a.series_title,
                        a.volume_key,
                        a.volume_title
                    ])?;
            }
        }
        for uuid in &existing {
            if !keep.contains(uuid.as_str()) {
                self.conn
                    .prepare_cached(
                        "DELETE FROM volume_progress WHERE username = ?1 AND volume_uuid = ?2",
                    )?
                    .execute(params![username, uuid])?;
                written += 1;
            }
        }
        Ok(written)
    }

    /// The user's `volume-data.json` is gone: so is their progress.
    pub fn clear_volume_progress(&self, username: &str) -> Result<u64> {
        Ok(self
            .conn
            .prepare_cached("DELETE FROM volume_progress WHERE username = ?1")?
            .execute([username])? as u64)
    }

    /// Widen a device's `[first_seen, last_seen]` and fill its label if it has none. A
    /// user past [`DEVICES_PER_USER`] gets no new devices; `false` when this one was
    /// left out.
    pub fn see_device(&self, username: &str, d: &DeviceSeen<'_>) -> Result<bool> {
        let known: bool = self
            .conn
            .prepare_cached("SELECT 1 FROM devices WHERE username = ?1 AND device_id = ?2")?
            .query_row(params![username, d.device_id], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if !known {
            let n: i64 = self
                .conn
                .prepare_cached("SELECT COUNT(*) FROM devices WHERE username = ?1")?
                .query_row([username], |r| r.get(0))?;
            if n >= DEVICES_PER_USER {
                return Ok(false);
            }
        }
        self.conn
            .prepare_cached(
                "INSERT INTO devices (username, device_id, label, first_seen, last_seen, source) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (username, device_id) DO UPDATE SET \
                 label = COALESCE(devices.label, excluded.label), \
                 first_seen = MIN(devices.first_seen, excluded.first_seen), \
                 last_seen = MAX(devices.last_seen, excluded.last_seen)",
            )?
            .execute(params![
                username,
                d.device_id,
                d.label,
                d.first_seen,
                d.last_seen,
                d.source
            ])?;
        Ok(true)
    }

    /// The user's own name for a device they have (`volume-data.json`'s
    /// `tracking.devices`): it replaces the generated label. A device not seen yet is
    /// left alone (nothing says when it was).
    pub fn name_device(&self, username: &str, device_id: &str, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "UPDATE devices SET label = ?3 WHERE username = ?1 AND device_id = ?2 \
                 AND label IS NOT ?3",
            )?
            .execute(params![username, device_id, name])?
            > 0)
    }
}

/// Reading per day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadingDay {
    pub day: i64,
    pub readers: u64,
    pub reads: u64,
    pub opens: u64,
    pub pages: u64,
    pub chars: u64,
    pub dwell_ms: u64,
}

/// One reader over a span of days.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReaderTotals {
    pub username: String,
    pub reads: u64,
    pub days: u64,
    pub volumes: u64,
    pub pages: u64,
    pub chars: u64,
    pub dwell_ms: u64,
}

/// One volume over a span of days.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeReading {
    pub volume_uuid: String,
    pub volume_key: Option<String>,
    pub volume_title: Option<String>,
    pub series_key: String,
    pub series_title: Option<String>,
    pub readers: u64,
    pub reads: u64,
    pub pages: u64,
    pub dwell_ms: u64,
}

/// An account's traffic over a span of days (`principal_daily`, `u:` rows).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountTraffic {
    pub username: String,
    pub requests: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub days_active: u64,
    /// Epoch seconds (`principal_seen`).
    pub last_seen: Option<i64>,
}

/// A device row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceRow {
    pub device_id: String,
    pub label: Option<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub source: String,
}

/// One `volume_progress` row, as the funnel reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProgressRow {
    pub username: String,
    pub volume_uuid: String,
    pub series_key: String,
    pub series_title: Option<String>,
    pub volume_title: Option<String>,
    pub progress: i64,
    pub completed: bool,
}

/// An account's `volume_progress` counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressCounts {
    pub started: u64,
    pub completed: u64,
}

impl AnalyticsDb {
    /// Reading per day of `from..=to` (days with any).
    pub fn reading_days(&self, from_day: i64, to_day: i64) -> Result<Vec<ReadingDay>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT day, COUNT(DISTINCT username), COUNT(*), SUM(opens), SUM(pages), \
                 SUM(chars), SUM(dwell_ms) FROM reading_daily WHERE day >= ?1 AND day <= ?2 \
                 GROUP BY day ORDER BY day",
            )?;
            let rows = stmt
                .query_map(params![from_day, to_day], |r| {
                    Ok(ReadingDay {
                        day: r.get(0)?,
                        readers: uint(r.get(1)?),
                        reads: uint(r.get(2)?),
                        opens: uint(r.get(3)?),
                        pages: uint(r.get(4)?),
                        chars: uint(r.get(5)?),
                        dwell_ms: uint(r.get(6)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Readers of `from..=to`, most time first (then pages), at most `limit`.
    pub fn top_readers(
        &self,
        from_day: i64,
        to_day: i64,
        limit: usize,
    ) -> Result<Vec<ReaderTotals>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT username, COUNT(*), COUNT(DISTINCT day), COUNT(DISTINCT volume_uuid), \
                 SUM(pages) AS p, SUM(chars), SUM(dwell_ms) AS d FROM reading_daily \
                 WHERE day >= ?1 AND day <= ?2 GROUP BY username \
                 ORDER BY d DESC, p DESC, username ASC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![from_day, to_day, int(limit as u64)], |r| {
                    Ok(ReaderTotals {
                        username: r.get(0)?,
                        reads: uint(r.get(1)?),
                        days: uint(r.get(2)?),
                        volumes: uint(r.get(3)?),
                        pages: uint(r.get(4)?),
                        chars: uint(r.get(5)?),
                        dwell_ms: uint(r.get(6)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Volumes read in `from..=to`, most readers first (then time), at most `limit`.
    pub fn top_volumes(
        &self,
        from_day: i64,
        to_day: i64,
        limit: usize,
    ) -> Result<Vec<VolumeReading>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT volume_uuid, MAX(volume_key), MAX(volume_title), MAX(series_key), \
                 MAX(series_title), COUNT(DISTINCT username) AS r, COUNT(*), SUM(pages), \
                 SUM(dwell_ms) AS d FROM reading_daily WHERE day >= ?1 AND day <= ?2 \
                 GROUP BY volume_uuid ORDER BY r DESC, d DESC, volume_uuid ASC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![from_day, to_day, int(limit as u64)], |r| {
                    Ok(VolumeReading {
                        volume_uuid: r.get(0)?,
                        volume_key: r.get(1)?,
                        volume_title: r.get(2)?,
                        series_key: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        series_title: r.get(4)?,
                        readers: uint(r.get(5)?),
                        reads: uint(r.get(6)?),
                        pages: uint(r.get(7)?),
                        dwell_ms: uint(r.get(8)?),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Reads of `from..=to` by where they came from: `(positions only, with history)`.
    pub fn reading_sources(&self, from_day: i64, to_day: i64) -> Result<(u64, u64)> {
        self.read(|c| {
            Ok(c.prepare_cached(
                "SELECT COALESCE(SUM(CASE WHEN sources & 2 = 0 AND sources & 1 != 0 THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN sources & 2 != 0 THEN 1 ELSE 0 END), 0) \
                 FROM reading_daily WHERE day >= ?1 AND day <= ?2",
            )?
            .query_row(params![from_day, to_day], |r| {
                Ok((uint(r.get(0)?), uint(r.get(1)?)))
            })?)
        })
    }

    /// Accounts (`u:` principals) active in `from..=to`, most bytes first.
    pub fn account_traffic(
        &self,
        from_day: i64,
        to_day: i64,
        limit: usize,
    ) -> Result<Vec<AccountTraffic>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT d.principal, SUM(d.requests), SUM(d.bytes_out) AS b, SUM(d.bytes_in), \
                 COUNT(DISTINCT d.day), s.last_seen FROM principal_daily d \
                 LEFT JOIN principal_seen s ON s.principal = d.principal \
                 WHERE d.day >= ?1 AND d.day <= ?2 AND d.principal >= 'u:' AND d.principal < 'u;' \
                 GROUP BY d.principal ORDER BY b DESC, d.principal ASC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![from_day, to_day, int(limit as u64)], |r| {
                    let principal: String = r.get(0)?;
                    Ok(AccountTraffic {
                        username: principal.get(2..).unwrap_or_default().to_string(),
                        requests: uint(r.get(1)?),
                        bytes_out: uint(r.get(2)?),
                        bytes_in: uint(r.get(3)?),
                        days_active: uint(r.get(4)?),
                        last_seen: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Distinct accounts active per day of `from..=to` (days with any).
    pub fn accounts_per_day(&self, from_day: i64, to_day: i64) -> Result<Vec<(i64, u64)>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT day, COUNT(DISTINCT principal) FROM principal_daily \
                 WHERE day >= ?1 AND day <= ?2 AND principal >= 'u:' AND principal < 'u;' \
                 GROUP BY day ORDER BY day",
            )?;
            let rows = stmt
                .query_map(params![from_day, to_day], |r| {
                    Ok((r.get(0)?, uint(r.get(1)?)))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Distinct accounts active in `from..=to`.
    pub fn active_accounts(&self, from_day: i64, to_day: i64) -> Result<u64> {
        self.read(|c| {
            Ok(uint(
                c.prepare_cached(
                    "SELECT COUNT(DISTINCT principal) FROM principal_daily \
                     WHERE day >= ?1 AND day <= ?2 AND principal >= 'u:' AND principal < 'u;'",
                )?
                .query_row(params![from_day, to_day], |r| r.get(0))?,
            ))
        })
    }

    /// `(dau, wau, mau)` of distinct accounts (`u:` principals) ending on `today`,
    /// computed in one range scan instead of three.
    pub fn active_accounts_windows(&self, today: i64) -> Result<(u64, u64, u64)> {
        self.read(|c| {
            Ok(c.prepare_cached(
                "SELECT \
                 COUNT(DISTINCT CASE WHEN day = ?1 THEN principal END), \
                 COUNT(DISTINCT CASE WHEN day >= ?2 THEN principal END), \
                 COUNT(DISTINCT principal) \
                 FROM principal_daily \
                 WHERE day >= ?3 AND day <= ?1 AND principal >= 'u:' AND principal < 'u;'",
            )?
            .query_row(params![today, today - 6, today - 29], |r| {
                Ok((uint(r.get(0)?), uint(r.get(1)?), uint(r.get(2)?)))
            })?)
        })
    }

    /// A user's devices, most recently seen first.
    pub fn devices_of(&self, username: &str) -> Result<Vec<DeviceRow>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT device_id, label, first_seen, last_seen, source FROM devices \
                 WHERE username = ?1 ORDER BY last_seen DESC, device_id ASC",
            )?;
            let rows = stmt
                .query_map([username], |r| {
                    Ok(DeviceRow {
                        device_id: r.get(0)?,
                        label: r.get(1)?,
                        first_seen: r.get(2)?,
                        last_seen: r.get(3)?,
                        source: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Batched [`AnalyticsDb::devices_of`] for many usernames at once. A username named
    /// twice is looked up once.
    pub fn devices_of_batch(&self, usernames: &[&str]) -> Result<HashMap<String, Vec<DeviceRow>>> {
        let mut out: HashMap<String, Vec<DeviceRow>> = HashMap::new();
        if usernames.is_empty() {
            return Ok(out);
        }
        let usernames = crate::analytics::distinct(usernames.iter().copied());
        self.read(|c| {
            for chunk in usernames.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT username, device_id, label, first_seen, last_seen, source \
                     FROM devices WHERE username IN ({placeholders}) \
                     ORDER BY username ASC, last_seen DESC, device_id ASC"
                );
                let mut stmt = c.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                while let Some(r) = rows.next()? {
                    let username: String = r.get(0)?;
                    out.entry(username).or_default().push(DeviceRow {
                        device_id: r.get(1)?,
                        label: r.get(2)?,
                        first_seen: r.get(3)?,
                        last_seen: r.get(4)?,
                        source: r.get(5)?,
                    });
                }
            }
            Ok(out)
        })
    }

    /// The client apps `principal` used in `from..=to` (`client_principals`, kept for
    /// the IP retention only), most days first.
    pub fn apps_of(&self, principal: &str, from_day: i64, to_day: i64) -> Result<Vec<String>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT app, COUNT(*) AS n FROM client_principals \
                 WHERE principal = ?1 AND day >= ?2 AND day <= ?3 \
                 GROUP BY app ORDER BY n DESC, app ASC",
            )?;
            let rows = stmt
                .query_map(params![principal, from_day, to_day], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(rows)
        })
    }

    /// Batched [`AnalyticsDb::apps_of`] for many principals at once. A principal named
    /// twice is looked up once.
    pub fn apps_of_batch(
        &self,
        principals: &[String],
        from_day: i64,
        to_day: i64,
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        if principals.is_empty() {
            return Ok(out);
        }
        let principals = crate::analytics::distinct(principals.iter().map(String::as_str));
        self.read(|c| {
            for chunk in principals.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT principal, app, COUNT(*) AS n FROM client_principals \
                     WHERE day >= ? AND day <= ? AND principal IN ({placeholders}) \
                     GROUP BY principal, app ORDER BY principal ASC, n DESC, app ASC"
                );
                let mut bound: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 2);
                bound.push(&from_day);
                bound.push(&to_day);
                for p in chunk {
                    bound.push(p);
                }
                let mut stmt = c.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(bound))?;
                while let Some(r) = rows.next()? {
                    let principal: String = r.get(0)?;
                    let app: String = r.get(1)?;
                    out.entry(principal).or_default().push(app);
                }
            }
            Ok(out)
        })
    }

    /// A user's volumes started (progress or completed) and completed.
    pub fn progress_counts(&self, username: &str) -> Result<ProgressCounts> {
        self.read(|c| {
            Ok(c.prepare_cached(
                "SELECT COALESCE(SUM(progress > 0 OR completed != 0), 0), \
                 COALESCE(SUM(completed != 0), 0) FROM volume_progress WHERE username = ?1",
            )?
            .query_row([username], |r| {
                Ok(ProgressCounts {
                    started: uint(r.get(0)?),
                    completed: uint(r.get(1)?),
                })
            })?)
        })
    }

    /// Batched [`AnalyticsDb::progress_counts`] for many usernames at once.
    pub fn progress_counts_batch(
        &self,
        usernames: &[&str],
    ) -> Result<HashMap<String, ProgressCounts>> {
        let mut out: HashMap<String, ProgressCounts> = HashMap::new();
        if usernames.is_empty() {
            return Ok(out);
        }
        self.read(|c| {
            for chunk in usernames.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT username, COALESCE(SUM(progress > 0 OR completed != 0), 0), \
                     COALESCE(SUM(completed != 0), 0) FROM volume_progress \
                     WHERE username IN ({placeholders}) GROUP BY username"
                );
                let mut stmt = c.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                while let Some(r) = rows.next()? {
                    out.insert(
                        r.get(0)?,
                        ProgressCounts {
                            started: uint(r.get(1)?),
                            completed: uint(r.get(2)?),
                        },
                    );
                }
            }
            Ok(out)
        })
    }

    /// `volume_progress` rows of one series (`None`: every row, of no known series too).
    pub fn progress_rows(&self, series_key: Option<&str>) -> Result<Vec<ProgressRow>> {
        self.read(|c| {
            let map = |r: &rusqlite::Row<'_>| {
                Ok(ProgressRow {
                    username: r.get(0)?,
                    volume_uuid: r.get(1)?,
                    series_key: r.get(2)?,
                    series_title: r.get(3)?,
                    volume_title: r.get(4)?,
                    progress: r.get(5)?,
                    completed: r.get::<_, i64>(6)? != 0,
                })
            };
            let rows = match series_key {
                Some(key) => c
                    .prepare_cached(
                        "SELECT username, volume_uuid, series_key, series_title, volume_title, \
                         progress, completed FROM volume_progress WHERE series_key = ?1",
                    )?
                    .query_map([key], map)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => c
                    .prepare_cached(
                        "SELECT username, volume_uuid, series_key, series_title, volume_title, \
                         progress, completed FROM volume_progress",
                    )?
                    .query_map([], map)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            Ok(rows)
        })
    }

    /// Distinct downloaders per volume of one series, all time (`volume_downloads`,
    /// completed downloads).
    pub fn downloaders_by_volume(&self, series_key: &str) -> Result<Vec<(String, u64)>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT volume_key, COUNT(DISTINCT who) + SUM(old) FROM (\
                 SELECT volume_key, principal AS who, 0 AS old FROM volume_downloads \
                 WHERE series_key = ?1 AND completed \
                 UNION ALL SELECT volume_key, CASE WHEN other THEN 'a:other' END, downloaders \
                 FROM old_downloads WHERE series_key = ?1 AND downloads > 0) GROUP BY volume_key",
            )?;
            let rows = stmt
                .query_map([series_key], |r| Ok((r.get(0)?, uint(r.get(1)?))))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Distinct downloaders per series, all time (completed downloads):
    /// `(series_key, title, downloaders)`.
    pub fn downloaders_by_series(&self) -> Result<Vec<(String, String, u64)>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT v.series_key, MAX(v.series_title), COUNT(DISTINCT v.who) \
                 + COALESCE((SELECT downloaders FROM old_downloaders o \
                 WHERE o.series_key = v.series_key), 0) FROM (\
                 SELECT series_key, series_title, principal AS who FROM volume_downloads \
                 WHERE series_key != '' AND completed \
                 UNION ALL SELECT series_key, series_title, CASE WHEN other THEN 'a:other' END \
                 FROM old_downloads WHERE series_key != '' AND downloads > 0) v \
                 GROUP BY v.series_key",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, uint(r.get(2)?))))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The most recent spelling seen for a series key (downloads, reading, progress).
    pub fn series_title_of(&self, series_key: &str) -> Result<Option<String>> {
        self.read(|c| {
            for sql in [
                "SELECT series_title FROM volume_downloads WHERE series_key = ?1 \
                 AND series_title IS NOT NULL ORDER BY day DESC LIMIT 1",
                "SELECT series_title FROM old_downloads WHERE series_key = ?1 \
                 ORDER BY last_day DESC LIMIT 1",
                "SELECT series_title FROM reading_daily WHERE series_key = ?1 \
                 AND series_title IS NOT NULL ORDER BY day DESC LIMIT 1",
                "SELECT series_title FROM volume_progress WHERE series_key = ?1 \
                 AND series_title IS NOT NULL LIMIT 1",
            ] {
                let title: Option<String> = c
                    .prepare_cached(sql)?
                    .query_row([series_key], |r| r.get(0))
                    .optional()?;
                if title.is_some() {
                    return Ok(title);
                }
            }
            Ok(None)
        })
    }
}

/// The main database's side of the uuid → library volume lookup (design §6).
impl Database {
    /// Every library archive's reader volume id, `(volume_key, volume_uuid)`, at most
    /// `limit`: the primary sidecars' ids (`volume_identities`), then the ids the
    /// compiled series entries publish (`series_entry_cache`; a volume without a sidecar
    /// has the reader's deterministic id there).
    pub fn analytics_volume_uuids(&self, limit: usize) -> Result<Vec<(String, String)>> {
        let limit = int(limit as u64);
        self.read(|c| {
            let mut out: Vec<(String, String)> = c
                .prepare_cached(
                    "SELECT volume_key, volume_uuid FROM volume_identities \
                     ORDER BY volume_key LIMIT ?1",
                )?
                .query_map([limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let room = (limit - out.len() as i64).max(0);
            let compiled = c
                .prepare_cached(
                    "SELECT e.volume_key, json_extract(e.entry_json, '$.volume_uuid') \
                     FROM series_entry_cache e WHERE json_valid(e.entry_json) \
                     AND json_type(e.entry_json, '$.volume_uuid') = 'text' \
                     AND NOT EXISTS (SELECT 1 FROM volume_identities i \
                       WHERE i.volume_key = e.volume_key) \
                     ORDER BY e.volume_key LIMIT ?1",
                )?
                .query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            out.extend(compiled);
            Ok(out)
        })
    }

    /// The archive whose primary sidecar names `volume_uuid` (the first by key when
    /// copies share it).
    pub fn analytics_volume_key_of_uuid(&self, volume_uuid: &str) -> Result<Option<String>> {
        self.read(|c| {
            Ok(c.prepare_cached(
                "SELECT volume_key FROM volume_identities WHERE volume_uuid = ?1 \
                 ORDER BY volume_key LIMIT 1",
            )?
            .query_row([volume_uuid], |r| r.get(0))
            .optional()?)
        })
    }

    /// `(volume_key, page_count)` of every compiled entry of the series folders whose
    /// catalog key (`series_entry_cache.series_key`) is one of `series_keys`, whatever
    /// the archives' spelling: the caller matches them to its volumes by their fold.
    pub fn analytics_page_counts_of_series(
        &self,
        series_keys: &[String],
    ) -> Result<Vec<(String, i64)>> {
        self.read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT volume_key, json_extract(entry_json, '$.page_count') \
                 FROM series_entry_cache WHERE series_key = ?1 AND json_valid(entry_json) \
                 AND json_type(entry_json, '$.page_count') = 'integer' ORDER BY volume_key",
            )?;
            let mut out = Vec::new();
            for k in series_keys {
                let rows = stmt.query_map([k], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
    }

    /// Page counts of the compiled entries of `volume_keys` (`None`: every entry).
    pub fn analytics_page_counts(
        &self,
        volume_keys: Option<&[String]>,
    ) -> Result<HashMap<String, i64>> {
        self.read(|c| {
            let mut out = HashMap::new();
            match volume_keys {
                Some(keys) => {
                    for chunk in keys.chunks(200) {
                        let placeholders = vec!["?"; chunk.len()].join(",");
                        let sql = format!(
                            "SELECT volume_key, json_extract(entry_json, '$.page_count') \
                             FROM series_entry_cache WHERE volume_key IN ({placeholders}) \
                             AND json_valid(entry_json) \
                             AND json_type(entry_json, '$.page_count') = 'integer'"
                        );
                        let mut stmt = c.prepare(&sql)?;
                        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
                        while let Some(r) = rows.next()? {
                            out.insert(r.get(0)?, r.get(1)?);
                        }
                    }
                }
                None => {
                    let mut stmt = c.prepare_cached(
                        "SELECT volume_key, json_extract(entry_json, '$.page_count') \
                         FROM series_entry_cache WHERE json_valid(entry_json) \
                         AND json_type(entry_json, '$.page_count') = 'integer'",
                    )?;
                    let rows =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
                    for row in rows {
                        let (k, n) = row?;
                        out.insert(k, n);
                    }
                }
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::testutil::temp_db;
    use crate::analytics::traffic::PrincipalCounts;

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = MS_PER_DAY;

    fn pos(uuid: &str, t: i64, page: i64, chars: i64, device: &str) -> PositionEntry {
        PositionEntry {
            volume_uuid: uuid.into(),
            t_ms: t,
            page,
            chars,
            device: device.into(),
        }
    }

    fn known(uuid: &str, series: &str) -> HashMap<String, Attribution> {
        HashMap::from([(
            uuid.to_string(),
            Attribution {
                volume_key: Some(format!("{series}/v1.cbz")),
                series_key: crate::fold_series_title_key(series),
                series_title: Some(series.to_string()),
                volume_title: Some("v1".into()),
            },
        )])
    }

    /// `(day, user, uuid, opens, pages, chars, dwell, sources, series_key)`.
    type Row = (i64, String, String, i64, i64, i64, i64, i64, String);

    fn rows(db: &AnalyticsDb) -> Vec<Row> {
        db.read(|c| {
            let mut s = c.prepare(
                "SELECT day, username, volume_uuid, opens, pages, chars, dwell_ms, sources, \
                 series_key FROM reading_daily ORDER BY day, username, volume_uuid",
            )?;
            let r = s
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(r)
        })
        .unwrap()
    }

    #[test]
    fn positions_count_new_times_and_recent_first_sightings_only() {
        let (_d, db) = temp_db();
        let k = known("u1", "Kingdom");
        // First upload: one recent entry (a read), one 10 days old (a baseline only).
        let first = [
            pos("u1", NOW - 3_600_000, 10, 1000, "dev-a"),
            pos("u2", NOW - 10 * DAY, 50, 9000, "dev-b"),
        ];
        let o = db
            .write(|tx| tx.ingest_positions("alice", &first, &k, NOW))
            .unwrap();
        assert_eq!((o.observations, o.baselines, o.pages), (1, 2, 0));
        let r = rows(&db);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].3, r[0].4, r[0].7), (1, 0, SOURCE_POSITIONS));
        assert_eq!(r[0].8, "kingdom");
        // The same file again (another device's PUT of the merged copy): nothing new.
        let o = db
            .write(|tx| tx.ingest_positions("alice", &first, &k, NOW))
            .unwrap();
        assert_eq!((o.observations, o.unchanged), (0, 2));
        // A new t on u1: page and character deltas; opens stays 1 on the same day.
        let next = [
            pos("u1", NOW - 1_800_000, 25, 2500, "dev-a"),
            pos("u2", NOW - 10 * DAY, 50, 9000, "dev-b"),
        ];
        let o = db
            .write(|tx| tx.ingest_positions("alice", &next, &k, NOW))
            .unwrap();
        assert_eq!((o.observations, o.pages), (1, 15));
        let r = rows(&db);
        assert_eq!((r[0].3, r[0].4, r[0].5), (1, 15, 1500));
        // Going back counts no pages (but is a read); page 0 is a reset, never a read.
        let back = [
            pos("u1", NOW - 60_000, 5, 100, "dev-a"),
            pos("u3", NOW, 0, 0, "dev-a"),
        ];
        let o = db
            .write(|tx| tx.ingest_positions("alice", &back, &k, NOW))
            .unwrap();
        assert_eq!((o.observations, o.pages), (1, 0));
        assert_eq!(rows(&db).len(), 1);
        // Rows the file dropped go once old: u2 (40 days by then), not u1 and u3 (30).
        let later = NOW + 30 * DAY;
        db.write(|tx| tx.ingest_positions("alice", &[], &k, later))
            .unwrap();
        let left: i64 = db
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM read_positions", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 2);
        db.write(|tx| tx.ingest_positions("alice", &[], &k, NOW + 40 * DAY))
            .unwrap();
        let left: i64 = db
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM read_positions", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 0);
    }

    fn page(
        seq: i64,
        t: i64,
        first_page: i64,
        page_chars: &'static [f64],
        dwell: Option<i64>,
    ) -> HistoryEvent<'static> {
        HistoryEvent {
            cursor_device: "dev-a",
            seq,
            t_ms: t,
            volume_uuid: "u1",
            kind: HistoryKind::Page {
                first_page,
                page_chars,
                dwell_ms: dwell,
                skip: false,
            },
        }
    }

    fn on(device: &'static str, mut e: HistoryEvent<'static>) -> HistoryEvent<'static> {
        e.cursor_device = device;
        e
    }

    fn skip(mut e: HistoryEvent<'static>) -> HistoryEvent<'static> {
        if let HistoryKind::Page { skip, .. } = &mut e.kind {
            *skip = true;
        }
        e
    }

    fn restart(seq: i64, t: i64) -> HistoryEvent<'static> {
        HistoryEvent {
            cursor_device: "dev-a",
            seq,
            t_ms: t,
            volume_uuid: "u1",
            kind: HistoryKind::Restart,
        }
    }

    fn adjust(
        seq: i64,
        t: i64,
        uuid: &'static str,
        dwell: i64,
        chars: i64,
    ) -> HistoryEvent<'static> {
        HistoryEvent {
            cursor_device: "dev-a",
            seq,
            t_ms: t,
            volume_uuid: uuid,
            kind: HistoryKind::Adjust {
                time_delta_ms: dwell,
                chars_delta: chars,
            },
        }
    }

    #[test]
    fn history_counts_new_seqs_once_and_replaces_position_estimates() {
        let (_d, db) = temp_db();
        let k = known("u1", "Kingdom");
        let t = NOW - 3_600_000;
        db.write(|tx| tx.ingest_positions("alice", &[pos("u1", t - 60_000, 3, 0, "d")], &k, NOW))
            .unwrap();
        db.write(|tx| tx.ingest_positions("alice", &[pos("u1", t, 9, 900, "d")], &k, NOW))
            .unwrap();
        assert_eq!(rows(&db)[0].4, 6, "the positions' estimate: 6 pages");
        let events = [
            page(1, t, 3, &[120.0, 0.0], Some(41_000)),
            page(2, t + 41_000, 5, &[88.0], None),
            page(3, t + 60_000, 6, &[50.0], Some(3_600_000)),
            adjust(4, t + 70_000, "u1", -60_000, -10),
            adjust(5, t + 80_000, "u2", 60_000, 0),
        ];
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &events, &k, NOW))
            .unwrap();
        assert_eq!((o.new_events, o.rows, o.adjust_skipped), (5, 1, 1));
        let r = rows(&db);
        assert_eq!(r.len(), 1, "an adjust alone makes no read");
        // 4 pages, 258 - 10 chars, 41 s + the 15 min cap - 60 s.
        assert_eq!(
            (r[0].4, r[0].5, r[0].6),
            (4, 248, 41_000 + DWELL_CAP_MS - 60_000)
        );
        assert_eq!(r[0].7, SOURCE_POSITIONS | SOURCE_HISTORY);
        assert_eq!(r[0].3, 1, "opens kept");
        // The same segment again (the reader re-uploads the month): nothing added.
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &events, &k, NOW))
            .unwrap();
        assert_eq!((o.new_events, o.seen_events), (0, 5));
        assert_eq!(rows(&db)[0].4, 4);
        // Positions after the history: no more page estimates for that row.
        db.write(|tx| {
            tx.ingest_positions("alice", &[pos("u1", t + 100_000, 30, 5000, "d")], &k, NOW)
        })
        .unwrap();
        assert_eq!(rows(&db)[0].4, 4);
        // More events in the same month: only the new ones.
        let more = [
            page(4, t + 200_000, 7, &[10.0, 10.0, 10.0], Some(30_000)),
            page(6, t + 300_000, 7, &[0.0], Some(-1)),
        ];
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &more, &k, NOW))
            .unwrap();
        assert_eq!((o.new_events, o.seen_events), (1, 1));
        assert_eq!(rows(&db)[0].4, 5);
        // Another month's segment has its own cursor.
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-02", &more, &k, NOW))
            .unwrap();
        assert_eq!(o.new_events, 2);
        // Clamped: a big negative adjust never makes totals negative.
        let neg = [adjust(9, t, "u1", -100 * 60_000, -1_000_000)];
        db.write(|tx| tx.ingest_history("alice", "2027-01", &neg, &k, NOW))
            .unwrap();
        let r = rows(&db);
        assert_eq!((r[0].5, r[0].6), (0, 0));
    }

    /// `(day, pages, chars, dwell_ms)` of every read.
    fn days(db: &AnalyticsDb) -> Vec<(i64, i64, i64, i64)> {
        rows(db).iter().map(|r| (r.0, r.4, r.5, r.6)).collect()
    }

    fn pass_rows(db: &AnalyticsDb) -> i64 {
        db.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM reading_pages", [], |r| r.get(0))?))
            .unwrap()
    }

    /// What one account's uploads add in a day stops at the allowance, whatever they
    /// hold; what is refused is not marked as seen, and what is there still counts on.
    #[test]
    fn an_accounts_uploads_add_a_bounded_number_of_rows_a_day() {
        let (_d, db) = temp_db();
        let none = HashMap::new();
        let total = || -> i64 {
            [
                "reading_daily",
                "reading_pages",
                "history_cursor",
                "read_positions",
            ]
            .iter()
            .map(|t| {
                db.read(
                    |c| Ok(c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))?),
                )
                .unwrap_or(0i64)
            })
            .sum()
        };
        let views = |user: &str, seg: &str, from: i64, n: i64, now: i64| {
            let ids: Vec<String> = (from..from + n).map(|i| format!("vol-{i}")).collect();
            let events: Vec<HistoryEvent<'_>> = ids
                .iter()
                .enumerate()
                .map(|(i, id)| HistoryEvent {
                    volume_uuid: id,
                    ..page(from + i as i64 + 1, NOW - 1000, 0, &[5.0], Some(5_000))
                })
                .collect();
            db.write(|tx| tx.ingest_history(user, seg, &events, &none, now))
                .unwrap()
        };
        // A heavy reader's years, a segment a month, all on one day.
        for month in 0..60 {
            let o = views("alice", &format!("m{month}"), month * 100, 100, NOW);
            assert!(!o.refused, "month {month}");
        }
        let own = total();
        assert_eq!(own, 60 * 201);
        // A flood: each segment as big as the reader's codec takes.
        for i in 0..3 {
            let o = views("mallory", &format!("s{i}"), i * 50_000, 50_000, NOW);
            assert!(o.refused);
        }
        assert_eq!(total(), own, "none of it, and no cursor");
        for i in 0..30 {
            views("mallory", &format!("t{i}"), i * 1_000, 1_000, NOW);
        }
        assert!(total() - own <= NEW_ROWS_PER_DAY as i64);
        assert!(total() - own > NEW_ROWS_PER_DAY as i64 - 2_001);
        let full = total();
        let flood: Vec<PositionEntry> = (0..100_000)
            .map(|i| pos(&format!("p-{i}"), NOW, 3, 0, "d"))
            .collect();
        let o = db
            .write(|tx| tx.ingest_positions("mallory", &flood, &none, NOW))
            .unwrap();
        assert!(o.refused > 97_000, "{o:?}");
        assert!(total() - own <= NEW_ROWS_PER_DAY as i64);
        // Rows that are there still count, for that account and any other.
        let o = views("mallory", "t0", 0, 1_000, NOW);
        assert_eq!((o.refused, o.seen_events), (false, 1_000));
        let more = HistoryEvent {
            volume_uuid: "vol-0",
            ..page(2_000, NOW, 7, &[5.0], Some(5_000))
        };
        let o = db
            .write(|tx| tx.ingest_history("mallory", "t0", &[more], &none, NOW))
            .unwrap();
        assert_eq!((o.refused, o.pages), (false, 1));
        assert!(!views("bob", "m1", 0, 100, NOW).refused);
        // The next day the same upload is read from where it was left.
        assert!(total() >= full);
        let o = views("mallory", "t29", 29_000, 1_000, NOW + DAY);
        assert_eq!((o.refused, o.new_events, o.pages), (false, 1_000, 1_000));
        let o = db
            .write(|tx| tx.ingest_positions("mallory", &flood[..5_000], &none, NOW + DAY))
            .unwrap();
        assert_eq!(o.refused, 0);
    }

    #[test]
    fn a_page_is_credited_once_per_pass_across_uploads_and_devices() {
        let (_d, db) = temp_db();
        let k = known("u1", "Kingdom");
        let day = (NOW - 3 * 3_600_000) / DAY;
        let t = day * DAY + 3_600_000;
        // Two-page spreads turned a page at a time, then a step back: pages 1-4 once.
        let first = [
            page(1, t, 1, &[8.0], Some(5_000)),
            page(2, t + 5_000, 2, &[8.0, 8.0], Some(5_000)),
            page(3, t + 10_000, 3, &[8.0, 8.0], Some(5_000)),
            page(4, t + 15_000, 2, &[8.0], Some(5_000)),
            // Flicked through (a skip): its time counts, pages 5 and 6 are not read.
            skip(page(5, t + 20_000, 5, &[500.0, 500.0], Some(1_000))),
        ];
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &first, &k, NOW))
            .unwrap();
        assert_eq!((o.pages, o.skips), (4, 1));
        assert_eq!(days(&db), [(day, 4, 32, 21_000)]);
        // Another device of the same user, its own upload: page 4 again (credited
        // already), page 5 now read.
        let other = [
            on("dev-b", page(1, t + 30_000, 4, &[8.0, 9.0], Some(5_000))),
            on("dev-b", page(2, t + 35_000, 3, &[8.0], Some(5_000))),
        ];
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &other, &k, NOW))
            .unwrap();
        assert_eq!(o.pages, 1);
        assert_eq!(days(&db), [(day, 5, 41, 31_000)]);
        // The next day: the new page is that day's; the old one is credited already.
        let next = [page(6, t + DAY, 5, &[9.0, 7.0], Some(5_000))];
        db.write(|tx| tx.ingest_history("alice", "2027-01", &next, &k, NOW))
            .unwrap();
        assert_eq!(days(&db), [(day, 5, 41, 31_000), (day + 1, 1, 7, 5_000)]);
        // A restart starts a new pass: page 1 counts again after it, not before (a view
        // from before it that arrives later is the old pass's).
        let again = [
            restart(7, t + DAY + 10_000),
            page(8, t + DAY + 20_000, 1, &[8.0], Some(5_000)),
        ];
        db.write(|tx| tx.ingest_history("alice", "2027-01", &again, &k, NOW))
            .unwrap();
        let late = [on(
            "dev-b",
            page(3, t + DAY + 5_000, 1, &[8.0, 8.0], Some(5_000)),
        )];
        db.write(|tx| tx.ingest_history("alice", "2027-01", &late, &k, NOW))
            .unwrap();
        assert_eq!(days(&db), [(day, 5, 41, 31_000), (day + 1, 2, 15, 15_000)]);
        assert_eq!(pass_rows(&db), 2);
        // Page numbers outside the bitmap credit nothing (and grow nothing).
        let odd = [
            page(9, t + DAY + 30_000, PASS_MAX_PAGES, &[5.0], Some(5_000)),
            page(10, t + DAY + 35_000, -3, &[5.0, 5.0], Some(5_000)),
        ];
        let o = db
            .write(|tx| tx.ingest_history("alice", "2027-01", &odd, &k, NOW))
            .unwrap();
        assert_eq!(o.pages, 0);
        let longest: i64 = db
            .read(|c| {
                Ok(
                    c.query_row("SELECT MAX(LENGTH(pages)) FROM reading_pages", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(longest, 1, "pages 1-6 fit in one byte");
        // Restarts past the cap forget the oldest passes.
        let many: Vec<HistoryEvent<'static>> = (0..40)
            .map(|i| restart(100 + i, t + DAY + 60_000 + i))
            .collect();
        db.write(|tx| tx.ingest_history("alice", "2027-01", &many, &k, NOW))
            .unwrap();
        assert_eq!(pass_rows(&db), PASSES_PER_VOLUME as i64);
        // The upkeep lets passes go once nothing touched them for PASS_KEEP_DAYS.
        let now_s = (t + DAY) / 1000;
        db.maintain(now_s + (PASS_KEEP_DAYS - 1) * 86_400, &Default::default())
            .unwrap();
        assert_eq!(pass_rows(&db), PASSES_PER_VOLUME as i64);
        db.maintain(now_s + (PASS_KEEP_DAYS + 1) * 86_400, &Default::default())
            .unwrap();
        assert_eq!(pass_rows(&db), 0);
    }

    #[test]
    fn skips_follow_the_readers_speed_rule() {
        // 1500 characters a minute is the line; no time for some text is a skip; no
        // text, or an unknown dwell, never is.
        assert!(!is_skip(25.0, Some(1_000.0)));
        assert!(is_skip(26.0, Some(1_000.0)));
        assert!(is_skip(10.0, Some(0.0)));
        assert!(!is_skip(0.0, Some(0.0)));
        assert!(!is_skip(500.0, None));
    }

    #[test]
    fn volume_progress_replaces_and_names_unplaced_reads() {
        let (_d, db) = temp_db();
        let none = HashMap::new();
        db.write(|tx| tx.ingest_positions("bob", &[pos("u9", NOW, 4, 0, "d")], &none, NOW))
            .unwrap();
        assert_eq!(rows(&db)[0].8, "", "no series known yet");
        let rec = |uuid: &str, series: &str, progress, completed| ProgressRecord {
            volume_uuid: uuid.into(),
            series_uuid: None,
            attribution: Attribution {
                volume_key: None,
                series_key: crate::fold_series_title_key(series),
                series_title: Some(series.into()),
                volume_title: Some(format!("{series} 1")),
            },
            progress,
            chars: 0,
            completed,
            completed_at: None,
            time_read_min: 0.0,
            last_progress_update: None,
        };
        let n = db
            .write(|tx| {
                tx.replace_volume_progress(
                    "bob",
                    &[
                        rec("u9", "Mushishi", 4, false),
                        rec("u8", "Mushishi", 200, true),
                    ],
                    1,
                )
            })
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(rows(&db)[0].8, "mushishi");
        assert_eq!(
            db.progress_counts("bob").unwrap(),
            ProgressCounts {
                started: 2,
                completed: 1
            }
        );
        // Unchanged rows are not rewritten; a vanished one is deleted.
        let n = db
            .write(|tx| tx.replace_volume_progress("bob", &[rec("u9", "Mushishi", 4, false)], 2))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(db.progress_rows(Some("mushishi")).unwrap().len(), 1);
        assert_eq!(db.progress_rows(None).unwrap().len(), 1);
        assert!(db.progress_rows(Some("kingdom")).unwrap().is_empty());
        assert_eq!(db.write(|tx| tx.clear_volume_progress("bob")).unwrap(), 1);
    }

    #[test]
    fn devices_keep_the_users_names_and_stop_at_the_cap() {
        let (_d, db) = temp_db();
        let seen = |id: &'static str, label: Option<&'static str>, at| DeviceSeen {
            device_id: id,
            label,
            first_seen: at,
            last_seen: at,
            source: "history",
        };
        assert!(
            !db.write(|tx| tx.name_device("u", "d1", "My PC")).unwrap(),
            "not seen yet"
        );
        db.write(|tx| tx.see_device("u", &seen("d1", Some("Desktop · Linux"), 10)))
            .unwrap();
        assert!(db.write(|tx| tx.name_device("u", "d1", "My PC")).unwrap());
        db.write(|tx| tx.see_device("u", &seen("d1", Some("Desktop · Linux"), 5)))
            .unwrap();
        db.write(|tx| tx.see_device("u", &seen("d1", None, 30)))
            .unwrap();
        let d = db.devices_of("u").unwrap();
        assert_eq!(d[0].label.as_deref(), Some("My PC"));
        assert_eq!((d[0].first_seen, d[0].last_seen), (5, 30));
        let ids: Vec<String> = (0..DEVICES_PER_USER + 5).map(|i| format!("x{i}")).collect();
        for id in &ids {
            db.write(|tx| {
                tx.see_device(
                    "u",
                    &DeviceSeen {
                        device_id: id,
                        label: None,
                        first_seen: 1,
                        last_seen: 1,
                        source: "positions",
                    },
                )
            })
            .unwrap();
        }
        assert_eq!(db.devices_of("u").unwrap().len() as i64, DEVICES_PER_USER);
    }

    #[test]
    fn queries_read_back_what_was_written() {
        let (_d, db) = temp_db();
        let k = known("u1", "Kingdom");
        let day = NOW / DAY;
        db.write(|tx| {
            tx.ingest_positions("alice", &[pos("u1", NOW, 5, 0, "d")], &k, NOW)?;
            tx.ingest_positions("bob", &[pos("u1", NOW, 5, 0, "d")], &k, NOW)?;
            let c = |requests, bytes_out, bytes_in| PrincipalCounts {
                requests,
                bytes_out,
                bytes_in,
            };
            tx.add_principal(day, "u:alice", "progress_sync", &c(3, 10, 20))?;
            tx.add_principal(day, "a:0123456789ab", "volume", &c(1, 1, 0))
        })
        .unwrap();
        let days = db.reading_days(day, day).unwrap();
        assert_eq!((days[0].readers, days[0].reads, days[0].opens), (2, 2, 2));
        assert_eq!(db.top_readers(day, day, 10).unwrap().len(), 2);
        let v = db.top_volumes(day, day, 10).unwrap();
        assert_eq!((v[0].readers, v[0].series_key.as_str()), (2, "kingdom"));
        assert_eq!(db.reading_sources(day, day).unwrap(), (2, 0));
        let accounts = db.account_traffic(day, day, 10).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(
            (accounts[0].username.as_str(), accounts[0].requests),
            ("alice", 3)
        );
        assert_eq!(db.accounts_per_day(day, day).unwrap(), vec![(day, 1)]);
        assert_eq!(db.active_accounts(day - 6, day).unwrap(), 1);
        assert_eq!(
            db.series_title_of("kingdom").unwrap().as_deref(),
            Some("Kingdom")
        );
        assert_eq!(db.series_title_of("nothing").unwrap(), None);
    }

    #[test]
    fn main_db_uuid_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("mokuro.db")).unwrap();
        db.remember_volume_uuid("S/v1.cbz", "uuid-1").unwrap();
        db.write(|c| {
            c.execute(
                "INSERT INTO series_entry_cache (volume_key, series_key, entry_json, cbz_size, cbz_mtime) \
                 VALUES ('S/v2.cbz', 's', '{\"volume_uuid\":\"det-2\",\"page_count\":120}', 1, 1), \
                 ('S/v1.cbz', 's', '{\"volume_uuid\":\"uuid-1\",\"page_count\":80}', 1, 1), \
                 ('S/bad.cbz', 's', 'not json', 1, 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let mut all = db.analytics_volume_uuids(10).unwrap();
        all.sort();
        assert_eq!(
            all,
            [
                ("S/v1.cbz".to_string(), "uuid-1".to_string()),
                ("S/v2.cbz".to_string(), "det-2".to_string())
            ]
        );
        assert_eq!(db.analytics_volume_uuids(1).unwrap().len(), 1);
        assert_eq!(
            db.analytics_volume_key_of_uuid("uuid-1")
                .unwrap()
                .as_deref(),
            Some("S/v1.cbz")
        );
        assert_eq!(db.analytics_volume_key_of_uuid("nope").unwrap(), None);
        let pages = db.analytics_page_counts(None).unwrap();
        assert_eq!((pages["S/v1.cbz"], pages["S/v2.cbz"]), (80, 120));
        let some = db
            .analytics_page_counts(Some(&["S/v2.cbz".to_string()]))
            .unwrap();
        assert_eq!(some.len(), 1);
        assert_eq!(
            db.analytics_page_counts_of_series(&["s".to_string(), "none".to_string()])
                .unwrap(),
            [("S/v1.cbz".to_string(), 80), ("S/v2.cbz".to_string(), 120)]
        );
    }

    /// A username or principal named twice, in two different 200-key chunks, gets its
    /// devices and apps once.
    #[test]
    fn a_repeated_key_gets_its_devices_and_apps_once() {
        let (_d, db) = temp_db();
        db.write(|tx| {
            tx.conn.execute(
                "INSERT INTO devices (username, device_id, label, first_seen, last_seen, source) \
                 VALUES ('alice', 'dev-a', NULL, 1, 2, 'positions')",
                [],
            )?;
            tx.add_client_principal(5, "Mokuro Reader", "user:alice")
        })
        .unwrap();
        let filler: Vec<String> = (0..250).map(|i| format!("nobody-{i:03}")).collect();

        let mut users: Vec<&str> = vec!["alice"];
        users.extend(filler.iter().map(String::as_str));
        users.push("alice");
        let devices = db.devices_of_batch(&users).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices["alice"]
                .iter()
                .map(|d| d.device_id.as_str())
                .collect::<Vec<_>>(),
            ["dev-a"]
        );

        let mut principals = vec!["user:alice".to_string()];
        principals.extend(filler.iter().cloned());
        principals.push("user:alice".to_string());
        let apps = db.apps_of_batch(&principals, 0, 10).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps["user:alice"], ["Mokuro Reader"]);
    }
}
