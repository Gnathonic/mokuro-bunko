//! The marker lease (spec §9.2, D9): FakeBackend, paused tokio time, two Bunkos on one
//! provider whose local clocks are ±10 min off the provider's.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bunko_remote::backend::{Backend, OpCtx, Pid, RNode, UploadSource, UploadTarget};
use bunko_remote::fake::{EPOCH_MS, FakeBackend, FakeOp};
use bunko_remote::status::{
    Heartbeat, Lease, LeaseConfig, LeaseEvent, LeaseRecordState, LeaseState, LeaseStore,
    MARKER_NAME, MEGA_TTL, Marker, MarkerState, MemoryLeaseStore, OtherStore, SqliteLeaseStore,
    WallClock, format_iso_ms, parse_iso_ms,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

const TEN_MIN_MS: i64 = 10 * 60 * 1000;

/// A local clock `skew_ms` off the fake provider's (both run on tokio time).
struct Skewed {
    t0: Instant,
    skew_ms: i64,
}

impl WallClock for Skewed {
    fn now_ms(&self) -> i64 {
        EPOCH_MS + self.t0.elapsed().as_millis() as i64 + self.skew_ms
    }
}

fn clock(skew_ms: i64) -> Arc<Skewed> {
    Arc::new(Skewed {
        t0: Instant::now(),
        skew_ms,
    })
}

fn cfg(id: &str, boot: &str) -> LeaseConfig {
    LeaseConfig::new(id, boot, format!("host-{id}"), "0.8.0")
}

struct Env {
    fake: Arc<FakeBackend>,
    root: Pid,
    scratch: tempfile::TempDir,
}

impl Env {
    async fn new(fake: FakeBackend) -> Env {
        let fake = Arc::new(fake);
        let root = fake.create_root("mokuro-reader").await.unwrap().pid;
        Env {
            fake,
            root,
            scratch: tempfile::tempdir().unwrap(),
        }
    }

    fn lease(
        &self,
        cfg: LeaseConfig,
        skew_ms: i64,
        store: Arc<dyn LeaseStore>,
    ) -> Lease<FakeBackend> {
        let dir = self.scratch.path().join(&cfg.boot_id);
        Lease::new(self.fake.clone(), self.root.clone(), cfg, store, dir).with_clock(clock(skew_ms))
    }

    fn lease_mem(&self, cfg: LeaseConfig, skew_ms: i64) -> Lease<FakeBackend> {
        self.lease(cfg, skew_ms, Arc::new(MemoryLeaseStore::new()))
    }

    /// Every marker node, as a reader would list them.
    async fn markers(&self) -> Vec<(RNode, Marker)> {
        let (nodes, _) = self.fake.find_named(&self.root, MARKER_NAME).await.unwrap();
        nodes
            .into_iter()
            .map(|n| {
                let m = Marker::parse(&self.fake.content(&n.pid).unwrap()).unwrap();
                (n, m)
            })
            .collect()
    }

    /// Fresh active markers by the provider clock.
    async fn fresh(&self) -> Vec<Marker> {
        let now = self.fake.now_ms();
        self.markers()
            .await
            .into_iter()
            .filter(|(n, m)| {
                m.state == MarkerState::Active && now - n.base_mtime_ms < m.ttl_s as i64 * 1000
            })
            .map(|(_, m)| m)
            .collect()
    }

    /// Upload a foreign marker as a new node (a duplicate name on Drive and MEGA).
    async fn inject(&self, m: &Marker) -> RNode {
        self.inject_in(&self.root, m).await
    }

    /// [`Env::inject`] into the folder `parent`.
    async fn inject_in(&self, parent: &str, m: &Marker) -> RNode {
        let bytes = serde_json::to_vec(m).unwrap();
        let p = self.scratch.path().join(format!("inject-{}.json", m.epoch));
        std::fs::write(&p, &bytes).unwrap();
        self.fake
            .upload(
                UploadTarget::New {
                    parent,
                    name: MARKER_NAME,
                },
                UploadSource::File {
                    path: Path::new(&p),
                    size: bytes.len() as u64,
                    sha256: Sha256::digest(&bytes).into(),
                },
                &mut OpCtx::default(),
            )
            .await
            .unwrap()
    }
}

fn foreign(id: &str, epoch: u64, now_ms: i64) -> Marker {
    Marker {
        version: 1,
        kind: "mokuro-bunko".into(),
        instance_id: id.into(),
        boot_id: format!("{id}-boot"),
        instance_name: format!("host-{id}"),
        bunko_version: "0.8.0".into(),
        epoch,
        claimed_at: format_iso_ms(now_ms),
        heartbeat_at: format_iso_ms(now_ms),
        ttl_s: 900,
        state: MarkerState::Active,
        compiles: vec![],
        ocr: true,
        queue: None,
        dedup: false,
        curated: false,
        took_over_from: None,
        sidecar_rule: 2,
        per_user_files: vec![],
        series_queue: None,
    }
}

fn holder_of(s: &LeaseState) -> Option<&Marker> {
    match s {
        LeaseState::Holder => None,
        LeaseState::Standby { holder } => Some(holder),
    }
}

type Profile = (&'static str, fn() -> FakeBackend);

fn profiles() -> Vec<Profile> {
    vec![
        ("drive_like", FakeBackend::drive_like),
        ("webdav_plain", FakeBackend::webdav_plain),
        ("webdav_cas", FakeBackend::webdav_cas),
        ("onedrive_like", FakeBackend::onedrive_like),
        ("mega_like", FakeBackend::mega_like),
        ("folder_like", FakeBackend::folder_like),
        ("folder_like_ci", FakeBackend::folder_like_ci),
    ]
}

/// No marker at all (a first claim): the lease is held as soon as the marker is
/// written, on every provider, and the marker file is recorded as this install's.
#[tokio::test(start_paused = true)]
async fn first_claim_holds_without_waiting_on_every_profile() {
    for (name, make) in profiles() {
        let env = Env::new(make()).await;
        let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
        let t = Instant::now();
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder, "{name}");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "{name}: a claim must not wait"
        );
        assert!(a.fence_ok(EPOCH_MS), "{name}");
        let all = env.markers().await;
        assert_eq!(all.len(), 1, "{name}");
        assert_eq!((all[0].1.epoch, all[0].1.state), (1, MarkerState::Active));
        assert_eq!(
            a.record().marker_pid.as_deref(),
            Some(all[0].0.pid.as_str())
        );
        assert_eq!(a.record().lease_state, LeaseRecordState::Holder);
    }
}

