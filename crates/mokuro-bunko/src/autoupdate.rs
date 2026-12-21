//! Automatic updates in the binary (opt-in: `update.auto` for the server,
//! `processor.auto_update` for a processor; docs/configuration.md "Automatic updates").
//!
//! A release is one unit: the `mokuro-bunko` binary, its OCR backend pack (a binary opens
//! the packs of `abi::OLDEST_PACK_RELEASE` up to its own release) and the models its
//! compiled-in manifests name. [`Installer`] installs one:
//!
//! 1. fetch release X's signed `release.json`, download and check X's executable next
//!    to the running one (`bunko_update::Updater::stage`) — never a downgrade;
//! 2. run that NEW executable's `update prefetch` (hidden command): it stages X's pack
//!    for the variant installed here (`<backends>/.staging-<variant>`, signature +
//!    sha256 + every file, the host's requirements, the disk space), loads it in that
//!    process (a GPU pack must find its GPU), and fetches X's models with it. When the
//!    installed pack is one X opens (the same pack), it loads that one instead and stages
//!    nothing: only the executable switches. Nothing installed has changed yet; any
//!    failure ends the attempt here;
//! 3. switch both together (once this server's OCR worker, which has the pack open, is
//!    gone: [`WORKER_GONE_WAIT`]): the running executable is copied aside
//!    (`.mokuro-bunko-previous`), the installed pack moves to `.prev-<name>`, the staged
//!    one takes its place, the executable is replaced, and `<storage>/.update.json`
//!    ([`Marker`]) says what happened. The caller restarts.
//!
//! At the next start [`after_restart`] reads the marker, which stays until the update is
//! settled, so a start that is stopped halfway leaves it to the next one. Release X
//! checks its pack in a child process (`install-ocr --probe`, the pack this role will
//! really open; at most [`PROBE_WAIT`]). If it does not load, X rolls back BOTH (the previous executable and pack come back), marks
//! X blocked (`.update-blocked.json`: no automatic retry of X) and restarts into the
//! previous release, which raises a `fail` problem ("update to X rolled back: …"). If
//! it loads, the kept copies are deleted and the status says "Updated to X".

use bunko_control::{Problem, UpdateView};
use bunko_core::temp_names::{BACKEND_DOWNLOAD, BACKEND_FAILED, BACKEND_PREVIOUS};
use bunko_update::auto::{Blocked, InstallFailure, Marker, ReleaseInstaller};
use bunko_update::tools::Windowless;
use futures_util::future::BoxFuture;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How long an update waits for this server's OCR worker to be gone before the switch.
/// While the update waits nothing new is claimed and no benchmark starts (the manual
/// "Update now" holds new work as the automatic update does), so the worker leaves when
/// idle (a minute after its last volume). Still running after that, the switch does not
/// happen: Windows cannot move a pack whose libraries a process has loaded, and
/// elsewhere the worker would read files of a pack moved away.
pub const WORKER_GONE_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// How long the check of a new release's pack may take before it counts as failed. The
/// prefetch loaded the same pack on this machine minutes before.
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The starts that may be stopped during that check. The next one rolls back without
/// checking: a pack that takes the machine down with it would do so at every start.
const MAX_CHECKS: u32 = 3;

/// Exit code of `update prefetch` when only the owner can fix what failed.
pub const PREFETCH_NEEDS_OWNER: i32 = 3;

/// Which instance installs: what the prefetch child and the probe child are told.
#[derive(Debug, Clone)]
pub enum Who {
    /// The library server: `-c <config>` (as this process got it, if it did).
    Library { cli_config: Option<PathBuf> },
    /// A processor: its `processor.yaml` (full build).
    #[cfg_attr(not(feature = "ocr"), allow(dead_code))]
    Processor { config: PathBuf },
}

impl Who {
    fn args(&self) -> Vec<std::ffi::OsString> {
        match self {
            Who::Library {
                cli_config: Some(c),
            } => vec!["-c".into(), c.clone().into()],
            _ => Vec::new(),
        }
    }
}

/// The result line of `update prefetch`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PrefetchResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub needs_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// The staged pack (absent: no pack installed here, or the lite build).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<StagedPackInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedPackInfo {
    /// The backends directory (the staging and the installed pack are in it).
    pub root: PathBuf,
    pub staging: PathBuf,
    /// The directory name it takes when switched in (`torch-<variant>-<torch>`).
    pub name: String,
    pub variant: String,
}

/// The real [`ReleaseInstaller`] of this binary.
#[derive(Clone)]
pub struct Installer {
    inner: Arc<InstallerInner>,
}

struct InstallerInner {
    updater: bunko_update::Updater,
    who: Who,
    /// Where the marker goes (the instance's storage).
    storage: PathBuf,
    /// The library server's OCR worker, waited for before the switch.
    #[cfg(feature = "ocr")]
    worker: std::sync::OnceLock<Arc<crate::local_ocr::state::WorkerState>>,
}

impl Installer {
    /// `manifest_url` names the latest release; `public_key` is the config file's
    /// `update.public_key` (empty: the compiled-in key).
    pub fn new(
        manifest_url: &str,
        channel: &str,
        public_key: &str,
        who: Who,
        storage: &Path,
    ) -> Installer {
        let (key, custom) = bunko_update::auto::release_key(public_key);
        if custom {
            tracing::warn!(
                "{}",
                bunko_update::auto::custom_key_warning(
                    &key,
                    "update.public_key in the config file"
                )
            );
        }
        let updater = bunko_update::Updater::new(manifest_url, channel, crate::update_flavor())
            .with_public_key(key);
        Installer {
            inner: Arc::new(InstallerInner {
                updater,
                who,
                storage: storage.to_path_buf(),
                #[cfg(feature = "ocr")]
                worker: std::sync::OnceLock::new(),
            }),
        }
    }

