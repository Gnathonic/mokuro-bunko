//! The processor protocol, version 3 (mokuro-bunko 0.7).
//!
//! One vocabulary serves both the in-process local processor (over channels) and remote
//! processors (over HTTP). See `docs/rust-port/PROTOCOL.md` for the transport.
//!
//! Remote transport summary:
//! * `POST /_processor/register` — [`RegisterRequest`] → [`RegisterReply`]; a protocol
//!   mismatch answers 400 with [`ProtocolMismatch`] (the setup wizard probes with
//!   `protocol: 0`).
//! * `GET /_processor/{pid}/socket` — a WebSocket. Library → processor text frames are
//!   [`Op`]s, processor → library text frames are [`Event`]s, one JSON object per frame.
//! * `PUT /_processor/{pid}/results/{sid}/{claim}` — the finished sidecar's bytes, sent
//!   before the claim's `volume_done` (which carries the same sha256).
//! * Archives are fetched with ordinary authenticated `GET`s of the library's file URLs
//!   (`Range` / `If-Range` against a strong `ETag`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const PROTOCOL_VERSION: u32 = 3;
pub const PROCESSOR_ROOT: &str = "/_processor";
pub const ARCHIVES_ROOT: &str = "/mokuro-reader/";

/// The library pings the socket this often; the processor must answer (WebSocket pong
/// or any event).
pub const HEARTBEAT_SECONDS: u64 = 15;
/// No frame at all from a processor for this long means it is gone (not busy).
pub const SILENCE_SECONDS: u64 = 30;
/// Re-check the processor's account (disabled / re-roled / new password) this often.
pub const ACCOUNT_RECHECK_SECONDS: u64 = 15;
/// Claims a session may hold at once (scheduler lookahead).
pub const MAX_OUTSTANDING_VOLUMES: usize = 2;
pub const MAX_SESSIONS_PER_PROCESSOR: u32 = 16;
pub const MAX_ENTRIES_PER_ACCOUNT: usize = 4;
pub const MAX_PROCESSOR_NAME: usize = 64;
pub const MAX_REGISTER_BODY_BYTES: usize = 256 * 1024;
pub const MAX_IDENTITY_BYTES: usize = 16 * 1024;
/// Largest sidecar a processor may upload.
pub const MAX_RESULT_BYTES: u64 = 256 * 1024 * 1024;
/// A runner silent this long is wedged.
pub const SESSION_WEDGE_SECONDS: u64 = 600;

/// Header carrying the lowercase hex sha256 of an uploaded result body.
pub const HEADER_RESULT_SHA256: &str = "x-mokuro-sha256";
/// Header carrying the sidecar file name of an uploaded result.
pub const HEADER_RESULT_NAME: &str = "x-mokuro-sidecar-name";
/// The file a claim's finished sidecar is held in on its way to the library: in the
/// processor's claim folder and in the library's `.processing/<sid>/<claim>/`. Never the
/// volume's own sidecar name, which may hold characters another OS refuses in a file
/// name (`? : * " < > |`) or be a Windows device name (`CON.mokuro`); that name travels
/// only in [`HEADER_RESULT_NAME`] and the volume op, and is compared, never joined.
pub const RESULT_FILE: &str = "result.mokuro";

/// Ids that become file names: `[A-Za-z0-9_-]{1,64}`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// --- registration ---------------------------------------------------------------------

/// Page formats the OCR learned after 0.7.0, each with the first release that reads it.
/// Every other page the library counts, every 0.7 processor reads. The library offers a
/// processor only volumes its release reads (it registers with its version).
pub const PAGE_FORMATS_SINCE: &[(&str, &str)] = &[(".jxl", "0.7.5")];

/// Whether release `version` reads pages ending in `suffix` (with the dot, any case). A
/// version that does not parse is judged the oldest: only the 0.7.0 formats.
pub fn release_reads_page(version: &str, suffix: &str) -> bool {
    let suffix = suffix.to_ascii_lowercase();
    let Some((_, since)) = PAGE_FORMATS_SINCE.iter().find(|(s, _)| *s == suffix) else {
        return true;
    };
    let parse = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v')).ok();
    match (parse(version), parse(since)) {
        (Some(v), Some(since)) => v.cmp_precedence(&since).is_ge(),
        _ => false,
    }
}

