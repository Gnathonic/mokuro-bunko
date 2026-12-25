//! `doctor`'s library storage rows (0.8 §7, §11, D25): where the library lives, the
//! Google pairing (and a pairing change waiting for its Disconnect), whether the spool
//! can hold what OCR spools at once, how the credentials file is protected, a local
//! series named like the reader's reading history (0.8), names a local library holds in
//! two spellings (case variants, which only a case-sensitive disk can hold), the volume
//! files released Mokuro Reader (1.12 and earlier) reads otherwise than sidecar names
//! rule 2, the volume files spelled unlike their archive, and the series owner records
//! the rekey to the one fold merged. Offline: no provider is asked.

use std::path::Path;

use bunko_remote::disk::{DiskSpace, OsDisk};

use bunko_core::Config;
use bunko_core::config::LibraryBackend;

use super::connect::{pairing_label, provider_name};

/// One row's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Info,
    Warn,
    Fail,
}

/// One doctor row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub verdict: Verdict,
    pub label: &'static str,
    pub detail: String,
    pub hint: Option<String>,
}

fn row(
    verdict: Verdict,
    label: &'static str,
    detail: impl Into<String>,
    hint: Option<String>,
) -> Row {
    Row {
        verdict,
        label,
        detail: detail.into(),
        hint,
    }
}

/// The size assumed for the largest archive before any was spooled here.
pub const DEFAULT_LARGEST_ARCHIVE: u64 = 512 << 20;

/// The library storage rows for `config` (none but the first for a library on disk).
/// The budgets a running server sized (from its storage status), for the rows that
/// would otherwise size them from the disk as it reads now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sizing {
    /// The disk size its budgets were sized to at start (`None`: it could not read
    /// the disk then, so those not set in the config are the former defaults).
    pub sized_to: Option<u64>,
    /// Its spool budget.
    pub spool: Option<u64>,
}

impl Sizing {
    /// From a running server's library storage status (its `disk` block).
    pub fn from_status(storage: &serde_json::Value) -> Option<Sizing> {
        let d = storage.get("disk").filter(|d| d.is_object())?;
        Some(Sizing {
            sized_to: d["sized_to_bytes"].as_u64(),
            spool: d["parts"]["spool"]["budget_bytes"].as_u64(),
        })
    }
}

/// The storage rows, for a library no server is running on.
pub fn checks(config: &Config) -> Vec<Row> {
    checks_with(config, None)
}

/// The storage rows; `live`: the sizing of the server running on this library.
pub fn checks_with(config: &Config, live: Option<&Sizing>) -> Vec<Row> {
    let lib = &config.storage.library;
    if !config.is_cloud_library() {
        let mut out = vec![row(
            Verdict::Pass,
            "Library storage",
            format!(
                "on this disk ({})",
                config.storage.layout().library().display()
            ),
            None,
        )];
        out.extend(reserved_series_rows(
            &config.storage.layout().library(),
            None,
        ));
        out.extend(case_variant_rows(&config.storage.layout().library()));
        out.extend(name_reading_rows(&config.storage.layout().library()));
        out.extend(series_owner_merge_rows(&config.storage.layout().database()));
        out.extend(credentials_row(&config.storage.layout().cloud_dir()));
        return out;
    }
    let cloud = config.storage.layout().cloud_dir();
    let offline = super::describe_offline(config);
    let name = provider_name(lib.backend);
    let mut out = Vec::new();
    if lib.backend == LibraryBackend::Folder {
        out.extend(folder_rows(config, &offline));
        let store_dir = offline["store_id"].as_str().map(|id| cloud.join(id));
        out.push(spool_row(config, store_dir.as_deref(), live, &OsDisk));
        out.push(disk_row(config, store_dir.as_deref(), live, &OsDisk));
        out.extend(series_owner_merge_rows(&config.storage.layout().database()));
        out.extend(credentials_row(&cloud));
        return out;
    }
    match offline["store_id"].as_str() {
        Some(id) => out.push(row(
            Verdict::Pass,
            "Library storage",
            format!(
                "{name}, folder {}/ ({}; store {id})",
                lib.folder,
                offline["account"].as_str().unwrap_or("signed in")
            ),
            None,
        )),
        None => out.push(row(
            Verdict::Fail,
            "Library storage",
            format!(
                "{name}, folder {}/: not connected ({})",
                lib.folder,
                offline["problem"].as_str().unwrap_or("no sign-in on file")
            ),
            Some(format!(
                "Connect it in the admin panel (Storage), or run: mokuro-bunko library connect {}",
                lib.backend.as_str()
            )),
        )),
    }
    if lib.backend == LibraryBackend::GDrive {
        let configured = super::pairing_of(lib);
        match super::pairing_change(lib, &cloud) {
            Some((configured, connected)) => out.push(row(
                Verdict::Fail,
                "Google pairing",
                format!(
                    "the pairing changed: configured {}, but the library on file is connected with {}; nothing is applied until the old library is disconnected",
                    pairing_label(&configured),
                    pairing_label(&connected)
                ),
                Some("Run `mokuro-bunko library disconnect` (or admin → Storage → Disconnect), then `mokuro-bunko library connect gdrive --reader <release|beta>`.".into()),
            )),
            None => out.push(row(
                Verdict::Pass,
                "Google pairing",
                pairing_label(&configured),
                None,
            )),
        }
    }
    let store_dir = offline["store_id"].as_str().map(|id| cloud.join(id));
    out.push(spool_row(config, store_dir.as_deref(), live, &OsDisk));
    out.push(disk_row(config, store_dir.as_deref(), live, &OsDisk));
    out.extend(series_owner_merge_rows(&config.storage.layout().database()));
    out.extend(credentials_row(&cloud));
    out
}

/// A folder library's rows: where it is (and its store), whether the folder can be
/// reached, read and written (read-only checks: nothing is created), and its series
/// named like a reader's own files.
fn folder_rows(config: &Config, offline: &serde_json::Value) -> Vec<Row> {
    let lib = &config.storage.library;
    let path = offline["path"].as_str().map(std::path::PathBuf::from);
    let fix = Some(
        "Choose the folder in the admin panel (Storage), or run: mokuro-bunko library connect folder --path <folder>"
            .to_string(),
    );
    let mut out = Vec::new();
    match (offline["store_id"].as_str(), &path) {
        (Some(id), Some(p)) => out.push(row(
            Verdict::Pass,
            "Library storage",
            format!("a local folder, {} (store {id})", p.display()),
            None,
        )),
        _ => {
            out.push(row(
                Verdict::Fail,
                "Library storage",
                format!(
                    "a local folder{}: not connected ({})",
                    lib.path
                        .as_deref()
                        .map(|p| format!(", {}", p.display()))
                        .unwrap_or_default(),
                    offline["problem"].as_str().unwrap_or("no folder set")
                ),
                fix,
            ));
            return out;
        }
    }
    let Some(path) = path else {
        return out;
    };
    out.push(folder_access_row(&path));
    out.extend(reserved_series_rows(&path, None));
    out
}

