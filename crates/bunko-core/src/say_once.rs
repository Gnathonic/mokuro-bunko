//! Warnings about a file or a folder that would otherwise repeat at every try.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

type Seen = HashSet<(PathBuf, &'static str, io::ErrorKind)>;

/// Whether this is the first time in this process that `what` failed on `path` this way.
fn first(path: &Path, what: &'static str, kind: io::ErrorKind) -> bool {
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((path.to_path_buf(), what, kind))
}

/// Log "could not `what` `path`" with the original error and what becomes of it (`so`):
/// once per path, operation and kind of error.
pub fn warn(path: &Path, what: &'static str, e: &io::Error, so: &str) {
    if first(path, what, e.kind()) {
        tracing::warn!("could not {what} {}: {e}; {so}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_path_operation_and_kind_of_error() {
        let (a, b) = (Path::new("/say-once/a"), Path::new("/say-once/b"));
        let (denied, missing) = (io::ErrorKind::PermissionDenied, io::ErrorKind::NotFound);
        assert!(first(a, "delete", denied));
        assert!(!first(a, "delete", denied));
        assert!(
            first(a, "delete", missing),
            "another error at the same path"
        );
        assert!(first(a, "lock", denied));
        assert!(first(b, "delete", denied));
    }
}
