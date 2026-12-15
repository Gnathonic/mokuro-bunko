//! The fixed-width pipeline is the trunk's: this runs the trunk's own `stages.rs`
//! (`trunk_fixture.rs`, checked byte for byte against the trunk below) beside the
//! crate's [`Pipeline`] on the same scripted timelines and requires every report and
//! every output to be equal.
//!
//! Both read time from one global fake clock that only the script moves, and the
//! script moves it only when every pipeline thread is asleep with nothing pending
//! ([`settled`]), so each timeline is exact and the same for both. No hook is added to
//! either pipeline: the trunk file runs unchanged.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use bunko_processor::PipelineReport;
use sha2::{Digest, Sha256};

use crate::stages::{self, Pipeline};
use crate::testkit::{FakeInstant, Gate, GlobalFakeClock, OpenOnDrop, bounded, settled};
use crate::trunk_fixture as trunk;

/// `sha256` of the trunk's `crates/bunko-engines/src/stages.rs` at cda79865.
const TRUNK_SHA256: &str = "d6786f1b1e934755c07759cef3c43df04fe30f2d3f2e6bd756a6c48e4e212257";

/// Undoing the fixture's marked lines gives the trunk's file exactly.
#[test]
fn the_fixture_is_the_trunk_file() {
    let fixture = include_str!("trunk_fixture.rs");
    let mut marked = 0;
    let mut lines = Vec::new();
    for line in fixture.split('\n') {
        if line.ends_with("// fixture: added") {
            marked += 1;
            continue;
        }
        match line.split_once(" // fixture: was ") {
            Some((_, was)) => {
                marked += 1;
                let indent = &line[..line.len() - line.trim_start().len()];
                lines.push(format!("{indent}{was}"));
            }
            None => lines.push(line.to_string()),
        }
    }
    assert_eq!(marked, 4, "the header and three edits");
    let original = lines.join("\n");
    let digest = Sha256::digest(original.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, TRUNK_SHA256);
}

/// One pipeline under test, whichever implementation.
trait Under: Send + Sync {
    fn put(&self, x: u32) -> Result<(), u32>;
    fn take(&self) -> Option<u32>;
    fn report(&self) -> PipelineReport;
    fn shutdown(&self);
}

impl Under for trunk::Pipeline<u32> {
    fn put(&self, x: u32) -> Result<(), u32> {
        trunk::Pipeline::put(self, x)
    }
    fn take(&self) -> Option<u32> {
        trunk::Pipeline::take(self)
    }
    fn report(&self) -> PipelineReport {
        trunk::Pipeline::report(self)
    }
    fn shutdown(&self) {
        trunk::Pipeline::shutdown(self)
    }
}

impl Under for Pipeline<u32> {
    fn put(&self, x: u32) -> Result<(), u32> {
        Pipeline::put(self, x)
    }
    fn take(&self) -> Option<u32> {
        Pipeline::take(self)
    }
    fn report(&self) -> PipelineReport {
        Pipeline::report(self)
    }
    fn shutdown(&self) {
        Pipeline::shutdown(self)
    }
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Put(u32),
    Take,
    /// Seconds of fake time.
    Advance(f64),
    /// Let one more item through stage `i`'s gate. One at a time, so a step sets off
    /// one chain of hand-offs and its event counts do not depend on scheduling.
    Release(usize),
    Report,
    /// The feeder's next clock read waits (inside its `put`, holding the source
    /// queue's lock) until [`Step::ResumeFeeder`].
    PauseFeeder,
    ResumeFeeder,
}

/// Two stages, `a` then `b`, each behind a gate.
#[derive(Clone, Copy, Debug)]
struct Shape {
    workers: [u32; 2],
    capacity: [u32; 2],
    source: u32,
}

const PREFIX: &str = "tq";

fn defs<D>(shape: Shape, gates: &[Gate; 2], make: impl Fn(&str, u32, u32, &Gate) -> D) -> Vec<D> {
    vec![
        make("a", shape.workers[0], shape.capacity[0], &gates[0]),
        make("b", shape.workers[1], shape.capacity[1], &gates[1]),
    ]
}

