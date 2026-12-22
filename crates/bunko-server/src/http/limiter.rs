//! Failed-login limiter (0.5.2 `AuthAttemptLimiter`): 10 failures in 300 s block the
//! `ip:username` key for 900 s.
//!
//! 0.5.2 checked and recorded in two steps, which let any number of concurrent guesses
//! through before the first failure landed. Here at most [`MAX_PENDING`] unverified checks
//! per key are in flight: [`AuthLimiter::allow_blocking`] (the WebDAV path, already on a
//! blocking thread) waits for a slot, [`AuthLimiter::allow`] (async login endpoints)
//! answers "retry in 1 s". Only real failures count towards the block, so a client making
//! many parallel requests with the right password is never refused. The key table is
//! bounded; when full, the least recently active keys are evicted (never "stop
//! recording", which would fail open).
//!
//! A key holds a name the client chose: [`login_key`] bounds it.
//!
//! [`SignupLimiter`] bounds how many accounts open registration makes.

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub struct AuthLimiter {
    max_failures: usize,
    window: Duration,
    block: Duration,
    inner: Mutex<HashMap<String, Entry>>,
    freed: parking_lot::Condvar,
}

#[derive(Default)]
struct Entry {
    failures: VecDeque<Instant>,
    blocked_until: Option<Instant>,
    /// Checks allowed but not yet resolved (success/failure); stale ones expire.
    pending: VecDeque<Instant>,
}

/// Unverified password checks one `ip:username` key may have in flight at once.
pub const MAX_PENDING: usize = 4;
/// A pending check older than this is forgotten (its caller never reported back).
const PENDING_TTL: Duration = Duration::from_secs(60);

const MAX_KEYS: usize = 10_000;

/// No account name is longer (`bunko_db::validate_username`).
const LONGEST_USERNAME: usize = 32;
/// No address is longer as text; a proxy may hand over something that is not one.
const LONGEST_ADDRESS: usize = 64;

/// The `ip:username` key of a password check. A name no account can have is keyed by a
/// hash of it: the attempt counts and blocks like any other, and the table never holds
/// what the client sent (hundreds of kilobytes fit in a header).
pub fn login_key(client_ip: &str, username: &str) -> String {
    let short = |s: &str, max: usize| {
        if s.len() <= max {
            s.to_string()
        } else {
            // `#` is in no account name and no address.
            format!("#{}", hex::encode(&Sha256::digest(s.as_bytes())[..16]))
        }
    };
    format!(
        "{}:{}",
        short(client_ip, LONGEST_ADDRESS),
        short(username, LONGEST_USERNAME)
    )
}

/// Accounts open registration makes in a burst, whoever asks, and how often one more is
/// allowed after that. This is the bound: a stranger has any number of addresses.
pub const SIGNUPS: u32 = 60;
const SIGNUP_REFILL: Duration = Duration::from_secs(60);
/// The same for one client address, so that one of them does not use up everyone's.
pub const SIGNUPS_PER_ADDRESS: u32 = 10;
const ADDRESS_REFILL: Duration = Duration::from_secs(300);

/// A token bucket: `size` at once, then one every `refill`.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    size: u32,
    refill: Duration,
    tokens: f64,
    /// When `tokens` was last brought up to date.
    at: Instant,
}

impl Bucket {
    fn full(size: u32, refill: Duration, now: Instant) -> Bucket {
        Bucket {
            size,
            refill,
            tokens: f64::from(size),
            at: now,
        }
    }

    fn refilled(mut self, now: Instant) -> Bucket {
        let gained =
            now.saturating_duration_since(self.at).as_secs_f64() / self.refill.as_secs_f64();
        self.tokens = (self.tokens + gained).min(f64::from(self.size));
        self.at = now;
        self
    }

    fn is_full(&self) -> bool {
        self.tokens >= f64::from(self.size)
    }

    /// Err(seconds until there is a token) when there is none.
    fn ready(&self) -> Result<(), u64> {
        if self.tokens >= 1.0 {
            return Ok(());
        }
        let wait = (1.0 - self.tokens) * self.refill.as_secs_f64();
        Err(wait.ceil().max(1.0) as u64)
    }
}

/// How many accounts strangers may make: a bucket for the whole server and one per
/// client address. An address leaves the table once its bucket is full again, and a
/// refused sign-up adds none, so the server's bucket bounds the table too.
#[derive(Default)]
pub struct SignupLimiter {
    inner: Mutex<Signups>,
    /// The last sign-up that asked found the list of waiting accounts full.
    queue_full: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Signups {
    all: Option<Bucket>,
    per_address: HashMap<String, Bucket>,
    /// Tests: the time, instead of the clock's.
    now: Option<Instant>,
}

impl SignupLimiter {
    /// Take one sign-up for `address` (an IPv6 client's by its /64); Err(seconds until
    /// the next one) when there is none.
    pub fn take(&self, address: &str) -> Result<(), u64> {
        let now = self.inner.lock().now.unwrap_or_else(Instant::now);
        self.take_at(address, now)
    }

