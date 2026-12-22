//! The generation upgrade on a cloud library (D4, the in-memory `FakeBackend`): the same
//! rules as on a local one (`ocr_upgrade_edited.rs`). An outdated main sidecar is
//! replaced outright, with no copy kept, whoever wrote it (owner decision, 2026-11-01);
//! the node a swap replaces is never deleted for good (D16: a provider whose replace
//! makes a new node has the old one trashed, one that replaces in place keeps it as a
//! revision where it keeps any); a failed upload skips the volume until the next
//! census; a reader's overwrite of a Bunko-written main sidecar forgets its row, so the
//! next census upgrades it; a layer is swapped in only on proof that Bunko wrote it
//! (its seal), and unstamped layers are never swapped in or deleted.

// Fixtures are checked with std::fs on purpose (none here touch the cloud through it).
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::config::LibraryBackend;
use bunko_db::OcrSidecar;
use bunko_remote::backend::BErr;
use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_server::app::{ServeOptions, Services};
use bunko_server::ocr::upgrade::{Upgrade, Verdict};
use bunko_store::{Durability, Mode, Origin, WriteIntent};
use serde_json::Value;
use sha2::Digest;

const ROOT: &str = "mokuro-reader";

const LEGACY: &str = r#"{"version": "0.2.1", "title": "S", "volume": "Vol 1", "pages": [{"img_path": "001.jpg", "blocks": []}, {"img_path": "002.jpg", "blocks": []}, {"img_path": "003.jpg", "blocks": []}]}"#;
/// A hayai-nova sidecar as 0.7 wrote it: its block carries no `revision` (read as 1).
/// A test that means the engine's output of today takes [`hayai`].
const HAYAI: &str = r#"{"version":"0.2.5","title":"S","volume":"Vol 1","volume_uuid":"vu","ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga","patch_budget":512},"pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]},{"img_path":"003.jpg","blocks":[]}]}"#;
const HAYAI_UNSTAMPED: &str = r#"{"version":"0.2.5","title":"S","volume":"Vol 1","volume_uuid":"vu","pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]},{"img_path":"003.jpg","blocks":[]}]}"#;
const BUNKO_OLD: &str = r#"{"version":"0.2.1","title":"S","volume":"Vol 1","ocr_engine":{"id":"mokuro","generator":"mokuro-bunko 0.5.3"},"pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]},{"img_path":"003.jpg","blocks":[]}]}"#;

/// [`HAYAI`] from a processor that is up to date: the primary's recipe at the engine's
/// current revision (`bunko_layout::sidecar::engine_revision`), whatever that is today.
fn hayai() -> &'static str {
    static CURRENT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let revision = bunko_layout::sidecar::engine_revision("hayai-nova");
        HAYAI.replace(
            r#""id":"hayai-nova","#,
            &format!(r#""id":"hayai-nova","revision":{revision},"#),
        )
    });
    &CURRENT
}

fn cbz(pages: usize) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for i in 0..pages {
        z.start_file(
            format!("{:03}.jpg", i + 1),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        z.write_all(b"fake image bytes").unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// `content` as Bunko's OCR install leaves it: sealed (D4's proof, carried by the file).
fn sealed(content: &str) -> String {
    let mut v = bunko_layout::json::Value::parse(content).unwrap();
    bunko_layout::seal::seal(&mut v).expect("an ocr_engine block to seal")
}

fn no_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.retry_base = Duration::from_millis(50);
}

struct Cloud {
    dir: tempfile::TempDir,
    services: Services,
    fake: Arc<FakeBackend>,
}

/// `f` on a blocking thread (the store blocks on its own runtime).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    bunko_core::mem::spawn_blocking(f).await.unwrap()
}

/// The lease runs (a claim holds the library once its marker is written).
fn with_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = true;
    c.retry_base = Duration::from_millis(50);
}

impl Cloud {
    /// A server over `fake`, with the reader's files already in it, after its first sync.
    async fn start(fake: Arc<FakeBackend>) -> Cloud {
        Cloud::start_tuned(fake, no_lease).await
    }

