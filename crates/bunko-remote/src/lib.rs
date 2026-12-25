//! Remote library storage (0.8 design §5, §6).
//!
//! [`backend::Backend`] is the provider seam (WebDAV, Google Drive, OneDrive, MEGA, a
//! local folder).
//! The `testing` feature adds `fake::FakeBackend`, an in-memory provider with fault
//! injection that the store's tests run on. [`index::Index`] is the disposable
//! `index.sqlite` that maps provider nodes to library paths; [`names`] holds the NFC,
//! fold and effective-mtime rules; [`feed::Feed`] keeps the index current from the
//! provider's change feed and replays cloud-side changes to the server.
//! [`store::RemoteStore`] puts it all behind `bunko_store::LibraryStore`, with the
//! read caches of [`cache`] and the open files of [`file`](mod@file); writes go
//! through the outbox of [`outbox`] (durable state in [`state`], the mutation methods
//! in [`write`](mod@write)), fenced by the lease of [`status`]. Every provider call
//! goes through the [`governor`] (budgets, priorities, pauses, hard stops, the api
//! log). Foreign `series.json` versions become [`submissions`], and the first
//! adoption ingests the library's facts there. [`merge`] merges case variants into
//! the oldest spelling, and same-named duplicate folders as Mokuro Reader does (§5.9).
//! [`status`]
//! holds the marker lease (`.mokuro-bunko.json`); [`series_queue`] writes each series'
//! OCR queue file and fills the marker's queue block (queue file v2). Default
//! features add the providers' drivers (`webdav::WebDavBackend`,
//! `gdrive::GDriveBackend`, `onedrive::OneDriveBackend`, `mega::MegaBackend`,
//! `folder::FolderBackend`) and [`auth`], which signs in to the OAuth providers and
//! keeps their credentials.

#[cfg(feature = "oauth")]
pub mod auth;
pub mod backend;
pub mod cache;
pub mod disk;
#[cfg(feature = "testing")]
pub mod fake;
pub mod feed;
pub mod file;
#[cfg(feature = "folder")]
pub mod folder;
#[cfg(feature = "gdrive")]
pub mod gdrive;
pub mod governor;
#[cfg(any(feature = "folder", feature = "webdav"))]
mod held;
pub mod index;
#[cfg(feature = "mega")]
pub mod mega;
pub mod merge;
pub mod names;
#[cfg(feature = "onedrive")]
pub mod onedrive;
pub mod outbox;
#[cfg(any(feature = "mega", feature = "webdav"))]
mod ready;
pub mod room;
pub mod series_queue;
pub mod state;
pub mod status;
pub mod store;
pub mod submissions;
#[cfg(any(feature = "gdrive", feature = "onedrive"))]
pub mod token_dyn;
pub mod upkeep;
#[cfg(feature = "webdav")]
pub mod webdav;
pub mod write;

pub use backend::{
    AccountInfo, BErr, Backend, BackendCaps, ChangeItem, ChangePage, Cursor, HashKind, Held, OpCtx,
    Pid, RNode, RemoteBody, ServerTime, Unlisted, UploadSource, UploadTarget,
};
pub use cache::CacheStats;
pub use feed::{
    ACTIVE_FOR, CloudHooks, EngineState, Feed, FeedConfig, FeedHandle, FeedState, NoFeedState,
    PollCadence, SubmissionResult,
};
pub use governor::{ApiClass, ApiStats, ClassStats, Governed, Governor, Limits};
pub use merge::{CaseMergePolicy, MergeChoice, MergeRecord, ResolveChoice};
pub use series_queue::{SeriesQueueSource, SeriesQueueTiming, SnapshotFuture};
pub use state::Conflict;
pub use store::{RemoteStore, RemoteStoreConfig, berr_to_io, on_store_runtime};
