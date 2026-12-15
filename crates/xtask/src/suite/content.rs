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
use std::path::{Path, PathBuf};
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

/// The names in git's `-z` output (each ends in a NUL; names may hold any other byte).
pub fn split_names(nul_separated: &[u8]) -> Vec<String> {
    nul_separated
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .collect()
}

/// `git <args>` in `root` with the caller's environment; its output.
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .current_dir(root)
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
pub fn staged(root: &Path) -> Result<Vec<String>> {
    Ok(split_names(&git(
        root,
        &["diff", "--cached", "--name-only", "--no-renames", "-z"],
    )?))
}

/// The files with changes that are not staged (`git diff --name-only -z`), documentation
/// removed: the run tests them as they are in the working tree.
pub fn unstaged_tested(root: &Path, read_by_tests: &[String]) -> Result<Vec<String>> {
    let names = split_names(&git(root, &["diff", "--name-only", "--no-renames", "-z"])?);
    Ok(names
        .into_iter()
        .filter(|n| !is_docs(n, read_by_tests))
        .collect())
}

/// The fingerprint of the content a run tests (hex SHA-256): the salt; every index entry
/// that is not documentation (mode, blob id, path); then, sorted, every path that is not
/// documentation and differs from the index or is untracked (not ignored), each with the
/// SHA-256 of its content or `missing`.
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
        let path = String::from_utf8_lossy(&entry[tab + 1..]);
        if is_docs(&path, &ex) {
            continue;
        }
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(blob)) = (fields.next(), fields.next()) else {
            bail!("git ls-files -s: {:?}", String::from_utf8_lossy(entry));
        };
        for part in [mode, blob, &path] {
            h.update(part.as_bytes());
            h.update(b"\0");
        }
    }

    let mut changed = BTreeSet::new();
    for args in [
        &["diff", "--name-only", "--no-renames", "-z"][..],
        &["ls-files", "--others", "--exclude-standard", "-z"][..],
    ] {
        changed.extend(
            split_names(&git(root, args)?)
                .into_iter()
                .filter(|n| !is_docs(n, &ex)),
        );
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

/// The record of the content that passed: `<target>/suite/passed`.
pub fn record_path(root: &Path) -> PathBuf {
    util::target_dir(root).join("suite").join("passed")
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
    let old = std::fs::read_to_string(record).unwrap_or_default();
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
        write(s.repo(), "src.rs", "fn b() {}\n");
        assert_eq!(unstaged_tested(s.repo(), &[]).unwrap(), ["src.rs"]);
        write(s.repo(), "README.md", "read me, edited\n");
        assert_eq!(unstaged_tested(s.repo(), &[]).unwrap(), ["src.rs"]);
        // The staged names are what the scratch repository's `git add` staged.
        let mut staged = staged(s.repo()).unwrap();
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
}

/// Scratch git repositories for this module's tests and its neighbours'.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Whether `git` runs here; the tests that need it print why they are skipped.
    pub fn have_git() -> bool {
        let ok = Command::new("git")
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