    /// [`Cloud::start`] with the store's settings tuned by `tune`.
    async fn start_tuned(
        fake: Arc<FakeBackend>,
        tune: fn(&mut bunko_remote::RemoteStoreConfig),
    ) -> Cloud {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(tune));
        let mut c = Config::default();
        c.storage.base_path = base;
        c.storage.library.backend = LibraryBackend::GDrive;
        c.server.serve_readers = false;
        c.ocr.autobench = false;
        c.catalog.enrich_community = false;
        c.ocr.upgrade.enabled = true;
        c.ocr.upgrade.replace = vec!["mokuro-legacy".into(), "mokuro".into()];
        let services = Services::new(c, None, &ServeOptions::default()).unwrap();
        let storage = services.storage.clone().expect("a cloud library");
        assert!(storage.connected(), "{:?}", storage.problem());
        assert!(
            blocking(move || storage.wait_steady(Duration::from_secs(20))).await,
            "the first sync finishes"
        );
        Cloud {
            dir,
            services,
            fake,
        }
    }

    fn lib(&self, rel: &str) -> PathBuf {
        self.services.core.layout.library().join(rel)
    }

    fn up(&self) -> Arc<Upgrade> {
        self.services.ocr.upgrade().clone()
    }

    fn store(&self) -> &Arc<bunko_remote::RemoteStore<FakeBackend>> {
        self.services
            .storage
            .as_ref()
            .unwrap()
            .fake_store()
            .unwrap()
    }

    fn put(&self, rel: &str, bytes: &str) {
        self.fake
            .reader_put(&format!("{ROOT}/{rel}"), bytes.as_bytes());
    }

    fn cloud_bytes(&self, rel: &str) -> Option<String> {
        let n = self.fake.node_at(&format!("{ROOT}/{rel}"))?;
        Some(String::from_utf8(self.fake.content(&n.pid)?).unwrap())
    }

    fn cloud_json(&self, rel: &str) -> Option<Value> {
        serde_json::from_str(&self.cloud_bytes(rel)?).ok()
    }

    /// Pick up the reader's changes now.
    async fn sync(&self) {
        self.store().feed().poll_now();
        let store = self.store().clone();
        assert!(blocking(move || store.wait_steady(Duration::from_secs(20))).await);
    }

    /// The census verdict, judged afresh.
    async fn judge(&self, rel: &str) -> Verdict {
        let (up, cbz, rel) = (self.up(), self.lib(rel), rel.to_string());
        blocking(move || {
            let (config, rows) = (up.config.lock().clone(), up.rows.lock().clone());
            up.configure(&config, &rows);
            up.judge(&cbz, &rel).1
        })
        .await
    }

    async fn upgrade_direct(&self, rel: &str) -> Result<PathBuf, String> {
        let Verdict::Ready(layer) = self.judge(rel).await else {
            panic!("{rel}: a matching layer is ready");
        };
        let (up, cbz) = (self.up(), self.lib(rel));
        blocking(move || up.direct_replace(&cbz, &layer)).await
    }

    async fn upgrade_generated(&self, rel: &str, result: &str) -> Result<PathBuf, String> {
        let out = self
            .dir
            .path()
            .join(format!("result-{}.mokuro", sha(rel.as_bytes())));
        std::fs::write(&out, result).unwrap();
        let (up, cbz) = (self.up(), self.lib(rel));
        blocking(move || up.swap(&cbz, &out, "generated")).await
    }

    fn upgrade_audits(&self) -> Vec<Value> {
        self.services
            .db
            .list_audit_events(200, None)
            .unwrap()
            .into_iter()
            .filter(|e| e.action == "ocr_sidecar_upgraded")
            .map(|e| serde_json::from_str(e.details.as_deref().unwrap()).unwrap())
            .collect()
    }

    /// `bytes` published at `rel` by Bunko itself, sealed as an OCR install seals them
    /// (D4's proof), with the row an OCR install records.
    async fn bunko_put(&self, rel: &str, bytes: &'static str, engine: &str, detector: &str) {
        let dest = self.lib(rel);
        let content = sealed(bytes);
        blocking(move || {
            let tmp = dest.with_file_name(format!(
                ".{}.part",
                dest.file_name().unwrap().to_string_lossy()
            ));
            let mut f = bunko_store::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .unwrap();
            f.write_all(content.as_bytes()).unwrap();
            drop(f);
            let intent = WriteIntent::new(
                Mode::CreateNew,
                Origin::Ocr {
                    claim: "c-1".into(),
                },
                Durability::Sync,
            );
            bunko_store::fs::publish(&tmp, &dest, &intent).unwrap();
        })
        .await;
        self.proof(rel, bytes, engine, detector);
    }

    /// The row an OCR install records at `rel` (whoever wrote the file). A row is no
    /// proof: only the file's seal is.
    fn proof(&self, rel: &str, _bytes: &str, engine: &str, detector: &str) {
        self.services
            .db
            .record_ocr_sidecar(&OcrSidecar {
                sidecar_path: rel.into(),
                volume_key: format!("{}.cbz", rel.split('.').next().unwrap()),
                generation_id: "g-1".into(),
                generation_name: engine.into(),
                machine: "local".into(),
                engine: Some(engine.into()),
                detector: Some(detector.into()),
                ..Default::default()
            })
            .unwrap();
    }

    async fn bunko_layer(&self, rel: &str) {
        self.bunko_put(rel, hayai(), "hayai-nova", "ppocr-manga")
            .await;
    }
}

/// No copy of the replaced main sidecar: no layer beside it in the cloud, none uploaded,
/// and the audit names none.
fn assert_no_copy(cloud: &Cloud, fake: &FakeBackend, vol: &str) {
    let mut names = fake.upload_log();
    names.retain(|n| n.starts_with(&format!("{vol}.")) && n.ends_with(".mokuro"));
    names.retain(|n| n != &format!("{vol}.mokuro") && n != &format!("{vol}.hayai-nova.mokuro"));
    assert!(names.is_empty(), "no layer uploaded: {names:?}");
    for id in ["pre-upgrade", "previous-ocr"] {
        assert!(
            cloud
                .cloud_bytes(&format!("Series/{vol}.{id}.mokuro"))
                .is_none(),
            "{vol}: no {id} layer"
        );
    }
    let audit = &cloud.upgrade_audits()[0];
    assert_eq!(audit["replaced"], true, "{audit}");
    assert!(audit.get("preserved_as").is_none(), "{audit}");
}

