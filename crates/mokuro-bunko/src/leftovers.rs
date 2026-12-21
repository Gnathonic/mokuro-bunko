//! What a stopped install or update may have left behind, for `doctor`: by the exact names
//! the code gives such files and folders, in the backends folder (`install-ocr`, the
//! automatic update, Remove) and beside the program (the updater). It only looks: nothing
//! says for certain that nobody works on one, so what is deleted is the owner's decision.

use crate::folder::{self, Kind, Unread};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn number(s: &str) -> bool {
    s.parse::<u32>().is_ok_and(|n| n.to_string() == s)
}

/// `1.2.3`, `1.2.3-beta.4`, `1.2.3+cu130`; with or without a leading `v`.
fn is_version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    let (rest, build) = s.split_once('+').map_or((s, None), |(a, b)| (a, Some(b)));
    let (core, pre) = rest
        .split_once('-')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let words = |s: &str| {
        s.split('.')
            .all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    };
    core.split('.').count() == 3
        && core.split('.').all(number)
        && pre.is_none_or(words)
        && build.is_none_or(words)
}

/// A backend variant: `cpu`, `vulkan`, `cu130`, `rocm7.1`.
fn is_variant(s: &str) -> bool {
    matches!(s, "cpu" | "vulkan")
        || s.strip_prefix("cu").is_some_and(number)
        || s.strip_prefix("rocm")
            .is_some_and(|v| v.split('.').all(number))
}

/// The folder name of a backend pack: `torch-<variant>-<torch version>` or
/// `vulkan-<version>`.
fn is_pack(s: &str) -> bool {
    match s.strip_prefix("torch-") {
        Some(rest) => rest
            .split_once('-')
            .is_some_and(|(variant, version)| is_variant(variant) && is_version(version)),
        None => s.strip_prefix("vulkan-").is_some_and(is_version),
    }
}

/// What a folder named `name` in the backends folder is left of.
fn in_backends(name: &str) -> Option<&'static str> {
    let of = |prefix: &str, is: fn(&str) -> bool| name.strip_prefix(prefix).is_some_and(is);
    // `.removing-<pack>-<process>-<counter>`
    let removed = |s: &str| {
        let mut parts = s.rsplitn(3, '-');
        let numbers = parts.next().is_some_and(number) && parts.next().is_some_and(number);
        numbers && parts.next().is_some_and(is_pack)
    };
    if name == ".download" {
        Some("the download of an OCR backend")
    } else if of(".staging-", is_variant) {
        Some("an unpacked OCR backend, not installed")
    } else if of(".prev-", is_pack) {
        Some("the OCR backend an update replaced")
    } else if of(".old-", is_pack) {
        Some("the OCR backend an install replaced")
    } else if of(".failed-", is_pack) {
        Some("the OCR backend of an update that was rolled back")
    } else if of(".removing-", removed) {
        Some("the rest of a removed OCR backend")
    } else {
        None
    }
}