    /// Return a sign-up [`take`](Self::take)n for `address` that made no account.
    pub fn give_back(&self, address: &str) {
        let mut s = self.inner.lock();
        let s = &mut *s;
        for b in s.all.iter_mut().chain(s.per_address.get_mut(address)) {
            b.tokens = (b.tokens + 1.0).min(f64::from(b.size));
        }
    }

    /// A sign-up found the list of waiting accounts `full`, or with room. True when it
    /// is full and had room the last time: the owner is told once, until it has room again.
    pub fn queue_filled(&self, full: bool) -> bool {
        !self
            .queue_full
            .swap(full, std::sync::atomic::Ordering::Relaxed)
            && full
    }

    /// Stop this limiter's clock at `now` (tests).
    #[doc(hidden)]
    pub fn set_now(&self, now: Instant) {
        self.inner.lock().now = Some(now);
    }

    fn take_at(&self, address: &str, now: Instant) -> Result<(), u64> {
        let mut s = self.inner.lock();
        let mut all = s
            .all
            .unwrap_or(Bucket::full(SIGNUPS, SIGNUP_REFILL, now))
            .refilled(now);
        s.per_address.retain(|_, b| {
            *b = b.refilled(now);
            !b.is_full()
        });
        let mut one = s.per_address.get(address).copied().unwrap_or(Bucket::full(
            SIGNUPS_PER_ADDRESS,
            ADDRESS_REFILL,
            now,
        ));
        one.ready()?;
        all.ready()?;
        one.tokens -= 1.0;
        all.tokens -= 1.0;
        s.all = Some(all);
        s.per_address.insert(address.to_string(), one);
        Ok(())
    }
}

impl Default for AuthLimiter {
    fn default() -> Self {
        Self::new(10, Duration::from_secs(300), Duration::from_secs(900))
    }
}

impl AuthLimiter {
    pub fn new(max_failures: usize, window: Duration, block: Duration) -> Self {
        Self {
            max_failures,
            window,
            block,
            inner: Mutex::new(HashMap::new()),
            freed: parking_lot::Condvar::new(),
        }
    }

    /// `Ok(())` or `Err(retry_in_seconds)`; never waits (async callers). A key with
    /// [`MAX_PENDING`] checks in flight answers `Err(1)`.
    pub fn allow(&self, key: &str) -> Result<(), u64> {
        let mut map = self.inner.lock();
        match self.check(&mut map, key, Instant::now()) {
            Ok(true) => Ok(()),
            Ok(false) => Err(1),
            Err(retry) => Err(retry),
        }
    }

    /// Like [`Self::allow`], but waits (up to 30 s) for an in-flight slot instead of
    /// refusing. Call only from a blocking thread.
    pub fn allow_blocking(&self, key: &str) -> Result<(), u64> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut map = self.inner.lock();
        loop {
            match self.check(&mut map, key, Instant::now()) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if self.freed.wait_until(&mut map, deadline).timed_out() {
                        return Err(1);
                    }
                }
                Err(retry) => return Err(retry),
            }
        }
    }

    /// `Ok(true)`: allowed and counted as pending; `Ok(false)`: no slot free; `Err`: blocked.
    fn check(
        &self,
        map: &mut HashMap<String, Entry>,
        key: &str,
        now: Instant,
    ) -> Result<bool, u64> {
        if !map.contains_key(key) && map.len() >= MAX_KEYS {
            evict(map, now, self.window);
        }
        let e = map.entry(key.to_string()).or_default();
        if let Some(until) = e.blocked_until {
            if until > now {
                return Err((until - now).as_secs() + 1);
            }
            e.blocked_until = None;
        }
        while e
            .failures
            .front()
            .is_some_and(|t| now.duration_since(*t) > self.window)
        {
            e.failures.pop_front();
        }
        while e
            .pending
            .front()
            .is_some_and(|t| now.duration_since(*t) > PENDING_TTL)
        {
            e.pending.pop_front();
        }
        if e.failures.len() >= self.max_failures {
            e.failures.clear();
            e.blocked_until = Some(now + self.block);
            return Err(self.block.as_secs());
        }
        if e.pending.len() >= MAX_PENDING {
            return Ok(false);
        }
        e.pending.push_back(now);
        Ok(true)
    }

    fn resolve(&self, key: &str, failed: bool) {
        let mut map = self.inner.lock();
        if let Some(e) = map.get_mut(key) {
            e.pending.pop_front();
            if failed {
                e.failures.push_back(Instant::now());
            } else {
                e.failures.clear();
                e.blocked_until = None;
            }
            if !failed && e.pending.is_empty() {
                map.remove(key);
            }
        }
        drop(map);
        self.freed.notify_all();
    }

    /// Bytes the table's keys hold (tests).
    #[doc(hidden)]
    pub fn key_bytes(&self) -> (usize, usize) {
        let map = self.inner.lock();
        (map.len(), map.keys().map(String::len).sum())
    }

    pub fn record_failure(&self, key: &str) {
        self.resolve(key, true);
    }

    pub fn record_success(&self, key: &str) {
        self.resolve(key, false);
    }
}

