//! Generation upgrade (spec generation-upgrade.md): bring a volume's bare `.mokuro` up
//! to the current primary recipe, by a direct replace when a matching layer is already
//! there, else by an upgrade job whose result is swapped in. The bare file is model
//! output (D4): it is never skipped for looking edited, and it is replaced outright,
//! with no copy kept (owner decision, 2026-11-01). On a remote store the replace is
//! never a permanent delete (D16): a provider whose replace makes a new node has the
//! old one trashed; on a local library the atomic rename replaces it. A layer is
//! swapped in only on proof that it is Bunko's own output (its content seal). The same
//! code runs on every library store.
//! Outdated means another recipe listed under `replace`, or the primary's own recipe at
//! a lower `ocr_engine.revision` than the engine's (absent = 1). A file a reader marked
//! EDITED (an `edited` block) is never replaced nor swapped in, whatever it carries: its
//! newer OCR goes beside it as `<Vol>.<primary name>.mokuro` (critique C4-B6). A
//! generation layer Bunko wrote at a lower revision is owed again (critique C10).
//! Layers an earlier 0.7 beta kept of the old file (stamped `upgraded_from_primary`)
//! are removed once the volume is upgraded.
//!
//! Deviation: weight pins are not part of the compared recipe (the server cannot know
//! the pins a processor's export carries before it runs); listing the primary's own
//! engine in `replace` therefore re-runs nothing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bunko_core::config::UpgradeConfig;
use bunko_core::generations::Generation;
use bunko_core::sidecar_names::{self, VolumeFile};
use bunko_db::{AuditDetails, Database, NewAuditEvent};
use bunko_store::{Durability, Mode, Origin, Version, WriteIntent, fs};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::collect::{CollectRequest, Guards, Outcome};
use super::owed::UpgradeProbe;
use super::sidecar_facts::{ObjectFacts, SidecarFacts, SidecarFactsCache};
use super::types::{LibraryFacts, PathLocks, Stamp, mtime_ns, rel_of};

/// A plain sidecar's bytes, refused past `MAX_SIDECAR_BYTES` (never read whole).
fn read_sidecar(path: &Path) -> std::io::Result<Vec<u8>> {
    bunko_library::sidecar::read_capped(path, bunko_library::sidecar::MAX_SIDECAR_BYTES)
}

/// The family of a file no recipe can be read from.
pub const UNKNOWN: &str = "unknown";
pub const LEGACY: &str = "mokuro-legacy";
/// The family of a file a reader marked EDITED (an `edited` block): a person's text,
/// never replaced, never swapped in (D4: edits never touch the model's main file).
pub const EDITED: &str = "edited";

/// What produced a bare sidecar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    /// Engine id, `mokuro-legacy`, `edited` or `unknown`.
    pub family: String,
    pub engine: String,
    pub detector: Option<String>,
    pub patch_budget: Option<u32>,
    /// `ocr_engine.revision` (1 when absent, as in every 0.7 file).
    pub revision: u32,
    /// The file carries an `edited` block.
    pub edited: bool,
    /// An EDITED file's recipe beneath the edit (what the model made before the reader
    /// changed it): whether newer OCR is owed beside it (critique C4-B6). A reader's
    /// file names none (no `ocr_engine` beside `edited`, and its PUT forgot the row), so
    /// this is `mokuro-legacy` by its `version`, or `unknown`: one primary-layer run is
    /// owed under the default `replace`, whatever the base was.
    pub under: Option<Box<Recipe>>,
}

impl Recipe {
    fn unknown() -> Recipe {
        Recipe {
            family: UNKNOWN.into(),
            engine: String::new(),
            detector: None,
            patch_budget: None,
            revision: 1,
            edited: false,
            under: None,
        }
    }

    pub fn matches(&self, target: &(String, String, Option<u32>)) -> bool {
        !self.edited
            && self.family != UNKNOWN
            && self.family != LEGACY
            && self.engine == target.0
            && self.detector.as_deref() == Some(target.1.as_str())
            && self.patch_budget == target.2
    }

    /// The target recipe at its engine's current revision (`target_rev`) or newer.
    pub fn is_current(&self, target: &(String, String, Option<u32>), target_rev: u32) -> bool {
        self.matches(target) && self.revision >= target_rev
    }

    pub fn to_value(&self) -> Value {
        json!([self.engine, self.detector, self.patch_budget])
    }
}

/// `classify`: the recipe of a sidecar, from its provenance row, else its `ocr_engine`
/// block, else mokuro's top-level `version` (legacy), else unknown. Reads the file now;
/// the census reads its cached [`SidecarFacts`] instead ([`recipe_of`]).
pub fn classify(path: &Path, row: Option<&bunko_db::OcrSidecar>) -> Recipe {
    recipe_of(&SidecarFacts::of_file(path), row)
}

/// [`classify`] of a plain sidecar's bytes already read.
#[cfg(test)]
fn classify_bytes(bytes: &[u8], row: Option<&bunko_db::OcrSidecar>) -> Recipe {
    recipe_of(&SidecarFacts::of(bytes), row)
}

/// [`classify`] of a sidecar's facts.
pub fn recipe_of(facts: &SidecarFacts, row: Option<&bunko_db::OcrSidecar>) -> Recipe {
    match &facts.object {
        Some(data) => classify_data(data, row),
        None => Recipe::unknown(),
    }
}

fn classify_data(data: &ObjectFacts, row: Option<&bunko_db::OcrSidecar>) -> Recipe {
    // Provenance precedence (interop §1): EDITED, then GENERATED, then LEGACY.
    if data.edited {
        return Recipe {
            family: EDITED.into(),
            edited: true,
            under: Some(Box::new(classify_unedited(data, row))),
            ..Recipe::unknown()
        };
    }
    classify_unedited(data, row)
}

/// [`classify_data`] with any `edited` block ignored.
fn classify_unedited(data: &ObjectFacts, row: Option<&bunko_db::OcrSidecar>) -> Recipe {
    let block = data.block.as_ref();
    let revision = block.map_or(1, |b| b.revision);
    let block_detector = || block.and_then(|b| b.detector.clone());
    let block_budget = block.and_then(|b| b.patch_budget);
    if let Some(r) = row
        && let Some(engine) = r.engine.clone().filter(|e| !e.is_empty())
    {
        let budget = if engine == "hayai-nova" {
            block_budget.or(Some(bunko_core::engines::DEFAULT_PATCH_BUDGET))
        } else {
            None
        };
        return Recipe {
            family: engine.clone(),
            engine,
            detector: r.detector.clone().or_else(block_detector),
            patch_budget: budget,
            revision,
            edited: false,
            under: None,
        };
    }
    if let Some(engine) = block.and_then(|b| b.id.clone()) {
        if engine == "mokuro" {
            return Recipe {
                family: LEGACY.into(),
                engine: LEGACY.into(),
                detector: Some("ctd".into()),
                ..Recipe::unknown()
            };
        }
        let budget = if engine == "hayai-nova" {
            block_budget.or(Some(bunko_core::engines::DEFAULT_PATCH_BUDGET))
        } else {
            None
        };
        let detector = block_detector().or_else(|| {
            bunko_core::engines::engine(&engine)
                .and_then(|e| e.detector)
                .map(str::to_string)
        });
        return Recipe {
            family: engine.clone(),
            engine,
            detector,
            patch_budget: budget,
            revision,
            edited: false,
            under: None,
        };
    }
    if block.is_none() && data.version {
        return Recipe {
            family: LEGACY.into(),
            engine: LEGACY.into(),
            detector: Some("ctd".into()),
            ..Recipe::unknown()
        };
    }
    Recipe::unknown()
}

/// Why a volume is not upgraded, or what happens to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Policy says no, or the recipe already matches: nothing to do.
    Current,
    /// A matching layer can be swapped in.
    Ready(PathBuf),
    /// It needs an upgrade job.
    NeedsOcr,
    SkippedMissingPages,
    /// A reader marked it EDITED: never replaced (a newer OCR goes beside it as a layer).
    Edited,
}

#[derive(Clone, Debug)]
struct CensusEntry {
    stamp: (u64, i128),
    /// The bare file's content version when it was judged (remote stores; `None` on a
    /// local library, where `stamp` pins it). The swap replaces only this version.
    version: Option<Version>,
    family: String,
    verdict: Verdict,
    /// [`Verdict::Edited`] over an outdated recipe: newer OCR is owed beside it.
    edited_outdated: bool,
}

/// A layer's [`Upgrade::layer_outdated`] verdict and the stat `(size, mtime_ns)` it was
/// judged at.
type LayerVerdict = ((u64, i128), bool);