/// Another Bunko's released marker (a Quit), or its expired one: claimed at once,
/// over that marker file, one epoch up. The expired one is named as replaced.
#[tokio::test(start_paused = true)]
async fn claim_over_released_or_expired_foreign_marker_is_immediate() {
    for (name, make) in profiles() {
        let env = Env::new(make()).await;
        let mut gone = foreign("bbbb", 4, env.fake.now_ms());
        gone.state = MarkerState::Released;
        env.inject(&gone).await;
        let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
        let t = Instant::now();
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder, "{name}");
        assert!(t.elapsed() < Duration::from_secs(1), "{name}");
        let all = env.markers().await;
        assert_eq!(all.len(), 1, "{name}: written into the released file");
        assert_eq!((all[0].1.instance_id.as_str(), all[0].1.epoch), ("aaaa", 5));
        assert_eq!(a.fence().replaced(), None, "{name}: a hand-over is no news");
    }
    for (name, make) in profiles() {
        let env = Env::new(make()).await;
        env.inject(&foreign("bbbb", 4, env.fake.now_ms())).await;
        tokio::time::advance(Duration::from_secs(901)).await;
        let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder, "{name}");
        let all = env.markers().await;
        assert_eq!(all.len(), 1, "{name}");
        assert_eq!((all[0].1.instance_id.as_str(), all[0].1.epoch), ("aaaa", 5));
        let replaced = a.fence().replaced().expect("named");
        assert_eq!(replaced.instance_name, "host-bbbb", "{name}");
    }
}

/// This computer's other store folder for the same library (another pairing or folder
/// path), as its own state records it.
fn other_store() -> OtherStore {
    OtherStore {
        instance_id: "cccc".into(),
        boot_ids: vec!["cccc-boot".into()],
    }
}

/// A fresh marker another store folder of this computer wrote (its id, a boot id it
/// recorded, this computer's name) is not another Bunko: claimed at once, one epoch up.
#[tokio::test(start_paused = true)]
async fn marker_from_another_store_on_this_computer_counts_as_ours() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut m = foreign("cccc", 3, env.fake.now_ms());
    m.instance_name = "host-aaaa".into();
    env.inject(&m).await;
    let mut c = cfg("aaaa", "a-boot");
    c.also_ours = vec![other_store()];
    let mut a = env.lease_mem(c, 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let fresh = env.fresh().await;
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert_eq!((fresh[0].instance_id.as_str(), fresh[0].epoch), ("aaaa", 4));
    assert_eq!(a.fence().replaced(), None);
    // Without the other store folder, the same marker is another Bunko's: standby.
    let env = Env::new(FakeBackend::drive_like()).await;
    env.inject(&m).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
    assert!(matches!(
        a.claim().await.unwrap(),
        LeaseState::Standby { .. }
    ));
}

/// A copy of the data folder on another computer has the original's store folder (its
/// id and recorded boot ids) beside its own new one, but the original's live marker
/// carries the original computer's name: the copy stands by (and asks) instead of
/// taking the library. A boot id the store folder never recorded proves nothing either.
#[tokio::test(start_paused = true)]
async fn a_copied_data_folder_on_another_computer_asks_instead_of_taking() {
    for (name, boot) in [
        ("host-original", "cccc-boot"),
        ("host-aaaa", "unknown-boot"),
    ] {
        let env = Env::new(FakeBackend::drive_like()).await;
        let mut m = foreign("cccc", 3, env.fake.now_ms());
        m.instance_name = name.into();
        m.boot_id = boot.into();
        env.inject(&m).await;
        let mut c = cfg("aaaa", "a-boot");
        c.also_ours = vec![other_store()];
        let mut a = env.lease_mem(c, 0);
        match a.claim().await.unwrap() {
            LeaseState::Standby { holder } => assert_eq!(holder.instance_id, "cccc"),
            s => panic!("{name}/{boot}: {s:?}"),
        }
        let fresh = env.fresh().await;
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].instance_id, "cccc", "{name}/{boot}: untouched");
    }
}

