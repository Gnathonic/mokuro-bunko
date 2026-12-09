//! The tray's behaviour, independent of the toolkit: the monitor (instance status) and
//! the supervisor feed a [`MenuModel`]; a menu click comes back as an item id. The
//! toolkit side ([`Ui`]) only shows the model: a StatusNotifierItem over D-Bus on Linux
//! (`sni.rs`, ksni), tray-icon + muda on a tao event loop on Windows and macOS
//! (`native.rs`).

use crate::Options;
use crate::autostart;
use crate::autoupdate::{self, Alarm, Notified};
use crate::client::{Client, PauseRequest};
use crate::discover;
use crate::launch;
use crate::model::{self, InstanceView, MenuModel};
use crate::monitor::{Live, Monitor};
use crate::notify;
use crate::paths::{self, Env, Layout, ProcessEnv};
use crate::selfupdate::{self, FileId};
use crate::status::Status;
use crate::supervise::{self, Launch, Supervisor, World};
use crate::trayconf::TrayConfig;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(any(windows, target_os = "macos"))]
mod native;
#[cfg(target_os = "linux")]
mod sni;

pub struct Setup {
    pub opts: Options,
    /// This program (`mokuro-bunko`; on Windows usually the app `mokuro-bunko.exe`).
    pub exe: PathBuf,
    pub layout: Layout,
    /// The `mokuro-bunko` command line the tray starts instances with.
    pub cli: Option<PathBuf>,
    /// Held for the life of the process (one tray per user).
    pub lock: std::fs::File,
}

/// What reaches the tray's loop from its threads and from the toolkit.
#[derive(Debug)]
pub enum UserEvent {
    /// A menu item was clicked (its [`id`]).
    Menu(String),
    /// Something the menu shows may have changed.
    Changed,
}

/// Sends a [`UserEvent`] to the tray's loop (from any thread).
pub type Sender = Arc<dyn Fn(UserEvent) + Send + Sync>;

/// The menu item ids.
pub mod id {
    pub const PAUSE_AFTER: &str = "pause_after";
    pub const PAUSE_NOW: &str = "pause_now";
    pub const PAUSE_HOUR: &str = "pause_hour";
    pub const PAUSE_TOMORROW: &str = "pause_tomorrow";
    pub const RESUME: &str = "resume";
    pub const ADMIN: &str = "admin";
    pub const PROCESSOR: &str = "processor";
    pub const LIBRARY: &str = "library";
    pub const SIGN_IN: &str = "sign_in";
    pub const SETUP: &str = "setup";
    pub const AUTOSTART: &str = "autostart";
    pub const QUIT: &str = "quit";
    /// SIGINT or SIGTERM to the tray (a logout, a shutdown, a terminal's Ctrl+C):
    /// quit as the menu's Quit does, but a library server keeps its cloud library
    /// (no `released` marker), as with any other signal.
    pub const QUIT_ON_SIGNAL: &str = "quit_on_signal";
}

/// The menu's first (greyed) line: "Mokuro Bunko 0.7.0-beta.4".
pub fn version_line() -> String {
    format!("Mokuro Bunko {}", env!("CARGO_PKG_VERSION"))
}

/// The toolkit side: shows a model (creating the icon the first time).
pub trait Ui {
    /// Show `m`; `autostart` is the "Start at login" check mark.
    fn show(&mut self, m: &MenuModel, autostart: bool) -> anyhow::Result<()>;
    /// Remove the icon (Quit).
    fn hide(&mut self);
}

fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The supervisor's view of the world, backed by the monitor.
struct MonitorWorld(Arc<Monitor>);

impl World for MonitorWorld {
    fn live_instance(&self, role: &str) -> Option<u32> {
        self.0.live_pid(role)
    }
    fn discovered(&self) -> bool {
        self.0.discovered()
    }
    fn service_active(&self, role: &str) -> Option<String> {
        supervise::service_active(role)
    }
    fn managed_instance(&self, role: &str) -> Option<u32> {
        let pid = self.0.live_pid(role)?;
        self.0
            .instances()
            .iter()
            .any(|l| l.control.pid == pid && l.status.as_ref().is_some_and(|s| s.managed))
            .then_some(pid)
    }
}

pub struct App {
    exe: PathBuf,
    layout: Layout,
    cli: Option<PathBuf>,
    child_env: Vec<(String, OsString)>,
    tray_config_path: PathBuf,
    tray_config: Option<TrayConfig>,
    /// tray.json's modification time when last read (a change adds its new roles).
    tray_config_mtime: Option<std::time::SystemTime>,
    /// This tray starts and supervises what tray.json lists (`--no-supervise`: not).
    supervise: bool,
    monitor: Arc<Monitor>,
    supervisor: Option<Supervisor>,
    send: Sender,
    model: Option<MenuModel>,
    autostart_shown: Option<bool>,
    first_run_checked: bool,
    /// A setup left half-way was looked at this start ([`setup_resume_decision`]).
    resume_checked: bool,
    /// When this tray started (how long a half-finished setup's server may take to say so).
    started: Instant,
    /// The setup app started this tray ([`FROM_SETUP_ENV`]).
    from_setup: bool,
    /// Each role's last status that came from a live answer, and when (restart grace).
    last_good: HashMap<String, (Status, Instant)>,
    /// Which "the update needs you" alarms were already shown.
    notified: Notified,
    /// Which cloud library states were already notified (on transitions only).
    storage_notices: crate::model::StorageNotices,
    /// Following an update of this program's own executable (`selfupdate`).
    follow: Follow,
    /// Bunko's own window, while one is open (`crate::window`).
    window: Arc<crate::window::Window>,
    /// The setup app started for the window, until it answers ([`SetupStart`]).
    setup: Arc<Mutex<Option<SetupStart>>>,
    /// Quit ran (a close request after it, or the loop's end, does nothing more).
    quit_done: bool,
    /// Every setup app this tray started, while it runs: Quit stops them too.
    helpers: Helpers,
}

/// The setup apps (`mokuro-bunko gui`) a tray started. They end by themselves (a
/// handover, or 10 minutes without a page), but not before then when the tray quits:
/// Quit stops them ([`Helpers::stop_all`]).
#[derive(Clone, Default)]
struct Helpers(Arc<Mutex<Vec<launch::Running>>>);

impl Helpers {
    fn add(&self, helper: launch::Running) {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|h| !h.has_exited());
        all.push(helper);
    }

    /// The pids of the ones still running: what Quit stops.
    #[cfg(test)]
    fn running(&self) -> Vec<u32> {
        let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        all.iter()
            .filter(|h| !h.has_exited())
            .map(|h| h.pid)
            .collect()
    }

    /// Stop each one still running: `ask` asks it through its control channel (true
    /// when it took the request), else it is terminated; one that has not exited after
    /// `grace` is killed.
    fn stop_all(&self, ask: impl Fn(u32) -> bool, grace: Duration) {
        let all: Vec<launch::Running> =
            std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        let all: Vec<launch::Running> = all.into_iter().filter(|h| !h.has_exited()).collect();
        for h in &all {
            if ask(h.pid) {
                tracing::info!("asked the setup app (pid {}) to stop", h.pid);
            } else {
                tracing::info!("stopping the setup app (pid {})", h.pid);
                h.terminate();
            }
        }
        let until = Instant::now() + grace;
        for h in &all {
            if h.wait_exit(until.saturating_duration_since(Instant::now())) {
                tracing::info!("the setup app (pid {}) stopped", h.pid);
            } else {
                tracing::warn!(
                    "the setup app (pid {}) did not stop in time; killing it",
                    h.pid
                );
                h.kill();
                // A kill is not instant: Quit leaves once the process is really gone
                // (or a second has passed), so nothing of it outlives the tray's exit.
                let _ = h.wait_exit(Duration::from_secs(1));
            }
        }
    }
}

