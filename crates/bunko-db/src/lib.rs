//! `mokuro.db`: the SQLite database of mokuro-bunko.
//!
//! This crate opens any database Python 0.5.x (or older) made and upgrades it in place;
//! `tests/golden/` holds the Python-made fixtures that pin the upgrade. The other direction
//! is not kept: a database this crate created or touched is not meant to open in Python
//! 0.5.x again (going back to 0.5.x is not supported), so the schema can change with a
//! migration of its own.
//!
//! Everything is synchronous. [`Database`] is `Send + Sync`; share it as
//! `Arc<Database>` and call it from `spawn_blocking`. See [`database`] for the connection
//! model (one writer + a small read pool, WAL, lock retry) and each module's doc for the
//! 0.5.2 behaviour it reproduces and the few quirks it fixes:
//!
//! | module | tables |
//! |---|---|
//! | [`users`] | `users` (+ `users_version`) |
//! | [`tokens`] | `auth_tokens` |
//! | [`invites`] | `invites` |
//! | [`audit`] | `audit_logs` |
//! | [`uploads`] | `volume_uploads` (volume and series ownership) |
//! | [`folders`] | `series_folder_owners`, `series_folder_adoption` (series folder owners, 0.8) |
//! | [`ocr`] | `ocr_sidecars` |
//! | [`identities`] | `volume_identities` |
//! | [`sidecar_facts`] | `sidecar_facts` (what the OCR census read off each sidecar, 0.8) |
//! | [`series`] | `series_facts`, `series_entry_cache`, `catalog_folders`, `community_details` |
//! | [`schema`] | DDL, migrations, `schema_version` |
//!
//! [`analytics`] is a second database, `analytics.sqlite` beside `mokuro.db`
//! ([`analytics::AnalyticsDb`]): usage analytics, never contending with this one.

pub mod analytics;
pub mod audit;
pub mod database;
pub mod error;
pub mod folders;
pub mod identities;
pub mod invites;
pub mod ocr;
pub mod pyfmt;
pub mod pytime;
pub mod schema;
pub mod series;
pub mod sidecar_facts;
pub mod tokens;
pub mod uploads;
pub mod users;
pub mod validation;

pub use audit::{
    AUDIT_PAGE_MAX, AUDIT_PAGE_SIZE, AUDIT_PROGRESS_TYPE, AUDIT_RETENTION_DAYS, AuditDetails,
    AuditEvent, AuditFacets, AuditPage, AuditQuery, NewAuditEvent,
};
pub use database::{Database, DbOptions};
pub use error::{DbError, Result};
pub use folders::{SeriesFolderOwner, SeriesOwnerMerge, series_owner_merges_at};
pub use invites::{
    INVALID_INVITE_MESSAGE, INVITABLE_ROLES, Invite, InviteInfo, InviteStatus, parse_duration,
};
pub use ocr::OcrSidecar;
pub use schema::SCHEMA_VERSION;
pub use series::{CatalogSeries, CommunityDetails, SeriesDisplayFacts, SeriesFacts};
pub use sidecar_facts::{SidecarFacts, SidecarFactsKey};
pub use tokens::{TOKEN_TOUCH_SECONDS, TokenKind, token_hash};
pub use uploads::{
    fold_series_title_key, layer_sidecar_volume_path, normalize_volume_key, sidecar_volumes,
};
pub use users::{KeepAdmin, LAST_ADMIN_MESSAGE, User, UserStatus, normalize_role};
pub use validation::{validate_password, validate_username};

#[cfg(test)]
pub(crate) mod testutil {
    use crate::{Database, DbOptions};

    /// A fresh database in a temp dir, with a cheap bcrypt cost.
    pub fn temp_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open_with(
            dir.path().join("mokuro.db"),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .expect("open");
        (dir, db)
    }

    /// From here on `event` on `auth_tokens` needs room the database cannot get: SQLite's
    /// own `SQLITE_FULL`, as on a full disk. `DROP TRIGGER no_room` makes room.
    pub fn no_room_for(db: &Database, event: &str) {
        db.with_writer_connection(|c| {
            c.execute_batch(&format!(
                "CREATE TABLE no_room_filler (x BLOB); \
                 CREATE TRIGGER no_room AFTER {event} ON auth_tokens BEGIN \
                   INSERT INTO no_room_filler VALUES (zeroblob(1000000)); END;"
            ))
            .unwrap();
            let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
            c.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))
                .unwrap();
        });
    }
}