/// A run killed after its claim's marker landed: the next run knows the marker by the
/// boot id its record holds (no `last_boot_id`) and resumes it in place, same epoch.
#[tokio::test(start_paused = true)]
async fn a_run_killed_after_its_marker_landed_resumes_in_place() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store: Arc<dyn LeaseStore> = Arc::new(MemoryLeaseStore::new());
    let mut a = env.lease(cfg("aaaa", "boot-1"), 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let first = env.markers().await;
    drop(a);
    tokio::time::advance(Duration::from_secs(60)).await;
    let mut a2 = env.lease(cfg("aaaa", "boot-2"), 0, store.clone());
    let t = Instant::now();
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    assert!(t.elapsed() < Duration::from_secs(1));
    let after = env.markers().await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].0.pid, first[0].0.pid, "rewritten in place");
    assert_eq!(after[0].1.epoch, first[0].1.epoch, "the same epoch");
    assert_eq!(after[0].1.boot_id, "boot-2");
}

/// A release whose write fails still ends the heartbeats: the fence is shut for good,
/// so the marker runs out rather than being kept fresh by a Bunko that no longer
/// writes. The same when the fence was shut and the release never came (a timeout).
#[tokio::test(start_paused = true)]
async fn a_failed_release_stops_the_heartbeats() {
    use bunko_remote::backend::BErr;
    for failed_write in [true, false] {
        let env = Env::new(FakeBackend::onedrive_like()).await;
        let h = env.lease_mem(cfg("aaaa", "a-boot"), 0).spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(h.event(), LeaseEvent::Acquired);
        if failed_write {
            env.fake
                .fail_next(FakeOp::Upload, BErr::Fatal("refused".into()));
            assert!(h.release().await.is_err());
        } else {
            h.fence().shut();
        }
        let uploads = env.fake.calls(FakeOp::Upload);
        tokio::time::sleep(Duration::from_secs(3 * 300 + 10)).await;
        assert_eq!(
            h.event(),
            LeaseEvent::Released,
            "failed write: {failed_write}"
        );
        assert!(!h.fence().ok());
        assert_eq!(
            env.fake.calls(FakeOp::Upload),
            uploads,
            "no heartbeat since"
        );
        assert!(env.fresh().await.is_empty(), "the marker ran out");
        h.shutdown().await;
    }
}

/// A feed check in standby never runs a claim before a throttle's back-off ends.
#[tokio::test(start_paused = true)]
async fn a_feed_check_waits_out_a_throttle() {
    let env = Env::new(FakeBackend::drive_like()).await;
    env.inject(&foreign("bbbb", 3, env.fake.now_ms())).await;
    env.fake.throttle_for(Duration::from_secs(200));
    let h = env.lease_mem(cfg("aaaa", "a-boot"), 0).spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        matches!(h.event(), LeaseEvent::HeartbeatFailed { .. }),
        "{:?}",
        h.event()
    );
    assert!(
        h.fence()
            .retry_in()
            .is_some_and(|d| d > Duration::from_secs(150))
    );
    let listed = env.fake.calls(FakeOp::FindNamed);
    h.check_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        env.fake.calls(FakeOp::FindNamed),
        listed,
        "no listing before the back-off ends"
    );
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert!(
        matches!(h.event(), LeaseEvent::Standby { .. }),
        "{:?}",
        h.event()
    );
    assert_eq!(h.fence().retry_in(), None);
    h.shutdown().await;
}

/// Release shuts the fence before the `released` marker is written: no write of this
/// Bunko's starts while (or after) the marker hands the library on.
#[tokio::test(start_paused = true)]
async fn release_shuts_the_fence_before_writing() {
    let env = Env::new(FakeBackend::onedrive_like()).await;
    let h = env.lease_mem(cfg("aaaa", "a-boot"), 0).spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.event(), LeaseEvent::Acquired);
    assert!(h.fence().ok());
    let hold = env.fake.hold_marker_writes();
    let fence = h.fence().clone();
    let release = tokio::spawn(async move { h.release().await.map(|()| h) });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !fence.ok(),
        "shut while the released marker is still on its way"
    );
    assert_eq!(env.markers().await[0].1.state, MarkerState::Active);
    drop(hold);
    let h = release.await.unwrap().unwrap();
    assert_eq!(h.event(), LeaseEvent::Released);
    assert_eq!(env.markers().await[0].1.state, MarkerState::Released);
    assert!(!h.fence().ok());
    h.shutdown().await;
}