fn library(fake: &FakeBackend, main: &str) {
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3));
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), main.as_bytes());
}

/// MEGA-like: a replace is a new node, and the old one is never deleted for good; no
/// copy is uploaded before or after the swap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stamp_less_cloud_sidecar_is_replaced_with_no_copy_and_never_deleted_for_good() {
    let fake = Arc::new(FakeBackend::mega_like());
    library(&fake, LEGACY);
    let cloud = Cloud::start(fake.clone()).await;
    cloud.bunko_layer("Series/Vol 1.hayai-nova.mokuro").await;
    let old = fake
        .node_at(&format!("{ROOT}/Series/Vol 1.mokuro"))
        .unwrap();
    cloud.upgrade_direct("Series/Vol 1.cbz").await.unwrap();

    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(sealed(hayai()).as_str())
    );
    assert_no_copy(&cloud, &fake, "Vol 1");
    let store = cloud.store().clone();
    assert!(blocking(move || store.wait_outbox_idle(Duration::from_secs(20))).await);
    // The old node is no longer live, and was never deleted for good. (The fake's MEGA
    // replace drops the old node itself, so SUPERSEDE_OLD finds nothing left to trash
    // here; when it does find one, an `Upgrade` swap always trashes it.)
    assert!(
        fake.node_at(&format!("{ROOT}/Series/Vol 1.mokuro"))
            .is_some_and(|n| n.pid != old.pid)
    );
    assert!(
        !fake.deleted_log().contains(&old.pid),
        "never deleted for good"
    );
    assert_eq!(cloud.judge("Series/Vol 1.cbz").await, Verdict::Current);
}

/// Drive-like: the replace is a new version of the same node; the old content stays a
/// provider revision, nothing is deleted for good, and no copy is written beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stamp_less_cloud_sidecar_is_replaced_in_place_with_no_copy() {
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, LEGACY);
    let cloud = Cloud::start(fake.clone()).await;
    let old = fake
        .node_at(&format!("{ROOT}/Series/Vol 1.mokuro"))
        .unwrap();
    let (trashed, deleted) = (fake.trashed_log().len(), fake.deleted_log().len());
    cloud
        .upgrade_generated("Series/Vol 1.cbz", hayai())
        .await
        .unwrap();
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(hayai())
    );
    let now = fake
        .node_at(&format!("{ROOT}/Series/Vol 1.mokuro"))
        .unwrap();
    assert_eq!(now.pid, old.pid, "replaced in place");
    assert_ne!(now.cver, old.cver);
    assert_no_copy(&cloud, &fake, "Vol 1");
    let store = cloud.store().clone();
    assert!(blocking(move || store.wait_outbox_idle(Duration::from_secs(20))).await);
    assert_eq!(
        fake.deleted_log().len(),
        deleted,
        "nothing deleted for good"
    );
    assert_eq!(fake.trashed_log().len(), trashed, "nothing else trashed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_upload_skips_the_cloud_volume_until_the_next_census() {
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, LEGACY);
    let cloud = Cloud::start(fake.clone()).await;
    cloud.bunko_layer("Series/Vol 1.hayai-nova.mokuro").await;
    fake.fail_next(
        FakeOp::Upload,
        BErr::Fatal("the provider refused it".into()),
    );
    let err = cloud.upgrade_direct("Series/Vol 1.cbz").await.unwrap_err();
    assert!(err.contains("could not install"), "{err}");
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(LEGACY)
    );
    assert!(cloud.upgrade_audits().is_empty());

    cloud.upgrade_direct("Series/Vol 1.cbz").await.unwrap();
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(sealed(hayai()).as_str())
    );
    assert_no_copy(&cloud, &fake, "Vol 1");
}

