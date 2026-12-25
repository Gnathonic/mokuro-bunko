//! Differential tests: [`super::http_date`], [`super::content_type`] and the folder
//! listings ([`Roots::list_dir`], [`Roots::library_dir`]) against their a8150c0f
//! versions, kept here as `old_*`.

// Fixtures are written with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use super::*;
use crate::diff_gen::old::{
    content_type as old_content_type, http_date as old_http_date, rfc3339 as old_rfc3339,
};
use crate::diff_gen::{self, Rng};
use std::path::Path;

/// Last second of 9999-12-31: the largest `httpdate` formats.
const MAX_HTTPDATE: i64 = 253_402_300_799;

#[test]
fn http_date_matches_httpdate_wherever_httpdate_answers() {
    let mut checked = 0usize;
    // Every day boundary (and the seconds either side) from 1969 to 2200.
    let mut day = -86_400i64;
    while day <= 7_258_118_400 {
        for secs in [day - 1, day, day + 1, day + 43_199] {
            assert_eq!(http_date(secs), old_http_date(secs), "secs={secs}");
            assert_eq!(super::rfc3339(secs), old_rfc3339(secs), "secs={secs}");
            checked += 1;
        }
        day += 86_400;
    }
    let mut rng = Rng::new(0xDA7E);
    for _ in 0..diff_gen::cases(2_000_000) {
        let secs = (rng.next() % (MAX_HTTPDATE as u64 + 1)) as i64;
        assert_eq!(http_date(secs), old_http_date(secs), "secs={secs}");
        let neg = -((rng.next() >> 1) as i64);
        assert_eq!(http_date(neg), old_http_date(neg), "secs={neg}");
        checked += 2;
    }
    for secs in [i64::MIN, -1, 0, 1, 951_782_400, 4_107_542_400, MAX_HTTPDATE] {
        assert_eq!(http_date(secs), old_http_date(secs), "secs={secs}");
        checked += 1;
    }
    eprintln!("http_date: {checked} timestamps identical to httpdate");
}

/// Past the year 9999 (a file's mtime can be set there) the old code panicked inside
/// `httpdate`; the new one clamps to the largest representable HTTP date
/// (`Fri, 31 Dec 9999 23:59:59 GMT`).
#[test]
fn http_date_past_year_9999() {
    for secs in [MAX_HTTPDATE + 1, 300_000_000_000, i64::MAX / 2, i64::MAX] {
        let old = std::panic::catch_unwind(|| old_http_date(secs));
        let new = http_date(secs);
        eprintln!(
            "http_date({secs}): old {:?}, new {new:?}",
            old.as_ref().map_err(|_| "panic")
        );
        assert!(old.is_err());
        assert_eq!(new, "Fri, 31 Dec 9999 23:59:59 GMT");
    }
}

#[test]
fn content_type_matches_the_old_lowercasing() {
    let stems = [
        "Vol 1", "a", "", ".", "x.json", "x.mokuro", "\u{130}", "\u{212A}", "日本",
    ];
    let suffixes = [
        "cbz",
        "cbr",
        "zip",
        "gz",
        "json",
        "jpg",
        "jpeg",
        "png",
        "gif",
        "webp",
        "mokuro",
        "txt",
        "",
        "json.gz",
        "mokuro.gz",
        "tar.gz",
    ];
    let mut rng = Rng::new(0xC7);
    let mut checked = 0usize;
    for _ in 0..diff_gen::cases(300_000) {
        let stem = *rng.pick(&stems);
        let suffix = *rng.pick(&suffixes);
        // Random case per letter, sometimes a Unicode letter that lowercases to ASCII
        // (K = KELVIN SIGN) or to more than one char (İ), a trailing dot.
        let mut name = String::from(stem);
        if rng.below(8) != 0 {
            name.push('.');
        }
        for ch in suffix.chars() {
            match rng.below(10) {
                0 if ch == 'k' => name.push('\u{212A}'),
                0 if ch == 'i' => name.push('\u{130}'),
                1..=4 => name.push(ch.to_ascii_uppercase()),
                _ => name.push(ch),
            }
        }
        if rng.below(20) == 0 {
            name.push('.');
        }
        assert_eq!(content_type(&name), old_content_type(&name), "{name:?}");
        checked += 1;
    }
    eprintln!("content_type: {checked} names identical");
}