/// A test hook run inside a swap (see [`Upgrade::set_swap_hook`]).
pub type SwapHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// The `ocr_engine.id` a sidecar's own bytes carry at top level (Bunko's stamp), if any.
fn stamp_id(data: &Value) -> Option<String> {
    data.get("ocr_engine")
        .and_then(Value::as_object)
        .and_then(|b| b.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// `ocr_engine.revision` of a block: a non-negative integer, else 1 (absent in every 0.7
/// file; [`bunko_layout::sidecar::engine_revision`]).
pub fn block_revision(block: &serde_json::Map<String, Value>) -> u32 {
    block
        .get("revision")
        .and_then(Value::as_u64)
        .and_then(|r| u32::try_from(r).ok())
        .unwrap_or(1)
}

/// `(ocr_engine.id, revision)` of a parsed sidecar, when it carries a block with an id.
pub fn engine_of(data: &Value) -> Option<(String, u32)> {
    let block = data.get("ocr_engine")?.as_object()?;
    Some((stamp_id(data)?, block_revision(block)))
}

/// The plain sidecar `<stem><suffix>` of `cbz` as Bunko reads and writes it: the
/// spelling the folder lists ([`super::owed::listed_sidecar_paths`]: `vol 1.hayai.mokuro`
/// for `Vol 1.cbz`, the winner of several), the one an install replaces, so whether a
/// layer is owed again is judged on the very file it would write, on every host. `None`
/// when nothing may be written for the archive (it owes nothing).
fn existing_plain(cbz: &Path, suffix: &str) -> Option<PathBuf> {
    super::owed::listed_sidecar_paths(cbz, suffix).map(|(plain, _)| plain)
}

/// Bunko's own output of `engine` (sealed, no `edited` block) at a revision below
/// `revision`: the one file an install of `engine` at `revision` replaces in place.
/// Anything else at its destination (a person's file, an edit, another engine's, an
/// unsealed or a same or newer revision) is kept.
pub fn superseded_own_output(bytes: &[u8], engine: &str, revision: u32) -> bool {
    SidecarFacts::of(bytes).superseded(engine, revision)
}

/// Write `bytes` to a staging file at `tmp` (on a remote store: local until published;
/// `fs::write` would publish the temporary name itself), then publish it as `dest`.
pub(crate) fn stage_and_publish(
    tmp: &Path,
    dest: &Path,
    bytes: &[u8],
    intent: &WriteIntent,
) -> std::io::Result<()> {
    let staged = || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()
    };
    staged()
        .and_then(|()| fs::publish(tmp, dest, intent).map(|_| ()))
        .inspect_err(|_| {
            let _ = fs::remove_file(tmp);
        })
}

/// The bytes without a leading UTF-8 BOM.
pub(super) fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

fn strip_bom_str(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// What a swap installs as the main sidecar.
enum Install<'a> {
    /// An upgrade job's result, validated and normalised: moved into place. Read from the
    /// archive its claim pinned, if it did.
    Generated(&'a Path, Option<Stamp>),
    /// A layer's bytes, proven Bunko's own ([`Upgrade::proven_layer`]): exactly these
    /// are published, never the layer file read again.
    Direct(Vec<u8>),
}

/// Why a swap did not happen: its text, and whether the library's cloud store refused
/// the write for now ([`super::collect::refused_now`]: this Bunko is still claiming the
/// library, another one holds it, the provider is out). Such a refusal is not the volume's
/// failure: its job waits and runs again. One file refused by a store that works is
/// ([`super::collect::refused_there`]).
#[derive(Debug)]
struct SwapError {
    text: String,
    refused: bool,
    /// The main sidecar's bytes, read under its write lock, are marked EDITED: a
    /// person's text, never replaced (the result goes beside it).
    edited: bool,
    /// The archive is gone, or another one: nothing is written for it.
    archive_gone: bool,
    /// A WebDAV write holds a lock ([`super::collect::locked`]).
    locked: Option<Outcome>,
}

impl From<String> for SwapError {
    fn from(text: String) -> Self {
        SwapError {
            text,
            refused: false,
            edited: false,
            archive_gone: false,
            locked: None,
        }
    }
}

impl Install<'_> {
    fn mode(&self) -> &'static str {
        match self {
            Install::Generated(..) => "generated",
            Install::Direct(_) => "direct",
        }
    }

    /// The volume `cbz` this is for is still there.
    fn archive_stands(&self, cbz: &Path) -> bool {
        let stamp = match self {
            Install::Generated(_, stamp) => *stamp,
            Install::Direct(_) => None,
        };
        super::collect::still_the_archive(cbz, stamp)
    }
}

/// `.<name>.<what>.tmp` beside `path`.
fn tmp_beside(path: &Path, what: &str) -> PathBuf {
    path.with_file_name(format!(
        ".{}.{what}.tmp",
        path.file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default()
    ))
}

/// The census over the library's bare files, cached against each file's stat.
pub struct Upgrade {
    pub config: Mutex<UpgradeConfig>,
    pub primary: Mutex<Option<Generation>>,
    pub rows: Mutex<Vec<Generation>>,
    pub library: PathBuf,
    pub db: Option<Arc<Database>>,
    pub facts: Arc<dyn LibraryFacts>,
    pub locks: PathLocks,
    pub generator: String,
    census: Mutex<HashMap<String, CensusEntry>>,
    /// [`Self::layer_outdated`]'s verdicts.
    layers: Mutex<HashMap<PathBuf, LayerVerdict>>,
    /// What each sidecar the census judges says, read once per version of the file
    /// (kept across settings changes and restarts; the verdicts above are not).
    sidecars: SidecarFactsCache,
    /// Tests only: engine revisions in place of `ENGINE_REVISIONS`.
    revisions: Mutex<BTreeMap<String, u32>>,
    direct: Mutex<DirectProgress>,
    halted: AtomicBool,
    swap_hook: Mutex<Option<SwapHook>>,
}

/// The direct replaces in progress: volumes the census found a matching layer for are
/// swapped in by one paced job ([`Upgrade::run_direct`]), never by the walk itself.
#[derive(Debug, Clone, Default)]
pub struct DirectProgress {
    pub running: bool,
    pub total: u64,
    pub done: u64,
    pub failed: u64,
}

impl Upgrade {
    pub fn new(
        library: PathBuf,
        db: Option<Arc<Database>>,
        facts: Arc<dyn LibraryFacts>,
        locks: PathLocks,
        generator: String,
    ) -> Upgrade {
        Upgrade {
            config: Mutex::new(UpgradeConfig::default()),
            primary: Mutex::new(None),
            rows: Mutex::new(Vec::new()),
            sidecars: SidecarFactsCache::new(library.clone(), db.clone()),
            library,
            db,
            facts,
            locks,
            generator,
            census: Mutex::new(HashMap::new()),
            layers: Mutex::new(HashMap::new()),
            revisions: Mutex::new(BTreeMap::new()),
            direct: Mutex::new(DirectProgress::default()),
            halted: AtomicBool::new(false),
            swap_hook: Mutex::new(None),
        }
    }

    /// New settings: every verdict is judged again, from the sidecar facts already read
    /// (a settings change reads no sidecar again).
    pub fn configure(&self, config: &UpgradeConfig, rows: &[Generation]) {
        *self.config.lock() = config.clone();
        *self.primary.lock() = bunko_core::generations::primary_generation(rows).cloned();
        *self.rows.lock() = rows.to_vec();
        self.census.lock().clear();
        self.layers.lock().clear();
    }

    /// What the census read off the library's sidecars ([`SidecarFactsCache`]).
    pub fn sidecar_facts(&self) -> &SidecarFactsCache {
        &self.sidecars
    }

    /// The file at `path` is not what the census judged (a collector found someone
    /// else's file where a result was owed): its facts are read again and kept, and
    /// its layer verdict goes, so the next walk owes nothing for the old bytes' sake.
    /// On a store whose version an mtime and a size make, a rewrite at the same size
    /// within one tick of the clock would otherwise owe the result again every walk.
    pub fn refresh_sidecar(&self, path: &Path) {
        self.sidecars.fresh(path);
        self.layers.lock().remove(path);
    }

    /// The recipe of the sidecar at `path` (its cached facts), with its provenance row.
    fn recipe_at(&self, path: &Path, row: Option<&bunko_db::OcrSidecar>) -> Recipe {
        match self.sidecars.get(path) {
            Some(facts) => recipe_of(&facts, row),
            None => Recipe::unknown(),
        }
    }

    /// `engine`'s current output revision ([`bunko_layout::sidecar::engine_revision`]).
    pub fn target_revision(&self, engine: &str) -> u32 {
        self.revisions
            .lock()
            .get(engine)
            .copied()
            .unwrap_or_else(|| bunko_layout::sidecar::engine_revision(engine))
    }

    /// Tests only: `engine` at `revision`, as a build that bumped it would have it.
    #[doc(hidden)]
    pub fn set_engine_revision(&self, engine: &str, revision: u32) {
        self.revisions.lock().insert(engine.to_string(), revision);
        self.census.lock().clear();
        self.layers.lock().clear();
    }

