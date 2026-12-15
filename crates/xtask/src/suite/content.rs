//! What a commit changes and what a run tested: the documentation rule, git's names, the
//! fingerprint of the tested content and the record of the content that passed
//! (docs/design/0.8.1-test-cycle.md, decisions 3, 6 and 10).
//!
//! Every `git` call here keeps the environment git gave the hook: `GIT_INDEX_FILE` names
//! the index being committed. Only the children that build and run the tests are
//! scrubbed ([`super::runner::scrub_git_env`]).

use super::clock::Verdict;
use crate::util;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// The documentation files tests read, next to the hook.
const EXCEPTIONS: &str = ".githooks/docs-read-by-tests.txt";
/// How many passes the record keeps (the newest).
const KEEP: usize = 20;

/// The documentation files tests read (`.githooks/docs-read-by-tests.txt`): one path per
/// line; blank lines and `#` lines skipped.
pub fn read_exceptions(root: &Path) -> Result<Vec<String>> {
    let path = root.join(EXCEPTIONS);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// Whether `path` (relative, `/`-separated, as git names it) is documentation: not one
/// the tests read, and under `docs/` or a `*.md` file at the top of the tree.
pub fn is_docs(path: &str, read_by_tests: &[String]) -> bool {
    if read_by_tests.iter().any(|p| p == path) {
        return false;
    }
    path.starts_with("docs/") || (path.ends_with(".md") && !path.contains('/'))
}

/// A path as git names it.
#[derive(Debug, Clone, PartialEq)]
pub enum GitName {
    Utf8(String),
    /// A name that is not valid UTF-8, kept only to be shown (lossy): two such names may
    /// look the same, so it is never documentation and never fingerprinted.
    NotUtf8(String),
}

impl GitName {
    /// [`is_docs`] for a UTF-8 name; a name that is not UTF-8 is tested content.
    pub fn is_docs(&self, read_by_tests: &[String]) -> bool {
        match self {
            GitName::Utf8(p) => is_docs(p, read_by_tests),
            GitName::NotUtf8(_) => false,
        }
    }

    /// The name, or an error saying it is not UTF-8.
    fn exact(&self) -> Result<&str> {
        match self {
            GitName::Utf8(p) => Ok(p),
            GitName::NotUtf8(p) => bail!("a file name is not UTF-8 ({p:?})"),
        }
    }
}

impl std::fmt::Display for GitName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitName::Utf8(p) | GitName::NotUtf8(p) => f.write_str(p),
        }
    }
}

impl GitName {
    fn from_bytes(name: &[u8]) -> GitName {
        match std::str::from_utf8(name) {
            Ok(p) => GitName::Utf8(p.to_string()),
            Err(_) => GitName::NotUtf8(String::from_utf8_lossy(name).into_owned()),
        }
    }
}

/// The names in git's `-z` output (each ends in a NUL; names may hold any other byte).
pub fn split_names(nul_separated: &[u8]) -> Vec<GitName> {
    nul_separated
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(GitName::from_bytes)
        .collect()
}

/// A `git` read in `root`: the caller's environment (in the hook, the one git gave it:
/// `GIT_INDEX_FILE` names the index being committed), and no optional lock
/// (`GIT_OPTIONAL_LOCKS=0`), so `git status` refreshes the index in memory and never
/// writes it.
///
/// In xtask's own test build the inherited `GIT_` variables are shed first: those tests
/// read scratch repositories, and a hook's `GIT_DIR` must not send them elsewhere.
pub(crate) fn read_git(root: &Path) -> Command {
    read_git_in(root, cfg!(test))
}