/// A Bunko the library was taken from stands down at its next heartbeat and never
/// claims it back while the taker's marker is fresh: it keeps reporting `Lost`.
#[tokio::test(start_paused = true)]
async fn taken_over_holder_stands_down_and_does_not_reclaim_while_taker_fresh() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let ha = env.lease_mem(cfg("aaaa", "a-boot"), 0).spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(ha.event(), LeaseEvent::Acquired);
    let hb = env.lease_mem(cfg("bbbb", "b-boot"), 0).spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(matches!(hb.event(), LeaseEvent::Standby { .. }));
    assert_eq!(hb.take_over().await.unwrap(), LeaseState::Holder);
    tokio::time::sleep(Duration::from_secs(301)).await;
    match ha.event() {
        LeaseEvent::Lost { holder } => assert_eq!(holder.instance_id, "bbbb"),
        e => panic!("{e:?}"),
    }
    assert!(!ha.fence().ok());
    // Several standby rounds later: still Lost, still not writing, b still holds.
    tokio::time::sleep(Duration::from_secs(3 * 300 + 10)).await;
    assert!(
        matches!(ha.event(), LeaseEvent::Lost { .. }),
        "{:?}",
        ha.event()
    );
    assert!(!ha.fence().ok());
    assert_eq!(hb.event(), LeaseEvent::Acquired);
    let fresh = env.fresh().await;
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert_eq!(fresh[0].instance_id, "bbbb");
    ha.shutdown().await;
    hb.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn restart_with_same_boot_lineage_resumes_at_once() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store: Arc<dyn LeaseStore> = Arc::new(MemoryLeaseStore::new());
    let mut a = env.lease(cfg("aaaa", "boot-1"), 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let first = env.markers().await;
    assert_eq!(first.len(), 1);
    drop(a);

    tokio::time::advance(Duration::from_secs(120)).await;
    let mut c = cfg("aaaa", "boot-2");
    c.last_boot_id = store.load().unwrap().boot_id().map(str::to_string);
    assert_eq!(c.last_boot_id.as_deref(), Some("boot-1"));
    let mut a2 = env.lease(c, 0, store.clone());
    let t = Instant::now();
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    assert!(t.elapsed() < Duration::from_secs(1), "resume must not wait");
    let after = env.markers().await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].0.pid, first[0].0.pid, "rewritten in place");
    assert_eq!(after[0].1.boot_id, "boot-2");
    assert_eq!(after[0].1.epoch, first[0].1.epoch);
    assert_eq!(after[0].1.claimed_at, first[0].1.claimed_at);
    assert!(a2.fence_ok(EPOCH_MS + 120_000));
    assert_eq!(store.load().unwrap().boot_id(), Some("boot-2"));
}

#[tokio::test(start_paused = true)]
async fn cloned_data_folder_is_treated_as_foreign() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut a = env.lease_mem(cfg("aaaa", "boot-1"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    // Same instance id (a copied state.sqlite), a boot id this run does not know.
    let mut c = cfg("aaaa", "boot-clone");
    c.last_boot_id = Some("boot-other".into());
    let mut clone = env.lease_mem(c, 0);
    let s = clone.claim().await.unwrap();
    let holder = holder_of(&s).expect("standby");
    assert_eq!(
        (holder.instance_id.as_str(), holder.boot_id.as_str()),
        ("aaaa", "boot-1")
    );
    assert_eq!(env.markers().await.len(), 1, "the clone wrote nothing");
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
}

#[tokio::test(start_paused = true)]
async fn take_over_wins_regardless_of_clocks() {
    for (name, make) in profiles() {
        let env = Env::new(make()).await;
        // The holder's clock is behind, the taker's ahead: on claimed_at alone the
        // holder would rank first.
        let mut a = env.lease_mem(cfg("aaaa", "a-boot"), -TEN_MIN_MS);
        let mut b = env.lease_mem(cfg("bbbb", "b-boot"), TEN_MIN_MS);
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder, "{name}");
        let s = b.claim().await.unwrap();
        assert_eq!(holder_of(&s).unwrap().instance_id, "aaaa", "{name}");
        assert_eq!(b.take_over().await.unwrap(), LeaseState::Holder, "{name}");
        let bm = b.marker().unwrap().clone();
        let am_claimed = env
            .markers()
            .await
            .into_iter()
            .find(|(_, m)| m.instance_id == "aaaa")
            .map(|(_, m)| m.claimed_at);
        if let Some(at) = am_claimed {
            assert!(parse_iso_ms(&bm.claimed_at) > parse_iso_ms(&at), "{name}");
        }
        assert_eq!(bm.epoch, 2, "{name}");
        assert_eq!(bm.took_over_from.as_deref(), Some("aaaa"), "{name}");
        match a.heartbeat().await.unwrap() {
            Heartbeat::Lost { holder } => assert_eq!(holder.instance_id, "bbbb", "{name}"),
            other => panic!("{name}: {other:?}"),
        }
        assert!(!a.fence_ok(EPOCH_MS - TEN_MIN_MS), "{name}");
        assert_eq!(b.heartbeat().await.unwrap(), Heartbeat::Held, "{name}");
        let top = env.fresh().await;
        assert!(top.iter().all(|m| m.epoch <= 2), "{name}");
        assert!(top.iter().any(|m| m.instance_id == "bbbb"), "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn stale_holder_returning_steps_down_on_first_heartbeat() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), TEN_MIN_MS);
    let mut b = env.lease_mem(cfg("bbbb", "b-boot"), -TEN_MIN_MS);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let s = b.claim().await.unwrap();
    assert!(holder_of(&s).is_some());
    // A sleeps past its TTL; B finds no fresh marker and claims with a higher epoch.
    tokio::time::advance(Duration::from_secs(901)).await;
    assert_eq!(b.claim().await.unwrap(), LeaseState::Holder);
    assert_eq!(b.marker().unwrap().epoch, 2);
    match a.heartbeat().await.unwrap() {
        Heartbeat::Lost { holder } => assert_eq!(holder.instance_id, "bbbb"),
        other => panic!("{other:?}"),
    }
    assert_eq!(a.record().lease_state, LeaseRecordState::Lost);
    // A wrote nothing on the way down: its node is still the stale epoch-1 marker.
    let fresh = env.fresh().await;
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].instance_id, "bbbb");
    assert!(a.heartbeat().await.is_err(), "no heartbeat after a loss");
}