    /// Critique C10: `row`'s generation layer is Bunko's own output of the row's engine
    /// at a lower revision than the engine's ([`superseded_own_output`]), so the row is
    /// owed again and its result replaces the file in place. A file that is not Bunko's
    /// own is never owed: its result could only be discarded, every walk. Cached by the
    /// layer's stat; the file is read once per version ([`SidecarFactsCache`]).
    pub fn layer_outdated(&self, cbz: &Path, row: &Generation) -> bool {
        if row.primary {
            return false;
        }
        existing_plain(cbz, &row.sidecar_suffix())
            .is_some_and(|plain| self.own_outdated(&plain, &row.engine))
    }

    /// The file at `plain` is Bunko's own output of `engine` at a revision below the
    /// engine's ([`superseded_own_output`]), cached by its stat. False when absent.
    fn own_outdated(&self, plain: &Path, engine: &str) -> bool {
        let Some(meta) = fs::metadata(plain).ok().filter(|m| m.is_file()) else {
            return false;
        };
        let stamp = (meta.len(), mtime_ns(&meta));
        if let Some((at, hit)) = self.layers.lock().get(plain)
            && *at == stamp
        {
            return *hit;
        }
        let target = self.target_revision(engine);
        let outdated = self
            .sidecars
            .get_at(plain, &meta)
            .superseded(engine, target);
        self.layers
            .lock()
            .insert(plain.to_path_buf(), (stamp, outdated));
        outdated
    }

    /// The primary generation as the layer an EDITED main's new OCR goes to:
    /// `<Vol>.<primary.name>.mokuro` (critique C4-B6).
    fn edited_main_layer(&self) -> Option<Generation> {
        let mut layer = self.primary.lock().clone()?;
        layer.primary = false;
        Some(layer)
    }

    /// An EDITED main over an outdated recipe ([`Recipe::under`]) is owed newer OCR
    /// beside it, as the layer [`Self::edited_main_layer`], while that layer is missing in
    /// every spelling or is Bunko's own output at an older revision. A file of anyone
    /// else's at that name stays, and owes nothing: the result could only be discarded,
    /// every walk.
    fn edited_owes_layer(&self, cbz: &Path, rel: &str) -> bool {
        let outdated = self
            .census
            .lock()
            .get(rel)
            .is_some_and(|e| e.verdict == Verdict::Edited && e.edited_outdated);
        let Some(layer) = self.edited_main_layer().filter(|_| outdated) else {
            return false;
        };
        let Some(plain) = existing_plain(cbz, &layer.sidecar_suffix()) else {
            return false;
        };
        if !super::owed::row_done(cbz, &layer, None) {
            return true;
        }
        self.own_outdated(&plain, &layer.engine)
    }

    /// An upgrade job's result for a volume whose main a reader marked EDITED (D4: edits
    /// never touch the model's main file): stamped as the layer
    /// [`Self::edited_main_layer`] (`ocr_engine.generation` = the primary's name),
    /// sealed again, and published beside the main under the collector's reconcile
    /// rules (a missing name is created; Bunko's own sealed older revision there is
    /// replaced; anything else stays and the result is discarded). Under the write locks
    /// of the main and the layer, the main is judged again first: still EDITED, or the
    /// result is discarded (the next walk judges it afresh). So it is when the archive is
    /// not the one `stamp` pinned any more. The main is never touched. The caller gives the
    /// locks back once the layer has its record.
    pub fn install_for_edited(
        &self,
        cbz: &Path,
        result: &Path,
        stamp: Option<Stamp>,
    ) -> Result<(PathBuf, Guards), Outcome> {
        let layer_row = self
            .edited_main_layer()
            .ok_or_else(|| Outcome::Failed("no primary generation".into()))?;
        let rel = rel_of(&self.library, cbz).unwrap_or_default();
        if bunko_library::fsutil::frozen_path(&self.library, cbz).is_some() {
            return Err(Outcome::Superseded(super::collect::SHADOWED.into()));
        }
        let bare = bunko_library::sidecar::sibling(cbz, ".mokuro")
            .ok_or_else(|| Outcome::Superseded(super::collect::SHADOWED.into()))?;
        let (plain, gz) = super::owed::listed_sidecar_paths(cbz, &layer_row.sidecar_suffix())
            .ok_or_else(|| Outcome::Superseded(super::collect::SHADOWED.into()))?;
        let locked = |p: &Path| super::collect::locked(p, cbz);
        let lock = |p: &Path| self.locks.try_lock(p).ok_or_else(|| locked(p));
        // A DELETE of the volume holds the archive's, and takes only the files it found at
        // first.
        let guards = vec![lock(&bare)?, lock(&plain)?, lock(cbz)?];
        if !super::collect::still_the_archive(cbz, stamp) {
            return Err(Outcome::Discarded);
        }
        // Under the locks, from a fresh listing: a file that reached either name since
        // (in any spelling) stays, and the result is discarded.
        if bunko_library::sidecar::sibling(cbz, ".mokuro").as_ref() != Some(&bare)
            || super::owed::listed_sidecar_paths(cbz, &layer_row.sidecar_suffix())
                != Some((plain.clone(), gz.clone()))
        {
            return Err(Outcome::Superseded(super::collect::SUPERSEDED.into()));
        }
        // On the main's bytes as they are now: its kept facts are a hint.
        if self.judge_with(cbz, &rel, true).1 != Verdict::Edited {
            return Err(Outcome::Superseded(format!(
                "{} is no longer marked edited; the next walk judges it again",
                bare.display()
            )));
        }
        let failed = |e: String| Outcome::Failed(format!("the new OCR could not be stamped: {e}"));
        // unmounted: the result is in the `.processing` spool.
        #[allow(clippy::disallowed_methods)]
        let text = std::fs::read_to_string(result).map_err(|e| failed(e.to_string()))?;
        let mut data = bunko_layout::json::Value::parse(strip_bom_str(&text))
            .map_err(|e| failed(e.to_string()))?;
        if !data.is_object() {
            return Err(failed("not a JSON object".into()));
        }
        bunko_layout::sidecar::stamp_layer(
            &mut data,
            &bunko_layout::sidecar::LayerStamp {
                engine: layer_row.engine.clone(),
                generator: self.generator.clone(),
                generation: layer_row.name.clone(),
            },
        );
        if let Some(block) = data.get_mut("ocr_engine") {
            block.set_default("revision", bunko_layout::json::Value::Int(1));
        }
        // The block moved, so the seal is taken again (it covers the block).
        let sealed = bunko_layout::seal::seal(&mut data)
            .ok_or_else(|| failed("it has no JSON form to seal".into()))?;
        bunko_layout::sidecar::write_atomic(result, &sealed).map_err(|e| failed(e.to_string()))?;
        let facts = serde_json::from_str::<Value>(&sealed)
            .ok()
            .as_ref()
            .and_then(engine_of);
        let mode = match super::collect::reconcile_existing(&plain, &gz, facts.as_ref()) {
            super::collect::Existing::Absent => Mode::CreateNew,
            super::collect::Existing::Keep => {
                // Owed for what the census judged there; judged again on its bytes.
                self.refresh_sidecar(&plain);
                return Err(Outcome::Superseded(super::collect::SUPERSEDED.into()));
            }
            super::collect::Existing::Replace(base) => Mode::Replace { base },
        };
        let intent = WriteIntent::new(mode, Origin::Upgrade, Durability::Sync);
        if let Err(e) = super::collect::move_into_place(result, &plain, &intent) {
            let what = format!("could not install {}: {e}", plain.display());
            return Err(
                if bunko_store::store_for(&plain).is_some_and(|s| s.caps().remote)
                    && !super::collect::refused_there(&plain, &e)
                {
                    Outcome::Held(what)
                } else {
                    Outcome::Failed(what)
                },
            );
        }
        tracing::info!(
            "Wrote the new OCR of {rel} beside its edited main sidecar, as {}",
            rel_of(&self.library, &plain).unwrap_or_default()
        );
        Ok((plain, guards))
    }

    fn bare_rel(rel: &str) -> String {
        format!("{}.mokuro", sidecar_names::cbz_stem(rel).unwrap_or(rel))
    }

    /// The volume's layer sidecars (plain `.mokuro`), sorted, as the directory lists them
    /// and rule 2 sweeps them ([`sidecar_names::volume_files`]).
    fn layer_files(cbz: &Path) -> Vec<PathBuf> {
        let Some(dir) = cbz.parent() else {
            return Vec::new();
        };
        let Some(name) = cbz.file_name().and_then(|n| n.to_str()) else {
            return Vec::new();
        };
        let Ok(rd) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        let listed: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut out: Vec<PathBuf> = sidecar_names::volume_files(name, &listed)
            .into_iter()
            .filter(|(_, file)| matches!(file, VolumeFile::Layer { gz: false, .. }))
            .map(|(n, _)| dir.join(n))
            .collect();
        out.sort();
        out
    }