/// [`read_git`]; `shed_inherited`: remove the inherited `GIT_` variables first.
fn read_git_in(root: &Path, shed_inherited: bool) -> Command {
    let mut cmd = Command::new("git");
    if shed_inherited {
        super::runner::scrub_git_env(&mut cmd);
    }
    cmd.current_dir(root).env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

/// `git <args>` ([`read_git`]) in `root`; its output.
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = read_git(root)
        .args(args)
        .output()
        .with_context(|| format!("starting git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The names the commit changes: `git diff --cached --name-only -z`. Renames are listed
/// as both names, so a file moved into `docs/` is not a documentation-only change.
pub fn staged(root: &Path) -> Result<Vec<GitName>> {
    Ok(split_names(&git(
        root,
        &["diff", "--cached", "--name-only", "--no-renames", "-z"],
    )?))
}

/// The working tree against the index: the files with changes that are not staged (what
/// `git diff --name-only` lists) and the untracked files that are not ignored (what
/// `git ls-files --others --exclude-standard` lists).
///
/// Read from one `git status --porcelain=v1 -z --no-renames --untracked-files=all`:
/// porcelain `git diff` either rewrites the index after a change of a file's times alone
/// (its automatic refresh) or, with that refresh off, lists such a file as changed;
/// `git status` without optional locks compares the content in memory and writes nothing.
///
/// Also returned: the names whose only change is staged (`X ` entries), a staged
/// deletion among them. Such a name is in neither the index nor the working tree, so
/// only these entries show the fingerprint a name that is not UTF-8.
fn worktree(root: &Path) -> Result<Worktree> {
    let args = [
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
    ];
    let out = git(root, &args)?;
    let mut tree = Worktree::default();
    for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        // `XY <path>`: X the index against HEAD, Y the working tree against the index.
        let (Some(xy), Some(path)) = (entry.get(..2), entry.get(3..)) else {
            bail!("git status: {:?}", String::from_utf8_lossy(entry));
        };
        let name = GitName::from_bytes(path);
        match xy {
            b"??" => tree.untracked.push(name),
            b"!!" => {}
            [_, b' '] => tree.staged_only.push(name),
            _ => tree.unstaged.push(name),
        }
    }
    Ok(tree)
}

/// What `git status` says of the working tree ([`worktree`]).
#[derive(Default)]
struct Worktree {
    unstaged: Vec<GitName>,
    untracked: Vec<GitName>,
    staged_only: Vec<GitName>,
}

/// The files with changes that are not staged, documentation removed: the run tests them
/// as they are in the working tree.
pub fn unstaged_tested(root: &Path, read_by_tests: &[String]) -> Result<Vec<GitName>> {
    Ok(worktree(root)?
        .unstaged
        .into_iter()
        .filter(|n| !n.is_docs(read_by_tests))
        .collect())
}

/// The fingerprint of the content a run tests (hex SHA-256): the salt; every index entry
/// that is not documentation (mode, blob id, path); then, sorted, every path that is not
/// documentation and differs from the index or is untracked (not ignored), each with the
/// SHA-256 of its content or `missing`. A name that is not UTF-8 is an error: its lossy
/// form could stand for another file, so there is no faithful fingerprint.
pub fn fingerprint(root: &Path, salt: &str) -> Result<String> {
    let ex = read_exceptions(root)?;
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(b"\0");

    let index = git(root, &["ls-files", "-s", "-z"])?;
    for entry in index.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        // `<mode> <blob> <stage>\t<path>`
        let tab = entry
            .iter()
            .position(|b| *b == b'\t')
            .with_context(|| format!("git ls-files -s: {:?}", String::from_utf8_lossy(entry)))?;
        let name = GitName::from_bytes(&entry[tab + 1..]);
        let path = name.exact()?;
        if is_docs(path, &ex) {
            continue;
        }
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(blob)) = (fields.next(), fields.next()) else {
            bail!("git ls-files -s: {:?}", String::from_utf8_lossy(entry));
        };
        for part in [mode, blob, path] {
            h.update(part.as_bytes());
            h.update(b"\0");
        }
    }

    let mut changed = BTreeSet::new();
    let tree = worktree(root)?;
    // A staged-only change is in the index entries above (a deletion, by its absence);
    // its name must still be exact.
    for name in &tree.staged_only {
        name.exact()?;
    }
    for name in tree.unstaged.iter().chain(&tree.untracked) {
        let path = name.exact()?;
        if !is_docs(path, &ex) {
            changed.insert(path.to_string());
        }
    }
    for path in changed {
        let content = util::sha256_file(&root.join(&path))
            .map(|(sha, _)| sha)
            .unwrap_or_else(|_| "missing".to_string());
        h.update(path.as_bytes());
        h.update(b"\0");
        h.update(content.as_bytes());
        h.update(b"\n");
    }
    Ok(hex::encode(h.finalize()))
}

/// When the content with fingerprint `fp` passed (the newest such line), if recorded.
pub fn passed(record: &Path, fp: &str) -> Option<String> {
    let text = std::fs::read_to_string(record).ok()?;
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(f, _)| *f == fp)
        .map(|(_, when)| when.trim().to_string())
        .next_back()
}

