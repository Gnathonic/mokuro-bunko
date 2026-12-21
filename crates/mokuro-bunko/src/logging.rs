//! Logging: console (INFO, DEBUG with `-v`) plus `<storage>/logs/server.log` rotated at
//! 2 MiB with 5 backups (0.5.2 `logging_setup.py`). An instance whose console is a file
//! ([`bunko_control::console`]) logs only warnings there, and the rest too for as long as
//! `server.log` cannot be written.

use std::fs::File;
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
    /// The writer of the file at `path`, and whether it could be opened. One that could
    /// not is tried again with every line.
    pub fn new(path: PathBuf) -> (Self, io::Result<()>) {
        let mut rotating = Rotating {
            path,
            file: None,
            size: 0,
        };
        let opened = rotating.open();
        let file = Self {
            inner: Arc::new(Mutex::new(rotating)),
        };
        (file, opened)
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

    fn open(&mut self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = bunko_control::console::append(&self.path)?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.size + buf.len() as u64 > MAX_BYTES && self.size > 0 {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.open()?;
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

/// `server.log`, with the console for the lines it does not take. `fallback`: where a
/// line goes that the file refused and that the console does not show by itself.
#[derive(Clone)]
struct LogFile<W> {
    file: RotatingFile,
    fallback: Option<W>,
}

/// One line on its way to [`LogFile`].
struct Line<W> {
    file: Handle,
    fallback: Option<W>,
}

impl<'a, W> MakeWriter<'a> for LogFile<W>
where
    W: MakeWriter<'a> + Clone + 'a,
{
    type Writer = Line<W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        Line {
            file: self.file.make_writer(),
            fallback: self.fallback.as_ref().map(|w| w.make_writer()),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        // A warning is on the console already.
        let fallback = self
            .fallback
            .as_ref()
            .filter(|_| *meta.level() > tracing::Level::WARN);
        Line {
            file: self.file.make_writer(),
            fallback: fallback.map(|w| w.make_writer_for(meta)),
        }
    }
}

impl<W: Write> Write for Line<W> {
    /// The whole line, to one of the two: part of it in the file is not a line there.
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        match (self.file.write_all(line), &mut self.fallback) {
            (Ok(()), _) => Ok(line.len()),
            (Err(_), Some(console)) => console.write_all(line).map(|()| line.len()),
            (Err(e), None) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let console = self.fallback.as_mut().map_or(Ok(()), Write::flush);
        self.file.flush().and(console)
    }
}

/// Console + rotating file for `serve` / `processor serve`. `console_file`: the file this
/// process's stdout and stderr go to, when it was started without a terminal by
/// something that says so ([`bunko_control::console::from_env`]); never merely "stdout is
/// no terminal", which holds under Docker and systemd too, where the console is the log.
pub fn init_server(storage: &Path, verbose: bool, console_file: Option<PathBuf>) {
    let (file, opened) = RotatingFile::new(storage.join("logs").join(SERVER_LOG_NAME));
    let asked = EnvFilter::try_from_env("MOKURO_LOG").ok();
    // A console file gets stderr: launchd keeps only that one.
    let (writer, ansi) = match &console_file {
        Some(_) => (BoxMakeWriter::new(io::stderr), false),
        None => (
            BoxMakeWriter::new(io::stdout),
            std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        ),
    };
    let quiet = console_file.is_some();
    let _ = tracing_subscriber::registry()
        .with(layers(
            file,
            writer,
            io::stderr,
            ansi,
            asked,
            verbose,
            quiet,
        ))
        .try_init();
    if let Err(e) = opened {
        tracing::warn!(
            "Could not open the log file under {}: {e} (its lines go to the console until it can be written)",
            storage.display()
        );
    }
}

/// The two logs. `asked`: `MOKURO_LOG`, which decides alone what the console shows, as
/// `verbose` does. `quiet`: else it shows warnings only, and through `fallback` what the
/// file did not take.
fn layers<S, C, F>(
    file: RotatingFile,
    console: C,
    fallback: F,
    ansi: bool,
    asked: Option<EnvFilter>,
    verbose: bool,
    quiet: bool,
) -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a> + Send + Sync,
    C: for<'a> MakeWriter<'a> + Send + Sync + 'static,
    F: for<'a> MakeWriter<'a> + Clone + Send + Sync + 'static,
{
    let file = LogFile {
        file,
        fallback: (quiet && !verbose && asked.is_none()).then_some(fallback),
    };
    let console_filter = asked.unwrap_or_else(|| EnvFilter::new(console_filter(verbose, quiet)));
    let console = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_ansi(ansi)
        .with_writer(console)
        .with_filter_reload_free(console_filter);
    let file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(file)
        .with_filter_reload_free(EnvFilter::new("info,hyper=warn,ort=warn"));
    tracing_subscriber::Layer::and_then(console, file)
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

    /// What a console was given.
    #[derive(Clone, Default)]
    struct Console(Arc<Mutex<Vec<u8>>>);

    impl Write for Console {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Log through [`layers`] into `path` and a console; how often each has each word
    /// `log` was asked to write.
    struct Logged {
        path: PathBuf,
        console: Console,
        dispatch: tracing::Dispatch,
    }

    impl Logged {
        fn new(path: &Path, asked: Option<&str>, verbose: bool, quiet: bool) -> Logged {
            let console = Console::default();
            let writer = {
                let console = console.clone();
                move || console.clone()
            };
            let layers = layers(
                RotatingFile::new(path.to_path_buf()).0,
                writer.clone(),
                writer,
                false,
                asked.map(EnvFilter::new),
                verbose,
                quiet,
            );
            Logged {
                path: path.to_path_buf(),
                console,
                dispatch: tracing_subscriber::registry().with(layers).into(),
            }
        }

        fn info(&self, word: &str) -> (usize, usize) {
            tracing::dispatcher::with_default(&self.dispatch, || tracing::info!("{word}"));
            self.count(word)
        }

        fn warn(&self, word: &str) -> (usize, usize) {
            tracing::dispatcher::with_default(&self.dispatch, || tracing::warn!("{word}"));
            self.count(word)
        }

        /// In the log's files, and on the console.
        fn count(&self, word: &str) -> (usize, usize) {
            let files = std::iter::once(self.path.clone())
                .chain((1..=BACKUPS).map(|i| backup(&self.path, i)))
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .map(|text| text.matches(word).count())
                .sum();
            let console = self.console.0.lock().unwrap();
            let console = String::from_utf8_lossy(&console).matches(word).count();
            (files, console)
        }
    }

    const FILE_ONLY: (usize, usize) = (1, 0);
    const CONSOLE_ONLY: (usize, usize) = (0, 1);
    const BOTH: (usize, usize) = (1, 1);

    /// A console file gets warnings only, but every line for as long as the log cannot
    /// be written: when it could never be opened, and when it fails after a rotation.
    #[test]
    fn what_the_log_does_not_take_goes_to_the_console_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/server.log");
        std::fs::create_dir_all(&path).unwrap();
        let log = Logged::new(&path, None, false, true);
        assert_eq!(log.info("never-opened"), CONSOLE_ONLY);
        assert_eq!(log.warn("warned-meanwhile"), CONSOLE_ONLY);
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(log.info("opened-now"), FILE_ONLY);
        assert_eq!(log.warn("on-both"), BOTH);
    }

    /// The same when the log was written to and then fails, at the rotation: its folder
    /// is gone, and something else is in its place (Unix: on Windows an open file's
    /// folder cannot be moved).
    #[cfg(unix)]
    #[test]
    fn a_log_that_fails_at_its_rotation_loses_no_line() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let log = Logged::new(&logs.join("server.log"), None, false, true);
        let filler = "x".repeat(100_000);
        for _ in 0..20 {
            log.info(&filler);
        }
        assert!(!logs.join("server.log.1").exists());
        assert_eq!(log.console.0.lock().unwrap().len(), 0);
        let aside = dir.path().join("aside");
        std::fs::rename(&logs, &aside).unwrap();
        std::fs::write(&logs, b"").unwrap();
        // This one is due in a new file.
        assert_eq!(log.info(&format!("first-lost {filler}")), CONSOLE_ONLY);
        assert_eq!(log.info("second-lost"), CONSOLE_ONLY);
        assert_eq!(log.warn("a-warning"), CONSOLE_ONLY);
        std::fs::remove_file(&logs).unwrap();
        std::fs::rename(&aside, &logs).unwrap();
        assert_eq!(log.info("written-again"), FILE_ONLY);
        assert_eq!(log.warn("another-warning"), BOTH);
    }

    /// Asked for by name, the console shows what was asked for and nothing twice; and a
    /// console somebody watches shows its lines whatever becomes of the log.
    #[test]
    fn a_console_that_was_asked_for_or_is_watched_gets_no_line_twice() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("server.log");
        let bad = dir.path().join("a-folder.log");
        std::fs::create_dir(&bad).unwrap();
        for (path, written) in [(&good, 1), (&bad, 0)] {
            let mut n = 0;
            let mut info = |asked, verbose, quiet| {
                n += 1;
                Logged::new(path, asked, verbose, quiet).info(&format!("line-{n}-"))
            };
            assert_eq!(info(None, false, false), (written, 1), "watched");
            assert_eq!(info(None, true, true), (written, 1), "verbose");
            assert_eq!(info(Some("info"), false, true), (written, 1));
            assert_eq!(info(Some("error"), false, true), (written, 0));
        }
    }

    #[test]
    fn rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.log");
        let (rf, opened) = RotatingFile::new(path.clone());
        opened.unwrap();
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