    /// The switch waits (at most [`WORKER_GONE_WAIT`]) for this server's OCR worker to
    /// be gone.
    #[cfg(feature = "ocr")]
    pub fn wait_for_worker(&self, worker: Arc<crate::local_ocr::state::WorkerState>) {
        let _ = self.inner.worker.set(worker);
    }

    async fn run(&self, version: String) -> Result<String, InstallFailure> {
        let i = &self.inner;
        let manifest = i
            .updater
            .fetch_version(&version)
            .await
            .map_err(update_failure)?;
        tracing::info!(
            "Automatic update: downloading mokuro-bunko {}",
            manifest.version
        );
        let staged = i.updater.stage(&manifest).await.map_err(update_failure)?;
        tracing::info!(
            "Update: {} checked; fetching its OCR backend pack and models with it",
            staged.binary.display()
        );
        let prefetch = match self.prefetch(&staged.binary).await {
            Ok(p) => p,
            Err(f) => {
                staged.discard();
                return Err(f);
            }
        };
        let to = staged.version.clone();
        #[cfg(feature = "ocr")]
        let worker = i.worker.get().map(|w| w.as_ref());
        #[cfg(not(feature = "ocr"))]
        let worker: Option<&()> = None;
        let storage = i.storage.clone();
        let pack = prefetch.pack.clone();
        or_drop_pack(
            pack.as_ref(),
            switch_once_gone(
                worker,
                WORKER_GONE_WAIT,
                staged,
                move |staged| {
                    let _switching = no_switch();
                    switch(staged, prefetch.pack.as_ref(), &storage)
                },
                bunko_update::Staged::discard,
            ),
        )
        .await?;
        Ok(to)
    }

    /// Run the staged executable's `update prefetch` and read its result line.
    async fn prefetch(&self, binary: &Path) -> Result<PrefetchResult, InstallFailure> {
        let i = &self.inner;
        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(i.who.args())
            .arg("update")
            .arg("prefetch")
            .arg("--manifest-url")
            .arg(i.updater.manifest_url());
        if let Who::Processor { config } = &i.who {
            cmd.arg("--processor-config").arg(config);
        }
        cmd.windowless()
            .env("NO_COLOR", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Just written by this process: see `retry_busy`.
        let mut child = bunko_update::tools::retry_busy(|| cmd.spawn()).map_err(|e| {
            InstallFailure::retry(format!("could not run {}: {e}", binary.display()))
        })?;
        // Its progress ("pack.tar.zst [1/2]: 25% of 900 MB") goes to the log as it comes,
        // not all at once when it is done.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let lines = async {
            let mut result: Option<PrefetchResult> = None;
            if let Some(out) = stdout {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.starts_with('{') {
                        if let Ok(r) = serde_json::from_str(&line) {
                            result = Some(r);
                        }
                    } else if !line.trim().is_empty() {
                        tracing::info!("prefetch: {line}");
                    }
                }
            }
            result
        };
        let errors = async {
            let mut last = String::new();
            if let Some(err) = stderr {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        tracing::debug!("prefetch (stderr): {line}");
                        last = line;
                    }
                }
            }
            last
        };
        let (result, last_err) = tokio::join!(lines, errors);
        let status = child
            .wait()
            .await
            .map_err(|e| InstallFailure::retry(format!("waiting for {}: {e}", binary.display())))?;
        match result {
            Some(r) if r.ok && status.success() => Ok(r),
            Some(r) => Err(InstallFailure {
                message: r
                    .message
                    .unwrap_or_else(|| "the new release's prefetch failed".into()),
                needs_owner: r.needs_owner,
                action: r.action,
            }),
            None => Err(InstallFailure::retry(format!(
                "the new release's prefetch failed ({}): {}",
                status,
                if last_err.is_empty() {
                    "no output"
                } else {
                    &last_err
                }
            ))),
        }
    }
}

impl ReleaseInstaller for Installer {
    fn install(&self, version: String) -> BoxFuture<'static, Result<String, InstallFailure>> {
        let me = self.clone();
        Box::pin(async move { me.run(version).await })
    }
}

/// An updater error as an automatic-update failure (the owner's part named).
pub fn update_failure(e: bunko_update::UpdateError) -> InstallFailure {
    use bunko_update::UpdateError as E;
    let message = e.to_string();
    match &e {
        E::BadSignature => InstallFailure::owner(
            message,
            "The release is not signed by the release key: it is not installed. If you use a mirror or a fork, check update.manifest_url (and update.public_key) in the config file.",
        ),
        E::NoSpace(_) => InstallFailure::owner(
            message,
            "Free disk space next to the mokuro-bunko executable, then wait for the next try (or install by hand).",
        ),
        E::Managed(by) => InstallFailure::owner(
            message.clone(),
            format!("This install is managed by {by}: update it there."),
        ),
        E::NoArtifact { .. } => InstallFailure::owner(
            message,
            "This release has no download for this platform/flavor: install it by hand.",
        ),
        _ => InstallFailure::retry(message),
    }
}

