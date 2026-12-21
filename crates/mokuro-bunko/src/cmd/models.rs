//! `models list|download|prune|verify` (full build): the ONNX model store under
//! `<storage>/models/` (ARCHITECTURE §7), over `bunko-ocr`'s `ModelStore` and its
//! builtin manifest (PP-OCR pinned on Hugging Face, hayai-nova / paddle-manga from the
//! `models-v1` release). `MOKURO_MODELS_DIR` names a directory used instead of the store
//! for the files it holds; `MOKURO_MODELS_DOWNLOAD=0` forbids downloads.
//!
//! `<storage>` is the library server's, or the processor's with `--processor` (or on a
//! processor-only machine): see [`crate::ocr_target`].

use super::Ctx;
use crate::cli::ModelsCmd;
use crate::model_prune::Store;
use crate::ocr_target::{self, OcrTarget, Role};
use crate::out::{CmdResult, Fail};
use crate::pack_removal::{self, Kept};
use bunko_engines::{Backend, models};
use bunko_ocr::models::ModelStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn run(ctx: &Ctx, cmd: ModelsCmd) -> CmdResult {
    crate::logging::init_console(ctx.verbose);
    match cmd {
        ModelsCmd::List { target } => {
            let target = ocr_target::resolve(ctx, target.processor)?;
            println!("{}", target.describe());
            println!("Models directory: {}", target.models_dir().display());
            list(&target)
        }
        ModelsCmd::Download { engine, target } => {
            let target = ocr_target::resolve(ctx, target.processor)?;
            println!("{}", target.describe());
            download(&target, engine.as_deref())
        }
        ModelsCmd::Prune {
            dry_run,
            delete,
            target,
        } => {
            let target = ocr_target::resolve(ctx, target.processor)?;
            println!("{}", target.describe());
            if delete.is_empty() {
                prune(&target, dry_run)
            } else {
                delete_kept(&target, &delete)
            }
        }
        ModelsCmd::Verify { target } => {
            let target = ocr_target::resolve(ctx, target.processor)?;
            println!("{}", target.describe());
            verify(&target.engine_config(Backend::Auto).store())
        }
    }
}

fn list(target: &OcrTarget) -> CmdResult {
    let store = target.engine_config(Backend::Auto).store();
    if let Some(dir) = &store.options().override_dir {
        println!("Override directory (MOKURO_MODELS_DIR): {}", dir.display());
    }
    bunko_engines::runtime::init();
    let gpu = bunko_ocr::runtime::ep_compiled().len() > 1;
    let plan = plan(target, &wanted_rows(target, None), true, gpu);
    for line in plan.table_lines() {
        println!("{line}");
    }
    println!();
    for e in &plan.engines {
        println!("{}{}:", e.engine, if e.used { "" } else { " (not in use)" });
        for p in &e.packages {
            println!("  package: {}", p.describe());
        }
        if let Some(why) = &e.package_error {
            println!("  package: {why}");
        }
        for f in &e.files {
            let state = match (&f.path, f.present) {
                (Some(path), true) => format!("present  {}", path.display()),
                _ => "missing".to_string(),
            };
            println!("  {:<52} {:>10}  {}", f.id, size(f.size), state);
        }
        for f in &e.extra {
            println!(
                "  {:<52} {:>10}  on disk, not needed here",
                f.id,
                size(f.disk)
            );
        }
    }
    let old = Store::of(&target.storage)
        .plan(SystemTime::now())
        .map_or(0, |p| p.size());
    if old > 0 {
        println!(
            "Models of earlier releases: {} ('mokuro-bunko models prune' deletes them)",
            size(old)
        );
    }
    if plan.total.to_download > 0 {
        println!(
            "Missing: {} (downloaded on first use{}; or run 'mokuro-bunko models download')",
            size(plan.total.to_download),
            if plan.downloads {
                ""
            } else {
                " — but downloads are off here"
            }
        );
    }
    Ok(())
}

/// `models prune`: the models of earlier releases, deleted (or, `dry_run`, listed), and
/// what else is there and stays.
fn prune(target: &OcrTarget, dry_run: bool) -> CmdResult {
    let store = Store::of(&target.storage);
    let plan = store.plan(SystemTime::now()).map_err(|e| {
        Fail::msg(format!(
            "{} does not read ({e}): nothing was deleted",
            target.models_dir().display()
        ))
    })?;
    if dry_run {
        for d in &plan.delete {
            println!("  would delete {} ({})", d.path.display(), size(d.size));
        }
        if !plan.delete.is_empty() {
            println!("To free: {}", size(plan.size()));
        }
    } else {
        let done = store
            .carry_out(&plan, SystemTime::now())
            .map_err(|why| Fail::msg(format!("Nothing was deleted: {why}")))?;
        for p in &done.removed {
            println!("  deleted {}", p.display());
        }
        for (p, why) in &done.failed {
            println!("  could not delete {}: {why}", p.display());
        }
        if !done.removed.is_empty() {
            println!("Freed: {}", size(done.freed));
        }
    }
    if plan.delete.is_empty() {
        println!("No models of earlier releases here.");
    }
    let (kept, unread) = kept_here(target, plan.kept);
    for why in unread {
        println!("  {why}");
    }
    if !kept.is_empty() {
        println!("Kept, since nothing proves it is only left over:");
        for k in &kept {
            println!("  {} ({}): {}", k.path.display(), size(k.size), k.why);
        }
        println!(
            "If you know that you do not need one of them: 'mokuro-bunko models prune{} --delete <path>'",
            target.flag()
        );
    }
    Ok(())
}

/// Everything the clean-ups leave alone on this machine: in the models folder (`models`),
/// the backends folder and the program's own. And which of them do not read.
fn kept_here(target: &OcrTarget, models: Vec<Kept>) -> (Vec<Kept>, Vec<String>) {
    let mut unread = Vec::new();
    let mut read = |dir: &Path, r: std::io::Result<Vec<Kept>>| {
        r.unwrap_or_else(|e| {
            unread.push(format!("{} does not read: {e}", dir.display()));
            Vec::new()
        })
    };
    let mut kept = models;
    let root = target.backends_dir();
    let storages = ocr_target::storages_here(&target.storage);
    kept.extend(read(&root, pack_removal::kept(&root, &storages)));
    if let Ok(program) = bunko_update::Installation::running() {
        kept.extend(read(program.dir(), old_updates(program.dir())));
    }
    (kept, unread)
}

/// The unpacked releases old updates left in the program's folder.
fn old_updates(dir: &Path) -> std::io::Result<Vec<Kept>> {
    let all = bunko_update::old_staging(dir)?.into_iter();
    Ok(all
        .map(|path| Kept {
            size: bunko_core::temp_names::size(&path),
            path,
            why: "an unfinished update".into(),
        })
        .collect())
}

/// How much the clean-ups leave alone here, for `doctor`: how many, their size, and what
/// does not read.
pub fn kept_size(target: &OcrTarget) -> (usize, u64, Vec<String>) {
    let models = Store::of(&target.storage).plan(SystemTime::now());
    let failed = models.as_ref().err().map(|e| {
        let dir = target.models_dir();
        format!("{} does not read: {e}", dir.display())
    });
    let (kept, mut unread) = kept_here(target, models.map(|p| p.kept).unwrap_or_default());
    unread.extend(failed);
    let bytes = kept.iter().map(|k| k.size).sum();
    (kept.len(), bytes, unread)
}