/// Bunko's own `<Vol>.mokuro`, then the reader saves a correction over it in the
/// cloud: the row no longer describes the file, so the census sees the old recipe and
/// upgrades it, with no copy of the reader's bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_overwrite_in_the_cloud_forgets_the_row_and_is_upgraded() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3));
    let cloud = Cloud::start(fake.clone()).await;
    // Bunko writes the main sidecar and records it, as an OCR install does.
    let bare = cloud.lib("Series/Vol 1.mokuro");
    blocking(move || {
        let tmp = bare.with_file_name(".Vol 1.mokuro.part");
        let mut f = bunko_store::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .unwrap();
        f.write_all(hayai().as_bytes()).unwrap();
        drop(f);
        let intent = WriteIntent::new(
            Mode::CreateNew,
            Origin::Ocr {
                claim: "c-1".into(),
            },
            Durability::Sync,
        );
        bunko_store::fs::publish(&tmp, &bare, &intent).unwrap();
    })
    .await;
    cloud.proof("Series/Vol 1.mokuro", hayai(), "hayai-nova", "ppocr-manga");
    assert_eq!(cloud.judge("Series/Vol 1.cbz").await, Verdict::Current);

    // The reader re-uploads it from its DB: no stamp.
    cloud.put("Series/Vol 1.mokuro", LEGACY);
    cloud.sync().await;
    let db = cloud.services.db.clone();
    let until = Instant::now() + Duration::from_secs(10);
    while db.get_ocr_sidecar("Series/Vol 1.mokuro").unwrap().is_some() {
        assert!(Instant::now() < until, "the overwrite forgets the row");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(cloud.judge("Series/Vol 1.cbz").await, Verdict::NeedsOcr);
    cloud
        .upgrade_generated("Series/Vol 1.cbz", hayai())
        .await
        .unwrap();
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(hayai())
    );
    assert_no_copy(&cloud, &fake, "Vol 1");
}