fn start_trunk(shape: Shape, gates: &[Gate; 2]) -> Arc<dyn Under> {
    let defs = defs(shape, gates, |key, workers, capacity, gate| {
        trunk::StageDef {
            key: key.into(),
            name: key.into(),
            device: if key == "b" { "gpu:0" } else { "cpu" }.into(),
            device_bound: key == "b",
            workers,
            capacity,
            run: gate.stage::<u32>(),
        }
    });
    trunk::Pipeline::start(PREFIX, defs, shape.source, None).unwrap()
}

fn start_ours(shape: Shape, gates: &[Gate; 2]) -> Arc<dyn Under> {
    let defs = defs(shape, gates, |key, workers, capacity, gate| {
        stages::StageDef {
            key: key.into(),
            name: key.into(),
            device: if key == "b" { "gpu:0" } else { "cpu" }.into(),
            device_bound: key == "b",
            workers,
            capacity,
            run: gate.stage::<u32>(),
        }
    });
    Pipeline::start_with_clock(PREFIX, defs, shape.source, None, Arc::new(GlobalFakeClock)).unwrap()
}

/// A named helper thread running `cmd`s in order (named so `settled` counts it).
fn helper<C: Send + 'static>(
    name: &str,
    mut run: impl FnMut(C) + Send + 'static,
) -> (Sender<C>, std::thread::JoinHandle<()>) {
    let (tx, rx): (Sender<C>, Receiver<C>) = channel();
    let handle = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while let Ok(c) = rx.recv() {
                run(c);
            }
        })
        .unwrap();
    (tx, handle)
}

/// Run `script` against one implementation; returns every report and the outputs.
fn play(
    start: fn(Shape, &[Gate; 2]) -> Arc<dyn Under>,
    shape: Shape,
    script: &[Step],
) -> (Vec<PipelineReport>, Vec<u32>) {
    let _time = FakeInstant::control();
    let gates = [Gate::new(), Gate::new()];
    let _open = (OpenOnDrop(gates[0].clone()), OpenOnDrop(gates[1].clone()));
    let p = start(shape, &gates);
    let threads = (shape.workers[0] + shape.workers[1]) as usize + 2;
    let feeder = {
        let p = p.clone();
        helper(&format!("{PREFIX}-feed"), move |x: u32| {
            p.put(x).unwrap();
        })
    };
    let (out_tx, out_rx) = channel();
    let taker = {
        let p = p.clone();
        helper(&format!("{PREFIX}-take"), move |(): ()| {
            if let Some(x) = p.take() {
                let _ = out_tx.send(x);
            }
        })
    };
    let mut reports = Vec::new();
    let mut paused: Option<Gate> = None;
    let unpause = OpenOnDropSlot::default();
    settled(PREFIX, threads);
    for step in script {
        match *step {
            Step::Put(x) => feeder.0.send(x).unwrap(),
            Step::Take => taker.0.send(()).unwrap(),
            Step::Advance(s) => FakeInstant::advance(Duration::from_secs_f64(s)),
            Step::Release(i) => gates[i].release(1),
            Step::Report => reports.push(p.report()),
            Step::PauseFeeder => {
                let g = FakeInstant::pause_next_read(&format!("{PREFIX}-feed"));
                unpause.set(g.clone());
                paused = Some(g);
            }
            Step::ResumeFeeder => paused.take().expect("paused").release(1),
        }
        settled(PREFIX, threads);
    }
    p.shutdown();
    drop((feeder.0, taker.0));
    bounded("the helpers to leave", move || {
        feeder.1.join().unwrap();
        taker.1.join().unwrap();
    });
    let mut outputs: Vec<u32> = out_rx.try_iter().collect();
    outputs.sort_unstable();
    (reports, outputs)
}

/// Idle time, busy time behind each gate, a full downstream queue blocking the stage
/// before it, a full source blocking the feeder, ready items queued while workers are
/// busy, takes that wait and takes that do not.
fn script() -> Vec<Step> {
    use Step::*;
    vec![
        Report,
        Advance(1.0),
        Report,
        Put(1),
        Put(2),
        Put(3),
        Advance(0.5),
        Report,
        Release(0),
        Advance(2.0),
        Report,
        Release(1),
        Advance(0.25),
        Report,
        Take,
        Advance(1.0),
        Report,
        Release(0),
        Release(0),
        Release(0),
        Advance(0.5),
        Report,
        Put(4),
        Put(5),
        Put(6),
        Put(7),
        Advance(1.5),
        Report,
        Release(1),
        Release(1),
        Advance(0.75),
        Report,
        Take,
        Take,
        Advance(0.125),
        Report,
        Take,
        Advance(0.5),
        Report,
        Release(0),
        Release(0),
        Release(0),
        Release(1),
        Release(1),
        Release(1),
        Release(1),
        Advance(3.0),
        Report,
        Take,
        Take,
        Take,
        Take,
        Advance(2.0),
        Report,
    ]
}