/// `mokuro-bunko gui` started without a browser, for Bunko's window: its page opens
/// once the monitor sees it answer ([`setup_progress`]).
#[derive(Debug, Clone)]
struct SetupStart {
    pid: u32,
    /// The page to open (`/app/`).
    next: String,
    since: Instant,
}

/// How long the setup app started for the window has to answer before the tray gives
/// up on it (it answers within a second; the monitor looks every 3 s).
const SETUP_ANSWER_WAIT: Duration = Duration::from_secs(60);

/// The command line of `mokuro-bunko gui` for `next`: it opens the browser itself,
/// unless the tray shows its page in Bunko's window (`in_window`: `--no-browser`; the
/// tray opens the page as soon as the setup app answers).
fn gui_args(next: &str, in_window: bool) -> Vec<String> {
    let mut args = vec!["gui".to_string()];
    if in_window {
        args.push("--no-browser".into());
    }
    args.extend(["--open".to_string(), next.to_string()]);
    args
}

/// Where a setup app started for the window is.
#[derive(Debug, PartialEq)]
enum SetupProgress {
    /// It answers: open the page on its control listener.
    Answers(crate::status::ControlFile),
    /// Not yet.
    Wait,
    /// It did not answer in [`SETUP_ANSWER_WAIT`].
    GaveUp,
}

/// Whether the setup app `start` answers among `lives` (the monitor's instances).
fn setup_progress(start: &SetupStart, lives: &[Live], now: Instant) -> SetupProgress {
    let answers = lives.iter().find(|l| {
        l.control.pid == start.pid
            && l.control.role == "gui"
            && l.status.is_some()
            && l.error.is_none()
    });
    match answers {
        Some(l) => SetupProgress::Answers(l.control.clone()),
        None if now.duration_since(start.since) > SETUP_ANSWER_WAIT => SetupProgress::GaveUp,
        None => SetupProgress::Wait,
    }
}

/// The file that says this copy of Bunko is set up already (the tray then opens no
/// first-run pages), or None. A portable copy (`PORTABLE.txt`) looks only at its own
/// `data\` and at the variables the user set: another install's config on the same
/// machine (`%LOCALAPPDATA%\mokuro-bunko`) is not its own, and its instances would not
/// use it.
fn setup_found(env: &dyn Env, layout: &Layout, tray_config: &Path) -> Option<PathBuf> {
    let mut candidates = vec![tray_config.to_path_buf()];
    candidates.extend(env.path("MOKURO_CONFIG"));
    candidates.extend(env.path("MOKURO_PROCESSOR_CONFIG"));
    match &layout.portable_data {
        Some(data) => candidates.push(data.join("config.yaml")),
        None => {
            candidates.push(paths::server_default_config(env));
            candidates.extend(discover::processor_configs(env, None));
        }
    }
    candidates.into_iter().find(|p| p.exists())
}

/// Whether the first run opens the setup pages: `None` yes; else why not, for the log
/// (`found` [`setup_found`], `running` the instances the monitor sees).
fn first_run_decision(found: Option<&Path>, running: &[String]) -> Option<String> {
    match (found, running) {
        (None, []) => None,
        (Some(p), _) => Some(format!("{} says this Bunko is set up", p.display())),
        (None, r) => Some(format!("already running here: {}", r.join(", "))),
    }
}

/// Set (to `1`) by the setup app (`mokuro-bunko gui`) on the tray it starts when it
/// hands its server over: that tray opens no second setup page in that start.
pub const FROM_SETUP_ENV: &str = "BUNKO_TRAY_FROM_SETUP";

/// How long a start waits for the library server it runs to say whether its setup is
/// finished (it answers within seconds; a slow disk or a cloud library takes longer).
const RESUME_WAIT: Duration = Duration::from_secs(180);

/// What a start does about a setup that was left half-way ([`setup_resume_decision`]).
#[derive(Debug, PartialEq)]
enum SetupResume {
    /// Not known yet: look again at the next refresh.
    Wait,
    /// Open this page (the server's admin page, which leads to the wizard while setup
    /// is owed), as the first run opens the wizard.
    Open(String),
    /// Nothing to open, and why (for the log).
    Nothing(String),
}

/// Once per start: whether the library server this tray runs has not finished its
/// first-run setup (a setup quit half-way), so that its wizard opens again (not asked
/// when this start's first run opened the wizard). `runs_server`: tray.json
/// has this tray run a library server; `owed`: that server's word once it answers with
/// its library (`None`: not yet); `page`: the menu's admin link; `waited`: since start;
/// `from_setup`: the setup app started this tray when it handed its server over
/// ([`FROM_SETUP_ENV`]): the page that did so is the wizard, so nothing opens.
/// The same at a start at login as at any other: the login item starts the program with
/// the arguments of a start by hand (`autostart::launch_command`), and a library whose
/// setup is not finished reads nothing until it is.
fn setup_resume_decision(
    from_setup: bool,
    runs_server: bool,
    owed: Option<bool>,
    page: Option<&str>,
    waited: Duration,
) -> SetupResume {
    if from_setup {
        return SetupResume::Nothing(
            "this tray was started by the setup's hand-off: its page runs the wizard".into(),
        );
    }
    if !runs_server {
        return SetupResume::Nothing("this tray runs no library server".into());
    }
    match (owed, page) {
        (Some(false), _) => SetupResume::Nothing("the library's setup is finished".into()),
        (Some(true), Some(page)) => SetupResume::Open(page.to_string()),
        _ if waited > RESUME_WAIT => SetupResume::Nothing(format!(
            "the library server did not say within {} s whether its setup is finished",
            RESUME_WAIT.as_secs()
        )),
        _ => SetupResume::Wait,
    }
}

/// Whether Bunko's window can show pages: its helper is beside `exe` and of this
/// release (the test [`open_signed_in`] makes before it starts one; asks the helper
/// `--version` the first time, so not on the UI thread).
fn window_usable(exe: &Path, window: &crate::window::Window) -> bool {
    let Some(helper) = crate::window::helper_beside(exe) else {
        tracing::info!("{}: the setup app opens the browser", no_helper(exe));
        return false;
    };
    match window.helper_is_ours(&helper, env!("CARGO_PKG_VERSION")) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("Bunko's window cannot be used ({e}): the setup app opens the browser");
            false
        }
    }
}

/// Why there is no Bunko's window, for the log line before the browser opens.
fn no_helper(exe: &Path) -> String {
    let dir = exe.parent().unwrap_or(Path::new("."));
    format!(
        "Bunko's window ({}) is not in {}",
        crate::window::HELPER,
        dir.display()
    )
}