#[tokio::test(start_paused = true)]
async fn released_marker_is_not_fresh() {
    let env = Env::new(FakeBackend::webdav_cas()).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    a.release().await.unwrap();
    assert_eq!(a.record().lease_state, LeaseRecordState::Released);
    assert!(!a.fence_ok(EPOCH_MS + 60_000));
    let all = env.markers().await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1.state, MarkerState::Released);
    assert!(env.fresh().await.is_empty());
    // Well within the TTL, a second Bunko claims as if no marker were there.
    let mut b = env.lease_mem(cfg("bbbb", "b-boot"), 0);
    assert_eq!(b.claim().await.unwrap(), LeaseState::Holder);
    assert_eq!(b.marker().unwrap().epoch, 2, "max(seen) + 1");
}

#[tokio::test(start_paused = true)]
async fn duplicate_marker_nodes_on_drive_are_all_considered() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    // A duplicate-name node with a higher epoch, created after ours (the index would
    // pick it, but the protocol must not depend on that) …
    env.inject(&foreign("zzzz", 5, env.fake.now_ms())).await;
    match a.heartbeat().await.unwrap() {
        Heartbeat::Lost { holder } => assert_eq!(holder.epoch, 5),
        other => panic!("{other:?}"),
    }

    // … and one shadowed by a newer, lower-epoch duplicate.
    let env = Env::new(FakeBackend::drive_like()).await;
    env.inject(&foreign("hhhh", 7, env.fake.now_ms())).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    env.inject(&foreign("llll", 1, env.fake.now_ms())).await;
    assert_eq!(env.markers().await.len(), 2);
    let mut c = env.lease_mem(cfg("cccc", "c-boot"), 0);
    let s = c.claim().await.unwrap();
    assert_eq!(holder_of(&s).unwrap().instance_id, "hhhh");
    assert_eq!(env.markers().await.len(), 2, "standby writes nothing");
}

