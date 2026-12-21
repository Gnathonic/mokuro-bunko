//! Small files in the instance's storage: written whole (temp file + rename), the
//! control file readable by its owner only.

use std::io::Write;
use std::path::Path;

use crate::types::{CONTROL_FILE, ControlFile};

/// Write `bytes` to `path` through a sibling temp file and a rename, so a reader never
/// sees half a file. `private`: mode 0600 on Unix from the first byte (on Windows the
/// per-user storage directory is already private to its owner).
pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let result = (|| {
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Write `<storage>/.control.json` (0600).
pub fn write_control_file(storage: &Path, file: &ControlFile) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(file).map_err(std::io::Error::other)?;
    write_atomic(&storage.join(CONTROL_FILE), text.as_bytes(), true)
}

/// Another process's live control listener on this storage: its `.control.json` names
/// a pid that is not ours and its port answers on 127.0.0.1.
pub fn live_instance(storage: &Path) -> Option<ControlFile> {
    let file = crate::types::read_control_file(storage)?;
    if file.pid == std::process::id() || file.port == 0 {
        return None;
    }
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, file.port));
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300))
        .ok()
        .map(|_| file)
}

/// How old a temp file must be to be what a stop left, not one being written.
const TEMP_LEFT_AFTER: std::time::Duration = std::time::Duration::from_secs(3600);

/// Remove the temp files ([`write_atomic`]) an earlier process that was killed in the
/// middle of a write left beside the files this crate keeps in `storage`: by their exact
/// name, plain files only, and an hour old, which no write takes. Returns how many went.
pub(crate) fn sweep_temp_files(storage: &Path) -> usize {
    use crate::types::{PAUSE_FILE, STATS_FILE, UPDATE_FILE};
    let ours = [
        CONTROL_FILE,
        PAUSE_FILE,
        STATS_FILE,
        UPDATE_FILE,
        crate::http::RESUME_FILE,
    ];
    let named = |name: &str| {
        name.strip_suffix(".tmp")
            .and_then(|n| n.rsplit_once('.'))
            .is_some_and(|(of, pid)| {
                ours.contains(&of) && pid.parse::<u32>().is_ok_and(|p| p.to_string() == pid)
            })
    };
    // Not through a link.
    let left = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|m| {
            m.is_file()
                && m.modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= TEMP_LEFT_AFTER)
        })
    };
    std::fs::read_dir(storage)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name().to_str().is_some_and(named)
                && left(&e.path())
                && std::fs::remove_file(e.path()).is_ok()
        })
        .count()
}

/// Remove `<storage>/.control.json` if it is still ours (a newer instance on the same
/// storage may have replaced it).
pub fn remove_control_file(storage: &Path, token: &str) {
    let path = storage.join(CONTROL_FILE);
    match crate::types::read_control_file(storage) {
        Some(f) if f.token != token => {}
        _ => {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Role;

    #[test]
    fn old_temp_files_of_this_crate_go_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        let old = std::time::SystemTime::now() - 2 * TEMP_LEFT_AFTER;
        let put = |n: &str| {
            std::fs::write(at(n), n).unwrap();
            let f = std::fs::File::options().write(true).open(at(n)).unwrap();
            f.set_modified(old).unwrap();
        };
        let gone = [
            ".stats.json.99999999.tmp",
            ".pause.json.1.tmp",
            ".control-resume.json.77.tmp",
        ];
        let kept = [
            ".stats.json",
            ".stats.json.tmp",
            ".stats.json.x.tmp",
            ".stats.json.007.tmp",
            ".stats.json.+7.tmp",
            "stats.json.7.tmp",
            "library.99999999.tmp",
            "sub/.stats.json.7.tmp",
        ];
        std::fs::create_dir(at("sub")).unwrap();
        gone.iter().chain(&kept).for_each(|n| put(n));
        // One another process may be writing now, whether or not that process lives.
        std::fs::write(at(".stats.json.8.tmp"), "young").unwrap();
        std::fs::create_dir(at(".stats.json.9.tmp")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(at("library.99999999.tmp"), at(".stats.json.10.tmp")).unwrap();
        assert_eq!(sweep_temp_files(dir.path()), gone.len());
        for n in gone {
            assert!(!at(n).exists(), "{n}");
        }
        for n in kept {
            assert_eq!(std::fs::read(at(n)).unwrap(), n.as_bytes(), "{n}");
        }
        assert_eq!(std::fs::read(at(".stats.json.8.tmp")).unwrap(), b"young");
        assert!(at(".stats.json.9.tmp").is_dir());
        #[cfg(unix)]
        assert!(at(".stats.json.10.tmp").is_symlink());
    }

    #[test]
    fn control_file_is_private_and_only_ours_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = ControlFile {
            role: Role::Processor,
            pid: 1,
            port: 4000,
            token: "t1".into(),
            version: "0.7.0".into(),
            started_at: "2026-10-04T10:00:00Z".into(),
            url: "http://127.0.0.1:4000".into(),
            managed: false,
        };
        write_control_file(dir.path(), &file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(CONTROL_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(crate::types::read_control_file(dir.path()), Some(file));
        remove_control_file(dir.path(), "someone-else");
        assert!(dir.path().join(CONTROL_FILE).exists());
        remove_control_file(dir.path(), "t1");
        assert!(!dir.path().join(CONTROL_FILE).exists());
    }
}