/// What something named `name` beside the program is left of, and its kind.
fn beside_program(name: &str) -> Option<(&'static str, Kind)> {
    let of = name.strip_prefix(".mokuro-bunko-update-")?;
    if of.strip_suffix(".part").is_some_and(is_version) {
        Some(("the download of an update", Kind::File))
    } else if of.strip_suffix(".d").is_some_and(is_version) {
        Some(("an unpacked update, not installed", Kind::Folder))
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub what: &'static str,
    pub size: u64,
    /// Some of it did not read: there is more than `size`, and it may be newer.
    pub more: bool,
    /// When the newest of it was written.
    pub newest: Option<SystemTime>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Found {
    pub items: Vec<Leftover>,
    pub unread: Vec<Unread>,
}

impl Found {
    /// The backends folder `dir`, when it is Bunko's: the one in `storage`, or a chosen
    /// one an install ran in.
    #[cfg_attr(not(feature = "ocr"), allow(dead_code))]
    pub fn backends(&mut self, dir: &Path, storage: &Path) {
        let lock = dir.join(".install.lock");
        if dir == storage.join("backends") || matches!(folder::kind(&lock), Ok(Kind::File)) {
            self.look(dir, |n| in_backends(n).map(|what| (what, Kind::Folder)));
        }
    }

    pub fn beside_program(&mut self, dir: &Path) {
        self.look(dir, beside_program);
    }

    fn look(&mut self, dir: &Path, of: impl Fn(&str) -> Option<(&'static str, Kind)>) {
        match folder::kind(dir) {
            Ok(Kind::Folder) => {}
            Ok(_) => {
                let why = "a link, not looked into";
                return self.unread.push(Unread::new(dir, &why));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => return self.unread.push(Unread::new(dir, &e)),
        }
        for (path, name, kind) in folder::entries(dir, &mut self.unread) {
            let Some((what, _)) = of(&name).filter(|(_, k)| *k == kind) else {
                continue;
            };
            let before = self.unread.len();
            let m = folder::measure(&path, &mut self.unread);
            self.items.push(Leftover {
                path,
                what,
                size: m.size,
                more: self.unread.len() > before,
                newest: m.newest,
            });
        }
    }
}

/// "in the last 24 hours", "1 day ago", "12 days ago".
pub fn age(newest: Option<SystemTime>, now: SystemTime) -> String {
    match newest.and_then(|t| now.duration_since(t).ok()) {
        None => "at an unknown time".into(),
        Some(d) => match d.as_secs() / (24 * 3600) {
            0 => "in the last 24 hours".into(),
            1 => "1 day ago".into(),
            n => format!("{n} days ago"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::{link, picture};
    use std::time::Duration;

    const OURS: [&str; 9] = [
        ".download",
        ".failed-vulkan-0.8.0-beta.3",
        ".old-torch-cu130-2.13.0",
        ".prev-torch-rocm7.1-2.13.0",
        ".prev-vulkan-0.8.0",
        ".removing-torch-cpu-2.13.0-1234-0",
        ".removing-vulkan-0.8.0-beta.3-1234-10",
        ".staging-cpu",
        ".staging-cu130",
    ];

    fn put(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("x"), "abc").unwrap();
    }

    fn names(found: &Found) -> Vec<String> {
        let name = |l: &Leftover| l.path.file_name().unwrap().to_string_lossy().into_owned();
        found.items.iter().map(name).collect()
    }

    /// In a backends folder: every name the code gives, with size and age, and nothing
    /// that only looks like one. Nothing is changed.
    #[test]
    fn stopped_installs_are_listed_by_their_whole_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (storage, dir) = (tmp.path().join("s"), tmp.path().join("s").join("backends"));
        for name in OURS {
            put(&dir, name);
        }
        for name in [
            "torch-cpu-2.13.0",
            ".download-mine",
            ".downloads",
            ".staging-",
            ".staging-mine",
            ".staging-cu",
            ".prev-notes",
            ".prev-torch-cpu",
            ".prev-torch-mine-2.13.0",
            ".old-photos",
            ".old-torch-cpu-2.13",
            ".removing-torch-cpu-2.13.0",
            ".removing-torch-cpu-2.13.0-123",
            ".removing-torch-cpu-2.13.0-99999999999-0",
            ".removing-torch-cpu-2.13.0-0123-0",
            ".removing-notes-1-2",
            "removing-torch-cpu-2.13.0-1-2",
        ] {
            put(&dir, name);
        }
        // Not a folder; a link to one.
        std::fs::write(dir.join(".staging-vulkan"), "x").unwrap();
        put(tmp.path(), "outside");
        link(&tmp.path().join("outside"), &dir.join(".old-vulkan-0.8.0"));
        let before = picture(tmp.path());
        let mut found = Found::default();
        found.backends(&dir, &storage);
        assert_eq!(picture(tmp.path()), before);
        assert_eq!(names(&found), OURS);
        assert_eq!(found.unread, []);
        for l in &found.items {
            assert_eq!((l.size, l.more), (3, false), "{l:?}");
            let now = SystemTime::now();
            assert_eq!(age(l.newest, now), "in the last 24 hours");
            let later = now + Duration::from_secs(9 * 24 * 3600 + 60);
            assert_eq!(age(l.newest, later), "9 days ago");
        }
    }

    /// A folder the owner chose is looked into only when an install ran in it, and one
    /// that is a link never.
    #[test]
    fn only_a_managed_backends_folder_is_looked_into() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().join("s");
        let chosen = tmp.path().join("chosen");
        put(&chosen, ".download");
        let look = |dir: &Path| {
            let mut found = Found::default();
            found.backends(dir, &storage);
            found
        };
        assert_eq!(look(&chosen), Found::default());
        std::fs::write(chosen.join(".install.lock"), "").unwrap();
        assert_eq!(names(&look(&chosen)), [".download"]);
        let own = storage.join("backends");
        assert_eq!(look(&own), Found::default(), "none yet");
        std::fs::create_dir(&storage).unwrap();
        link(&chosen, &own);
        let found = look(&own);
        assert_eq!(found.items, []);
        assert_eq!(found.unread.len(), 1, "it is said");
    }

    /// Beside the program: the updater's two names, each of its own kind.
    #[test]
    fn stopped_updates_are_listed_beside_the_program() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        put(dir, ".mokuro-bunko-update-0.8.0-beta.4.d");
        std::fs::write(dir.join(".mokuro-bunko-update-0.8.0.part"), "abc").unwrap();
        for name in [
            ".mokuro-bunko-update-notes.d",
            ".mokuro-bunko-update-0.8.0.part",
            ".mokuro-bunko-update-0.8.d",
            ".mokuro-bunko-previous",
            "mokuro-bunko-update-0.8.0.d",
        ] {
            if !dir.join(name).exists() {
                put(dir, name);
            }
        }
        std::fs::write(dir.join(".mokuro-bunko-update-0.8.1.d"), "a file").unwrap();
        put(dir, ".mokuro-bunko-update-0.8.1.part");
        let before = picture(dir);
        let mut found = Found::default();
        found.beside_program(dir);
        assert_eq!(picture(dir), before);
        assert_eq!(
            names(&found),
            [
                ".mokuro-bunko-update-0.8.0-beta.4.d",
                ".mokuro-bunko-update-0.8.0.part"
            ]
        );
    }

    /// What does not read is said, and the size is "at least".
    #[cfg(unix)]
    #[test]
    fn a_leftover_that_does_not_read_is_said() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("backends");
        put(&dir, ".staging-cpu");
        put(&dir, ".staging-cpu/shut");
        let shut = dir.join(".staging-cpu").join("shut");
        let mode =
            |bits| std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(bits)).unwrap();
        mode(0o000);
        let reads = std::fs::read_dir(&shut).is_ok();
        let mut found = Found::default();
        found.backends(&dir, tmp.path());
        mode(0o755);
        assert!(reads || (found.items[0].more && found.unread[0].path == shut));
    }

    /// The names the code gives are the names looked for: when one of these fails, a
    /// producer's name changed.
    #[test]
    fn the_names_are_the_ones_the_code_gives() {
        for (source, names) in [
            (
                include_str!("cmd/install_ocr.rs"),
                &["\".download\"", "\".staging-{variant}\""][..],
            ),
            (
                include_str!("autoupdate.rs"),
                &["\".prev-{name}\"", "\".failed-{pack}\""],
            ),
            (
                include_str!("pack_removal.rs"),
                &["\".removing-\"", "{TRASH_PREFIX}{name}-{}-{n}"],
            ),
            (
                include_str!("../../bunko-update/src/backend.rs"),
                &["\".old-{name}\""],
            ),
            (
                include_str!("../../bunko-update/src/lib.rs"),
                &[
                    "\".mokuro-bunko-update-{}.part\"",
                    "\".mokuro-bunko-update-{}.d\"",
                ],
            ),
        ] {
            for name in names {
                assert!(source.contains(name), "{name}");
            }
        }
    }
}
