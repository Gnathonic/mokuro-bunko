//! The machine the server runs on, as the admin panel's "This server" tab and the
//! first-run setup see it: the hardware, the OCR backend pack (preference, install,
//! removal), the engines and models, the doctor and the server log.
//!
//! The binary implements [`Machine`] (it owns the hardware detection, `install-ocr`,
//! `models` and `doctor`); [`crate::app::ServeOptions::machine`] hands it in. Without one
//! (tests, embedders) the tab answers 404 and the setup has no OCR step.
//!
//! Every method may block (files, child processes): callers run them off the async
//! workers.

use crate::ocr::OcrControl;
use bunko_core::Config;
use serde_json::Value;
use std::sync::Arc;

/// What the server hands the machine once its services exist.
#[derive(Clone)]
pub struct MachineHooks {
    /// Restart the server gracefully (re-exec after shutdown).
    pub restart: Arc<dyn Fn() + Send + Sync>,
    /// Stop the server gracefully, for good (no re-exec): the setup made this machine
    /// a processor instead.
    pub stop: Arc<dyn Fn() + Send + Sync>,
    /// This server's OCR (restart its local processor, apply settings).
    pub ocr: OcrControl,
}

/// The login item, as [`Machine::autostart`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Autostart {
    /// A login item exists.
    pub on: bool,
    /// It starts this program (false: another copy of Bunko, `other` names it when
    /// known).
    pub ours: bool,
}

/// What the setup's processor step answers on a build that runs no processor.
pub const NO_PROCESSOR: &str = "This build cannot read OCR for another library (lite build)";

/// The machine-side half of the admin panel and the setup (see the module docs).
pub trait Machine: Send + Sync {
    /// Called once, when the router is assembled.
    fn attach(&self, _hooks: MachineHooks) {}

    /// `GET /_admin/api/machine`: hardware, OCR backend, engines and models.
    fn overview(&self) -> Value;

    /// The setup's OCR step: the hardware, whether OCR starts on (a usable GPU), the
    /// backend choices, and what the environment pins. `null` when this build runs no
    /// OCR of its own.
    fn setup_options(&self) -> Value;

    /// Why `ocr.backend` cannot be changed here (the environment sets it), or None.
    fn backend_locked(&self) -> Option<String>;

    /// `ocr.backend` or `ocr.local_processing` changed and is saved (`config` is the
    /// saved config): install what is needed and make this server's OCR use it.
    /// `from_setup`: the first-run setup's choice (automatic installs decide whether
    /// the install starts by itself). Returns `{installing, restarting, message}`.
    fn ocr_changed(&self, config: &Config, backend_changed: bool, from_setup: bool) -> Value;

    /// Install (or retry) the OCR backend now; `reinstall`: even if it is in place.
    fn install(&self, reinstall: bool) -> Result<Value, String>;

    /// The setup's OCR step for the backend preference `backend` (`auto`, `cpu`,
    /// `cuda`, `rocm`, `vulkan`): what this computer reads with, in plain words
    /// (`uses`), the backend pack that needs (`pack`: its label, its size and whether
    /// that is an estimate, whether it is in place, where it comes from), the memory
    /// here, the models already on disk, the licence classes this build runs, and
    /// whether automatic installs are on. `null`: this build runs no OCR of its own.
    fn setup_ocr(&self, _backend: &str) -> Value {
        Value::Null
    }

    /// The setup chose OCR here and saved it (`config`, its layers included): this
    /// server's OCR takes the settings, and the install of what they need starts now,
    /// as asked for (whatever the automatic-install setting says). Returns
    /// `{installing, message}`.
    fn setup_install(&self, _config: &Config) -> Result<Value, String> {
        Err("This build installs no OCR backend (lite build)".into())
    }

    /// Where this machine's OCR install stands, for a page that follows it:
    /// `{install, running, ready, local, auto_install, now}` (`install`: the background
    /// install's state with its parts, null before one ran; `ready`: OCR here has all it
    /// needs; `now`: Unix seconds, for the parts' elapsed time).
    fn install_status(&self) -> Value {
        Value::Null
    }

    /// Setup completed: what it asked for of the OCR install stops being the setup's
    /// (see the binary's machine).
    fn setup_done(&self) {}

    /// Recent hardware utilization, when the build can sample it.
    fn utilization(&self) -> Value {
        Value::Object(Default::default())
    }

    /// Reveal only the configured library on the desktop.
    fn open_library(&self) -> Result<(), String> {
        Err("This build has no desktop integration".into())
    }

    /// "Start Bunko when I sign in": the desktop tray's own login item (the entry its
    /// menu's "Start at login" makes and reads). `set`: turn it on (for this program)
    /// or off first. `Ok(None)`: this build has no tray, so there is nothing to start
    /// at login.
    fn autostart(&self, _set: Option<bool>) -> Result<Option<Autostart>, String> {
        Ok(None)
    }

    /// Why the installed packs cannot be removed now (an install runs), or None. Asked
    /// before anything changes: removing them turns OCR on this machine off first.
    fn remove_refused(&self) -> Option<String> {
        None
    }

    /// Remove the installed backend packs of this server's storage. Called once OCR on
    /// this machine is off and its processor has stopped; an `Err` when its OCR is still
    /// stopping. Returns `{removed, failed, freed, message}`.
    fn remove(&self) -> Result<Value, String>;

    /// Start a job (`doctor`, `models-download`, `models-verify`); its summary.
    fn start_job(&self, kind: &str, engine: Option<&str>) -> Result<Value, String>;

    /// A job's summary and its output lines from line `from` on.
    fn job(&self, id: u64, from: u64) -> Option<Value>;

    /// The last `lines` lines of the server log.
    fn logs(&self, lines: usize) -> Value;

    /// The setup's "this computer reads OCR for another Bunko": check the processor
    /// account in `form` (`url`, `username`, `password`, `tls_verify`) against that
    /// library; registers nothing. The library's answer, or why not.
    fn processor_test(&self, _form: &Value) -> Result<Value, String> {
        Err(NO_PROCESSOR.into())
    }

    /// Pair a processor alongside a configured library. Never retire the server.
    fn add_processor(&self, _form: &Value) -> Result<Value, String> {
        Err(NO_PROCESSOR.into())
    }

    /// The same step's finish: check the account again, write this machine's
    /// `processor.yaml`, start the processor, and retire this setup-only server (its
    /// config file moves aside; it stops once this answer went out). Nothing is
    /// written when the library refuses.
    fn processor_setup(&self, _form: &Value) -> Result<Value, String> {
        Err(NO_PROCESSOR.into())
    }
}