/// "Library folder: reachable / readable / writable", from read-only checks.
// unmounted: the library folder itself, a plain path on this computer; its read-only
// flag is a std::fs permission bit.
#[allow(clippy::disallowed_methods)]
fn folder_access_row(path: &Path) -> Row {
    let shown = path.display();
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            let parent = path.parent().is_some_and(bunko_store::fs::is_dir);
            return row(
                if parent { Verdict::Warn } else { Verdict::Fail },
                "Library folder",
                if parent {
                    format!("{shown} does not exist ({e}): Bunko makes it when the library first connects (\"Create it?\")")
                } else {
                    format!("{shown} cannot be reached ({e}): Bunko keeps retrying")
                },
                Some("Is the drive or network share connected? In Docker, is the folder mounted into the container?".into()),
            );
        }
    };
    if !meta.is_dir() {
        return row(
            Verdict::Fail,
            "Library folder",
            format!("{shown} is a file, not a folder"),
            Some("Choose the manga folder itself: mokuro-bunko library connect folder --path <folder>".into()),
        );
    }
    if let Err(e) = bunko_store::fs::read_dir(path) {
        return row(
            Verdict::Fail,
            "Library folder",
            format!("{shown} cannot be read ({e})"),
            Some("Give the account Bunko runs as read and write access to the folder (in Docker, set PUID/PGID to its owner).".into()),
        );
    }
    if meta.permissions().readonly() {
        return row(
            Verdict::Warn,
            "Library folder",
            format!("{shown} is reachable and readable, but read-only: OCR results, covers and series info cannot be saved there"),
            Some("Give the account Bunko runs as write access to the folder (in Docker, set PUID/PGID to its owner).".into()),
        );
    }
    row(
        Verdict::Pass,
        "Library folder",
        format!("{shown}: reachable, readable, writable"),
        None,
    )
}

/// Library folders spelled like a per-user name in any case (`history/`, `History/`,
/// `Goals.json/`) that hold archives: 0.8 serves `/mokuro-reader/history` (in every
/// spelling) as each account's reading history, so such a series is out of every
/// reader's reach until it is renamed. One row per folder, naming its spelling. A cloud
/// folder (`cloud_folder`) can have one too, uploaded under 0.7 or by a reader writing
/// to the cloud directly; there it is also the progress user's reading history, which
/// that account may delete from. Only the running server can look at a cloud library
/// (doctor is offline): it logs this once the cloud library is in sync.
pub fn reserved_series_rows(library: &Path, cloud_folder: Option<&str>) -> Vec<Row> {
    let Ok(entries) = bunko_store::fs::read_dir(library) else {
        return Vec::new();
    };
    let mut folders: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| bunko_core::reader_tree::is_per_user_root_name(n))
        .collect();
    folders.sort();
    folders
        .into_iter()
        .filter_map(|name| {
            let dir = library.join(&name);
            let archives = bunko_store::fs::read_dir(&dir)
                .ok()?
                .flatten()
                .filter(|e| {
                    bunko_library::sidecar::is_cbz_name(&e.file_name().to_string_lossy())
                })
                .count();
            (archives > 0).then(|| {
                let volumes = format!("{archives} volume{}", if archives == 1 { "" } else { "s" });
                let reserved = format!(
                    "/mokuro-reader/{}",
                    bunko_core::reader_tree::canonical_per_user_rel(&name).unwrap_or_default()
                );
                match cloud_folder {
                    None => row(
                        Verdict::Warn,
                        "Reserved series name",
                        format!(
                            "the series folder {name}/ ({volumes}) is hidden: 0.8 reserves {reserved} in every spelling for each account's own files"
                        ),
                        Some(format!(
                            "Stop Bunko and rename the series folder {} (e.g. to \"{name} (series)\").",
                            dir.display()
                        )),
                    ),
                    Some(folder) => row(
                        Verdict::Warn,
                        "Reserved series name",
                        format!(
                            "the cloud series folder {name}/ ({volumes}) is hidden: 0.8 reserves {reserved} in every spelling for each account's own files, and in a cloud folder it is the progress user's"
                        ),
                        Some(format!(
                            "Rename {folder}/{name}/ in the cloud (e.g. to \"{name} (series)\") before the progress user's reader syncs its own files there."
                        )),
                    ),
                }
            })
        })
        .collect()
}

/// Names a local library holds in two or more spellings (only a case-sensitive disk can:
/// made outside Bunko, or by a release before 0.5.3), one Warn row per set (a
/// case-variant group, [`bunko_core::fold_groups`]). Bunko reaches one spelling of a
/// name, the byte-smallest; the others are hidden from DAV and the catalog. The whole
/// group is frozen until it is merged by hand: the members, the winner included, the
/// files rule 2 gives their archives (named in the row) and everything inside a member
/// folder are never written, moved, deleted or re-keyed, by a client (409) or by Bunko
/// (no OCR, cover, sweep or adoption). Also the hidden names a case-only rename leaves behind when
/// it is interrupted between its two steps (`.bunko-case-<token>-<name>`), with the
/// rename that finishes it. Walks folders only (no file is read). A remote store merges
/// its own case variants (spec §5.9): not for it.
pub fn case_variant_rows(library: &Path) -> Vec<Row> {
    let mut out = Vec::new();
    let mut todo = vec![String::new()];
    while let Some(rel) = todo.pop() {
        let dir = if rel.is_empty() {
            library.to_path_buf()
        } else {
            library.join(&rel)
        };
        let Ok(entries) = bunko_store::fs::read_dir(&dir) else {
            continue;
        };
        let mut listed: Vec<(String, bool)> = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // Not followed: a symlinked folder is not walked (a link up the tree loops).
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            listed.push((name, is_dir));
        }
        listed.sort();
        let child = |name: &str| {
            if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            }
        };
        for (name, _) in &listed {
            if let Some(rest) = name.strip_prefix(bunko_store::fs::CASE_RENAME_PREFIX) {
                // `<token>-<name>`; a name too long to carry is `<token>` alone.
                let to = rest.split_once('-').map(|(_, to)| to);
                out.push(row(
                    Verdict::Warn,
                    "Interrupted case rename",
                    match to {
                        Some(to) => format!(
                            "{} is hidden: a case-only rename to {to} stopped half-way",
                            child(name)
                        ),
                        None => format!(
                            "{} is hidden: a case-only rename stopped half-way",
                            child(name)
                        ),
                    },
                    Some(match to {
                        Some(to) => format!(
                            "Stop Bunko and rename {} to {}.",
                            dir.join(name).display(),
                            dir.join(to).display()
                        ),
                        None => format!(
                            "Stop Bunko and rename {} back to the name it had.",
                            dir.join(name).display()
                        ),
                    }),
                ));
            }
        }
        let reachable: Vec<&(String, bool)> = listed
            .iter()
            .filter(|(n, _)| {
                !n.starts_with('.')
                    && !(rel.is_empty() && bunko_core::reader_tree::is_per_user_root_name(n))
            })
            .collect();
        let groups = bunko_library::fsutil::fold_groups(
            &dir,
            reachable.iter().map(|(n, is_dir)| (n.as_str(), *is_dir)),
        );
        let losers = groups.hidden();
        for group in groups.groups() {
            let shown = |n: &str| {
                let is_dir = listed.iter().any(|(m, d)| m == n && *d);
                if is_dir {
                    let volumes = bunko_library::compiler::archive_names(&dir.join(n)).len();
                    format!(
                        "{}/ ({volumes} volume{})",
                        child(n),
                        if volumes == 1 { "" } else { "s" }
                    )
                } else {
                    child(n)
                }
            };
            let hidden: Vec<String> = group
                .members
                .iter()
                .filter(|n| **n != group.winner)
                .map(|n| shown(n))
                .collect();
            let files = if group.files.is_empty() {
                String::new()
            } else {
                format!(
                    " (with {})",
                    group
                        .files
                        .iter()
                        .map(|n| child(n))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            out.push(row(
                Verdict::Warn,
                "Case variants",
                format!(
                    "{} is used; hidden until merged: {}. Frozen until then{files}: no upload, rename, delete, OCR or cover touches any of them",
                    shown(&group.winner),
                    hidden.join(", ")
                ),
                Some(format!(
                    "Stop Bunko, move each hidden spelling's volumes (an archive with its sidecars, cover and layers) into {} (or rename them apart), then rename their database rows and corrections (MIGRATING-0.7.md, \"Library paths are case-insensitive\").",
                    dir.join(&group.winner).display()
                )),
            ));
        }
        for (name, is_dir) in reachable {
            if *is_dir && !losers.contains(name) {
                todo.push(child(name));
            }
        }
    }
    out
}