/// Whether release `version` reads every page format this build knows (then no volume
/// needs looking into before it is offered).
pub fn release_reads_every_page_format(version: &str) -> bool {
    PAGE_FORMATS_SINCE
        .iter()
        .all(|(suffix, _)| release_reads_page(version, suffix))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    #[serde(default)]
    pub cpu: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    /// Execution provider in use: `cpu`, `cuda`, `directml`, `coreml`, ...
    #[serde(default)]
    pub backend: String,
    /// mokuro-bunko version of the processor.
    #[serde(default)]
    pub version: String,
    /// Build identity (version + git sha + onnxruntime version), recorded in provenance.
    #[serde(default)]
    pub runner_build: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<u32>,
    /// The machine's memory in MiB (0.8 addition; None: not reported). The admin panel
    /// warns when an OCR layer needs more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// The memory of the card `auto` puts a model on, in MiB (0.8 addition; None: no
    /// card, or not reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_memory_mb: Option<u64>,
    /// The benchmark modes beside the full search this processor runs (0.8 addition):
    /// [`BENCH_QUICK`] for the quick first estimate. A library asks for a mode only
    /// from a processor that names it here; an older processor names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bench_modes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Device {
    /// `cpu` or `gpu:<n>`.
    pub id: String,
    pub label: String,
    /// Precisions this device runs: subset of `fp32`, `fp16`, `bf16`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<String>,
    /// The execution provider behind a GPU id (`cuda`, `directml`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The device's architecture (`sm_89`, `gfx1030`, `x86_64`): with `provider` it
    /// decides which formats the auto precision modes take there
    /// (`bunko_sched::precision::bf16_native`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// A format that only some engines run on this device → those engines: a
    /// backend-qualified one (`fp32@ncnn`) or a plain one (`bf16` that only hayai-nova
    /// has packages for, `fp32` on a GPU with no nar-small package). A format not listed
    /// runs every engine.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub format_engines: BTreeMap<String, Vec<String>>,
}

/// What a processor can run. Empty `engines` means "still installing" (models
/// downloading) and matches no row.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub engines: Vec<String>,
    #[serde(default)]
    pub detectors: Vec<String>,
    #[serde(default)]
    pub devices: Vec<Device>,
    /// Engine -> the output revision this processor's build of it writes
    /// (`ocr_engine.revision`; 0.8 addition). An engine not listed, as from every older
    /// processor, counts as revision 1 ([`Catalog::engine_revision`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub engine_revisions: BTreeMap<String, u32>,
}

impl Catalog {
    /// The revision this processor announces for `engine` (1 when it announces none).
    pub fn engine_revision(&self, engine: &str) -> u32 {
        self.engine_revisions.get(engine).copied().unwrap_or(1)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub protocol: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_name: Option<String>,
    #[serde(default)]
    pub host: HostInfo,
    #[serde(default)]
    pub catalog: Catalog,
    #[serde(default = "one")]
    pub max_sessions: u32,
    /// The processor's own pause at registration (0.7 v3 addition, optional): a paused
    /// processor is offered no work from its first frame on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<Availability>,
}

/// A processor's own pause (GUI.md §3). The library stops offering work to a paused
/// processor and shows "paused until …"; an admin can see it but not override it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    pub paused: bool,
    /// When the pause lifts by itself (RFC 3339), if it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// `user`, `schedule`, `update` (its automatic update waits for the running
    /// volume), `installing` (its OCR backend is still installing: it takes no work
    /// until that is done; [`Availability::INSTALLING`]), `no-ocr` (its OCR does not
    /// start: `install.message` says why; 0.8, [`Availability::NO_OCR`]) or `replacing`
    /// (its OCR worker is being replaced; 0.8, [`Availability::REPLACING`]). An older
    /// library reads one it does not know as a pause by the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How far the processor's OCR backend install is (0.7 addition, optional): set
    /// while one runs, whatever the reason of the pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<OcrInstall>,
}

impl Availability {
    /// `reason` of a processor that is installing its OCR backend.
    pub const INSTALLING: &'static str = "installing";

    /// `reason` of a processor whose OCR does not start.
    pub const NO_OCR: &'static str = "no-ocr";

    /// `reason` of a machine whose OCR worker is being replaced by a new one: it finishes
    /// what it reads, and takes work again in a moment. Nobody's pause and no error; and
    /// a worker that fails meanwhile has failed as at any other time.
    pub const REPLACING: &'static str = "replacing";

    /// The `fatal` of a benchmark refused because of [`Self::REPLACING`]: nothing of it
    /// ran, and the library keeps it for the new worker, whatever pause it hears of next.
    pub const REPLACING_REFUSAL: &'static str = "this processor is replacing its OCR worker";

    /// Not available because its OCR does not start, for `error`; `needs_owner`: it will
    /// not by itself.
    pub fn no_ocr(error: impl Into<String>, needs_owner: bool) -> Availability {
        Availability {
            paused: true,
            until: None,
            reason: Some(Self::NO_OCR.into()),
            install: Some(OcrInstall {
                state: OcrInstall::FAILED.into(),
                stage: OcrInstall::FAILED.into(),
                message: Some(error.into()),
                needs_owner,
                ..OcrInstall::default()
            }),
        }
    }