/// `models prune --delete <path>`: exactly what the owner names, out of what is listed as
/// kept.
fn delete_kept(target: &OcrTarget, paths: &[PathBuf]) -> CmdResult {
    let store = Store::of(&target.storage);
    let root = target.backends_dir();
    let program = bunko_update::Installation::running().ok();
    let mut failed = false;
    for given in paths {
        let path = std::path::absolute(given).unwrap_or_else(|_| given.clone());
        let is_in = |dir: &Path| std::path::absolute(dir).is_ok_and(|d| path.starts_with(d));
        let freed = if is_in(&root) {
            let storages = ocr_target::storages_here(&target.storage);
            pack_removal::delete_kept(&root, &storages, &path)
        } else if is_in(&target.models_dir()) {
            store.delete_kept(&path)
        } else {
            let dir = program.as_ref().map(|p| p.dir().to_path_buf());
            let old = dir.map_or_else(Vec::new, |d| old_updates(&d).unwrap_or_default());
            if old.iter().any(|k| k.path == path) {
                Ok(bunko_core::temp_names::delete_folder(&path))
            } else {
                Err("it is not one of those that were kept".into())
            }
        };
        match freed {
            Ok(_) if std::fs::symlink_metadata(&path).is_ok() => {
                failed = true;
                println!("  {}: some of it is still there", path.display());
            }
            Ok(freed) => println!("  deleted {} ({})", path.display(), size(freed)),
            Err(why) => {
                failed = true;
                println!("  {} was not deleted: {why}", path.display());
            }
        }
    }
    if failed {
        return Err(Fail::msg(
            "Not everything was deleted ('models prune --dry-run' lists what can be)",
        ));
    }
    Ok(())
}

/// Bytes in binary units, as `du -h` and the admin panel show them ("334.2 MB").
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// One manifest file of a [`ModelsPlan`].
#[derive(Debug, Clone, Serialize)]
pub struct PlanFile {
    pub id: String,
    /// The download's size (the manifest's).
    pub size: u64,
    /// Bytes its local copy takes in the models folder (0 when it is not there).
    pub disk: u64,
    pub present: bool,
    /// The local copy is outside the models folder (`MOKURO_MODELS_DIR`,
    /// `MOKURO_TORCH_MODELS_DIR`): it counts as present, not in the folder's size.
    pub elsewhere: bool,
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

impl PlanFile {
    fn new(store: &ModelStore, id: &str) -> Option<PlanFile> {
        Self::with_fallback(store, id, None)
    }

    /// `fallback`: where a package found by its directories (no unpack stamp: copied
    /// in by hand, or the override directory) keeps this file.
    fn with_fallback(store: &ModelStore, id: &str, fallback: Option<PathBuf>) -> Option<PlanFile> {
        let f = store.manifest().get(id)?;
        let local = store.local_size(id).or_else(|| {
            let p = fallback?;
            let n = if p.is_dir() {
                bunko_ocr::models::tree_size(&p)
            } else {
                std::fs::metadata(&p).ok()?.len()
            };
            Some((p, n))
        });
        let elsewhere = local
            .as_ref()
            .is_some_and(|(p, _)| !p.starts_with(&store.options().root));
        Some(PlanFile {
            id: f.id.clone(),
            size: f.size,
            disk: match &local {
                Some((_, n)) if !elsewhere => *n,
                _ => 0,
            },
            present: local.is_some(),
            elsewhere,
            path: local.map(|(p, _)| p),
        })
    }
}

/// The compiled package one row of an engine runs here.
#[derive(Debug, Clone, Serialize)]
pub struct PlanPackage {
    /// The rows' precision mode (`auto-accuracy`, `bf16`, ...).
    pub mode: String,
    pub precision: String,
    pub device: String,
    pub label: String,
    /// The package target counted (on disk, else the one a download fetches).
    pub target: Option<String>,
    pub present: bool,
    /// Why it runs on the CPU although there is a GPU.
    pub fallback: Option<String>,
}

impl PlanPackage {
    /// "bf16 · linux-cuda-sm_80 on gpu:0 (NVIDIA A100)", and whether it is here.
    pub fn describe(&self) -> String {
        format!(
            "{}{}",
            self.describe_target(),
            if self.present {
                ""
            } else {
                ", not downloaded yet"
            }
        )
    }

    /// "bf16 · linux-cuda-sm_80 on gpu:0 (NVIDIA A100)".
    pub fn describe_target(&self) -> String {
        format!(
            "{} · {} on {} ({}){}",
            self.precision,
            self.target
                .as_deref()
                .unwrap_or("no package in the release"),
            self.device,
            self.label,
            match &self.fallback {
                Some(why) => format!(" (the CPU: {why})"),
                None => String::new(),
            }
        )
    }
}

/// One engine's row: the files it needs on this machine (the models-v1 files and the
/// compiled packages for each device and precision it runs at), present or not.
#[derive(Debug, Clone, Serialize)]
pub struct EnginePlan {
    pub engine: &'static str,
    /// An enabled generation runs it (PP-OCR: any does, every engine reads lines with it).
    pub used: bool,
    pub packages: Vec<PlanPackage>,
    /// Why no package could be planned (no OCR backend loaded, no device runs it).
    pub package_error: Option<String>,
    /// What the engine needs here; for an engine not in use, what enabling it needs.
    pub files: Vec<PlanFile>,
    /// This engine's files in the folder that no row needs (another precision or device).
    pub extra: Vec<PlanFile>,
    pub needed: usize,
    pub present: usize,
    /// Bytes of `files` on disk.
    pub disk: u64,
    /// Bytes of `files` still to download (for an engine not in use: what enabling it
    /// downloads). Files another engine already has count as present.
    pub missing: u64,
    pub extra_disk: u64,
    /// Engines that need some of the same files (counted once in the total).
    pub shares_with: Vec<&'static str>,
    /// The row in words (the packages, what is missing, what is shared).
    pub details: Vec<String>,
}

impl EnginePlan {
    /// The row's details in words: `models list` prints them, the admin panel shows them.
    fn describe(&self) -> Vec<String> {
        let mut what: Vec<String> = self
            .packages
            .iter()
            .map(|p| {
                if self.used {
                    p.describe()
                } else {
                    format!("would run as {}", p.describe_target())
                }
            })
            .collect();
        if let Some(why) = &self.package_error {
            what.push(why.clone());
        }
        if self.engine == models::PPOCR {
            what.push("line detection and reading, for every engine".into());
        }
        if self.missing > 0 {
            what.push(self.missing_text());
        }
        if self.extra_disk > 0 {
            what.push(format!(
                "{} more on disk that nothing here needs",
                size(self.extra_disk)
            ));
        }
        if !self.shares_with.is_empty() {
            what.push(format!(
                "shares files with {} (counted once)",
                self.shares_with.join(", ")
            ));
        }
        what
    }