/// Every outdated main sidecar is replaced with no copy: Bunko's own (sealed), a
/// stamped one a reader uploaded, one whose row matches but whose bytes Bunko did not
/// seal; reader-uploaded layers, stamped or not, are never swapped in or deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_outdated_cloud_main_is_replaced_without_a_copy_and_layers_stay() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3));
    // Vol 2: a reader pushed the hayai-nova layer back without its stamp; its row
    // still names hayai-nova. A person's own layer, with no row, beside it.
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3));
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.mokuro"), LEGACY.as_bytes());
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 2.hayai-nova.mokuro"),
        HAYAI_UNSTAMPED.as_bytes(),
    );
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 2.mine.mokuro"),
        HAYAI_UNSTAMPED.as_bytes(),
    );
    // Vol 3: a reader's upload carrying Bunko's stamp, beside a layer a reader uploaded
    // with the matching stamp. Vol 4: the same stamped main, with a row whose sha256
    // matches it, but the version is not one Bunko wrote.
    for v in ["Vol 3", "Vol 4"] {
        fake.reader_put(&format!("{ROOT}/Series/{v}.cbz"), &cbz(3));
        fake.reader_put(&format!("{ROOT}/Series/{v}.mokuro"), BUNKO_OLD.as_bytes());
    }
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 3.hayai-nova.mokuro"),
        hayai().as_bytes(),
    );
    let cloud = Cloud::start(fake.clone()).await;
    cloud
        .bunko_put("Series/Vol 1.mokuro", BUNKO_OLD, "mokuro", "ctd")
        .await;
    cloud.bunko_layer("Series/Vol 1.hayai-nova.mokuro").await;

    cloud.upgrade_direct("Series/Vol 1.cbz").await.unwrap();
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(sealed(hayai()).as_str())
    );
    assert_no_copy(&cloud, &fake, "Vol 1");

    // Vol 3: the reader-uploaded stamped layer is no source; a job's result replaces
    // the stamped main.
    assert_eq!(cloud.judge("Series/Vol 3.cbz").await, Verdict::NeedsOcr);
    let (up, cbz3, layer3) = (
        cloud.up(),
        cloud.lib("Series/Vol 3.cbz"),
        cloud.lib("Series/Vol 3.hayai-nova.mokuro"),
    );
    let err = blocking(move || up.direct_replace(&cbz3, &layer3))
        .await
        .unwrap_err();
    assert!(err.contains("not proven"), "{err}");
    cloud
        .upgrade_generated("Series/Vol 3.cbz", hayai())
        .await
        .unwrap();
    assert_no_copy(&cloud, &fake, "Vol 3");
    assert_eq!(
        cloud
            .cloud_bytes("Series/Vol 3.hayai-nova.mokuro")
            .as_deref(),
        Some(hayai()),
        "never deleted"
    );

    // Vol 4: the row alone is no proof: only the file's seal is.
    cloud.proof("Series/Vol 4.mokuro", BUNKO_OLD, "mokuro", "ctd");
    assert_eq!(cloud.judge("Series/Vol 4.cbz").await, Verdict::NeedsOcr);
    cloud
        .upgrade_generated("Series/Vol 4.cbz", hayai())
        .await
        .unwrap();
    assert_no_copy(&cloud, &fake, "Vol 4");

    cloud
        .services
        .db
        .record_ocr_sidecar(&OcrSidecar {
            sidecar_path: "Series/Vol 2.hayai-nova.mokuro".into(),
            volume_key: "Series/Vol 2.cbz".into(),
            generation_id: "g-2".into(),
            generation_name: "hayai-nova".into(),
            machine: "local".into(),
            engine: Some("hayai-nova".into()),
            detector: Some("ppocr-manga".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(cloud.judge("Series/Vol 2.cbz").await, Verdict::NeedsOcr);
    let (up, cbz2, layer) = (
        cloud.up(),
        cloud.lib("Series/Vol 2.cbz"),
        cloud.lib("Series/Vol 2.hayai-nova.mokuro"),
    );
    let err = blocking(move || up.direct_replace(&cbz2, &layer))
        .await
        .unwrap_err();
    assert!(err.contains("not proven"), "{err}");
    let trashed = fake.trashed_log().len();
    cloud
        .upgrade_generated("Series/Vol 2.cbz", hayai())
        .await
        .unwrap();
    assert_no_copy(&cloud, &fake, "Vol 2");
    for layer in ["Series/Vol 2.hayai-nova.mokuro", "Series/Vol 2.mine.mokuro"] {
        assert_eq!(
            cloud.cloud_bytes(layer).as_deref(),
            Some(HAYAI_UNSTAMPED),
            "{layer} untouched"
        );
    }
    assert_eq!(cloud.judge("Series/Vol 2.cbz").await, Verdict::Current);
    assert_eq!(fake.trashed_log().len(), trashed, "nothing trashed");
}

/// An OCR result for `cbz` installed as the collector installs it, as `row`.
async fn collect(
    cloud: &Cloud,
    cbz: &str,
    row: bunko_core::generations::Generation,
    result: String,
) -> bunko_server::ocr::collect::Outcome {
    let job = bunko_server::ocr::types::Job::new(cbz, &row.id);
    collect_job(cloud, job, row, result, None).await
}

/// [`collect`] of `job` (an upgrade job when `upgrade` is given).
async fn collect_job(
    cloud: &Cloud,
    job: bunko_server::ocr::types::Job,
    row: bunko_core::generations::Generation,
    result: String,
    upgrade: Option<Arc<Upgrade>>,
) -> bunko_server::ocr::collect::Outcome {
    let cbz = job.rel.to_string();
    let dir = cloud
        .dir
        .path()
        .join(format!("spool-{}", sha(cbz.as_bytes())));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("result.mokuro");
    std::fs::write(&out, result).unwrap();
    let layout = cloud.services.core.layout.clone();
    let req = bunko_server::ocr::collect::CollectRequest {
        job,
        rows: vec![
            bunko_core::generations::default_generation("g-1"),
            row.clone(),
        ],
        row,
        library: layout.library(),
        inbox: layout.inbox(),
        result: out,
        expected_sha256: None,
        stamp: None,
        machine: "local".into(),
        account: None,
        runner_build: None,
        pages: Some(3),
        failed_pages: Some(0),
        generator: "mokuro-bunko test".into(),
        db: Some(cloud.services.db.clone()),
        facts: Arc::new(bunko_server::ocr::types::FileFacts),
        locks: Arc::new(bunko_library::service::NoPathLocks),
        sid: "s-1".into(),
        claim: "c-1".into(),
        congestion: None,
        upgrade,
    };
    blocking(move || bunko_server::ocr::collect::run(req).outcome).await
}

/// An upgrade job's result that arrives while this Bunko is still claiming the cloud
/// library (its marker write, §9.2, held here by the fake provider): the swap is a Sync
/// write, which the store refuses
/// until it holds the library. That is no failure of the volume: the job goes back to
/// the queue (`Held`), and the cloud's main sidecar is as it was, with nothing left in
/// the outbox. (It failed with the store's refusal hidden behind "No such file or
/// directory": the store had moved the result into its outbox and dropped it, and the
/// copy fallback then found no file.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_result_while_the_library_is_being_claimed_is_held() {
    use bunko_server::ocr::collect::Outcome;
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, LEGACY);
    let _hold = fake.hold_marker_writes();
    let cloud = Cloud::start_tuned(fake.clone(), with_lease).await;
    let store = cloud.store().clone();
    let claiming =
        || store.lease().map(|l| l.event()) == Some(bunko_remote::status::LeaseEvent::Claiming);
    let until = Instant::now() + Duration::from_secs(20);
    while !claiming() {
        assert!(Instant::now() < until, "the claim");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cloud.judge("Series/Vol 1.cbz").await, Verdict::NeedsOcr);
    let primary = bunko_core::generations::default_generation("g-1");
    let job = bunko_server::ocr::types::Job::upgrade("Series/Vol 1.cbz", &primary.id);
    let outcome = collect_job(&cloud, job, primary, hayai().to_string(), Some(cloud.up())).await;
    let Outcome::Held(reason) = &outcome else {
        panic!("held, not failed: {outcome:?}");
    };
    assert!(reason.contains("claiming the library"), "{reason}");
    assert!(!reason.contains("No such file"), "{reason}");
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(LEGACY),
        "the cloud's main sidecar is untouched"
    );
    assert!(
        store.outbox().iter().all(|o| !o.dest.ends_with(".mokuro")),
        "{:?}",
        store.outbox()
    );
    assert!(cloud.upgrade_audits().is_empty());
    assert!(claiming(), "still claiming throughout");
}