/// Start `cli gui ...` ([`gui_args`]), watched: a failure soon after the start is
/// reported as "Couldn't open the setup app".
fn spawn_setup_app(
    cli: &Path,
    env: &[(String, OsString)],
    next: &str,
    in_window: bool,
    on_early_exit: impl FnOnce(launch::EarlyExit) + Send + 'static,
) -> std::io::Result<launch::Running> {
    let mut cmd = std::process::Command::new(cli);
    cmd.args(gui_args(next, in_window))
        .envs(env.iter().map(|(k, v)| (k, v)))
        // Its own: `POST /control/stop` stops it on Quit.
        .env(bunko_control::types::MANAGED_ENV, "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    launch::spawn_watched(cmd, launch::EARLY, on_early_exit)
}

/// A `--version` answer: the replaced file that was asked, and the version it told.
type ProbeAnswer = (FileId, Option<String>);

/// The tray's own executable, as it was at start and as last looked at.
struct Follow {
    restart: Option<crate::RestartFn>,
    /// The executable when the tray started.
    started_as: Option<FileId>,
    /// The last replaced file whose version was asked (asked once per file).
    asked: Option<FileId>,
    next_check: Instant,
    /// A `--version` answer from the probe thread: (the file asked, its version).
    answer: Arc<Mutex<Option<ProbeAnswer>>>,
    probing: bool,
    /// A newer release is on disk: its version, and since when it waits.
    pending: Option<(String, Instant)>,
    /// Why it still waits (logged when it changes).
    waiting_for: Option<String>,
    /// The instances are stopped: the run loop restarts the process.
    restart_now: bool,
    /// The pauses this tray asked for to get the instances idle: role → their `until`.
    ours: HashMap<String, String>,
    /// When each role was last asked to pause (not more than every few seconds).
    asked_at: HashMap<String, Instant>,
    /// The previous tray's pauses for its restart, to lift once the role answers.
    resume: HashMap<String, String>,
    resume_by: Instant,
    /// `<tray data>/.tray-resume.json`.
    resume_file: PathBuf,
}

/// Run the tray until Quit (the toolkit of this platform).
pub fn run(setup: Setup) -> anyhow::Result<()> {
    #[cfg(any(windows, target_os = "macos"))]
    return native::run(setup);
    #[cfg(target_os = "linux")]
    return sni::run(setup);
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = setup;
        anyhow::bail!("there is no tray on this platform")
    }
}

