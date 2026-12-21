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
//!    for the variant installed here (`<backends>/.staging-<variant>-<attempt>`, signature,
//!    sha256 and every file, the host's requirements, the disk space), loads it in that
//!    process (a GPU pack must find its GPU), and fetches X's models with it. When the
//!    installed pack is one X opens (the same pack), it loads that one instead and stages
//!    nothing: only the executable switches. Nothing installed has changed yet; any
//!    failure ends the attempt here;
//! 3. switch both together (once this server's OCR worker, which has the pack open, is
//!    gone: [`WORKER_GONE_WAIT`]): the running executable is copied aside
//!    (`.mokuro-bunko-previous`), `<storage>/.update.json` ([`Marker`]) says what is about
//!    to happen, the installed pack moves to `.prev-<name>`, the staged one takes its
//!    place, and the executable is replaced. The caller restarts.
//!
//! At the next start [`after_restart`] reads the marker, which stays until the update is
//! settled, so a start that is stopped halfway leaves it to the next one. Release X
//! checks its pack in a child process (`install-ocr --probe`, the pack this role will
//! really open; at most [`PROBE_WAIT`]). If it does not load, X rolls back BOTH (the
//! previous executable and pack come back), marks X blocked (`.update-blocked.json`: no
//! automatic retry of X) and restarts into the previous release, which raises a `fail`
//! problem ("update to X rolled back: …"). If it loads, the kept copies are deleted and
//! the status says "Updated to X". When either cannot be put back, the marker and the
//! kept copies stay, the status says so, and the next start tries again.

use bunko_control::{Problem, UpdateView};
use bunko_core::say_once;
use bunko_core::temp_names::{
    self, Attempt, BACKEND_DOWNLOAD, BACKEND_PREVIOUS, BACKEND_STAGING, NoLock,
};
use bunko_update::Installation;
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

