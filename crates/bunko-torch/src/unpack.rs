//! `.pt2` zips are unpacked by us, once, into a cache directory and loaded in place.
//!
//! libtorch's own loader extracts a zip into the system temp directory on every load
//! (a RAM disk on some hosts; several hundred MB per package set) and leaves it behind
//! when the load fails or the process dies. Unpacking here puts the files where the
//! caller says (under `<storage>`), reuses them across loads, and removes partial or
//! failed unpacks. A zip has one directory, named by where it lies: a replaced zip is
//! unpacked in place of the one before. (Zips of different packages share their names,
//! `vision.pt2` and so on, so a name alone never says that a directory is old.)

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::TorchError;

/// FNV-1a over the bytes: a stable, dependency-free cache key.
fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in *p {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Where a zip unpacks to in the cache, and what tells one zip there from the next.
struct Place {
    /// `<cache>/<name>-<hash of path>`.
    dir: PathBuf,
    /// `<cache>/<name>-<hash of path, size, mtime>`: the only name before 0.8.0-beta.4,
    /// and the one used while `dir` holds a former zip's files that are in use (Windows).
    own: PathBuf,
    /// The text of a finished unpack's [`COMPLETE`]: size, mtime and path of the zip.
    stamp: String,
}

fn place(zip: &Path, cache: &Path) -> Result<Place, TorchError> {
    let meta =
        std::fs::metadata(zip).map_err(|e| TorchError::Load(format!("{}: {e}", zip.display())))?;
    let canon = std::fs::canonicalize(zip).unwrap_or_else(|_| zip.to_path_buf());
    let path = canon.to_string_lossy();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let name = zip
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "graph".into());
    let named = |key: u64| cache.join(format!("{name}-{key:016x}"));
    Ok(Place {
        dir: named(fnv1a(&[path.as_bytes()])),
        own: named(fnv1a(&[
            path.as_bytes(),
            &meta.len().to_le_bytes(),
            &mtime.to_le_bytes(),
        ])),
        stamp: format!("{} {mtime}\n{path}\n", meta.len()),
    })
}

/// Hold `<cache>.lock` (waiting for another process that unpacks).
fn lock(cache: &Path) -> Option<std::fs::File> {
    let mut path = cache.as_os_str().to_owned();
    path.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        // Windows locks no file that is open for appending alone.
        .read(true)
        .open(path)
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

/// Move `from` (a finished unpack) to `dir`, in place of what a former zip left there.
/// False: that is in use (Windows), and everything is as it was.
fn put_in_place(from: &Path, dir: &Path, aside: &Path) -> bool {
    if dir.exists() && std::fs::rename(dir, aside).is_err() {
        return false;
    }
    let placed = std::fs::rename(from, dir).is_ok();
    if !placed {
        let _ = std::fs::rename(aside, dir);
    }
    let _ = std::fs::remove_dir_all(aside);
    placed
}

/// Delete the folders of unpacks that were stopped (`.<name>.part-<pid>-<nanos>`) once
/// nothing was written to them for a day. Not by whether that process runs: in a
/// container the ids repeat.
fn sweep_partial(cache: &Path, now: SystemTime) {
    const DAY: Duration = Duration::from_secs(24 * 3600);
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    for e in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with('.')
            && name
                .rsplit_once(".part-")
                .and_then(|(_, ids)| ids.split_once('-'))
                .is_some_and(|(pid, nanos)| number(pid) && number(nanos));
        let old = e.metadata().is_ok_and(|m| {
            m.is_dir()
                && m.modified()
                    .is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d >= DAY))
        });
        if ours && old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Removes a directory tree on drop unless disarmed.
