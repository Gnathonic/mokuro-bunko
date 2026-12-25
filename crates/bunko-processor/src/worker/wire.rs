//! The frames between a server and its OCR worker: one JSON object per line,
//! adjacently tagged (`{"t": "op", "c": {...}}`), at most [`MAX_FRAME_BYTES`] each.
//!
//! | direction       | frame    | when                                                     |
//! |-----------------|----------|----------------------------------------------------------|
//! | worker → server | `hello`  | once, first, when the worker is ready                    |
//! | worker → server | `failed` | instead of `hello` when it cannot start; then it exits 1 |
//! | worker → server | `event`  | every protocol [`Event`], as is                          |
//! | server → worker | `op`     | every protocol [`Op`], as is                             |
//! | server → worker | `pause`  | right after `hello`, then on every change of the pause   |
//! | server → worker | `library`| a processor's worker, once registered: where its archives |
//! |                 |          | come from and its sidecars go                            |
//! | worker → server | `lost`   | the library refused the account for a download: the      |
//! |                 |          | worker says nothing more                                 |
//! | server → worker | `leave`  | the worker leaves silently (waiting up to `wait_ms` for  |
//! |                 |          | its sessions) and exits 0; the end of its input does too |
//!
//! "Server" is whoever started the worker: a library, or a processor (`processor
//! serve`), whose worker does its own downloads and uploads.

use bunko_control::PauseState;
use bunko_proto::{Catalog, Event, HostInfo, Op};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::config::LibrarySettings;

/// The longest frame either side reads (the remote link's `MAX_EVENT_BYTES` too).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Bumped whenever a frame is added or changes shape; a worker of another protocol is
/// refused at its `hello`, before it is told anything. 2: `library`, which holds the
/// account (a worker of 1 would log it as a line it cannot read).
pub const WORKER_PROTOCOL: u32 = 2;

/// A worker's first frame: it is up, and this is what it can run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// [`WORKER_PROTOCOL`] of the worker's build.
    pub protocol: u32,
    /// The worker's build version: a server answered by another build (its executable
    /// was replaced under it) refuses the worker.
    pub version: String,
    pub pid: u32,
    pub catalog: Catalog,
    pub host: HostInfo,
    /// What the binary reports beside the catalog (opaque here).
    #[serde(default)]
    pub report: Value,
}

/// What a processor's worker needs of its registration. It holds the account's
/// password, so it only ever travels through the worker's input: never on a command
/// line, and never into a log (its `Debug` leaves the secrets out).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryLink {
    pub library: LibrarySettings,
    /// The processor's name (a token's label).
    pub name: String,
    /// The bearer token the registration went with.
    pub token: Option<String>,
    /// The registration's upload path, with `{sid}` and `{claim}`.
    pub results: String,
}

impl std::fmt::Debug for LibraryLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryLink")
            .field("name", &self.name)
            .field("results", &self.results)
            .finish_non_exhaustive()
    }
}

/// Server to worker.
// One frame at a time is on its way through a pipe: the protocol's own `Op` and
// `Event` stay unboxed, as everywhere else they travel.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum ToWorker {
    Op(Op),
    /// The owner's pause now in force (None: not paused).
    Pause(Option<PauseState>),
    Library(Box<LibraryLink>),
    Leave {
        wait_ms: u64,
    },
}

/// Worker to server.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum FromWorker {
    Hello(Box<Hello>),
    Failed { error: String },
    Event(Event),
    Lost { reason: String },
}

/// Why a line was not a frame.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// Longer than the cap: the stream cannot be trusted past it.
    #[error("a line longer than {0} bytes")]
    TooLong(usize),
    /// A line that is not a frame (stray output, or a frame this build does not know).
    #[error("not a frame: {0}")]
    NotFrame(String),
    /// The stream ended inside a line.
    #[error("the stream ended inside a line")]
    Truncated,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The next frame (`Ok(None)` at the end of the stream). Blank lines are skipped. After
/// [`FrameError::NotFrame`] the next line can be read; after any other error, not.
pub async fn read_frame<R, T>(reader: &mut R, cap: usize) -> Result<Option<T>, FrameError>
where
    R: AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    loop {
        let Some(line) = read_line(reader, cap).await? else {
            return Ok(None);
        };
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        return serde_json::from_slice(line).map(Some).map_err(|_| {
            let text = String::from_utf8_lossy(line);
            FrameError::NotFrame(text.chars().take(300).collect())
        });
    }
}

/// One line without its `\n`, never holding more than `cap` bytes of it.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        let (part, end) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        if line.len() + part.len() > cap {
            return Err(FrameError::TooLong(cap));
        }
        line.extend_from_slice(part);
        match end {
            Some(n) => {
                reader.consume(n);
                return Ok(Some(line));
            }
            None => {
                let n = available.len();
                reader.consume(n);
            }
        }
    }
}

/// One frame as the line written for it (its `\n` included). A frame over
/// [`MAX_FRAME_BYTES`] is refused (`InvalidData`).
pub fn encode_frame<T: Serialize>(frame: &T) -> std::io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(frame).map_err(std::io::Error::other)?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "a frame of {} bytes is over the {MAX_FRAME_BYTES}-byte cap",
                line.len()
            ),
        ));
    }
    line.push(b'\n');
    Ok(line)
}

/// Write one frame and flush it. A frame over [`MAX_FRAME_BYTES`] is refused
/// (`InvalidData`) and nothing is written.
pub async fn write_frame<W, T>(writer: &mut W, frame: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let line = encode_frame(frame)?;
    writer.write_all(&line).await?;
    writer.flush().await
}