    /// Not available because its OCR does not start, and why.
    pub fn no_ocr_reason(&self) -> Option<&str> {
        (self.paused && self.reason.as_deref() == Some(Self::NO_OCR)).then(|| {
            self.install
                .as_ref()
                .and_then(|i| i.message.as_deref())
                .unwrap_or("it does not say why")
        })
    }

    /// Not available while its OCR backend installs.
    pub fn installing(install: OcrInstall) -> Availability {
        Availability {
            paused: true,
            until: None,
            reason: Some(Self::INSTALLING.into()),
            install: Some(install),
        }
    }

    /// Not available only because its OCR worker is being replaced.
    pub fn is_replacing(&self) -> bool {
        self.paused && self.reason.as_deref() == Some(Self::REPLACING)
    }

    /// Paused only because its OCR backend is installing.
    pub fn is_installing(&self) -> bool {
        self.paused && self.reason.as_deref() == Some(Self::INSTALLING)
    }
}

/// Where a machine's background OCR backend install stands (0.7): the pack for its
/// GPU (or the CPU) and the models, downloaded while it already serves. Shown by the
/// control API (`status.install`), the admin panel and, for a processor, the library's
/// processor list (`availability.install`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrInstall {
    /// `running`, `done`, `failed`, or `missing` (needed, but automatic installs are
    /// off: it waits for its owner).
    pub state: String,
    /// What it is doing: `checking`, `waiting` (another install on this machine holds
    /// the lock), `downloading` (the backend pack), `unpacking`, `libraries` (NVIDIA's
    /// CUDA libraries), `models`, `done`, `failed`.
    #[serde(default)]
    pub stage: String,
    /// Of the stage (0-100), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// The pack variant (`cpu`, `cu130`, `rocm7.1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// The pack (`mokuro-bunko-backend-0.7.0-linux-x64-cu130.tar.zst`, or its name once
    /// installed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<String>,
    /// The latest line (what is downloading, or what went wrong).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// A failure retrying alone will not fix (driver too old, no space, ...).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_owner: bool,
    /// What the owner should do, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// When this install began, or ended (RFC 3339, UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Each part of the install on its own (0.8): the backend pack, each model's files,
    /// then the check that the engines start. Empty from an older instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<InstallPart>,
}

/// One part of an OCR install ([`OcrInstall::parts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPart {
    /// `pack`, `model:<engine or detector>`, `check`.
    pub id: String,
    /// What it is, for a person (`the CPU backend pack`, `hayai-nova`).
    pub label: String,
    /// `waiting`, `running`, `done`, `failed`.
    pub state: String,
    /// What it is doing now: the pack's `checking`, `waiting` (another install holds the
    /// lock), `downloading`, `unpacking` (unpacked and verified file by file),
    /// `libraries`; a model's `downloading`; the check's `loading`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_bytes: Option<u64>,
    /// Its size, when known (before it starts too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// The latest line (what is downloading, what went wrong, what was already there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// When it started and when it ended (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
}

impl InstallPart {
    pub const WAITING: &'static str = "waiting";
    pub const RUNNING: &'static str = "running";
    pub const DONE: &'static str = "done";
    pub const FAILED: &'static str = "failed";
}

impl OcrInstall {
    pub const RUNNING: &'static str = "running";
    pub const DONE: &'static str = "done";
    pub const FAILED: &'static str = "failed";
    pub const MISSING: &'static str = "missing";

    pub fn running(&self) -> bool {
        self.state == Self::RUNNING
    }

    pub fn failed(&self) -> bool {
        self.state == Self::FAILED
    }

    /// `installing OCR backend: 42%` / `... (downloading)` / `OCR backend install failed: ...`:
    /// one line for a list.
    pub fn summary(&self) -> String {
        match self.state.as_str() {
            Self::FAILED => format!(
                "OCR backend install failed{}",
                self.message
                    .as_deref()
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default()
            ),
            Self::DONE => "OCR backend installed".into(),
            Self::MISSING => "OCR backend not installed".into(),
            _ => {
                let what = match self.stage.as_str() {
                    "models" => "installing OCR models",
                    "check" => "checking that the OCR engines start",
                    "waiting" => "waiting for another OCR install",
                    _ => "installing OCR backend",
                };
                match self.percent {
                    Some(p) => format!("{what}: {}%", p.min(100)),
                    None if self.stage.is_empty() => what.to_string(),
                    None => format!("{what} ({})", self.stage),
                }
            }
        }
    }
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisterReply {
    pub protocol: u32,
    pub processor_id: String,
    /// WebSocket path, e.g. `/_processor/<pid>/socket`.
    pub socket: String,
    /// Upload path template with literal `{sid}` and `{claim}` placeholders.
    pub results: String,
    pub archives: String,
    /// The library's version, for the processor's log and update hints.
    pub version: String,
    /// Set when the processor's `host.version` differs from the library's (0.7 v3
    /// addition, optional): the trigger for a processor's opt-in automatic update
    /// (`auto_update`). Older processors ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_mismatch: Option<VersionMismatch>,
    /// The engines the library's enabled generations run, each with its precision mode
    /// (0.7 v3 addition, optional): the models a processor downloads ahead of work.
    /// None: a library that does not say (the processor fetches every engine's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engines: Option<Vec<EngineWant>>,
}

/// One engine a library runs (`RegisterReply.engines`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineWant {
    pub engine: String,
    /// The generation's precision mode (`auto-accuracy`, `fp32`, ...).
    pub precision: String,
    /// The generation's detector when it is not the default one (0.8 addition,
    /// optional): a block detector's compiled package is fetched ahead of work too.
    /// Older processors ignore it; None from an older library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
}