#[tokio::test(start_paused = true)]
async fn mega_heartbeat_writes_a_new_node_and_deletes_the_previous_one() {
    let env = Env::new(FakeBackend::mega_like()).await;
    let mut c = cfg("aaaa", "a-boot");
    c.ttl = MEGA_TTL;
    c.heartbeat_new_node = true;
    let mut a = env.lease_mem(c, 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let before = env.markers().await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1.ttl_s, 3600);
    let old = before[0].0.pid.clone();
    tokio::time::advance(Duration::from_secs(1200)).await;
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
    let after = env.markers().await;
    assert_eq!(after.len(), 1, "{after:?}");
    assert_ne!(after[0].0.pid, old);
    assert_eq!(env.fake.deleted_log(), vec![old]);
    assert_eq!(
        a.record().marker_pid.as_deref(),
        Some(after[0].0.pid.as_str())
    );
    // Again: the node written by the first heartbeat goes.
    let second = after[0].0.pid.clone();
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
    assert_eq!(env.fake.deleted_log().last(), Some(&second));
    assert_eq!(env.markers().await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn fence_expires_half_a_ttl_after_the_last_heartbeat() {
    let env = Env::new(FakeBackend::onedrive_like()).await;
    let clk = clock(TEN_MIN_MS);
    let mut a = Lease::new(
        env.fake.clone(),
        env.root.clone(),
        cfg("aaaa", "a-boot"),
        Arc::new(MemoryLeaseStore::new()),
        env.scratch.path().join("a"),
    )
    .with_clock(clk.clone());
    let fence = a.fence();
    assert!(!fence.ok(), "no lease yet");
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    assert!(fence.ok() && a.fence_ok(clk.now_ms()));
    tokio::time::advance(Duration::from_secs(449)).await;
    assert!(fence.ok(), "within ttl/2");
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(!fence.ok(), "past ttl/2 without a heartbeat");
    assert!(!a.fence_ok(clk.now_ms()));
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
    assert!(fence.ok(), "renewed");
}

#[tokio::test(start_paused = true)]
async fn sqlite_store_persists_the_lease() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let open = || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        Arc::new(SqliteLeaseStore::new(Arc::new(Mutex::new(conn))).unwrap())
    };
    let store = open();
    assert_eq!(store.load(), None);
    let mut a = env.lease(cfg("aaaa", "boot-1"), 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let rec = a.record();
    drop(a);
    drop(store);
    let store = open();
    let loaded = store.load().unwrap();
    assert_eq!(loaded, rec);
    assert_eq!(loaded.lease_state, LeaseRecordState::Holder);
    assert_eq!(loaded.lease_epoch, 1);
    assert_eq!(loaded.boot_id(), Some("boot-1"));
    assert_eq!(
        loaded.marker_pid.as_deref(),
        Some(env.markers().await[0].0.pid.as_str())
    );
    let mut c = cfg("aaaa", "boot-2");
    c.last_boot_id = loaded.boot_id().map(str::to_string);
    let mut a2 = env.lease(c, 0, store.clone());
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    assert_eq!(env.markers().await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn background_tasks_keep_one_holder_and_hand_over() {
    let env = Env::new(FakeBackend::drive_like()).await;
    env.fake.set_latency(Duration::from_millis(20));
    let ha = env.lease_mem(cfg("aaaa", "a-boot"), TEN_MIN_MS).spawn();
    // Not the same moment: the second Bunko finds the first one's marker.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let hb = env.lease_mem(cfg("bbbb", "b-boot"), -TEN_MIN_MS).spawn();
    tokio::time::sleep(Duration::from_secs(120)).await;
    let (ea, eb) = (ha.event(), hb.event());
    let acquired = [&ea, &eb]
        .iter()
        .filter(|e| ***e == LeaseEvent::Acquired)
        .count();
    assert_eq!(acquired, 1, "{ea:?} / {eb:?}");
    let (holder, standby) = if ea == LeaseEvent::Acquired {
        (&ha, &hb)
    } else {
        (&hb, &ha)
    };
    assert!(matches!(standby.event(), LeaseEvent::Standby { .. }));
    assert!(holder.fence().ok() && !standby.fence().ok());
    // Several heartbeats later nothing has changed.
    tokio::time::sleep(Duration::from_secs(3 * 300 + 10)).await;
    assert_eq!(holder.event(), LeaseEvent::Acquired);
    assert!(holder.fence().ok());
    assert_eq!(env.fresh().await.len(), 1);

    // Take over through the handle: the old holder sees it on its next heartbeat.
    assert_eq!(standby.take_over().await.unwrap(), LeaseState::Holder);
    assert!(standby.fence().ok());
    tokio::time::sleep(Duration::from_secs(310)).await;
    assert!(
        matches!(
            holder.event(),
            LeaseEvent::Lost { .. } | LeaseEvent::Standby { .. }
        ),
        "{:?}",
        holder.event()
    );
    assert!(!holder.fence().ok());
    assert_eq!(standby.event(), LeaseEvent::Acquired);

    // Disconnect: released, and the other Bunko claims within one standby round.
    standby.release().await.unwrap();
    assert_eq!(standby.event(), LeaseEvent::Released);
    assert!(!standby.fence().ok());
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert_eq!(holder.event(), LeaseEvent::Acquired);
    assert!(holder.fence().ok());
    let calls = env.fake.calls(FakeOp::Upload);
    assert!(calls > 0);
    ha.shutdown().await;
    hb.shutdown().await;
}

/// A run stopped while its claim's marker write was on its way (it never landed): the
/// next run claims afresh at once, above the epoch the stopped run recorded.
#[tokio::test(start_paused = true)]
async fn a_run_stopped_before_its_claim_landed_claims_above_its_recorded_epoch() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store: Arc<dyn LeaseStore> = Arc::new(MemoryLeaseStore::new());
    let mut a = env.lease(cfg("aaaa", "boot-1"), 0, store.clone());
    // Stopped while its marker write is on its way.
    let hold = env.fake.hold_marker_writes();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), a.claim())
            .await
            .is_err()
    );
    drop(a);
    drop(hold);
    // The boot id and epoch were recorded before the marker write.
    let rec = store.load().unwrap();
    assert_eq!((rec.boot_id(), rec.lease_epoch), (Some("boot-1"), 1));

    // The next run knows nothing but its record (no `last_boot_id`); it claims at
    // once, above the epoch the stopped run may have written.
    let mut a2 = env.lease(cfg("aaaa", "boot-2"), 0, store.clone());
    let t = Instant::now();
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "a claim must not wait"
    );
    let after = env.markers().await;
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].1.boot_id.as_str(), after[0].1.epoch),
        ("boot-2", 2)
    );
    let rec = store.load().unwrap();
    assert_eq!(rec.lease_state, LeaseRecordState::Holder);
    assert!(rec.boot_ids.contains(&"boot-1".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_record_from_another_data_folder_is_not_ours() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store = Arc::new(MemoryLeaseStore::new());
    let mut c = cfg("aaaa", "boot-1");
    c.home = Some("/data/a".into());
    let mut a = env.lease(c, 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);

    // A copy of state.sqlite in another folder, while the first one runs.
    let copy = Arc::new(MemoryLeaseStore::new());
    copy.save(&store.load().unwrap()).unwrap();
    let mut c = cfg("aaaa", "boot-clone");
    c.home = Some("/data/b".into());
    let mut clone = env.lease(c, 0, copy.clone());
    let s = clone.claim().await.unwrap();
    let holder = holder_of(&s).expect("standby");
    assert_eq!(holder.boot_id, "boot-1");
    assert_eq!(env.markers().await.len(), 1, "the clone wrote nothing");
    let copied = copy.load().unwrap();
    assert_eq!(copied.home.as_deref(), Some("/data/b"));
    assert!(!copied.boot_ids.contains(&"boot-1".to_string()));
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);

    // The same folder (spelled in another case) is this install's restart.
    let mut c = cfg("aaaa", "boot-2");
    c.home = Some("/DATA/A".into());
    let mut a2 = env.lease(c, 0, store.clone());
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
}