    /// A layer file's id (`<stem>.<id>.mokuro`, the suffix in any case).
    fn layer_id(layer: &Path) -> Option<String> {
        // Folded, as sidecar names rule 2 reads it (`Vol.Upper.mokuro` is `upper`).
        layer
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(sidecar_names::split_layer)
            .map(|(_, id, _)| id.into_owned())
    }

    /// The layers the upgrade may read (D4): those that carry an `ocr_engine` stamp or
    /// have an `ocr_sidecars` row, with that row. A layer with neither (a reader's
    /// edit, any hand-made layer) is never a candidate, nor ever deleted. Being a
    /// candidate is not enough to be swapped in: see [`Self::proven_layer`].
    fn layer_candidates(&self, cbz: &Path) -> Vec<(PathBuf, Option<bunko_db::OcrSidecar>)> {
        self.candidates_among(Self::layer_files(cbz))
    }

    /// [`Self::layer_candidates`] among `layers` (some of the volume's layer files).
    fn candidates_among(
        &self,
        layers: Vec<PathBuf>,
    ) -> Vec<(PathBuf, Option<bunko_db::OcrSidecar>)> {
        layers
            .into_iter()
            .filter_map(|layer| {
                let layer_rel = rel_of(&self.library, &layer).unwrap_or_default();
                let row = self
                    .db
                    .as_ref()
                    .and_then(|db| db.get_ocr_sidecar(&layer_rel).ok().flatten());
                let facts = self.sidecars.get(&layer);
                // A reader's EDITED layer is a person's text, whatever stamp it kept.
                if facts.as_ref().is_some_and(|f| f.edited_key()) {
                    return None;
                }
                (row.is_some() || facts.as_ref().is_some_and(|f| f.stamped()))
                    .then_some((layer, row))
            })
            .collect()
    }

    /// Was this layer produced from the archive as it is now? By its provenance row's
    /// archive stamp, else by its kept facts' pages (a hint: the promotion decides on
    /// the bytes it installs, [`Self::proven_layer`]).
    fn read_from_current_archive(
        &self,
        layer: &Path,
        cbz: &Path,
        row: Option<&bunko_db::OcrSidecar>,
    ) -> bool {
        from_archive(cbz, row, || self.sidecars.get(layer))
    }

    /// The census verdict for one volume (cached by the bare file's stat), from the
    /// bare file's kept facts.
    pub fn judge(&self, cbz: &Path, rel: &str) -> (String, Verdict) {
        self.judge_with(cbz, rel, false)
    }

    /// [`Self::judge`], with `fresh`: on the bare file's bytes read now (under its write
    /// lock: what a step that writes decides on), whatever the census or the facts kept.
    fn judge_with(&self, cbz: &Path, rel: &str, fresh: bool) -> (String, Verdict) {
        // The bare file in the spelling the folder lists (`V.MOKURO`); nothing for a
        // volume shadowed by another spelling of itself.
        let Some(bare) = bunko_library::sidecar::sibling(cbz, ".mokuro") else {
            return (UNKNOWN.into(), Verdict::Current);
        };
        let Some(meta) = fs::metadata(&bare).ok().filter(|m| m.is_file()) else {
            return (UNKNOWN.into(), Verdict::Current);
        };
        let stamp = (meta.len(), mtime_ns(&meta));
        let version = meta.version().cloned();
        if let Some(hit) = self
            .census
            .lock()
            .get(rel)
            .filter(|e| !fresh && e.stamp == stamp && e.version == version)
        {
            return (hit.family.clone(), hit.verdict.clone());
        }
        let bare_rel = Self::bare_rel(rel);
        let row = self
            .db
            .as_ref()
            .and_then(|db| db.get_ocr_sidecar(&bare_rel).ok().flatten());
        let facts = if fresh {
            self.sidecars.fresh_at(&bare, &meta)
        } else {
            self.sidecars.get_at(&bare, &meta)
        };
        let recipe = recipe_of(&facts, row.as_ref());
        let upgraded = self.primary.lock().as_ref().is_some_and(|p| {
            recipe.is_current(&p.output_affecting(), self.target_revision(&p.engine))
        });
        if upgraded {
            self.sweep_kept(cbz);
        }
        let verdict = self.verdict(cbz, &recipe);
        let edited_outdated =
            verdict == Verdict::Edited && recipe.under.as_deref().is_some_and(|u| self.outdated(u));
        self.census.lock().insert(
            rel.to_string(),
            CensusEntry {
                stamp,
                version,
                family: recipe.family.clone(),
                verdict: verdict.clone(),
                edited_outdated,
            },
        );
        (recipe.family, verdict)
    }

    /// The policy: `recipe` is the primary's own at a lower revision (the engine's
    /// output changed, whatever `replace` lists), or another recipe `replace` lists.
    /// Never an EDITED file, an unknown one, or a current one; never with upgrades off.
    fn outdated(&self, recipe: &Recipe) -> bool {
        let config = self.config.lock().clone();
        let Some(primary) = self.primary.lock().clone() else {
            return false;
        };
        if !config.enabled || recipe.edited || recipe.family == UNKNOWN {
            return false;
        }
        let target = primary.output_affecting();
        if recipe.is_current(&target, self.target_revision(&primary.engine)) {
            return false;
        }
        recipe.matches(&target) || config.replace.contains(&recipe.family)
    }

    fn verdict(&self, cbz: &Path, recipe: &Recipe) -> Verdict {
        let enabled = self.config.lock().enabled;
        let Some(primary) = self.primary.lock().clone() else {
            return Verdict::Current;
        };
        if !enabled {
            return Verdict::Current;
        }
        if recipe.edited {
            return Verdict::Edited;
        }
        if !self.outdated(recipe) {
            return Verdict::Current;
        }
        let target = primary.output_affecting();
        if self.facts.missing_pages(cbz) > 0 {
            return Verdict::SkippedMissingPages;
        }
        for (layer, lrow) in self.layer_candidates(cbz) {
            if self.read_from_current_archive(&layer, cbz, lrow.as_ref())
                && self.layer_proven(&layer, &target)
            {
                return Verdict::Ready(layer);
            }
        }
        Verdict::NeedsOcr
    }

    /// The census's [`Self::proven_layer`]: the same proof over the layer's cached facts
    /// at the version it is now (a cloud file with no content version proves nothing).
    /// The swap itself proves the very bytes it installs again.
    fn layer_proven(&self, layer: &Path, target: &(String, String, Option<u32>)) -> bool {
        let Some(meta) = fs::metadata(layer).ok().filter(|m| m.is_file()) else {
            return false;
        };
        if meta.version().is_none()
            && bunko_store::store_for(layer).is_some_and(|s| s.caps().remote)
        {
            return false;
        }
        self.proves(&self.sidecars.get_at(layer, &meta), target)
    }

    /// `facts` are those of a layer that may become the main sidecar
    /// ([`Self::proven_layer`]): stamped with the target recipe, not edited, and sealed.
    ///
    /// The seal is D4's proof that the bytes hold the OCR Bunko installed: their content
    /// seal ([`bunko_layout::seal`], `ocr_engine.seal`) checks. An `ocr_engine` stamp
    /// alone proves nothing: anyone who can write the file (a reader's edit, a WebDAV
    /// PUT, a cloud upload) can add one, and a re-upload of edited text can keep one. The
    /// seal covers the pages and the block themselves, so it travels with the file
    /// (another Bunko, a moved library, a new instance on the same cloud folder, a
    /// rename) and an edit of either breaks it. A layer without proof is treated as a
    /// person's: never copied in as the main sidecar.
    fn proves(&self, facts: &SidecarFacts, target: &(String, String, Option<u32>)) -> bool {
        let current = recipe_of(facts, None).is_current(target, self.target_revision(&target.0));
        facts.stamped() && !facts.edited_key() && current && facts.sealed
    }

    /// A layer of `cbz` that may become the main sidecar: its bytes, read now (on a
    /// remote store, one pinned version), when they are proven Bunko's own (their seal,
    /// [`Self::proves`]), their own `ocr_engine` block (never the row) names the target
    /// recipe, and they were read from the archive as it is now (the layer's provenance
    /// row's archive stamp, else their own pages). A row alone is not enough (a reader's
    /// push of a layer drops the stamp, and `classify` would read the row first); a
    /// stamp alone is not either (a forged one would make a person's file the model
    /// output). The census found the layer by its kept facts, a hint: these bytes decide,
    /// and their facts are kept in place of those.
    fn proven_layer(
        &self,
        cbz: &Path,
        layer: &Path,
        target: &(String, String, Option<u32>),
    ) -> Option<Vec<u8>> {
        let meta = fs::metadata(layer).ok().filter(|m| m.is_file())?;
        if meta.version().is_none()
            && bunko_store::store_for(layer).is_some_and(|s| s.caps().remote)
        {
            return None;
        }
        let (bytes, facts) = self.sidecars.read_now(layer, &meta).ok()?;
        let layer_rel = rel_of(&self.library, layer).unwrap_or_default();
        let row = self
            .db
            .as_ref()
            .and_then(|db| db.get_ocr_sidecar(&layer_rel).ok().flatten());
        (self.proves(&facts, target) && from_archive(cbz, row.as_ref(), || Some(facts.clone())))
            .then_some(bytes)
    }