/// How the volume files of a local library read (sidecar names rule 2, one fold), for
/// the admin: nothing here is refused or changed, every name keeps working.
///
/// * "Released readers read these differently": a listed file rule 2 gives a volume
///   that Mokuro Reader up to 1.12 does not see at all (Info: `STRASSE.mokuro` beside
///   `Straße.cbz`, a name whose volume-file suffix only its fold shows; up to 1.10 an NFD
///   `Café.mokuro` beside an NFC `Café.cbz`; 1.11 and 1.12 a layer id not in lowercase,
///   `V.GCV.mokuro`), or shows as a layer of another archive (Warn: a crafted or
///   hand-made nested archive, `STRASSE.fix.cbz` beside `Straße.cbz`; renaming that
///   archive clears it)
///   ([`bunko_core::sidecar_names::legacy::released_differences`]).
/// * "Volume files spelled unlike their archive": a listed sidecar, cover, no-cover
///   marker or layer that rule 2 gives an archive whose stem it spells otherwise
///   (`vol 1.mokuro` beside `Vol 1.cbz`), with the case-only rename that spells it
///   alike (Info).
///
/// A frozen fold group's files are its own row's. Walks folders only (no file is read).
pub fn name_reading_rows(library: &Path) -> Vec<Row> {
    use bunko_core::sidecar_names::legacy::{DiffKind, Reading, released_differences};
    use bunko_core::sidecar_names::{Folder, VolumeFile, split_layer, strip_suffix_folded};
    let mut out = Vec::new();
    let mut todo = vec![String::new()];
    while let Some(rel) = todo.pop() {
        let dir = if rel.is_empty() {
            library.to_path_buf()
        } else {
            library.join(&rel)
        };
        let Ok(entries) = bunko_store::fs::read_dir(&dir) else {
            continue;
        };
        let mut listed: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                Some((name, e.file_type().is_ok_and(|t| t.is_dir())))
            })
            .filter(|(n, _)| {
                !n.starts_with('.')
                    && !(rel.is_empty() && bunko_core::reader_tree::is_per_user_root_name(n))
            })
            .collect();
        listed.sort();
        let child = |name: &str| {
            if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            }
        };
        let groups = bunko_library::fsutil::fold_groups(
            &dir,
            listed.iter().map(|(n, is_dir)| (n.as_str(), *is_dir)),
        );
        let files: Vec<&str> = listed
            .iter()
            .filter(|(n, is_dir)| !is_dir && !groups.is_frozen(n))
            .map(|(n, _)| n.as_str())
            .collect();
        let mut reported: std::collections::HashSet<&str> = Default::default();
        let reads = |r: &Reading<'_>| match r {
            Reading::Primary { archive } => format!("the OCR file of {}", child(archive)),
            Reading::Layer { archive, id } => format!("layer {id} of {}", child(archive)),
            Reading::Orphan => "no volume's file".to_string(),
        };
        for diff in released_differences(&files) {
            reported.insert(diff.name);
            let path = dir.join(diff.name);
            out.push(match diff.kind() {
                DiffKind::Unseen => row(
                    Verdict::Info,
                    "Released readers read these differently",
                    format!(
                        "{} is {} (sidecar names rule 2, one fold), but Mokuro Reader {} do not see it",
                        child(diff.name),
                        reads(&diff.rule2),
                        diff.readers
                    ),
                    respelled(&files, diff.name).map(|to| {
                        format!(
                            "Optional: rename {} to {} (a case-only rename) so released readers see it too.",
                            path.display(),
                            dir.join(to).display()
                        )
                    }),
                ),
                DiffKind::Misread => row(
                    Verdict::Warn,
                    "Released readers read these differently",
                    format!(
                        "{} is {} (sidecar names rule 2, one fold), but Mokuro Reader {} show it as {}",
                        child(diff.name),
                        reads(&diff.rule2),
                        diff.readers,
                        reads(&diff.released)
                    ),
                    match &diff.rule2 {
                        Reading::Primary { archive } | Reading::Layer { archive, .. } => {
                            Some(format!(
                                "Rename {} (with its sidecars, cover and layers) so its name no longer reads as another volume's layer.",
                                dir.join(archive).display()
                            ))
                        }
                        Reading::Orphan => None,
                    },
                ),
            });
        }
        // An archive, cover or no-cover marker whose suffix only the fold shows
        // (`V.cb\u{200B}z`): released readers match those on the lowercase (an OCR
        // file's reading is the diff above).
        let unseen_suffix = |name: &str| {
            use bunko_core::sidecar_names::{Suffix, suffix_of};
            suffix_of(name).is_some_and(|suffix| {
                !matches!(suffix, Suffix::Mokuro | Suffix::MokuroGz)
                    && !name.to_lowercase().ends_with(suffix.as_str())
            })
        };
        for name in &files {
            if !reported.contains(name) && unseen_suffix(name) {
                reported.insert(name);
                out.push(row(
                    Verdict::Info,
                    "Released readers read these differently",
                    format!(
                        "{} ends in a volume file suffix only once folded: Bunko reads it by its fold, but Mokuro Reader 1.12 and earlier do not see it as a volume file",
                        child(name)
                    ),
                    Some(format!(
                        "Optional: rename {} so its suffix is spelled out.",
                        dir.join(name).display()
                    )),
                ));
            }
        }
        let folder = Folder::new(&files);
        for archive in &files {
            let Some(stem) = bunko_core::sidecar_names::cbz_stem(archive) else {
                continue;
            };
            for (name, file) in folder.volume_files(archive) {
                if reported.contains(name) {
                    continue;
                }
                let (raw_stem, to) = match &file {
                    VolumeFile::Layer { id, gz } => (
                        split_layer(name).map(|(s, _, _)| s),
                        format!("{stem}.{id}.mokuro{}", if *gz { ".gz" } else { "" }),
                    ),
                    VolumeFile::Primary { gz } => {
                        let suffix = if *gz { ".mokuro.gz" } else { ".mokuro" };
                        (strip_suffix_folded(name, suffix), format!("{stem}{suffix}"))
                    }
                    VolumeFile::Cover => {
                        (strip_suffix_folded(name, ".webp"), format!("{stem}.webp"))
                    }
                    VolumeFile::NoCover => (
                        strip_suffix_folded(name, ".nocover"),
                        format!("{stem}.nocover"),
                    ),
                };
                if raw_stem.is_none_or(|s| s == stem) || files.contains(&to.as_str()) {
                    continue;
                }
                out.push(row(
                    Verdict::Info,
                    "Volume files spelled unlike their archive",
                    format!(
                        "{} is a file of {} (sidecar names rule 2, one fold), spelled otherwise",
                        child(name),
                        child(archive)
                    ),
                    Some(format!(
                        "Optional: rename {} to {} (a case-only rename).",
                        dir.join(name).display(),
                        dir.join(&to).display()
                    )),
                ));
            }
        }
        for (name, is_dir) in &listed {
            if *is_dir && !groups.is_hidden(name) {
                todo.push(child(name));
            }
        }
    }
    out
}

