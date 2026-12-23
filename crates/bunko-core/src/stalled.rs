//! A request body that stopped arriving, as an error of its own: the server's listener
//! makes it, and a handler that reads the body answers 408 rather than "too large"
//! or "malformed". WebDAV does not: its clients get the answers they know. It stays recognisable through the wrappers a body error travels in.

use std::error::Error;
use std::time::Duration;

/// The client sent nothing of its request body for this long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyStalled(pub Duration);

impl std::fmt::Display for BodyStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the client sent nothing of its request body for {} s",
            self.0.as_secs()
        )
    }
}

impl Error for BodyStalled {}

impl BodyStalled {
    /// Whether `e` is one, or has one for its cause.
    pub fn caused(e: &(dyn Error + 'static)) -> bool {
        let mut next = Some(e);
        while let Some(e) = next {
            if e.is::<BodyStalled>() {
                return true;
            }
            next = e.source();
        }
        false
    }
}