impl Roots {
    /// `list_dir` at a8150c0f.
    pub(crate) fn old_list_dir(
        &self,
        dir: &Path,
        vpath: &str,
        reader_root: bool,
        kind: FileKind,
    ) -> Vec<Resource> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let entries: Vec<_> = entries.flatten().collect();
        let names: Vec<(String, bool)> = entries
            .iter()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                Some((name, e.file_type().is_ok_and(|t| t.is_dir())))
            })
            .filter(|(n, _)| !(reader_root && reader_tree::is_per_user_root_name(n)))
            .collect();
        let shadowed = crate::path_case::hidden(dir, &names);
        let mut out: Vec<Resource> = Vec::new();
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if reader_root && reader_tree::is_per_user_root_name(&name) {
                continue;
            }
            if shadowed.contains(&name) {
                continue;
            }
            if paths::is_staging_name(&name) {
                continue;
            }
            if kind == FileKind::Library
                && !reader_root
                && bunko_core::names::is_fixed_name(&name, bunko_core::names::SERIES_QUEUE_FILE)
                && !entry.file_type().is_ok_and(|t| t.is_dir())
            {
                continue;
            }
            let phys = entry.path();
            if self.is_marker(&phys) {
                continue;
            }
            let Ok(meta) = fs::metadata(&phys) else {
                continue;
            };
            let child = paths::join_uri(vpath, &name);
            out.push(Self::resource(child, phys, Stat::from_meta(&meta), kind));
        }
        out.sort_by(|a, b| a.path().cmp(b.path()));
        out
    }

    /// The current [`Roots::list_dir`], for the allocation comparison in
    /// `propfind_diff.rs`.
    pub(crate) fn list_dir_for_measure(
        &self,
        dir: &Path,
        vpath: &str,
        reader_root: bool,
        kind: FileKind,
    ) -> Vec<Resource> {
        self.list_dir(dir, vpath, reader_root, kind)
    }

    /// `library_dir` at a8150c0f.
    fn old_library_dir(
        &self,
        dir: &Path,
        vpath: &str,
        reader_root: bool,
        caller: Option<Caller<'_>>,
        mut hidden: Option<&mut Vec<Resource>>,
    ) -> Vec<Resource> {
        let listed = self.old_list_dir(dir, vpath, reader_root, FileKind::Library);
        let names: Vec<String> = listed
            .iter()
            .filter(|r| !r.is_collection())
            .map(|r| paths::uri_name(r.path()).to_string())
            .collect();
        let stems = personal::stems_of(&names);
        let owner = caller.is_some_and(|c| c.owns_cloud_root);
        let mut out = Vec::with_capacity(listed.len());
        for res in listed {
            let name = paths::uri_name(res.path());
            if res.is_collection() || personal::personal_name(name).is_none() {
                out.push(res);
                continue;
            }
            match sidecar_names::classify(name, &stems) {
                SidecarClass::Primary { .. } => out.push(res),
                SidecarClass::Layer { .. } => {
                    let res = res.with_kind(FileKind::Personal);
                    if owner {
                        out.push(res);
                    } else if let Some(h) = hidden.as_deref_mut() {
                        h.push(res);
                    }
                }
                SidecarClass::Orphan => {}
            }
        }
        if let Some(caller) = caller.filter(|c| !c.owns_cloud_root)
            && let Some(folder_rel) = self.library_rel(dir)
        {
            out.extend(self.overlays_in(caller, &folder_rel, vpath, dir));
            out.sort_by(|a, b| a.path().cmp(b.path()));
        }
        out
    }
}

