//! What a killed server leaves in `<storage>/.processing`: the folder of each session it
//! had (`<sid>/<claim>/`, results on their way into the library) and a benchmark's
//! sample and folder. A session does not outlive its server (a new one hands out new ids, and the
//! volumes are read again), so nothing ever opens them.
//!
//! What stands there as a server starts, before it opened a session of its own, is looked
//! at again after [`super::Waits::leftovers`]. By then the worker process of a killed
//! server has ended (it follows the server within seconds). A folder goes only when
//!
//! - its name is a session's or a benchmark's id, and not one of this scheduler's sessions or claims;
//! - nothing in it changed in between: whatever still writes into it keeps it, until a
//!   later start;
//! - no other live instance has this storage.
//!
//! Everything else in `.processing` (`archives`, `work`, `serve.lock`) belongs to a
//! processor on the same storage and is not looked at.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One thing found, and what it held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Leftover {
    path: PathBuf,
    /// The session id (`None`: a benchmark's sample or folder).
    pub sid: Option<String>,
    dir: bool,
    seen: Seen,
}

/// How many entries, their bytes, and the newest change of any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    entries: u64,
    bytes: u64,
    newest: Option<SystemTime>,
}

/// A session's id: 12 lowercase hex digits (`token_hex(6)`).
fn is_sid(name: &str) -> bool {
    name.len() == 12
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A benchmark's sample: `bench-<id>.cbz`.
fn is_sample(name: &str) -> bool {
    name.strip_prefix("bench-")
        .and_then(|n| n.strip_suffix(".cbz"))
        .is_some_and(is_sid)
}

/// A benchmark's folder: `bench-<id>`.
fn is_bench_dir(name: &str) -> bool {
    name.strip_prefix("bench-").is_some_and(is_sid)
}

// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
fn look(path: &Path, seen: &mut Seen) -> std::io::Result<()> {
    // Not through a link: what it points at is not ours.
    let m = std::fs::symlink_metadata(path)?;
    seen.entries += 1;
    seen.newest = seen.newest.max(m.modified().ok());
    if m.is_dir() {
        for e in std::fs::read_dir(path)? {
            look(&e?.path(), seen)?;
        }
    } else {
        seen.bytes += m.len();
    }
    Ok(())
}

fn seen(path: &Path) -> Option<Seen> {
    let mut s = Seen {
        entries: 0,
        bytes: 0,
        newest: None,
    };
    look(path, &mut s).ok().map(|()| s)
}

/// The session folders and samples under `processing` now.
// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
pub(super) fn find(processing: &Path) -> Vec<Leftover> {
    std::fs::read_dir(processing)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let dir = e.file_type().ok()?.is_dir();
            let session = dir && is_sid(&name);
            if !(session || dir && is_bench_dir(&name) || !dir && is_sample(&name)) {
                return None;
            }
            Some(Leftover {
                seen: seen(&e.path())?,
                path: e.path(),
                sid: session.then_some(name),
                dir,
            })
        })
        .collect()
}

/// Remove those of `found` nothing changed since. Returns how many went.
// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
pub(super) fn remove(found: &[Leftover]) -> usize {
    found
        .iter()
        .filter(|l| {
            if seen(&l.path) != Some(l.seen) {
                return false;
            }
            let gone = if l.dir {
                std::fs::remove_dir_all(&l.path)
            } else {
                std::fs::remove_file(&l.path)
            };
            if let Err(e) = &gone {
                tracing::debug!("{}: a leftover was not removed: {e}", l.path.display());
            }
            gone.is_ok()
        })
        .count()
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // unmounted: this module's scratch folders
mod tests {
    use super::*;

    #[test]
    fn only_untouched_session_folders_and_samples_go() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        let put = |p: &str, b: &[u8]| {
            std::fs::create_dir_all(at(p).parent().unwrap()).unwrap();
            std::fs::write(at(p), b).unwrap();
        };
        put("0123456789ab/c1/result.mokuro", b"left");
        put("abcdefabcdef/c1/result.mokuro.part", b"wri");
        std::fs::create_dir_all(at("ffffffffffff")).unwrap();
        put("bench-0123456789ab.cbz", b"zip");
        put("bench-abcdef012345/result.mokuro", b"left");
        // A processor's own, and what is no session's.
        put("archives/a.cbz", b"zip");
        put("work/0123456789ab/x", b"x");
        put("serve.lock", b"");
        put("s-1/c1/result.mokuro", b"x");
        put("0123456789AB/x", b"x");
        put("0123456789abc/x", b"x");
        put("bench-mine.cbz", b"x");
        put("bench-mine/x", b"x");
        let found = find(tmp.path());
        assert_eq!(found.len(), 5, "{found:?}");
        // One is still written to.
        put("abcdefabcdef/c1/result.mokuro.part", b"written");
        assert_eq!(remove(&found), 4);
        let mut left: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = vec![
            "0123456789AB",
            "0123456789abc",
            "abcdefabcdef",
            "archives",
            "bench-mine",
            "bench-mine.cbz",
            "s-1",
            "serve.lock",
            "work",
        ];
        want.sort();
        assert_eq!(left, want);
    }
}