/// The idle hook and the dequeue timer (B10): a worker that finishes its page and
/// comes back for the next one finds the source queue's lock held (the feeder is
/// inside `put`) while a second passes. The trunk starts the worker's wait timer
/// after its first look at the queue, so that second is not starved time.
fn held_off_the_lock() -> Vec<Step> {
    use Step::*;
    vec![
        Put(1),
        Advance(0.5),
        PauseFeeder,
        Put(2),     // the feeder holds `in->a`'s lock, waiting at its clock read
        Release(0), // the worker hands page 1 on and waits for that lock
        Advance(1.0),
        ResumeFeeder,
        Report,
        Release(0),
        Release(1),
        Release(1),
        Take,
        Take,
        Advance(0.5),
        Report,
    ]
}

/// Opens a held gate when the run ends, so a failed run never hangs.
#[derive(Default)]
struct OpenOnDropSlot(std::sync::Mutex<Option<Gate>>);

impl OpenOnDropSlot {
    fn set(&self, g: Gate) {
        *self.0.lock().unwrap() = Some(g);
    }
}

impl Drop for OpenOnDropSlot {
    fn drop(&mut self) {
        if let Some(g) = self.0.lock().unwrap().take() {
            g.open();
        }
    }
}

fn compare(shape: Shape) {
    let script = script();
    let (trunk_reports, trunk_out) = play(start_trunk, shape, &script);
    let (our_reports, our_out) = play(start_ours, shape, &script);
    assert_eq!(trunk_out, (1..=7).collect::<Vec<_>>(), "{shape:?}");
    assert_eq!(our_out, trunk_out, "{shape:?}");
    assert_eq!(our_reports.len(), trunk_reports.len());
    for (i, (ours, trunk)) in our_reports.iter().zip(&trunk_reports).enumerate() {
        assert_eq!(ours, trunk, "{shape:?}: report {i}");
    }
    // The timelines did what they say: time passed, stages waited and blocked.
    let last = trunk_reports.last().unwrap();
    assert_eq!(last.items, 7);
    assert!(last.stages.iter().all(|s| s.busy_seconds > 0.0), "{last:?}");
    assert!(
        last.stages.iter().any(|s| s.blocked_seconds > 0.0),
        "{last:?}"
    );
    assert!(last.queues.iter().any(|q| q.blocked_events > 0), "{last:?}");
    assert!(last.queues.iter().all(|q| q.starved_events > 0), "{last:?}");
}

#[test]
fn a_worker_held_off_the_queue_lock_reports_what_the_trunk_reports() {
    let shape = Shape {
        workers: [1, 1],
        capacity: [1, 1],
        source: 2,
    };
    let script = held_off_the_lock();
    let (trunk_reports, trunk_out) = play(start_trunk, shape, &script);
    let (our_reports, our_out) = play(start_ours, shape, &script);
    assert_eq!(trunk_out, vec![1, 2]);
    assert_eq!(our_out, trunk_out);
    assert_eq!(our_reports, trunk_reports);
    // The trunk's own figure: the held second is not the worker's wait.
    assert_eq!(trunk_reports[0].stages[0].starved_seconds, 0.0);
    assert_eq!(trunk_reports[0].elapsed_seconds, 1.5);
}

#[test]
fn one_worker_per_stage_reports_exactly_what_the_trunk_reports() {
    compare(Shape {
        workers: [1, 1],
        capacity: [1, 1],
        source: 2,
    });
}

#[test]
fn wider_pools_report_exactly_what_the_trunk_reports() {
    compare(Shape {
        workers: [3, 2],
        capacity: [2, 1],
        source: 2,
    });
}