    /// What is still to download, in words.
    pub fn missing_text(&self) -> String {
        let unknown = if self.package_error.is_some() && self.engine != models::PPOCR {
            " besides its compiled package"
        } else {
            ""
        };
        if self.used {
            format!("{} to download{unknown}", size(self.missing))
        } else {
            format!(
                "enabling it would download about {}{unknown}",
                size(self.missing)
            )
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlanTotals {
    /// Everything in the models folder (`du --apparent-size`).
    pub disk: u64,
    /// Distinct files the engines in use need, on disk.
    pub in_use: u64,
    /// Distinct files of engines not in use (that no engine in use needs), on disk.
    pub not_in_use: u64,
    /// Engine files on disk no row needs.
    pub not_needed: u64,
    /// The rest: checksum stamps, partial downloads, files no manifest names.
    pub other: u64,
    /// Distinct files the engines in use still need.
    pub to_download: u64,
}

/// A file more than one engine needs.
#[derive(Debug, Clone, Serialize)]
pub struct SharedFile {
    pub id: String,
    pub engines: Vec<&'static str>,
}

/// The models folder against what this machine needs: one plan for `models list`,
/// `models download` and the admin panel's "Engines and models".
#[derive(Debug, Clone, Serialize)]
pub struct ModelsPlan {
    pub dir: PathBuf,
    pub downloads: bool,
    pub engines: Vec<EnginePlan>,
    pub total: PlanTotals,
    pub shared: Vec<SharedFile>,
}

impl ModelsPlan {
    /// The admin overview's `models` (and what the OCR worker reports of them):
    /// `{dir, engines, total, total_text, shared, downloads}`.
    pub fn overview_json(&self, downloads: bool) -> serde_json::Value {
        serde_json::json!({
            "dir": self.dir, "engines": self.engines, "total": self.total,
            "total_text": self.total_text(), "shared": self.shared, "downloads": downloads,
        })
    }
}

/// What an OCR worker found of the compiled packages with its backend open, for the
/// server to plan them without opening one ([`plan_reported`]): whether the backend
/// opened, and what each recognizer's rows run on (device, precision, package targets)
/// for every precision mode. Which packages are on disk is not in it: the server looks
/// at the files itself, so a download shows at once.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReportedPackages {
    /// Why the libtorch backend did not open (as the planning says it); None: it did.
    pub backend_error: Option<String>,
    pub needs: Vec<ReportedNeed>,
}

/// What a row of `engine` at precision `mode` runs on, or why it runs nowhere here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportedNeed {
    pub engine: String,
    pub mode: String,
    pub need: Result<NeedFacts, String>,
}

/// An `EngineNeed` as it travels: `precision` in words and, when its device is a Vulkan
/// GPU, `vulkan_runtimes`: `["ncnn"]` when ncnn runs it there, empty when nothing does
/// (a list as before 0.8.0-beta.3, when the pack had two runtimes: a server and a worker of
/// another release still read each other's reports).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeedFacts {
    pub device: String,
    pub label: String,
    pub precision: String,
    pub targets: Vec<String>,
    pub fallback: Option<String>,
    pub vulkan_runtimes: Option<Vec<String>>,
}

/// The message for a libtorch backend that does not open. On a CPU no pack runs on the
/// refusal is the message ([`bunko_ocr::models::cpu_pack_refusal`]): no install advice.
fn backend_missing(cpu_runs_packs: bool, e: impl std::fmt::Display) -> String {
    if cpu_runs_packs {
        format!("the OCR backend is not installed here ({e}): run 'mokuro-bunko install-ocr'")
    } else {
        e.to_string()
    }
}

impl ReportedPackages {
    /// What `pipeline` (opened in this process: the OCR worker's) plans for every
    /// recognizer at every precision mode. Without the libtorch backend only the
    /// text-box engines are planned: they read on the CPU without it.
    pub fn of(pipeline: &bunko_engines::EnginePipeline) -> ReportedPackages {
        // Without ONNX Runtime no row reads here (PP-OCR detects every row's lines on
        // it): that is the reason shown, not the packages.
        if let Err(e) = bunko_ocr::runtime::library::ensure() {
            return ReportedPackages {
                backend_error: Some(e.to_string()),
                needs: Vec::new(),
            };
        }
        let backend_error = pipeline
            .torch()
            .err()
            .map(|e| backend_missing(pipeline.config().cpu_runs_packs, e));
        let mut needs = Vec::new();
        for &engine in models::ENGINES {
            if engine == models::PPOCR
                || (backend_error.is_some() && !models::textbox_engine(engine))
            {
                continue;
            }
            for &mode in bunko_core::engines::PRECISION_MODES {
                let need = pipeline.need_for(engine, mode).map(|n| NeedFacts {
                    vulkan_runtimes: pipeline.vulkan_runs(&n).map(|runs| {
                        runs.then(|| bunko_engines::vulkan::RUNTIME.to_string())
                            .into_iter()
                            .collect()
                    }),
                    device: n.device,
                    label: n.label,
                    precision: n.precision.as_str().to_string(),
                    targets: n.targets,
                    fallback: n.fallback,
                });
                needs.push(ReportedNeed {
                    engine: engine.to_string(),
                    mode: mode.to_string(),
                    need,
                });
            }
        }
        ReportedPackages {
            backend_error,
            needs,
        }
    }