/// How long the check of a new release's pack may take before it counts as failed: far
/// longer than the slowest load, for a driver that hangs would hold the start for ever.
pub const PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// How long the check's process may take to be gone once it is stopped.
const KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a start waits for an install into the shared backends folder before it leaves
/// a pack to be switched back to the next start.
const ROOT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// `<storage>/.update.lock`: held by whoever switches to an update or settles one.
const SETTLE_LOCK: &str = ".update.lock";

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
        // Both go when the switch does not happen, whoever is still waiting for it.
        switch_once_gone(
            worker,
            WORKER_GONE_WAIT,
            (staged, prefetch.pack.map(ReadyPack::new)),
            move |(staged, pack)| {
                SWITCHES.run(|| {
                    switch(
                        staged,
                        pack.as_ref(),
                        &storage,
                        &Installation::running().map_err(io_failure)?,
                    )
                })
            },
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
                        if let Ok(r) = serde_json::from_str::<PrefetchResult>(&line) {
                            let failed = !r.ok;
                            result = Some(r);
                            if failed {
                                break;
                            }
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
        tokio::pin!(lines, errors);
        let mut last_err = None;
        let result = loop {
            tokio::select! {
                result = &mut lines => break result,
                last = &mut errors, if last_err.is_none() => last_err = Some(last),
            }
        };
        if let Some(r) = result.as_ref().filter(|r| !r.ok) {
            // Not waited for: it may hang in the driver that made it fail. (It is stopped.)
            return Err(InstallFailure {
                message: r
                    .message
                    .clone()
                    .unwrap_or_else(|| "the new release's prefetch failed".into()),
                needs_owner: r.needs_owner,
                action: r.action.clone(),
            });
        }
        let last_err = match last_err {
            Some(last) => last,
            None => errors.await,
        };
        let status = child
            .wait()
            .await
            .map_err(|e| InstallFailure::retry(format!("waiting for {}: {e}", binary.display())))?;
        match result {
            Some(r) if status.success() => Ok(r),
            _ => Err(InstallFailure::retry(format!(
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

/// The unpacked pack the prefetch made ready, held for this process
/// ([`bunko_core::temp_names::Attempt`]): no clean-up and no other install takes it.
/// Dropped before it was switched in, it goes (gigabytes; the next attempt unpacks it again
/// from its download).
struct ReadyPack {
    info: StagedPackInfo,
    _attempt: Option<Attempt>,
}

impl ReadyPack {
    fn new(info: StagedPackInfo) -> ReadyPack {
        let name = info.staging.file_name().unwrap_or_default();
        let attempt = BACKEND_STAGING
            .of(&name.to_string_lossy())
            .and_then(|of| Attempt::take_over(&info.root, &BACKEND_STAGING, of));
        ReadyPack {
            info,
            _attempt: attempt,
        }
    }
}

impl Drop for ReadyPack {
    fn drop(&mut self) {
        if self.info.staging.is_dir() {
            temp_names::delete_folder(&self.info.staging);
        }
    }
}

/// Run `switch` (on a blocking thread) once this server's OCR worker is gone, none
/// starting until it is done (`worker`: none for a processor, which has no worker).
/// Still running after `wait`, the worker has the pack open: nothing is switched, the
/// staged release is dropped, and the attempt fails to be tried again later (the
/// automatic update's backoff; "Update now" says why).
async fn switch_once_gone<W: WorkerGone, S: Send + 'static>(
    worker: Option<&W>,
    wait: std::time::Duration,
    staged: S,
    switch: impl FnOnce(S) -> Result<(), InstallFailure> + Send + 'static,
) -> Result<(), InstallFailure> {
    let no_worker = match worker {
        Some(w) => match w.lock_out(wait).await {
            Some(locked) => Some(locked),
            None => {
                drop(staged);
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

fn io_failure(e: std::io::Error) -> InstallFailure {
    InstallFailure::retry(e.to_string())
}

/// The lock of the installs into the backends folder `root`, waited for at most `wait`.
fn lock_root(root: &Path, wait: std::time::Duration) -> Result<std::fs::File, String> {
    let path = root.join(crate::cmd::install_ocr::LOCK_FILE);
    let until = std::time::Instant::now() + wait;
    loop {
        match temp_names::try_lock(&path) {
            Ok(lock) => return Ok(lock),
            Err(NoLock::Held) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(NoLock::Held) => return Err("an OCR install on this machine is running".into()),
            Err(NoLock::Failed(e)) => return Err(format!("{}: {e}", path.display())),
        }
    }
}

/// The lock of [`SETTLE_LOCK`]. Err: another process has it. Where there are no locks,
/// none is held.
fn lock_settling(storage: &Path) -> Result<Option<std::fs::File>, String> {
    let path = storage.join(SETTLE_LOCK);
    match temp_names::try_lock(&path) {
        Ok(lock) => Ok(Some(lock)),
        Err(NoLock::Held) => Err("another process is settling an update of this storage".into()),
        Err(NoLock::Failed(e)) => {
            say_once::warn(&path, "lock", &e, "an update is settled without it");
            Ok(None)
        }
    }
}

/// Whether an update of any storage here still needs the pack kept as `.prev-<name>`. A
/// record that does not read may name it.
fn is_kept_for_another(storages: &[PathBuf], root: &Path, name: &str) -> bool {
    storages.iter().any(|s| match Marker::read(s) {
        Ok(None) => false,
        Ok(Some(m)) => m.prev_pack.as_deref() == Some(name) && m.pack_root.as_deref() == Some(root),
        Err(_) => true,
    })
}

/// Switch the binary and the pack together (see the module docs). On an error nothing
/// has changed, or the marker stays and the next start goes on undoing it.
fn switch(
    staged: bunko_update::Staged,
    pack: Option<&ReadyPack>,
    storage: &Path,
    program: &Installation,
) -> Result<(), InstallFailure> {
    let to = staged.version.clone();
    #[cfg(feature = "ocr")]
    let storages = crate::ocr_target::storages_here(storage);
    #[cfg(not(feature = "ocr"))]
    let storages = [storage.to_path_buf()];
    switch_with(
        pack.map(|p| &p.info),
        &to,
        storage,
        &storages,
        program,
        || staged.commit().map(drop).map_err(|e| e.to_string()),
    )?;
    tracing::info!(
        "Update: switched to mokuro-bunko {to}{} (kept {} until it has loaded)",
        pack.map(|p| format!(" with its {} backend pack", p.info.variant))
            .unwrap_or_default(),
        bunko_core::VERSION
    );
    Ok(())
}

/// [`switch`], with `commit` putting the new program in place.
fn switch_with(
    pack: Option<&StagedPackInfo>,
    to: &str,
    storage: &Path,
    storages: &[PathBuf],
    program: &Installation,
    commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), InstallFailure> {
    let unchanged = |e: String| InstallFailure::retry(format!("{e}; nothing was changed"));
    let _settling = lock_settling(storage).map_err(unchanged)?;
    let _lock = match pack {
        Some(p) => Some(lock_root(&p.root, std::time::Duration::ZERO).map_err(unchanged)?),
        None => None,
    };
    let prev_pack = pack.and_then(|p| {
        let dir = installed_pack_of(&p.root, &p.variant)?;
        Some(dir.file_name()?.to_string_lossy().into_owned())
    });
    if let (Some(p), Some(prev)) = (pack, &prev_pack)
        && is_kept_for_another(storages, &p.root, prev)
    {
        return Err(unchanged(format!(
            "another update here still keeps the backend pack {prev}"
        )));
    }
    if let (Some(p), Some(prev)) = (pack, &prev_pack) {
        // One that no update names any more goes before this one's marker names it: a
        // start would put it back otherwise.
        let old = p.root.join(BACKEND_PREVIOUS.name(prev));
        if old.is_dir() {
            temp_names::remove_folder(&p.root, &old)
                .map_err(|e| unchanged(format!("{} cannot be moved: {e}", old.display())))?;
        }
    }
    program.back_up().map_err(|e| {
        unchanged(format!(
            "could not keep a copy of the running executable: {e}"
        ))
    })?;
    let marker = Marker {
        kind: "binary".into(),
        from: bunko_core::VERSION.into(),
        to: to.into(),
        at: bunko_update::auto::now_rfc3339(),
        pack: pack.map(|p| p.name.clone()),
        prev_pack,
        pack_root: pack.map(|p| p.root.clone()),
        reason: None,
        checks: 0,
        undoing: None,
    };
    // Before anything moves: stopped from here on, the next start knows what to put back.
    if let Err(e) = marker.write(storage) {
        program.drop_backups();
        return Err(unchanged(format!(
            "could not write {}: {e}",
            Marker::path(storage).display()
        )));
    }
    // The pack first (easy to undo), then the executable.
    let mut placed = false;
    let switched = match pack {
        Some(p) => switch_pack(p, marker.prev_pack.as_deref())
            .map(|()| placed = true)
            .map_err(|e| format!("could not switch the backend pack: {e}")),
        None => Ok(()),
    }
    .and_then(|()| commit().map_err(|e| format!("could not replace the executable: {e}")));
    if let Err(e) = switched {
        let undone = match (pack, &marker.prev_pack) {
            (Some(p), None) if placed => temp_names::set_aside(&p.root, &p.root.join(&p.name))
                .map(|dir| {
                    temp_names::delete_folder(&dir);
                })
                .map_err(|e| e.to_string()),
            _ => put_pack_back(&marker),
        };
        return Err(match undone {
            Ok(()) => {
                Marker::clear(storage);
                program.drop_backups();
                InstallFailure::retry(e)
            }
            Err(u) => InstallFailure::retry(format!(
                "{e}; the previous backend pack is not back yet ({u}): the next start puts it back"
            )),
        });
    }
    if let Some(p) = pack {
        // The downloaded archive is unpacked and switched in: not needed any more.
        let _ = std::fs::remove_dir_all(p.root.join(BACKEND_DOWNLOAD.name("")));
    }
    Ok(())
}

/// Move the installed pack `prev` aside as `.prev-<name>` and the staged one in.
fn switch_pack(p: &StagedPackInfo, prev: Option<&str>) -> std::io::Result<()> {
    if let Some(prev) = prev {
        let kept = p.root.join(BACKEND_PREVIOUS.name(prev));
        std::fs::rename(p.root.join(prev), &kept)?;
    }
    std::fs::rename(&p.staging, p.root.join(&p.name))
}

/// The installed pack directory of `variant` under `root` (any release), if any.
fn installed_pack_of(root: &Path, variant: &str) -> Option<PathBuf> {
    bunko_update::backend::installed(root)
        .into_iter()
        .find(|(_, m)| m.variant == variant)
        .map(|(d, _)| d)
}

/// The switches of this process: one at a time, and none once [`Switches::close`] was
/// called.
pub struct Switches(std::sync::Mutex<bool>);

/// This process's.
pub static SWITCHES: Switches = Switches(std::sync::Mutex::new(false));

impl Switches {
    /// Run `switch`, unless this process is ending.
    fn run(
        &self,
        switch: impl FnOnce() -> Result<(), InstallFailure>,
    ) -> Result<(), InstallFailure> {
        let closed = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if *closed {
            return Err(InstallFailure::retry(
                "mokuro-bunko is stopping; nothing was changed",
            ));
        }
        switch()
    }

    /// For the end of this process, which must not come between the pack and the
    /// executable: wait for a switch in progress (a few renames and a copy of the
    /// executable). None begins afterwards, not one that is queued already either.
    pub fn close(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    }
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

/// Why the check of a new release's pack said no.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckFailed {
    /// The pack does not load here.
    NoLoad(String),
    /// The check does not end, not even when it is stopped: it may have the pack open, so
    /// nothing is moved under it.
    StillRunning(String),
}

/// What settling an update acts on besides the storage: this program's files and its
/// restart, or a test's.
struct Program<'a> {
    files: Installation,
    /// Starts the program again. Does not return, but in a test.
    restart: &'a dyn Fn(),
}

/// At start, before OCR or the processor loop: finish (or undo) an automatic update the
/// previous process made. `probe` checks the pack this role will open (a child
/// process); when it does not load, this rolls back and does not return (it restarts into
/// the previous release). Only the full build has packs to check.
pub fn after_restart(
    storage: &Path,
    auto: bool,
    probe: impl FnOnce() -> Result<(), CheckFailed>,
) -> StartReport {
    let files = match Installation::running() {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(
                "where this program runs from is not known ({e}): an update that is not settled stays so"
            );
            return StartReport::default();
        }
    };
    files.sweep_staging(std::time::SystemTime::now());
    let restart = || {
        let Err(e) = bunko_update::restart();
        tracing::error!("rollback: could not restart: {e}; start mokuro-bunko again");
        std::process::exit(bunko_update::RESTART_EXIT_CODE);
    };
    let program = Program {
        files,
        restart: &restart,
    };
    settle(storage, auto, &program, probe)
}

/// The report of an update that is not settled: everything it may need stays.
fn unsettled(storage: &Path, version: Option<&str>, auto: bool, why: &str) -> StartReport {
    tracing::error!("{why}");
    StartReport {
        view: version.map(|v| view("blocked", v, None, Some(why.to_string()), auto)),
        problems: vec![Problem::update_needs_you(
            why.to_string(),
            format!(
                "Nothing of it was deleted, and the next start tries again. If that does not help, install the release you want by hand and then delete {}.",
                Marker::path(storage).display()
            ),
        )],
    }
}

fn settle(
    storage: &Path,
    auto: bool,
    program: &Program<'_>,
    probe: impl FnOnce() -> Result<(), CheckFailed>,
) -> StartReport {
    let blocked = Blocked::read(storage);
    let none = |blocked: Option<Blocked>| match blocked {
        Some(b) if bunko_update::auto::is_newer(&b.version, bunko_core::VERSION) => StartReport {
            view: Some(view(
                "blocked",
                &b.version,
                None,
                Some(b.reason.clone()),
                auto,
            )),
            problems: vec![blocked_problem(&b)],
        },
        Some(_) => {
            // This release is at or past the blocked one: it is history.
            Blocked::clear(storage);
            StartReport::default()
        }
        None => StartReport::default(),
    };
    if !Marker::path(storage).exists() {
        return none(blocked);
    }
    let settling = match lock_settling(storage) {
        Ok(lock) => lock,
        Err(why) => {
            tracing::warn!("{why}: left to it");
            return StartReport::default();
        }
    };
    // Read under the lock: another process may just have settled it.
    let mut m = match Marker::read(storage) {
        Ok(Some(m)) => m,
        Ok(None) => return none(blocked),
        Err(e) => {
            let path = Marker::path(storage);
            let why = format!(
                "The record of an update, {}, does not read: {e}",
                path.display()
            );
            return unsettled(storage, None, auto, &why);
        }
    };
    match m.kind.as_str() {
        "binary" if m.took(bunko_core::VERSION) => {
            if m.pack.is_some() {
                let failed = match m.undoing.clone() {
                    // A start that was stopped, or could not, while it was undone.
                    Some(reason) => Some(reason),
                    None => match check(storage, &mut m, probe) {
                        Ok(()) => None,
                        Err(CheckFailed::NoLoad(reason)) => Some(reason),
                        Err(CheckFailed::StillRunning(why)) => {
                            let why = format!("The update to {} could not be checked: {why}", m.to);
                            return unsettled(storage, Some(&m.to), auto, &why);
                        }
                    },
                };
                if let Some(reason) = failed {
                    tracing::error!(
                        "Automatic update: mokuro-bunko {} cannot load its OCR backend here ({reason}); rolling back to {}",
                        m.to,
                        m.from
                    );
                    if let Err(e) = undo(storage, &mut m, &reason, &program.files) {
                        let why = format!(
                            "The update to {} does not work here ({reason}) and could not be undone yet: {e}",
                            m.to
                        );
                        return unsettled(storage, Some(&m.to), auto, &why);
                    }
                    tracing::error!(
                        "Automatic update: rolled back to mokuro-bunko {}; restarting into it",
                        m.from
                    );
                    // The process that starts settles the rest.
                    drop(settling);
                    (program.restart)();
                    return StartReport::default();
                }
            }
            if let (Some(root), Some(prev)) = (&m.pack_root, &m.prev_pack) {
                drop_previous_pack(root, prev);
            }
            program.files.drop_backups();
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
            // The executable did not change (a launcher started an old copy, the switch
            // was stopped before it, or the previous one is back).
            let reason = m.undoing.clone().unwrap_or_else(|| {
                format!(
                    "after installing it, this machine still started {}",
                    bunko_core::VERSION
                )
            });
            tracing::error!("Automatic update to {}: {reason}", m.to);
            // This is the release the kept pack belongs to: the pair is whole again.
            if m.from.trim_start_matches('v') == bunko_core::VERSION
                && let Err(e) = restore_pack(&m)
            {
                let why = format!(
                    "The update to {} was not completed, and the OCR backend pack of {} is not back yet: {e}",
                    m.to, m.from
                );
                return unsettled(storage, Some(&m.to), auto, &why);
            }
            let b = Blocked {
                version: m.to.clone(),
                reason: reason.clone(),
                at: bunko_update::auto::now_rfc3339(),
            };
            let _ = b.write(storage);
            program.files.drop_backups();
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
            // Without that record the next check would install it again: this one stays.
            match b.write(storage) {
                Ok(()) => Marker::clear(storage),
                Err(e) => tracing::warn!("could not write why {} was undone: {e}", m.from),
            }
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
        kind => {
            let why = format!(
                "The record of an update, {}, is not one this release knows ({kind:?})",
                Marker::path(storage).display()
            );
            unsettled(storage, None, auto, &why)
        }
    }
}

/// Delete the pack an update kept, now that the new one has loaded. One that cannot be
/// deleted now stays and is reported ([`crate::pack_removal::kept`]).
fn drop_previous_pack(root: &Path, prev: &str) {
    let kept = root.join(BACKEND_PREVIOUS.name(prev));
    if !kept.is_dir() {
        return;
    }
    let dropped = lock_root(root, ROOT_WAIT).and_then(|_lock| {
        temp_names::remove_folder(root, &kept)
            .map(drop)
            .map_err(|e| e.to_string())
    });
    if let Err(e) = dropped {
        tracing::warn!("{} is not needed any more but stays: {e}", kept.display());
    }
}

/// `probe` of the update `m`, counted in its marker first: Err after [`MAX_CHECKS`]
/// starts that were stopped before their check was done.
fn check(
    storage: &Path,
    m: &mut Marker,
    probe: impl FnOnce() -> Result<(), CheckFailed>,
) -> Result<(), CheckFailed> {
    if m.checks >= MAX_CHECKS {
        return Err(CheckFailed::NoLoad(format!(
            "the check of it was cut short at {} starts",
            m.checks
        )));
    }
    m.checks += 1;
    if let Err(e) = m.write(storage) {
        tracing::warn!("could not write {}: {e}", Marker::path(storage).display());
    }
    probe()
}

/// Put the pack the update `m` replaced back in place of the one it brought. Nothing to
/// do when none is kept: there was none, or it is back already (this was stopped after
/// that step). Err: both are where they were.
fn restore_pack(m: &Marker) -> Result<(), String> {
    let (Some(root), Some(prev)) = (&m.pack_root, &m.prev_pack) else {
        return Ok(());
    };
    if !root.join(BACKEND_PREVIOUS.name(prev)).is_dir() {
        return Ok(());
    }
    let _lock = lock_root(root, ROOT_WAIT)?;
    put_pack_back(m)
}

/// [`restore_pack`] with the folder's lock held.
fn put_pack_back(m: &Marker) -> Result<(), String> {
    let (Some(root), Some(pack), Some(prev)) = (&m.pack_root, &m.pack, &m.prev_pack) else {
        return Ok(());
    };
    let kept = root.join(BACKEND_PREVIOUS.name(prev));
    if !kept.is_dir() {
        return Ok(());
    }
    let new = root.join(pack);
    let failed = |dir: &Path, e: std::io::Error| format!("{} cannot be moved: {e}", dir.display());
    let aside = match temp_names::set_aside(root, &new) {
        Ok(aside) => Some(aside),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed(&new, e)),
    };
    if let Err(e) = std::fs::rename(&kept, root.join(prev)) {
        if let Some(aside) = aside {
            let _ = std::fs::rename(aside, &new);
        }
        return Err(failed(&kept, e));
    }
    if let Some(aside) = aside {
        temp_names::delete_folder(&aside);
    }
    Ok(())
}

/// Undo the switch `m` describes, the pack and then the program, and leave a `rollback`
/// marker for the previous release, which is to be started then. Each step is recorded
/// before it is made, so the next start goes on from wherever this one is stopped. Err:
/// one of them could not be put back; the marker, the kept copies and the models stay.
fn undo(
    storage: &Path,
    m: &mut Marker,
    reason: &str,
    program: &Installation,
) -> Result<(), String> {
    m.undoing = Some(reason.to_string());
    m.write(storage)
        .map_err(|e| format!("{}: {e}", Marker::path(storage).display()))?;
    restore_pack(m)?;
    program
        .restore()
        .map_err(|e| format!("mokuro-bunko {} cannot be put back: {e}", m.from))?;
    // Nothing was replaced: the new pack goes all the same.
    if let (Some(root), Some(pack), None) = (&m.pack_root, &m.pack, &m.prev_pack)
        && let Ok(_lock) = lock_root(root, ROOT_WAIT)
    {
        let _ = temp_names::remove_folder(root, &root.join(pack));
    }
    let reason = format!("its OCR backend failed to load on this machine: {reason}");
    let at = bunko_update::auto::now_rfc3339();
    let _ = Blocked {
        version: m.to.clone(),
        reason: reason.clone(),
        at: at.clone(),
    }
    .write(storage);
    let back = Marker {
        kind: "rollback".into(),
        from: m.to.clone(),
        to: m.from.clone(),
        at,
        pack: m.prev_pack.clone(),
        prev_pack: None,
        pack_root: m.pack_root.clone(),
        reason: Some(reason),
        checks: 0,
        undoing: None,
    };
    // Not written, the marker of the update stays: the previous release settles that too.
    if let Err(e) = back.write(storage) {
        tracing::warn!("could not write {}: {e}", Marker::path(storage).display());
    }
    Ok(())
}

/// The probe child: `<exe> [-c config] install-ocr --probe [--processor]` (the pack the
/// role really opens, with this process's environment).
pub fn probe_child(who: &Who) -> Result<(), CheckFailed> {
    let no_load = |e: String| CheckFailed::NoLoad(e);
    let exe = bunko_update::current_exe().map_err(|e| no_load(e.to_string()))?;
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
    Err(no_load(
        stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("the probe failed")
            .trim()
            .trim_start_matches("Error: ")
            .trim_start_matches("the OCR backend does not load: ")
            .to_string(),
    ))
}

/// Run `check` here, and `late` when it is not back within `wait` (it goes on: a call that
/// hangs in a driver cannot be stopped, but the process can end).
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
pub fn within<T>(
    wait: std::time::Duration,
    late: impl FnOnce() + Send + 'static,
    check: impl FnOnce() -> T,
) -> T {
    let (done, is_done) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        // Closed when the check is back.
        if is_done.recv_timeout(wait) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            late();
        }
    });
    let r = check();
    drop(done);
    r
}

/// Run `cmd`: whether it succeeded, its stdout and its stderr. After `wait` it is stopped
/// and that is an error (a driver can hang while a pack loads, and the start with it).
fn output_within(
    cmd: &mut std::process::Command,
    wait: std::time::Duration,
) -> Result<(bool, String, String), CheckFailed> {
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
        .map_err(|e| CheckFailed::NoLoad(format!("could not run the probe: {e}")))?;
    let out = child.stdout.take().map(read);
    let err = child.stderr.take().map(read);
    let started = std::time::Instant::now();
    let mut nap = || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        started.elapsed()
    };
    let status = end_of(&mut child, wait, &mut nap)?;
    // Its output ends with it, unless something it started holds the pipe open.
    let text = |rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>| {
        rx.and_then(|rx| rx.recv_timeout(std::time::Duration::from_secs(5)).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    Ok((status.success(), text(out), text(err)))
}

/// A process [`end_of`] waits for.
trait Process {
    type Status;
    fn ended(&mut self) -> std::io::Result<Option<Self::Status>>;
    fn stop(&mut self) -> std::io::Result<()>;
}

impl Process for std::process::Child {
    type Status = std::process::ExitStatus;
    fn ended(&mut self) -> std::io::Result<Option<Self::Status>> {
        self.try_wait()
    }
    fn stop(&mut self) -> std::io::Result<()> {
        self.kill()
    }
}

/// How `child` ended, if it does within `wait`; else it is stopped, and that is waited for
/// [`KILL_WAIT`] at most. `nap` waits a little and says how long it has been.
fn end_of<P: Process>(
    child: &mut P,
    wait: std::time::Duration,
    nap: &mut dyn FnMut() -> std::time::Duration,
) -> Result<P::Status, CheckFailed> {
    let unknown = |e: std::io::Error| {
        CheckFailed::StillRunning(format!("its process cannot be followed: {e}"))
    };
    let mut spent = std::time::Duration::ZERO;
    while spent < wait {
        if let Some(status) = child.ended().map_err(unknown)? {
            return Ok(status);
        }
        spent = nap();
    }
    let no_answer = format!("no answer within {} s", wait.as_secs());
    let stopped = child.stop();
    let until = spent + KILL_WAIT;
    loop {
        if child.ended().map_err(unknown)?.is_some() {
            return Err(CheckFailed::NoLoad(no_answer));
        }
        if spent >= until {
            let why = stopped.map_or_else(|e| e.to_string(), |()| "it does not end".into());
            return Err(CheckFailed::StillRunning(format!(
                "{no_answer}, and its process cannot be stopped ({why})"
            )));
        }
        spent = nap();
    }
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
        switch_once_gone(Some(worker.as_ref()), wait, 7, ran(&switched))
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
        switch_once_gone(Some(worker.as_ref()), wait, 7, ran(&switched))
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
        struct Release(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let discarded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = Instant::now();
        let e = switch_once_gone(
            Some(worker.as_ref()),
            Duration::from_millis(300),
            Release(discarded.clone()),
            |_| -> Result<(), InstallFailure> { panic!("switched under a running worker") },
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
            switch_once_gone(Some(w.as_ref()), Duration::from_secs(10), 7, switch).await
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

    const PACK: &str = "torch-cpu-2.13.0";

    /// A storage, a program folder with the release that runs now, and another install of
    /// the program beside it, which nothing here may touch.
    struct Machine {
        _tmp: tempfile::TempDir,
        storage: PathBuf,
        root: PathBuf,
        program: PathBuf,
        other: PathBuf,
        restarts: std::cell::Cell<u32>,
    }

    const EXE: &str = "mokuro-bunko-test-program";

    impl Machine {
        fn new() -> Machine {
            let tmp = tempfile::tempdir().unwrap();
            let dir = |name: &str| {
                let d = tmp.path().join(name);
                std::fs::create_dir_all(&d).unwrap();
                d
            };
            let (storage, program, other) = (dir("storage"), dir("program"), dir("other"));
            let root = dir("storage/backends");
            for d in [&program, &other] {
                std::fs::write(d.join(EXE), "running").unwrap();
            }
            // The backups of the other install, whose update is its own business.
            for f in std::fs::read_dir({
                Installation::at(other.join(EXE)).back_up().unwrap();
                &other
            })
            .unwrap()
            {
                assert!(f.unwrap().path().is_file());
            }
            Machine {
                storage,
                root,
                program,
                other,
                restarts: 0.into(),
                _tmp: tmp,
            }
        }

        fn files(&self) -> Installation {
            Installation::at(self.program.join(EXE))
        }

        /// The next start of the program.
        fn start(&self, probe: impl FnOnce() -> Result<(), CheckFailed>) -> StartReport {
            let restart = || self.restarts.set(self.restarts.get() + 1);
            let program = Program {
                files: self.files(),
                restart: &restart,
            };
            let r = settle(&self.storage, true, &program, probe);
            let others: Vec<_> = std::fs::read_dir(&self.other).unwrap().collect();
            assert_eq!(others.len(), 2, "the other install is as it was");
            r
        }

        /// A pack folder with the release it is of.
        fn pack(&self, name: &str, version: &str) -> PathBuf {
            let dir = self.root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let m = serde_json::json!({
                "format": 1, "name": PACK, "variant": "cpu", "torch": "2.13.0",
                "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
                "library": "libbunko_torch.so", "bunko_version": version, "files": []
            });
            std::fs::write(dir.join("pack.json"), m.to_string()).unwrap();
            dir
        }

        /// The version of the pack in the folder `name`.
        fn version(&self, name: &str) -> Option<String> {
            let text = std::fs::read(self.root.join(name).join("pack.json")).ok()?;
            let m: serde_json::Value = serde_json::from_slice(&text).unwrap();
            Some(m["bunko_version"].as_str()?.to_string())
        }

        fn staged(&self, version: &str) -> StagedPackInfo {
            StagedPackInfo {
                root: self.root.clone(),
                staging: self.pack(".staging-cpu", version),
                name: PACK.into(),
                variant: "cpu".into(),
            }
        }

        /// The marker of an update from `from` to `to` that brought [`PACK`].
        fn marker(&self, from: &str, to: &str, replaced: bool) -> Marker {
            Marker {
                kind: "binary".into(),
                from: from.into(),
                to: to.into(),
                at: "x".into(),
                pack: Some(PACK.into()),
                prev_pack: replaced.then(|| PACK.into()),
                pack_root: Some(self.root.clone()),
                reason: None,
                checks: 0,
                undoing: None,
            }
        }

        /// An update from `from` to `to` that was switched to: the old pack and the old
        /// program are kept.
        fn updated(&self, from: &str, to: &str) {
            std::fs::write(self.program.join(EXE), "previous").unwrap();
            self.files().back_up().unwrap();
            std::fs::write(self.program.join(EXE), "running").unwrap();
            self.pack(PACK, "new");
            self.pack(&BACKEND_PREVIOUS.name(PACK), "old");
            self.marker(from, to, true).write(&self.storage).unwrap();
        }

        fn exe(&self) -> String {
            std::fs::read_to_string(self.program.join(EXE)).unwrap()
        }

        /// The files beside the program: 1 without a backup.
        fn beside(&self) -> usize {
            std::fs::read_dir(&self.program).unwrap().count()
        }

        fn packs(&self) -> Vec<String> {
            let all = temp_names::entries(&self.root).unwrap();
            let folders = all
                .into_iter()
                .filter(|e| e.2 == Some(temp_names::Kind::Folder));
            folders.map(|e| e.1).collect()
        }

        fn has_marker(&self) -> bool {
            Marker::path(&self.storage).exists()
        }
    }

    fn no_load() -> Result<(), CheckFailed> {
        Err(CheckFailed::NoLoad("no GPU".into()))
    }

    const HERE: &str = bunko_core::VERSION;

    /// Switched to, checked and settled: the previous pack is kept until then.
    #[test]
    fn an_update_keeps_the_previous_pack_until_the_new_one_loads() {
        let m = Machine::new();
        m.pack(PACK, "old");
        let staged = m.staged("new");
        // One an update of long ago could not delete.
        m.pack(&BACKEND_PREVIOUS.name(PACK), "very old");
        let storages = [m.storage.clone()];
        let commit = || {
            assert!(m.has_marker(), "written before anything moves");
            assert_eq!(m.version(PACK).as_deref(), Some("new"));
            Ok(())
        };
        switch_with(
            Some(&staged),
            HERE,
            &m.storage,
            &storages,
            &m.files(),
            commit,
        )
        .unwrap();
        assert_eq!(m.packs(), [".prev-torch-cpu-2.13.0", PACK]);
        assert_eq!(
            m.version(&BACKEND_PREVIOUS.name(PACK)).as_deref(),
            Some("old")
        );
        assert_eq!(m.beside(), 2);
        let r = m.start(|| Ok(()));
        assert_eq!(r.view.unwrap().state, "updated");
        assert_eq!(m.version(PACK).as_deref(), Some("new"));
        assert_eq!(m.packs(), [PACK]);
        assert_eq!(
            (m.beside(), m.has_marker(), m.restarts.get()),
            (1, false, 0)
        );
    }

    /// Another update that still keeps its previous pack under the same name, and one
    /// whose record does not read: nothing is switched, and that pack stays.
    #[test]
    fn a_pack_another_update_keeps_is_not_replaced() {
        let m = Machine::new();
        let other = m.storage.join("the-other-storage");
        std::fs::create_dir_all(&other).unwrap();
        m.pack(PACK, "old");
        m.pack(&BACKEND_PREVIOUS.name(PACK), "of the other");
        let staged = m.staged("new");
        let storages = [m.storage.clone(), other.clone()];
        let before = m.packs();
        for unread in [false, true] {
            m.marker("0.0.1", "0.0.2", true).write(&other).unwrap();
            if unread {
                std::fs::write(Marker::path(&other), "{").unwrap();
            }
            let commit = || panic!("switched");
            let e = switch_with(
                Some(&staged),
                HERE,
                &m.storage,
                &storages,
                &m.files(),
                commit,
            )
            .unwrap_err();
            assert!(e.message.contains("nothing was changed"), "{}", e.message);
            assert_eq!(m.packs(), before);
            assert_eq!(
                m.version(&BACKEND_PREVIOUS.name(PACK)).as_deref(),
                Some("of the other")
            );
            assert_eq!((m.beside(), m.has_marker()), (1, false));
        }
    }

    /// The executable cannot be replaced: both packs are where they were, and nothing is
    /// left to settle.
    #[test]
    fn a_switch_that_fails_changes_nothing() {
        for replaced in [true, false] {
            let m = Machine::new();
            if replaced {
                m.pack(PACK, "old");
            }
            let staged = m.staged("new");
            let storages = [m.storage.clone()];
            let commit = || Err("denied".to_string());
            let e = switch_with(
                Some(&staged),
                HERE,
                &m.storage,
                &storages,
                &m.files(),
                commit,
            )
            .unwrap_err();
            assert!(e.message.contains("denied"), "{}", e.message);
            assert_eq!(m.version(PACK).as_deref(), replaced.then_some("old"));
            assert_eq!(m.packs().len(), usize::from(replaced));
            assert_eq!((m.beside(), m.has_marker()), (1, false));
        }
    }

    /// Stopped at any point of the switch, the next start of the previous release has its
    /// own pack.
    #[test]
    fn a_switch_stopped_anywhere_is_undone_by_the_next_start() {
        for step in 0..3 {
            let m = Machine::new();
            m.pack(PACK, "old");
            let staged = m.staged("new");
            m.files().back_up().unwrap();
            m.marker(HERE, "99.0.0", true).write(&m.storage).unwrap();
            let (pack, kept) = (m.root.join(PACK), m.root.join(BACKEND_PREVIOUS.name(PACK)));
            if step > 0 {
                std::fs::rename(&pack, &kept).unwrap();
            }
            if step > 1 {
                std::fs::rename(&staged.staging, &pack).unwrap();
            }
            let r = m.start(|| panic!("nothing to check"));
            assert_eq!(r.view.unwrap().state, "blocked", "step {step}");
            assert_eq!(m.version(PACK).as_deref(), Some("old"), "step {step}");
            assert!(!kept.exists());
            assert_eq!((m.beside(), m.has_marker()), (1, false));
            assert!(Blocked::read(&m.storage).unwrap().blocks("99.0.0"));
        }
    }

    /// The new pack does not load: program and pack come back together, and the previous
    /// release, started again, says why. The pack goes too when it replaced none.
    #[test]
    fn a_pack_that_does_not_load_is_rolled_back() {
        for replaced in [true, false] {
            let m = Machine::new();
            m.updated("0.0.1", HERE);
            if !replaced {
                std::fs::remove_dir_all(m.root.join(BACKEND_PREVIOUS.name(PACK))).unwrap();
                m.marker("0.0.1", HERE, false).write(&m.storage).unwrap();
            }
            let r = m.start(no_load);
            assert_eq!(r, StartReport::default());
            assert_eq!(m.restarts.get(), 1);
            assert_eq!(m.exe(), "previous");
            assert_eq!(m.version(PACK).as_deref(), replaced.then_some("old"));
            assert_eq!(m.packs().len(), usize::from(replaced));
            let back = Marker::read(&m.storage).unwrap().unwrap();
            assert_eq!((back.kind.as_str(), back.from.as_str()), ("rollback", HERE));
            assert!(back.reason.unwrap().contains("no GPU"));
        }
    }

    /// A rollback that cannot put the program back (its copy is gone, or cannot be moved)
    /// says so and keeps everything it needs; the next start goes on with it, without
    /// another check.
    #[test]
    fn a_rollback_that_fails_keeps_what_it_needs() {
        let m = Machine::new();
        m.updated("0.0.1", HERE);
        let backup = std::fs::read_dir(&m.program)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.file_name().unwrap() != EXE)
            .unwrap();
        let away = m.storage.join("away");
        std::fs::rename(&backup, &away).unwrap();
        for _ in 0..2 {
            let r = m.start(no_load);
            assert_eq!(r.view.as_ref().unwrap().state, "blocked");
            assert!(
                r.problems[0].text.contains("could not be undone yet"),
                "{r:?}"
            );
            assert_eq!(m.restarts.get(), 0);
            assert_eq!(m.exe(), "running");
            let marker = Marker::read(&m.storage).unwrap().unwrap();
            assert_eq!(marker.undoing.as_deref(), Some("no GPU"));
        }
        std::fs::rename(&away, &backup).unwrap();
        m.start(|| panic!("checked while it is undone"));
        assert_eq!((m.restarts.get(), m.exe().as_str()), (1, "previous"));
        assert_eq!(m.version(PACK).as_deref(), Some("old"));
    }

    /// The pack cannot be moved (another process installs): nothing else is undone either,
    /// and both packs stay.
    #[cfg(unix)]
    #[test]
    fn a_pack_that_cannot_be_moved_stops_the_rollback() {
        use std::os::unix::fs::PermissionsExt;
        let m = Machine::new();
        m.updated("0.0.1", HERE);
        std::fs::write(m.root.join(".install.lock"), "").unwrap();
        let mode = |n| std::fs::set_permissions(&m.root, std::fs::Permissions::from_mode(n));
        mode(0o555).unwrap();
        let everything_allowed = std::fs::write(m.root.join("probe"), "").is_ok();
        let r = m.start(no_load);
        mode(0o755).unwrap();
        if everything_allowed {
            return; // Running as root.
        }
        assert!(
            r.problems[0].text.contains("could not be undone yet"),
            "{r:?}"
        );
        assert_eq!(
            (m.restarts.get(), m.exe().as_str(), m.beside()),
            (0, "running", 2)
        );
        assert_eq!(m.packs(), [".prev-torch-cpu-2.13.0", PACK]);
        assert_eq!(m.version(PACK).as_deref(), Some("new"));
        m.start(|| panic!("checked while it is undone"));
        assert_eq!((m.restarts.get(), m.exe().as_str()), (1, "previous"));
        assert_eq!(m.version(PACK).as_deref(), Some("old"));
        assert_eq!(m.packs(), [PACK]);
    }

    /// A check whose process does not end may have the pack open: nothing is moved, and
    /// nothing counts as settled.
    #[test]
    fn a_check_that_never_ends_settles_nothing() {
        let m = Machine::new();
        m.updated("0.0.1", HERE);
        let r = m.start(|| Err(CheckFailed::StillRunning("no answer".into())));
        assert!(r.problems[0].text.contains("could not be checked"), "{r:?}");
        assert_eq!(m.packs(), [".prev-torch-cpu-2.13.0", PACK]);
        assert_eq!((m.beside(), m.has_marker(), m.restarts.get()), (2, true, 0));
        assert!(Blocked::read(&m.storage).is_none());
    }

    /// A record that does not read, or of a kind this release does not know, stays as it
    /// is with everything it may speak of.
    #[test]
    fn a_record_this_release_cannot_read_stays() {
        for text in ["{", r#"{"kind":"later","from":"a","to":"b","at":"x"}"#] {
            let m = Machine::new();
            m.updated("0.0.1", HERE);
            std::fs::write(Marker::path(&m.storage), text).unwrap();
            let r = m.start(|| panic!("checked"));
            assert_eq!(r.problems.len(), 1, "it is reported");
            assert_eq!(
                std::fs::read_to_string(Marker::path(&m.storage)).unwrap(),
                text
            );
            assert_eq!(m.packs(), [".prev-torch-cpu-2.13.0", PACK]);
            assert_eq!((m.beside(), m.restarts.get()), (2, 0));
        }
    }

    /// Two processes of one storage: one settles, the other leaves it alone.
    #[test]
    fn only_one_process_settles_an_update() {
        let m = Machine::new();
        m.updated("0.0.1", HERE);
        let other = lock_settling(&m.storage).unwrap();
        assert_eq!(m.start(|| panic!("checked twice")), StartReport::default());
        assert_eq!((m.beside(), m.has_marker()), (2, true));
        let storages = [m.storage.clone()];
        let e = switch_with(
            None,
            "99.0.0",
            &m.storage,
            &storages,
            &m.files(),
            || panic!(),
        )
        .unwrap_err();
        assert!(e.message.contains("nothing was changed"), "{}", e.message);
        drop(other);
        assert_eq!(m.start(|| Ok(())).view.unwrap().state, "updated");
    }

    /// Once this process is ending no switch begins, a queued one either.
    #[test]
    fn no_switch_begins_at_the_end_of_the_process() {
        let switches = Arc::new(Switches(std::sync::Mutex::new(false)));
        let (begun, has_begun) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let s = switches.clone();
        let first = std::thread::spawn(move || {
            s.run(|| {
                begun.send(()).unwrap();
                finished.recv().unwrap();
                Ok(())
            })
        });
        has_begun.recv().unwrap();
        assert!(switches.0.try_lock().is_err(), "close waits for this one");
        finish.send(()).unwrap();
        first.join().unwrap().unwrap();
        switches.close();
        let e = switches.run(|| panic!("switched")).unwrap_err();
        assert!(e.message.contains("is stopping"), "{}", e.message);
    }

    #[test]
    fn a_blocked_version_is_reported_until_passed() {
        let m = Machine::new();
        let b = Blocked {
            version: "99.0.0".into(),
            reason: "its OCR backend failed to load on this machine: boom".into(),
            at: "x".into(),
        };
        b.write(&m.storage).unwrap();
        let r = m.start(|| Ok(()));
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
        .write(&m.storage)
        .unwrap();
        assert_eq!(m.start(|| Ok(())), StartReport::default());
        assert!(Blocked::read(&m.storage).is_none());
    }

    #[test]
    fn a_rollback_marker_blocks_that_version() {
        let m = Machine::new();
        Marker {
            kind: "rollback".into(),
            pack: None,
            pack_root: None,
            reason: Some("its OCR backend failed to load on this machine: no GPU".into()),
            ..m.marker("99.0.0", HERE, false)
        }
        .write(&m.storage)
        .unwrap();
        let r = m.start(|| Ok(()));
        let v = r.view.unwrap();
        assert_eq!(
            (v.state.as_str(), v.version.as_deref()),
            ("blocked", Some("99.0.0"))
        );
        assert_eq!(
            r.problems[0].text,
            "The update to 99.0.0 was rolled back: its OCR backend failed to load on this machine: no GPU"
        );
        assert!(Blocked::read(&m.storage).unwrap().blocks("99.0.0"));
        assert!(!m.has_marker());
    }

    /// A start that is stopped during the check leaves the update, and the way back, to
    /// the next one; a check that ends every start is not made for ever.
    #[test]
    fn a_start_stopped_during_the_check_leaves_it_to_the_next() {
        for loads in [true, false] {
            let m = Machine::new();
            m.updated("0.0.1", HERE);
            let stopped = MAX_CHECKS - u32::from(loads);
            for _ in 0..stopped {
                let start = std::panic::AssertUnwindSafe(|| m.start(|| panic!("stopped here")));
                assert!(std::panic::catch_unwind(start).is_err());
                assert_eq!(m.packs(), [".prev-torch-cpu-2.13.0", PACK]);
            }
            if loads {
                assert_eq!(m.start(|| Ok(())).view.unwrap().state, "updated");
                assert_eq!(m.version(PACK).as_deref(), Some("new"));
            } else {
                m.start(|| panic!("checked once more"));
                assert_eq!((m.restarts.get(), m.exe().as_str()), (1, "previous"));
                assert_eq!(m.version(PACK).as_deref(), Some("old"));
            }
        }
    }

    /// An update given up, or whoever waited for it gone, takes the pack it unpacked with
    /// it; the pack of another attempt stays.
    #[cfg(feature = "ocr")]
    #[tokio::test(start_paused = true)]
    async fn an_update_given_up_leaves_no_unpacked_pack() {
        let m = Machine::new();
        let worker = Arc::new(crate::local_ocr::state::WorkerState::new());
        worker.spawned(42);
        let ready = || {
            let attempt = Attempt::new(&m.root, &BACKEND_STAGING, "cpu").unwrap();
            let name = BACKEND_STAGING.name(&attempt.of);
            // What the prefetch process does when it is done.
            attempt.leave();
            ReadyPack::new(StagedPackInfo {
                staging: m.pack(&name, "new"),
                ..m.staged("new")
            })
        };
        let other = ready();
        std::fs::remove_dir_all(m.root.join(".staging-cpu")).unwrap();
        let wait = std::time::Duration::from_secs(5);
        let switch = |_| -> Result<(), InstallFailure> { panic!("switched") };
        for cancelled in [false, true, false] {
            let pack = ready();
            std::fs::remove_dir_all(m.root.join(".staging-cpu")).unwrap();
            assert_eq!(m.packs().len(), 2);
            let given_up = switch_once_gone(Some(worker.as_ref()), wait, pack, switch);
            if cancelled {
                let soon = std::time::Duration::from_secs(1);
                assert!(tokio::time::timeout(soon, given_up).await.is_err());
            } else {
                given_up.await.unwrap_err();
            }
            assert_eq!(m.packs().len(), 1);
            assert!(other.info.staging.join("pack.json").is_file());
        }
        drop(other);
        assert_eq!(std::fs::read_dir(&m.root).unwrap().count(), 0, "nor a lock");
    }

    /// A process that ends (or not) at a time of its own.
    struct Fake {
        ends_at: u64,
        dies: bool,
        killed: bool,
        now: std::rc::Rc<std::cell::Cell<u64>>,
    }

    impl Process for Fake {
        type Status = ();
        fn ended(&mut self) -> std::io::Result<Option<()>> {
            let gone = self.now.get() >= self.ends_at || (self.killed && self.dies);
            Ok(gone.then_some(()))
        }
        fn stop(&mut self) -> std::io::Result<()> {
            self.killed = true;
            if self.dies {
                Ok(())
            } else {
                Err(std::io::Error::other("denied"))
            }
        }
    }

    /// The check has a time limit, and so has the wait for its process to go.
    #[test]
    fn a_check_that_hangs_is_stopped() {
        use std::time::Duration;
        let run = |ends_at: u64, dies: bool| {
            let now = std::rc::Rc::new(std::cell::Cell::new(0));
            let mut child = Fake {
                ends_at,
                dies,
                killed: false,
                now: now.clone(),
            };
            let r = end_of(&mut child, PROBE_WAIT, &mut || {
                now.set(now.get() + 1);
                Duration::from_secs(now.get())
            });
            (r, now.get(), child.killed)
        };
        let limit = PROBE_WAIT.as_secs();
        assert!(limit >= 15 * 60, "a slow disk and a cold GPU take minutes");
        assert_eq!(run(limit - 1, true), (Ok(()), limit - 1, false));
        let (r, t, killed) = run(u64::MAX, true);
        assert!(matches!(r, Err(CheckFailed::NoLoad(_))), "{r:?}");
        assert_eq!((t, killed), (limit, true));
        let (r, t, killed) = run(u64::MAX, false);
        assert!(
            matches!(&r, Err(CheckFailed::StillRunning(e)) if e.contains("denied")),
            "{r:?}"
        );
        assert_eq!((t, killed), (limit + KILL_WAIT.as_secs(), true));
    }

    #[test]
    fn a_check_in_this_process_has_a_limit_too() {
        use std::time::Duration;
        let (tx, rx) = std::sync::mpsc::channel();
        let late = tx.clone();
        // It is back only once the limit has passed.
        let r = within(
            Duration::from_millis(1),
            move || late.send(()).unwrap(),
            || rx.recv().is_ok(),
        );
        assert!(r);
        let r = within(PROBE_WAIT, move || tx.send(()).unwrap(), || 7);
        assert_eq!(r, 7);
        assert!(rx.recv().is_err(), "the watch ended with the check");
    }

    /// A prefetch that says it failed is not waited for: the driver it hangs in would
    /// hold the update, and this server's OCR with it, for ever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prefetch_that_failed_and_hangs_is_not_waited_for() {
        use std::os::unix::fs::PermissionsExt;
        let m = Machine::new();
        let binary = m.program.join("prefetch");
        let script = r#"#!/bin/sh
echo '{"ok":false,"message":"no answer","needs_owner":true}'
exec sleep 1000
"#;
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let who = Who::Library { cli_config: None };
        let url = "https://example.com/release.json";
        let installer = Installer::new(url, "stable", "", who, &m.storage);
        let e = installer.prefetch(&binary).await.unwrap_err();
        assert_eq!((e.message.as_str(), e.needs_owner), ("no answer", true));
    }

    /// The output of a check that ends.
    #[cfg(unix)]
    #[test]
    fn a_check_gives_its_output() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg("echo out; echo err >&2; exit 3");
        assert_eq!(
            output_within(&mut cmd, PROBE_WAIT).unwrap(),
            (false, "out\n".into(), "err\n".into())
        );
    }
}