/// `RegisterReply.version_mismatch`: the library's verdict on the processor's version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionMismatch {
    /// The library's version (what a processor updates to).
    pub library_version: String,
    /// The processor's version as it registered.
    pub processor_version: String,
    /// `library_newer`, `library_older`, or `unknown` (a version that does not parse).
    pub relation: String,
}

impl VersionMismatch {
    pub const LIBRARY_NEWER: &'static str = "library_newer";
    pub const LIBRARY_OLDER: &'static str = "library_older";
    pub const UNKNOWN: &'static str = "unknown";

    /// The library's verdict for `processor` against `library` (None: the same version).
    /// Versions compare as semver precedence (a leading `v` ignored, build metadata
    /// too); anything else is `unknown`.
    pub fn between(library: &str, processor: &str) -> Option<VersionMismatch> {
        let parse = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v')).ok();
        let relation = match (parse(library), parse(processor)) {
            (Some(l), Some(p)) if l.cmp_precedence(&p).is_eq() => return None,
            (Some(l), Some(p)) if l.cmp_precedence(&p).is_gt() => Self::LIBRARY_NEWER,
            (Some(_), Some(_)) => Self::LIBRARY_OLDER,
            _ if library.trim() == processor.trim() => return None,
            _ => Self::UNKNOWN,
        };
        Some(VersionMismatch {
            library_version: library.to_string(),
            processor_version: processor.to_string(),
            relation: relation.to_string(),
        })
    }

    pub fn library_newer(&self) -> bool {
        self.relation == Self::LIBRARY_NEWER
    }
}

/// `update_status`: where a processor's automatic update stands (0.7 v3 addition).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReport {
    /// `idle`, `waiting` (draining before it), `downloading`, `installing`,
    /// `restarting`, `failed`, `blocked` (needs its owner), `off` (auto_update off).
    pub state: String,
    /// The version it is updating to (or would).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// What went wrong / what its owner must do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The exact fix, when the owner must act.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// 400 body when `protocol` does not match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProtocolMismatch {
    pub error: String,
    pub protocols: Vec<u32>,
    pub version: String,
}

// --- the recipe a session runs -----------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolsSpec {
    #[serde(default)]
    pub stage_workers: BTreeMap<String, u32>,
    #[serde(default)]
    pub queue_capacity: BTreeMap<String, u32>,
    #[serde(default)]
    pub stage_device: BTreeMap<String, String>,
}

/// A generation row as one machine should run it (pools and precision pick resolved
/// for that machine). Mirrors `bunko_core::generations::Generation::to_value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowSpec {
    pub id: String,
    pub name: String,
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
    #[serde(default = "default_patch_budget")]
    pub patch_budget: u32,
    #[serde(default = "default_precision")]
    pub precision: String,
    #[serde(default)]
    pub pools: PoolsSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision_pick: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub precision_why: String,
    #[serde(default)]
    pub primary: bool,
}

fn default_patch_budget() -> u32 {
    512
}
fn default_precision() -> String {
    "auto-accuracy".to_string()
}