/// Add `<fp> <when>` to the record when the run passed ([`Verdict::passed`]), keeping
/// the newest [`KEEP`] lines. The caller records full runs only.
pub fn record(record: &Path, fp: &str, verdict: &Verdict, when: &str) -> Result<()> {
    if !verdict.passed() {
        return Ok(());
    }
    let old = match std::fs::read_to_string(record) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", record.display())),
    };
    let mut lines: Vec<&str> = old.lines().filter(|l| !l.trim().is_empty()).collect();
    let new = format!("{fp} {when}");
    lines.push(&new);
    let keep = &lines[lines.len().saturating_sub(KEEP)..];
    let dir = record.parent().context("the record has no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Written whole, then renamed over the record: a reader never sees half of it.
    let tmp = record.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, keep.join("\n") + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, record).with_context(|| format!("writing {}", record.display()))
}

#[cfg(test)]
mod tests {
    use super::testing::{have_git, scratch, write};
    use super::*;
    use crate::suite::clock::{TESTS, Verdict};

    #[test]
    fn what_counts_as_documentation() {
        let ex = vec!["docs/rust-port/GUI-COVERAGE.md".to_string()];
        for p in [
            "docs/design/0.8.1-test-cycle.md",
            "docs/x/y.png",
            "README.md",
            "CHANGELOG.md",
            "CLAUDE.md",
        ] {
            assert!(is_docs(p, &ex), "{p}");
        }
        for p in [
            "docs/rust-port/GUI-COVERAGE.md",
            "LICENSE",
            "packaging/dist/README.md",
            "crates/bunko-core/README.md",
            "Cargo.lock",
            ".githooks/pre-commit",
            "web/admin/admin.js",
        ] {
            assert!(!is_docs(p, &ex), "{p}");
        }
    }

    #[test]
    fn every_listed_exception_exists() {
        let root = crate::util::workspace_root();
        let listed = read_exceptions(&root).unwrap();
        assert!(!listed.is_empty());
        for p in listed {
            assert!(
                root.join(&p).is_file(),
                "{p} is listed in .githooks/docs-read-by-tests.txt and is gone"
            );
        }
    }

    #[test]
    fn staged_names_are_read_whole() {
        let raw = "docs/a b.md\0crates/x/tests/Stra\u{df}e.cbz\0docs/two\nlines.md\0";
        assert_eq!(
            split_names(raw.as_bytes()),
            [
                "docs/a b.md",
                "crates/x/tests/Stra\u{df}e.cbz",
                "docs/two\nlines.md"
            ]
            .map(|n| GitName::Utf8(n.to_string()))
        );
    }

    #[test]
    fn a_name_that_is_not_utf8_is_never_documentation() {
        let names = split_names(b"ok.rs\0docs/bad\xff.md\0bad\xfe.md\0");
        assert_eq!(names[0], GitName::Utf8("ok.rs".to_string()));
        assert!(matches!(&names[1], GitName::NotUtf8(n) if n.starts_with("docs/bad")));
        for n in &names {
            assert!(!n.is_docs(&[]), "{n:?}");
        }
        assert!(GitName::Utf8("docs/x.md".to_string()).is_docs(&[]));
    }