/// The result of `switched`; when it failed, the unpacked `pack` it was to switch in goes
/// (gigabytes; the next attempt unpacks it again from its download).
async fn or_drop_pack(
    pack: Option<&StagedPackInfo>,
    switched: impl Future<Output = Result<(), InstallFailure>>,
) -> Result<(), InstallFailure> {
    let r = switched.await;
    if let (Err(_), Some(p)) = (&r, pack) {
        let _ = std::fs::remove_dir_all(&p.staging);
    }
    r
}

/// Run `switch` (on a blocking thread) once this server's OCR worker is gone, none
/// starting until it is done (`worker`: none for a processor, which has no worker).
/// Still running after `wait`, the worker has the pack open: nothing is switched, the
/// staged release is discarded, and the attempt fails to be tried again later (the
/// automatic update's backoff; "Update now" says why).
async fn switch_once_gone<W: WorkerGone, S: Send + 'static>(
    worker: Option<&W>,
    wait: std::time::Duration,
    staged: S,
    switch: impl FnOnce(S) -> Result<(), InstallFailure> + Send + 'static,
    discard: impl FnOnce(S),
) -> Result<(), InstallFailure> {
    let no_worker = match worker {
        Some(w) => match w.lock_out(wait).await {
            Some(locked) => Some(locked),
            None => {
                discard(staged);
                tracing::warn!(
                    "Update: this server's OCR worker still runs after {} s; nothing was switched",
                    wait.as_secs()
                );
                return Err(InstallFailure::retry(format!(
                    "this server's OCR worker was still running after {} s (it has the OCR backend open); nothing was changed",
                    wait.as_secs()
                )));
            }
        },
        None => None,
    };
    // Kept by the switch itself: it goes on when whoever waits for it is gone (a server
    // that stops meanwhile), and no worker may start under it.
    bunko_core::mem::spawn_blocking(move || {
        let _no_worker = no_worker;
        switch(staged)
    })
    .await
    .map_err(|e| InstallFailure::retry(format!("the switch stopped: {e}")))?
}

/// What the switch waits for ([`switch_once_gone`]): this server's OCR worker gone, and
/// none started until the guard goes.
trait WorkerGone: Sync {
    type Locked: Send + 'static;
    fn lock_out(&self, wait: std::time::Duration) -> BoxFuture<'_, Option<Self::Locked>>;
}

/// The lite build has no OCR worker.
impl WorkerGone for () {
    type Locked = ();
    fn lock_out(&self, _wait: std::time::Duration) -> BoxFuture<'_, Option<()>> {
        Box::pin(async { Some(()) })
    }
}

#[cfg(feature = "ocr")]
impl WorkerGone for crate::local_ocr::state::WorkerState {
    type Locked = tokio::sync::OwnedRwLockWriteGuard<()>;
    fn lock_out(&self, wait: std::time::Duration) -> BoxFuture<'_, Option<Self::Locked>> {
        Box::pin(async move {
            if let Some(pid) = self.running() {
                tracing::info!("Update: waiting for this server's OCR worker (pid {pid}) to stop");
            }
            self.lock_out_when_gone(wait).await
        })
    }
}

/// Switch the binary and the pack together (see the module docs). On an error nothing
/// has changed.
fn switch(
    staged: bunko_update::Staged,
    pack: Option<&StagedPackInfo>,
    storage: &Path,
) -> Result<(), InstallFailure> {
    let from = bunko_core::VERSION.to_string();
    let to = staged.version.clone();
    // Until the marker names the pack that is kept: another program here that starts
    // meanwhile must not take it for a leftover (crate::pack_removal::sweep).
    #[cfg(feature = "ocr")]
    let _lock = match pack.map(|p| crate::cmd::install_ocr::try_lock_installs(&p.root)) {
        Some(None) => {
            staged.discard();
            return Err(InstallFailure::retry(
                "an OCR install on this machine is running; nothing was changed",
            ));
        }
        held => held,
    };
    if let Err(e) = bunko_update::backup_running() {
        staged.discard();
        return Err(InstallFailure::retry(format!(
            "could not keep a copy of the running executable: {e}"
        )));
    }
    // The pack first (easy to undo), then the executable.
    let mut moved: Option<(PathBuf, PathBuf)> = None; // (installed, kept as .prev-)
    let mut placed: Option<PathBuf> = None;
    let mut prev_name = None;
    if let Some(p) = pack {
        match switch_pack(p) {
            Ok((m, dest, prev)) => {
                moved = m;
                placed = Some(dest);
                prev_name = prev;
            }
            Err(e) => {
                staged.discard();
                bunko_update::drop_previous();
                return Err(InstallFailure::retry(format!(
                    "could not switch the backend pack: {e}"
                )));
            }
        }
    }
    let undo_pack = |moved: &Option<(PathBuf, PathBuf)>,
                     placed: &Option<PathBuf>,
                     p: Option<&StagedPackInfo>| {
        if let (Some(dest), Some(p)) = (placed, p) {
            let _ = std::fs::rename(dest, &p.staging);
            let _ = std::fs::remove_dir_all(&p.staging);
        }
        if let Some((installed, kept)) = moved {
            let _ = std::fs::rename(kept, installed);
        }
    };
    let marker = Marker {
        kind: "binary".into(),
        from: from.clone(),
        to: to.clone(),
        at: bunko_update::auto::now_rfc3339(),
        pack: pack.map(|p| p.name.clone()),
        prev_pack: prev_name,
        pack_root: pack.map(|p| p.root.clone()),
        reason: None,
        checks: 0,
    };
    if let Err(e) = marker.write(storage) {
        undo_pack(&moved, &placed, pack);
        staged.discard();
        bunko_update::drop_previous();
        return Err(InstallFailure::retry(format!(
            "could not write {}: {e}",
            Marker::path(storage).display()
        )));
    }
    if let Err(e) = staged.commit() {
        undo_pack(&moved, &placed, pack);
        Marker::clear(storage);
        bunko_update::drop_previous();
        return Err(InstallFailure::retry(format!(
            "could not replace the executable: {e}"
        )));
    }
    if let Some(p) = pack {
        // The downloaded archive is unpacked and switched in: not needed any more.
        let _ = std::fs::remove_dir_all(p.root.join(BACKEND_DOWNLOAD.name("")));
    }
    tracing::info!(
        "Update: switched to mokuro-bunko {to}{} (kept {from} until it has loaded)",
        pack.map(|p| format!(" with its {} backend pack", p.variant))
            .unwrap_or_default()
    );
    Ok(())
}