/// The spelling an unseen `.mokuro` (primary or layer) of `files` takes to be seen by
/// released readers too: its archive's stem, the id folded; `None` when that name is
/// listed already (two files would be one).
fn respelled(files: &[&str], name: &str) -> Option<String> {
    use bunko_core::sidecar_names::{Folder, VolumeFile, cbz_stem};
    let folder = Folder::new(files);
    let archive = folder.display_archive(name)?;
    let stem = cbz_stem(archive)?;
    let to = folder
        .volume_files(archive)
        .into_iter()
        .find(|(n, _)| *n == name)
        .map(|(_, file)| match file {
            VolumeFile::Primary { gz } => format!("{stem}.mokuro{}", if gz { ".gz" } else { "" }),
            VolumeFile::Layer { id, gz } => {
                format!("{stem}.{id}.mokuro{}", if gz { ".gz" } else { "" })
            }
            VolumeFile::Cover => format!("{stem}.webp"),
            VolumeFile::NoCover => format!("{stem}.nocover"),
        })?;
    (to != name && !files.contains(&to.as_str())).then_some(to)
}

/// "Series owner records merged by the rekey": the records the database's rekey to
/// the one fold ([`bunko_db::series_owner_merges_at`], read-only) dropped for a later
/// one of the same series (`STRASSE/` and `Straße/`), or together with it, one Warn row
/// each.
pub fn series_owner_merge_rows(database: &Path) -> Vec<Row> {
    let merges = match bunko_db::series_owner_merges_at(database) {
        Ok(m) => m,
        Err(e) => {
            tracing::debug!("series owner merges: {e}");
            return Vec::new();
        }
    };
    merge_rows(merges)
}

fn merge_rows(merges: Vec<bunko_db::SeriesOwnerMerge>) -> Vec<Row> {
    merges
        .into_iter()
        .map(|m| {
            let (outcome, hint) = if m.kept {
                (
                    format!("the later record is kept, {} owns both", m.latest_owner),
                    format!(
                        "Nothing to do if {} should keep it: the two spellings are one series, and the kept record decides who may add to it ({} keeps their own volumes either way).",
                        m.latest_owner, m.owner
                    ),
                )
            } else {
                (
                    "neither record is kept, the series has no owner".to_string(),
                    "Nothing to do if the series may be shared: each account keeps its own volumes, and every uploader may add to it.".to_string(),
                )
            };
            row(
                Verdict::Warn,
                "Series owner records merged by the rekey",
                format!(
                    "{}/ (owned by {}) is one series with {}/ (owned by {}) under the one filename fold: {outcome}",
                    m.folder_name, m.owner, m.latest_folder, m.latest_owner
                ),
                Some(hint),
            )
        })
        .collect()
}

/// `storage.library.spool_gb` against 2 × lanes × the largest archive (the biggest one
/// spooled here so far, at least [`DEFAULT_LARGEST_ARCHIVE`]).
fn spool_row(
    config: &Config,
    store_dir: Option<&Path>,
    live: Option<&Sizing>,
    probe: &dyn DiskSpace,
) -> Row {
    let lanes = u64::from(config.ocr.concurrency.max(1));
    let largest = store_dir
        .map(|d| largest_file(&d.join("spool")))
        .unwrap_or(0)
        .max(DEFAULT_LARGEST_ARCHIVE);
    let need = 2 * lanes * largest;
    let gib = |n: u64| format!("{:.1} GiB", n as f64 / f64::from(1u32 << 30));
    let needs = format!(
        "needs at least {}: 2 × {lanes} lane{} × {} largest archive",
        gib(need),
        if lanes == 1 { "" } else { "s" },
        gib(largest)
    );
    let (have, setting) = match (config.storage.library.spool_gb, live.and_then(|l| l.spool)) {
        (Some(g), _) => (u64::from(g) << 30, format!("spool_gb {g}")),
        // Not set: the running server's, sized when it started.
        (None, Some(b)) => (b, format!("spool {} (sized at start)", gib(b))),
        // Not set: the store sizes it to the disk it is on.
        (None, None) => match store_disk(config, store_dir, probe) {
            Ok(s) if s.total >= bunko_remote::room::SIZED_MIN => {
                let b = bunko_remote::room::Budgets::resolve(Default::default(), Some(s.total));
                (
                    b.spool,
                    format!("spool {} (sized to the disk)", gib(b.spool)),
                )
            }
            r => {
                let why = r.map_or_else(|e| e, |s| format!("its size reads as {} bytes", s.total));
                return row(
                    Verdict::Warn,
                    "Spool",
                    format!(
                        "sized to the disk, which cannot be read ({why}): a server that started while it could be read keeps the size it found then, otherwise it is {} ({needs})",
                        gib(bunko_remote::room::SPOOL_DEFAULT)
                    ),
                    None,
                );
            }
        },
    };
    let detail = format!("{setting} ({needs})");
    if have >= need {
        row(Verdict::Pass, "Spool", detail, None)
    } else {
        row(
            Verdict::Warn,
            "Spool",
            detail,
            Some(format!(
                "Raise storage.library.spool_gb to {} or more: OCR waits for spool room otherwise.",
                // The former default reads as "sized to the disk": the step above it.
                bunko_core::config::settable(
                    "spool_gb",
                    u32::try_from(need.div_ceil(1 << 30)).unwrap_or(u32::MAX)
                )
            )),
        )
    }
}