    /// A file named `name` (raw bytes) under `repo`; `false` where the file system
    /// refuses a name that is not UTF-8.
    #[cfg(unix)]
    fn write_raw(repo: &Path, name: &[u8], text: &str) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let path = repo.join(std::ffi::OsStr::from_bytes(name));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match std::fs::write(&path, text) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("skipped: this file system refuses a name that is not UTF-8: {e}");
                false
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_leaves_no_fingerprint_and_counts_as_tested() {
        if !have_git() {
            return;
        }
        // Staged: a documentation-looking name that is not UTF-8.
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        if !write_raw(s.repo(), b"docs/bad\xff.md", "x\n") {
            return;
        }
        let add = super::testing::scratch_git(s.repo())
            .args(["add", "-A"])
            .status()
            .unwrap();
        assert!(add.success());
        let staged = staged(s.repo()).unwrap();
        let odd: Vec<_> = staged
            .iter()
            .filter(|n| matches!(n, GitName::NotUtf8(_)))
            .collect();
        assert_eq!(odd.len(), 1, "{staged:?}");
        assert!(!odd[0].is_docs(&[]));
        let e = fingerprint(s.repo(), "salt").unwrap_err().to_string();
        assert!(e.contains("UTF-8"), "{e}");

        // Untracked: another such name next to tracked content.
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        fingerprint(s.repo(), "salt").unwrap();
        assert!(write_raw(s.repo(), b"bad\xfe.rs", "fn b() {}\n"));
        let e = fingerprint(s.repo(), "salt").unwrap_err().to_string();
        assert!(e.contains("UTF-8"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_deletion_of_a_name_that_is_not_utf8_leaves_no_fingerprint() {
        use std::os::unix::ffi::OsStrExt;
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        if !write_raw(s.repo(), b"bad\xff.rs", "fn b() {}\n") {
            return;
        }
        let git = |args: &[&std::ffi::OsStr]| {
            let ok = super::testing::scratch_git(s.repo())
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        };
        let os = |a: &'static str| std::ffi::OsStr::new(a);
        git(&[os("add"), os("-A")]);
        git(&[
            os("-c"),
            os("user.name=t"),
            os("-c"),
            os("user.email=t@example.com"),
            os("commit"),
            os("-q"),
            os("-m"),
            os("init"),
        ]);
        fingerprint(s.repo(), "salt").unwrap_err();
        // Its deletion staged: the name is in neither the index nor the folder.
        git(&[
            os("rm"),
            os("-q"),
            std::ffi::OsStr::from_bytes(b"bad\xff.rs"),
        ]);
        let staged = staged(s.repo()).unwrap();
        assert!(
            matches!(staged.as_slice(), [GitName::NotUtf8(_)]) && !staged[0].is_docs(&[]),
            "{staged:?}"
        );
        let e = fingerprint(s.repo(), "salt").unwrap_err().to_string();
        assert!(e.contains("UTF-8"), "{e}");
    }

    #[test]
    fn the_reads_keep_the_callers_environment() {
        // What the product runs: nothing removed, only the optional locks turned off.
        let root = Path::new("/the-root");
        let cmd = read_git_in(root, false);
        let env: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            env,
            [(
                std::ffi::OsStr::new("GIT_OPTIONAL_LOCKS"),
                Some(std::ffi::OsStr::new("0"))
            )]
        );
        assert_eq!(cmd.get_current_dir(), Some(root));
        // The test build's reads shed what they inherited, and keep the lock setting.
        let cmd = read_git(root);
        let env: Vec<_> = cmd.get_envs().collect();
        assert!(
            env.contains(&(std::ffi::OsStr::new("GIT_DIR"), None)),
            "{env:?}"
        );
        assert!(env.contains(&(
            std::ffi::OsStr::new("GIT_OPTIONAL_LOCKS"),
            Some(std::ffi::OsStr::new("0"))
        )));
    }

    #[test]
    fn reading_git_never_writes_the_index() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n"), ("README.md", "read me\n")]);
        let index = s.repo().join(".git").join("index");
        let before = std::fs::read(&index).unwrap();
        // A change of the file's times only: git would refresh its cached stat data.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        for f in ["src.rs", "README.md"] {
            std::fs::File::options()
                .write(true)
                .open(s.repo().join(f))
                .unwrap()
                .set_modified(later)
                .unwrap();
        }
        staged(s.repo()).unwrap();
        assert!(unstaged_tested(s.repo(), &[]).unwrap().is_empty());
        fingerprint(s.repo(), "salt").unwrap();
        assert!(!s.repo().join(".git").join("index.lock").exists());
        assert!(
            std::fs::read(&index).unwrap() == before,
            "a read of git's names rewrote the index"
        );
    }

    #[test]
    fn the_same_content_has_the_same_fingerprint_and_a_documentation_edit_keeps_it() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n"), ("README.md", "read me\n")]);
        let fp = fingerprint(s.repo(), "salt").unwrap();
        assert_eq!(fp.len(), 64);
        assert_eq!(fingerprint(s.repo(), "salt").unwrap(), fp);
        assert_ne!(fingerprint(s.repo(), "another salt").unwrap(), fp);

        write(s.repo(), "README.md", "read me, edited\n");
        assert_eq!(fingerprint(s.repo(), "salt").unwrap(), fp, "a README edit");

        write(s.repo(), "src.rs", "fn b() {}\n");
        let edited = fingerprint(s.repo(), "salt").unwrap();
        assert_ne!(edited, fp, "a source edit");