    /// `{enabled, replace, direct, families: {family: n}, ready, needs_ocr,
    /// skipped_missing_pages, edited}` over the volumes judged so far.
    pub fn census(&self) -> Value {
        let census = self.census.lock();
        let mut families: BTreeMap<String, u64> = BTreeMap::new();
        let (mut ready, mut needs, mut missing, mut edited) = (0u64, 0u64, 0u64, 0u64);
        for e in census.values() {
            *families.entry(e.family.clone()).or_insert(0) += 1;
            match &e.verdict {
                Verdict::Ready(_) => ready += 1,
                Verdict::NeedsOcr => needs += 1,
                Verdict::SkippedMissingPages => missing += 1,
                Verdict::Edited => edited += 1,
                Verdict::Current => {}
            }
        }
        let config = self.config.lock().clone();
        let direct = self.direct.lock().clone();
        json!({
            "enabled": config.enabled,
            "replace": config.replace,
            "direct": {
                "running": direct.running,
                "total": direct.total,
                "done": direct.done,
                "failed": direct.failed,
            },
            "families": families,
            "ready": ready,
            "needs_ocr": needs,
            "skipped_missing_pages": missing,
            "edited": edited,
        })
    }

    /// The volumes the census found a matching layer for (sorted by path).
    pub fn ready_volumes(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .census
            .lock()
            .iter()
            .filter(|(_, e)| matches!(e.verdict, Verdict::Ready(_)))
            .map(|(rel, _)| rel.clone())
            .collect();
        out.sort();
        out
    }