// --- ops: library → processor ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeOp {
    pub sid: String,
    pub claim: String,
    /// URL path of the archive (archives root + library-relative posix path, not
    /// percent-encoded), or a local filesystem path for the in-process processor.
    pub archive: String,
    /// The file name the library expects the result under.
    pub sidecar_name: String,
    pub title: String,
    pub volume_title: String,
    #[serde(default)]
    pub title_uuid: Option<String>,
    #[serde(default)]
    pub volume_uuid: Option<String>,
    /// Library's `st_size` at claim time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Library's strong ETag at claim time: for `If-Range`, and to match a copy kept
    /// for this archive ([`VolumeOp::keep_archive`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// More jobs of this archive follow on this processor (the library takes work by
    /// volume): keep the copy after this claim ends, for a later claim of the same
    /// archive, size and `etag`. Older processors ignore it and download each claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_archive: bool,
    /// The archives (`archive` paths) whose copies this processor should go on keeping
    /// (the volumes the library runs on it by volume; empty by generation). A copy kept
    /// of any other archive is dropped on receipt. This library sends it on every remote
    /// volume op; None (an older library) says nothing. The library may wait hours for
    /// a volume's next job (a storage hold, a benchmark), and only it knows when the
    /// copy is no longer wanted: a processor drops a kept copy on its own only once it
    /// has waited 6 hours with no job of it. Older processors ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_archives: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    OpenSession {
        sid: String,
        generation: RowSpec,
    },
    Volume(VolumeOp),
    /// Cancel a claim (nothing is recorded for it) or, with no claim, the whole session.
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bid: Option<String>,
    },
    /// Finish what was accepted, abandon downloads, then end the session (`exit`).
    CloseSession {
        sid: String,
    },
    Bench(BenchOp),
    Heartbeat,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchOp {
    pub bid: String,
    pub spec: RowSpec,
    /// URL path of the packed sample archive.
    pub sample: String,
    pub pages: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub precision_only: bool,
    /// The search's time budget in seconds, when the library bounds it below the
    /// processor's own (a benchmark that volumes wait for). Past it no trial starts and
    /// the best measured so far is the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_seconds: Option<f64>,
    /// The `bench_done` evidence this library checks before it stores a result
    /// ([`BENCH_EVIDENCE`]); 0: a library that predates the check, which stores every
    /// `bench_done` as a finished search. To such a library a processor never says
    /// `bench_done` for a search it did not finish: it says `fatal` with the reason, so
    /// the library keeps what it had.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub evidence: u32,
    /// None: the full search. [`BENCH_QUICK`]: one baseline at the settings the row runs
    /// with now, measured on one short window, for a first estimate that decides
    /// nothing (its `bench_done` says `outcome` `estimate`). Sent only to a processor
    /// whose `HostInfo.bench_modes` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// `BenchOp.mode` of the quick first estimate, and the `HostInfo.bench_modes` word of a
/// processor that runs it.
pub const BENCH_QUICK: &str = "quick";

/// The version of the benchmark evidence a library verifies (`BenchOp.evidence`): a
/// `bench_done` says its `outcome` (`complete` or `incomplete`), its `reason`, its
/// `coverage` of each phase and the measured window, and every decision it names rests
/// on `bench_trial`s the library recorded. A later version (a quick estimate beside the
/// full search) raises it.
pub const BENCH_EVIDENCE: u32 = 1;

fn is_zero(n: &u32) -> bool {
    *n == 0
}

// --- events: processor → library ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Models loaded; the session accepts volumes.
    Ready {
        sid: String,
        startup_seconds: f64,
        #[serde(default)]
        weights: BTreeMap<String, String>,
        #[serde(default)]
        stage_workers: BTreeMap<String, u32>,
        #[serde(default)]
        queue_capacity: BTreeMap<String, u32>,
        #[serde(default)]
        stage_device: BTreeMap<String, String>,
        #[serde(default)]
        pipeline: String,
        /// The precision actually used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<String>,
    },
    Fatal {
        sid: String,
        error: String,
    },
    /// Its runner was never started, so nothing the session holds was read: no more is
    /// handed to it, and no volume is blamed.
    SpawnFailed {
        sid: String,
        error: String,
    },
    /// Always the session's last event, exactly once.
    Exit {
        sid: String,
        #[serde(default)]
        returncode: Option<i32>,
        /// The claims its runner had and did not finish (0.8): only these may be blamed
        /// for the end. Whatever else the library still counts in the session, sent
        /// before the end or crossing it, was read by nobody and goes back unrecorded.
        /// None: not said (an older processor; a session that never got ready, which
        /// answers for all it was given). Older libraries ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unfinished: Option<Vec<String>>,
    },
    VolumeStarted {
        sid: String,
        id: String,
        pages: u32,
    },
    Page {
        sid: String,
        id: String,
        done: u32,
        total: u32,
    },
    Stats {
        sid: String,
        pipeline: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cpu_pressure: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        other_cpu: Option<f64>,
    },
    VolumeDone {
        sid: String,
        id: String,
        pages: u32,
        #[serde(default)]
        failed_pages: u32,
        seconds: f64,
        #[serde(default)]
        stats: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cpu_pressure: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        other_cpu: Option<f64>,
        /// sha256 of the uploaded sidecar (remote) — must match the result upload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sidecar_sha256: Option<String>,
    },
    VolumeFailed {
        sid: String,
        id: String,
        error: String,
    },
    /// Download progress (`downloading` / `retrying` / `restarting`) or `ready` once the
    /// verified archive is handed to the pipeline.
    Fetch {
        sid: String,
        id: String,
        state: String,
        #[serde(flatten)]
        detail: BTreeMap<String, Value>,
    },
    /// A claim that never reached the pipeline; never a failure of the volume.
    VolumeReturned {
        sid: String,
        id: String,
        class: String,
        error: String,
        #[serde(flatten)]
        detail: BTreeMap<String, Value>,
    },
    /// The models are loaded and warmed up (`startup_seconds`, `model_load_seconds`,
    /// `min_window_seconds`, `pages`, `tunable`, `max_trials`, `stage_keys`,
    /// `stage_device`). Bench details keep their keys in the order they were written
    /// (0.5.2's dict order), hence `Map` rather than `BTreeMap`.
    BenchReady {
        bid: String,
        #[serde(flatten)]
        detail: Map<String, Value>,
    },
    BenchProgress {
        bid: String,
        #[serde(flatten)]
        detail: Map<String, Value>,
    },
    BenchTrial {
        bid: String,
        #[serde(flatten)]
        detail: Map<String, Value>,
    },
    BenchDone {
        bid: String,
        #[serde(flatten)]
        detail: Map<String, Value>,
    },
    /// Catalog changed (models finished downloading, device lost).
    Catalog {
        catalog: Catalog,
    },
    /// The processor paused or resumed itself (0.7 v3 addition). Paused: no new
    /// sessions or volumes are offered; open sessions drain and close.
    Availability(Availability),
    /// Claims the processor gives back because it paused (0.7 v3 addition): they go
    /// back to the queue at once and no failure is recorded. Nothing more is said
    /// about them.
    Released {
        claims: Vec<String>,
    },
    /// Where the processor's automatic update stands (0.7 v3 addition): shown in the
    /// admin's processor list. Older libraries log and drop it.
    UpdateStatus(UpdateReport),
    Ping,
}

