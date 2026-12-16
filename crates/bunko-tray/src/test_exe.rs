//! Stand-in programs for the tests to run.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `contents` to `path` as an executable, through `/bin/sh` rather than from this
/// process. A file this process opened for writing can be in a child that another test
/// thread forked meanwhile (a fork copies every descriptor; close-on-exec closes them
/// only at its exec), and running the file then fails with ETXTBSY ("Text file busy")
/// until that child gets to its exec. A file only `sh` ever opened is in no child of
/// this process.
pub(crate) fn write_executable(path: &Path, contents: &str) {
    let mut sh = Command::new("/bin/sh")
        .arg("-c")
        .arg("cat > \"$0\" && chmod 755 \"$0\"")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    sh.stdin
        .take()
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    assert!(sh.wait().unwrap().success(), "{}", path.display());
}