/// The rename race on a cloud library (critique S6): what a reader moved to the
/// destination while the job ran stays, the result is discarded and no `_1` file is
/// written; Bunko's own sealed layer of an older revision is replaced in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_destination_is_reconciled_never_numbered() {
    use bunko_server::ocr::collect::{Outcome, SUPERSEDED};
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, HAYAI_UNSTAMPED);
    let cloud = Cloud::start(fake.clone()).await;
    let primary = bunko_core::generations::default_generation("g-1");
    let result = |revision: u32| {
        HAYAI.replace(
            r#""id":"hayai-nova","#,
            &format!(r#""id":"hayai-nova","revision":{revision},"#),
        )
    };
    let outcome = collect(&cloud, "Series/Vol 1.cbz", primary, result(1)).await;
    assert_eq!(outcome, Outcome::Superseded(SUPERSEDED.into()));
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(HAYAI_UNSTAMPED)
    );
    assert!(cloud.cloud_bytes("Series/Vol 1_1.mokuro").is_none());

    // A layer Bunko wrote at revision 1, its row now at revision 2.
    let mut fast = bunko_core::generations::default_generation("g-2");
    fast.name = "fast".into();
    fast.primary = false;
    let old = sealed(&result(1));
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.fast.mokuro"), old.as_bytes());
    cloud.sync().await;
    let outcome = collect(&cloud, "Series/Vol 1.cbz", fast.clone(), result(2)).await;
    assert!(matches!(outcome, Outcome::Installed(_)), "{outcome:?}");
    let now = cloud.cloud_json("Series/Vol 1.fast.mokuro").unwrap();
    assert_eq!(now["ocr_engine"]["revision"], 2);
    assert!(cloud.cloud_bytes("Series/Vol 1.fast_1.mokuro").is_none());
    // The same revision again: kept.
    let outcome = collect(&cloud, "Series/Vol 1.cbz", fast, result(2)).await;
    assert_eq!(outcome, Outcome::Superseded(SUPERSEDED.into()));
    assert!(cloud.cloud_bytes("Series/Vol 1.fast_1.mokuro").is_none());
}

/// The `_n` sweep on a cloud library (critique C4-B5): an orphan a reader's version holds
/// (not in the store's ledger) goes to the provider's trash, never deleted for good; one
/// whose canonical name is free is published there first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_orphan_goes_to_the_trash_after_its_canonical_name_is_settled() {
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, LEGACY);
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3));
    let taken = sealed(HAYAI);
    fake.reader_put(&format!("{ROOT}/Series/Vol 1_1.mokuro"), taken.as_bytes());
    // The collector wrote the archive's stem into `volume`.
    let free = sealed(&HAYAI.replace(r#""volume":"Vol 1""#, r#""volume":"Vol 2""#));
    fake.reader_put(&format!("{ROOT}/Series/Vol 2_1.mokuro"), free.as_bytes());
    let cloud = Cloud::start(fake.clone()).await;
    let (trashed, deleted) = (fake.trashed_log().len(), fake.deleted_log().len());
    let (library, db) = (
        cloud.services.core.layout.library(),
        cloud.services.db.clone(),
    );
    let report = blocking(move || {
        bunko_server::ocr::orphans::sweep(
            &library,
            Some(&db),
            &(Arc::new(bunko_library::service::NoPathLocks) as _),
            &[
                "Series/Vol 1_1.mokuro".into(),
                "Series/Vol 2_1.mokuro".into(),
            ],
            Duration::ZERO,
        )
    })
    .await;
    assert_eq!((report.moved, report.removed, report.failed), (1, 1, 0));
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
        Some(LEGACY),
        "the file at the name stays"
    );
    assert_eq!(
        cloud.cloud_bytes("Series/Vol 2.mokuro").as_deref(),
        Some(free.as_str())
    );
    assert!(cloud.cloud_bytes("Series/Vol 1_1.mokuro").is_none());
    assert!(cloud.cloud_bytes("Series/Vol 2_1.mokuro").is_none());
    assert_eq!(
        fake.trashed_log().len(),
        trashed + 2,
        "both orphans trashed"
    );
    assert_eq!(
        fake.deleted_log().len(),
        deleted,
        "nothing deleted for good"
    );
}

fn no_access() -> BErr {
    BErr::Fatal("no access to this folder".into())
}

impl Cloud {
    /// What a walk says of `rel` for `rows`, its volume judged afresh.
    async fn owed(
        &self,
        rel: &str,
        rows: Vec<bunko_core::generations::Generation>,
    ) -> Option<bunko_server::ocr::owed::OwedVolume> {
        self.judge(rel).await;
        let (up, cbz) = (self.up(), self.lib(rel));
        let library = self.services.core.layout.library();
        blocking(move || {
            let facts = bunko_server::ocr::types::FileFacts;
            bunko_server::ocr::owed::compute(&library, &cbz, &rows, &facts, Some(&*up))
        })
        .await
    }

    /// The admin's retry, as far as the store has a part in it.
    async fn release(&self, b: &bunko_server::ocr::owed::Blocked) -> bool {
        let dest = b.dest.clone();
        blocking(move || bunko_server::ocr::owed::release_at(&dest).unwrap()).await
    }
}