        write(s.repo(), "src2.rs", "fn c() {}\n");
        assert_ne!(
            fingerprint(s.repo(), "salt").unwrap(),
            edited,
            "an untracked file"
        );
    }

    #[test]
    fn a_deleted_tracked_file_changes_the_fingerprint() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        let before = fingerprint(s.repo(), "salt").unwrap();
        std::fs::remove_file(s.repo().join("src.rs")).unwrap();
        let after = fingerprint(s.repo(), "salt");
        assert!(after.is_ok(), "{after:?}");
        assert_ne!(after.unwrap(), before);
    }

    #[test]
    fn unstaged_tested_content_is_noted() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n"), ("README.md", "read me\n")]);
        assert!(unstaged_tested(s.repo(), &[]).unwrap().is_empty());
        let src = [GitName::Utf8("src.rs".to_string())];
        write(s.repo(), "src.rs", "fn b() {}\n");
        assert_eq!(unstaged_tested(s.repo(), &[]).unwrap(), src);
        write(s.repo(), "README.md", "read me, edited\n");
        assert_eq!(unstaged_tested(s.repo(), &[]).unwrap(), src);
        // The staged names are what the scratch repository's `git add` staged.
        let mut staged: Vec<String> = staged(s.repo())
            .unwrap()
            .into_iter()
            .map(|n| n.to_string())
            .collect();
        staged.sort();
        assert_eq!(
            staged,
            [".githooks/docs-read-by-tests.txt", "README.md", "src.rs"]
        );
    }

    #[test]
    fn only_a_pass_is_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = tmp.path().join("suite").join("passed");
        let fp = "f".repeat(64);
        record(&rec, &fp, &Verdict::Failed, "2026-12-14T10:00:00Z").unwrap();
        record(
            &rec,
            &fp,
            &Verdict::Stopped { phase: TESTS },
            "2026-12-14T10:01:00Z",
        )
        .unwrap();
        assert_eq!(passed(&rec, &fp), None);
        record(&rec, &fp, &Verdict::Pass, "2026-12-14T10:02:00Z").unwrap();
        assert_eq!(passed(&rec, &fp).as_deref(), Some("2026-12-14T10:02:00Z"));
        record(&rec, &fp, &Verdict::SlowPass, "2026-12-14T10:03:00Z").unwrap();
        assert_eq!(passed(&rec, &fp).as_deref(), Some("2026-12-14T10:03:00Z"));
        assert_eq!(passed(&rec, &"0".repeat(64)), None);

        for i in 0..25 {
            record(&rec, &format!("{i:064}"), &Verdict::Pass, "t").unwrap();
        }
        let text = std::fs::read_to_string(&rec).unwrap();
        assert_eq!(text.lines().count(), 20, "{text}");
        assert_eq!(passed(&rec, &fp), None, "the oldest passes are dropped");
        assert_eq!(passed(&rec, &format!("{:064}", 24)).as_deref(), Some("t"));
        assert_eq!(passed(&rec, &format!("{:064}", 5)).as_deref(), Some("t"));
        assert_eq!(passed(&rec, &format!("{:064}", 4)), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_cannot_be_read_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let rec = tmp.path().join("passed");
        record(&rec, &"a".repeat(64), &Verdict::Pass, "t").unwrap();
        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&rec).is_ok() {
            eprintln!("skipped: an unreadable file is readable here (root)");
            return;
        }
        let r = record(&rec, &"b".repeat(64), &Verdict::Pass, "t");
        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(r.is_err(), "an unreadable record was replaced");
        assert_eq!(passed(&rec, &"a".repeat(64)).as_deref(), Some("t"));
    }
}

/// Scratch git repositories for this module's tests and its neighbours'.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Whether `git` runs here; the tests that need it print why they are skipped.
    pub fn have_git() -> bool {
        let mut cmd = Command::new("git");
        crate::suite::runner::scrub_git_env(&mut cmd);
        let ok = cmd
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("skipped: git is not on PATH");
        }
        ok
    }

    /// A repository in a temporary folder, removed on drop.
    pub struct Scratch {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
    }

    impl Scratch {
        pub fn repo(&self) -> &Path {
            &self.repo
        }
    }

    /// `git -C <repo>` with the hook's variables scrubbed and only the repository's own
    /// configuration (no global or system file).
    pub fn scratch_git(repo: &Path) -> Command {
        let mut cmd = Command::new("git");
        crate::suite::runner::scrub_git_env(&mut cmd);
        let global = repo.parent().unwrap_or(repo).join("gitconfig");
        cmd.env("GIT_CONFIG_GLOBAL", global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(repo);
        cmd
    }

    /// Write `text` to `rel` under `repo`, creating its folder.
    pub fn write(repo: &Path, rel: &str, text: &str) {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// `git init`, then `files` and an empty documentation exception list, all staged
    /// (`git add`, no commit).
    pub fn scratch(files: &[(&str, &str)]) -> Scratch {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = scratch_git(&repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        write(&repo, ".githooks/docs-read-by-tests.txt", "# none here\n");
        for (rel, text) in files {
            write(&repo, rel, text);
        }
        run(&["add", "-A"]);
        Scratch { _tmp: tmp, repo }
    }
}