/// Move the installed pack of the staged variant aside as `.prev-<name>` and the staged
/// one in. Returns (moved: (installed, kept)), the new directory, the kept name.
#[allow(clippy::type_complexity)]
fn switch_pack(
    p: &StagedPackInfo,
) -> std::io::Result<(Option<(PathBuf, PathBuf)>, PathBuf, Option<String>)> {
    let current = installed_pack_of(&p.root, &p.variant);
    let mut moved = None;
    let mut prev_name = None;
    if let Some(dir) = current {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let kept = p.root.join(BACKEND_PREVIOUS.name(&name));
        let _ = std::fs::remove_dir_all(&kept);
        std::fs::rename(&dir, &kept)?;
        moved = Some((dir, kept));
        prev_name = Some(name);
    }
    let dest = p.root.join(&p.name);
    if let Err(e) = std::fs::rename(&p.staging, &dest) {
        if let Some((installed, kept)) = &moved {
            let _ = std::fs::rename(kept, installed);
        }
        return Err(e);
    }
    Ok((moved, dest, prev_name))
}

/// The installed pack directory of `variant` under `root` (any release), if any.
fn installed_pack_of(root: &Path, variant: &str) -> Option<PathBuf> {
    bunko_update::backend::installed(root)
        .into_iter()
        .find(|(_, m)| m.variant == variant)
        .map(|(d, _)| d)
}

/// Held while an update's files are switched: see [`no_switch`].
static SWITCHING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Wait for a switch in progress (a few renames and a copy of the executable) and let
/// none begin while the guard lives: for the end of this process, which must not come
/// between the pack and the executable.
pub fn no_switch() -> std::sync::MutexGuard<'static, ()> {
    SWITCHING.lock().unwrap_or_else(|p| p.into_inner())
}

/// What [`after_restart`] found, for the status.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StartReport {
    pub view: Option<UpdateView>,
    pub problems: Vec<Problem>,
}

fn view(
    state: &str,
    version: &str,
    from: Option<&str>,
    message: Option<String>,
    auto: bool,
) -> UpdateView {
    UpdateView {
        state: state.into(),
        version: Some(version.to_string()),
        from: from.map(str::to_string),
        message,
        auto,
        since: Some(bunko_update::auto::now_rfc3339()),
    }
}

/// The problem a rolled-back (or refused) version raises while it is blocked.
pub fn blocked_problem(b: &Blocked) -> Problem {
    Problem::update_needs_you(
        format!("The update to {} was rolled back: {}", b.version, b.reason),
        format!(
            "This machine stays on {}. Fix the cause, then install {} by hand ('mokuro-bunko update apply', or the admin panel's Updates card); automatic updates skip it until a newer release.",
            bunko_core::VERSION,
            b.version
        ),
    )
}