/// The disk the store is on, measured at the store's folder; at `storage.base_path`
/// only while there is no store folder yet. `Err`: why it cannot be read.
fn store_disk(
    config: &Config,
    store_dir: Option<&Path>,
    probe: &dyn bunko_remote::disk::DiskSpace,
) -> Result<bunko_remote::disk::Space, String> {
    let at = match store_dir {
        Some(d)
            if !matches!(bunko_store::fs::symlink_metadata(d),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
        {
            d
        }
        _ => config.storage.base_path.as_path(),
    };
    probe
        .space(at)
        .map_err(|e| format!("{}: {e}", at.display()))
}

/// The disk under the store's folder (else under `storage.base_path`): its free space
/// against the floor Bunko keeps, and the budgets against its size.
fn disk_row(
    config: &Config,
    store_dir: Option<&Path>,
    live: Option<&Sizing>,
    probe: &dyn DiskSpace,
) -> Row {
    let space = store_disk(config, store_dir, probe);
    let used = store_dir.map_or(0, dir_bytes);
    disk_verdict(
        space,
        super::explicit_budgets(&config.storage.library),
        used,
        live,
    )
}

/// [`disk_row`] for a reading of the disk (`Err`: why it cannot be read) and the
/// bytes the store's folder holds.
fn disk_verdict(
    space: Result<bunko_remote::disk::Space, String>,
    e: bunko_remote::room::Explicit,
    used: u64,
    live: Option<&Sizing>,
) -> Row {
    let h = super::human_bytes;
    let s = match space {
        Ok(s) if s.total >= bunko_remote::room::SIZED_MIN => s,
        r => {
            let why = r.map_or_else(|e| e, |s| format!("its size reads as {} bytes", s.total));
            // The running server's sizing when known; else both possibilities.
            let budgets = match live {
                Some(l) => super::unknown_disk_text(l.sized_to),
                None => "a server that started while it could be read keeps the budgets it sized then, otherwise the library budgets not set in the config are their former defaults; no free space is kept meanwhile".to_string(),
            };
            return row(
                Verdict::Warn,
                "Disk",
                format!(
                    "the size and free space of the disk under Bunko's data cannot be read ({why}): {budgets}"
                ),
                None,
            );
        }
    };
    let b = bunko_remote::room::Budgets::resolve(e, Some(s.total));
    let detail = format!(
        "{} free of {} (Bunko keeps {} free); the library's data here: {}; budgets: small files {}, archives {}, archive directories {}, uploads {}",
        h(s.available),
        h(s.total),
        h(b.floor),
        h(used),
        h(b.cache),
        h(b.spool),
        h(b.zipdir),
        h(b.outbox_max),
    );
    let sum = b.cache + b.spool + b.zipdir + b.outbox_max + b.floor;
    if s.available < b.floor {
        row(
            Verdict::Warn,
            "Disk",
            detail,
            Some(
                "Free space on this disk: under the floor Bunko deletes cached archives, then cached small files, before it writes; what does not fit is served without caching, new OCR work waits and Bunko refuses uploads."
                    .into(),
            ),
        )
    } else if sum > s.total {
        row(
            Verdict::Warn,
            "Disk",
            detail,
            Some(format!(
                "The library budgets set in the config add up to {}, more than this disk: lower storage.library cache_mb, spool_gb or outbox_max_gb, or remove them so Bunko sizes them to the disk.",
                h(sum)
            )),
        )
    } else {
        row(Verdict::Pass, "Disk", detail, None)
    }
}

/// The bytes under `dir`.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = bunko_store::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match bunko_store::fs::symlink_metadata(e.path()) {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn largest_file(dir: &Path) -> u64 {
    let Ok(rd) = bunko_store::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| bunko_store::fs::metadata(e.path()).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
}