/// The provider refuses the new main sidecar for good, or the layer that goes beside a main
/// a reader edited. The job is held, not failed, and the volume is not owed that upgrade
/// again until the admin asks; then it is, and it goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_the_provider_refused_waits_for_the_admin() {
    use bunko_server::ocr::collect::Outcome;
    let edited = {
        let mut v: Value = serde_json::from_str(BUNKO_OLD).unwrap();
        v["edited"] = serde_json::json!({"by": "mokuro-reader", "at": "2026-10-29T00:00:00Z"});
        v.to_string()
    };
    for (main, dest) in [
        (LEGACY, "Series/Vol 1.mokuro"),
        (&*edited, "Series/Vol 1.hayai-nova.mokuro"),
    ] {
        let rel = "Series/Vol 1.cbz";
        let fake = Arc::new(FakeBackend::drive_like());
        library(&fake, main);
        let cloud = Cloud::start(fake.clone()).await;
        let primary = bunko_core::generations::default_generation("g-1");
        let rows = || vec![primary.clone()];
        let owed = cloud.owed(rel, rows()).await.unwrap();
        assert!(owed.upgrade && owed.blocked.is_empty(), "{dest}: {owed:?}");

        fake.refuse_uploads(".mokuro", Some(no_access()));
        let job = || bunko_server::ocr::types::Job::upgrade(rel, &primary.id);
        let run = |c| collect_job(c, job(), primary.clone(), hayai().into(), Some(c.up()));
        let outcome = run(&cloud).await;
        let Outcome::Held(reason) = &outcome else {
            panic!("{dest}: held, not failed: {outcome:?}");
        };
        assert!(reason.contains("no access to this folder"), "{reason}");
        assert_eq!(
            cloud.cloud_bytes("Series/Vol 1.mokuro").as_deref(),
            Some(main)
        );
        let owed = cloud.owed(rel, rows()).await.unwrap();
        assert!(!owed.upgrade && owed.rows.is_empty(), "{dest}: {owed:?}");
        assert_eq!(owed.blocked.len(), 1, "{dest}");
        assert!(owed.blocked[0].upgrade, "{dest}");
        assert!(owed.blocked[0].error.contains("no access to this folder"));
        assert_eq!(owed.blocked[0].dest, cloud.lib(dest));

        fake.refuse_uploads(".mokuro", None);
        assert!(cloud.release(&owed.blocked[0]).await);
        let owed = cloud.owed(rel, rows()).await.unwrap();
        assert!(owed.upgrade && owed.blocked.is_empty(), "{dest}: {owed:?}");
        let outcome = run(&cloud).await;
        assert!(matches!(outcome, Outcome::Installed(_)), "{outcome:?}");
        assert!(cloud.cloud_bytes(dest).unwrap().contains("hayai-nova"));
        assert!(cloud.owed(rel, rows()).await.is_none(), "{dest}");
    }
}

/// A plain result that replaces Bunko's own older layer is a direct write too: refused, the
/// layer waits for the admin. And a volume whose main text was refused has no main text: no
/// upgrade is owed on it, whatever lies beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_result_is_never_taken_for_done() {
    use bunko_server::ocr::collect::Outcome;
    let primary = bunko_core::generations::default_generation("g-1");
    let mut fast = bunko_core::generations::default_generation("g-2");
    fast.name = "fast".into();
    fast.primary = false;
    let rows = || vec![primary.clone(), fast.clone()];
    let ids = |v: &[bunko_server::ocr::owed::Blocked]| {
        let id = |b: &bunko_server::ocr::owed::Blocked| (b.row.to_string(), b.upgrade);
        v.iter().map(id).collect::<Vec<_>>()
    };

    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, hayai());
    let old = hayai().replacen(r#""revision":"#, r#""revision":0,"was":"#, 1);
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 1.fast.mokuro"),
        sealed(&old).as_bytes(),
    );
    // Its layer is Bunko's own and would be swapped in for an outdated main.
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3));
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 2.fast.mokuro"),
        sealed(hayai()).as_bytes(),
    );
    let cloud = Cloud::start(fake.clone()).await;
    let owed = cloud.owed("Series/Vol 1.cbz", rows()).await.unwrap();
    assert_eq!(owed.rows, ["g-2".into()], "{owed:?}");
    fake.refuse_uploads(".mokuro", Some(no_access()));

    let outcome = collect(&cloud, "Series/Vol 1.cbz", fast.clone(), hayai().into()).await;
    assert!(matches!(outcome, Outcome::Held(_)), "{outcome:?}");
    let owed = cloud.owed("Series/Vol 1.cbz", rows()).await.unwrap();
    assert!(owed.rows.is_empty() && !owed.upgrade, "{owed:?}");
    assert_eq!(ids(&owed.blocked), [("g-2".to_string(), false)]);

    // A new main text is taken first, and refused a moment later.
    let outcome = collect(&cloud, "Series/Vol 2.cbz", primary.clone(), hayai().into()).await;
    assert!(matches!(outcome, Outcome::Installed(_)), "{outcome:?}");
    let store = cloud.store().clone();
    assert!(blocking(move || store.wait_outbox_idle(Duration::from_secs(20))).await);
    let owed = cloud.owed("Series/Vol 2.cbz", rows()).await.unwrap();
    assert!(owed.rows.is_empty() && !owed.upgrade, "{owed:?}");
    assert_eq!(ids(&owed.blocked), [("g-1".to_string(), false)]);
}

