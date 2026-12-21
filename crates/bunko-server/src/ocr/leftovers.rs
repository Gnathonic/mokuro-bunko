//! What a killed server leaves in `<storage>/.processing`: the folder of each session it
//! had (`<sid>/<claim>/`, results on their way into the library) and a benchmark's
//! sample and folder. A session does not outlive its server (a new one hands out new ids, and the
//! volumes are read again), so nothing ever opens them.
//!
//! What stands there as a server starts, before it opened a session of its own, is looked
//! at again after [`super::Waits::leftovers`]. By then the worker process of a killed
//! server has ended (it follows the server within seconds). A folder goes only when
//!
//! - its name is exactly a session's or a benchmark's id, a session's holds nothing but
//!   claims' folders, and there is no link in it or on the way from `.processing`;
//! - it is not one of this scheduler's sessions or claims;
//! - nothing in it changed in between (whatever still writes into it keeps it, until a
//!   later start) or for [`super::Waits::leftovers_age`]: a younger one waits for that;
//! - no other live instance has this storage.
//!
//! Being wrong would cost a volume read twice: a result is only on its way here, and is
//! in the library once it was taken.
//!
//! Everything else in `.processing` (`archives`, `work`, `serve.lock`) belongs to a
//! processor on the same storage and is not looked at.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
    let m = std::fs::symlink_metadata(path)?;
    if m.is_symlink() {
        return Err(std::io::Error::other("a link: no server made this"));
    }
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

/// A claim's folder in a session's: `v<n>` (`claim_seq`).
fn is_claim(name: &str) -> bool {
    name.strip_prefix('v')
        .is_some_and(|n| n.parse::<u64>().is_ok_and(|v| v.to_string() == n))
}

/// The session's folder holds claims' folders and nothing else.
// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
fn only_claims(session: &Path) -> bool {
    std::fs::read_dir(session).is_ok_and(|mut d| {
        d.all(|e| {
            e.is_ok_and(|e| {
                e.file_type().is_ok_and(|t| t.is_dir())
                    && e.file_name().to_str().is_some_and(is_claim)
            })
        })
    })
}

/// The session folders and samples under `processing` now, by name.
// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
pub(super) fn find(processing: &Path) -> Vec<Leftover> {
    if !std::fs::symlink_metadata(processing).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let mut found: Vec<Leftover> = std::fs::read_dir(processing)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let kind = e.file_type().ok()?;
            let dir = kind.is_dir();
            let session = dir && is_sid(&name) && only_claims(&e.path());
            if !(session || dir && is_bench_dir(&name) || kind.is_file() && is_sample(&name)) {
                return None;
            }
            Some(Leftover {
                seen: seen(&e.path())?,
                path: e.path(),
                sid: session.then_some(name),
                dir,
            })
        })
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

/// Remove those of `found` nothing changed since, nor for `age`. Returns how many went,
/// and those that are only too young yet.
// unmounted: the `.processing` spool, beside the library.
#[allow(clippy::disallowed_methods)]
pub(super) fn remove(found: Vec<Leftover>, age: Duration) -> (usize, Vec<Leftover>) {
    let (mut gone, mut young) = (0, Vec::new());
    for l in found {
        if seen(&l.path) != Some(l.seen) {
            continue;
        }
        let old = |t: SystemTime| t.elapsed().is_ok_and(|e| e >= age);
        if !l.seen.newest.is_some_and(old) {
            young.push(l);
            continue;
        }
        let r = if l.dir {
            std::fs::remove_dir_all(&l.path)
        } else {
            std::fs::remove_file(&l.path)
        };
        match r {
            Ok(()) => gone += 1,
            Err(e) => tracing::debug!("{}: a leftover was not removed: {e}", l.path.display()),
        }
    }
    (gone, young)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // unmounted: this module's scratch folders
mod tests {
    use super::*;

    #[test]
    fn only_untouched_session_folders_and_samples_go() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".processing");
        let at = |p: &str| root.join(p);
        let put = |p: &str| {
            std::fs::create_dir_all(at(p).parent().unwrap()).unwrap();
            std::fs::write(at(p), p).unwrap();
        };
        let gone = [
            "0123456789ab/v1/result.mokuro",
            "bench-0123456789ab.cbz",
            "bench-abcdef012345/result.mokuro",
        ];
        // A processor's own, and what no server names so or fills so.
        let kept = [
            "archives/a.cbz",
            "work/0123456789ab/v1/x",
            "serve.lock",
            "s-1/v1/result.mokuro",
            "0123456789AB/v1/x",
            "0123456789abc/v1/x",
            "aaaaaaaaaaaa/v1/result.mokuro",
            "aaaaaaaaaaaa/notes.txt",
            "bbbbbbbbbbbb/mine/x",
            "cccccccccccc/v01/x",
            "dddddddddddd",
            "bench-mine.cbz",
            "bench-mine/x",
            "bench-0123456789ab.zip",
        ];
        gone.iter().chain(&kept).for_each(|p| put(p));
        std::fs::create_dir_all(at("ffffffffffff")).unwrap();
        std::fs::create_dir_all(at("bench-ffffffffffff.cbz")).unwrap();
        // One is still written to.
        put("abcdefabcdef/v1/result.mokuro.part");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(at("aaaaaaaaaaaa"), at("eeeeeeeeeeee")).unwrap();
            symlink(at("archives/a.cbz"), at("bench-eeeeeeeeeeee.cbz")).unwrap();
            std::fs::create_dir_all(at("eeeeeeeeeeef/v1")).unwrap();
            symlink(at("archives"), at("eeeeeeeeeeef/v1/a")).unwrap();
        }
        let found = find(&root);
        assert_eq!(found.len(), 5, "{found:?}");
        let (n, young) = remove(found, Duration::from_secs(3600));
        assert_eq!((n, young.len()), (0, 5), "too young, all of them");
        std::fs::write(at("abcdefabcdef/v1/result.mokuro.part"), b"more").unwrap();
        let (n, young) = remove(young, Duration::ZERO);
        assert_eq!((n, young.len()), (4, 0));
        assert!(at("abcdefabcdef/v1/result.mokuro.part").exists());
        assert!(!at("ffffffffffff").exists());
        assert!(at("bench-ffffffffffff.cbz").is_dir());
        for p in gone {
            assert!(!root.join(p.split('/').next().unwrap()).exists(), "{p}");
        }
        for p in kept {
            assert_eq!(std::fs::read(at(p)).unwrap(), p.as_bytes(), "{p}");
        }
        #[cfg(unix)]
        {
            assert!(at("eeeeeeeeeeee").is_symlink() && at("bench-eeeeeeeeeeee.cbz").is_symlink());
            assert!(at("eeeeeeeeeeef/v1/a").is_symlink());
            // The folder itself reached through a link: somebody else's place.
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            put("0123456789ab/v1/result.mokuro");
            assert!(find(&link).is_empty());
        }
    }
}