/// How `<cloud>/credentials.json` is protected: sealed with `MOKURO_SECRETS_KEY`, or
/// mode 0600 in a 0700 directory. Nothing when there is no file.
pub fn credentials_row(cloud: &Path) -> Option<Row> {
    let path = cloud.join(bunko_remote::auth::credentials::FILE_NAME);
    let text = bunko_store::fs::read_to_string(&path).ok()?;
    let sealed_file = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .is_some_and(|v| v.get("sealed").is_some());
    let key = bunko_remote::auth::SecretKey::from_env();
    match (&key, sealed_file) {
        (Err(e), _) => {
            return Some(row(
                Verdict::Fail,
                "Credentials",
                e.to_string(),
                Some(
                    "MOKURO_SECRETS_KEY must be 32 random bytes in base64: openssl rand -base64 32"
                        .into(),
                ),
            ));
        }
        (Ok(None), true) => {
            return Some(row(
                Verdict::Fail,
                "Credentials",
                format!("{} is sealed, and MOKURO_SECRETS_KEY is not set", path.display()),
                Some("Set MOKURO_SECRETS_KEY (or MOKURO_SECRETS_KEY_FILE) to the key it was sealed with.".into()),
            ));
        }
        (Ok(Some(k)), true) => {
            return Some(
                match bunko_remote::auth::CredentialStore::open_with_key(cloud, Some(k.clone())) {
                    Ok(_) => row(
                        Verdict::Pass,
                        "Credentials",
                        format!("{} is sealed (ChaCha20-Poly1305)", path.display()),
                        None,
                    ),
                    Err(e) => row(Verdict::Fail, "Credentials", e.to_string(), None),
                },
            );
        }
        _ => {}
    }
    let sealing = matches!(key, Ok(Some(_)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // unmounted: the credentials file's own mode bits.
        #[allow(clippy::disallowed_methods)]
        let modes = (
            std::fs::metadata(&path).map(|m| m.permissions().mode() & 0o777),
            std::fs::metadata(cloud).map(|m| m.permissions().mode() & 0o777),
        );
        if let (Ok(file), Ok(dir)) = modes {
            let private = file & 0o077 == 0 && dir & 0o077 == 0;
            let note = if sealing {
                " (MOKURO_SECRETS_KEY is set: the next write seals it)"
            } else {
                ""
            };
            return Some(if private {
                row(
                    Verdict::Pass,
                    "Credentials",
                    format!(
                        "{} is private (mode {file:o}, folder {dir:o}){note}",
                        path.display()
                    ),
                    None,
                )
            } else {
                row(
                    Verdict::Warn,
                    "Credentials",
                    format!(
                        "{} can be read by other users (mode {file:o}, folder {dir:o})",
                        path.display()
                    ),
                    Some(format!(
                        "chmod 600 {} && chmod 700 {} (or set MOKURO_SECRETS_KEY to seal it)",
                        path.display(),
                        cloud.display()
                    )),
                )
            });
        }
        None
    }
    #[cfg(not(unix))]
    {
        Some(row(
            if sealing {
                Verdict::Pass
            } else {
                Verdict::Info
            },
            "Credentials",
            format!(
                "{} is protected by your profile's permissions{}",
                path.display(),
                if sealing {
                    " (MOKURO_SECRETS_KEY is set: the next write seals it)"
                } else {
                    ""
                }
            ),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloud_config(dir: &Path, b: LibraryBackend) -> Config {
        let mut c = Config::default();
        c.storage.base_path = dir.to_path_buf();
        c.storage.library.backend = b;
        c
    }

    #[test]
    fn a_folder_library_names_its_folder_and_checks_it() {
        let dir = tempfile::tempdir().unwrap();
        let manga = dir.path().join("manga");
        bunko_store::fs::create_dir_all(manga.join("history")).unwrap();
        bunko_store::fs::write(manga.join("history/Vol 1.cbz"), "x").unwrap();
        let mut c = cloud_config(&dir.path().join("bunko"), LibraryBackend::Folder);
        // No path: not connected, with the CLI fix.
        let rows = checks(&c);
        assert_eq!(rows[0].verdict, Verdict::Fail, "{rows:?}");
        assert!(
            rows[0]
                .hint
                .as_deref()
                .unwrap()
                .contains("library connect folder --path")
        );
        c.storage.library.path = Some(manga.clone());
        let rows = checks(&c);
        assert_eq!(rows[0].verdict, Verdict::Pass, "{rows:?}");
        assert!(
            rows[0]
                .detail
                .starts_with(&format!("a local folder, {} (store ", manga.display())),
            "{}",
            rows[0].detail
        );
        let access = rows.iter().find(|r| r.label == "Library folder").unwrap();
        assert_eq!(access.verdict, Verdict::Pass, "{access:?}");
        assert!(access.detail.contains("reachable, readable, writable"));
        assert!(
            rows.iter().any(|r| r.label == "Reserved series name"),
            "{rows:?}"
        );
        // Gone with its parent: cannot be reached.
        c.storage.library.path = Some(dir.path().join("gone/manga"));
        let rows = checks(&c);
        let access = rows.iter().find(|r| r.label == "Library folder").unwrap();
        assert_eq!(access.verdict, Verdict::Fail, "{access:?}");
        assert!(access.detail.contains("cannot be reached"));
        // Inside Bunko's own folder: refused, with why.
        c.storage.library.path = Some(dir.path().join("bunko/cloud"));
        let rows = checks(&c);
        assert_eq!(rows[0].verdict, Verdict::Fail);
        assert!(
            rows[0].detail.contains("Bunko's own folder"),
            "{}",
            rows[0].detail
        );
    }

    #[test]
    fn a_drive_library_without_a_sign_in_fails_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let c = cloud_config(dir.path(), LibraryBackend::GDrive);
        let rows = checks(&c);
        assert_eq!(rows[0].verdict, Verdict::Fail);
        assert!(
            rows[0]
                .hint
                .as_deref()
                .unwrap()
                .contains("library connect gdrive")
        );
        let pairing = rows.iter().find(|r| r.label == "Google pairing").unwrap();
        assert_eq!(pairing.verdict, Verdict::Pass);
        assert!(pairing.detail.contains("reader.mokuro.app"));
    }

    /// D25: a configured pairing other than the sign-in's is named, both of them.
    #[test]
    fn a_pairing_change_names_both_pairings() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::GDrive);
        let cloud = c.storage.layout().cloud_dir();
        let creds = bunko_remote::auth::CredentialStore::open(&cloud).unwrap();
        let id = crate::storage::store_id("gdrive", "release", "acct", "mokuro-reader");
        creds
            .put(
                &id,
                bunko_remote::auth::StoredCredential {
                    provider: "gdrive".into(),
                    account_id: Some("acct".into()),
                    client_id: Some(bunko_remote::auth::clients::RELEASE_DEVICE_CLIENT_ID.into()),
                    refresh_token: Some("rt-secret".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            checks(&c).iter().all(|r| r.verdict != Verdict::Fail),
            "{:?}",
            checks(&c)
        );
        c.storage.library.google_project = bunko_core::config::GoogleProject::Beta;
        let rows = checks(&c);
        let p = rows.iter().find(|r| r.label == "Google pairing").unwrap();
        assert_eq!(p.verdict, Verdict::Fail);
        assert!(
            p.detail.contains("Mokuro Reader beta") && p.detail.contains("reader.mokuro.app"),
            "{}",
            p.detail
        );
        let all = format!("{rows:?}");
        assert!(!all.contains("rt-secret"), "{all}");
    }

    /// 0.8 serves `/mokuro-reader/history` as each account's reading history, so a
    /// library series of that exact name can no longer be reached: named, with the fix.
    #[test]
    fn a_local_series_named_history_is_reported() {
        let reserved = |c: &Config| -> Vec<Row> {
            checks(c)
                .into_iter()
                .filter(|r| r.label == "Reserved series name")
                .collect()
        };
        // `History/` is the reserved name too: reported, by its own spelling.
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.storage.base_path = dir.path().to_path_buf();
        let library = c.storage.layout().library();
        bunko_store::fs::create_dir_all(library.join("History")).unwrap();
        bunko_store::fs::write(library.join("History/v.cbz"), "x").unwrap();
        let rows = reserved(&c);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].verdict, Verdict::Warn);
        assert!(
            rows[0].detail.contains("/mokuro-reader/history"),
            "{rows:?}"
        );
        assert!(rows[0].detail.contains("History/"), "{rows:?}");
        assert!(
            rows[0].hint.as_deref().unwrap().contains("rename"),
            "{rows:?}"
        );

        // In a fresh library: an empty `history/` passes, one holding an archive does not.
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.storage.base_path = dir.path().to_path_buf();
        let library = c.storage.layout().library();
        bunko_store::fs::create_dir_all(library.join("history")).unwrap();
        assert!(checks(&c).iter().all(|r| r.verdict == Verdict::Pass));
        bunko_store::fs::write(library.join("history/Vol 1.CBZ"), "x").unwrap();
        let rows = reserved(&c);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].verdict, Verdict::Warn);
        assert!(
            rows[0].detail.contains("/mokuro-reader/history"),
            "{rows:?}"
        );
        assert!(
            rows[0].hint.as_deref().unwrap().contains("rename"),
            "{rows:?}"
        );
    }

    /// Case variants (a case-sensitive disk only) are named with the spelling Bunko
    /// uses; an interrupted case-only rename is named with the rename that finishes it.
    /// The fixture writes the winner (byte-smallest) first, so a case-insensitive host
    /// holds one spelling and passes.
    #[test]
    fn case_variants_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.storage.base_path = dir.path().to_path_buf();
        let library = c.storage.layout().library();
        bunko_store::fs::create_dir_all(library.join("Kingdom")).unwrap();
        bunko_store::fs::write(library.join("Kingdom/a.cbz"), "x").unwrap();
        let _ = bunko_store::fs::create_dir(library.join("kingdom"));
        bunko_store::fs::write(library.join("kingdom/b.cbz"), "x").unwrap();
        let two = bunko_store::fs::read_dir(&library)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().eq_ignore_ascii_case("kingdom"))
            .count()
            == 2;
        let rows: Vec<Row> = checks(&c)
            .into_iter()
            .filter(|r| r.label == "Case variants")
            .collect();
        if two {
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].verdict, Verdict::Warn);
            assert!(
                rows[0].detail.starts_with("Kingdom/ (1 volume) is used"),
                "{rows:?}"
            );
            assert!(rows[0].detail.contains("kingdom/ (1 volume)"), "{rows:?}");
        } else {
            assert!(rows.is_empty(), "{rows:?}");
        }

        bunko_store::fs::create_dir_all(library.join("S")).unwrap();
        bunko_store::fs::write(library.join("S/.bunko-case-1a2b-V.cbz"), "x").unwrap();
        let rows: Vec<Row> = case_variant_rows(&library)
            .into_iter()
            .filter(|r| r.label == "Interrupted case rename")
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0].hint.as_deref().unwrap().contains("V.cbz"),
            "{rows:?}"
        );
    }

    /// The dispute and tie sections are gone with rule v1 (rule 2 decides on the one
    /// fold: nothing is ambiguous). What doctor reports instead decides nothing: the
    /// files released readers (1.12 and earlier) read otherwise, unseen (Info, with the
    /// respelling that makes them seen) or misread as another archive's layer (Warn,
    /// naming the archive to rename), and the volume files spelled unlike their archive.
    #[test]
    fn released_readers_and_spellings_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        bunko_store::fs::create_dir_all(library.join("S")).unwrap();
        for name in [
            "V.cbz",
            "V.mokuro",
            "V.webp",
            "V.GCV.mokuro",
            "Stra\u{df}e.cbz",
            "STRASSE.mokuro",
            "W.cbz",
            "W.mo\u{212A}uro",
            "X.cb\u{200B}z",
            "Caf\u{e9}.cbz",
            "Cafe\u{301}.fix.cbz",
            "Caf\u{e9}.fix.mokuro",
            "Vol 1.cbz",
            "vol 1.mokuro",
            "Y.cura\u{200B}ted.cbz",
            "Notes.txt",
        ] {
            bunko_store::fs::write(library.join("S").join(name), "x").unwrap();
        }
        let rows = case_variant_rows(&library);
        assert!(
            rows.iter()
                .all(|r| !r.label.contains("Ambiguous") && r.label != "Case variants"),
            "{rows:?}"
        );
        let rows = name_reading_rows(&library);
        let find = |label: &str, name: &str| {
            rows.iter()
                .filter(|r| r.label == label && r.detail.starts_with(&format!("S/{name} ")))
                .collect::<Vec<_>>()
        };
        let released = "Released readers read these differently";
        let unseen = find(released, "STRASSE.mokuro");
        assert_eq!(unseen.len(), 1, "{rows:?}");
        assert_eq!(unseen[0].verdict, Verdict::Info);
        assert!(
            unseen[0]
                .detail
                .contains("the OCR file of S/Stra\u{df}e.cbz")
                && unseen[0].detail.contains("Reader 1.12 and earlier"),
            "{unseen:?}"
        );
        assert!(
            unseen[0]
                .hint
                .as_deref()
                .unwrap()
                .contains("Stra\u{df}e.mokuro"),
            "{unseen:?}"
        );
        let misread = find(released, "Caf\u{e9}.fix.mokuro");
        assert_eq!(misread.len(), 1, "{rows:?}");
        assert_eq!(misread[0].verdict, Verdict::Warn);
        assert!(
            misread[0].detail.contains("layer fix of S/Caf\u{e9}.cbz"),
            "{misread:?}"
        );
        assert!(
            misread[0]
                .hint
                .as_deref()
                .unwrap()
                .contains("Cafe\u{301}.fix.cbz"),
            "{misread:?}"
        );
        // A layer id as written: only 1.11 and 1.12 ask for it in lowercase.
        let id = find(released, "V.GCV.mokuro");
        assert_eq!(id.len(), 1, "{rows:?}");
        assert_eq!(id[0].verdict, Verdict::Info);
        assert!(id[0].detail.contains("Reader 1.11 and 1.12"), "{id:?}");
        assert!(
            id[0].hint.as_deref().unwrap().contains("V.gcv.mokuro"),
            "{id:?}"
        );
        let suffix = find(released, "X.cb\u{200B}z");
        assert_eq!(suffix.len(), 1, "{rows:?}");
        assert_eq!(suffix[0].verdict, Verdict::Info);
        let spelled = find("Volume files spelled unlike their archive", "vol 1.mokuro");
        assert_eq!(spelled.len(), 1, "{rows:?}");
        assert!(
            spelled[0].hint.as_deref().unwrap().contains("Vol 1.mokuro"),
            "{spelled:?}"
        );
        // Released readers read these as Bunko does: no row.
        for name in ["V.mokuro", "V.webp", "W.mo\u{212A}uro", "Notes.txt"] {
            assert!(
                rows.iter()
                    .all(|r| !r.detail.starts_with(&format!("S/{name} "))),
                "{name}: {rows:?}"
            );
        }
        assert_eq!(rows.len(), 5, "{rows:?}");
    }

    /// The series owner records the database's rekey merged are reported for every kind
    /// of library: the database is on this computer whatever holds the volumes.
    #[test]
    fn series_owner_merges_are_reported_for_every_library() {
        for backend in [
            LibraryBackend::Local,
            LibraryBackend::Folder,
            LibraryBackend::GDrive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let c = cloud_config(dir.path(), backend);
            let path = c.storage.layout().database();
            bunko_store::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let db = bunko_db::Database::open(&path).unwrap();
            db.with_writer_connection(|conn| {
                conn.execute_batch(
                    "INSERT INTO series_folder_owners VALUES \
                     ('strasse', 'STRASSE', 'bob', '2026-01-01 00:00:00'), \
                     ('stra\u{df}e', 'Stra\u{df}e', 'alice', '2026-01-02 00:00:00')",
                )
            })
            .unwrap();
            drop(db);
            drop(bunko_db::Database::open(&path).unwrap());
            let merged = "STRASSE/ (owned by bob) is one series with Stra\u{df}e/";
            let rows = checks(&c);
            assert_eq!(
                rows.iter().filter(|r| r.detail.starts_with(merged)).count(),
                1,
                "{backend:?}: {rows:?}"
            );
        }
    }

    /// Read-only, from a database or none.
    #[test]
    fn series_owner_merges_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mokuro.db");
        assert!(series_owner_merge_rows(&path).is_empty());
        let db = bunko_db::Database::open(&path).unwrap();
        db.record_series_folder_owner("Dr Stone", "alice").unwrap();
        drop(db);
        assert!(series_owner_merge_rows(&path).is_empty());
        let merge = |folder: &str, latest: &str, kept| bunko_db::SeriesOwnerMerge {
            folder_name: folder.into(),
            owner: "alice".into(),
            latest_folder: latest.into(),
            latest_owner: "bob".into(),
            kept,
        };
        let rows = merge_rows(vec![
            merge("Stra\u{df}e", "STRASSE", true),
            merge("Wei\u{df} Kreuz", "WEISS  KREUZ", false),
        ]);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.verdict == Verdict::Warn));
        assert_eq!(
            rows[0].detail,
            "Stra\u{df}e/ (owned by alice) is one series with STRASSE/ (owned by bob) under the one filename fold: the later record is kept, bob owns both"
        );
        assert_eq!(
            rows[1].detail,
            "Wei\u{df} Kreuz/ (owned by alice) is one series with WEISS  KREUZ/ (owned by bob) under the one filename fold: neither record is kept, the series has no owner"
        );
    }

    /// A cloud folder can hold a `history/` series too (uploaded under 0.7, or by a
    /// reader writing to the cloud directly). Hidden the same way, and worse: it is the
    /// progress user's reading history now, which that account may delete from. Named
    /// with the folder to rename it in.
    #[test]
    fn a_cloud_series_named_history_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        bunko_store::fs::create_dir_all(library.join("history")).unwrap();
        bunko_store::fs::write(library.join("history/Vol 1.cbz"), "x").unwrap();
        let r = reserved_series_rows(&library, Some("mokuro-reader"))
            .pop()
            .expect("reported");
        assert_eq!(r.verdict, Verdict::Warn);
        assert!(r.detail.contains("progress user"), "{}", r.detail);
        let hint = r.hint.unwrap();
        assert!(hint.contains("mokuro-reader/history/"), "{hint}");
        assert!(!hint.contains(&*library.to_string_lossy()), "{hint}");
    }

    #[test]
    fn the_disk_row_warns_under_the_floor_and_for_budgets_larger_than_the_disk() {
        use bunko_remote::disk::Space;
        use bunko_remote::room::Explicit;
        const GB: u64 = 1_000_000_000;
        let ten = |available| {
            Ok(Space {
                total: 10 * GB,
                available,
            })
        };
        let r = disk_verdict(ten(5 * GB), Explicit::default(), 1 << 30, None);
        assert_eq!(r.verdict, Verdict::Pass, "{r:?}");
        assert!(
            r.detail.contains("Bunko keeps 476.8 MiB free"),
            "{}",
            r.detail
        );
        let r = disk_verdict(ten(GB / 4), Explicit::default(), 0, None);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(
            r.hint.as_deref().unwrap().contains("refuses uploads"),
            "{r:?}"
        );
        let set = Explicit {
            spool: Some(8 << 30),
            ..Explicit::default()
        };
        let r = disk_verdict(ten(5 * GB), set, 0, None);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.hint.as_deref().unwrap().contains("spool_gb"), "{r:?}");
        let r = disk_verdict(Err("denied".into()), Explicit::default(), 0, None);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.detail.contains("(denied)"), "{r:?}");
        assert!(!r.detail.contains("Bunko keeps"), "no floor figure: {r:?}");
        // A size of 0 is an unreadable disk, not a full one.
        let zero = Ok(Space {
            total: 0,
            available: 0,
        });
        let r = disk_verdict(zero, Explicit::default(), 0, None);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.detail.contains("cannot be read"), "{r:?}");
        // No free space on a disk of known size is a full one: under the floor.
        let r = disk_verdict(ten(0), Explicit::default(), 0, None);
        assert!(
            r.hint.as_deref().unwrap().contains("refuses uploads"),
            "{r:?}"
        );
    }

    /// The store's folder exists but its disk cannot be read: that is the verdict,
    /// even when the folder above it can be read. Without a store folder yet, the
    /// base folder is measured.
    #[test]
    fn the_disk_row_reports_an_unreadable_store_folder() {
        use bunko_remote::disk::{DiskSpace, Space};
        struct OnlyBase(std::path::PathBuf);
        impl DiskSpace for OnlyBase {
            fn space(&self, d: &Path) -> std::io::Result<Space> {
                if d == self.0 {
                    Ok(Space {
                        total: 1 << 40,
                        available: 1 << 39,
                    })
                } else {
                    Err(std::io::Error::other("permission denied"))
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let c = cloud_config(dir.path(), LibraryBackend::WebDav);
        let probe = OnlyBase(c.storage.base_path.clone());
        let store = dir.path().join("store");
        bunko_store::fs::create_dir_all(&store).unwrap();
        let r = disk_verdict(
            store_disk(&c, Some(&store), &probe),
            Default::default(),
            0,
            None,
        );
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.detail.contains("permission denied"), "{r:?}");
        let missing = dir.path().join("not-yet");
        let r = disk_verdict(
            store_disk(&c, Some(&missing), &probe),
            Default::default(),
            0,
            None,
        );
        assert_eq!(r.verdict, Verdict::Pass, "{r:?}");
    }

    /// A server sized its budgets to a 10 GB disk at start, and the disk cannot be read
    /// while doctor runs: both rows use the server's sizing (its spool, not the former
    /// 4 GiB default); without it they claim neither.
    #[test]
    fn a_disk_unreadable_after_start_is_judged_by_the_running_servers_sizing() {
        use bunko_remote::disk::Space;
        struct Unreadable;
        impl DiskSpace for Unreadable {
            fn space(&self, _: &Path) -> std::io::Result<Space> {
                Err(std::io::Error::other("not reported"))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::WebDav);
        c.ocr.concurrency = 2;
        let live = super::Sizing::from_status(&serde_json::json!({"disk": {
            "sized_to_bytes": 10_000_000_000u64,
            "parts": {"spool": {"bytes": 0, "budget_bytes": 1_500_000_000u64}},
        }}))
        .unwrap();
        let spool = spool_row(&c, None, Some(&live), &Unreadable);
        assert_eq!(spool.verdict, Verdict::Warn, "1.4 GiB < 2 GiB: {spool:?}");
        assert!(
            spool.detail.contains("spool 1.4 GiB (sized at start)"),
            "{spool:?}"
        );
        let disk = disk_row(&c, None, Some(&live), &Unreadable);
        assert_eq!(disk.verdict, Verdict::Warn, "{disk:?}");
        assert!(
            disk.detail.contains("sized at start (to a 9.3 GiB disk)"),
            "{disk:?}"
        );
        assert!(!disk.detail.contains("former defaults"), "{disk:?}");
        // No running server: no spool size is claimed, and both sizings are named.
        let spool = spool_row(&c, None, None, &Unreadable);
        assert_eq!(spool.verdict, Verdict::Warn, "{spool:?}");
        assert!(!spool.detail.starts_with("spool"), "{spool:?}");
        let disk = disk_row(&c, None, None, &Unreadable);
        assert!(
            disk.detail
                .contains("a server that started while it could be read"),
            "{disk:?}"
        );
    }

    // A sparse fixture file is made with std::fs on purpose.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn spool_needs_two_archives_per_lane() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::WebDav);
        c.storage.library.spool_gb = Some(1);
        c.ocr.concurrency = 2;
        let r = spool_row(&c, None, None, &OsDisk);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.detail.contains("2.0 GiB"), "{}", r.detail);
        c.storage.library.spool_gb = Some(4);
        assert_eq!(spool_row(&c, None, None, &OsDisk).verdict, Verdict::Pass);
        // The largest spooled archive raises the estimate.
        let store = dir.path().join("store");
        bunko_store::fs::create_dir_all(store.join("spool")).unwrap();
        let f = std::fs::File::create(store.join("spool").join("big")).unwrap();
        f.set_len(3 << 30).unwrap();
        let r = spool_row(&c, Some(&store), None, &OsDisk);
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(r.hint.unwrap().contains("12"));
        // Four lanes of the default estimate need 4 GiB, the former default, which
        // would read as not set: the hint says 5.
        let mut c = cloud_config(dir.path(), LibraryBackend::WebDav);
        c.storage.library.spool_gb = Some(1);
        c.ocr.concurrency = 4;
        let r = spool_row(&c, None, None, &OsDisk);
        assert!(r.detail.contains("needs at least 4.0 GiB"), "{}", r.detail);
        let hint = r.hint.unwrap();
        assert!(hint.contains("spool_gb to 5 or more"), "{hint}");
    }

    #[cfg(unix)]
    #[test]
    fn credentials_rows_judge_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cloud = dir.path().join("cloud");
        assert!(credentials_row(&cloud).is_none());
        let creds = bunko_remote::auth::CredentialStore::open_with_key(&cloud, None).unwrap();
        creds
            .put(
                "x",
                bunko_remote::auth::StoredCredential {
                    provider: "webdav".into(),
                    webdav_password: Some("pw-secret".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        if std::env::var_os("MOKURO_SECRETS_KEY").is_some() {
            return;
        }
        let r = credentials_row(&cloud).unwrap();
        assert_eq!(r.verdict, Verdict::Pass, "{r:?}");
        let path = cloud.join("credentials.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let r = credentials_row(&cloud).unwrap();
        assert_eq!(r.verdict, Verdict::Warn, "{r:?}");
        assert!(!format!("{r:?}").contains("pw-secret"));
    }
}