    /// The package `engine` at `mode` runs here, its files looked up in `store` now.
    fn package_plan(
        &self,
        store: &ModelStore,
        engine: &str,
        mode: &str,
    ) -> Result<bunko_engines::PackagePlan, String> {
        let reported = self
            .needs
            .iter()
            .find(|n| n.engine == engine && n.mode == mode)
            .ok_or_else(|| UNKNOWN_PACKAGES.to_string())?;
        let facts = reported.need.clone()?;
        let engine = models::ENGINES
            .iter()
            .copied()
            .find(|e| *e == engine)
            .ok_or_else(|| format!("{engine} has no recognizer"))?;
        let precision = facts
            .precision
            .parse::<bunko_engines::Precision>()
            .map_err(|e| e.to_string())?;
        let need = bunko_engines::EngineNeed {
            engine,
            device: facts.device,
            label: facts.label,
            precision,
            targets: facts.targets,
            fallback: facts.fallback,
        };
        Ok(bunko_engines::plan_package(
            store,
            need,
            facts
                .vulkan_runtimes
                .as_ref()
                .map(|r| r.iter().any(|rt| rt == bunko_engines::vulkan::RUNTIME)),
        ))
    }
}

/// The compiled packages before an OCR worker has said what its backend runs.
const UNKNOWN_PACKAGES: &str = "not known until the OCR backend has loaded";

/// Where [`plan_on`] takes the compiled packages from.
enum Packages<'a> {
    /// The libtorch backend, open in this process (the CLI's commands, the worker).
    Open(&'a bunko_engines::EnginePipeline),
    /// What an OCR worker reported of its backend (the server).
    Reported(&'a ReportedPackages),
    /// Nothing: not known.
    Unknown,
}

/// Plan `rows` (as [`wanted_rows`]) on this machine. `open_backend`: the compiled
/// packages are planned on the libtorch backend, which this process opens (false: as
/// [`plan_unopened`]). `gpu`: ONNX Runtime runs a GPU execution provider here (the
/// commands pass `ep_compiled().len() > 1`).
pub fn plan(
    target: &OcrTarget,
    rows: &[(String, String)],
    open_backend: bool,
    gpu: bool,
) -> ModelsPlan {
    let pipeline = open_backend.then(|| {
        bunko_engines::EnginePipeline::new(
            target.engine_config(Backend::parse(&target.backend_preference())),
        )
    });
    match &pipeline {
        Some(p) => plan_on(target, rows, Packages::Open(p), gpu),
        None => plan_on(target, rows, Packages::Unknown, gpu),
    }
}

/// [`plan`] without the OCR backend, which it never opens (the server, which loads no
/// OCR runtime, before its OCR worker has said what its backend runs): the compiled
/// packages are "not known until the OCR backend has loaded".
pub fn plan_unopened(target: &OcrTarget, rows: &[(String, String)], gpu: bool) -> ModelsPlan {
    plan_on(target, rows, Packages::Unknown, gpu)
}

/// [`plan`] in the server, which opens no OCR backend: the files planned now (the
/// current configuration's rows, what is on disk now), the compiled packages from what
/// this server's OCR worker reported of its backend ([`ReportedPackages`]).
pub fn plan_reported(
    target: &OcrTarget,
    rows: &[(String, String)],
    reported: &ReportedPackages,
    gpu: bool,
) -> ModelsPlan {
    plan_on(target, rows, Packages::Reported(reported), gpu)
}

fn plan_on(
    target: &OcrTarget,
    rows: &[(String, String)],
    source: Packages<'_>,
    gpu: bool,
) -> ModelsPlan {
    let config = target.engine_config(Backend::parse(&target.backend_preference()));
    let store = config.store();
    let backend = match &source {
        Packages::Open(p) => p
            .torch()
            .map(|_| ())
            .map_err(|e| backend_missing(p.config().cpu_runs_packs, e)),
        Packages::Reported(r) => match &r.backend_error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        },
        Packages::Unknown => Err(UNKNOWN_PACKAGES.to_string()),
    };
    let mut engines = Vec::new();
    for &engine in models::ENGINES {
        let used = if engine == models::PPOCR {
            !rows.is_empty()
        } else {
            rows.iter().any(|(e, _)| e == engine)
        };
        let mut ids: Vec<String> = Vec::new();
        let mut fallbacks: Vec<(String, PathBuf)> = Vec::new();
        let mut add = |id: &str| {
            if !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        };
        let ppocr = models::ppocr_ids();
        for id in models::download_plan(Some(engine), gpu) {
            if engine == models::PPOCR || !ppocr.contains(&id) {
                add(id);
            }
        }
        let mut packages = Vec::new();
        let mut package_error = None;
        if engine != models::PPOCR {
            let mut modes: Vec<&str> = rows
                .iter()
                .filter(|(e, _)| e == engine)
                .map(|(_, m)| m.as_str())
                .collect();
            if modes.is_empty() {
                modes.push("auto-accuracy");
            }
            modes.dedup();
            // A text-box engine reads on the CPU without a backend pack: its plan is
            // that route's, from the open pipeline or from what the OCR worker reported
            // of it (which it reports whatever its backend did).
            let planned_here = match &backend {
                Ok(()) => true,
                Err(_)
                    if models::textbox_engine(engine) && !matches!(source, Packages::Unknown) =>
                {
                    true
                }
                Err(e) => {
                    package_error = Some(format!("compiled packages: {e}"));
                    false
                }
            };
            if planned_here {
                for mode in modes {
                    let planned = match &source {
                        Packages::Open(p) => p.package_plan(engine, mode),
                        Packages::Reported(r) => r.package_plan(&store, engine, mode),
                        Packages::Unknown => Err(UNKNOWN_PACKAGES.to_string()),
                    };
                    match planned {
                        Ok(pp) => {
                            for id in pp.package_ids.iter().map(String::as_str) {
                                add(id);
                                if let Some(dir) = &pp.package {
                                    let name = id.rsplit('/').next().unwrap_or(id);
                                    let at = bunko_ocr::models::torch_graph_path(dir, name)
                                        .or_else(|| dir.parent().map(|p| p.join(name)))
                                        .filter(|p| p.exists());
                                    if let Some(at) = at {
                                        fallbacks.push((id.to_string(), at));
                                    }
                                }
                            }
                            for id in &pp.host_ids {
                                add(id);
                            }
                            let pkg = PlanPackage {
                                mode: mode.to_string(),
                                precision: pp.need.precision.as_str().to_string(),
                                device: pp.need.device.clone(),
                                label: pp.need.label.clone(),
                                target: pp.target.clone(),
                                present: pp.package.is_some(),
                                fallback: pp.need.fallback.clone(),
                            };
                            if !packages.iter().any(|q: &PlanPackage| {
                                q.precision == pkg.precision
                                    && q.device == pkg.device
                                    && q.target == pkg.target
                            }) {
                                packages.push(pkg);
                            }
                        }
                        Err(e) => package_error = Some(e),
                    }
                }
            }
        }
        let files = ids
            .iter()
            .filter_map(|id| {
                let fb = fallbacks
                    .iter()
                    .find(|(f, _)| f == id)
                    .map(|(_, p)| p.clone());
                PlanFile::with_fallback(&store, id, fb)
            })
            .collect();
        engines.push(EnginePlan {
            engine,
            used,
            packages,
            package_error,
            files,
            extra: Vec::new(),
            needed: 0,
            present: 0,
            disk: 0,
            missing: 0,
            extra_disk: 0,
            shares_with: Vec::new(),
            details: Vec::new(),
        });
    }
    // Each engine's files in the folder that no row needs.
    let planned: std::collections::HashSet<String> = engines
        .iter()
        .flat_map(|e| e.files.iter().map(|f| f.id.clone()))
        .collect();
    for e in &mut engines {
        e.extra = store
            .manifest()
            .engine_files(e.engine)
            .into_iter()
            .filter(|f| !planned.contains(&f.id))
            .filter_map(|f| PlanFile::new(&store, &f.id))
            .filter(|f| f.present && !f.elsewhere)
            .collect();
    }
    let mut p = ModelsPlan {
        dir: store.options().root.clone(),
        downloads: store.can_download(),
        engines,
        total: PlanTotals::default(),
        shared: Vec::new(),
    };
    p.total.disk = bunko_ocr::models::tree_size(&p.dir);
    p.tally();
    p
}

impl ModelsPlan {
    /// The per-engine counts, the shared files and the totals, each distinct file
    /// counted once.
    pub fn tally(&mut self) {
        let mut owners: Vec<(String, Vec<&'static str>)> = Vec::new();
        for e in &self.engines {
            for f in &e.files {
                match owners.iter_mut().find(|(id, _)| *id == f.id) {
                    Some((_, v)) => v.push(e.engine),
                    None => owners.push((f.id.clone(), vec![e.engine])),
                }
            }
        }
        self.shared = owners
            .iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|(id, v)| SharedFile {
                id: id.clone(),
                engines: v.clone(),
            })
            .collect();
        for e in &mut self.engines {
            e.needed = e.files.len();
            e.present = e.files.iter().filter(|f| f.present).count();
            e.disk = e.files.iter().map(|f| f.disk).sum();
            e.missing = e.files.iter().filter(|f| !f.present).map(|f| f.size).sum();
            e.extra_disk = e.extra.iter().map(|f| f.disk).sum();
            let mut with: Vec<&'static str> = self
                .shared
                .iter()
                .filter(|s| s.engines.contains(&e.engine))
                .flat_map(|s| s.engines.iter().copied())
                .filter(|o| *o != e.engine)
                .collect();
            with.sort_unstable();
            with.dedup();
            e.shares_with = with;
            e.details = e.describe();
        }
        let mut seen: std::collections::HashSet<&str> = Default::default();
        let (mut in_use, mut not_in_use, mut not_needed, mut to_download) = (0, 0, 0, 0);
        // Engines in use first: a file both need counts as in use.
        let mut order: Vec<&EnginePlan> = self.engines.iter().collect();
        order.sort_by_key(|e| !e.used);
        for e in &order {
            for f in &e.files {
                if !seen.insert(f.id.as_str()) {
                    continue;
                }
                if e.used {
                    in_use += f.disk;
                    if !f.present {
                        to_download += f.size;
                    }
                } else {
                    not_in_use += f.disk;
                }
            }
        }
        for e in &order {
            for f in &e.extra {
                if seen.insert(f.id.as_str()) {
                    not_needed += f.disk;
                }
            }
        }
        self.total.in_use = in_use;
        self.total.not_in_use = not_in_use;
        self.total.not_needed = not_needed;
        self.total.to_download = to_download;
        self.total.other = self
            .total
            .disk
            .saturating_sub(in_use + not_in_use + not_needed);
    }

    /// The folder's size and what it holds, in words: "333.0 MB in <dir>: 333.0 MB
    /// for the engines in use, ...". Every file counted once; the parts add up to
    /// the folder's size.
    pub fn total_text(&self) -> String {
        let t = &self.total;
        let mut parts = vec![format!("{} for the engines in use", size(t.in_use))];
        if t.not_in_use > 0 {
            parts.push(format!("{} for engines not in use", size(t.not_in_use)));
        }
        if t.not_needed > 0 {
            parts.push(format!("{} no engine here needs", size(t.not_needed)));
        }
        parts.push(format!(
            "{} other (checksum stamps, partial downloads)",
            size(t.other)
        ));
        let mut s = format!(
            "{} in {}: {}",
            size(t.disk),
            self.dir.display(),
            parts.join(", ")
        );
        if t.to_download > 0 {
            s.push_str(&format!("; {} still to download", size(t.to_download)));
        }
        s
    }