    /// Stop a running [`run_direct`](Self::run_direct) after its current volume (server
    /// shutdown).
    pub fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
    }

    pub fn direct_progress(&self) -> DirectProgress {
        self.direct.lock().clone()
    }

    /// Swap the matching layer in for each of `volumes`, one at a time with `pace`
    /// between them, re-judging each first (a volume may have changed, or the policy
    /// moved, since the census). Every swap is an ordinary library write the metadata
    /// worker coalesces. Returns `(replaced, failed)`.
    pub fn run_direct(&self, volumes: Vec<String>, pace: Duration) -> (u64, u64) {
        *self.direct.lock() = DirectProgress {
            running: true,
            total: volumes.len() as u64,
            done: 0,
            failed: 0,
        };
        let (mut done, mut failed) = (0u64, 0u64);
        for (i, rel) in volumes.iter().enumerate() {
            if self.halted.load(Ordering::SeqCst) || !self.config.lock().enabled {
                break;
            }
            if i > 0 && !pace.is_zero() {
                std::thread::sleep(pace);
            }
            let cbz = self.library.join(rel);
            if let Verdict::Ready(layer) = self.judge(&cbz, rel).1 {
                match self.direct_replace(&cbz, &layer) {
                    Ok(_) => {
                        done += 1;
                        // The census sees the new bare file now, not at the next walk.
                        self.judge(&cbz, rel);
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!("could not upgrade {rel} directly: {e}");
                    }
                }
            }
            let mut progress = self.direct.lock();
            progress.done = done;
            progress.failed = failed;
        }
        self.direct.lock().running = false;
        (done, failed)
    }

    /// Where 0.7.0-beta.3 saved the unstamped original of a layer it kept (removed with
    /// that layer).
    fn backup_of(&self, kept: &Path) -> PathBuf {
        use sha2::Digest;
        let rel = rel_of(&self.library, kept).unwrap_or_default();
        let digest = hex::encode(sha2::Sha256::digest(rel.as_bytes()));
        self.backups_dir().join(format!("{}.mokuro", &digest[..32]))
    }

    fn backups_dir(&self) -> PathBuf {
        self.library
            .parent()
            .unwrap_or(&self.library)
            .join(".upgrade-originals")
    }

    /// Tests only: `hook` runs inside every swap with the bare path, under the swap's
    /// write lock, just before the install (and before the LocalStore re-check of the
    /// bare file's stat).
    #[doc(hidden)]
    pub fn set_swap_hook(&self, hook: Option<SwapHook>) {
        *self.swap_hook.lock() = hook;
    }

    /// The census entry a swap pins: the bare file as it was judged (judged now when
    /// nothing is cached). An error when the file changed since (it is judged again at
    /// the next census) or no longer needs an upgrade.
    fn judged(&self, cbz: &Path, rel: &str, bare: &Path) -> Result<CensusEntry, String> {
        let cached = self.census.lock().get(rel).cloned();
        let entry = match cached {
            Some(e) => e,
            None => {
                self.judge(cbz, rel);
                self.census
                    .lock()
                    .get(rel)
                    .cloned()
                    .ok_or_else(|| format!("{} could not be judged", bare.display()))?
            }
        };
        let now =
            fs::metadata(bare).map_err(|e| format!("could not read {}: {e}", bare.display()))?;
        if (now.len(), mtime_ns(&now)) != entry.stamp || now.version() != entry.version.as_ref() {
            self.census.lock().remove(rel);
            return Err(format!(
                "{} changed since it was judged; the next census judges it again",
                bare.display()
            ));
        }
        if !matches!(entry.verdict, Verdict::Ready(_) | Verdict::NeedsOcr) {
            return Err(format!("{} no longer needs an upgrade", bare.display()));
        }
        Ok(entry)
    }

    /// The swap's own proof, under the bare file's write lock, right before the replace:
    /// the file is still the version the census judged (its stat, and its content
    /// version on a remote store), and its bytes, read now at that version, are still
    /// outdated. The census judged it from its kept facts, a hint: a version that names
    /// no content (an mtime and a size) hides a reader's rewrite at the same size within
    /// one tick of the clock, and the facts kept for it are the old bytes'. A file marked
    /// EDITED since, or no longer outdated, is never replaced (its facts are kept as
    /// read). Returns the recipe replaced.
    fn outdated_now(
        &self,
        bare: &Path,
        entry: &CensusEntry,
        row: Option<&bunko_db::OcrSidecar>,
    ) -> Result<Recipe, SwapError> {
        let as_judged = || {
            fs::metadata(bare).ok().filter(|m| {
                m.is_file()
                    && (m.len(), mtime_ns(m)) == entry.stamp
                    && m.version() == entry.version.as_ref()
            })
        };
        let changed = || {
            SwapError::from(format!(
                "{} changed during its upgrade; the next census judges it again",
                bare.display()
            ))
        };
        let meta = as_judged().ok_or_else(changed)?;
        let facts = self.sidecars.fresh_at(bare, &meta);
        as_judged().ok_or_else(changed)?;
        let recipe = recipe_of(&facts, row);
        if recipe.edited {
            return Err(SwapError {
                text: format!(
                    "{} is marked edited now: a person's text is never replaced",
                    bare.display()
                ),
                refused: false,
                edited: true,
                archive_gone: false,
                locked: None,
            });
        }
        if !self.outdated(&recipe) {
            return Err(format!("{} no longer needs an upgrade", bare.display()).into());
        }
        Ok(recipe)
    }

    /// The swap (§5, D4), with the new content already validated and normalised at
    /// `new`. Under the write lock of the bare file, which must still be the version
    /// the census judged, the new file replaces exactly that version outright, with no
    /// copy kept. Any failure leaves the bare file as it was, and the next census
    /// retries. `mode`:
    /// `direct` (`new` is a layer, which must be proven: [`Self::proven_layer`]) or
    /// `generated`. Returns the bare path.
    pub fn swap(&self, cbz: &Path, new: &Path, mode: &str) -> Result<PathBuf, String> {
        if mode == "direct" {
            let bytes = self.layer_source(cbz, new)?;
            return self
                .swap_install(cbz, Install::Direct(bytes))
                .map(|(bare, _)| bare)
                .map_err(|e| e.text);
        }
        self.swap_install(cbz, Install::Generated(new, None))
            .map(|(bare, _)| bare)
            .map_err(|e| e.text)
    }

    /// The bytes of `layer` a direct replace of `cbz`'s main may install, or why it may
    /// not (the volume is then judged again by the next census, on what was read now).
    fn layer_source(&self, cbz: &Path, layer: &Path) -> Result<Vec<u8>, String> {
        let target = self
            .primary
            .lock()
            .clone()
            .map(|p| p.output_affecting())
            .ok_or("no primary generation")?;
        self.proven_layer(cbz, layer, &target).ok_or_else(|| {
            if let Some(rel) = rel_of(&self.library, cbz) {
                self.census.lock().remove(&rel);
            }
            format!(
                "{} is not proven to be Bunko's own output of this archive carrying the primary recipe's ocr_engine stamp",
                layer.display()
            )
        })
    }

    /// The new bare file, and the locks: the caller gives them back once it has its record.
    fn swap_install(
        &self,
        cbz: &Path,
        install: Install<'_>,
    ) -> Result<(PathBuf, Guards), SwapError> {
        if let Some(frozen) = bunko_library::fsutil::frozen_path(&self.library, cbz) {
            return Err(frozen.describe().into());
        }
        let bare = bunko_library::sidecar::sibling(cbz, ".mokuro").ok_or_else(|| {
            "the volume is in a case-variant group, or its OCR's name is another volume's"
                .to_string()
        })?;
        // The archive's lock too: a DELETE of the volume always holds that one, but not
        // always the text's.
        let lock = |p: &Path| {
            self.locks.try_lock(p).ok_or_else(|| SwapError {
                locked: Some(super::collect::locked(p, cbz)),
                ..format!("{} is locked by a WebDAV write", p.display()).into()
            })
        };
        let guards = vec![lock(&bare)?, lock(cbz)?];
        // Under the lock, from a fresh listing: a file that reached the name since, in
        // another spelling, is the volume's primary now (judged by the next census).
        if bunko_library::sidecar::sibling(cbz, ".mokuro").as_ref() != Some(&bare) {
            return Err(format!(
                "{} changed during its upgrade; the next census judges it again",
                bare.display()
            )
            .into());
        }
        let rel = rel_of(&self.library, cbz).unwrap_or_default();
        let result = self.swap_locked(cbz, &bare, &rel, &install);
        if result.is_err() {
            self.census.lock().remove(&rel);
        }
        result.map(|bare| (bare, guards))
    }

    fn swap_locked(
        &self,
        cbz: &Path,
        bare: &Path,
        rel: &str,
        install: &Install<'_>,
    ) -> Result<PathBuf, SwapError> {
        let mode = install.mode();
        let bare_rel = Self::bare_rel(rel);
        let row = self
            .db
            .as_ref()
            .and_then(|db| db.get_ocr_sidecar(&bare_rel).ok().flatten());
        let target = self.primary.lock().clone().map(|p| p.output_affecting());
        let judged = if bunko_library::fsutil::listed_exactly(bare) {
            Some(self.judged(cbz, rel, bare)?)
        } else {
            None
        };
        let hook = self.swap_hook.lock().clone();
        if let Some(hook) = hook {
            hook(bare);
        }
        // The storage can have lost it all the same.
        if !install.archive_stands(cbz) {
            return Err(SwapError {
                archive_gone: true,
                ..format!("{} is gone, or another file now", cbz.display()).into()
            });
        }
        let (mode_of, recipe) = match &judged {
            // The file is checked again right before the replace (LocalStore: nothing
            // pins it), and its bytes decide.
            Some(entry) => (
                Mode::Replace {
                    base: entry.version.clone(),
                },
                self.outdated_now(bare, entry, row.as_ref())?,
            ),
            None => (Mode::CreateNew, Recipe::unknown()),
        };
        let intent = WriteIntent::new(mode_of, Origin::Upgrade, Durability::Sync);
        let installed = match install {
            Install::Direct(bytes) => {
                stage_and_publish(&tmp_beside(bare, "upgrade"), bare, bytes, &intent)
            }
            Install::Generated(new, _) => super::collect::move_into_place(new, bare, &intent),
        };
        installed.map_err(|e| SwapError {
            refused: super::collect::refused_now(&e)
                && !super::collect::refused_there(bare, &e)
                && bunko_store::store_for(bare).is_some_and(|s| s.caps().remote),
            text: format!("could not install {}: {e}", bare.display()),
            edited: false,
            archive_gone: false,
            locked: None,
        })?;
        // Bookkeeping: the old file's provenance row goes with it (the caller records the
        // new file's), or the next census would read the old recipe off it.
        if let (Some(db), Some(_)) = (&self.db, &row) {
            let _ = db.forget_ocr_sidecar(&bare_rel);
        }
        if let Some(db) = &self.db {
            let details = AuditDetails::new()
                .with("from_recipe", recipe.to_value())
                .with(
                    "to_recipe",
                    target.map_or(Value::Null, |t| json!([t.0, t.1, t.2])),
                )
                .with("replaced", true)
                .with("mode", mode.to_string());
            let path = format!("{}{bare_rel}", bunko_proto::ARCHIVES_ROOT);
            let event = NewAuditEvent::new("ocr_sidecar_upgraded")
                .target_type("sidecar")
                .target_path(&path)
                .details(details);
            let _ = db.log_audit_event(&event);
        }
        self.census.lock().remove(rel);
        Ok(bare.to_path_buf())
    }

    /// Direct replace: copy a matching layer in as the bare file. Only a layer proven to
    /// be Bunko's own bytes whose own file carries the primary's `ocr_engine` stamp
    /// qualifies ([`Self::proven_layer`]; its row alone, or a stamp alone, does not), and
    /// exactly the bytes proven are installed. The layer is then the primary's output
    /// twice over, so it is removed when it is byte-identical to the new bare file,
    /// unless an enabled row writes it (removing it would only queue that row to write
    /// it again).
    pub fn direct_replace(&self, cbz: &Path, layer: &Path) -> Result<PathBuf, String> {
        let bytes = self.layer_source(cbz, layer)?;
        let rel = rel_of(&self.library, cbz).unwrap_or_default();
        let (bare, guards) = self
            .swap_install(cbz, Install::Direct(bytes))
            .map_err(|e| e.text)?;
        let layer_rel = rel_of(&self.library, layer).unwrap_or_default();
        let lrow = self
            .db
            .as_ref()
            .and_then(|db| db.get_ocr_sidecar(&layer_rel).ok().flatten());
        if let (Some(db), Some(mut lr)) = (&self.db, lrow.clone()) {
            lr.sidecar_path = Self::bare_rel(&rel);
            if let Some(p) = self.primary.lock().clone() {
                lr.generation_id = p.id;
                lr.generation_name = p.name;
            }
            // The proof moves with the bytes: the new bare file is exactly them, seal
            // included (it covers the block and pages, which a promotion leaves as they
            // are, so it still checks on the main sidecar).
            let _ = db.record_ocr_sidecar(&lr);
        }
        drop(guards);
        let layer_name = Self::layer_id(layer);
        // The row that writes this layer (a non-primary row of that name).
        let enabled = self
            .rows
            .lock()
            .iter()
            .any(|r| r.runnable() && !r.primary && Some(&r.name) == layer_name.as_ref());
        // Compared under the layer's write lock, on both files' bytes as they are now.
        if !enabled && let Some(_guard) = self.locks.try_lock(layer) {
            let identical = matches!(
                (read_sidecar(layer), read_sidecar(&bare)),
                (Ok(a), Ok(b)) if a == b
            );
            if identical {
                let _ = fs::remove_file(layer);
                if let Some(db) = &self.db {
                    let _ = db.forget_ocr_sidecar(&layer_rel);
                }
            }
        }
        self.facts.sidecar_installed(cbz);
        Ok(bare)
    }

    /// [`kept_layer`] by `layer`'s kept facts: the hint that the file is worth reading
    /// again under its lock ([`Self::drop_kept_layer`]).
    fn kept_by_upgrade(&self, layer: &Path) -> bool {
        self.sidecars.get(layer).is_some_and(|f| kept_layer(&f))
    }

    /// Is the bare file already the upgraded output (the current primary's recipe)? By
    /// its kept facts, or with `fresh` on its bytes read now ([`SidecarFactsCache::fresh`]).
    fn bare_upgraded(&self, bare: &Path, fresh: bool) -> bool {
        let Some(primary) = self.primary.lock().clone() else {
            return false;
        };
        let (target, target_rev) = (
            primary.output_affecting(),
            self.target_revision(&primary.engine),
        );
        if !fs::is_file(bare) {
            return false;
        }
        let bare_rel = rel_of(&self.library, bare).unwrap_or_default();
        let row = self
            .db
            .as_ref()
            .and_then(|db| db.get_ocr_sidecar(&bare_rel).ok().flatten());
        let recipe = if fresh {
            match self.sidecars.fresh(bare) {
                Some(facts) => recipe_of(&facts, row.as_ref()),
                None => return false,
            }
        } else {
            self.recipe_at(bare, row.as_ref())
        };
        recipe.is_current(&target, target_rev)
    }

    /// Remove `layer` when an earlier beta's upgrade kept it (stamped) and the caller
    /// found the bare file already the upgraded output. One log line per file.
    ///
    /// The kept facts that found it are a hint: under the layer's write lock, the layer
    /// and the bare file are read again and decide ([`SidecarFactsCache::fresh`], which
    /// keeps what it read). A version that names no content (an mtime and a size) hides
    /// a reader's rewrite at the same size within one tick of the clock, and the facts
    /// kept for it are the old bytes': a layer that is no longer the stamped old OCR
    /// (rewritten, marked EDITED), or beside a main that is no longer the upgraded
    /// output, stays.
    fn drop_kept_layer(&self, bare: &Path, layer: &Path) -> bool {
        if !fs::is_file(layer) || !self.kept_by_upgrade(layer) {
            return false;
        }
        let Some(_guard) = self.locks.try_lock(layer) else {
            return false;
        };
        let layer_rel = rel_of(&self.library, layer).unwrap_or_default();
        if !self.sidecars.fresh(layer).is_some_and(|f| kept_layer(&f)) {
            tracing::debug!("{layer_rel} is not the old OCR an upgrade kept any more: kept");
            return false;
        }
        if !self.bare_upgraded(bare, true) {
            tracing::debug!("{layer_rel} stays: its main sidecar is not the upgraded output");
            return false;
        }
        if let Err(e) = fs::remove_file(layer) {
            tracing::warn!("could not remove {layer_rel}, the old OCR an upgrade kept: {e}");
            return false;
        }
        if let Some(db) = &self.db {
            let _ = db.forget_ocr_sidecar(&layer_rel);
        }
        let _ = fs::remove_file(self.backup_of(layer));
        let _ = fs::remove_dir(self.backups_dir());
        tracing::info!(
            "Removed {layer_rel}: the old OCR an earlier beta's upgrade kept as a layer; {} has replaced it",
            rel_of(&self.library, bare).unwrap_or_default()
        );
        true
    }

    /// The census side of the clean-up: this volume's layers an earlier beta's upgrade
    /// kept, once its bare file is the upgraded output. Only layer names such an upgrade
    /// gave (`mokuro`, `mokuro-old`, `-prev…`) are read (the name is judged before the
    /// file is); the stamp decides.
    fn sweep_kept(&self, cbz: &Path) -> usize {
        let Some(bare) = bunko_library::sidecar::sibling(cbz, ".mokuro") else {
            return 0;
        };
        let by_name: Vec<PathBuf> = Self::layer_files(cbz)
            .into_iter()
            .filter(|l| {
                let id = l
                    .file_name()
                    .and_then(|f| f.to_str())
                    .and_then(|f| f.strip_suffix(".mokuro"))
                    .and_then(|s| s.rsplit_once('.'))
                    .map_or("", |(_, g)| g);
                id == "mokuro" || id.starts_with("mokuro-old") || id.contains("-prev")
            })
            .collect();
        let named: Vec<PathBuf> = self
            .candidates_among(by_name)
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        if named.is_empty() || !self.bare_upgraded(&bare, false) {
            return 0;
        }
        let n = named
            .iter()
            .filter(|l| self.drop_kept_layer(&bare, l))
            .count();
        if n > 0 {
            self.facts.sidecar_installed(cbz);
        }
        n
    }

    /// The startup side of the clean-up: every layer an earlier beta's upgrade kept, as
    /// its audit (`ocr_sidecar_upgraded`, `kept_as`) names it, is removed when it still
    /// carries the stamp and its volume's bare file is the upgraded output. Returns how
    /// many were removed.
    pub fn sweep_kept_from_audit(&self) -> usize {
        let Some(db) = &self.db else { return 0 };
        let mut q = bunko_db::AuditQuery {
            actions: vec!["ocr_sidecar_upgraded".into()],
            limit: 200,
            ..Default::default()
        };
        let plain = |rel: &str| {
            !rel.is_empty()
                && Path::new(rel)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        };
        let mut seen: HashSet<(String, String)> = HashSet::new();
        loop {
            let Ok(page) = db.query_audit_events(&q) else {
                break;
            };
            for e in &page.events {
                let kept = e
                    .details
                    .as_deref()
                    .and_then(|d| serde_json::from_str::<Value>(d).ok())
                    .and_then(|v| v.get("kept_as").and_then(Value::as_str).map(String::from));
                let bare = e
                    .target_path
                    .as_deref()
                    .and_then(|t| t.strip_prefix(bunko_proto::ARCHIVES_ROOT))
                    .map(String::from);
                if let (Some(kept), Some(bare)) = (kept, bare)
                    && plain(&kept)
                    && plain(&bare)
                {
                    seen.insert((bare, kept));
                }
            }
            match page.next_cursor {
                Some(c) => q.cursor = Some(c),
                None => break,
            }
        }
        let mut removed = 0;
        let mut touched: HashSet<PathBuf> = HashSet::new();
        // The audit's spellings are resolved through the folder listings, never opened
        // as written (a host that folds names would open another spelling, even a
        // hidden one): each must lead to the entry a request reaches, both in one
        // folder, and nothing there a case-variant group freezes.
        let walk = bunko_library::fsutil::ListedWalk::new(&self.library);
        let listed = |rel: &str| match walk.walk(rel) {
            Ok(bunko_library::fsutil::ListedPath::Reaches(listed)) => Some(listed),
            _ => None,
        };
        for (bare_rel, kept_rel) in seen {
            let (Some(bare_rel), Some(kept_rel)) = (listed(&bare_rel), listed(&kept_rel)) else {
                continue;
            };
            let bare = self.library.join(&bare_rel);
            let layer = self.library.join(&kept_rel);
            if bare.parent() != layer.parent()
                || bunko_library::fsutil::frozen(&self.library, &bare_rel).is_some()
                || bunko_library::fsutil::frozen(&self.library, &kept_rel).is_some()
            {
                continue;
            }
            if fs::is_file(&layer)
                && self.bare_upgraded(&bare, false)
                && self.drop_kept_layer(&bare, &layer)
            {
                removed += 1;
                if let Some(cbz) = archive_of_primary(&bare) {
                    touched.insert(cbz);
                }
            }
        }
        for cbz in touched {
            self.facts.sidecar_installed(&cbz);
            if let Some(rel) = rel_of(&self.library, &cbz) {
                self.census.lock().remove(&rel);
            }
        }
        removed
    }
}

