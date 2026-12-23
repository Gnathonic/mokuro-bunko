//! The library folder field's live answer: what Bunko finds in a folder as soon as it is
//! chosen or typed (`GET /setup/api/storage/folder?path=…`, `GET /_admin/api/storage/folder?path=…`),
//! before anything is connected. The setup wizard's folder step and the admin panel's
//! "Use another library…" show it under the field.
//!
//! It asks what the Connect Check asks ([`super::folder::check_path`] and
//! [`super::folder::precheck`] for the same caller, the same volume names), then looks
//! at the folder with a bounded walk instead of the Check's full one, so that a typed
//! path such as a whole disk answers in a moment. The Check at "Use this folder" stays
//! the one that decides.
//!
//! The folder's own volumes are those in it and in its series folders (Mokuro Reader's
//! Local Folder: `<folder>/<Series>/<Volume>.cbz`). Volumes only further down mean the
//! library is a folder inside this one: that folder is offered instead.
//!
//! Also the one suggestion the field may offer before anything is typed
//! ([`suggestion`]): a Mokuro Reader library in one of a few fixed folders of this
//! computer's home folder, for a browser on this computer only.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use super::folder::{Asker, check_path, precheck};

/// The walk stops after this many entries ([`Look::partial`]).
const MAX_ENTRIES: usize = 20_000;
/// ... or after this long.
const MAX_TIME: Duration = Duration::from_secs(3);
/// A marker larger than this is not one (as the Check reads it).
const MARKER_MAX: u64 = 64 * 1024;

/// The folders [`suggestion`] looks at, under this computer's home folder: where
/// people keep a folder named after the reader. A fixed list: nothing else is looked
/// at, and nothing is searched.
pub const SUGGESTED: [&str; 6] = [
    "Documents/Mokuro-Reader",
    "Documents/mokuro-reader",
    "Documents/Mokuro Reader",
    "Mokuro-Reader",
    "mokuro-reader",
    "Mokuro Reader",
];

/// The answer to a browser on another computer when `storage.library.folder_roots`
/// allows it none.
pub const NO_ROOTS: &str = "From another computer, this Bunko takes only the folders its operator allows, and it allows none. Open this page on the computer that runs Bunko, or allow the folder there (storage.library.folder_roots in config.yaml, or MOKURO_LIBRARY_FOLDER_ROOTS) and restart Bunko.";

/// A folder Bunko cannot write, for the setup that only adds OCR to a Mokuro Reader
/// library: refused there (the field and Connect alike), since nothing could be saved.
pub const SIMPLE_UNWRITABLE: &str = "Bunko cannot write here, so it could not save the OCR text. Choose a folder this user can write to, or change the folder's permissions.";

/// What the field shows under the path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Look {
    /// The folder as Bunko names it (`~` expanded, cleaned); the text as given when it
    /// was refused before that.
    pub path: String,
    /// `library`, `empty`, `missing`, `files`, `inside`, `unwritable` or `refused`.
    pub verdict: &'static str,
    /// How it reads: `ok`, `info`, `warn` or `bad`.
    pub tone: &'static str,
    pub title: String,
    /// What happens next.
    pub detail: String,
    /// "Use this folder" can go ahead (the Check then decides).
    pub usable: bool,
    pub volumes: u64,
    pub series: u64,
    /// The walk stopped early: there are at least this many.
    pub partial: bool,
    /// Bunko could create a file in the folder (`None`: not looked at).
    pub writable: Option<bool>,
    /// A folder inside this one that holds the library (its full path), offered
    /// instead.
    pub inside: Option<String>,
    /// Another Bunko manages the library (the Check's lease message).
    pub lease: Option<String>,
}

/// Who asks, and the rules the Check applies to them.
#[derive(Debug, Clone)]
pub struct Asking<'a> {
    /// Bunko's own folder (`base_path`).
    pub base: &'a Path,
    /// `storage.library.folder_roots`.
    pub roots: &'a [PathBuf],
    pub asker: Asker,
    /// This computer's store folders (`<base>/cloud`): their markers are not "another
    /// Bunko".
    pub cloud_dir: &'a Path,
    /// The setup that only adds OCR to a Mokuro Reader library (purpose `simple`): a
    /// folder Bunko cannot write is no use there ([`SIMPLE_UNWRITABLE`]).
    pub ocr_only: bool,
}

/// At most one look runs per client: a later look by the same client replaces the one
/// still waiting ([`OneLook::turn`]), so a person typing a long path never piles up
/// walks of the folders on the way.
#[derive(Debug, Default)]
pub struct OneLook {
    slots: parking_lot::Mutex<HashMap<String, std::sync::Arc<Slot>>>,
}

