//! [`Ready`]: the one question a driver has to ask its provider before anything else
//! (the WebDAV capability probe, the resume of a MEGA session).

use std::sync::OnceLock;
use std::time::Instant;

use crate::backend::BErr;

/// The answer, asked for by the first call that needs it and again after a failure, one
/// attempt at a time.
pub(crate) struct Ready<T> {
    answer: OnceLock<T>,
    /// How the last attempt failed, and when it ended.
    failed: tokio::sync::Mutex<Option<(Instant, BErr)>>,
}

impl<T> Default for Ready<T> {
    fn default() -> Self {
        Ready {
            answer: OnceLock::new(),
            failed: tokio::sync::Mutex::new(None),
        }
    }
}

impl<T> Ready<T> {
    /// The answer, if there is one yet.
    pub fn get(&self) -> Option<&T> {
        self.answer.get()
    }

    /// The answer, from `ask` when there is none yet. Calls that waited while an attempt
    /// failed share its error. A refused sign-in is never sent again: that locks accounts,
    /// and new credentials come with a new driver.
    pub async fn get_or_ask(&self, ask: impl Future<Output = Result<T, BErr>>) -> Result<&T, BErr> {
        if let Some(v) = self.answer.get() {
            return Ok(v);
        }
        let came = Instant::now();
        let mut failed = self.failed.lock().await;
        if let Some(v) = self.answer.get() {
            return Ok(v);
        }
        if let Some((ended, e)) = &*failed
            && (*ended >= came || matches!(e, BErr::AuthExpired | BErr::AuthRevoked))
        {
            return Err(e.clone());
        }
        match ask.await {
            Ok(v) => Ok(self.answer.get_or_init(|| v)),
            Err(e) => {
                *failed = Some((Instant::now(), e.clone()));
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// Every call that waits for an attempt gets its error; the next one asks again.
    #[tokio::test]
    async fn an_attempt_answers_everyone_who_waited_for_it() {
        let (ready, asked) = (Ready::<u32>::default(), AtomicU32::new(0));
        let ask = |r: Result<u32, BErr>| {
            let asked = &asked;
            async move {
                asked.fetch_add(1, Ordering::SeqCst);
                // The other calls get to wait for this attempt.
                for _ in 0..10 {
                    tokio::task::yield_now().await;
                }
                r
            }
        };
        let away = || Err(BErr::Transient("away".into()));
        let (a, b, c) = tokio::join!(
            ready.get_or_ask(ask(away())),
            ready.get_or_ask(ask(away())),
            ready.get_or_ask(ask(away())),
        );
        assert!(a.is_err() && b.is_err() && c.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(ready.get().is_none());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(ready.get_or_ask(ask(Ok(7))).await, Ok(&7));
        assert_eq!(ready.get_or_ask(ask(Ok(8))).await, Ok(&7));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_asked_about_once() {
        for refusal in [BErr::AuthExpired, BErr::AuthRevoked] {
            let ready = Ready::<u32>::default();
            assert_eq!(
                ready.get_or_ask(async { Err(refusal.clone()) }).await,
                Err(refusal.clone())
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert_eq!(
                ready.get_or_ask(async { panic!("asked again") }).await,
                Err(refusal)
            );
        }
    }
}
