//! Logging: console (INFO, DEBUG with `-v`) plus `<storage>/logs/server.log` rotated at
//! 2 MiB with 5 backups (0.5.2 `logging_setup.py`). An instance whose console is a file
//! ([`bunko_control::console`]) logs only warnings there and keeps that file short.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub const SERVER_LOG_NAME: &str = "server.log";
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const BACKUPS: usize = 5;
/// How often a console file's length is looked at.
const CONSOLE_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// A size-rotating file writer (`server.log`, `server.log.1` … `.5`).
#[derive(Clone)]
pub struct RotatingFile {
    inner: Arc<Mutex<Rotating>>,
}

struct Rotating {
    path: PathBuf,
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    /// Fails when the file cannot be written: the console is then the only log.
    pub fn new(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = append(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(Mutex::new(Rotating {
                path,
                file: Some(file),
                size,
            })),
        })
    }
}

impl Rotating {
    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        for i in (1..BACKUPS).rev() {
            let from = backup(&self.path, i);
            if from.exists() {
                let _ = std::fs::rename(&from, backup(&self.path, i + 1));
            }
        }
        let _ = std::fs::rename(&self.path, backup(&self.path, 1));
        self.size = 0;
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.size + buf.len() as u64 > MAX_BYTES && self.size > 0 {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.file = Some(append(&self.path)?);
        }
        let n = self
            .file
            .as_mut()
            .map(|f| f.write(buf))
            .transpose()?
            .unwrap_or(0);
        self.size += n as u64;
        Ok(n)
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn backup(path: &Path, i: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{i}"));
    PathBuf::from(s)
}

pub struct Handle(Arc<Mutex<Rotating>>);

impl Write for Handle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log lock poisoned"))?
            .write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut g) = self.0.lock()
            && let Some(f) = g.file.as_mut()
        {
            f.flush()?;
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RotatingFile {
    type Writer = Handle;
    fn make_writer(&'a self) -> Handle {
        Handle(self.inner.clone())
    }
}

/// Console-only logging for CLI commands.
pub fn init_console(verbose: bool) {
    let filter = EnvFilter::try_from_env("MOKURO_LOG")
        .unwrap_or_else(|_| EnvFilter::new(if verbose { "debug" } else { "info" }));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// The OCR worker's log: plain lines on stderr (`LEVEL target: message`, no colours, no
/// time), which its server reads and logs as its own ([`crate::local_ocr`]).
#[cfg(feature = "ocr")]
pub fn init_worker(verbose: bool) {
    let filter = EnvFilter::try_from_env("MOKURO_LOG")
        .unwrap_or_else(|_| EnvFilter::new(if verbose { "debug" } else { "info,ort=warn" }));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(true)
        .try_init();
}

/// The console's filter when `MOKURO_LOG` names none. `duplicate`: the console is a file
/// nobody watches, and `server.log` has every line already.
fn console_filter(verbose: bool, duplicate: bool) -> &'static str {
    match (verbose, duplicate) {
        (true, _) => "debug,hyper=warn,h2=warn,ort=warn",
        (false, false) => "info,hyper=warn,h2=warn,ort=warn",
        (false, true) => "warn",
    }
}

/// Keep the console file at `path` short for as long as this process lives.
pub(crate) fn keep_short(path: PathBuf, max: u64, every: std::time::Duration) {
    let run = move || {
        let mut said = false;
        loop {
            match bunko_control::console::shorten(&path, max) {
                Err(e) if !said => {
                    said = true;
                    tracing::warn!("Could not shorten {}: {e}", path.display());
                }
                _ => {}
            }
            std::thread::sleep(every);
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("console-log".into())
        .spawn(run)
    {
        tracing::warn!("Could not start the thread that keeps the console log short: {e}");
    }
}

/// Console + rotating file for `serve` / `processor serve`. `console_file`: the file this
/// process's stdout and stderr go to, when it was started without a terminal by
/// something that says so ([`bunko_control::console::from_env`]); never merely "stdout is
/// no terminal", which holds under Docker and systemd too, where the console is the log.
pub fn init_server(storage: &Path, verbose: bool, console_file: Option<PathBuf>) {
    let file = RotatingFile::new(storage.join("logs").join(SERVER_LOG_NAME));
    let console_filter = EnvFilter::try_from_env("MOKURO_LOG").unwrap_or_else(|_| {
        EnvFilter::new(console_filter(
            verbose,
            console_file.is_some() && file.is_ok(),
        ))
    });
    // A console file gets stderr: launchd keeps only that one.
    let (writer, ansi) = match &console_file {
        Some(_) => (BoxMakeWriter::new(io::stderr), false),
        None => (
            BoxMakeWriter::new(io::stdout),
            std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        ),
    };
    let console = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_ansi(ansi)
        .with_writer(writer)
        .with_filter_reload_free(console_filter);
    match file {
        Ok(file) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(file)
                .with_filter_reload_free(EnvFilter::new("info,hyper=warn,ort=warn"));
            let _ = tracing_subscriber::registry()
                .with(console)
                .with(file_layer)
                .try_init();
        }
        Err(e) => {
            let _ = tracing_subscriber::registry().with(console).try_init();
            tracing::warn!(
                "Could not create log file under {}: {e} (console logging only)",
                storage.display()
            );
        }
    }
    if let Some(path) = console_file {
        keep_short(path, bunko_control::console::MAX_BYTES, CONSOLE_CHECK);
    }
}

trait FilterExt<S>: Sized {
    fn with_filter_reload_free(
        self,
        f: EnvFilter,
    ) -> tracing_subscriber::filter::Filtered<Self, EnvFilter, S>;
}

impl<S, L> FilterExt<S> for L
where
    L: tracing_subscriber::Layer<S>,
    S: tracing::Subscriber,
{
    fn with_filter_reload_free(
        self,
        f: EnvFilter,
    ) -> tracing_subscriber::filter::Filtered<Self, EnvFilter, S> {
        tracing_subscriber::Layer::with_filter(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_duplicate_console_is_quiet() {
        assert!(console_filter(false, false).starts_with("info,"));
        assert_eq!(console_filter(false, true), "warn");
        // Asked for by hand: given, the file is kept short all the same.
        assert!(console_filter(true, true).starts_with("debug,"));
    }

    #[test]
    fn a_log_that_cannot_be_written_is_no_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.log");
        std::fs::create_dir(&path).unwrap();
        assert!(RotatingFile::new(path).is_err());
    }

    #[test]
    fn rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.log");
        let rf = RotatingFile::new(path.clone()).unwrap();
        let mut w = rf.make_writer();
        let chunk = vec![b'x'; 512 * 1024];
        for _ in 0..12 {
            w.write_all(&chunk).unwrap();
        }
        assert!(backup(&path, 1).exists());
        assert!(backup(&path, 2).exists());
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_BYTES);
        assert!(!backup(&path, 6).exists());
    }
}