impl Event {
    pub fn sid(&self) -> Option<&str> {
        match self {
            Event::Ready { sid, .. }
            | Event::Fatal { sid, .. }
            | Event::SpawnFailed { sid, .. }
            | Event::Exit { sid, .. }
            | Event::VolumeStarted { sid, .. }
            | Event::Page { sid, .. }
            | Event::Stats { sid, .. }
            | Event::VolumeDone { sid, .. }
            | Event::VolumeFailed { sid, .. }
            | Event::Fetch { sid, .. }
            | Event::VolumeReturned { sid, .. } => Some(sid),
            _ => None,
        }
    }

    /// The claim a per-volume event is about.
    pub fn claim(&self) -> Option<&str> {
        match self {
            Event::VolumeStarted { id, .. }
            | Event::Page { id, .. }
            | Event::VolumeDone { id, .. }
            | Event::VolumeFailed { id, .. }
            | Event::Fetch { id, .. }
            | Event::VolumeReturned { id, .. } => Some(id),
            _ => None,
        }
    }
}

/// Classes of a returned claim (`volume_returned.class`).
pub mod return_class {
    pub const STALLED: &str = "stalled";
    pub const DIFFERS: &str = "differs";
    pub const CHANGED: &str = "changed";
    pub const NO_RANGE: &str = "no_range";
    pub const MISMATCH: &str = "mismatch";
    pub const MISSING: &str = "missing";
    pub const REJECTED: &str = "rejected";
    pub const NO_ROOM: &str = "no_room";
    pub const LOCAL: &str = "local";
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an older library reads: a pause, with a reason that is any text to it.
    #[test]
    fn a_replacement_is_a_pause_on_the_wire() {
        let said = Event::Availability(Availability {
            paused: true,
            reason: Some(Availability::REPLACING.into()),
            ..Default::default()
        });
        let wire = serde_json::to_value(&said).unwrap();
        assert_eq!(wire["event"], "availability");
        assert_eq!(wire["paused"], true);
        assert_eq!(wire["reason"], "replacing");
        let Event::Availability(heard) = serde_json::from_value(wire).unwrap() else {
            panic!("another event");
        };
        assert!(heard.is_replacing());
        assert!(!Availability::default().is_replacing());
    }

    #[test]
    fn page_formats_by_release() {
        // What every 0.7 processor reads.
        for v in ["0.7.0", "0.7.4", "", "not a version"] {
            assert!(release_reads_page(v, ".png"), "{v:?}");
            assert!(release_reads_page(v, ".avif"), "{v:?}");
        }
        // JPEG XL from 0.7.5 on; a version that does not parse is the oldest.
        assert!(!release_reads_page("0.7.4", ".jxl"));
        assert!(!release_reads_page("v0.7.4", ".jxl"));
        assert!(!release_reads_page("", ".jxl"));
        assert!(!release_reads_page("0.7.5-beta.1", ".jxl"));
        assert!(release_reads_page("0.7.5", ".jxl"));
        assert!(release_reads_page("v0.7.6+abc", ".jxl"));
        assert!(release_reads_page("0.8.0", ".jxl"));
        assert!(release_reads_page("0.7.5", ".JXL"));
        assert!(release_reads_every_page_format("0.7.5"));
        assert!(!release_reads_every_page_format("0.7.4"));
    }

