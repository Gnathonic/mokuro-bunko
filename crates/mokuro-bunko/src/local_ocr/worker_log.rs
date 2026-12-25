//! The OCR worker's log, read from its standard error and logged by the server as if
//! its own: each `LEVEL target: message` line ([`crate::logging::init_worker`]) keeps
//! its level and target (through the `log` facade, which the server's tracing
//! subscriber takes in), so the server's log and its filters read as when the OCR ran
//! in the server. Anything else (a panic, a native library's own print) is a warning.

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader};

/// The longest line passed on (longer ones are cut).
pub const MAX_LINE: usize = 64 * 1024;

/// The last warning or error the worker logged, or the last line it wrote that is not
/// a log line (a panic's message, a native library's): what a start failure says when
/// the worker said nothing itself. Its routine lines (the startup line above all) never
/// are, and nor is the note that ends a Rust panic.
pub type LastWords = Arc<Mutex<Option<String>>>;

/// Read `stderr` to its end, logging each line and keeping the last words.
pub async fn pump<R: AsyncRead + Unpin>(stderr: R, last: LastWords) {
    let mut reader = BufReader::new(stderr);
    loop {
        let line = match read_line(&mut reader, MAX_LINE).await {
            Ok(Some(line)) => line,
            Ok(None) => return,
            Err(e) => {
                tracing::debug!("the OCR worker's log could not be read: {e}");
                return;
            }
        };
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if text.trim().is_empty() {
            continue;
        }
        if let Some(said) = relay(text) {
            *last.lock() = Some(said.to_string());
        }
    }
}

/// Log one line of the worker's; answers its message if it may say why the worker
/// ended (see [`LastWords`]).
fn relay(line: &str) -> Option<&str> {
    match parse(line) {
        Some(Line {
            level,
            target,
            message,
        }) => {
            log::logger().log(
                &log::Record::builder()
                    .level(level)
                    .target(target)
                    .args(format_args!("{message}"))
                    .build(),
            );
            (level <= log::Level::Warn).then_some(message)
        }
        None => {
            tracing::warn!("OCR worker: {line}");
            (!line.starts_with("note: run with `RUST_BACKTRACE")).then_some(line)
        }
    }
}

#[derive(Debug, PartialEq)]
struct Line<'a> {
    level: log::Level,
    target: &'a str,
    message: &'a str,
}

/// ` INFO bunko_processor::session: session s1: opening …` (tracing's format with no
/// time and no colours); a line in a span (`INFO run{id=1}: target: …`) keeps the span
/// in its message.
fn parse(line: &str) -> Option<Line<'_>> {
    let rest = line.trim_start();
    let (level, rest) = rest.split_once(' ')?;
    let level = match level {
        "ERROR" => log::Level::Error,
        "WARN" => log::Level::Warn,
        "INFO" => log::Level::Info,
        "DEBUG" => log::Level::Debug,
        "TRACE" => log::Level::Trace,
        _ => return None,
    };
    let rest = rest.trim_start();
    match rest.split_once(": ") {
        Some((target, message)) if is_target(target) => Some(Line {
            level,
            target,
            message,
        }),
        _ => Some(Line {
            level,
            target: "ocr_worker",
            message: rest,
        }),
    }
}

/// A module path (`bunko_processor::session`).
fn is_target(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '-')
}

/// One line without its `\n`, at most `cap` bytes of it (the rest is skipped).
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(any.then_some(line));
        }
        any = true;
        let (part, end) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        let room = cap.saturating_sub(line.len());
        line.extend_from_slice(&part[..part.len().min(room)]);
        let used = end.unwrap_or(available.len());
        reader.consume(used);
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_workers_lines() {
        assert_eq!(
            parse(" INFO bunko_processor::session: session s1: opening hayai (cpu)"),
            Some(Line {
                level: log::Level::Info,
                target: "bunko_processor::session",
                message: "session s1: opening hayai (cpu)",
            })
        );
        assert_eq!(
            parse("ERROR mokuro_bunko::cmd::ocr_worker: could not: load"),
            Some(Line {
                level: log::Level::Error,
                target: "mokuro_bunko::cmd::ocr_worker",
                message: "could not: load",
            })
        );
        // A span before the target: kept in the message.
        assert_eq!(
            parse(" WARN run{id=1}: bunko_engines: slow"),
            Some(Line {
                level: log::Level::Warn,
                target: "ocr_worker",
                message: "run{id=1}: bunko_engines: slow",
            })
        );
        assert_eq!(parse("thread 'main' panicked at src/main.rs:1:1:"), None);
        assert_eq!(parse("plain native output"), None);
    }

    #[tokio::test]
    async fn long_lines_are_cut_and_the_last_line_is_kept() {
        let mut text = vec![b'x'; 100];
        text.extend_from_slice(b"\nsecond\nthird without end");
        let mut reader = BufReader::with_capacity(8, &text[..]);
        assert_eq!(
            read_line(&mut reader, 10).await.unwrap(),
            Some(b"xxxxxxxxxx".to_vec())
        );
        assert_eq!(
            read_line(&mut reader, 10).await.unwrap(),
            Some(b"second".to_vec())
        );
        assert_eq!(
            read_line(&mut reader, 100).await.unwrap(),
            Some(b"third without end".to_vec())
        );
        assert_eq!(read_line(&mut reader, 100).await.unwrap(), None);

        let last = LastWords::default();
        pump(&b" INFO a::b: one\nnot a log line\n"[..], last.clone()).await;
        assert_eq!(last.lock().as_deref(), Some("not a log line"));
    }

    /// What a start failure says is the worker's last warning, error or unparsed line:
    /// never its routine startup line, nor the note a Rust panic ends with.
    #[tokio::test]
    async fn the_last_words_are_a_warning_an_error_or_a_stray_line() {
        let said = |text: &'static str| async move {
            let last = LastWords::default();
            pump(text.as_bytes(), last.clone()).await;
            last.lock().clone()
        };
        assert_eq!(
            said(" WARN bunko_engines: the GPU runtime is too old\n INFO mokuro_bunko::cmd::ocr_worker: OCR worker 0.8.0 (pid 7) for /srv/storage/.processing\n").await.as_deref(),
            Some("the GPU runtime is too old")
        );
        assert_eq!(
            said(" INFO mokuro_bunko::cmd::ocr_worker: OCR worker 0.8.0 (pid 7) for /srv/storage/.processing\n").await,
            None
        );
        assert_eq!(
            said("thread 'main' panicked at src/a.rs:1:1:\nthe pack is broken\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n").await.as_deref(),
            Some("the pack is broken")
        );
        assert_eq!(
            said("ERROR a::b: could not load\n DEBUG a::b: detail\n")
                .await
                .as_deref(),
            Some("could not load")
        );
    }
}