/// Was a layer with provenance row `row` read from `cbz` as it is now? The row's archive
/// stamp says, when it has one; else the layer's own pages (`facts`, read only then)
/// must be one per image of the archive.
fn from_archive(
    cbz: &Path,
    row: Option<&bunko_db::OcrSidecar>,
    facts: impl FnOnce() -> Option<Arc<SidecarFacts>>,
) -> bool {
    if let (Some(r), Some(s)) = (row, super::types::stamp_of(cbz))
        && r.archive_size.is_some()
    {
        return r.archive_size == Some(s.0 as i64) && r.archive_mtime_ns == Some(s.1 as i64);
    }
    let Some(pages) = facts().and_then(|f| f.object.as_ref().and_then(|o| o.pages.clone())) else {
        return false;
    };
    let Some(names) = bunko_library::archive::reader_image_names(cbz) else {
        return false;
    };
    pages.name_the_images_of(&names)
}

/// A layer an earlier 0.7 beta's upgrade kept: stamped
/// `ocr_engine.upgraded_from_primary: true`, and not marked EDITED (a reader's text,
/// whatever stamp it kept). A person's layer, another generation's, and what a 0.7
/// beta's forced upgrade kept (all unstamped) never carry it.
fn kept_layer(facts: &SidecarFacts) -> bool {
    !facts.edited_key()
        && facts
            .object
            .as_ref()
            .and_then(|o| o.block.as_ref())
            .is_some_and(|b| b.upgraded_from_primary)
}

/// The listed archive whose primary sidecar (rule 2, over the folder listing) is
/// `primary`: `V.CBZ` for `v.mokuro`. Never a constructed archive name opened on the
/// host.
fn archive_of_primary(primary: &Path) -> Option<PathBuf> {
    let dir = primary.parent()?;
    let name = primary.file_name()?.to_str()?;
    let listed = bunko_library::sidecar::list_names(dir)?;
    let names: Vec<&str> = listed.iter().map(String::as_str).collect();
    let folder = sidecar_names::Folder::new(&names);
    names
        .iter()
        .find(|n| sidecar_names::cbz_stem(n).is_some() && folder.primary_of(n) == Some(name))
        .map(|n| dir.join(n))
}

impl UpgradeProbe for Upgrade {
    /// Read-only: a volume with a matching layer (`Ready`) is only recorded in the
    /// census, and the scheduler's paced job swaps it in after the walk. A walk that
    /// wrote files set off a burst of library changes as it went.
    fn wants_upgrade(&self, cbz: &Path, rel: &str) -> bool {
        match self.judge(cbz, rel).1 {
            Verdict::NeedsOcr => true,
            Verdict::Edited => self.edited_owes_layer(cbz, rel),
            _ => false,
        }
    }

    fn layer_outdated(&self, cbz: &Path, row: &Generation) -> bool {
        Upgrade::layer_outdated(self, cbz, row)
    }
}