#[tokio::test(start_paused = true)]
async fn a_twin_that_resumed_our_marker_makes_us_step_down() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut a = env.lease_mem(cfg("aaaa", "boot-1"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    // A clone the folder check cannot see (the same path on another host) resumes it.
    let mut c = cfg("aaaa", "boot-twin");
    c.last_boot_id = Some("boot-1".into());
    let mut twin = env.lease_mem(c, 0);
    assert_eq!(twin.claim().await.unwrap(), LeaseState::Holder);
    match a.heartbeat().await.unwrap() {
        Heartbeat::Lost { holder } => assert_eq!(holder.boot_id, "boot-twin"),
        h => panic!("{h:?}"),
    }
    assert!(holder_of(&a.claim().await.unwrap()).is_some(), "standby");
    assert_eq!(twin.heartbeat().await.unwrap(), Heartbeat::Held);
    let fresh = env.fresh().await;
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert_eq!(fresh[0].boot_id, "boot-twin");
}

/// The marker names the files this Bunko keeps per account (0.8: the reader's history
/// gate), last in the file; a resume after an upgrade writes the new list.
#[tokio::test(start_paused = true)]
async fn the_marker_advertises_the_per_user_files() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store: Arc<dyn LeaseStore> = Arc::new(MemoryLeaseStore::new());
    let mut c = cfg("aaaa", "boot-1");
    c.per_user_files = vec!["volume-data.json".into()];
    let mut a = env.lease(c, 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let (node, m) = env.markers().await.remove(0);
    assert_eq!(m.per_user_files, ["volume-data.json"]);
    // The sidecar names rule it reads names by (informational).
    assert_eq!(m.sidecar_rule, bunko_core::sidecar_names::SIDECAR_RULE);
    let raw: serde_json::Value =
        serde_json::from_slice(&env.fake.content(&node.pid).unwrap()).unwrap();
    let keys: Vec<&String> = raw.as_object().unwrap().keys().collect();
    assert_eq!(
        keys.last().map(|k| k.as_str()),
        Some("per_user_files"),
        "{raw}"
    );
    drop(a);

    let mut c = cfg("aaaa", "boot-2");
    c.last_boot_id = Some("boot-1".into());
    c.per_user_files = vec!["volume-data.json".into(), "history/".into()];
    let mut a2 = env.lease(c, 0, store);
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    let after = env.markers().await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1.per_user_files, ["volume-data.json", "history/"]);
}

/// The marker says this Bunko keeps a shared `curated` layer (D27): a cloud-direct
/// reader publishes to it. A resume writes it onto a marker from before 0.8.
#[tokio::test(start_paused = true)]
async fn the_marker_says_bunko_keeps_the_curated_layer() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let store: Arc<dyn LeaseStore> = Arc::new(MemoryLeaseStore::new());
    let mut c = cfg("aaaa", "boot-1");
    c.curated = false;
    let mut a = env.lease(c, 0, store.clone());
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let (node, m) = env.markers().await.remove(0);
    assert!(!m.curated);
    let raw: serde_json::Value =
        serde_json::from_slice(&env.fake.content(&node.pid).unwrap()).unwrap();
    assert_eq!(raw["curated"], false, "{raw}");
    drop(a);

    let mut c = cfg("aaaa", "boot-2");
    c.last_boot_id = Some("boot-1".into());
    assert!(c.curated, "on by default");
    let mut a2 = env.lease(c, 0, store);
    assert_eq!(a2.claim().await.unwrap(), LeaseState::Holder);
    let (node, m) = env.markers().await.remove(0);
    assert!(m.curated);
    let raw: serde_json::Value =
        serde_json::from_slice(&env.fake.content(&node.pid).unwrap()).unwrap();
    assert_eq!(raw["curated"], true, "{raw}");
}

// ---- the merged root (duplicate `mokuro-reader` folders) ---------------------------

/// Another top-level `mokuro-reader` beside the env's (Drive and MEGA allow it).
fn second_root(env: &Env) -> Pid {
    env.fake
        .reader_mkdir_in(&env.fake.account_root(), "mokuro-reader")
        .pid
}

/// Our markers per folder: `(parent, pid)`.
async fn ours_in(env: &Env, roots: &[Pid], id: &str) -> Vec<(Pid, Pid)> {
    let mut out = Vec::new();
    for r in roots {
        let (nodes, _) = env.fake.find_named(r, MARKER_NAME).await.unwrap();
        for n in nodes {
            let m = Marker::parse(&env.fake.content(&n.pid).unwrap()).unwrap();
            if m.instance_id == id {
                out.push((r.clone(), n.pid));
            }
        }
    }
    out
}

#[tokio::test(start_paused = true)]
async fn markers_in_every_root_member_are_read() {
    for make in [
        FakeBackend::drive_like as fn() -> FakeBackend,
        FakeBackend::mega_like,
    ] {
        let env = Env::new(make()).await;
        let other = second_root(&env);
        // A fresh holder in the second root member.
        env.inject_in(&other, &foreign("zzzz", 5, env.fake.now_ms()))
            .await;
        let roots = vec![env.root.clone(), other.clone()];
        let mut a = env
            .lease_mem(cfg("aaaa", "a-boot"), 0)
            .following(Arc::new(move || roots.clone()));
        let s = a.claim().await.unwrap();
        assert_eq!(holder_of(&s).unwrap().instance_id, "zzzz");
        assert!(
            ours_in(&env, &[env.root.clone(), other], "aaaa")
                .await
                .is_empty(),
            "standby writes nothing"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_marker_follows_the_canonical_root() {
    for (name, make) in [
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("mega_like", FakeBackend::mega_like),
    ] {
        let env = Env::new(make()).await;
        let roots = Arc::new(Mutex::new(vec![env.root.clone()]));
        let r2 = roots.clone();
        let mut c = cfg("aaaa", "a-boot");
        c.heartbeat_new_node = name == "mega_like";
        let mut a = env
            .lease_mem(c, 0)
            .following(Arc::new(move || r2.lock().clone()));
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
        let old = ours_in(&env, std::slice::from_ref(&env.root), "aaaa").await;
        assert_eq!(old.len(), 1, "{name}");
        // Another root becomes canonical (a top-level one, found first).
        let canon = second_root(&env);
        *roots.lock() = vec![canon.clone(), env.root.clone()];
        assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held, "{name}");
        let now = ours_in(&env, &[canon.clone(), env.root.clone()], "aaaa").await;
        assert_eq!(now.len(), 1, "{name}: {now:?}");
        assert_eq!(now[0].0, canon, "{name}: in the canonical root");
        if name == "drive_like" {
            assert_eq!(now[0].1, old[0].1, "moved, the same node");
            assert!(env.fake.deleted_log().is_empty());
        } else {
            assert_eq!(env.fake.deleted_log(), [old[0].1.clone()], "a new node");
        }
        assert_eq!(a.record().marker_pid.as_deref(), Some(now[0].1.as_str()));
        // And stays there.
        assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held, "{name}");
        let again = ours_in(&env, &[canon.clone(), env.root.clone()], "aaaa").await;
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].0, canon);
    }
}