/// At start, before OCR or the processor loop: finish (or undo) an automatic update the
/// previous process made. `probe` checks the pack this role will open (a child
/// process); `Err(reason)` rolls back and does not return (it restarts into the
/// previous release). Only the full build has packs to check.
pub fn after_restart(
    storage: &Path,
    auto: bool,
    probe: impl FnOnce() -> Result<(), String>,
) -> StartReport {
    bunko_update::sweep_staging();
    let blocked = Blocked::read(storage);
    let Some(mut m) = Marker::read(storage) else {
        return match blocked {
            Some(b) if bunko_update::auto::is_newer(&b.version, bunko_core::VERSION) => {
                StartReport {
                    view: Some(view(
                        "blocked",
                        &b.version,
                        None,
                        Some(b.reason.clone()),
                        auto,
                    )),
                    problems: vec![blocked_problem(&b)],
                }
            }
            Some(_) => {
                // This release is at or past the blocked one: it is history.
                Blocked::clear(storage);
                StartReport::default()
            }
            None => StartReport::default(),
        };
    };
    match m.kind.as_str() {
        "binary" if m.took(bunko_core::VERSION) => {
            if m.pack.is_some()
                && let Err(reason) = check(storage, &mut m, probe)
            {
                tracing::error!(
                    "Automatic update: mokuro-bunko {} cannot load its OCR backend here ({reason}); rolling back to {}",
                    m.to,
                    m.from
                );
                rollback(storage, &m, &reason);
            }
            if let (Some(root), Some(prev)) = (&m.pack_root, &m.prev_pack) {
                let _ = std::fs::remove_dir_all(root.join(BACKEND_PREVIOUS.name(prev)));
            }
            bunko_update::drop_previous();
            Blocked::clear(storage);
            Marker::clear(storage);
            tracing::info!(
                "Automatic update: now running mokuro-bunko {} (was {}){}",
                m.to,
                m.from,
                if m.pack.is_some() {
                    "; its OCR backend pack loads"
                } else {
                    ""
                }
            );
            StartReport {
                view: Some(view(
                    "updated",
                    &m.to,
                    Some(&m.from),
                    Some(format!("updated from {}", m.from)),
                    auto,
                )),
                problems: Vec::new(),
            }
        }
        "binary" => {
            // The executable did not change (a launcher started an old copy?).
            let reason = format!(
                "after installing it, this machine still started {}",
                bunko_core::VERSION
            );
            tracing::error!("Automatic update to {}: {reason}", m.to);
            let b = Blocked {
                version: m.to.clone(),
                reason: reason.clone(),
                at: bunko_update::auto::now_rfc3339(),
            };
            let _ = b.write(storage);
            // This is the release the kept pack belongs to: the pair is whole again.
            if m.from.trim_start_matches('v') == bunko_core::VERSION {
                restore_pack(&m);
            }
            bunko_update::drop_previous();
            Marker::clear(storage);
            StartReport {
                view: Some(view("blocked", &m.to, None, Some(reason), auto)),
                problems: vec![blocked_problem(&b)],
            }
        }
        "rollback" => {
            let reason = m
                .reason
                .clone()
                .unwrap_or_else(|| "it did not start".into());
            let b = Blocked {
                version: m.from.clone(),
                reason: reason.clone(),
                at: bunko_update::auto::now_rfc3339(),
            };
            let _ = b.write(storage);
            Marker::clear(storage);
            tracing::error!(
                "Automatic update: the update to {} was rolled back ({reason}); running {} again",
                m.from,
                bunko_core::VERSION
            );
            StartReport {
                view: Some(view(
                    "blocked",
                    &m.from,
                    None,
                    Some(format!("rolled back: {reason}")),
                    auto,
                )),
                problems: vec![blocked_problem(&b)],
            }
        }
        _ => {
            Marker::clear(storage);
            StartReport::default()
        }
    }
}

/// `probe` of the update `m`, counted in its marker first: Err after [`MAX_CHECKS`]
/// starts that were stopped before their check was done.
fn check(
    storage: &Path,
    m: &mut Marker,
    probe: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if m.checks >= MAX_CHECKS {
        return Err(format!(
            "the check of it was cut short at {} starts",
            m.checks
        ));
    }
    m.checks += 1;
    if let Err(e) = m.write(storage) {
        tracing::warn!("could not write {}: {e}", Marker::path(storage).display());
    }
    probe()
}

/// Put the pack the update `m` replaced back in place of the one it brought. Nothing to
/// do when none is kept: there was none, or it is back already (a rollback that was
/// stopped after this step).
fn restore_pack(m: &Marker) {
    let (Some(root), Some(pack), Some(prev)) = (&m.pack_root, &m.pack, &m.prev_pack) else {
        return;
    };
    let kept = root.join(BACKEND_PREVIOUS.name(prev));
    if !kept.is_dir() {
        return;
    }
    let failed = root.join(BACKEND_FAILED.name(pack));
    let _ = std::fs::remove_dir_all(&failed);
    let _ = std::fs::rename(root.join(pack), &failed);
    if let Err(e) = std::fs::rename(&kept, root.join(prev)) {
        tracing::error!("could not restore the backend pack {prev}: {e}");
    }
    let _ = std::fs::remove_dir_all(&failed);
}

/// Undo the switch `m` describes (pack and executable), leave a `rollback` marker and
/// restart into the previous release. Returns only when that fails (then this release
/// keeps running, without OCR, and says so).
fn rollback(storage: &Path, m: &Marker, reason: &str) {
    let reason = format!("its OCR backend failed to load on this machine: {reason}");
    match (&m.pack_root, &m.pack, &m.prev_pack) {
        // Nothing was replaced: the new pack goes all the same.
        (Some(root), Some(pack), None) => {
            let _ = std::fs::remove_dir_all(root.join(pack));
        }
        _ => restore_pack(m),
    }
    let back = Marker {
        kind: "rollback".into(),
        from: m.to.clone(),
        to: m.from.clone(),
        at: bunko_update::auto::now_rfc3339(),
        pack: m.prev_pack.clone(),
        prev_pack: None,
        pack_root: m.pack_root.clone(),
        reason: Some(reason.clone()),
        checks: 0,
    };
    let _ = Blocked {
        version: m.to.clone(),
        reason: reason.clone(),
        at: back.at.clone(),
    }
    .write(storage);
    match bunko_update::restore_previous() {
        Ok(()) => {
            let _ = back.write(storage);
            tracing::error!(
                "Automatic update: rolled back to mokuro-bunko {}; restarting into it",
                m.from
            );
            let Err(e) = bunko_update::restart();
            tracing::error!("rollback: could not restart: {e}; start mokuro-bunko again");
            std::process::exit(bunko_update::RESTART_EXIT_CODE);
        }
        Err(e) => tracing::error!(
            "rollback: could not restore mokuro-bunko {}: {e}; this release runs on without its OCR backend",
            m.from
        ),
    }
}