/// What a swap wrote for an upgrade job's result: the main sidecar, or the layer an
/// EDITED main's new OCR goes to ([`Upgrade::install_for_edited`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swapped {
    Main,
    EditedMainLayer,
}

/// An upgrade job's result: swapped in as the bare file, or, when a reader marked that
/// file EDITED, written beside it as a layer (called by the collector, which gives the locks
/// back once the file has its record).
pub(super) fn swap_in_generated(
    req: &CollectRequest,
    cbz: &Path,
) -> Result<(PathBuf, Swapped, Guards), Outcome> {
    let Some(upgrade) = req.upgrade.clone() else {
        return Err(Outcome::Failed(
            "generation upgrades are not configured".into(),
        ));
    };
    let rel = rel_of(&upgrade.library, cbz).unwrap_or_default();
    if upgrade.judge(cbz, &rel).1 == Verdict::Edited {
        return upgrade
            .install_for_edited(cbz, &req.result, req.stamp)
            .map(|(p, held)| (p, Swapped::EditedMainLayer, held));
    }
    match upgrade.swap_install(cbz, Install::Generated(&req.result, req.stamp)) {
        Ok((p, held)) => Ok((p, Swapped::Main, held)),
        Err(e) if e.archive_gone => Err(Outcome::Discarded),
        // The census judged the main from its kept facts; its bytes, read under its
        // lock, are a person's text now: the result goes beside it, as for any EDITED
        // main (judged again there, under both locks).
        Err(e) if e.edited => upgrade
            .install_for_edited(cbz, &req.result, req.stamp)
            .map(|(p, held)| (p, Swapped::EditedMainLayer, held)),
        // The cloud store cannot take it now (this Bunko is still claiming the library,
        // say): not a failure of the volume; the job goes back to the queue, as a plain
        // install's does.
        Err(e) if e.refused => Err(Outcome::Held(e.text)),
        Err(e) => Err(e.locked.unwrap_or(Outcome::Failed(e.text))),
    }
}

impl super::sched::Scheduler {
    /// The census probe the walk uses, when upgrades are enabled.
    pub fn upgrade_probe(&self) -> Option<Arc<Upgrade>> {
        let up = self.deps.upgrade.clone()?;
        let enabled = up.config.lock().enabled;
        enabled.then_some(up)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use super::*;

    #[test]
    fn recipes() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("a.mokuro");
        std::fs::write(&legacy, r#"{"version":"0.2.1","pages":[]}"#).unwrap();
        assert_eq!(classify(&legacy, None).family, LEGACY);
        let composed = dir.path().join("b.mokuro");
        std::fs::write(&composed, r#"{"version":"0.2.5","ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga","patch_budget":512},"pages":[]}"#).unwrap();
        let r = classify(&composed, None);
        assert!(r.matches(&("hayai-nova".into(), "ppocr-manga".into(), Some(512))));
        let junk = dir.path().join("c.mokuro");
        std::fs::write(&junk, b"nope").unwrap();
        assert_eq!(classify(&junk, None).family, UNKNOWN);
        // A leading BOM (rule 2) hides neither the stamp nor the recipe.
        let bom = dir.path().join("d.mokuro");
        let stamped = r#"{"ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga","patch_budget":512},"pages":[]}"#;
        std::fs::write(&bom, format!("\u{feff}{stamped}")).unwrap();
        assert!(classify(&bom, None).matches(&(
            "hayai-nova".into(),
            "ppocr-manga".into(),
            Some(512)
        )));
        let bytes = std::fs::read(&bom).unwrap();
        assert!(classify_bytes(&bytes, None).matches(&(
            "hayai-nova".into(),
            "ppocr-manga".into(),
            Some(512)
        )));
        let data: Value = serde_json::from_slice(strip_bom(&bytes)).unwrap();
        assert_eq!(stamp_id(&data).as_deref(), Some("hayai-nova"));
    }

    /// Provenance precedence: `edited` wins over everything; a revision reads off the
    /// block (1 when absent), also when a provenance row names the recipe.
    #[test]
    fn recipes_carry_revision_and_edited() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let target = (
            "hayai-nova".to_string(),
            "ppocr-manga".to_string(),
            Some(512),
        );
        let block =
            r#""ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga","patch_budget":512"#;
        let old = write("a.mokuro", &format!(r#"{{{block}}},"pages":[]}}"#));
        let r = classify(&old, None);
        assert_eq!((r.revision, r.edited), (1, false));
        assert!(r.is_current(&target, 1));
        assert!(
            !r.is_current(&target, 2),
            "a newer registry revision outdates it"
        );
        let two = write(
            "b.mokuro",
            &format!(r#"{{{block},"revision":2}},"pages":[]}}"#),
        );
        assert_eq!(classify(&two, None).revision, 2);
        let row = bunko_db::OcrSidecar {
            engine: Some("hayai-nova".into()),
            detector: Some("ppocr-manga".into()),
            ..Default::default()
        };
        assert_eq!(
            classify(&two, Some(&row)).revision,
            2,
            "the row names no revision"
        );
        let edited = write(
            "c.mokuro",
            &format!(r#"{{{block},"revision":2}},"edited":{{"by":"mokuro-reader"}},"pages":[]}}"#),
        );
        for r in [classify(&edited, None), classify(&edited, Some(&row))] {
            assert!(r.edited);
            assert_eq!(r.family, EDITED);
            assert!(!r.matches(&target));
        }
    }

    /// The `preserved` block is no part of the schema any more (owner decision,
    /// 2026-11-01): a stray one is ignored, and the file classifies by its other
    /// blocks (EDITED, then GENERATED, then LEGACY).
    #[test]
    fn a_stray_preserved_block_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let stray = r#""preserved":{"by":"mokuro-bunko","sha256":"00"}"#;
        let legacy = write(
            "a.mokuro",
            &format!(r#"{{"version":"0.2.1",{stray},"pages":[]}}"#),
        );
        assert_eq!(classify(&legacy, None).family, LEGACY);
        let generated = write(
            "b.mokuro",
            &format!(
                r#"{{"version":"0.2.5",{stray},"ocr_engine":{{"id":"hayai-nova","detector":"ppocr-manga"}},"pages":[]}}"#
            ),
        );
        let r = classify(&generated, None);
        assert_eq!((r.family.as_str(), r.edited), ("hayai-nova", false));
        let edited = write(
            "c.mokuro",
            &format!(
                r#"{{"version":"0.2.1",{stray},"edited":{{"by":"mokuro-reader"}},"pages":[]}}"#
            ),
        );
        let r = classify(&edited, None);
        assert!(r.edited);
        assert_eq!(r.family, EDITED);
        assert_eq!(r.under.as_deref().map(|u| u.family.as_str()), Some(LEGACY));
        let nothing_else = write("d.mokuro", &format!(r#"{{{stray},"pages":[]}}"#));
        assert_eq!(classify(&nothing_else, None).family, UNKNOWN);
    }

    /// Rule 2: suffixes, stems and ids read on the fold, all-digit ids; a file another
    /// archive (any extension) owns is never this volume's layer.
    #[test]
    fn layer_files_follow_rule_2() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in [
            "Vol 1.cbz",
            "Vol 1.5.zip",
            "Vol 1.5.mokuro",
            "Vol 1.2024.mokuro",
            "vol 1.gcv.MOKURO",
            "Vol 1.hayai.mokuro.gz",
            "Vol 1.Upper.mokuro",
        ] {
            std::fs::write(d.join(n), b"{}").unwrap();
        }
        let layers = Upgrade::layer_files(&d.join("Vol 1.cbz"));
        assert_eq!(
            layers,
            [
                d.join("Vol 1.2024.mokuro"),
                d.join("Vol 1.Upper.mokuro"),
                d.join("vol 1.gcv.MOKURO")
            ]
        );
        let ids: Vec<Option<String>> = layers.iter().map(|l| Upgrade::layer_id(l)).collect();
        assert_eq!(
            ids,
            [
                Some("2024".into()),
                Some("upper".into()),
                Some("gcv".into())
            ]
        );
    }

    /// Review Focus 5 (O2): precision is provenance, never identity. A nar-small sidecar
    /// read at fp16 (a row switched to fp16, or an `auto-accuracy` row on a GPU) is as
    /// current as one read at fp32: nothing is re-read.
    #[test]
    fn fp16_is_provenance_not_identity() {
        let tmp = tempfile::tempdir().unwrap();
        for p in ["fp32", "fp16"] {
            let f = tmp.path().join(format!("{p}.mokuro"));
            std::fs::write(&f, format!(r#"{{"version":"0.2.1","ocr_engine":{{"id":"nar-small","revision":2,"detector":"animetext-blocks","precision":"{p}"}},"pages":[]}}"#)).unwrap();
            let r = classify(&f, None);
            assert!(
                r.is_current(&("nar-small".into(), "animetext-blocks".into(), None), 2),
                "{p}"
            );
        }
    }
}