#[test]
fn listings_match_the_old_code() {
    let tmp = tempfile::tempdir().unwrap();
    let host = diff_gen::Host::probe(tmp.path());
    let (mut dropped, mut refused) = (0usize, 0usize);
    let library = tmp.path().join("library");
    let users = tmp.path().join("users");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::create_dir_all(users.join("alice")).unwrap();
    let library = library.canonicalize().unwrap();
    let roots = Roots {
        library: library.clone(),
        users: users.canonicalize().unwrap(),
        history: Default::default(),
    };
    let mut rng = Rng::new(0x115_7D1);
    let folders = diff_gen::cases(600).max(150);
    let (mut compared, mut members, mut personal_seen, mut any_personal) =
        (0usize, 0usize, 0usize, 0usize);
    let callers = [
        None,
        Some(Caller {
            username: "alice",
            owns_cloud_root: false,
        }),
        Some(Caller {
            username: "alice",
            owns_cloud_root: true,
        }),
    ];
    for folder in 0..folders {
        let generated = diff_gen::listing(&mut rng);
        // Only the names this file system can hold as separate entries.
        let mut entries = host.expressible(&generated);
        dropped += generated.len() - entries.len();
        rng.shuffle(&mut entries);
        let dir = library.join(format!("S{folder}"));
        std::fs::create_dir(&dir).unwrap();
        for (name, is_dir) in &entries {
            refused += usize::from(!diff_gen::make_entry(&dir, name, *is_dir));
        }
        // Names the listings must drop or keep whatever the fast paths do: staging
        // files, a dangling link, a name that is not UTF-8.
        if rng.below(3) == 0 {
            std::fs::write(dir.join(".Vol 1.cbz.upload-abc.tmp"), b"x").unwrap();
        }
        // (Dangling links need a Unix; Windows makes them only for privileged users.)
        if rng.below(4) == 0 {
            #[cfg(unix)]
            std::os::unix::fs::symlink(dir.join("gone"), dir.join("dangling.cbz")).unwrap();
        }
        if rng.below(4) == 0 {
            // macOS refuses a name that is not UTF-8: the folder then just has none.
            let _ = std::fs::write(dir.join(diff_gen::non_utf8_name("cbz")), b"x");
        }
        any_personal += usize::from(
            entries
                .iter()
                .any(|(n, d)| !d && personal::personal_name(n).is_some()),
        );
        for vpath in [
            format!("/mokuro-reader/S{folder}"),
            format!("/mokuro-reader/S{folder}/"),
        ] {
            for reader_root in [false, true] {
                for kind in [FileKind::Library, FileKind::Progress] {
                    let old = format!("{:?}", roots.old_list_dir(&dir, &vpath, reader_root, kind));
                    let new = format!("{:?}", roots.list_dir(&dir, &vpath, reader_root, kind));
                    assert_eq!(
                        new, old,
                        "list_dir {entries:?} vpath={vpath} root={reader_root}"
                    );
                    compared += 1;
                }
                for caller in callers {
                    let (mut old_hidden, mut new_hidden) = (Vec::new(), Vec::new());
                    let old = roots.old_library_dir(
                        &dir,
                        &vpath,
                        reader_root,
                        caller,
                        Some(&mut old_hidden),
                    );
                    let new =
                        roots.library_dir(&dir, &vpath, reader_root, caller, Some(&mut new_hidden));
                    members += new.len();
                    personal_seen += new_hidden.len();
                    assert_eq!(
                        format!("{new:?}{new_hidden:?}"),
                        format!("{old:?}{old_hidden:?}"),
                        "library_dir {entries:?} vpath={vpath} root={reader_root} caller={caller:?}"
                    );
                    compared += 1;
                }
            }
        }
    }
    eprintln!(
        "listings: {folders} folders ({any_personal} with a personal layer name), {compared} list_dir/library_dir comparisons, {members} members, {personal_seen} hidden personal layers"
    );
    eprintln!(
        "listings host: {}; {dropped} generated entries dropped as colliding here, {refused} refused by the file system",
        host.describe()
    );
    assert!(
        any_personal > 0 && personal_seen > 0,
        "personal layers not generated"
    );
}