impl App {
    /// Start the monitor, the supervisor and the redraw ticker; events go to `send`.
    pub fn start(setup: Setup, send: Sender) -> (App, std::fs::File) {
        let Setup {
            opts,
            exe,
            layout,
            cli,
            lock,
        } = setup;
        let env = ProcessEnv;
        let tray_config_path = layout.tray_config(&env);
        let tray_config = match TrayConfig::load(&tray_config_path) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("{e}");
                None
            }
        };
        let changed: Arc<dyn Fn() + Send + Sync> = {
            let s = send.clone();
            Arc::new(move || s(UserEvent::Changed))
        };
        let candidates = {
            let layout = layout.clone();
            let path = tray_config_path.clone();
            let extra = opts.storages.clone();
            // tray.json as it is now: a role added while the tray runs is looked for too.
            Box::new(move || {
                let tc = TrayConfig::load(&path).ok().flatten();
                discover::candidate_storages(&ProcessEnv, &layout, tc.as_ref(), &extra)
            })
        };
        let monitor = Monitor::start(candidates, changed.clone());
        let child_env = layout.child_env(&env);
        let supervisor = match (&tray_config, opts.supervise) {
            (Some(tc), true) if !tc.managed.is_empty() => Some(Supervisor::start(
                &tc.managed,
                |m| m.command_args(&ProcessEnv),
                Launch {
                    cli: cli.clone(),
                    env: child_env.clone(),
                    log_dir: layout.writable_log_dir(&env),
                },
                Arc::new(MonitorWorld(monitor.clone())),
                changed.clone(),
            )),
            _ => None,
        };
        // Re-render every few seconds even without events ("restarting in N s").
        {
            let s = send.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    s(UserEvent::Changed);
                }
            });
        }
        let tray_config_mtime = mtime(&tray_config_path);
        let resume_file = layout.writable_log_dir(&env).join(selfupdate::RESUME_FILE);
        // The pauses the previous tray made for its restart into this program.
        let resume: HashMap<String, String> = std::fs::read(&resume_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if !resume.is_empty() {
            let _ = std::fs::remove_file(&resume_file);
            tracing::info!(
                "lifting the pauses the previous tray made for its restart: {}",
                resume.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let follow = Follow {
            restart: opts.restart,
            started_as: selfupdate::file_id(&exe),
            asked: None,
            next_check: Instant::now() + selfupdate::CHECK_EVERY,
            answer: Arc::new(Mutex::new(None)),
            probing: false,
            pending: None,
            waiting_for: None,
            restart_now: false,
            ours: HashMap::new(),
            asked_at: HashMap::new(),
            resume,
            resume_by: Instant::now() + selfupdate::RESUME_WITHIN,
            resume_file,
        };
        let app = App {
            exe,
            layout,
            cli,
            child_env,
            supervise: opts.supervise,
            tray_config_mtime,
            tray_config_path,
            tray_config,
            monitor,
            supervisor,
            send,
            model: None,
            autostart_shown: None,
            first_run_checked: false,
            resume_checked: false,
            started: Instant::now(),
            from_setup: std::env::var_os(FROM_SETUP_ENV).is_some_and(|v| v == "1"),
            last_good: HashMap::new(),
            notified: Notified::default(),
            storage_notices: crate::model::StorageNotices::default(),
            follow,
            window: Arc::default(),
            setup: Arc::default(),
            quit_done: false,
            helpers: Helpers::default(),
        };
        (app, lock)
    }

    /// Handle one event; returns true to exit (Quit, or a restart into the updated
    /// program: then [`App::restart_process`]).
    pub fn on_event(&mut self, ui: &mut dyn Ui, event: UserEvent) -> bool {
        match event {
            UserEvent::Changed => {
                self.refresh(ui);
                if self.follow_update() {
                    self.stop_for_restart(ui);
                    return true;
                }
            }
            UserEvent::Menu(id) => {
                if self.on_menu(ui, &id) {
                    return true;
                }
                self.refresh(ui);
            }
        }
        false
    }

    pub fn current_model(&mut self) -> MenuModel {
        let lives = self.monitor.instances();
        let now = Instant::now();
        // Remember each role's last answer; a role that stops answering during its own
        // update restart keeps showing "Updating to X…" for a few minutes.
        for l in &lives {
            if let (Some(s), None) = (&l.status, &l.error) {
                self.last_good
                    .insert(l.control.role.clone(), (s.clone(), now));
            }
        }
        let grace = |last_good: &HashMap<String, (Status, Instant)>, role: &str| {
            last_good
                .get(role)
                .and_then(|(s, at)| autoupdate::restart_grace(Some(s), now.duration_since(*at)))
        };
        let mut updating: Vec<(String, Option<String>)> = Vec::new();
        let mut roles: Vec<&str> = lives.iter().map(|l| l.control.role.as_str()).collect();
        let slot_roles: Vec<String> = self
            .supervisor
            .as_ref()
            .map(|s| s.slots.iter().map(|x| x.managed.role.clone()).collect())
            .unwrap_or_default();
        roles.extend(slot_roles.iter().map(String::as_str));
        roles.extend(self.last_good.keys().map(String::as_str));
        roles.sort_unstable();
        roles.dedup();
        for role in roles {
            let answering = lives
                .iter()
                .any(|l| l.control.role == role && l.error.is_none() && l.status.is_some());
            if !answering && let Some(v) = grace(&self.last_good, role) {
                updating.push((role.to_string(), v));
            }
        }
        let instances: Vec<InstanceView> = lives
            .iter()
            .map(|l| {
                let mut status = l.status.clone();
                // An old status that said "restarting" is only trusted for the grace.
                if l.error.is_some()
                    && status
                        .as_ref()
                        .and_then(|s| s.update.as_ref())
                        .is_some_and(|u| autoupdate::is_restarting(&u.state))
                {
                    status = None;
                }
                InstanceView {
                    role: l.control.role.clone(),
                    status,
                    error: l.error.clone(),
                    tray_started: self
                        .supervisor
                        .as_ref()
                        .is_some_and(|s| s.is_child(l.control.pid)),
                }
            })
            .collect();
        let visible: Vec<&str> = lives.iter().map(|l| l.control.role.as_str()).collect();
        let supervised = self
            .supervisor
            .as_ref()
            .map(|s| s.views(&visible))
            .unwrap_or_default();
        let notice = self.monitor.notice();
        let mut m = model::build(&model::Inputs {
            instances: &instances,
            supervised: &supervised,
            updating: &updating,
            notice: notice.as_deref(),
            now: chrono::Local::now(),
        });
        if let Some((v, _)) = &self.follow.pending
            && self.follow.waiting_for.is_some()
        {
            m.status_lines.push(selfupdate::waiting_line(v));
        }
        m
    }

    /// What each instance this tray runs (its children and the ones it adopted) is
    /// doing; instances it only watches (services, other processes) do not count.
    fn supervised_activity(&self) -> Vec<(String, selfupdate::Activity)> {
        self.supervised_lives()
            .into_iter()
            .map(|(role, live)| {
                let status = live
                    .as_ref()
                    .filter(|l| l.error.is_none())
                    .and_then(|l| l.status.as_ref());
                (role, selfupdate::activity(status))
            })
            .collect()
    }

    /// The instances this tray runs, by role, with what the monitor knows of them.
    fn supervised_lives(&self) -> Vec<(String, Option<Live>)> {
        let Some(sup) = &self.supervisor else {
            return Vec::new();
        };
        let lives = self.monitor.instances();
        sup.slots
            .iter()
            .filter_map(|slot| {
                let pid = slot.child_pid().or_else(|| slot.adopted_pid())?;
                let live = lives.iter().find(|l| l.control.pid == pid).cloned();
                Some((slot.managed.role.clone(), live))
            })
            .collect()
    }

    /// An instance that reads volume after volume is never idle by itself: ask the
    /// ones reading to pause after their current volume (a pause that lifts itself after
    /// [`selfupdate::PAUSE_FOR`]); the restarted tray lifts it.
    fn make_gaps(&mut self) {
        let now = chrono::Utc::now();
        for (role, live) in self.supervised_lives() {
            let Some(live) = live else { continue };
            let (Some(status), None) = (&live.status, &live.error) else {
                continue;
            };
            let ours = self.follow.ours.get(&role).map(String::as_str);
            if !selfupdate::should_pause(status, ours, now)
                || self
                    .follow
                    .asked_at
                    .get(&role)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
            {
                continue;
            }
            let until = selfupdate::pause_until(now);
            self.follow.asked_at.insert(role.clone(), Instant::now());
            self.follow.ours.insert(role.clone(), until.clone());
            let (monitor, send) = (self.monitor.clone(), self.send.clone());
            std::thread::spawn(move || {
                let req = PauseRequest {
                    mode: "after_volume",
                    until: Some(until),
                    reason: Some("schedule"),
                };
                match Client::new(&live.control).pause(&req) {
                    Ok(status) => {
                        tracing::info!(
                            "{role} (pid {}) pauses after its current volume, for the tray's restart",
                            live.control.pid
                        );
                        monitor.record(live.control.pid, status);
                    }
                    Err(e) => tracing::warn!("asking {role} to pause for the restart: {e}"),
                }
                send(UserEvent::Changed);
            });
        }
    }

    /// Lift the pauses the previous tray made for its restart, once their roles answer.
    fn lift_restart_pauses(&mut self) {
        if self.follow.resume.is_empty() {
            return;
        }
        if Instant::now() > self.follow.resume_by {
            tracing::warn!(
                "the restart pauses of {} were not lifted in time; they lift by themselves",
                self.follow
                    .resume
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            self.follow.resume.clear();
            return;
        }
        for l in self.monitor.instances() {
            let (Some(status), None) = (&l.status, &l.error) else {
                continue;
            };
            let Some(until) = self.follow.resume.remove(&l.control.role) else {
                continue;
            };
            if !selfupdate::is_our_pause(status, &until) {
                tracing::info!(
                    "{} is not in the restart's pause any more; leaving its state as it is",
                    l.control.role
                );
                continue;
            }
            let (monitor, send) = (self.monitor.clone(), self.send.clone());
            std::thread::spawn(move || {
                match Client::new(&l.control).resume() {
                    Ok(status) => {
                        tracing::info!(
                            "{} (pid {}) resumed after the tray's restart",
                            l.control.role,
                            l.control.pid
                        );
                        monitor.record(l.control.pid, status);
                    }
                    Err(e) => tracing::warn!(
                        "resuming {} after the restart: {e} (its pause lifts by itself)",
                        l.control.role
                    ),
                }
                send(UserEvent::Changed);
            });
        }
    }

    /// Look at this program's executable (every [`selfupdate::CHECK_EVERY`]); with a
    /// newer release on disk, true once every instance this tray runs is idle.
    fn follow_update(&mut self) -> bool {
        if self.follow.restart.is_none() || self.follow.restart_now {
            return false;
        }
        let now = Instant::now();
        // The probe thread's answer about a replaced file.
        let answer = self
            .follow
            .answer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((id, version)) = answer {
            self.follow.probing = false;
            self.follow.asked = Some(id);
            let mine = env!("CARGO_PKG_VERSION");
            match version {
                Some(v) if selfupdate::is_newer(&v, mine) => {
                    tracing::info!(
                        "{} was updated to {v} (this tray runs {mine}): restarting into it once the instances it runs are idle",
                        self.exe.display()
                    );
                    self.follow.pending = Some((v, now));
                }
                Some(v) => tracing::info!(
                    "{} changed but is {v} (this tray runs {mine}): not restarting",
                    self.exe.display()
                ),
                None => tracing::warn!(
                    "{} changed but did not tell its version: not restarting",
                    self.exe.display()
                ),
            }
        }
        if self.follow.pending.is_none() && !self.follow.probing && now >= self.follow.next_check {
            self.follow.next_check = now + selfupdate::CHECK_EVERY;
            if let Some(id) = selfupdate::file_id(&self.exe)
                && Some(&id) != self.follow.started_as.as_ref()
                && Some(&id) != self.follow.asked.as_ref()
            {
                self.follow.probing = true;
                let (exe, cli, slot) = (
                    self.exe.clone(),
                    self.cli.clone(),
                    self.follow.answer.clone(),
                );
                let send = self.send.clone();
                std::thread::spawn(move || {
                    // Let the update finish writing every copy before asking.
                    std::thread::sleep(Duration::from_secs(5));
                    let t = Duration::from_secs(20);
                    let v = selfupdate::query_version(&exe, t)
                        .or_else(|| cli.and_then(|c| selfupdate::query_version(&c, t)));
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, v));
                    send(UserEvent::Changed);
                });
            }
        }
        let Some((version, since)) = self.follow.pending.clone() else {
            return false;
        };
        self.make_gaps();
        match selfupdate::decide(&self.supervised_activity(), now.duration_since(since)) {
            selfupdate::Decision::Wait(why) => {
                if self.follow.waiting_for.as_deref() != Some(why.as_str()) {
                    tracing::info!("restart into {version} waits: {why}");
                    self.follow.waiting_for = Some(why);
                }
                false
            }
            selfupdate::Decision::Restart => {
                tracing::info!("restarting the tray into {version}");
                true
            }
        }
    }

    /// Before the restart: hide the icon and stop the instances this tray runs, as
    /// Quit does (the new tray starts them again, as at login).
    fn stop_for_restart(&mut self, ui: &mut dyn Ui) {
        if !self.follow.ours.is_empty() {
            match serde_json::to_vec(&self.follow.ours)
                .map_err(std::io::Error::other)
                .and_then(|b| std::fs::write(&self.follow.resume_file, b))
            {
                Ok(()) => {}
                Err(e) => tracing::warn!(
                    "{}: {e} (the restart's pauses lift by themselves)",
                    self.follow.resume_file.display()
                ),
            }
        }
        // A restart: the library servers keep their cloud libraries.
        self.quit(ui, false);
        self.follow.restart_now = true;
    }

    /// Whether the loop ended for a restart into the updated program.
    pub fn wants_restart(&self) -> bool {
        self.follow.restart_now
    }

    /// Replace this process with the updated program (Unix: exec, same pid; Windows:
    /// a new process, then this one exits). The tray lock is released first so the new
    /// tray can take it. Returns only when that failed.
    pub fn restart_process(&self, lock: &std::fs::File) {
        let Some(restart) = self.follow.restart else {
            return;
        };
        let _ = fs4::FileExt::unlock(lock);
        // The log writer runs on its own thread: give it a moment to write the last lines.
        std::thread::sleep(Duration::from_millis(300));
        let Err(e) = restart();
        tracing::error!("could not restart the tray into the updated program: {e}");
    }

    /// One desktop notification per distinct "the update needs you" problem. These are
    /// alarms: they ignore `tray.json`'s `notifications` switch.
    fn notify_update_problems(&mut self) {
        for l in self.monitor.instances() {
            let (Some(s), None) = (&l.status, &l.error) else {
                continue;
            };
            for a in self.notified.observe(&l.control.role, s) {
                tracing::warn!("update needs the owner ({}): {}", a.role, a.text);
                notify::alarm(Alarm::TITLE, &a.body());
            }
            // A cloud library that needs the owner (0.8): on transitions only.
            if let Some((title, body)) = self.storage_notices.observe(&l.control.role, s) {
                tracing::warn!("library storage needs the owner: {body}");
                notify::alarm(&title, &body);
            }
        }
    }

    /// Show the current model (first call: create the icon). An error creating the icon
    /// is returned: the tray cannot work without it.
    pub fn refresh_or_fail(&mut self, ui: &mut dyn Ui) -> anyhow::Result<()> {
        self.maybe_first_run();
        self.notify_update_problems();
        let m = self.current_model();
        // Ticked for this program's own login item only (another copy's is not this one).
        let autostart_on = autostart::menu_state(autostart::entry_is_for(&ProcessEnv, &self.exe)).0;
        if self.model.as_ref() == Some(&m) && self.autostart_shown == Some(autostart_on) {
            return Ok(());
        }
        ui.show(&m, autostart_on)?;
        self.model = Some(m);
        self.autostart_shown = Some(autostart_on);
        Ok(())
    }

    /// tray.json changed while the tray runs (the setup wizard handed it a server or a
    /// processor): supervise the roles it gained. A role it lost keeps running until
    /// Quit (the pages stop it themselves when they take it away).
    fn reload_tray_config(&mut self) {
        let now = mtime(&self.tray_config_path);
        if now == self.tray_config_mtime || !self.supervise {
            return;
        }
        self.tray_config_mtime = now;
        let conf = match TrayConfig::load(&self.tray_config_path) {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                tracing::error!("{e}");
                return;
            }
        };
        let added = match self.supervisor.as_mut() {
            Some(sup) => sup.add(&conf.managed),
            None if !conf.managed.is_empty() => {
                let send = self.send.clone();
                let sup = Supervisor::start(
                    &conf.managed,
                    |m| m.command_args(&ProcessEnv),
                    Launch {
                        cli: self.cli.clone(),
                        env: self.child_env.clone(),
                        log_dir: self.layout.writable_log_dir(&ProcessEnv),
                    },
                    Arc::new(MonitorWorld(self.monitor.clone())),
                    Arc::new(move || send(UserEvent::Changed)),
                );
                let n = sup.slots.len();
                self.supervisor = Some(sup);
                n
            }
            None => 0,
        };
        if added > 0 {
            tracing::info!(
                "{} changed: now also running {}",
                self.tray_config_path.display(),
                conf.managed
                    .iter()
                    .map(|m| m.role.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        self.tray_config = Some(conf);
    }

    fn refresh(&mut self, ui: &mut dyn Ui) {
        self.reload_tray_config();
        self.lift_restart_pauses();
        self.open_setup_when_it_answers();
        if let Err(e) = self.refresh_or_fail(ui) {
            tracing::error!("tray: {e:#}");
        }
        self.maybe_resume_setup();
    }

    /// Nothing configured and nothing running: open the setup wizard once. When it does
    /// not, the log says why in one line.
    fn maybe_first_run(&mut self) {
        if self.first_run_checked || !self.monitor.discovered() {
            return;
        }
        self.first_run_checked = true;
        let found = setup_found(&ProcessEnv, &self.layout, &self.tray_config_path);
        let running: Vec<String> = self
            .monitor
            .instances()
            .iter()
            .map(|l| format!("{} (pid {})", l.control.role, l.control.pid))
            .collect();
        match first_run_decision(found.as_deref(), &running) {
            None => {
                tracing::info!("nothing is set up here yet: starting the setup wizard");
                self.spawn_gui("/app/");
                self.resume_checked = true;
            }
            Some(why) => tracing::info!("no first-run setup: {why}"),
        }
    }

    /// A setup quit half-way (the library server this tray runs says its setup is not
    /// finished): open its wizard again, once per start, as the first run does.
    fn maybe_resume_setup(&mut self) {
        if self.resume_checked || !self.first_run_checked {
            return;
        }
        let runs_server = self
            .supervisor
            .as_ref()
            .is_some_and(|s| s.slots.iter().any(|x| x.managed.role == "server"));
        let owed = self
            .supervised_lives()
            .into_iter()
            .find(|(role, _)| role == "server")
            .and_then(|(_, live)| live)
            .filter(|l| l.error.is_none())
            .and_then(|l| l.status)
            .and_then(|s| s.library)
            .map(|l| l.setup_owed == Some(true));
        let page = self.model.as_ref().and_then(|m| m.admin_url.clone());
        match setup_resume_decision(
            self.from_setup,
            runs_server,
            owed,
            page.as_deref(),
            self.started.elapsed(),
        ) {
            SetupResume::Wait => {}
            SetupResume::Open(page) => {
                self.resume_checked = true;
                tracing::info!("the library's setup is not finished: opening it again ({page})");
                self.open_link(&page);
            }
            SetupResume::Nothing(why) => {
                self.resume_checked = true;
                tracing::info!("no setup to resume: {why}");
            }
        }
    }

    /// `mokuro-bunko gui`: the app pages with nothing running. Where Bunko's window can
    /// show them, it starts with `--no-browser` and the tray opens `next` on it in the
    /// window once it answers ([`App::open_setup_when_it_answers`]), as every other
    /// page; else `gui --open <next>`, which opens the browser itself.
    fn spawn_gui(&self, next: &str) {
        let Some(cli) = self.cli.clone() else {
            self.monitor
                .set_notice("the mokuro-bunko command line was not found".into());
            return;
        };
        if let Some(s) = self
            .setup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && s.since.elapsed() <= SETUP_ANSWER_WAIT
        {
            tracing::info!(
                "the setup app (pid {}) is starting already: its page opens once it answers",
                s.pid
            );
            return;
        }
        let start = {
            let (env, monitor, window, setup, send, helpers) = (
                self.child_env.clone(),
                self.monitor.clone(),
                self.window.clone(),
                self.setup.clone(),
                self.send.clone(),
                self.helpers.clone(),
            );
            let (exe, next) = (self.exe.clone(), next.to_string());
            move || {
                let in_window = window_usable(&exe, &window);
                let failed = {
                    let (monitor, setup) = (monitor.clone(), setup.clone());
                    move |e: launch::EarlyExit| {
                        setup.lock().unwrap_or_else(|e| e.into_inner()).take();
                        report_failure(&monitor, "Couldn't open the setup app", &e);
                    }
                };
                let started = spawn_setup_app(&cli, &env, &next, in_window, failed).map(|r| {
                    let pid = r.pid;
                    helpers.add(r);
                    pid
                });
                match started {
                    Ok(pid) if in_window => {
                        tracing::info!(
                            "started `mokuro-bunko gui --no-browser` (pid {pid}): {next} opens in Bunko's window once it answers"
                        );
                        *setup.lock().unwrap_or_else(|e| e.into_inner()) = Some(SetupStart {
                            pid,
                            next,
                            since: Instant::now(),
                        });
                        send(UserEvent::Changed);
                    }
                    Ok(pid) => tracing::info!("started `mokuro-bunko gui` (pid {pid})"),
                    Err(e) => monitor.set_notice(format!("could not start mokuro-bunko gui: {e}")),
                }
            }
        };
        if crate::window::helper_beside(&self.exe).is_some() {
            // Asking the helper its version can take a moment: not on the UI thread.
            std::thread::spawn(start);
        } else {
            start();
        }
    }

    /// The setup app started for the window answers: open its page there, signed in,
    /// as every other page (the browser with a fresh code where the window cannot).
    fn open_setup_when_it_answers(&self) {
        let mut slot = self.setup.lock().unwrap_or_else(|e| e.into_inner());
        let Some(start) = slot.as_ref() else { return };
        if crate::discover::pid_alive(start.pid) == Some(false) {
            // Gone before it answered: an error exit is reported by its watcher.
            tracing::warn!(
                "the setup app (pid {}) exited before it answered",
                start.pid
            );
            *slot = None;
            return;
        }
        match setup_progress(start, &self.monitor.instances(), Instant::now()) {
            SetupProgress::Wait => {}
            SetupProgress::Answers(control) => {
                let next = start.next.clone();
                *slot = None;
                drop(slot);
                tracing::info!(
                    "the setup app (pid {}) answers: opening {next}",
                    control.pid
                );
                self.open_signed_in(control, next);
            }
            SetupProgress::GaveUp => {
                tracing::error!(
                    "the setup app (pid {}) did not answer within {} s",
                    start.pid,
                    SETUP_ANSWER_WAIT.as_secs()
                );
                *slot = None;
                self.monitor
                    .set_notice("Couldn't open the setup app: it did not answer (see logs)".into());
            }
        }
    }

    /// The instance whose pages to open: library server, then processor, then setup.
    fn page_host(&self) -> Option<Live> {
        let lives = self.monitor.instances();
        ["server", "processor", "gui"].iter().find_map(|role| {
            lives
                .iter()
                .find(|l| l.control.role == *role && l.status.is_some())
                .cloned()
        })
    }

    /// Open `next` on the page host, signed in with a fresh single-use code (asked for
    /// off the UI thread).
    fn open_page(&self, next: &str) {
        match self.page_host() {
            Some(live) => {
                tracing::info!(
                    "opening {next} on the {} instance (pid {})",
                    live.control.role,
                    live.control.pid
                );
                self.open_signed_in(live.control, next.to_string());
            }
            None => self.spawn_gui(next),
        }
    }

    /// A menu link: a web address in the browser, or a page of the library server's
    /// control host (its pages are the desktop app's, `model::is_app_page`), signed in
    /// with a fresh single-use code.
    fn open_link(&self, link: &str) {
        if !model::is_app_page(link) {
            open_url(link, &self.monitor);
            return;
        }
        let live = self
            .monitor
            .instances()
            .into_iter()
            .find(|l| l.control.role == "server" && l.status.is_some());
        let Some(live) = live else { return };
        self.open_signed_in(live.control, link.to_string());
    }

    /// The processor's own status page (on its control host, signed in).
    fn open_processor(&self) {
        let live = self
            .monitor
            .instances()
            .into_iter()
            .find(|l| l.control.role == "processor" && l.status.is_some());
        let Some(live) = live else { return };
        self.open_signed_in(live.control, "/app/dashboard".to_string());
    }

    fn open_signed_in(&self, control: crate::status::ControlFile, next: String) {
        open_signed_in(&self.exe, &self.window, control, next, &self.monitor);
    }

    fn pause_all(&self, req: Option<PauseRequest>) {
        let targets: Vec<Live> = self
            .monitor
            .instances()
            .into_iter()
            .filter(|l| l.status.as_ref().is_some_and(|s| s.can_pause()))
            .collect();
        let monitor = self.monitor.clone();
        let send = self.send.clone();
        std::thread::spawn(move || {
            for live in targets {
                let client = Client::new(&live.control);
                let res = match &req {
                    Some(r) => client.pause(r),
                    None => client.resume(),
                };
                let what = if req.is_some() { "pause" } else { "resume" };
                match res {
                    Ok(status) => {
                        tracing::info!(
                            "{what} {} (pid {}): now {}",
                            live.control.role,
                            live.control.pid,
                            status.state
                        );
                        monitor.record(live.control.pid, status);
                    }
                    Err(e) => {
                        tracing::error!("{what} {}: {e}", live.control.role);
                        monitor.set_notice(format!("{what} failed: {e}"));
                    }
                }
            }
            send(UserEvent::Changed);
        });
    }

    fn toggle_autostart(&mut self) {
        let env = ProcessEnv;
        // Another copy's item: the click writes this program's in its place.
        let want = autostart::menu_state(autostart::entry_is_for(&env, &self.exe)).1;
        if let Err(e) = autostart::set(&env, &self.exe, want) {
            tracing::error!("start at login: {e}");
            self.monitor.set_notice(format!("start at login: {e}"));
        } else {
            tracing::info!("start at login: {want}");
        }
        // The next refresh shows the check mark as it now is.
        self.autostart_shown = None;
    }

    /// Stop the instances this tray runs and go. `release`: the menu's Quit, so a
    /// library server hands its cloud library over to another Bunko on the way out
    /// (not on a restart into an update, nor on a signal).
    fn quit(&mut self, ui: &mut dyn Ui, release: bool) {
        if self.quit_done {
            return;
        }
        self.quit_done = true;
        ui.hide();
        self.window.close();
        // The setup apps it started (they have nothing to hand over).
        {
            let monitor = self.monitor.clone();
            self.helpers.stop_all(
                |pid| {
                    monitor
                        .client_for_pid(pid)
                        .is_some_and(|c| c.stop(false).is_ok())
                },
                Duration::from_secs(5),
            );
        }
        if let Some(sup) = &self.supervisor {
            let monitor = self.monitor.clone();
            sup.stop_all(
                |pid| match monitor.client_for_pid(pid) {
                    Some(c) => c.stop(release).is_ok(),
                    None => false,
                },
                Duration::from_secs(30),
            );
        }
        self.monitor.stop();
        tracing::info!("quit");
    }

    /// The system ends the tray without a Quit (the session ends): stop as on a
    /// signal ([`id::QUIT_ON_SIGNAL`]). Nothing after a Quit. (Linux: signals only.)
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn quit_by_system(&mut self, ui: &mut dyn Ui) {
        if !self.quit_done {
            tracing::info!("the session ends: quitting");
            self.quit(ui, false);
        }
    }

    /// Returns true to exit.
    fn on_menu(&mut self, ui: &mut dyn Ui, id: &str) -> bool {
        // A close request from the system (a signal, WM_CLOSE) comes in as a menu id but
        // is no menu choice: where it came from is logged already.
        if id != id::QUIT_ON_SIGNAL {
            tracing::info!("menu: {id}");
        }
        let now = chrono::Local::now();
        match id {
            id::PAUSE_AFTER => self.pause_all(Some(PauseRequest {
                mode: "after_volume",
                until: None,
                reason: None,
            })),
            id::PAUSE_NOW => self.pause_all(Some(PauseRequest {
                mode: "now",
                until: None,
                reason: None,
            })),
            id::PAUSE_HOUR => self.pause_all(Some(PauseRequest {
                mode: "now",
                until: Some(model::in_one_hour(now)),
                reason: None,
            })),
            id::PAUSE_TOMORROW => self.pause_all(Some(PauseRequest {
                mode: "now",
                until: Some(model::tomorrow_at_8(now)),
                reason: None,
            })),
            id::RESUME => self.pause_all(None),
            id::ADMIN => {
                if let Some(url) = self.model.as_ref().and_then(|m| m.admin_url.clone()) {
                    self.open_link(&url);
                }
            }
            id::PROCESSOR => self.open_processor(),
            id::LIBRARY => {
                if let Some(url) = self.model.as_ref().and_then(|m| m.library_url.clone()) {
                    self.open_link(&url);
                }
            }
            id::SIGN_IN => {
                if let Some(url) = self.model.as_ref().and_then(|m| m.sign_in_url.clone()) {
                    self.open_link(&url);
                }
            }
            id::SETUP => self.open_page("/app/"),
            id::AUTOSTART => self.toggle_autostart(),
            id::QUIT => {
                self.quit(ui, true);
                return true;
            }
            id::QUIT_ON_SIGNAL => {
                self.quit(ui, false);
                return true;
            }
            other => tracing::debug!("menu event {other}"),
        }
        false
    }
}

/// A page of an instance's control host (`next`, `/app/...`), signed in with a fresh
/// single-use code (asked for off the UI thread): in Bunko's own window when its helper
/// is beside the program and of this release (`crate::window`; the window open already
/// takes it), else in the browser. A helper that cannot show it (it exits at once)
/// leaves the page to the browser, with a new code.
fn open_signed_in(
    exe: &Path,
    window: &Arc<crate::window::Window>,
    control: crate::status::ControlFile,
    next: String,
    monitor: &Arc<Monitor>,
) {
    let helper = crate::window::helper_beside(exe);
    let exe = exe.to_path_buf();
    let monitor = monitor.clone();
    let window = window.clone();
    std::thread::spawn(move || {
        let url = match Client::new(&control).sign_in_url(&next) {
            Ok(url) => url,
            Err(e) => {
                tracing::error!("sign-in code from the {}: {e}", control.role);
                monitor.set_notice(format!("could not open the page: {e}"));
                return;
            }
        };
        if let Some(helper) = helper {
            // A new helper only when it is this release's (the window open already
            // is: this tray started it).
            let cmd = || {
                window
                    .helper_is_ours(&helper, env!("CARGO_PKG_VERSION"))
                    .map_err(std::io::Error::other)?;
                #[allow(unused_mut)]
                let mut cmd = std::process::Command::new(&helper);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                }
                Ok(cmd)
            };
            let (m, c, n) = (monitor.clone(), control.clone(), next.clone());
            let shown = window.show(&url, cmd, move |e| {
                tracing::warn!(
                    "Bunko's window could not show the page ({}): opening it in the browser",
                    e.reason()
                );
                match Client::new(&c).sign_in_url(&n) {
                    Ok(url) => open_url(&url, &m),
                    Err(e) => m.set_notice(format!("could not open the page: {e}")),
                }
            });
            match shown {
                Ok(how) => {
                    tracing::info!("{next} in Bunko's window: {how:?}");
                    return;
                }
                Err(e) => tracing::warn!(
                    "Bunko's window did not start ({e}): opening the page in the browser"
                ),
            }
        } else {
            tracing::info!("{}: opening the page in the browser", no_helper(&exe));
        }
        open_url(&url, &monitor);
    });
}

/// A helper that failed right after a menu click: logged, shown as the menu notice,
/// and on macOS as a notification.
fn report_failure(monitor: &Monitor, what: &str, e: &launch::EarlyExit) {
    tracing::error!("{what}: {} ({})", e.reason(), e.status);
    // A menu item is one line: keep it short, the log has the whole message.
    let mut reason = e.reason();
    if reason.chars().count() > 90 {
        reason = reason.chars().take(89).collect::<String>() + "…";
    }
    monitor.set_notice(format!("{what}: {reason} (see logs)"));
    launch::notify("Mokuro Bunko", &format!("{what}: {}", e.reason()));
}

fn open_url(url: &str, monitor: &Arc<Monitor>) {
    // Never log the URL itself: it carries a sign-in code.
    #[cfg(unix)]
    {
        // The desktop's opener (`open` on macOS, xdg-open & co. on Linux), watched so
        // that a failure is shown instead of nothing happening.
        // macOS: `open` from PATH, as `mokuro-bunko gui` does (the `open` crate runs
        // /usr/bin/open by absolute path, which a test's stand-in cannot catch).
        let commands = if cfg!(target_os = "macos") {
            let mut c = std::process::Command::new("open");
            c.arg(url);
            vec![c]
        } else {
            open::commands(url)
        };
        for cmd in commands {
            let m = monitor.clone();
            match launch::spawn_watched(cmd, launch::EARLY, move |e| {
                report_failure(&m, "Couldn't open the browser", &e)
            }) {
                Ok(_) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    tracing::error!("could not open the browser: {e}");
                    monitor.set_notice(format!("Couldn't open the browser: {e}"));
                    return;
                }
            }
        }
        monitor.set_notice("Couldn't open the browser: no opener found (xdg-open)".into());
    }
    #[cfg(not(unix))]
    if let Err(e) = open::that_detached(url) {
        tracing::error!("could not open the browser: {e}");
        monitor.set_notice(format!("Couldn't open the browser: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ControlFile;

    /// A portable copy looks only at its own `data\` (and the variables the user set):
    /// another install's config on the machine does not keep its first-run pages shut.
    #[test]
    fn a_portable_copy_ignores_another_installs_config() {
        use crate::paths::test_env::FakeEnv;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("local");
        let env = FakeEnv::default()
            .with("HOME", dir.path().join("home"))
            .with("XDG_CONFIG_HOME", &base)
            .with("XDG_DATA_HOME", &base)
            .with("LOCALAPPDATA", &base)
            .with("APPDATA", dir.path().join("roaming"));
        // Another install's config, at the default place.
        let other = paths::server_default_config(&env);
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "server: {}\n").unwrap();
        let installed = Layout::detect(&dir.path().join("installed"));
        let found = setup_found(&env, &installed, &installed.tray_config(&env));
        assert_eq!(found.as_deref(), Some(other.as_path()));

        let copy = dir.path().join("portable");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("PORTABLE.txt"), "").unwrap();
        let portable = Layout::detect(&copy);
        let tray_json = portable.tray_config(&env);
        // The default processor.yaml is another install's too.
        std::fs::write(paths::processor_default_config(&env), "processor: {}\n").unwrap();
        assert_eq!(setup_found(&env, &portable, &tray_json), None);
        assert_eq!(first_run_decision(None, &[]), None);
        // Its own data\config.yaml, or tray.json, says it is set up.
        let data = copy.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.yaml"), "server: {}\n").unwrap();
        assert_eq!(
            setup_found(&env, &portable, &tray_json),
            Some(data.join("config.yaml"))
        );
        std::fs::remove_file(data.join("config.yaml")).unwrap();
        std::fs::write(&tray_json, "{}").unwrap();
        assert_eq!(
            setup_found(&env, &portable, &tray_json),
            Some(tray_json.clone())
        );
        std::fs::remove_file(&tray_json).unwrap();
        // A config the user named in MOKURO_CONFIG counts anywhere.
        let named = env.with("MOKURO_CONFIG", &other);
        assert_eq!(
            setup_found(&named, &portable, &tray_json).as_deref(),
            Some(other.as_path())
        );
    }

    /// When the first-run pages do not open, the log line says which file or which
    /// running instance kept them shut.
    #[test]
    fn the_first_run_says_why_it_opens_nothing() {
        assert_eq!(first_run_decision(None, &[]), None);
        let why = first_run_decision(Some(Path::new("/x/config.yaml")), &[]).unwrap();
        assert!(why.contains("/x/config.yaml"), "{why}");
        let why = first_run_decision(None, &["server (pid 7)".into()]).unwrap();
        assert_eq!(why, "already running here: server (pid 7)");
    }

    /// A setup quit half-way opens again at the next start, once the library server
    /// the tray runs says so; a finished one, or a tray that runs no server, opens
    /// nothing; a server that never says gives up after a while.
    #[test]
    fn a_setup_quit_half_way_opens_again() {
        let page = Some("/app/library/_admin");
        let soon = Duration::from_secs(5);
        assert_eq!(
            setup_resume_decision(false, true, Some(true), page, soon),
            SetupResume::Open("/app/library/_admin".into())
        );
        // Finished: nothing, however long it took to say so.
        for waited in [soon, RESUME_WAIT * 2] {
            assert!(matches!(
                setup_resume_decision(false, true, Some(false), page, waited),
                SetupResume::Nothing(_)
            ));
        }
        // Not answering yet (or no link yet): wait, then give up.
        assert_eq!(
            setup_resume_decision(false, true, None, page, soon),
            SetupResume::Wait
        );
        assert_eq!(
            setup_resume_decision(false, true, Some(true), None, soon),
            SetupResume::Wait
        );
        let SetupResume::Nothing(why) =
            setup_resume_decision(false, true, None, page, RESUME_WAIT + soon)
        else {
            panic!("gives up");
        };
        assert!(why.contains("did not say"), "{why}");
        // A tray the setup's own hand-off started: the page that started it runs the
        // wizard already.
        let SetupResume::Nothing(why) = setup_resume_decision(true, true, Some(true), page, soon)
        else {
            panic!("a tray the setup started opens no second setup");
        };
        assert!(why.contains("hand-off"), "{why}");
        // A tray that runs no library server (a processor, or one it only watches).
        assert!(matches!(
            setup_resume_decision(false, false, Some(true), page, soon),
            SetupResume::Nothing(_)
        ));
    }

    /// Quit stops the setup apps the tray started: through their control channel when
    /// they take the request, else terminated; one that does not go is killed.
    #[cfg(unix)]
    #[test]
    fn quit_stops_the_setup_apps_the_tray_started() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("mokuro-bunko");
        // A setup app that runs until stopped (and ignores SIGTERM in `stubborn`).
        std::fs::write(
            &cli,
            "#!/bin/sh\n[ -n \"$STUBBORN\" ] && trap '' TERM\nwhile :; do sleep 0.1; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let helpers = Helpers::default();
        let start = |env: &[(String, OsString)]| {
            let r = spawn_setup_app(&cli, env, "/app/", true, |_| {}).unwrap();
            let pid = r.pid;
            helpers.add(r);
            pid
        };
        let polite = start(&[]);
        let stubborn = start(&[("STUBBORN".into(), "1".into())]);
        assert_eq!(helpers.running(), [polite, stubborn]);
        // Nothing answers on a control channel here: each is terminated, and the one
        // that ignores that is killed after the grace.
        let asked = Mutex::new(Vec::new());
        let t0 = Instant::now();
        helpers.stop_all(
            |pid| {
                asked.lock().unwrap().push(pid);
                false
            },
            Duration::from_secs(2),
        );
        assert_eq!(*asked.lock().unwrap(), [polite, stubborn]);
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert!(helpers.running().is_empty());
        for pid in [polite, stubborn] {
            assert_eq!(crate::discover::pid_alive(pid), Some(false), "pid {pid}");
        }
        // A second Quit finds nothing to stop.
        helpers.stop_all(|_| panic!("nothing runs"), Duration::from_secs(1));
    }

    #[test]
    fn the_setup_app_opens_no_browser_when_the_window_shows_its_page() {
        assert_eq!(gui_args("/app/", false), ["gui", "--open", "/app/"]);
        assert_eq!(
            gui_args("/app/", true),
            ["gui", "--no-browser", "--open", "/app/"]
        );
    }

    fn live(role: &str, pid: u32, answers: bool) -> Live {
        Live {
            storage: PathBuf::from("/nonexistent"),
            control: ControlFile {
                role: role.into(),
                pid,
                port: 4000,
                token: "t".into(),
                version: String::new(),
                started_at: String::new(),
            },
            status: answers.then(Status::default),
            error: None,
        }
    }

    /// The page opens on the setup app the tray started, once it answers; never on
    /// another instance; and the tray gives up after [`SETUP_ANSWER_WAIT`].
    #[test]
    fn the_page_opens_once_the_setup_app_answers() {
        let t0 = Instant::now();
        let start = SetupStart {
            pid: 42,
            next: "/app/".into(),
            since: t0,
        };
        assert_eq!(setup_progress(&start, &[], t0), SetupProgress::Wait);
        let not_yet = [
            live("gui", 42, false),
            live("gui", 7, true),
            live("server", 42, true),
        ];
        assert_eq!(setup_progress(&start, &not_yet, t0), SetupProgress::Wait);
        let mut failing = live("gui", 42, true);
        failing.error = Some("connection refused".into());
        assert_eq!(setup_progress(&start, &[failing], t0), SetupProgress::Wait);
        let answers = live("gui", 42, true);
        assert_eq!(
            setup_progress(&start, &[live("gui", 7, true), answers.clone()], t0),
            SetupProgress::Answers(answers.control)
        );
        let late = t0 + SETUP_ANSWER_WAIT + Duration::from_secs(1);
        assert_eq!(setup_progress(&start, &[], late), SetupProgress::GaveUp);
    }

    /// A stand-in program at `path`: answers `--version` with `version` and otherwise
    /// writes its arguments to `<dir>/args`.
    #[cfg(unix)]
    fn stand_in(path: &Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;
        let args = path.with_file_name("args");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{version}'; exit 0; }}\necho \"$@\" > '{}.tmp' && mv '{0}.tmp' '{0}'\n",
            args.display()
        );
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn args_written(dir: &Path) -> String {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = std::fs::read_to_string(dir.join("args")) {
                return s.trim().to_string();
            }
            assert!(Instant::now() < until, "the stand-in did not run");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The first-run decision: with Bunko's window beside the program (of this
    /// release), the setup app starts without a browser and the tray opens its page
    /// (`open_signed_in`, the window first); with none, or one of another release, the
    /// command line is today's, and the setup app opens the browser itself.
    #[cfg(unix)]
    #[test]
    fn the_setup_app_starts_for_the_window_only_when_it_can_show_the_page() {
        let mine = format!("mokuro-bunko-window {}", env!("CARGO_PKG_VERSION"));
        for (helper, want_window) in [
            (None, false),
            (Some(mine.as_str()), true),
            (Some("mokuro-bunko-window 0.0.1"), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("mokuro-bunko");
            stand_in(&exe, "mokuro-bunko 0");
            if let Some(v) = helper {
                stand_in(&dir.path().join(crate::window::HELPER), v);
            }
            let window = crate::window::Window::new();
            let in_window = window_usable(&exe, &window);
            assert_eq!(in_window, want_window, "helper {helper:?}");
            spawn_setup_app(&exe, &[], "/app/", in_window, |e| {
                panic!("the stand-in failed: {e:?}")
            })
            .unwrap();
            let want = if want_window {
                "gui --no-browser --open /app/"
            } else {
                "gui --open /app/"
            };
            assert_eq!(args_written(dir.path()), want, "helper {helper:?}");
        }
    }
}