    /// The table `models list` prints (the admin panel shows the same rows).
    pub fn table_lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "{:<14} {:<5} {:<9} {:>10}  {}",
            "Engine", "Used", "Files", "On disk", "Runs as"
        )];
        for e in &self.engines {
            out.push(format!(
                "{:<14} {:<5} {:<9} {:>10}  {}",
                e.engine,
                if e.used { "yes" } else { "-" },
                format!("{} of {}", e.present, e.needed),
                size(e.disk),
                e.details.join("; ")
            ));
        }
        out.push(format!("Total: {}", self.total_text()));
        if !self.shared.is_empty() {
            out.push(format!(
                "Shared: {} (each counted once)",
                self.shared
                    .iter()
                    .map(|f| format!("{} ({})", f.id, f.engines.join(", ")))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        out
    }
}

/// What to fetch for, as `(engine, precision mode)` rows: `--engine` (its default row),
/// else the library's enabled generations (each at its precision mode); a processor
/// takes what its library named at the last registration ([`bunko_processor::wants`]),
/// or only PP-OCR before it has said.
pub fn wanted_rows(target: &OcrTarget, engine: Option<&str>) -> Vec<(String, String)> {
    match (engine, target.library.as_ref()) {
        (Some(e), _) => vec![(e.to_string(), "auto-accuracy".to_string())],
        (None, _) if target.role == Role::Processor => {
            match bunko_processor::wants::read(&target.storage) {
                Some(wants) => {
                    // One row per (engine, mode): the wants may differ only by detector.
                    let mut rows: Vec<(String, String)> = Vec::new();
                    for w in wants {
                        let row = (w.engine, w.precision);
                        if models::ENGINES.contains(&row.0.as_str()) && !rows.contains(&row) {
                            rows.push(row);
                        }
                    }
                    rows
                }
                None => vec![(models::PPOCR.to_string(), "auto-accuracy".to_string())],
            }
        }
        (None, Some(cfg)) if target.role == Role::Library => cfg
            .ocr
            .generations
            .iter()
            .filter(|g| g.runnable())
            .map(|g| (g.engine.clone(), g.precision.clone()))
            .collect(),
        (None, _) => models::ENGINES
            .iter()
            .map(|e| (e.to_string(), "auto-accuracy".to_string()))
            .collect(),
    }
}

/// The detectors other than PP-OCR the wanted rows read with, as `(engine, precision
/// mode, detector, the row's detect stage device)`: the library's enabled generations,
/// or what a processor's library named (no stage device: auto). None for `--engine` or
/// a library that did not say.
pub fn wanted_detectors(
    target: &OcrTarget,
    engine: Option<&str>,
) -> Vec<(String, String, String, Option<String>)> {
    let mut out: Vec<(String, String, String, Option<String>)> = Vec::new();
    let mut push = |row: (String, String, String, Option<String>)| {
        if row.2 != models::PPOCR && !out.contains(&row) {
            out.push(row);
        }
    };
    match (engine, target.library.as_ref()) {
        (Some(_), _) => {}
        (None, _) if target.role == Role::Processor => {
            for w in bunko_processor::wants::read(&target.storage).unwrap_or_default() {
                if let Some(d) = w.detector {
                    push((w.engine, w.precision, d, None));
                }
            }
        }
        (None, Some(cfg)) if target.role == Role::Library => {
            for g in cfg.ocr.generations.iter().filter(|g| g.runnable()) {
                push((
                    g.engine.clone(),
                    g.precision.clone(),
                    g.effective_detector().to_string(),
                    g.pools.stage_device.get("detect").cloned(),
                ));
            }
        }
        (None, _) => {}
    }
    out
}

/// `rows` split into those this machine may run and the engines of those it cannot run
/// at all, where `refused` (`!bunko_ocr::models::cpu_runs_packs()`): hayai-nova and
/// paddle-manga on an x86-64 CPU without AVX2 and FMA, where no backend pack is used
/// (`bunko_ocr::models::cpu_pack_refusal`). The refused ones are skipped by the model
/// downloads (and so by the install and the update's prefetch), as a precision refusal
/// is.
pub fn split_refused(
    rows: Vec<(String, String)>,
    refused: bool,
) -> (Vec<(String, String)>, Vec<String>) {
    if !refused {
        return (rows, Vec::new());
    }
    let mut skipped: Vec<String> = Vec::new();
    let kept = rows
        .into_iter()
        .filter(|(e, _)| {
            let torch_only = e == models::HAYAI || e == models::PADDLE;
            if torch_only && !skipped.contains(e) {
                skipped.push(e.clone());
            }
            !torch_only
        })
        .collect();
    (kept, skipped)
}

/// An error that skips a row here rather than failing it: a precision no device here
/// runs, or a CPU no pack runs on.
pub fn skipped_refusal(err: &str) -> bool {
    err.contains(bunko_engines::precision::PRECISION_REFUSAL)
        || err.contains(bunko_ocr::models::CPU_REFUSAL)
}

/// The device-independent files those rows need: PP-OCR (every engine reads lines with
/// it) and the host files of the recognizer engines they use (fp32, and fp16 with `gpu`).
/// `models download` fetches these and `doctor` checks them, so an engine no enabled
/// generation runs is neither fetched nor missed.
pub fn planned_ids(rows: &[(String, String)], gpu: bool) -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = Vec::new();
    for &e in models::ENGINES {
        let wanted = e == models::PPOCR || rows.iter().any(|(r, _)| r == e);
        if !wanted {
            continue;
        }
        for id in models::download_plan(Some(e), gpu) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Whether a model file the wanted rows need ([`row_files`]: PP-OCR, the recognizers'
/// host files and the detectors' files; the compiled packages are the install's to
/// judge) is missing from `store`, once `refuse` ([`split_refused`]) is known. Cheap: no
/// download, no hashing, no backend. False where downloads are off
/// (`MOKURO_MODELS_DOWNLOAD=0`): nothing could fetch them. Every wanted row refused
/// here: nothing is missing, as [`download`] fetches nothing then.
pub(crate) fn wanted_missing_in(target: &OcrTarget, store: &ModelStore, refuse: bool) -> bool {
    let (rows, refused) = split_refused(wanted_rows(target, None), refuse);
    store.can_download()
        && !(rows.is_empty() && !refused.is_empty())
        && row_files(target, None, &rows, false)
            .iter()
            .any(|id| store.locate(id).is_none())
}

/// The detectors of `rows` (the rows that run here, [`split_refused`]):
/// [`wanted_detectors`] without those of refused rows.
fn retained_detectors(
    target: &OcrTarget,
    engine: Option<&str>,
    rows: &[(String, String)],
) -> Vec<(String, String, String, Option<String>)> {
    wanted_detectors(target, engine)
        .into_iter()
        .filter(|(e, ..)| rows.iter().any(|(r, _)| r == e))
        .collect()
}

/// The model files `rows` need ahead of work: [`planned_ids`] and their detectors'
/// files (both routes of a block detector read its ONNX file). What [`download`]
/// fetches and [`wanted_missing_in`] checks, so a missing detector alone is missed too.
pub(crate) fn row_files(
    target: &OcrTarget,
    engine: Option<&str>,
    rows: &[(String, String)],
    gpu: bool,
) -> Vec<&'static str> {
    let mut ids = planned_ids(rows, gpu);
    for (_, _, d, _) in retained_detectors(target, engine, rows) {
        for id in models::detector_ids(&d) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Also used by `install-ocr`.
pub fn download(target: &OcrTarget, engine: Option<&str>) -> CmdResult {
    if let Some(e) = engine.filter(|e| !models::ENGINES.contains(e)) {
        return Err(Fail::msg(format!(
            "Unknown engine '{e}' (expected one of: {})",
            models::ENGINES.join(", ")
        )));
    }
    download_in(
        target,
        engine,
        &target.engine_config(Backend::Auto).store(),
        !bunko_ocr::models::cpu_runs_packs(),
        true,
    )
}

/// [`download`] into `store`, once `refuse` ([`split_refused`]) is known.
/// `open_backend` false (tests): the model files only, without loading ONNX Runtime
/// or opening a backend pack; the size is planned without the packages
/// ([`plan_unopened`]) and no compiled package is fetched.
fn download_in(
    target: &OcrTarget,
    engine: Option<&str>,
    store: &ModelStore,
    refuse: bool,
    open_backend: bool,
) -> CmdResult {
    if open_backend {
        bunko_engines::runtime::init();
    }
    let (rows, refused) = split_refused(wanted_rows(target, engine), refuse);
    for e in &refused {
        println!(
            "  {e:<14} skipped: {}",
            bunko_ocr::models::cpu_torch_refusal(e)
        );
    }
    // Every requested row is refused here: nothing to fetch, PP-OCR neither (no row
    // that runs reads with it). An empty request elsewhere still fetches PP-OCR.
    if rows.is_empty() && !refused.is_empty() {
        return Ok(());
    }
    let recognizer_rows: Vec<(&str, &str)> = rows
        .iter()
        .filter(|(e, _)| e != models::PPOCR && models::ENGINES.contains(&e.as_str()))
        .map(|(e, m)| (e.as_str(), m.as_str()))
        .collect();
    let gpu = open_backend && bunko_ocr::runtime::ep_compiled().len() > 1;
    let ids = row_files(target, engine, &rows, gpu);
    // The detectors of the rows that run here (their packages, below).
    #[cfg_attr(not(feature = "gpl-models"), allow(unused_variables))]
    let detectors = retained_detectors(target, engine, &rows);
    // The same plan as `models list` and the admin panel: host files and packages.
    let total = plan(target, &rows, open_backend, gpu).total.to_download;
    println!(
        "Fetching {} into {} ({} to download)",
        engine.unwrap_or("the enabled generations"),
        store.options().root.display(),
        size(total)
    );
    // Every failure is reported at the end; one file failing does not stop the others.
    let mut failed: Vec<String> = Vec::new();
    // For the background installer: the files and packages done, of how many.
    let items = ids.len() + recognizer_rows.len();
    let mut done_items = 0usize;
    // Each file belongs to a part of the install: its engine or detector.
    let part_of = |id: &str| -> String {
        store
            .manifest()
            .get(id)
            .map(|f| f.engine.clone())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| id.split('/').next().unwrap_or(id).to_string())
    };
    // The parts, and what each still downloads (files already in place cost nothing).
    let mut plan_parts: Vec<(String, u64, usize)> = Vec::new();
    for id in &ids {
        let part = part_of(id);
        let missing = match (store.manifest().get(id), store.locate(id)) {
            (Some(f), None) => f.size,
            _ => 0,
        };
        match plan_parts.iter_mut().find(|(p, _, _)| *p == part) {
            Some(entry) => {
                entry.1 += missing;
                entry.2 += 1;
            }
            None => plan_parts.push((part, missing, 1)),
        }
    }
    for (e, _) in &recognizer_rows {
        if !plan_parts.iter().any(|(p, _, _)| p == e) {
            plan_parts.push((e.to_string(), 0, 0));
        }
    }
    super::install_ocr::event(serde_json::json!({
        "stage": "models",
        "plan": plan_parts.iter().map(|(part, size, files)| serde_json::json!({
            "part": part, "size": size, "files": files,
        })).collect::<Vec<_>>(),
    }));
    let mut step = |label: &str, part: &str, error: Option<String>| {
        done_items += 1;
        super::install_ocr::event(serde_json::json!({
            "stage": "models", "label": label, "done": done_items, "total": items, "unit": "files",
            "part": part, "file": label, "ok": error.is_none(), "error": error,
        }));
    };
    for id in ids {
        let part = part_of(id);
        let size = store.manifest().get(id).map(|f| f.size);
        super::install_ocr::event(serde_json::json!({
            "stage": "models", "part": part, "file": id, "start": true, "size": size,
        }));
        let result = store.ensure(id);
        step(id, &part, result.as_ref().err().map(|e| e.to_string()));
        match result {
            Ok(r) => println!(
                "  {id:<34} {}{}",
                if r.verified {
                    "ok"
                } else {
                    "present (not the manifest's bytes)"
                },
                if store.options().override_dir.is_some() {
                    format!("  {}", r.path.display())
                } else {
                    String::new()
                }
            ),
            Err(e) => {
                println!("  {id:<34} FAILED: {e}");
                failed.push(id.to_string());
            }
        }
    }
    if open_backend && !recognizer_rows.is_empty() {
        // The compiled libtorch packages depend on this machine's devices: the backend
        // pack (install-ocr) says which, limited to the devices `ocr.backend` allows
        // (`cpu` beside a GPU pack fetches the CPU packages).
        let pipeline = bunko_engines::EnginePipeline::new(
            target.engine_config(Backend::parse(&target.backend_preference())),
        );
        // Without a backend the text-box rows still read on the CPU (their ONNX files):
        // only the other recognizers' packages fail.
        let rows: Vec<(&str, &str)> = match pipeline.torch().map(drop).or_else(|e| {
            if pipeline.vulkan_gpus().is_empty() {
                Err(e)
            } else {
                Ok(())
            }
        }) {
            Err(e) => {
                if recognizer_rows
                    .iter()
                    .any(|(r, _)| !models::textbox_engine(r))
                {
                    println!(
                        "  compiled packages: FAILED: the OCR backend is not installed ({e}); run 'mokuro-bunko install-ocr'"
                    );
                    failed.push("compiled packages (no OCR backend)".into());
                    for (r, _) in recognizer_rows
                        .iter()
                        .filter(|(r, _)| !models::textbox_engine(r))
                    {
                        step(
                            "compiled package",
                            r,
                            Some(format!("the OCR backend is not installed ({e})")),
                        );
                    }
                }
                recognizer_rows
                    .iter()
                    .copied()
                    .filter(|(r, _)| models::textbox_engine(r))
                    .collect()
            }
            Ok(_) => recognizer_rows.clone(),
        };
        for (e, _) in &rows {
            super::install_ocr::event(serde_json::json!({
                "stage": "models", "part": e, "file": "compiled package", "start": true,
            }));
        }
        for (e, r) in pipeline.prefetch_rows(&rows) {
            let error = match &r {
                Err(err) if !skipped_refusal(err) => Some(err.clone()),
                _ => None,
            };
            step("compiled package", e, error);
            match r {
                Ok(p) => {
                    println!(
                        "  {e:<14} {} on {} ({}): {} [{}]",
                        p.need.precision,
                        p.need.device,
                        p.need.label,
                        p.package.display(),
                        p.target
                    );
                    if let Some(why) = &p.need.fallback {
                        println!("  {e:<14} note: running on the CPU: {why}");
                    }
                }
                // A row whose precision no device here can run (a forced fp16 row on a
                // CPU-only machine) is never sent here: the library gives it to another
                // machine. Nothing to fetch, and nothing failed. The same for a row this
                // CPU cannot run (no AVX2 and FMA) and no GPU here takes.
                Err(err) if skipped_refusal(&err) => {
                    println!("  {e:<14} skipped: this machine does not run that row ({err})");
                }
                Err(err) => {
                    println!("  {e:<14} FAILED: {err}");
                    failed.push(format!("{e} compiled package"));
                }
            }
        }
        // A block detector's compiled package on the GPU a session would detect on.
        // Only noted when it fails: the detector reads on the CPU without it.
        #[cfg(feature = "gpl-models")]
        for (e, mode, d, asked) in &detectors {
            let Some(need) = pipeline.detector_need(e, mode, d, asked.as_deref()) else {
                continue;
            };
            match pipeline.prefetch_detector(&need) {
                Ok(Some(dir)) => println!(
                    "  {d:<14} fp32 on {} (beside {e}): {}",
                    need.device,
                    dir.display()
                ),
                Ok(None) => {
                    if let Some(why) = &need.fallback {
                        println!("  {d:<14} note: detecting on the CPU: {why}");
                    }
                }
                Err(err) => println!(
                    "  {d:<14} note: its package for {} could not be fetched ({err}); it detects on the CPU until it is",
                    need.device
                ),
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Fail::msg(format!(
            "{} item(s) could not be fetched: {}",
            failed.len(),
            failed.join(", ")
        )))
    }
}

fn verify(store: &ModelStore) -> CmdResult {
    let (mut ok, mut bad, mut absent) = (0, 0, 0);
    for file in &store.manifest().files {
        match store.verify(&file.id) {
            Ok(Some((path, true))) => {
                ok += 1;
                println!("  OK        {:<34} {}", file.id, path.display());
            }
            Ok(Some((path, false))) => {
                bad += 1;
                println!("  MISMATCH  {:<34} {}", file.id, path.display());
            }
            Ok(None) => absent += 1,
            Err(e) => {
                bad += 1;
                println!("  ERROR     {:<34} {e}", file.id);
            }
        }
    }
    println!("{ok} verified, {bad} bad, {absent} not downloaded");
    if bad > 0 {
        Err(Fail::msg(
            "some model files do not match the manifest; delete them and run 'mokuro-bunko models download'",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn file(id: &str, size: u64, present: bool) -> PlanFile {
        PlanFile {
            id: id.into(),
            size,
            disk: if present { size } else { 0 },
            present,
            elsewhere: false,
            path: None,
        }
    }

    fn engine(engine: &'static str, used: bool, files: Vec<PlanFile>) -> EnginePlan {
        EnginePlan {
            engine,
            used,
            packages: Vec::new(),
            package_error: None,
            files,
            extra: Vec::new(),
            needed: 0,
            present: 0,
            disk: 0,
            missing: 0,
            extra_disk: 0,
            shares_with: Vec::new(),
            details: Vec::new(),
        }
    }

    /// A file two engines need is counted once in the total (as in use when one of
    /// them is), each row says whom it shares with, and the parts add up to the folder.
    #[test]
    fn shared_files_count_once() {
        let mut p = ModelsPlan {
            dir: PathBuf::from("/m"),
            downloads: true,
            engines: vec![
                engine(
                    models::HAYAI,
                    false,
                    vec![file("w", 100, true), file("h", 7, true)],
                ),
                engine(
                    models::PADDLE,
                    true,
                    vec![
                        file("a", 10, true),
                        file("w", 100, true),
                        file("b", 50, false),
                    ],
                ),
                engine(models::PPOCR, true, vec![file("p", 3, true)]),
            ],
            total: PlanTotals {
                disk: 100 + 7 + 10 + 3 + 5,
                ..Default::default()
            },
            shared: Vec::new(),
        };
        p.engines[2].extra = vec![file("old", 0, true)];
        p.tally();
        let t = &p.total;
        assert_eq!(t.in_use, 10 + 100 + 3, "w counts once, as in use");
        assert_eq!(t.not_in_use, 7);
        assert_eq!(t.other, 5);
        assert_eq!(t.to_download, 50);
        assert_eq!(t.in_use + t.not_in_use + t.not_needed + t.other, t.disk);
        assert_eq!(p.shared.len(), 1);
        assert_eq!(p.shared[0].id, "w");
        assert_eq!(p.shared[0].engines, vec![models::HAYAI, models::PADDLE]);
        assert_eq!(p.engines[0].shares_with, vec![models::PADDLE]);
        assert_eq!(p.engines[1].shares_with, vec![models::HAYAI]);
        assert!(
            p.engines[1]
                .details
                .iter()
                .any(|d| d.contains("hayai-nova (counted once)"))
        );
        // Each row still counts what it needs.
        assert_eq!((p.engines[1].present, p.engines[1].needed), (2, 3));
        assert_eq!(p.engines[1].disk, 110);
        assert_eq!(p.engines[1].missing, 50);
        assert_eq!(
            p.engines[0].details,
            vec!["shares files with paddle-manga (counted once)"]
        );
        let lines = p.table_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("Shared: w (hayai-nova, paddle-manga)"))
        );
    }

    /// A library target with these generations (enabled), in `dir`.
    pub(crate) fn library_with(dir: &std::path::Path, rows: &[(&str, Option<&str>)]) -> OcrTarget {
        let mut config = bunko_core::Config::default();
        config.ocr.generations = rows
            .iter()
            .enumerate()
            .map(|(i, (engine, detector))| {
                let mut g = bunko_core::generations::default_generation(&format!("g-{i}"));
                g.engine = engine.to_string();
                g.name = engine.to_string();
                g.primary = i == 0;
                g.detector = detector.map(str::to_string);
                g
            })
            .collect();
        OcrTarget {
            role: Role::Library,
            storage: dir.to_path_buf(),
            processor_config: None,
            library: Some(config),
            reason: String::new(),
        }
    }

    /// A store in `dir/models` with downloads on or off.
    pub(crate) fn store_in(dir: &std::path::Path, download: bool) -> ModelStore {
        ModelStore::new(
            bunko_ocr::models::StoreOptions {
                root: dir.join("models"),
                override_dir: Some(dir.join("over")),
                download,
            },
            bunko_ocr::models::Manifest::builtin(),
        )
    }

    /// Round 3, item 3: where every requested row is refused (hayai-nova, paddle-manga
    /// on a CPU without AVX2 and FMA) the download says so and fetches nothing, PP-OCR
    /// neither, and nothing counts as missing; with downloads off it still succeeds.
    /// A really empty request elsewhere behaves as before: it wants PP-OCR.
    #[test]
    fn a_download_whose_rows_are_all_refused_fetches_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let refused = library_with(tmp.path(), &[(models::HAYAI, None), (models::PADDLE, None)]);
        let offline = store_in(tmp.path(), false);
        download_in(&refused, None, &offline, true, false).unwrap();
        download_in(&refused, Some(models::HAYAI), &offline, true, false).unwrap();
        assert!(!wanted_missing_in(
            &refused,
            &store_in(tmp.path(), true),
            true
        ));
        assert!(!tmp.path().join("models").exists());
        // Nothing requested, on a CPU that runs the packs: PP-OCR, as before.
        let empty = library_with(tmp.path(), &[]);
        assert!(wanted_missing_in(
            &empty,
            &store_in(tmp.path(), true),
            false
        ));
        assert!(download_in(&empty, None, &offline, false, false).is_err());
    }

    /// Round 3, item 3: a runnable PP-OCR row beside a refused paddle-manga row on
    /// ctd-lines: the detector of the refused row is not fetched (offline, its file
    /// missing, the download still succeeds with PP-OCR's files in place).
    #[cfg(feature = "gpl-models")]
    #[test]
    fn a_refused_rows_detector_is_not_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        let mixed = library_with(
            tmp.path(),
            &[(models::PPOCR, None), (models::PADDLE, Some(models::CTD))],
        );
        let offline = store_in(tmp.path(), false);
        for id in models::ppocr_ids() {
            let f = offline.manifest().get(id).unwrap();
            let p = tmp.path().join("over").join(&f.path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        download_in(&mixed, None, &offline, true, false).unwrap();
        // #181 item 2: the missing check skips it as the download does; the files of
        // the row that runs are in place, so nothing is missing.
        let online = store_in(tmp.path(), true);
        assert!(!wanted_missing_in(&mixed, &online, true));
        assert!(wanted_missing_in(&mixed, &online, false));
    }

    /// Without the OCR backend the rows still count the models-v1 files, say why the
    /// packages are not counted, and the total is still the folder (stamps as other).
    #[test]
    fn without_a_backend_the_total_is_still_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = bunko_core::Config::default();
        // hayai-nova, the default row.
        config.ocr.generations = vec![bunko_core::generations::default_generation("g-1")];
        assert_eq!(config.ocr.generations[0].engine, models::HAYAI);
        let target = OcrTarget {
            role: Role::Library,
            storage: tmp.path().to_path_buf(),
            processor_config: None,
            library: Some(config),
            reason: String::new(),
        };
        let store = target.engine_config(Backend::Auto).store();
        let mut want = 0;
        for id in models::ppocr_ids() {
            let f = store.manifest().get(id).unwrap();
            let p = store.store_path(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::File::create(&p).unwrap().set_len(f.size).unwrap();
            std::fs::write(p.with_extension("verified"), "ok").unwrap();
            want += f.size;
        }
        let p = plan_unopened(&target, &wanted_rows(&target, None), false);
        assert_eq!(p.total.in_use, want);
        assert_eq!(p.total.other, 3 * 2);
        assert_eq!(p.total.disk, want + 6);
        let hayai = p
            .engines
            .iter()
            .find(|e| e.engine == models::HAYAI)
            .unwrap();
        assert!(hayai.used);
        assert!(
            hayai
                .package_error
                .as_deref()
                .is_some_and(|e| e.contains("not known until the OCR backend has loaded")),
            "{hayai:?}"
        );
        assert!(
            hayai
                .details
                .iter()
                .any(|d| d.ends_with("to download besides its compiled package")),
            "{:?}",
            hayai.details
        );
    }

    /// A processor's wants that differ only by detector are one row to fetch for, and
    /// the detector they name is wanted (an older library names none).
    #[test]
    fn a_processor_wants_its_rows_detectors() {
        let dir = tempfile::tempdir().unwrap();
        let target = OcrTarget {
            role: Role::Processor,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: None,
            reason: String::new(),
        };
        let want = |detector: Option<&str>| bunko_proto::EngineWant {
            engine: models::PADDLE.into(),
            precision: "auto-accuracy".into(),
            detector: detector.map(str::to_string),
        };
        bunko_processor::wants::write(dir.path(), &[want(None), want(Some("ctd-lines"))]).unwrap();
        assert_eq!(
            wanted_rows(&target, None),
            [(models::PADDLE.to_string(), "auto-accuracy".to_string())]
        );
        assert_eq!(
            wanted_detectors(&target, None),
            [(
                models::PADDLE.to_string(),
                "auto-accuracy".to_string(),
                "ctd-lines".to_string(),
                None
            )]
        );
        assert!(wanted_detectors(&target, Some(models::PADDLE)).is_empty());
    }

    /// I7 + I8: on a CPU without AVX2 and FMA with no GPU pack, the libtorch rows are
    /// skipped (not downloaded, not failed) and the models panel does not advise
    /// installing a pack for them.
    #[test]
    fn rows_this_cpu_cannot_run_are_skipped_without_install_advice() {
        let rows = |v: &[&str]| -> Vec<(String, String)> {
            v.iter()
                .map(|e| (e.to_string(), "auto-accuracy".to_string()))
                .collect()
        };
        let (kept, skipped) = split_refused(
            rows(&[
                "hayai-nova",
                "ppocr-manga",
                "nar-small",
                "paddle-manga",
                "hayai-nova",
            ]),
            true,
        );
        assert_eq!(kept, rows(&["ppocr-manga", "nar-small"]));
        assert_eq!(skipped, ["hayai-nova", "paddle-manga"]);
        assert_eq!(
            split_refused(rows(&["hayai-nova"]), false).0,
            rows(&["hayai-nova"])
        );
        assert!(skipped_refusal(&bunko_ocr::models::cpu_torch_refusal(
            "hayai-nova"
        )));
        assert!(!skipped_refusal("no compiled package"));
        // On such a CPU the backend's error is the refusal, and nothing is added to it.
        let refusal = bunko_ocr::models::cpu_pack_refusal();
        assert_eq!(backend_missing(false, &refusal), refusal);
        assert!(!refusal.contains("install-ocr") && !refusal.contains("GPU"));
        let missing = "no libtorch backend pack in backends";
        assert!(backend_missing(true, missing).contains("install-ocr"));
    }

    /// The server plans a text-box row on its CPU route from what a worker whose
    /// libtorch backend did not open reported (the text-box engines read without it),
    /// as `models list` does with the backend missing; the other recognizers' compiled
    /// packages say why not. Before any report, the text-box packages are not known.
    #[cfg(feature = "nc-models")]
    #[test]
    fn a_reported_text_box_row_is_planned_without_the_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = bunko_core::Config::default();
        let mut row = bunko_core::generations::default_generation("g-1");
        row.engine = models::NAR.to_string();
        config.ocr.generations = vec![row];
        let target = OcrTarget {
            role: Role::Library,
            storage: tmp.path().to_path_buf(),
            processor_config: None,
            library: Some(config),
            reason: String::new(),
        };
        let rows = wanted_rows(&target, None);
        assert!(rows.iter().any(|(e, _)| e == models::NAR), "{rows:?}");
        let reported = ReportedPackages {
            backend_error: Some(backend_missing(true, "no pack found")),
            needs: bunko_core::engines::PRECISION_MODES
                .iter()
                .map(|mode| ReportedNeed {
                    engine: models::NAR.to_string(),
                    mode: mode.to_string(),
                    need: Ok(NeedFacts {
                        device: "cpu".into(),
                        label: "CPU".into(),
                        precision: "fp32".into(),
                        targets: Vec::new(),
                        fallback: Some("no pack found".into()),
                        vulkan_runtimes: None,
                    }),
                })
                .collect(),
        };
        let p = plan_reported(&target, &rows, &reported, false);
        let nar = p.engines.iter().find(|e| e.engine == models::NAR).unwrap();
        assert!(nar.used);
        assert_eq!(nar.package_error, None, "{nar:?}");
        assert!(
            nar.packages
                .iter()
                .any(|k| k.device == "cpu" && k.target.as_deref() == Some("onnx")),
            "{nar:?}"
        );
        for id in models::textbox_ids(models::NAR) {
            assert!(nar.files.iter().any(|f| f.id == id), "{id}: {nar:?}");
        }
        let hayai = p
            .engines
            .iter()
            .find(|e| e.engine == models::HAYAI)
            .unwrap();
        assert!(
            hayai
                .package_error
                .as_deref()
                .is_some_and(|e| e.contains("not installed here")),
            "{hayai:?}"
        );

        let p = plan_unopened(&target, &rows, false);
        let nar = p.engines.iter().find(|e| e.engine == models::NAR).unwrap();
        assert!(
            nar.package_error
                .as_deref()
                .is_some_and(|e| e.contains(UNKNOWN_PACKAGES)),
            "{nar:?}"
        );
    }

    /// A worker whose libtorch backend does not open still reports the text-box
    /// engines (their CPU route), and nothing for the recognizers that need it.
    #[cfg(feature = "nc-models")]
    #[test]
    fn a_worker_without_the_backend_reports_the_text_box_engines() {
        let tmp = tempfile::tempdir().unwrap();
        let pipeline = bunko_engines::EnginePipeline::new(bunko_engines::EngineConfig::new(
            tmp.path().join("models"),
            Backend::Cpu,
        ));
        let r = ReportedPackages::of(&pipeline);
        // A pack in reach (MOKURO_TORCH_PACK) opens the backend: nothing to check.
        if r.backend_error.is_none() {
            return;
        }
        let engines: std::collections::BTreeSet<&str> =
            r.needs.iter().map(|n| n.engine.as_str()).collect();
        assert!(engines.contains(models::NAR), "{r:?}");
        assert!(engines.contains(models::CHARSPOT), "{r:?}");
        assert!(!engines.contains(models::HAYAI), "{r:?}");
        assert!(!engines.contains(models::PADDLE), "{r:?}");
        for n in &r.needs {
            if let Ok(f) = &n.need {
                assert_eq!(f.device, "cpu", "{n:?}");
            }
        }
    }
}
