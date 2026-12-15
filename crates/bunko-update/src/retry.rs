//! Bounded retries of the release reads an install cannot do without: the backend
//! pack's parts ([`crate::backend::download_with`]) and the signed manifest with its
//! signature ([`crate::fetch_signed_with`]). One dropped connection must not end a
//! multi-gigabyte install; a missing file or a bad signature is never tried again.

use futures_util::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

/// The waits between attempts: four attempts in all.
pub const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(9),
];

/// The longest wait a server's `Retry-After` may ask for.
pub const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

type Sleep = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// How many attempts a read gets and how it waits between them.
#[derive(Clone)]
pub struct Retry {
    waits: Vec<Duration>,
    sleep: Sleep,
}

impl Default for Retry {
    /// [`WAITS`] on tokio's clock.
    fn default() -> Self {
        Self::with_waits(WAITS.to_vec())
    }
}

impl std::fmt::Debug for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Retry").field("waits", &self.waits).finish()
    }
}

impl Retry {
    /// One attempt more than `waits`, waiting each in turn on tokio's clock.
    pub fn with_waits(waits: Vec<Duration>) -> Self {
        Self {
            waits,
            sleep: Arc::new(|d| Box::pin(tokio::time::sleep(d))),
        }
    }

    /// A single attempt.
    pub fn once() -> Self {
        Self::with_waits(Vec::new())
    }

    /// The default number of attempts, each wait `wait` (a test setting: 0 makes a
    /// test that drives a failing install not sleep).
    pub fn every(wait: Duration) -> Self {
        Self::with_waits(vec![wait; WAITS.len()])
    }

    /// `waits` with a clock that only records what it was asked to wait (tests).
    #[cfg(test)]
    pub(crate) fn recorded(
        waits: Vec<Duration>,
        log: Arc<std::sync::Mutex<Vec<Duration>>>,
    ) -> Self {
        Self {
            waits,
            sleep: Arc::new(move |d| {
                log.lock().unwrap().push(d);
                Box::pin(async {})
            }),
        }
    }

    /// The attempts in all.
    pub fn attempts(&self) -> u32 {
        self.waits.len() as u32 + 1
    }

    pub(crate) fn start(&self) -> Attempts<'_> {
        Attempts {
            retry: self,
            made: 0,
        }
    }
}

/// Why one attempt failed.
#[derive(Debug)]
pub(crate) struct Failure {
    /// The error and its causes.
    pub message: String,
    /// Whether another attempt may succeed.
    pub transient: bool,
    /// The server's `Retry-After` (429 and 503 only).
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn http(e: &reqwest::Error, retry_after: Option<Duration>) -> Self {
        Self {
            message: with_causes(e),
            transient: is_transient(e),
            retry_after,
        }
    }
}

/// The attempts of one read.
pub(crate) struct Attempts<'a> {
    retry: &'a Retry,
    made: u32,
}

impl Attempts<'_> {
    /// Counts an attempt about to be made.
    pub fn begin(&mut self) {
        self.made += 1;
    }

    /// The attempts made so far.
    pub fn made(&self) -> u32 {
        self.made
    }

    /// After a failed attempt: waits and returns `true` when another attempt is due
    /// (logged as a warning naming the attempt and why), `false` when the read has
    /// failed for good.
    pub async fn again(&mut self, what: &str, failure: &Failure) -> bool {
        let Some(&backoff) = self
            .retry
            .waits
            .get(self.made as usize - 1)
            .filter(|_| failure.transient)
        else {
            return false;
        };
        // A server's `Retry-After` may lengthen the wait (capped), never shorten it.
        let wait = failure
            .retry_after
            .map_or(backoff, |after| backoff.max(after.min(RETRY_AFTER_CAP)));
        tracing::warn!(
            "{what}: attempt {} of {} failed: {}; trying again in {} s",
            self.made,
            self.retry.attempts(),
            failure.message,
            wait.as_secs_f32()
        );
        (self.retry.sleep)(wait).await;
        true
    }
}

/// Whether another attempt may succeed: a failed connection, request, body or
/// timeout, or a status that says "later" (408, 429, 500, 502, 503, 504). Not another
/// 4xx (a missing asset stays missing), nor a bad URL or redirect loop.
pub(crate) fn is_transient(e: &reqwest::Error) -> bool {
    if let Some(status) = e.status() {
        return transient_status(status);
    }
    !e.is_builder()
        && !e.is_redirect()
        && (e.is_connect() || e.is_request() || e.is_body() || e.is_decode() || e.is_timeout())
}

fn transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// The `Retry-After` of a 429 or 503 answer (seconds; an HTTP date is not read and
/// leaves the backoff alone). Read before the answer is consumed.
pub(crate) fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    if !matches!(resp.status().as_u16(), 429 | 503) {
        return None;
    }
    let value = resp.headers().get(reqwest::header::RETRY_AFTER)?;
    let secs: u64 = value.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// `e` and its sources, `: `-separated (a source a level already prints is skipped).
pub(crate) fn with_causes(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut next = e.source();
    while let Some(cause) = next {
        let t = cause.to_string();
        if !t.is_empty() && !text.contains(&t) {
            text.push_str(": ");
            text.push_str(&t);
        }
        next = cause.source();
    }
    text
}

#[cfg(test)]
mod tests;