    #[test]
    fn op_shapes() {
        let op = Op::Volume(VolumeOp {
            sid: "s1".into(),
            claim: "v1".into(),
            archive: "/mokuro-reader/A/B.cbz".into(),
            sidecar_name: "B.mokuro".into(),
            title: "A".into(),
            volume_title: "B".into(),
            title_uuid: None,
            volume_uuid: Some("u".into()),
            size: Some(3),
            etag: None,
            keep_archive: false,
            kept_archives: None,
        });
        let text = serde_json::to_string(&op).unwrap();
        assert!(text.starts_with(r#"{"op":"volume","sid":"s1""#), "{text}");
        let back: Op = serde_json::from_str(&text).unwrap();
        assert_eq!(back, op);
        let hb: Op = serde_json::from_str(r#"{"op":"heartbeat"}"#).unwrap();
        assert_eq!(hb, Op::Heartbeat);
    }

    /// An older library sends no `keep_archive`, and a `false` one is not written, so
    /// an older processor reads exactly what it read before.
    #[test]
    fn volume_op_keep_archive_defaults_false_and_is_omitted() {
        let text = r#"{"op":"volume","sid":"s","claim":"v1","archive":"/a.cbz","sidecar_name":"a.mokuro","title":"A","volume_title":"a"}"#;
        let Op::Volume(mut op) = serde_json::from_str::<Op>(text).unwrap() else {
            panic!("not a volume op");
        };
        assert!(!op.keep_archive);
        assert!(!serde_json::to_string(&op).unwrap().contains("keep_archive"));
        op.keep_archive = true;
        op.etag = Some("\"1.0-3\"".into());
        let sent = serde_json::to_string(&op).unwrap();
        assert!(sent.contains(r#""keep_archive":true"#), "{sent}");
        assert_eq!(serde_json::from_str::<VolumeOp>(&sent).unwrap(), op);
    }

    #[test]
    fn installing_availability() {
        let mut i = OcrInstall {
            state: OcrInstall::RUNNING.into(),
            stage: "downloading".into(),
            percent: Some(42),
            done_bytes: Some(416),
            total_bytes: Some(1000),
            variant: Some("cu130".into()),
            ..OcrInstall::default()
        };
        let a = Availability::installing(i.clone());
        assert!(a.paused && a.is_installing());
        let text = serde_json::to_string(&Event::Availability(a.clone())).unwrap();
        assert!(text.contains(r#""reason":"installing""#), "{text}");
        assert!(
            text.contains(r#""install":{"state":"running","stage":"downloading""#),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<Event>(&text).unwrap(),
            Event::Availability(a)
        );
        assert_eq!(i.summary(), "installing OCR backend: 42%");
        i.stage = "models".into();
        i.percent = None;
        assert_eq!(i.summary(), "installing OCR models (models)");
        i.state = OcrInstall::FAILED.into();
        i.message = Some("no space".into());
        assert_eq!(i.summary(), "OCR backend install failed: no space");
        // A user's pause is not an install.
        let user = Availability {
            paused: true,
            reason: Some("user".into()),
            ..Availability::default()
        };
        assert!(!user.is_installing());
        // An availability without `install` (0.7 betas) still reads.
        let old: Availability = serde_json::from_str(r#"{"paused":true,"reason":"user"}"#).unwrap();
        assert_eq!(old.install, None);
    }

    #[test]
    fn event_shapes() {
        let e: Event = serde_json::from_str(
            r#"{"event":"fetch","sid":"s","id":"v1","state":"ready","bytes":10,"crc32":"abcd1234"}"#,
        )
        .unwrap();
        assert_eq!(e.claim(), Some("v1"));
        match &e {
            Event::Fetch { detail, state, .. } => {
                assert_eq!(state, "ready");
                assert_eq!(detail["bytes"], 10);
            }
            _ => panic!(),
        }
        let p: Event = serde_json::from_str(r#"{"event":"ping"}"#).unwrap();
        assert_eq!(p, Event::Ping);
        let a = Event::Availability(Availability {
            paused: true,
            until: Some("2026-10-04T18:00:00Z".into()),
            reason: Some("user".into()),
            install: None,
        });
        let text = serde_json::to_string(&a).unwrap();
        assert_eq!(
            text,
            r#"{"event":"availability","paused":true,"until":"2026-10-04T18:00:00Z","reason":"user"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), a);
        let resumed: Event =
            serde_json::from_str(r#"{"event":"availability","paused":false}"#).unwrap();
        assert_eq!(resumed, Event::Availability(Availability::default()));
        let r: Event =
            serde_json::from_str(r#"{"event":"released","claims":["v1","v2"]}"#).unwrap();
        assert_eq!(
            r,
            Event::Released {
                claims: vec!["v1".into(), "v2".into()]
            }
        );
        assert_eq!(r.sid(), None);
        // A 0.7-alpha registration without `availability` still reads.
        let reg: RegisterRequest = serde_json::from_str(r#"{"protocol":3}"#).unwrap();
        assert_eq!(reg.availability, None);
        assert!(valid_id("v-12_a"));
        assert!(!valid_id("../x"));
        let u = Event::UpdateStatus(UpdateReport {
            state: "waiting".into(),
            version: Some("0.7.1".into()),
            message: None,
            action: None,
        });
        let text = serde_json::to_string(&u).unwrap();
        assert_eq!(
            text,
            r#"{"event":"update_status","state":"waiting","version":"0.7.1"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), u);
    }

    #[test]
    fn version_mismatch_verdicts() {
        assert_eq!(VersionMismatch::between("0.7.0", "0.7.0"), None);
        assert_eq!(VersionMismatch::between("v0.7.0", "0.7.0"), None);
        let newer = VersionMismatch::between("0.7.0-alpha.2", "0.7.0-alpha.1").unwrap();
        assert!(newer.library_newer());
        assert_eq!(newer.library_version, "0.7.0-alpha.2");
        assert_eq!(newer.processor_version, "0.7.0-alpha.1");
        assert!(
            VersionMismatch::between("0.7.0", "0.7.0-rc.1")
                .unwrap()
                .library_newer()
        );
        assert!(
            VersionMismatch::between("0.7.0-alpha.10", "0.7.0-alpha.9")
                .unwrap()
                .library_newer()
        );
        assert!(
            VersionMismatch::between("0.7.0-beta", "0.7.0-alpha.9")
                .unwrap()
                .library_newer()
        );
        let older = VersionMismatch::between("0.6.9", "0.7.0").unwrap();
        assert_eq!(older.relation, VersionMismatch::LIBRARY_OLDER);
        assert!(!older.library_newer());
        assert_eq!(
            VersionMismatch::between("0.7.0", "").unwrap().relation,
            VersionMismatch::UNKNOWN
        );
        // The wire: an old reply (no field) reads; a new one round-trips.
        let old: RegisterReply = serde_json::from_str(
            r#"{"protocol":3,"processor_id":"p","socket":"/s","results":"/r","archives":"/a","version":"0.7.0"}"#,
        )
        .unwrap();
        assert_eq!(old.version_mismatch, None);
        assert_eq!(old.engines, None);
        let reply = RegisterReply {
            version_mismatch: Some(newer.clone()),
            ..old
        };
        let text = serde_json::to_string(&reply).unwrap();
        assert!(
            text.contains(r#""version_mismatch":{"library_version":"0.7.0-alpha.2","processor_version":"0.7.0-alpha.1","relation":"library_newer"}"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<RegisterReply>(&text).unwrap(), reply);
    }
    /// An engine want names its detector only when it is not the default one; an older
    /// library's want (no detector) still reads.
    #[test]
    fn engine_want_detector_is_optional() {
        let old: EngineWant =
            serde_json::from_str(r#"{"engine":"nar-small","precision":"auto-accuracy"}"#).unwrap();
        assert_eq!(old.detector, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("detector"));
        let new = EngineWant {
            detector: Some("animetext-blocks".into()),
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains(r#""detector":"animetext-blocks""#), "{text}");
        assert_eq!(serde_json::from_str::<EngineWant>(&text).unwrap(), new);
    }

    /// A processor older than engine revisions announces none: each engine it lists
    /// counts as revision 1. A newer one's map round-trips; an empty map is not sent.
    #[test]
    fn catalog_engine_revisions() {
        let old: Catalog =
            serde_json::from_str(r#"{"engines":["hayai-nova"],"detectors":[]}"#).unwrap();
        assert!(old.engine_revisions.is_empty());
        assert_eq!(old.engine_revision("hayai-nova"), 1);
        let new: Catalog = serde_json::from_str(
            r#"{"engines":["hayai-nova","ppocr-manga"],"engine_revisions":{"hayai-nova":0,"ppocr-manga":2}}"#,
        )
        .unwrap();
        assert_eq!(new.engine_revision("hayai-nova"), 0);
        assert_eq!(new.engine_revision("ppocr-manga"), 2);
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains(r#""engine_revisions":{"hayai-nova":0,"ppocr-manga":2}"#));
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("engine_revisions")
        );
    }
}
