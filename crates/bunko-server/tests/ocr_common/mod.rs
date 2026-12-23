//! Shared harness of the OCR scheduler tests: a scheduler on a manual clock with inline
//! helper work, fake processors speaking `Op`/`Event` over channels, and a library.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bunko_core::StorageLayout;
use bunko_core::config::UpgradeConfig;
use bunko_core::generations::{Generation, default_generation};
use bunko_proto::{Event, Op};
use bunko_sched::rate::ManualClock;
use bunko_server::ocr::sched::{
    Exec, Msg, RegisterInput, RegisterOutcome, SchedDeps, Scheduler, Settings,
};
use bunko_server::ocr::types::{FileFacts, LibraryFacts};
use serde_json::json;
use tokio::sync::mpsc;

/// The manual clock starts a little after the real now (archives written by the test
/// must be older than every failure record, as they would be).
pub fn t0() -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    (now + 100.0).floor()
}

/// The `engine_revisions` map of a processor that is up to date: each of `engines` at
/// this library's current output revision (`bunko_layout::sidecar::engine_revision`).
/// A catalog without the map announces revision 1 of every engine, and the scheduler
/// offers a processor none of the work of an engine it runs at an older revision, so
/// every catalog that stands for a current processor carries this.
pub fn current_revisions<'a>(engines: impl IntoIterator<Item = &'a str>) -> serde_json::Value {
    engines
        .into_iter()
        .map(|e| {
            (
                e.to_string(),
                json!(bunko_layout::sidecar::engine_revision(e)),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The engines the harness's processors run and announce.
pub const ENGINES: [&str; 3] = ["hayai-nova", "paddle-manga", "ppocr-manga"];

/// `content` as Bunko's OCR install leaves it: sealed (`bunko_layout::seal`).
pub fn sealed(content: &str) -> String {
    let mut v = bunko_layout::json::Value::parse(content).unwrap();
    bunko_layout::seal::seal(&mut v).expect("an ocr_engine block to seal")
}

pub struct H {
    pub t0: f64,
    pub dir: tempfile::TempDir,
    pub s: Scheduler,
    pub clock: Arc<ManualClock>,
    /// The database, when the harness has one ([`harness_db`]).
    pub db: Option<Arc<bunko_db::Database>>,
}

pub fn primary() -> Generation {
    default_generation("g-1")
}

pub fn layer(id: &str, name: &str) -> Generation {
    let mut g = default_generation(id);
    g.name = name.into();
    g.primary = false;
    g
}

pub fn settings(rows: Vec<Generation>) -> Settings {
    Settings {
        rows,
        poll_interval: 30.0,
        local_processing: false,
        concurrency: 1,
        autobench: false,
        upgrade: UpgradeConfig::default(),
        by_volume: false,
        preset: bunko_core::presets::CUSTOM.into(),
    }
}

pub fn harness(rows: Vec<Generation>) -> H {
    harness_with(rows, Arc::new(FileFacts))
}

pub fn harness_with(rows: Vec<Generation>, facts: Arc<dyn LibraryFacts>) -> H {
    harness_full(rows, facts, None)
}

/// With generation upgrades configured (`ocr.upgrade`).
pub fn harness_full(
    rows: Vec<Generation>,
    facts: Arc<dyn LibraryFacts>,
    upgrade: Option<UpgradeConfig>,
) -> H {
    harness_inner(rows, facts, upgrade, false)
}

/// [`harness_full`] with a database (provenance rows: the proof a direct replace needs).
pub fn harness_db(
    rows: Vec<Generation>,
    facts: Arc<dyn LibraryFacts>,
    upgrade: Option<UpgradeConfig>,
) -> H {
    harness_inner(rows, facts, upgrade, true)
}

fn harness_inner(
    rows: Vec<Generation>,
    facts: Arc<dyn LibraryFacts>,
    upgrade: Option<UpgradeConfig>,
    with_db: bool,
) -> H {
    let dir = tempfile::tempdir().unwrap();
    let layout = StorageLayout::new(dir.path());
    layout.ensure_directories().unwrap();
    let db = with_db.then(|| {
        Arc::new(
            bunko_db::Database::open_with(
                dir.path().join("mokuro.db"),
                &bunko_db::DbOptions {
                    bcrypt_cost: 4,
                    ..bunko_db::DbOptions::default()
                },
            )
            .unwrap(),
        )
    });
    let up = upgrade.map(|cfg| {
        let u = Arc::new(bunko_server::ocr::upgrade::Upgrade::new(
            layout.library(),
            db.clone(),
            facts.clone(),
            Arc::new(bunko_library::service::NoPathLocks),
            "mokuro-bunko test".into(),
        ));
        u.configure(&cfg, &rows);
        u
    });
    let t0 = t0();
    let clock = Arc::new(ManualClock::new(t0));
    let s = Scheduler::new(
        SchedDeps {
            layout,
            db: db.clone(),
            facts,
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: up,
            generator: "mokuro-bunko test".into(),
            version: "0.7.0-test".into(),
        },
        settings(rows),
    );
    H {
        t0,
        dir,
        s,
        clock,
        db,
    }
}

/// A `.cbz` with `pages` image members.
pub fn write_cbz(path: &Path, pages: usize) {
    write_cbz_of(path, pages, "jpg");
}

/// A `.cbz` with `pages` image members named `NNN.<suffix>`.
pub fn write_cbz_of(path: &Path, pages: usize, suffix: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let f = std::fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        z.start_file(format!("{:03}.{suffix}", i + 1), opts)
            .unwrap();
        z.write_all(b"not really an image").unwrap();
    }
    z.finish().unwrap();
}

/// A fake remote processor's end of the link.
pub struct Proc {
    pub pid: String,
    pub name: String,
    pub ops: mpsc::UnboundedReceiver<Op>,
}

impl H {
    pub fn library(&self) -> PathBuf {
        self.dir.path().join("library")
    }

    /// `bytes` written at the library path `rel` as Bunko's OCR install writes them:
    /// sealed (the proof D4 asks for, carried by the file), with the provenance row.
    pub fn bunko_wrote(&self, rel: &str, bytes: &str, generation: &Generation) {
        let path = self.library().join(rel);
        std::fs::write(&path, sealed(bytes)).unwrap();
        let volume = format!("{}.cbz", rel.split('.').next().unwrap());
        self.db
            .as_ref()
            .expect("a harness with a database")
            .record_ocr_sidecar(&bunko_db::OcrSidecar {
                sidecar_path: rel.into(),
                volume_key: volume,
                generation_id: generation.id.clone(),
                generation_name: generation.name.clone(),
                machine: "local".into(),
                engine: Some(generation.engine.clone()),
                ..Default::default()
            })
            .unwrap();
    }

    pub fn storage(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    pub fn add(&self, rel: &str, pages: usize) -> PathBuf {
        let p = self.library().join(rel);
        write_cbz(&p, pages);
        p
    }

    /// A volume whose pages are JPEG XL (`NNN.jxl`).
    pub fn add_jxl(&self, rel: &str, pages: usize) -> PathBuf {
        let p = self.library().join(rel);
        write_cbz_of(&p, pages, "jxl");
        p
    }

    /// Advance the clock to `t0 + dt` and tick.
    pub fn at(&mut self, dt: f64) {
        self.clock.set(self.t0 + dt);
        self.s.handle(Msg::Tick);
    }

    /// Run `f` on the scheduler as a message (so everything it causes follows).
    pub fn run(&mut self, f: impl FnOnce(&mut Scheduler) + Send + 'static) {
        self.s.handle(Msg::Query(Box::new(f)));
    }

    /// Register + open the socket of a processor that runs every engine.
    pub fn connect(&mut self, name: &str, sessions: u32) -> Proc {
        self.connect_with(name, sessions, json!(ENGINES))
    }

    /// A processor that runs `engines` (a JSON array of ids), each at its current
    /// revision.
    pub fn connect_with(&mut self, name: &str, sessions: u32, engines: serde_json::Value) -> Proc {
        let revisions = current_revisions(
            engines
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str),
        );
        let catalog = json!({"engines": engines, "detectors": ["ppocr-manga"], "devices": [{"id": "cpu", "label": "CPU"}], "engine_revisions": revisions});
        self.connect_catalog(name, sessions, catalog)
    }

    /// A processor with a GPU computing in `formats`, running every engine.
    pub fn connect_gpu(&mut self, name: &str, formats: &[&str]) -> Proc {
        let catalog = json!({
            "engines": ENGINES,
            "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"},
                        {"id": "gpu:0", "label": "GPU 0", "formats": formats, "provider": "cuda", "arch": "sm_89"}],
            "engine_revisions": current_revisions(ENGINES),
        });
        self.connect_catalog(name, 1, catalog)
    }

    /// A processor that runs every engine and says it is mokuro-bunko `version`.
    pub fn connect_version(&mut self, name: &str, sessions: u32, version: &str) -> Proc {
        let catalog = json!({"engines": ENGINES, "detectors": ["ppocr-manga"], "devices": [{"id": "cpu", "label": "CPU"}], "engine_revisions": current_revisions(ENGINES)});
        let host = json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda", "version": version});
        self.connect_host(name, sessions, catalog, host)
    }

    pub fn connect_catalog(
        &mut self,
        name: &str,
        sessions: u32,
        catalog: serde_json::Value,
    ) -> Proc {
        let host = json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda"});
        self.connect_host(name, sessions, catalog, host)
    }

    pub fn connect_host(
        &mut self,
        name: &str,
        sessions: u32,
        catalog: serde_json::Value,
        host: serde_json::Value,
    ) -> Proc {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        let body = json!({
            "protocol": 3,
            "name": name,
            "host": host,
            "catalog": catalog,
            "max_sessions": sessions,
        });
        self.s.handle(Msg::Register {
            input: RegisterInput {
                username: format!("acct-{name}"),
                body,
                account_stamp: None,
            },
            reply,
        });
        let pid = match rx.try_recv().unwrap() {
            RegisterOutcome::Ok(r) => r.processor_id,
            other => panic!("register refused: {other:?}"),
        };
        let (tx, ops) = mpsc::unbounded_channel();
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        self.s.handle(Msg::SocketOpen {
            pid: pid.clone(),
            username: format!("acct-{name}"),
            ops: tx,
            reply,
        });
        rx.try_recv().unwrap().unwrap();
        Proc {
            pid,
            name: name.into(),
            ops,
        }
    }

    pub fn event(&mut self, p: &Proc, event: Event) {
        self.s.handle(Msg::Event {
            pid: p.pid.clone(),
            event,
        });
    }

    /// Answer a volume as done: the sidecar lands where an upload would put it.
    pub fn done(&mut self, p: &Proc, sid: &str, claim: &str, name: &str, pages: u32, seconds: f64) {
        self.done_with(
            p,
            sid,
            claim,
            name,
            pages,
            seconds,
            br#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn done_with(
        &mut self,
        p: &Proc,
        sid: &str,
        claim: &str,
        name: &str,
        pages: u32,
        seconds: f64,
        body: &[u8],
    ) {
        let dir = self.storage().join(".processing").join(sid).join(claim);
        std::fs::create_dir_all(&dir).unwrap();
        let stored = dir.join(bunko_proto::RESULT_FILE);
        std::fs::write(&stored, body).unwrap();
        let sha = bunko_server::ocr::collect::sha256_file(&stored).unwrap();
        self.s.handle(Msg::ResultStored {
            pid: p.pid.clone(),
            sid: sid.into(),
            claim: claim.into(),
            name: name.into(),
            sha256: sha.clone(),
        });
        self.event(
            p,
            Event::VolumeDone {
                sid: sid.into(),
                id: claim.into(),
                pages,
                failed_pages: 0,
                seconds,
                stats: serde_json::Value::Null,
                cpu_pressure: None,
                other_cpu: None,
                sidecar_sha256: Some(sha),
            },
        );
    }
}

impl Proc {
    pub fn drain(&mut self) -> Vec<Op> {
        let mut out = Vec::new();
        while let Ok(op) = self.ops.try_recv() {
            out.push(op);
        }
        out
    }
}

/// `(sid, claim, archive)` of every volume op.
pub fn volumes(ops: &[Op]) -> Vec<(String, String, String)> {
    ops.iter()
        .filter_map(|o| match o {
            Op::Volume(v) => Some((v.sid.clone(), v.claim.clone(), v.archive.clone())),
            _ => None,
        })
        .collect()
}

pub fn opened(ops: &[Op]) -> Vec<String> {
    ops.iter()
        .filter_map(|o| match o {
            Op::OpenSession { sid, .. } => Some(sid.clone()),
            _ => None,
        })
        .collect()
}

pub fn ready(sid: &str) -> Event {
    Event::Ready {
        sid: sid.into(),
        startup_seconds: 1.0,
        weights: Default::default(),
        stage_workers: Default::default(),
        queue_capacity: Default::default(),
        stage_device: Default::default(),
        pipeline: String::new(),
        precision: None,
    }
}

pub fn started(sid: &str, claim: &str, pages: u32) -> Event {
    Event::VolumeStarted {
        sid: sid.into(),
        id: claim.into(),
        pages,
    }
}

pub fn exit(sid: &str, code: Option<i32>) -> Event {
    Event::Exit {
        sid: sid.into(),
        returncode: code,
        unfinished: None,
    }
}

/// A benchmark as a processor of this release says it (`BenchOp.evidence` 1): its
/// `bench_ready`, each trial on a clean 25 s window, and a `bench_done` whose evidence
/// matches them. A test builds the search it means, then spoils what it tests.
pub struct Said {
    pub ready: serde_json::Map<String, serde_json::Value>,
    pub trials: Vec<serde_json::Map<String, serde_json::Value>>,
    pub done: serde_json::Map<String, serde_json::Value>,
    /// The precision phase in order: a format and its trial (None: would not load).
    formats: Vec<(String, Option<u64>)>,
    /// `(phase, candidate)` found unavailable.
    unavailable: Vec<(String, String)>,
    precision_only: bool,
}

pub fn merged(base: &serde_json::Value, over: &serde_json::Value) -> serde_json::Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    for (k, v) in over.as_object().into_iter().flatten() {
        out.insert(k.clone(), v.clone());
    }
    serde_json::Value::Object(out)
}

impl Said {
    /// Where the first load put each stage, and the widths it derived.
    pub fn new(stage_device: serde_json::Value, stage_workers: serde_json::Value) -> Said {
        let keys: Vec<String> = stage_workers.as_object().unwrap().keys().cloned().collect();
        let ready = json!({
            "startup_seconds": 2.0, "model_load_seconds": 1.0, "min_window_seconds": 20.0,
            "pages": 12, "tunable": true, "max_trials": 8, "stage_keys": keys,
            "stage_device": stage_device, "stage_workers": stage_workers,
            "reports_phases": true,
        });
        Said {
            ready: ready.as_object().cloned().unwrap(),
            trials: Vec::new(),
            done: serde_json::Map::new(),
            formats: Vec::new(),
            unavailable: Vec::new(),
            precision_only: false,
        }
    }

    /// A precision-only benchmark: no placement or width phase.
    pub fn precision_only(mut self) -> Said {
        self.precision_only = true;
        self
    }

    /// A clean trial: the first load's widths and devices with `workers` and `devices`
    /// laid over them, in `precision`, at `pps`. Its number.
    pub fn trial(
        &mut self,
        note: &str,
        precision: Option<&str>,
        workers: serde_json::Value,
        devices: serde_json::Value,
        pps: f64,
    ) -> u64 {
        let n = self.trials.len() as u64 + 1;
        let stage_workers = merged(&self.ready["stage_workers"], &workers);
        let capacity: serde_json::Map<String, serde_json::Value> = stage_workers
            .as_object()
            .unwrap()
            .keys()
            .map(|k| (k.clone(), json!(4)))
            .collect();
        let mut t = json!({
            "n": n, "note": note,
            "stage_workers": stage_workers,
            "queue_capacity": capacity,
            "stage_device": merged(&self.ready["stage_device"], &devices),
            "seconds": 30.0, "pages_per_second": pps, "window_seconds": 25.0,
            "pages_measured": 200, "passes": 3, "short_window": false,
            "first_emission_at": 5.0, "last_emission_at": 30.0,
            "accepted": true, "verdict": null, "bottleneck": "engine",
            "stages": [], "queues": [],
            "gpu_busy_pct": 80.0, "cpu_busy_pct": 40.0,
            "failed_pages": 0, "cut_by_deadline": false,
        });
        if let Some(p) = precision {
            t["precision"] = json!(p);
        }
        self.trials.push(t.as_object().cloned().unwrap());
        n
    }

    /// A format trial of the precision phase.
    pub fn format(&mut self, fmt: &str, pps: f64) -> u64 {
        let n = self.trial(
            &format!("precision {fmt}"),
            Some(fmt),
            json!({}),
            json!({}),
            pps,
        );
        self.formats.push((fmt.into(), Some(n)));
        n
    }

    /// A format the engines would not load here.
    pub fn no_format(&mut self, fmt: &str) {
        self.formats.push((fmt.into(), None));
        self.unavailable.push(("precision".into(), fmt.into()));
    }

    /// The CPU side of a placement phase would not load.
    pub fn no_cpu(&mut self, phase: &str) {
        self.unavailable.push((phase.into(), "cpu".into()));
    }

    /// The trial numbered `n`, to spoil.
    pub fn trial_mut(&mut self, n: u64) -> &mut serde_json::Map<String, serde_json::Value> {
        &mut self.trials[(n - 1) as usize]
    }

    /// `bench_done`: complete, its best trial `best`, its precision `precision` in
    /// `mode` (what a format contest picked, or what the row resolved to).
    pub fn done(&mut self, best: u64, precision: Option<&str>, mode: &str) -> &mut Self {
        let w = self.trials[(best - 1) as usize].clone();
        let delta = |table: &str| -> serde_json::Value {
            let base = self.ready[table].as_object().unwrap();
            serde_json::Value::Object(
                w[table]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, v)| base.get(*k) != Some(*v))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        };
        let tried: Vec<serde_json::Value> = self
            .formats
            .iter()
            .map(|(fmt, n)| match n {
                Some(n) => json!({
                    "precision": fmt,
                    "pages_per_second": self.trials[(*n - 1) as usize]["pages_per_second"],
                    "chosen": Some(fmt.as_str()) == precision,
                    "trial": n,
                }),
                None => json!({"precision": fmt, "pages_per_second": 0.0, "chosen": false}),
            })
            .collect();
        let unavailable = |phase: &str| -> Vec<String> {
            self.unavailable
                .iter()
                .filter(|(p, _)| p == phase)
                .map(|(_, c)| c.clone())
                .collect()
        };
        let mut varied: Vec<String> = Vec::new();
        for k in self.ready["stage_keys"].as_array().unwrap() {
            let k = k.as_str().unwrap();
            let widths: std::collections::BTreeSet<String> = self
                .trials
                .iter()
                .map(|t| t["stage_workers"][k].to_string())
                .collect();
            if widths.len() > 1 {
                varied.push(k.into());
            }
        }
        let formats: Vec<&String> = self.formats.iter().map(|(f, _)| f).collect();
        let measured: Vec<&String> = self
            .formats
            .iter()
            .filter(|(_, n)| n.is_some())
            .map(|(f, _)| f)
            .collect();
        let phase = |required: bool,
                     expected: serde_json::Value,
                     completed: serde_json::Value,
                     name: &str| {
            json!({"required": required, "expected": expected, "completed": completed,
                   "unavailable": unavailable(name),
                   "stop": if required { "done" } else { "not_applicable" }})
        };
        let width = if self.precision_only {
            json!({"required": false, "performed": false, "stop": "not_applicable", "searched_keys": []})
        } else {
            json!({"required": true, "performed": self.trials.len() > 1, "stop": "done", "searched_keys": varied})
        };
        let mut done = json!({
            "baseline": {"pages_per_second": self.trials[0]["pages_per_second"], "window_seconds": 25.0},
            "best": {
                "trial": best, "stage_workers": delta("stage_workers"), "queue_capacity": {},
                "stage_device": delta("stage_device"),
                "pages_per_second": w["pages_per_second"], "window_seconds": 25.0,
                "pages_measured": 200, "speedup": 1.0,
            },
            "peak_rss_mb": 100, "peak_vram_mb": 0,
            "evidence": 1, "outcome": "complete", "reason": null,
            "target_window_seconds": 20.0, "measured_window_seconds": 25.0,
            "coverage": {
                "precision": phase(!formats.is_empty(), json!(formats), json!(measured), "precision"),
                "engine_placement": phase(false, json!([]), json!([]), "engine_placement"),
                "detect_placement": phase(false, json!([]), json!([]), "detect_placement"),
                "width": width,
            },
        });
        if let Some(p) = precision {
            done["precision"] = json!(p);
            done["precision_mode"] = json!(mode);
        }
        if !tried.is_empty() {
            done["precision_trials"] = json!(tried);
            done["precision_why"] = json!("benchmark");
        }
        self.done = done.as_object().cloned().unwrap();
        self
    }

    /// What the processor says, in order, answering `op` (its `bench_done` names the
    /// request, as a processor of this release does).
    pub fn events(&self, op: &bunko_proto::BenchOp) -> Vec<Event> {
        let bid = op.bid.as_str();
        let mut done = self.done.clone();
        if !done.is_empty() && !done.contains_key("request") {
            done.insert(
                "request".into(),
                json!({"bid": op.bid, "precision_only": op.precision_only,
                       "spec": serde_json::to_value(&op.spec).unwrap()}),
            );
        }
        let mut out = vec![Event::BenchReady {
            bid: bid.into(),
            detail: self.ready.clone(),
        }];
        for t in &self.trials {
            out.push(Event::BenchTrial {
                bid: bid.into(),
                detail: t.clone(),
            });
        }
        out.push(Event::BenchDone {
            bid: bid.into(),
            detail: done,
        });
        out
    }
}

impl H {
    /// A processor says `said` for its benchmark `bid`.
    pub fn say(&mut self, p: &Proc, op: &bunko_proto::BenchOp, said: &Said) {
        for e in said.events(op) {
            self.event(p, e);
        }
    }

    /// This server's own processor says `said`.
    pub fn say_local(&mut self, op: &bunko_proto::BenchOp, said: &Said) {
        let local = self
            .s
            .machines
            .values()
            .find(|m| m.local)
            .expect("this server's processor is up")
            .pid
            .clone();
        for event in said.events(op) {
            self.s.handle(Msg::Event {
                pid: local.clone(),
                event,
            });
        }
    }
}