/// The probe child: `<exe> [-c config] install-ocr --probe [--processor]` (the pack the
/// role really opens, with this process's environment).
pub fn probe_child(who: &Who) -> Result<(), String> {
    let exe = bunko_update::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(who.args()).arg("install-ocr").arg("--probe");
    if let Who::Processor { config } = who {
        cmd.arg("--processor")
            .env("MOKURO_PROCESSOR_CONFIG", config);
    }
    cmd.env("NO_COLOR", "1");
    let (loads, stdout, stderr) = output_within(&mut cmd, PROBE_WAIT)?;
    for line in stdout.lines() {
        tracing::info!("backend probe: {line}");
    }
    if loads {
        return Ok(());
    }
    Err(stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("the probe failed")
        .trim()
        .trim_start_matches("Error: ")
        .trim_start_matches("the OCR backend does not load: ")
        .to_string())
}

/// Run `cmd`: whether it succeeded, its stdout and its stderr. After `wait` it is stopped
/// and that is an error (a driver can hang while a pack loads, and the start with it).
fn output_within(
    cmd: &mut std::process::Command,
    wait: std::time::Duration,
) -> Result<(bool, String, String), String> {
    use std::io::Read;
    fn read(mut from: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = from.read_to_end(&mut all);
            let _ = tx.send(all);
        });
        rx
    }
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run the probe: {e}"))?;
    let out = child.stdout.take().map(read);
    let err = child.stderr.take().map(read);
    let until = std::time::Instant::now() + wait;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer within {} s", wait.as_secs()));
            }
            Err(e) => return Err(format!("could not wait for the probe: {e}")),
        }
    };
    // Its output ends with it, unless something it started holds the pipe open.
    let text = |rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>| {
        rx.and_then(|rx| rx.recv_timeout(std::time::Duration::from_secs(5)).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    Ok((status.success(), text(out), text(err)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The switch waits for the worker to leave, and not past the bound. While it
    /// switches no worker starts (a spawn waits for it to end).
    #[cfg(feature = "ocr")]
    #[tokio::test]
    async fn the_switch_waits_for_the_ocr_worker_to_be_gone() {
        use crate::local_ocr::state::WorkerState;
        use std::time::{Duration, Instant};
        let worker = Arc::new(WorkerState::new());
        let wait = Duration::from_secs(10);
        let switched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran = |switched: &Arc<std::sync::atomic::AtomicBool>| {
            let switched = switched.clone();
            let worker = worker.clone();
            move |n: u32| {
                // A worker asked to start now waits for the switch to end.
                let permit = worker.spawn_permit();
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let blocked = rt
                    .block_on(tokio::time::timeout(Duration::from_millis(100), permit))
                    .is_err();
                assert!(blocked, "a worker could start under the switch");
                assert_eq!(n, 7);
                switched.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        };
        let none = |_: u32| panic!("nothing to discard");
        switch_once_gone(Some(worker.as_ref()), wait, 7, ran(&switched), none)
            .await
            .unwrap();
        assert!(
            switched.load(std::sync::atomic::Ordering::SeqCst),
            "none runs"
        );
        // A spawn may start again once the switch is done.
        drop(worker.spawn_permit().await);

        worker.spawned(41);
        let leaving = worker.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            leaving.exited(41);
        });
        let switched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = Instant::now();
        switch_once_gone(Some(worker.as_ref()), wait, 7, ran(&switched), none)
            .await
            .unwrap();
        assert!(t.elapsed() >= Duration::from_millis(200), "it waited");
        assert!(t.elapsed() < wait, "not the whole bound");
        assert!(switched.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A worker still running at the bound (a busy queue) is never switched under: the
    /// attempt fails with nothing changed (the staged release discarded) and says why.
    #[cfg(feature = "ocr")]
    #[tokio::test]
    async fn a_worker_still_running_at_the_bound_fails_the_switch_and_changes_nothing() {
        use crate::local_ocr::state::WorkerState;
        use std::time::{Duration, Instant};
        let worker = Arc::new(WorkerState::new());
        worker.spawned(42);
        let discarded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = discarded.clone();
        let t = Instant::now();
        let e = switch_once_gone(
            Some(worker.as_ref()),
            Duration::from_millis(300),
            7,
            |_: u32| -> Result<(), InstallFailure> { panic!("switched under a running worker") },
            move |n: u32| {
                assert_eq!(n, 7);
                d.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap_err();
        assert!(t.elapsed() >= Duration::from_millis(300), "bounded");
        assert!(discarded.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!e.needs_owner, "tried again later");
        assert!(
            e.message
                .contains("this server's OCR worker was still running after 0 s"),
            "{}",
            e.message
        );
        assert!(e.message.contains("nothing was changed"), "{}", e.message);
    }

    /// The switch goes on when whoever waited for it is gone, and no worker starts under
    /// it until it is done.
    #[cfg(feature = "ocr")]
    #[tokio::test]
    async fn no_worker_starts_under_a_switch_nobody_waits_for() {
        use std::time::Duration;
        let worker = Arc::new(crate::local_ocr::state::WorkerState::new());
        let (begun, has_begun) = tokio::sync::oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let w = worker.clone();
        let waiting = tokio::spawn(async move {
            let switch = move |_: u32| {
                let _ = begun.send(());
                let _ = finished.recv();
                Ok(())
            };
            switch_once_gone(Some(w.as_ref()), Duration::from_secs(10), 7, switch, |_| {}).await
        });
        has_begun.await.unwrap();
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        let start = tokio::time::timeout(Duration::from_millis(100), worker.spawn_permit()).await;
        assert!(start.is_err(), "a worker could start under the switch");
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(20), worker.spawn_permit())
            .await
            .expect("and once it is done one may");
    }

    #[test]
    fn prefetch_result_line() {
        let r = PrefetchResult {
            ok: true,
            pack: Some(StagedPackInfo {
                root: "/s/backends".into(),
                staging: "/s/backends/.staging-cpu".into(),
                name: "torch-cpu-2.13.0".into(),
                variant: "cpu".into(),
            }),
            ..Default::default()
        };
        let text = serde_json::to_string(&r).unwrap();
        assert!(text.starts_with("{\"ok\":true"), "{text}");
        assert_eq!(serde_json::from_str::<PrefetchResult>(&text).unwrap(), r);
    }

    #[test]
    fn pack_switch_keeps_the_previous_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write_pack = |d: &Path, version: &str| {
            std::fs::create_dir_all(d).unwrap();
            let m = serde_json::json!({
                "format": 1, "name": "torch-cpu-2.13.0", "variant": "cpu", "torch": "2.13.0",
                "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
                "library": "libbunko_torch.so", "bunko_version": version, "files": []
            });
            std::fs::write(d.join("pack.json"), m.to_string()).unwrap();
        };
        write_pack(&root.join("torch-cpu-2.13.0"), "0.7.0-alpha.1");
        write_pack(&root.join(".staging-cpu"), "0.7.0-alpha.2");
        let info = StagedPackInfo {
            root: root.to_path_buf(),
            staging: root.join(".staging-cpu"),
            name: "torch-cpu-2.13.0".into(),
            variant: "cpu".into(),
        };
        let (moved, dest, prev) = switch_pack(&info).unwrap();
        assert_eq!(prev.as_deref(), Some("torch-cpu-2.13.0"));
        assert!(moved.is_some());
        let now = std::fs::read_to_string(dest.join("pack.json")).unwrap();
        assert!(now.contains("0.7.0-alpha.2"));
        let kept = std::fs::read_to_string(root.join(".prev-torch-cpu-2.13.0/pack.json")).unwrap();
        assert!(kept.contains("0.7.0-alpha.1"));
        assert!(!root.join(".staging-cpu").exists());
    }

    #[test]
    fn a_blocked_version_is_reported_until_passed() {
        let dir = tempfile::tempdir().unwrap();
        let b = Blocked {
            version: "99.0.0".into(),
            reason: "its OCR backend failed to load on this machine: boom".into(),
            at: "x".into(),
        };
        b.write(dir.path()).unwrap();
        let r = after_restart(dir.path(), true, || Ok(()));
        assert_eq!(r.view.as_ref().unwrap().state, "blocked");
        assert!(
            r.problems[0].text.starts_with(
                "The update to 99.0.0 was rolled back: its OCR backend failed to load"
            )
        );
        assert_eq!(r.problems[0].kind.as_deref(), Some("update"));
        // A blocked version this release has passed is dropped.
        Blocked {
            version: "0.0.1".into(),
            ..b
        }
        .write(dir.path())
        .unwrap();
        assert_eq!(
            after_restart(dir.path(), true, || Ok(())),
            StartReport::default()
        );
        assert!(Blocked::read(dir.path()).is_none());
    }

    #[test]
    fn a_rollback_marker_blocks_that_version() {
        let dir = tempfile::tempdir().unwrap();
        Marker {
            kind: "rollback".into(),
            from: "99.0.0".into(),
            to: bunko_core::VERSION.into(),
            at: "x".into(),
            pack: None,
            prev_pack: None,
            pack_root: None,
            reason: Some("its OCR backend failed to load on this machine: no GPU".into()),
            checks: 0,
        }
        .write(dir.path())
        .unwrap();
        let r = after_restart(dir.path(), true, || Ok(()));
        let v = r.view.unwrap();
        assert_eq!(
            (v.state.as_str(), v.version.as_deref()),
            ("blocked", Some("99.0.0"))
        );
        assert_eq!(
            r.problems[0].text,
            "The update to 99.0.0 was rolled back: its OCR backend failed to load on this machine: no GPU"
        );
        assert!(Blocked::read(dir.path()).unwrap().blocks("99.0.0"));
    }

    #[test]
    fn a_proven_update_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backends");
        std::fs::create_dir_all(root.join(".prev-torch-cpu-2.13.0")).unwrap();
        Marker {
            kind: "binary".into(),
            from: "0.0.1".into(),
            to: bunko_core::VERSION.into(),
            at: "x".into(),
            pack: Some("torch-cpu-2.13.0".into()),
            prev_pack: Some("torch-cpu-2.13.0".into()),
            pack_root: Some(root.clone()),
            reason: None,
            checks: 0,
        }
        .write(dir.path())
        .unwrap();
        let mut probed = false;
        let r = after_restart(dir.path(), true, || {
            probed = true;
            Ok(())
        });
        assert!(probed, "the new pack is checked");
        let v = r.view.unwrap();
        assert_eq!(v.state, "updated");
        assert_eq!(v.from.as_deref(), Some("0.0.1"));
        assert!(!root.join(".prev-torch-cpu-2.13.0").exists());
    }

    /// An update of the pack `torch-cpu-2.13.0` in `<storage>/backends`: the new one in
    /// place, the old one kept (each with a file that says which).
    fn updated_pack(storage: &Path, from: &str, to: &str) -> (PathBuf, PathBuf) {
        let root = storage.join("backends");
        let name = "torch-cpu-2.13.0";
        let (new, kept) = (root.join(name), root.join(BACKEND_PREVIOUS.name(name)));
        for (dir, text) in [(&new, "new"), (&kept, "old")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("which"), text).unwrap();
        }
        Marker {
            kind: "binary".into(),
            from: from.into(),
            to: to.into(),
            at: "x".into(),
            pack: Some(name.into()),
            prev_pack: Some(name.into()),
            pack_root: Some(root),
            reason: None,
            checks: 0,
        }
        .write(storage)
        .unwrap();
        (new, kept)
    }

    fn which(pack: &Path) -> String {
        std::fs::read_to_string(pack.join("which")).unwrap()
    }

    /// A start that is stopped during the check leaves the update, and the way back, to
    /// the next one.
    #[test]
    fn a_start_stopped_during_the_check_leaves_it_to_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let (new, kept) = updated_pack(dir.path(), "0.0.1", bunko_core::VERSION);
        for _ in 0..MAX_CHECKS - 1 {
            let stopped = std::panic::catch_unwind(|| {
                after_restart(dir.path(), true, || panic!("the process is stopped here"))
            });
            assert!(stopped.is_err());
            assert!(kept.is_dir(), "the previous pack is still there");
        }
        let r = after_restart(dir.path(), true, || Ok(()));
        assert_eq!(r.view.unwrap().state, "updated");
        assert_eq!(which(&new), "new");
        assert!(!kept.exists());
        assert!(Marker::read(dir.path()).is_none());
    }

    /// A check that ends every start is not made for ever: the previous pack comes back.
    #[test]
    fn a_check_that_ends_every_start_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let (pack, kept) = updated_pack(dir.path(), "0.0.1", bunko_core::VERSION);
        for _ in 0..MAX_CHECKS {
            let _ = std::panic::catch_unwind(|| {
                after_restart(dir.path(), true, || panic!("the process is stopped here"))
            });
        }
        // (No previous executable here, so this release runs on.)
        after_restart(dir.path(), true, || panic!("checked once more"));
        assert_eq!(which(&pack), "old");
        assert!(!kept.exists());
        assert!(Marker::read(dir.path()).is_none());
    }

    /// The previous executable started again: the pack it needs is put back, not deleted.
    #[test]
    fn an_update_that_did_not_take_gets_its_pack_back() {
        let dir = tempfile::tempdir().unwrap();
        let (pack, kept) = updated_pack(dir.path(), bunko_core::VERSION, "99.0.0");
        let r = after_restart(dir.path(), true, || panic!("nothing to check"));
        assert_eq!(r.view.unwrap().state, "blocked");
        assert_eq!(which(&pack), "old");
        assert!(!kept.exists());
        assert_eq!(
            std::fs::read_dir(pack.parent().unwrap()).unwrap().count(),
            1
        );
        assert!(Marker::read(dir.path()).is_none());
        // a second look at the same update finds nothing to undo
        restore_pack(&Marker {
            kind: "binary".into(),
            from: bunko_core::VERSION.into(),
            to: "99.0.0".into(),
            at: "x".into(),
            pack: Some("torch-cpu-2.13.0".into()),
            prev_pack: Some("torch-cpu-2.13.0".into()),
            pack_root: pack.parent().map(Path::to_path_buf),
            reason: None,
            checks: 0,
        });
        assert_eq!(which(&pack), "old");
    }

    /// An update given up because the worker does not leave takes the pack it unpacked
    /// with it, each time.
    #[cfg(feature = "ocr")]
    #[tokio::test]
    async fn an_update_given_up_leaves_no_unpacked_pack() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let worker = Arc::new(crate::local_ocr::state::WorkerState::new());
        worker.spawned(42);
        let pack = StagedPackInfo {
            root: dir.path().to_path_buf(),
            staging: dir.path().join(".staging-cpu"),
            name: "torch-cpu-2.13.0".into(),
            variant: "cpu".into(),
        };
        for _ in 0..3 {
            std::fs::create_dir_all(pack.staging.join("lib")).unwrap();
            or_drop_pack(
                Some(&pack),
                switch_once_gone(
                    Some(worker.as_ref()),
                    Duration::from_millis(20),
                    7,
                    |_: u32| -> Result<(), InstallFailure> { panic!("switched") },
                    |_: u32| {},
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    /// The check has a time limit; one that ends in time gives its output.
    #[cfg(unix)]
    #[test]
    fn a_check_that_hangs_is_stopped() {
        use std::time::{Duration, Instant};
        let sh = |script: &str, wait| {
            let mut cmd = std::process::Command::new("sh");
            output_within(cmd.arg("-c").arg(script), wait)
        };
        let t = Instant::now();
        let e = sh("exec sleep 50", Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("no answer within"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(20));
        assert_eq!(
            sh("echo out; echo err >&2; exit 3", Duration::from_secs(20)).unwrap(),
            (false, "out\n".into(), "err\n".into())
        );
    }
}