/// An old sidecar an early beta's upgrade kept as a layer: the clean-up of an upgraded volume
/// removes it.
const KEPT_BY_BETA: &str = r#"{"version":"0.2.1","title":"S","volume":"Vol 1","ocr_engine":{"id":"mokuro","generation":"mokuro","generator":"mokuro-bunko 0.7.0-beta.3","upgraded_from_primary":true},"pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]},{"img_path":"003.jpg","blocks":[]}]}"#;

/// The retry of one volume compares the name it is given with those of the blocked volumes,
/// and does nothing else with it. A path of another folder, with a volume an upgrade's
/// clean-up would find work in, climbing names, names that are no archive's and those of
/// volumes that wait for nothing: no file is looked up, none goes, no call is made and no
/// job is owed. The blocked volume's own name releases it, in any case.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_uses_the_name_it_is_given_for_nothing_but_the_blocked_volumes() {
    use bunko_server::ocr::sched::{Exec, Msg, SchedDeps, Scheduler, Settings};
    let fake = Arc::new(FakeBackend::drive_like());
    library(&fake, hayai());
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3));
    let cloud = Cloud::start(fake.clone()).await;
    let primary = bunko_core::generations::default_generation("g-1");
    fake.refuse_uploads(".mokuro", Some(no_access()));
    collect(&cloud, "Series/Vol 2.cbz", primary.clone(), hayai().into()).await;
    let store = cloud.store().clone();
    assert!(blocking(move || store.wait_outbox_idle(Duration::from_secs(20))).await);

    let outside = tempfile::tempdir().unwrap();
    let there = |name: &str| outside.path().join(name);
    std::fs::write(there("Vol 1.cbz"), cbz(3)).unwrap();
    std::fs::write(there("Vol 1.mokuro"), sealed(hayai())).unwrap();
    std::fs::write(there("Vol 1.mokuro.mokuro"), KEPT_BY_BETA).unwrap();

    let deps = SchedDeps {
        layout: cloud.services.core.layout.clone(),
        db: None,
        facts: Arc::new(bunko_server::ocr::types::FileFacts),
        locks: Arc::new(bunko_library::service::NoPathLocks),
        clock: Arc::new(bunko_sched::rate::ManualClock::new(1_800_000_000.0)),
        exec: Exec::Inline,
        upgrade: Some(cloud.up()),
        generator: "mokuro-bunko test".into(),
        version: "0.8.0-test".into(),
    };
    let abs = there("Vol 1.cbz").to_string_lossy().into_owned();
    let layer = there("Vol 1.mokuro.mokuro");
    let calls = move || {
        use FakeOp::{FindNamed, ListAll, ListDir, Read, Stat, Trash, Update, Upload};
        [
            FindNamed, ListAll, ListDir, Read, Stat, Trash, Update, Upload,
        ]
        .map(|op| fake.calls(op))
    };
    blocking(move || {
        let mut s = Scheduler::new(
            deps,
            Settings {
                rows: vec![primary],
                poll_interval: 30.0,
                local_processing: false,
                concurrency: 1,
                autobench: false,
                upgrade: Default::default(),
                by_volume: false,
                preset: bunko_core::presets::CUSTOM.into(),
            },
        );
        s.handle(Msg::Tick);
        const VOL: &str = "Series/Vol 2.cbz";
        assert_eq!(s.owed.volumes[VOL].blocked.len(), 1);
        let before = (calls(), s.walks, format!("{:?}", s.owed.volumes));
        let climbing = format!("../../../../../../../..{abs}");
        for name in [
            &*abs,
            &climbing,
            "Series/../Series/Vol 2.cbz",
            "./Series/Vol 2.cbz",
            "/Series/Vol 2.cbz",
            "Series/Vol 2",
            "Series/Vol 2.mokuro",
            "Series/Vol 2.cbz/",
            "Series/Vol 1.cbz",
            "Series/Vol 9.cbz",
            "Series",
            "",
            "x",
            "Series/\u{5dfb}",
            "\u{5dfb}",
        ] {
            let released = s.retry_failed(Some(name)).unwrap();
            assert!(
                layer.is_file(),
                "{name}: a file outside the library is gone"
            );
            assert_eq!(released, 0, "{name}");
        }
        let after = (calls(), s.walks, format!("{:?}", s.owed.volumes));
        assert_eq!(after, before);
        assert_eq!(s.retry_failed(Some("series/VOL 2.CBZ")).unwrap(), 1);
        let vol = &s.owed.volumes[VOL];
        assert!(
            vol.blocked.is_empty() && vol.rows == ["g-1".into()],
            "{vol:?}"
        );
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(there("Vol 1.mokuro.mokuro")).unwrap(),
        KEPT_BY_BETA
    );
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 3);
}