struct Cleanup(Option<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

/// Marks a finished unpack. `-2`: the archive's top `<role>/` folder is stripped, so
/// `data/aotinductor/` sits right in the directory (an unpack without it is redone).
/// Holds [`Place::stamp`]; empty in an unpack made before 0.8.0-beta.4.
const COMPLETE: &str = ".complete-2";

/// The single top folder every entry sits in, when there is one and it is not the
/// package's own `data/` (stripped on unpack).
fn common_top(names: &[PathBuf]) -> Option<std::ffi::OsString> {
    let mut top: Option<std::ffi::OsString> = None;
    let mut nested = false;
    for n in names {
        let mut c = n.components();
        let first = c.next()?.as_os_str().to_owned();
        nested |= c.next().is_some();
        match &top {
            None => top = Some(first),
            Some(t) if *t == first => {}
            Some(_) => return None,
        }
    }
    top.filter(|t| nested && t != "data")
}

/// The unpacked directory of `zip` under `cache`, unpacking it first if needed.
pub fn ensure_unpacked(zip: &Path, cache: &Path) -> Result<PathBuf, TorchError> {
    let to = place(zip, cache)?;
    let done =
        |dir: &Path| std::fs::read_to_string(dir.join(COMPLETE)).is_ok_and(|text| text == to.stamp);
    if done(&to.dir) {
        return Ok(to.dir);
    }
    let err = |m: String| TorchError::Load(format!("unpacking {}: {m}", zip.display()));
    std::fs::create_dir_all(cache).map_err(|e| err(format!("{}: {e}", cache.display())))?;
    // One process at a time, so that none moves away what another has just finished and
    // loads. Without a lock (a file system that has none) nothing is replaced: the
    // directory gets the name that is this zip's alone.
    let lock = lock(cache);
    let replace = lock.is_some();
    if done(&to.dir) {
        return Ok(to.dir);
    }
    let now = SystemTime::now();
    sweep_partial(cache, now);
    let nanos = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = to
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = |nanos: u128| cache.join(format!(".{name}.part-{}-{nanos}", std::process::id()));
    let (tmp, aside) = (temp(nanos), temp(nanos + 1));
    // This zip's own directory (see `Place::own`) is finished: only its name changes.
    if to.own.join(COMPLETE).is_file() {
        let fresh = to.own.join(".complete.tmp");
        let stamped = std::fs::write(&fresh, &to.stamp)
            .and_then(|()| std::fs::rename(&fresh, to.own.join(COMPLETE)));
        let placed = replace && stamped.is_ok() && put_in_place(&to.own, &to.dir, &aside);
        return Ok(if placed { to.dir } else { to.own });
    }
    // An unpack of the old layout (or a partial one): redone.
    let _ = std::fs::remove_dir_all(&to.own);
    let mut guard = Cleanup(Some(tmp.clone()));
    let file = std::fs::File::open(zip).map_err(|e| err(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| err(e.to_string()))?;
    let names: Vec<PathBuf> = (0..archive.len())
        .map(|i| {
            let e = archive.by_index_raw(i).map_err(|e| err(e.to_string()))?;
            e.enclosed_name().ok_or_else(|| {
                err(format!(
                    "unsafe entry name {:?}",
                    String::from_utf8_lossy(e.name_raw())
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    let top = common_top(&names);
    for (i, rel) in names.iter().enumerate() {
        let mut entry = archive.by_index(i).map_err(|e| err(e.to_string()))?;
        let rel = match &top {
            Some(t) => rel.strip_prefix(t).unwrap_or(rel),
            None => rel.as_path(),
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = tmp.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| err(e.to_string()))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| err(e.to_string()))?;
        }
        let mut w = std::fs::File::create(&out).map_err(|e| err(e.to_string()))?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = entry.read(&mut buf).map_err(|e| err(e.to_string()))?;
            if n == 0 {
                break;
            }
            std::io::Write::write_all(&mut w, &buf[..n]).map_err(|e| err(e.to_string()))?;
        }
    }
    std::fs::write(tmp.join(COMPLETE), &to.stamp).map_err(|e| err(e.to_string()))?;
    if replace && put_in_place(&tmp, &to.dir, &aside) {
        guard.0 = None;
        return Ok(to.dir);
    }
    match std::fs::rename(&tmp, &to.own) {
        Ok(()) => {
            guard.0 = None;
            Ok(to.own)
        }
        // Another process finished the same unpack first: use theirs (ours is removed).
        Err(_) if to.own.join(COMPLETE).is_file() => Ok(to.own),
        Err(e) => Err(err(format!("{}: {e}", to.own.display()))),
    }
}

/// Removes an unpacked directory whose load failed (so a bad package is not reused).
pub fn discard(dir: &Path) {
    if dir.join(COMPLETE).is_file() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip_with(path: &Path, entries: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        for (name, data) in entries {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut z, data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn unpacks_once_and_reuses() {
        let tmp = std::env::temp_dir().join(format!("bt-unpack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let z = tmp.join("vision.pt2");
        zip_with(
            &z,
            &[
                ("vision/data/aotinductor/model/a.so", b"x"),
                ("vision/archive_format", b"pt2"),
            ],
        );
        let cache = tmp.join("cache");
        let d = ensure_unpacked(&z, &cache).unwrap();
        assert!(d.join("data/aotinductor/model/a.so").is_file());
        assert!(d.join("archive_format").is_file() && !d.join("vision").exists());
        assert_eq!(ensure_unpacked(&z, &cache).unwrap(), d);
        // nothing but the finished directory is left in the cache
        let left: Vec<_> = std::fs::read_dir(&cache).unwrap().flatten().collect();
        assert_eq!(left.len(), 1);
        discard(&d);
        assert!(!d.exists());
        // a zip-slip entry is refused and leaves nothing behind
        let bad = tmp.join("bad.pt2");
        zip_with(&bad, &[("ok/file", b"1"), ("../escape", b"2")]);
        assert!(ensure_unpacked(&bad, &cache).is_err());
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        assert!(!tmp.join("escape").exists());
        // not a zip at all
        let junk = tmp.join("junk.pt2");
        std::fs::write(&junk, b"not a zip").unwrap();
        assert!(ensure_unpacked(&junk, &cache).is_err());
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    fn folders(cache: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(cache)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// Two packages' zips have the same name; each replaced zip leaves one directory.
    #[test]
    fn a_replaced_zip_leaves_one_directory_and_another_packages_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let zip = |package: &str| tmp.path().join(package).join("vision.pt2");
        for p in ["hayai", "paddle"] {
            std::fs::create_dir_all(tmp.path().join(p)).unwrap();
        }
        zip_with(&zip("paddle"), &[("vision/data/m.so", b"paddle")]);
        let paddle = ensure_unpacked(&zip("paddle"), &cache).unwrap();
        for round in 1..=9usize {
            zip_with(
                &zip("hayai"),
                &[("vision/data/m.so", &vec![b'h'; round * 10])],
            );
            let d = ensure_unpacked(&zip("hayai"), &cache).unwrap();
            assert_eq!(
                std::fs::read(d.join("data/m.so")).unwrap().len(),
                round * 10
            );
            assert_eq!(ensure_unpacked(&zip("hayai"), &cache).unwrap(), d);
            assert_eq!(ensure_unpacked(&zip("paddle"), &cache).unwrap(), paddle);
            assert_eq!(std::fs::read(paddle.join("data/m.so")).unwrap(), b"paddle");
            assert_eq!(folders(&cache).len(), 2, "round {round}");
        }
    }

    /// The directory of an earlier release (named by path, size and mtime) is taken over
    /// without unpacking again.
    #[test]
    fn an_earlier_releases_unpack_is_taken_over() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let z = tmp.path().join("step.pt2");
        zip_with(&z, &[("step/data/m.so", b"x")]);
        let to = place(&z, &cache).unwrap();
        std::fs::create_dir_all(to.own.join("data")).unwrap();
        std::fs::write(to.own.join("data/m.so"), b"unpacked before").unwrap();
        std::fs::write(to.own.join(COMPLETE), b"").unwrap();
        let d = ensure_unpacked(&z, &cache).unwrap();
        assert_eq!(d, to.dir);
        assert_eq!(
            std::fs::read(d.join("data/m.so")).unwrap(),
            b"unpacked before"
        );
        assert_eq!(ensure_unpacked(&z, &cache).unwrap(), d);
        assert_eq!(folders(&cache).len(), 1);
    }

    /// Several at once, with the zip replaced between rounds: each gets this zip's files,
    /// whole, and one directory is left.
    #[test]
    fn unpacks_at_the_same_time_agree() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = &tmp.path().join("cache");
        let z = &tmp.path().join("vision.pt2");
        for round in 1..=9usize {
            zip_with(z, &[("vision/data/m.so", &vec![b'x'; round * 1000])]);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        let d = ensure_unpacked(z, cache).unwrap();
                        let len = std::fs::metadata(d.join("data/m.so")).unwrap().len();
                        assert_eq!(len as usize, round * 1000);
                    });
                }
            });
            assert_eq!(folders(cache).len(), 1, "round {round}");
        }
    }

    /// What a stopped unpack left goes after a day; nothing else does.
    #[test]
    fn stopped_unpacks_are_swept_by_age() {
        let tmp = tempfile::tempdir().unwrap();
        for d in [
            ".vision-00ff.part-7-123",
            ".vision-00ff.part-seven-123",
            ".part-7",
            "vision-00ff",
        ] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let now = SystemTime::now();
        sweep_partial(tmp.path(), now + Duration::from_secs(3600));
        assert_eq!(folders(tmp.path()).len(), 4);
        sweep_partial(tmp.path(), now + Duration::from_secs(25 * 3600));
        assert_eq!(
            folders(tmp.path()),
            [".part-7", ".vision-00ff.part-seven-123", "vision-00ff"]
        );
    }
}