/// Drop expired keys; if still full, drop the least recently active tenth.
fn evict(map: &mut HashMap<String, Entry>, now: Instant, window: Duration) {
    map.retain(|_, e| {
        e.blocked_until.is_some_and(|u| u > now)
            || e.failures
                .back()
                .is_some_and(|t| now.duration_since(*t) <= window)
    });
    if map.len() < MAX_KEYS {
        return;
    }
    let mut by_age: Vec<(Instant, String)> = map
        .iter()
        .map(|(k, e)| {
            (
                e.failures
                    .back()
                    .copied()
                    .or(e.blocked_until)
                    .unwrap_or(now),
                k.clone(),
            )
        })
        .collect();
    by_age.sort();
    for (_, k) in by_age.into_iter().take(MAX_KEYS / 10) {
        map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_checks_are_capped_but_successes_never_block() {
        let l = AuthLimiter::default();
        for _ in 0..MAX_PENDING {
            assert!(l.allow("k").is_ok());
        }
        assert_eq!(l.allow("k"), Err(1));
        // Parallel requests with the right password: each success frees its slot and
        // nothing accumulates towards a block.
        for _ in 0..50 {
            l.record_success("k");
            assert!(l.allow("k").is_ok());
        }
    }

    #[test]
    fn full_table_still_limits_new_keys() {
        let l = AuthLimiter::default();
        for i in 0..MAX_KEYS {
            let k = format!("k{i}");
            l.allow(&k).unwrap();
            l.record_failure(&k);
        }
        for _ in 0..10 {
            assert!(l.allow("new").is_ok());
            l.record_failure("new");
        }
        assert!(l.allow("new").is_err());
    }

    /// A client that sends oversized names pins no more memory than one with short
    /// names, and is still counted and blocked.
    #[test]
    fn a_key_never_holds_an_oversized_name() {
        let l = AuthLimiter::default();
        for i in 0..5_000 {
            let k = login_key("192.0.2.1", &format!("{i:0>60000}"));
            l.allow(&k).unwrap();
            l.record_failure(&k);
        }
        let (keys, bytes) = l.key_bytes();
        assert_eq!(keys, 5_000, "each name counts on its own");
        assert!(bytes <= keys * 64, "{bytes} bytes in {keys} keys");
        // A name an account can have is its own key, as before.
        assert_eq!(login_key("192.0.2.1", "alice"), "192.0.2.1:alice");
        let longest = "a".repeat(LONGEST_USERNAME);
        assert!(bunko_db::validate_username(&longest).is_none());
        assert!(bunko_db::validate_username(&format!("{longest}a")).is_some());
        assert_eq!(
            login_key("192.0.2.1", &longest),
            format!("192.0.2.1:{longest}")
        );
        let long = login_key("192.0.2.1", &"x".repeat(100_000));
        for _ in 0..10 {
            l.allow(&long).unwrap();
            l.record_failure(&long);
        }
        assert_eq!(l.allow(&long), Err(900));
    }

    #[test]
    fn sign_ups_are_bounded_per_address_and_for_the_server() {
        let l = SignupLimiter::default();
        let t0 = Instant::now();
        let granted = |address: &dyn Fn(usize) -> String, at: Instant| {
            (0..500)
                .filter(|i| l.take_at(&address(*i), at).is_ok())
                .count()
        };
        let one = |_: usize| "192.0.2.1".to_string();
        assert_eq!(granted(&one, t0), SIGNUPS_PER_ADDRESS as usize);
        assert_eq!(l.take_at("192.0.2.1", t0), Err(300));
        // Any number of addresses: the server's bucket is what is left.
        let many = |i: usize| format!("2001:db8:{i:x}::/64");
        assert_eq!(granted(&many, t0), (SIGNUPS - SIGNUPS_PER_ADDRESS) as usize);
        assert_eq!(l.take_at("198.51.100.1", t0), Err(60));
        // A refused address is not remembered, and a full bucket is forgotten.
        assert_eq!(l.inner.lock().per_address.len(), 51);
        // Half an hour later: one a minute for the server.
        let later = t0 + Duration::from_secs(1800);
        assert_eq!(granted(&|i| format!("198.51.100.{i}"), later), 30);
        // A sign-up that made no account is given back, once.
        assert_eq!(l.take_at("198.51.100.99", later), Err(60));
        l.give_back("198.51.100.1");
        assert!(l.take_at("198.51.100.99", later).is_ok());
        assert_eq!(l.take_at("198.51.100.99", later), Err(60));
        let much_later = t0 + Duration::from_secs(86_400);
        assert!(l.take_at("192.0.2.1", much_later).is_ok());
        assert_eq!(l.inner.lock().per_address.len(), 1);
    }

    #[test]
    fn blocks_after_ten() {
        let l = AuthLimiter::default();
        for _ in 0..10 {
            assert!(l.allow("k").is_ok());
            l.record_failure("k");
        }
        assert_eq!(l.allow("k"), Err(900));
        let r = l.allow("k").unwrap_err();
        assert!((899..=901).contains(&r));
        l.record_success("k");
        assert!(l.allow("k").is_ok());
    }
}