#[tokio::test(start_paused = true)]
async fn the_marker_carries_dedup() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut c = cfg("aaaa", "a-boot");
    c.dedup = true;
    let mut a = env.lease_mem(c, 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let m = env.markers().await;
    assert!(m[0].1.dedup);
    // A marker without the key (an older Bunko's) reads as false.
    let v = serde_json::json!({"kind": "mokuro-bunko", "instance_id": "x", "epoch": 1});
    assert!(!Marker::parse(v.to_string().as_bytes()).unwrap().dedup);
}

/// A library has one marker file. A Bunko claiming a library whose marker is another
/// install's, gone stale, writes into that file instead of beside it, on every
/// provider (Drive and MEGA allow two files of one name; others do not).
#[tokio::test(start_paused = true)]
async fn a_claim_takes_the_stale_marker_file_over() {
    for (name, make) in profiles() {
        let env = Env::new(make()).await;
        let mut old = env.lease_mem(cfg("oldd", "o-boot"), 0);
        assert_eq!(old.claim().await.unwrap(), LeaseState::Holder, "{name}");
        let file = env.markers().await[0].0.pid.clone();
        drop(old);
        tokio::time::advance(Duration::from_secs(3 * 3600)).await;
        let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
        assert_eq!(a.claim().await.unwrap(), LeaseState::Holder, "{name}");
        assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held, "{name}");
        let all = env.markers().await;
        assert_eq!(all.len(), 1, "{name}: one marker file: {all:?}");
        assert_eq!(all[0].1.instance_id, "aaaa", "{name}");
        assert_eq!(all[0].1.epoch, 2, "{name}: max(seen) + 1");
        if name != "mega_like" {
            // MEGA has no in-place update: a rewrite is a new node.
            assert_eq!(all[0].0.pid, file, "{name}: the same file");
        }
    }
}

/// Copies an earlier Bunko left beside the marker (it wrote its own file next to
/// another's) go to the trash once this one holds the lease; a fresh one stays.
#[tokio::test(start_paused = true)]
async fn the_holder_trashes_stale_duplicate_marker_files() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let first = env.inject(&foreign("oldd", 1, env.fake.now_ms())).await;
    let second = env.inject(&foreign("ynge", 2, env.fake.now_ms())).await;
    tokio::time::advance(Duration::from_secs(3 * 3600)).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
    let all = env.markers().await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].1.instance_id, "aaaa");
    // It took over the top-ranked file (epoch 2) and trashed the other.
    assert_eq!(all[0].0.pid, second.pid);
    assert_eq!(env.fake.trashed_log(), std::slice::from_ref(&first.pid));
}

/// Only the holder tidies: a Bunko in standby touches no marker file.
#[tokio::test(start_paused = true)]
async fn a_standby_bunko_trashes_nothing() {
    let env = Env::new(FakeBackend::drive_like()).await;
    env.inject(&foreign("oldd", 1, env.fake.now_ms())).await;
    tokio::time::advance(Duration::from_secs(3 * 3600)).await;
    env.inject(&foreign("hold", 5, env.fake.now_ms())).await;
    let mut b = env.lease_mem(cfg("bbbb", "b-boot"), 0);
    let s = b.claim().await.unwrap();
    assert_eq!(holder_of(&s).unwrap().instance_id, "hold");
    assert!(env.fake.trashed_log().is_empty());
    assert_eq!(env.markers().await.len(), 2, "standby writes nothing");
}

/// Drive's name search can lag behind its files. A heartbeat whose listing misses the
/// holder's own marker file still rewrites that file (it knows its id), and never
/// writes a second one beside it.
#[tokio::test(start_paused = true)]
async fn a_search_that_misses_our_marker_writes_no_second_file() {
    let env = Env::new(FakeBackend::drive_like()).await;
    let mut a = env.lease_mem(cfg("aaaa", "a-boot"), 0);
    assert_eq!(a.claim().await.unwrap(), LeaseState::Holder);
    let file = env.markers().await[0].0.pid.clone();
    env.fake.hide_from_search(&file);
    tokio::time::advance(Duration::from_secs(300)).await;
    assert_eq!(a.heartbeat().await.unwrap(), Heartbeat::Held);
    env.fake.search_catches_up();
    let all = env.markers().await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].0.pid, file, "the same file");
    assert_eq!(all[0].1.instance_id, "aaaa");
    assert!(env.fake.deleted_log().is_empty() && env.fake.trashed_log().is_empty());
}