#[derive(Debug, Default)]
struct Slot {
    latest: std::sync::atomic::AtomicU64,
    running: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl OneLook {
    /// Wait for this client's turn. `None`: a later look of the same client came
    /// meanwhile and takes the turn instead (this one is not run). Hold the guard while
    /// looking.
    pub async fn turn(&self, client: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        use std::sync::atomic::Ordering;
        let (slot, mine) = {
            let mut slots = self.slots.lock();
            if slots.len() > 256 {
                // Forget idle clients.
                slots.retain(|_, s| s.running.try_lock().is_err());
            }
            let slot = slots.entry(client.to_string()).or_default().clone();
            let mine = slot.latest.fetch_add(1, Ordering::SeqCst) + 1;
            (slot, mine)
        };
        let guard = slot.running.clone().lock_owned().await;
        (slot.latest.load(Ordering::SeqCst) == mine).then_some(guard)
    }
}

/// The text a person typed or pasted, as a path: spaces around it, one pair of quotes
/// around it (Windows' "Copy as path"), and a `file://` address (a file manager's copy)
/// taken off. Nothing else changes.
pub fn typed_path(text: &str) -> String {
    typed_path_on(text, cfg!(windows))
}

/// `X:` at the start of `s`, then a slash, a backslash or nothing: a Windows drive path.
fn drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// [`typed_path`] as read on Windows (`windows`) or elsewhere: what a `file://` address
/// names on that system. Windows writes a local file as `file:///C:/Users/x/My%20Manga`
/// (`C:\Users\x\My Manga`); a drive letter right after `file://` (`file://C:\…`, a
/// hand-made spelling) is a local path too, not a host; any other host
/// (`file://server/share/…`) is a network share, which the Check refuses.
fn typed_path_on(text: &str, windows: bool) -> String {
    let t = text.trim();
    let t = ['"', '\'']
        .iter()
        .find_map(|q| {
            t.strip_prefix(*q)
                .and_then(|r| r.strip_suffix(*q))
                .filter(|_| t.len() >= 2)
        })
        .unwrap_or(t)
        .trim();
    let Some(rest) = t
        .strip_prefix("file://")
        .or_else(|| t.strip_prefix("FILE://"))
    else {
        return t.to_string();
    };
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    let path = if drive_path(rest) {
        decode(rest)
    } else {
        // `file:///path`, `file://localhost/path`, `file://server/share/path`.
        let (host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let path = decode(path);
        let path = if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
            path
        } else {
            format!("//{host}{path}")
        };
        // `file:///D:/Manga`: a drive path after the third slash.
        match path.strip_prefix('/') {
            Some(p) if drive_path(p) => p.to_string(),
            _ => path,
        }
    };
    if windows && drive_path(&path) {
        // Windows' own separator, as Explorer shows the folder.
        return path.replace('/', "\\");
    }
    path
}

/// What Bunko finds at `typed` for this caller. Blocking (it reads the disk, and makes
/// and removes a dot folder in it to see whether it may write there, as the Check's
/// probe does).
pub fn look(typed: &str, asking: &Asking<'_>) -> Look {
    look_at(typed, asking, true)
}

/// [`look`]; `write`: try a write (false: only read, [`Look::writable`] stays `None`).
fn look_at(typed: &str, asking: &Asking<'_>, write: bool) -> Look {
    let text = typed_path(typed);
    let refused = |path: String, why: String| Look {
        path,
        verdict: "refused",
        tone: "bad",
        title: "Bunko cannot use this folder.".into(),
        detail: why,
        ..Look::default()
    };
    // Another computer, and the operator allows it no folder: the same answer for
    // every path, in a few words (the Check's own names every way to allow one).
    if asking.asker == Asker::Elsewhere && asking.roots.is_empty() {
        return refused(text, NO_ROOTS.into());
    }
    let path = match check_path(Path::new(&text), asking.base, asking.roots, asking.asker) {
        Ok(p) => p,
        Err(why) => return refused(text, why),
    };
    let shown = path.display().to_string();
    if let Some(why) = precheck(&path, asking.asker) {
        return refused(shown, why);
    }
    if !bunko_store::fs::is_dir(&path) {
        return Look {
            path: shown,
            verdict: "missing",
            tone: "info",
            title: "There is no folder here yet.".into(),
            detail: "Bunko will make it and start a new library in it.".into(),
            usable: true,
            ..Look::default()
        };
    }
    // A caller elsewhere: links out of the folders it may name are not followed.
    let follow = (asking.asker == Asker::Elsewhere).then_some(asking.roots);
    let scan = scan(&path, Instant::now() + MAX_TIME, follow);
    // The write probe only where the answer depends on it: a library Bunko would save
    // beside, or an empty folder it would start one in. A folder of other files, or one
    // whose library is further down, is not used as it is.
    let needs_write = scan.volumes > 0 || (scan.inside.is_none() && scan.entries == 0);
    let write = write && needs_write;
    let writable = !write || write_test(&path);
    let mut out = Look {
        path: shown,
        usable: true,
        volumes: scan.volumes,
        series: scan.series,
        partial: scan.partial,
        writable: write.then_some(writable),
        lease: lease(&path, asking.cloud_dir),
        ..Look::default()
    };
    let counted = counts(scan.volumes, scan.series, scan.partial);
    if scan.volumes > 0 {
        out.verdict = "library";
        out.tone = "ok";
        out.title = format!("A Mokuro Reader library: {counted}.");
        out.detail = "Bunko works on it where it is: the volumes stay in place, and their OCR text, covers and series info are saved beside them.".into();
    } else if let Some(inside) = scan.inside {
        let name = inside
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.verdict = "inside";
        out.tone = "warn";
        out.title = format!("The library is in the folder \u{201c}{name}\u{201d} inside this one.");
        out.detail = format!(
            "{} are in there. Choose that folder: this one would start a new, empty library.",
            capitalise(&counts(
                scan.inside_volumes,
                scan.inside_series,
                scan.partial
            ))
        );
        out.inside = Some(inside.display().to_string());
    } else if scan.entries == 0 {
        out.verdict = "empty";
        out.tone = "info";
        out.title = "An empty folder: Bunko will start a new library here.".into();
        out.detail =
            "If Mokuro Reader already keeps volumes in another folder, choose that one instead."
                .into();
    } else {
        out.verdict = "files";
        out.tone = "warn";
        out.title = "This folder has files but no volumes Bunko recognises.".into();
        out.detail = "Mokuro Reader keeps each series in a folder of .cbz volumes. If this is not that folder, choose another; if it is, Bunko starts a new library in it.".into();
    }
    if !writable {
        let what = if scan.volumes > 0 {
            format!(
                "It is a Mokuro Reader library ({counted}), but Bunko could not save OCR text, covers or series info in it."
            )
        } else {
            "A library needs a folder Bunko can save files in.".into()
        };
        out.verdict = "unwritable";
        out.tone = if scan.volumes > 0 { "warn" } else { "bad" };
        out.title = "Bunko cannot write here.".into();
        out.detail = format!(
            "{what} Change the folder's permissions so that Bunko may write to it, or choose another folder."
        );
        if asking.ocr_only {
            let (title, detail) = SIMPLE_UNWRITABLE
                .split_once(". ")
                .unwrap_or((SIMPLE_UNWRITABLE, ""));
            out.tone = "bad";
            out.usable = false;
            out.title = format!("{title}.");
            out.detail = detail.to_string();
        }
    }
    out
}

/// "34 series, 412 volumes" ("at least" when the walk stopped early).
fn counts(volumes: u64, series: u64, partial: bool) -> String {
    let v = if volumes == 1 { "volume" } else { "volumes" };
    let more = if partial { "at least " } else { "" };
    if series > 1 || (series == 1 && volumes > 1) {
        format!("{more}{series} series, {more}{volumes} {v}")
    } else {
        format!("{more}{volumes} {v}")
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// What the bounded walk saw.
#[derive(Debug, Default)]
struct Scan {
    /// Entries in the folder itself (dot entries aside).
    entries: usize,
    /// Volumes in the folder and in its series folders.
    volumes: u64,
    /// Folders holding those volumes (the folder itself counts as one).
    series: u64,
    /// A folder inside holding a library of its own (its series folders hold
    /// volumes), when the folder itself holds none; the one with the most.
    inside: Option<PathBuf>,
    inside_volumes: u64,
    inside_series: u64,
    partial: bool,
}

fn is_volume(name: &str) -> bool {
    use bunko_core::sidecar_names::{ARCHIVE_EXTENSIONS, strip_suffix_folded};
    ARCHIVE_EXTENSIONS
        .iter()
        .any(|ext| strip_suffix_folded(name, ext).is_some())
}

/// The bounded walk: every entry read counts against [`MAX_ENTRIES`] and the deadline
/// as it is read, so one huge folder stops the walk in the middle of its listing.
struct Walk<'a> {
    seen: usize,
    until: Instant,
    partial: bool,
    /// For a caller on another computer, the folders it may name: a link
    /// whose target lies outside them is not followed (its target is not looked at).
    /// `None`: a caller on this computer, every link followed.
    roots: Option<&'a [PathBuf]>,
}

impl Walk<'_> {
    /// The names in `dir` (dot entries left out), each with whether it is a folder (a
    /// link to a folder counts, where it may be followed). `None`: unreadable. Stops
    /// reading at the walk's limits ([`Walk::partial`]).
    // unmounted: the folder being chosen is a plain path on this computer.
    fn entries(&mut self, dir: &Path) -> Option<Vec<(String, bool)>> {
        if self.partial {
            return Some(Vec::new());
        }
        let rd = bunko_store::fs::read_dir(dir).ok()?;
        let mut out = Vec::new();
        for e in rd.flatten() {
            self.seen += 1;
            if self.seen > MAX_ENTRIES || Instant::now() > self.until {
                self.partial = true;
                break;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let is_dir = match e.file_type() {
                Ok(t) if t.is_dir() => true,
                Ok(t) if t.is_symlink() => {
                    if !self.may_follow(&e.path()) {
                        // Not followed: neither a folder nor a volume of this library.
                        continue;
                    }
                    bunko_store::fs::is_dir(e.path())
                }
                _ => false,
            };
            out.push((name, is_dir));
        }
        Some(out)
    }

    /// A link may be followed: always for a caller on this computer; for one elsewhere
    /// only when its target resolves inside a root it may name.
    // unmounted: the folder being chosen is a plain path on this computer.
    fn may_follow(&self, link: &Path) -> bool {
        match self.roots {
            None => true,
            Some(roots) => super::folder::under_roots(link, roots),
        }
    }
}

/// Walk `root` three levels down at most (`root/a/b/<file>`), within [`MAX_ENTRIES`]
/// and `until`. `roots`: see [`Walk::roots`].
fn scan(root: &Path, until: Instant, roots: Option<&[PathBuf]>) -> Scan {
    let mut s = Scan::default();
    let mut walk = Walk {
        seen: 0,
        until,
        partial: false,
        roots,
    };
    let Some(top) = walk.entries(root) else {
        return s;
    };
    s.entries = top.len();
    if top.iter().any(|(n, d)| !d && is_volume(n)) {
        s.volumes += top.iter().filter(|(n, d)| !d && is_volume(n)).count() as u64;
        s.series += 1;
    }
    // Per folder inside: its own volumes (a series), and the volumes of its folders (a
    // library inside).
    let mut nested: HashMap<String, (u64, u64)> = HashMap::new();
    for (name, _) in top.iter().filter(|(_, d)| *d) {
        if walk.partial {
            break;
        }
        let dir = root.join(name);
        let Some(inner) = walk.entries(&dir) else {
            continue;
        };
        let vols = inner.iter().filter(|(n, d)| !d && is_volume(n)).count() as u64;
        if vols > 0 {
            s.volumes += vols;
            s.series += 1;
        }
        if s.volumes > 0 {
            // The folder is a library: what lies deeper does not change that.
            continue;
        }
        for (sub, _) in inner.iter().filter(|(_, d)| *d) {
            if walk.partial {
                break;
            }
            let Some(leaf) = walk.entries(&dir.join(sub)) else {
                continue;
            };
            let v = leaf.iter().filter(|(n, d)| !d && is_volume(n)).count() as u64;
            if v > 0 {
                let e = nested.entry(name.clone()).or_default();
                e.0 += v;
                e.1 += 1;
            }
        }
    }
    s.partial = walk.partial;
    if s.volumes == 0
        && let Some((name, (v, series))) = nested
            .into_iter()
            .max_by(|a, b| a.1.0.cmp(&b.1.0).then_with(|| b.0.cmp(&a.0)))
    {
        s.inside = Some(root.join(name));
        s.inside_volumes = v;
        s.inside_series = series;
    }
    s
}

/// Bunko can create something in `dir`: the Check's probe does the same (a dot folder,
/// made and removed at once).
// unmounted: the folder being chosen is a plain path on this computer.
fn write_test(dir: &Path) -> bool {
    let token: [u8; 6] = rand::random();
    let name: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let probe = dir.join(format!(".bunko-probe-{name}"));
    if bunko_store::fs::create_dir(&probe).is_err() {
        return false;
    }
    if let Err(e) = bunko_store::fs::remove_dir(&probe) {
        tracing::warn!("folder: cannot remove {}: {e}", probe.display());
    }
    true
}

/// The Check's lease message, when another Bunko's live marker is in the folder.
// unmounted: the folder being chosen is a plain path on this computer.
fn lease(dir: &Path, cloud_dir: &Path) -> Option<String> {
    use bunko_remote::status::{MARKER_NAME, Marker, MarkerState};
    let file = dir.join(MARKER_NAME);
    let meta = bunko_store::fs::metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > MARKER_MAX {
        return None;
    }
    let marker = Marker::parse(&bunko_store::fs::read(&file).ok()?)?;
    let age = SystemTime::now()
        .duration_since(meta.modified().ok()?)
        .unwrap_or_default();
    if marker.state != MarkerState::Active || age.as_secs() >= marker.ttl_s {
        return None;
    }
    if super::connect::our_instances(cloud_dir).contains(&marker.instance_id) {
        return None;
    }
    let name = if marker.instance_name.is_empty() {
        "another machine".to_string()
    } else {
        marker.instance_name.clone()
    };
    Some(format!(
        "Another Bunko ({name}) is using this library. This Bunko writes nothing to it until that one quits, or until you choose \"Use this computer instead\" in the admin panel (Storage)."
    ))
}

/// The library the field offers before anything is typed: the first folder of
/// [`SUGGESTED`] under `home` that holds a Mokuro Reader library this caller may use.
/// For a caller on this computer only (none for [`Asker::Elsewhere`]: it would tell
/// another computer what is on this one). It only reads: [`Look::writable`] is `None`.
pub fn suggestion(home: &Path, asking: &Asking<'_>) -> Option<Look> {
    if !asking.asker.anywhere() {
        return None;
    }
    let mut tried: HashSet<PathBuf> = HashSet::new();
    for rel in SUGGESTED {
        // The folder as it is named on disk (a disk that ignores case opens any
        // spelling; the answer names the one that is there).
        let Some(p) = on_disk(home, rel) else {
            continue;
        };
        // One folder under two spellings (a disk that ignores case) is looked at once.
        let key = bunko_store::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !tried.insert(key) {
            continue;
        }
        // Read only: nothing is written in a folder nobody chose yet.
        let l = look_at(&p.to_string_lossy(), asking, false);
        if l.verdict == "library" {
            return Some(l);
        }
    }
    None
}

/// `home/rel` (`/`-separated), each part as it is named in its parent's listing: the
/// exact name when there is one, else the first that matches it ignoring case. `None`:
/// a part is not a folder there.
// unmounted: the home folder of this computer.
fn on_disk(home: &Path, rel: &str) -> Option<PathBuf> {
    let mut at = home.to_path_buf();
    for part in rel.split('/') {
        let names: Vec<String> = bunko_store::fs::read_dir(&at)
            .ok()?
            .flatten()
            .filter(|e| bunko_store::fs::is_dir(e.path()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let name = names.iter().find(|n| *n == part).or_else(|| {
            names
                .iter()
                .find(|n| n.to_lowercase() == part.to_lowercase())
        })?;
        at.push(name);
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Trial {
        _dir: tempfile::TempDir,
        root: PathBuf,
        base: PathBuf,
        cloud: PathBuf,
    }

    fn trial() -> Trial {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let base = root.join("bunko");
        let cloud = base.join("cloud");
        bunko_store::fs::create_dir_all(&cloud).unwrap();
        Trial {
            _dir: dir,
            root,
            base,
            cloud,
        }
    }

    impl Trial {
        fn asking(&self, asker: Asker) -> Asking<'_> {
            Asking {
                base: &self.base,
                roots: &[],
                asker,
                cloud_dir: &self.cloud,
                ocr_only: false,
            }
        }
        fn look(&self, p: &str) -> Look {
            look(p, &self.asking(Asker::BrowserHere))
        }
    }

    fn touch(p: &Path) {
        bunko_store::fs::create_dir_all(p.parent().unwrap()).unwrap();
        bunko_store::fs::write(p, b"x").unwrap();
    }

    /// A folder shaped like Mokuro Reader's Local Folder: series folders of `.cbz`
    /// volumes with their `.mokuro` sidecars, its root files, a `history/` folder.
    fn reader_library(at: &Path) {
        for (series, vols) in [("Series A", 3), ("Series B", 2), ("シリーズ C", 1)] {
            for v in 1..=vols {
                touch(&at.join(series).join(format!("Vol {v}.cbz")));
                touch(&at.join(series).join(format!("Vol {v}.mokuro")));
            }
            touch(&at.join(series).join("series.json"));
        }
        touch(&at.join("catalog.json"));
        touch(&at.join("volume-data.json"));
        touch(&at.join("profiles.json"));
        touch(&at.join("history/device-1/2026-12.json"));
    }

    #[test]
    fn a_reader_library_is_recognised() {
        let t = trial();
        let lib = t.root.join("Manga");
        reader_library(&lib);
        let l = t.look(&lib.to_string_lossy());
        assert_eq!(l.verdict, "library", "{l:?}");
        assert_eq!(l.tone, "ok");
        assert!(l.usable);
        assert_eq!((l.volumes, l.series), (6, 3));
        assert_eq!(l.title, "A Mokuro Reader library: 3 series, 6 volumes.");
        assert_eq!(l.writable, Some(true));
        assert_eq!(l.path, lib.display().to_string());
        assert!(l.inside.is_none() && l.lease.is_none() && !l.partial);
        // No probe folder is left behind.
        let mut walk = Walk {
            seen: 0,
            until: Instant::now() + MAX_TIME,
            partial: false,
            roots: None,
        };
        let left: Vec<String> = walk
            .entries(&lib)
            .unwrap()
            .into_iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(left.len(), 7, "{left:?}");
        assert!(
            bunko_store::fs::read_dir(&lib)
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".bunko-probe"))
        );
    }

    /// The shapes a typed or pasted path takes: a trailing slash, quotes, `file://`,
    /// spaces, `~`.
    #[test]
    fn the_common_spellings_of_a_path_name_the_same_library() {
        let t = trial();
        let lib = t.root.join("My Manga");
        reader_library(&lib);
        let plain = lib.display().to_string();
        // The folder's address as this system's file manager or browser writes it:
        // `file:///C:/Users/x/My%20Manga` on Windows, `file:///home/x/My%20Manga` here.
        let url_path = plain.replace('\\', "/").replace(' ', "%20");
        let url_path = if url_path.starts_with('/') {
            url_path
        } else {
            format!("/{url_path}")
        };
        let mut spellings = vec![
            plain.clone(),
            format!("{plain}/"),
            format!("  {plain}  \n"),
            format!("\"{plain}\""),
            format!("'{plain}/'"),
            format!("file://{url_path}"),
            format!("file://localhost{url_path}"),
        ];
        if cfg!(windows) {
            // The hand-made `file://C:\…`.
            spellings.push(format!("file://{}", plain.replace(' ', "%20")));
        }
        for typed in spellings {
            let l = t.look(&typed);
            assert_eq!(l.verdict, "library", "{typed:?}: {l:?}");
            assert_eq!(l.path, plain, "{typed:?}");
        }
    }

    #[test]
    fn a_path_under_home_may_start_with_a_tilde() {
        let home = bunko_core::storage::home_dir();
        assert_eq!(typed_path("~/Manga"), "~/Manga");
        let t = trial();
        let l = t.look("~/bunko-folder-look-test-that-is-not-there/x");
        // The home folder is there, this folder is not: the parent is missing too.
        assert_eq!(l.verdict, "refused", "{l:?}");
        assert!(l.path.starts_with(&home.display().to_string()), "{l:?}");
    }

    #[test]
    fn typed_paths_lose_quotes_and_file_addresses_only() {
        assert_eq!(typed_path("  /srv/manga "), "/srv/manga");
        assert_eq!(typed_path("\"D:\\Manga\""), "D:\\Manga");
        assert_eq!(typed_path("'/srv/manga'"), "/srv/manga");
        assert_eq!(typed_path("\"/srv/manga"), "\"/srv/manga");
        assert_eq!(typed_path("\""), "\"");
        assert_eq!(typed_path("file:///srv/my%20manga"), "/srv/my manga");
        // A drive letter is read as the system reads it: see the Windows spellings below.
        assert_eq!(typed_path_on("file:///D:/Manga", false), "D:/Manga");
        assert_eq!(typed_path_on("file:///D:/Manga", true), "D:\\Manga");
        assert_eq!(typed_path("file://localhost/srv/m"), "/srv/m");
        assert_eq!(
            typed_path("file://files.example.com/share/m"),
            "//files.example.com/share/m"
        );
        assert_eq!(typed_path("manga"), "manga");
        assert_eq!(typed_path(""), "");
    }

    /// File addresses read as Windows reads them, on every system (the Linux CI covers
    /// the Windows spellings).
    #[test]
    fn file_addresses_as_windows_writes_them() {
        let win = |t: &str| typed_path_on(t, true);
        assert_eq!(win("file:///C:/Users/x/My%20Manga"), r"C:\Users\x\My Manga");
        assert_eq!(
            win("file:///c:/Users/x/My%20Manga/"),
            r"c:\Users\x\My Manga\"
        );
        assert_eq!(win("file://localhost/C:/Manga"), r"C:\Manga");
        assert_eq!(win("FILE:///D:/Manga"), r"D:\Manga");
        // A drive letter right after `file://` is a local path, not a host.
        assert_eq!(win(r"file://C:\Users\x\My%20Manga"), r"C:\Users\x\My Manga");
        assert_eq!(win("file://C:/Manga"), r"C:\Manga");
        assert_eq!(win("file://C:"), "C:");
        // A host is a network share (the Check refuses it), never a drive.
        assert_eq!(win("file://server/share/m"), "//server/share/m");
        assert_eq!(win("file://CC:/x"), "//CC:/x");
        // Not an address: as typed.
        assert_eq!(win(r"C:\Manga"), r"C:\Manga");
        assert_eq!(win("\"C:\\My Manga\""), r"C:\My Manga");
        // Elsewhere the separators are left alone.
        assert_eq!(typed_path_on("file:///D:/Manga", false), "D:/Manga");
        assert_eq!(typed_path_on(r"file://C:\x", false), r"C:\x");
        assert_eq!(
            typed_path_on("file:///srv/my%20manga", true),
            "/srv/my manga"
        );
    }

    #[test]
    fn an_empty_folder_starts_a_new_library() {
        let t = trial();
        let empty = t.root.join("New");
        bunko_store::fs::create_dir_all(&empty).unwrap();
        // Dot files do not count (a file manager's own).
        touch(&empty.join(".directory"));
        let l = t.look(&empty.to_string_lossy());
        assert_eq!(
            (l.verdict, l.tone, l.usable),
            ("empty", "info", true),
            "{l:?}"
        );
        assert!(l.title.contains("Bunko will start a new library here"));
    }

    #[test]
    fn a_missing_folder_is_made_where_its_parent_is() {
        let t = trial();
        let l = t.look(&t.root.join("Later").to_string_lossy());
        assert_eq!((l.verdict, l.usable), ("missing", true), "{l:?}");
        assert!(l.detail.contains("make it"));
        let l = t.look(&t.root.join("gone/Later").to_string_lossy());
        assert_eq!((l.verdict, l.usable), ("refused", false), "{l:?}");
        assert!(l.detail.contains("is missing too"), "{l:?}");
    }

    #[test]
    fn files_without_volumes_say_so() {
        let t = trial();
        let d = t.root.join("Photos");
        touch(&d.join("a.jpg"));
        touch(&d.join("Trip/b.jpg"));
        touch(&d.join("Series/Vol 1.mokuro"));
        let l = t.look(&d.to_string_lossy());
        assert_eq!(
            (l.verdict, l.tone, l.usable),
            ("files", "warn", true),
            "{l:?}"
        );
        assert_eq!(
            l.title,
            "This folder has files but no volumes Bunko recognises."
        );
    }

    /// The folder that holds the library (the reader's folder one level down): that
    /// folder is offered, not this one taken as a library of one "series".
    #[test]
    fn the_library_one_folder_down_is_offered() {
        let t = trial();
        let parent = t.root.join("Sync");
        reader_library(&parent.join("mokuro-reader"));
        touch(&parent.join("Other/notes.txt"));
        let l = t.look(&parent.to_string_lossy());
        assert_eq!(l.verdict, "inside", "{l:?}");
        assert_eq!(
            l.inside.as_deref(),
            Some(parent.join("mokuro-reader").display().to_string().as_str())
        );
        assert_eq!(l.volumes, 0);
        assert!(l.title.contains("\u{201c}mokuro-reader\u{201d}"), "{l:?}");
        assert!(
            l.detail.starts_with("3 series, 6 volumes are in there"),
            "{l:?}"
        );
        // The offered folder is the library.
        assert_eq!(t.look(l.inside.as_deref().unwrap()).verdict, "library");
    }

    /// Volumes straight in the folder count (a library of one series kept flat).
    #[test]
    fn volumes_in_the_folder_itself_count() {
        let t = trial();
        let d = t.root.join("Flat");
        touch(&d.join("A 01.cbz"));
        touch(&d.join("A 02.CBZ"));
        touch(&d.join("A 03.zip"));
        let l = t.look(&d.to_string_lossy());
        assert_eq!((l.verdict, l.volumes, l.series), ("library", 3, 1), "{l:?}");
        assert_eq!(l.title, "A Mokuro Reader library: 1 series, 3 volumes.");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_bunko_cannot_write_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let t = trial();
        let lib = t.root.join("ReadOnly");
        reader_library(&lib);
        let ro = |mode| {
            #[allow(clippy::disallowed_methods)] // unmounted: a scratch folder.
            std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        ro(0o555);
        let l = t.look(&lib.to_string_lossy());
        let root_user = bunko_store::fs::create_dir(lib.join("x")).is_ok();
        ro(0o755);
        if root_user {
            // Root writes anywhere: nothing to see.
            return;
        }
        assert_eq!(
            (l.verdict, l.tone, l.usable),
            ("unwritable", "warn", true),
            "{l:?}"
        );
        assert_eq!(l.writable, Some(false));
        assert_eq!(l.title, "Bunko cannot write here.");
        assert!(
            l.detail
                .contains("Mokuro Reader library (3 series, 6 volumes)"),
            "{l:?}"
        );
        // Adding OCR only (the simple setup): refused, and says why.
        ro(0o555);
        let simple = Asking {
            ocr_only: true,
            ..t.asking(Asker::BrowserHere)
        };
        let l = look(&lib.to_string_lossy(), &simple);
        ro(0o755);
        assert_eq!(
            (l.verdict, l.tone, l.usable),
            ("unwritable", "bad", false),
            "{l:?}"
        );
        assert_eq!(
            l.title,
            "Bunko cannot write here, so it could not save the OCR text."
        );
        assert_eq!(
            l.detail,
            "Choose a folder this user can write to, or change the folder's permissions."
        );
        // A folder it can write is the same for both.
        assert_eq!(look(&lib.to_string_lossy(), &simple).verdict, "library");
    }

    /// The Check's refusals read the same here: Bunko's own folder, a system folder, a
    /// relative path; and for a caller elsewhere without roots, every folder.
    #[test]
    fn the_checks_refusals_come_through() {
        let t = trial();
        let l = t.look(&t.cloud.to_string_lossy());
        assert_eq!((l.verdict, l.usable), ("refused", false));
        assert!(l.detail.contains("part of Bunko's own folder"), "{l:?}");
        let l = t.look("manga");
        assert_eq!(l.verdict, "refused");
        assert_eq!(l.detail, super::super::folder::RELATIVE);
        #[cfg(unix)]
        {
            let l = t.look("/etc");
            assert!(l.detail.contains("is a system folder"), "{l:?}");
        }
        let lib = t.root.join("Manga");
        reader_library(&lib);
        let l = look(&lib.to_string_lossy(), &t.asking(Asker::Elsewhere));
        assert_eq!((l.verdict, l.usable), ("refused", false), "{l:?}");
        assert!(l.detail.contains("allows none"), "{l:?}");
        assert_eq!(l.volumes, 0);
        // Inside a root it may.
        let roots = [t.root.clone()];
        let a = Asking {
            roots: &roots,
            ..t.asking(Asker::Elsewhere)
        };
        assert_eq!(look(&lib.to_string_lossy(), &a).verdict, "library");
    }

    #[test]
    fn another_bunkos_live_marker_is_named() {
        let t = trial();
        let lib = t.root.join("Manga");
        reader_library(&lib);
        let marker = serde_json::json!({
            "version": 1, "kind": "mokuro-bunko", "instance_id": "other-install",
            "instance_name": "attic", "epoch": 3, "state": "active", "ttl_s": 900,
        });
        bunko_store::fs::write(
            lib.join(bunko_remote::status::MARKER_NAME),
            serde_json::to_vec(&marker).unwrap(),
        )
        .unwrap();
        let l = t.look(&lib.to_string_lossy());
        assert_eq!(l.verdict, "library", "{l:?}");
        assert!(
            l.lease
                .as_deref()
                .unwrap_or("")
                .contains("Another Bunko (attic)"),
            "{l:?}"
        );
        // A released one says nothing.
        let released = serde_json::json!({
            "version": 1, "kind": "mokuro-bunko", "instance_id": "other-install",
            "epoch": 3, "state": "released", "ttl_s": 900,
        });
        bunko_store::fs::write(
            lib.join(bunko_remote::status::MARKER_NAME),
            serde_json::to_vec(&released).unwrap(),
        )
        .unwrap();
        assert_eq!(t.look(&lib.to_string_lossy()).lease, None);
    }

    #[test]
    fn a_big_folder_stops_early_and_says_at_least() {
        let mut s = Scan {
            volumes: 412,
            series: 34,
            partial: true,
            ..Scan::default()
        };
        assert_eq!(
            counts(s.volumes, s.series, s.partial),
            "at least 34 series, at least 412 volumes"
        );
        s.partial = false;
        assert_eq!(
            counts(s.volumes, s.series, s.partial),
            "34 series, 412 volumes"
        );
        assert_eq!(counts(1, 1, false), "1 volume");
        // The walk itself stops at its deadline.
        let t = trial();
        let lib = t.root.join("Manga");
        reader_library(&lib);
        let late = scan(&lib, Instant::now() - Duration::from_secs(1), None);
        assert!(late.partial);
        // It stops inside a listing: a folder of more entries than the walk takes is
        // not read to its end first.
        let big = t.root.join("Big");
        bunko_store::fs::create_dir_all(&big).unwrap();
        for i in 0..(MAX_ENTRIES + 50) {
            bunko_store::fs::write(big.join(format!("{i}.txt")), b"").unwrap();
        }
        let s = scan(&big, Instant::now() + MAX_TIME, None);
        assert!(s.partial);
        assert!(s.entries <= MAX_ENTRIES, "{}", s.entries);
    }

    /// The write probe runs only where the answer depends on it: a library, an empty
    /// folder; never in a folder of other files or one whose library is further down.
    #[test]
    fn the_write_probe_runs_only_where_it_decides_something() {
        let t = trial();
        let files = t.root.join("Photos");
        touch(&files.join("a.jpg"));
        let l = t.look(&files.to_string_lossy());
        assert_eq!((l.verdict, l.writable), ("files", None), "{l:?}");
        let parent = t.root.join("Sync");
        reader_library(&parent.join("mokuro-reader"));
        let l = t.look(&parent.to_string_lossy());
        assert_eq!((l.verdict, l.writable), ("inside", None), "{l:?}");
        let empty = t.root.join("Empty");
        bunko_store::fs::create_dir_all(&empty).unwrap();
        assert_eq!(t.look(&empty.to_string_lossy()).writable, Some(true));
        assert_eq!(
            t.look(&parent.join("mokuro-reader").to_string_lossy())
                .writable,
            Some(true)
        );
    }

    /// For a caller on another computer, a link inside an allowed folder that leads
    /// out of the allowed folders is not followed: what lies behind it is not counted
    /// (nor named). A caller on this computer follows it.
    #[cfg(unix)]
    #[test]
    fn a_caller_elsewhere_is_not_led_out_of_the_roots_by_a_link() {
        let t = trial();
        let allowed = t.root.join("Shared");
        bunko_store::fs::create_dir_all(&allowed).unwrap();
        let outside = t.root.join("Private");
        reader_library(&outside);
        let lib = allowed.join("Lib");
        bunko_store::fs::create_dir_all(&lib).unwrap();
        // A series folder and a volume that are links out of the root.
        std::os::unix::fs::symlink(outside.join("Series A"), lib.join("Series A")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("Series B").join("Vol 1.cbz"),
            lib.join("Loose.cbz"),
        )
        .unwrap();
        // And a link that stays inside.
        reader_library(&allowed.join("Other"));
        std::os::unix::fs::symlink(allowed.join("Other").join("Series B"), lib.join("Series B"))
            .unwrap();
        let roots = [allowed.clone()];
        let elsewhere = Asking {
            roots: &roots,
            ..t.asking(Asker::Elsewhere)
        };
        let l = look(&lib.to_string_lossy(), &elsewhere);
        // Only the inside link's 2 volumes.
        assert_eq!((l.verdict, l.volumes, l.series), ("library", 2, 1), "{l:?}");
        let here = Asking {
            roots: &roots,
            ..t.asking(Asker::BrowserHere)
        };
        let l = look(&lib.to_string_lossy(), &here);
        assert_eq!((l.volumes, l.series), (6, 3), "{l:?}");
    }

    /// The fixed names are looked up in the listing: a folder whose name differs only
    /// in case is named as it is on disk (on any file system).
    #[test]
    fn a_suggested_folder_is_named_as_on_disk() {
        let t = trial();
        let home = t.root.join("home");
        reader_library(&home.join("DOCUMENTS").join("MOKURO-READER"));
        let here = t.asking(Asker::BrowserHere);
        let s = suggestion(&home, &here).expect("found ignoring case");
        assert_eq!(
            Path::new(&s.path),
            home.join("DOCUMENTS").join("MOKURO-READER")
        );
        assert_eq!(on_disk(&home, "Documents/Nothing"), None);
    }

    /// One look at a time per client: a look still waiting when a later one of the same
    /// client arrives is dropped; other clients do not wait for it.
    #[tokio::test]
    async fn a_later_look_replaces_the_waiting_one() {
        let looks = OneLook::default();
        let running = looks.turn("a").await.expect("the first runs");
        let second = looks.turn("a");
        let third = looks.turn("a");
        tokio::pin!(second);
        tokio::pin!(third);
        // Both wait behind the running one.
        assert!(futures_util::poll!(&mut second).is_pending());
        assert!(futures_util::poll!(&mut third).is_pending());
        // Another client is not held up.
        assert!(looks.turn("b").await.is_some());
        drop(running);
        assert!(second.await.is_none(), "replaced by the third");
        assert!(third.await.is_some());
    }

    /// The suggestion: only the fixed folders under the home folder, only a library,
    /// and never for a caller elsewhere.
    #[test]
    fn the_suggestion_looks_in_a_few_fixed_places_only() {
        let t = trial();
        let home = t.root.join("home");
        // A library elsewhere under home is not looked for.
        reader_library(&home.join("Comics"));
        let here = t.asking(Asker::BrowserHere);
        assert_eq!(suggestion(&home, &here), None);
        // An empty folder of a suggested name is no suggestion.
        bunko_store::fs::create_dir_all(home.join("Mokuro-Reader")).unwrap();
        assert_eq!(suggestion(&home, &here), None);
        reader_library(&home.join("Documents/mokuro-reader"));
        let s = suggestion(&home, &here).unwrap();
        assert_eq!(s.verdict, "library");
        // Looked at, never written to.
        assert_eq!(s.writable, None);
        // Named as on disk, whatever spelling of the fixed list found it first.
        assert_eq!(
            Path::new(&s.path),
            home.join("Documents").join("mokuro-reader")
        );
        let mut elsewhere = t.asking(Asker::Elsewhere);
        let roots = [t.root.clone()];
        elsewhere.roots = &roots;
        assert_eq!(suggestion(&home, &elsewhere), None);
    }
}
