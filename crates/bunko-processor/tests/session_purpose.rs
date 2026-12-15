//! Verify that benchmark sessions always open with `SessionPurpose::Benchmark` (freezing
//! live feeder tuning) while ordinary volume sessions open with `SessionPurpose::Volume`.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, LocalConfig, LocalProcessor, MachineInfo, PagePipeline,
    SessionPurpose, VolumeRunner,
};
use bunko_proto::{BenchOp, Op, RowSpec, VolumeOp};
use bunko_sched::bench::WindowRules;
use common::{row, until_exit};

struct RecordingPipeline {
    inner: FakePipeline,
    purposes: Arc<Mutex<Vec<SessionPurpose>>>,
}

impl PagePipeline for RecordingPipeline {
    fn describe(&self) -> MachineInfo {
        self.inner.describe()
    }

    fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
        self.open_with_purpose(spec, SessionPurpose::Volume)
    }

    fn open_with_purpose(
        &self,
        spec: &RowSpec,
        purpose: SessionPurpose,
    ) -> Result<Box<dyn VolumeRunner>, String> {
        self.purposes.lock().unwrap().push(purpose);
        self.inner.open_with_purpose(spec, purpose)
    }

    fn session_ended(&self) {
        self.inner.session_ended();
    }
}

#[tokio::test]
async fn benchmark_opens_freeze_live_tuning_while_volume_sessions_enable_it() {
    let dir = tempfile::tempdir().unwrap();
    let sample_path = dir.path().join("sample.cbz");
    let pages: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| (format!("{i:04}.jpg"), vec![i as u8; 32]))
        .collect();
    let refs: Vec<(&str, &[u8])> = pages
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    std::fs::write(&sample_path, common::stored_zip(&refs)).unwrap();

    let purposes = Arc::new(Mutex::new(Vec::new()));
    let pipeline = Arc::new(RecordingPipeline {
        inner: FakePipeline::new(FakeConfig {
            page_delay: Duration::from_millis(1),
            ..FakeConfig::default()
        }),
        purposes: purposes.clone(),
    });
    let mut link = LocalProcessor::spawn_with(
        pipeline,
        LocalConfig {
            results_dir: dir.path().join("results"),
        },
        BenchConfig {
            max_trials: 1,
            budget: Duration::from_secs(30),
            warmup_pages: 2,
            progress_interval: Duration::from_millis(50),
            sample_interval: Duration::from_millis(50),
            rules: WindowRules {
                min_window_seconds: 0.05,
                short_window_seconds: 0.02,
                ..WindowRules::default()
            },
            workers_budget: Some(2),
            ..BenchConfig::default()
        },
    );

    // 1. Run a benchmark: every open must receive `SessionPurpose::Benchmark`.
    let mut spec = row("hayai-nova");
    spec.precision = "fp32".into();
    link.ops
        .send(Op::Bench(BenchOp {
            bid: "b1".into(),
            spec: spec.clone(),
            sample: sample_path.to_string_lossy().into_owned(),
            pages: 12,
            precision_only: true,
            budget_seconds: None,
        }))
        .await
        .unwrap();
    let _ = until_exit(&mut link.events, "b1", 10).await;
    let bench_purposes = std::mem::take(&mut *purposes.lock().unwrap());
    assert!(!bench_purposes.is_empty());
    assert!(
        bench_purposes
            .iter()
            .all(|&p| p == SessionPurpose::Benchmark),
        "expected only Benchmark opens during bench, got {bench_purposes:?}"
    );

    // 2. Run an ordinary volume session with live_tune=true: open must receive `SessionPurpose::Volume`.
    link.ops
        .send(Op::OpenSession {
            sid: "s1".into(),
            generation: spec.clone(),
            live_tune: true,
        })
        .await
        .unwrap();
    link.ops
        .send(Op::Volume(VolumeOp {
            sid: "s1".into(),
            claim: "c1".into(),
            archive: sample_path.to_string_lossy().into_owned(),
            size: None,
            etag: None,
            title: "Series".into(),
            volume_title: "V1".into(),
            title_uuid: None,
            volume_uuid: None,
            sidecar_name: "V1.mokuro".into(),
            keep_archive: false,
            kept_archives: None,
        }))
        .await
        .unwrap();
    link.ops
        .send(Op::CloseSession { sid: "s1".into() })
        .await
        .unwrap();
    let _ = until_exit(&mut link.events, "s1", 10).await;
    let vol_purposes = std::mem::take(&mut *purposes.lock().unwrap());
    assert_eq!(vol_purposes, vec![SessionPurpose::Volume]);

    // 3. Run an ordinary volume session with live_tune=false: open must receive `SessionPurpose::VolumeFixed`.
    link.ops
        .send(Op::OpenSession {
            sid: "s2".into(),
            generation: spec,
            live_tune: false,
        })
        .await
        .unwrap();
    link.ops
        .send(Op::CloseSession { sid: "s2".into() })
        .await
        .unwrap();
    let _ = until_exit(&mut link.events, "s2", 10).await;
    let fixed_purposes = std::mem::take(&mut *purposes.lock().unwrap());
    assert_eq!(fixed_purposes, vec![SessionPurpose::VolumeFixed]);
}

#[tokio::test]
async fn legacy_open_session_json_does_not_enable_live_tuning() {
    let dir = tempfile::tempdir().unwrap();
    let purposes = Arc::new(Mutex::new(Vec::new()));
    let pipeline = Arc::new(RecordingPipeline {
        inner: FakePipeline::new(FakeConfig {
            page_delay: Duration::from_millis(1),
            ..FakeConfig::default()
        }),
        purposes: purposes.clone(),
    });
    let mut link = LocalProcessor::spawn_with(
        pipeline,
        LocalConfig {
            results_dir: dir.path().join("results"),
        },
        BenchConfig::default(),
    );

    // An older server sends `open_session` without any `live_tune` opt-in bit.
    let mut spec = row("hayai-nova");
    spec.precision = "fp32".into();
    let legacy_wire = serde_json::json!({
        "op": "open_session",
        "sid": "s-legacy",
        "generation": spec,
    });
    let op: Op = serde_json::from_value(legacy_wire).unwrap();
    link.ops.send(op).await.unwrap();
    link.ops
        .send(Op::CloseSession {
            sid: "s-legacy".into(),
        })
        .await
        .unwrap();
    let _ = until_exit(&mut link.events, "s-legacy", 10).await;
    let opened = std::mem::take(&mut *purposes.lock().unwrap());
    assert_eq!(
        opened,
        vec![SessionPurpose::VolumeFixed],
        "an older server without live_tune opt-in must open fixed-width"
    );
}
