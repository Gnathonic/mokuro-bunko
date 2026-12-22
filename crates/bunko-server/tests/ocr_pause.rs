//! A processor's own pause (GUI.md §3, protocol v3 `availability` / `released`): the
//! scheduler stops offering it work, drains its sessions, takes released claims back at
//! once without recording anything, and never blames what ends while it is paused.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use bunko_proto::{Availability, Event, Op};
use bunko_server::ocr::profiles::Profiles;
use bunko_server::ocr::sched::{Msg, RegisterInput, RegisterOutcome};
use bunko_server::ocr::types::Job;
use ocr_common::*;
use serde_json::json;
use tokio::sync::mpsc;

fn paused(until: Option<&str>) -> Event {
    Event::Availability(Availability {
        paused: true,
        until: until.map(str::to_string),
        reason: Some("user".into()),
        install: None,
    })
}

fn resumed() -> Event {
    Event::Availability(Availability::default())
}

fn released(claims: &[&str]) -> Event {
    Event::Released {
        claims: claims.iter().map(|c| c.to_string()).collect(),
    }
}

fn closes(ops: &[Op], sid: &str) -> bool {
    ops.iter()
        .any(|o| matches!(o, Op::CloseSession { sid: s } if s == sid))
}

#[test]
fn pause_after_volume_finishes_the_running_one_and_returns_the_rest() {
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    assert_eq!(v.len(), 2, "the 2-deep lookahead: {ops:?}");
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 2));
    // The processor pauses after this volume: the second claim never started.
    h.event(&p, paused(Some("2030-01-01T08:00:00Z")));
    h.event(&p, released(&[&v[1].1]));
    assert!(
        !h.s.claims.contains_key(&Job::new("A/V2.cbz", "g-1")),
        "the released claim is back in the queue"
    );
    assert!(h.s.failures.is_empty());
    let shown = h.s.processors();
    assert_eq!(
        shown[0]["pause"],
        json!({"paused": true, "until": "2030-01-01T08:00:00Z", "reason": "user"})
    );
    assert!(
        volumes(&p.drain()).is_empty(),
        "nothing more is offered to a paused processor"
    );
    // The running volume finishes and is installed; the session drains and closes.
    h.done(&p, &sid, &v[0].1, "V1.mokuro", 2, 1.0);
    assert!(h.library().join("A/V1.mokuro").is_file());
    let ops = p.drain();
    assert!(volumes(&ops).is_empty(), "{ops:?}");
    assert!(closes(&ops, &sid), "{ops:?}");
    h.event(&p, exit(&sid, Some(0)));
    assert!(h.s.sessions.is_empty());
    assert!(h.s.claims.is_empty());
    assert!(h.s.failures.is_empty());
    assert!(
        h.s.lanes.iter().all(|l| l.pid != p.pid),
        "a paused machine has no lanes"
    );
    assert_eq!(h.s.queue_hold(), Some("paused"));
    // A poll later: still nothing.
    h.at(60.0);
    assert!(opened(&p.drain()).is_empty());
    // Resumed: work flows again, starting with the released volume.
    h.event(&p, resumed());
    let ops = p.drain();
    let sid2 = opened(&ops)[0].clone();
    assert_ne!(sid2, sid);
    let names: Vec<String> = volumes(&ops).into_iter().map(|v| v.2).collect();
    assert!(
        names.iter().any(|n| n.ends_with("A/V2.cbz")),
        "the released volume is offered again: {names:?}"
    );
    assert_eq!(h.s.processors()[0]["pause"], serde_json::Value::Null);
}

#[test]
fn pause_now_requeues_without_failure_and_blames_nobody() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.add("B/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 2));
    h.event(
        &p,
        Event::Page {
            sid: sid.clone(),
            id: v[0].1.clone(),
            done: 1,
            total: 2,
        },
    );
    // Pause now: both claims back, then the abandoned session says only `exit`.
    h.event(&p, paused(None));
    h.event(&p, released(&[&v[0].1, &v[1].1]));
    assert!(h.s.claims.is_empty(), "{:?}", h.s.claims.keys());
    h.event(&p, exit(&sid, None));
    assert!(h.s.sessions.is_empty());
    assert!(h.s.failures.is_empty(), "{:?}", h.s.failures);
    assert!(h.s.strikes.is_empty(), "{:?}", h.s.strikes);
    assert!(h.s.start_backoff.is_empty());
    // Resume: the same volume is picked up again.
    h.event(&p, resumed());
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1);
    let again: Vec<String> = volumes(&ops).into_iter().map(|v| v.2).collect();
    assert!(again.contains(&v[0].2), "{again:?} vs {:?}", v[0].2);
}

#[test]
fn a_session_ending_while_paused_is_nobodys_failure() {
    // The processor paused (now) but an exit crossed a volume op on the wire: the
    // session ends holding a claim the processor never saw. Released, not blamed.
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 2));
    h.event(&p, paused(None));
    h.event(&p, released(&[&v[0].1]));
    h.event(
        &p,
        Event::Fatal {
            sid: sid.clone(),
            error: "cancelled".into(),
        },
    );
    h.event(&p, exit(&sid, Some(1)));
    assert!(h.s.claims.is_empty());
    assert!(h.s.failures.is_empty(), "{:?}", h.s.failures);
    assert!(h.s.strikes.is_empty());
    assert!(h.s.stopped.is_empty());
    // An `open_session` that crossed the pause is answered with a bare exit.
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sid = opened(&p.drain())[0].clone();
    h.event(&p, paused(None));
    h.event(&p, exit(&sid, None));
    h.event(&p, released(&["v1"]));
    assert!(h.s.claims.is_empty());
    assert!(h.s.failures.is_empty());
    assert!(
        h.s.start_backoff.is_empty(),
        "a paused runner did not fail to start"
    );
}

#[test]
fn a_session_whose_runner_failed_is_not_handed_its_volumes_again() {
    // With a backlog, a session that gives volumes back is normally filled up again at
    // once. One whose runner said it cannot go on is not: nothing comes to it between
    // that and its `exit`. The first is a session a worker took down with it for no doing
    // of its own (no start that failed: it was ready), the second a runner that died.
    // (A runner thread that could not be started has no status to say.)
    for (taken_down, code) in [(true, Some(1)), (true, None), (false, Some(1))] {
        let mut h = harness(vec![primary()]);
        for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"] {
            h.add(rel, 2);
        }
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        assert_eq!(v.len(), 2, "the 2-deep lookahead: {ops:?}");
        h.event(&p, ready(&sid));
        let error = "no room on the card".to_string();
        h.event(
            &p,
            if taken_down {
                Event::SpawnFailed {
                    sid: sid.clone(),
                    error,
                }
            } else {
                Event::Fatal {
                    sid: sid.clone(),
                    error,
                }
            },
        );
        h.event(&p, released(&[&v[0].1, &v[1].1]));
        let again = volumes(&p.drain());
        assert!(
            again.is_empty(),
            "handed to the ending session, taken down {taken_down}: {again:?}"
        );
        assert!(h.s.claims.is_empty(), "{:?}", h.s.claims.keys());
        h.event(&p, exit(&sid, code));
        assert!(h.s.failures.is_empty(), "{:?}", h.s.failures);
        assert!(h.s.start_backoff.is_empty(), "{code:?}");
    }
}

/// A session's end settles what it was handed: only what it names as its runner's may be
/// blamed, whatever the library had counted as delivered. One that does not say (an older
/// processor) is judged as before.
#[test]
fn an_exit_blames_only_what_it_names() {
    for (unfinished, blamed) in [
        (None, "A/V1.cbz"),
        (Some(vec![1]), "A/V2.cbz"),
        (Some(vec![]), ""),
    ] {
        let mut h = harness(vec![primary()]);
        for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
            h.add(rel, 2);
        }
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &v[0].1, 2));
        h.event(&p, started(&sid, &v[1].1, 2));
        h.event(
            &p,
            Event::Exit {
                sid: sid.clone(),
                returncode: Some(1),
                unfinished: unfinished
                    .as_ref()
                    .map(|had| had.iter().map(|n: &usize| v[*n].1.clone()).collect()),
            },
        );
        assert!(!h.s.sessions.contains_key(&sid));
        let failed: Vec<&String> = h.s.failures.keys().collect();
        let text = format!("{failed:?}");
        assert_eq!(failed.len(), usize::from(!blamed.is_empty()), "{text}");
        assert!(text.contains(blamed), "{unfinished:?}: {text}");
    }
}

/// A runner that said it cannot go on and then hangs as it ends read nothing any more: a
/// volume that was still handed to it is not blamed for the silence.
#[test]
fn a_runner_that_hangs_after_its_failure_blames_no_volume() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 2));
    let error = "the device was lost".to_string();
    h.event(
        &p,
        Event::Fatal {
            sid: sid.clone(),
            error,
        },
    );
    let mut now = 0.0;
    while h.s.sessions.contains_key(&sid) {
        now += 20.0;
        assert!(now < 1000.0, "it is never given up");
        h.event(&p, Event::Ping);
        h.at(now);
    }
    assert!(h.s.machines.contains_key(&p.pid));
    assert!(h.s.failures.is_empty(), "{:?}", h.s.failures);
}

#[test]
fn a_processor_registering_paused_gets_no_work() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::Register {
        input: RegisterInput {
            username: "acct-box".into(),
            body: json!({
                "protocol": 3,
                "name": "box",
                "catalog": {"engines": ENGINES,
                            "detectors": ["ppocr-manga"],
                            "devices": [{"id": "cpu", "label": "CPU"}],
                            "engine_revisions": current_revisions(ENGINES)},
                "availability": {"paused": true, "until": "2030-01-01T08:00:00Z", "reason": "schedule"},
            }),
            account_stamp: None,
        },
        reply,
    });
    let pid = match rx.try_recv().unwrap() {
        RegisterOutcome::Ok(r) => r.processor_id,
        other => panic!("{other:?}"),
    };
    let (tx, mut ops) = mpsc::unbounded_channel();
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::SocketOpen {
        pid: pid.clone(),
        username: "acct-box".into(),
        ops: tx,
        reply,
    });
    rx.try_recv().unwrap().unwrap();
    assert!(
        ops.try_recv().is_err(),
        "a paused processor is offered nothing"
    );
    assert_eq!(h.s.queue_hold(), Some("paused"));
    assert_eq!(h.s.processors()[0]["pause"]["reason"], "schedule");
    // An admin cannot benchmark it either.
    let refused = h.s.bench_enqueue(bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        spec: None,
        pages: None,
        processor: "box".into(),
        autobench: false,
        precision_only: false,
        quick: false,
        reason: None,
    });
    let (status, body) = refused.unwrap_err();
    assert_eq!(status, 409);
    assert!(body["error"].as_str().unwrap().contains("paused"), "{body}");
    // Another machine still works.
    let mut other = h.connect("other", 1);
    assert_eq!(opened(&other.drain()).len(), 1);
}

// --- a machine that replaces its OCR worker -----------------------------------------------------

/// What a machine that replaces its OCR worker says, as it goes over the wire.
fn replacing() -> Event {
    serde_json::from_value(json!({
        "event": "availability", "paused": true, "reason": "replacing",
    }))
    .unwrap()
}

/// The `exit` of a session whose runner had `had` and did not finish it.
fn ended(sid: &str, returncode: Option<i32>, had: &[&str]) -> Event {
    Event::Exit {
        sid: sid.into(),
        returncode,
        unfinished: Some(had.iter().map(|c| c.to_string()).collect()),
    }
}

fn volume_fatal(sid: &str) -> Event {
    Event::Fatal {
        sid: sid.into(),
        error: "the worker stopped unexpectedly".into(),
    }
}

/// A machine that replaces its OCR worker is drained as one that paused: what it is
/// reading finishes however long that takes, what it gave back is nobody's at once and
/// is not offered to it, its session is closed, and no timer counts against anything.
/// When it is back, a new session reads the rest.
#[test]
fn a_replacement_drains_the_machine_and_the_rest_runs_after_it() {
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 90));
    h.event(&p, replacing());
    h.event(&p, released(&[&v[1].1]));
    assert_eq!(
        h.s.processors()[0]["pause"],
        json!({"paused": true, "until": null, "reason": "replacing"})
    );
    // It reads on for half an hour, longer than any silence or fetch is allowed.
    for n in 1..=90u32 {
        h.event(
            &p,
            Event::Page {
                sid: sid.clone(),
                id: v[0].1.clone(),
                done: n,
                total: 90,
            },
        );
        h.at(f64::from(n) * 20.0);
        assert!(h.s.failures.is_empty(), "{:?}", h.s.failures);
        assert_eq!(h.s.claims.len(), 1, "{:?}", h.s.claims.keys());
        let ops = p.drain();
        assert!(
            volumes(&ops).is_empty() && opened(&ops).is_empty(),
            "{ops:?}"
        );
        assert!(!closes(&ops, &sid), "it still reads");
    }
    h.done(&p, &sid, &v[0].1, "V1.mokuro", 90, 1800.0);
    assert!(closes(&p.drain(), &sid));
    h.event(&p, exit(&sid, Some(0)));
    assert!(h.s.sessions.is_empty() && h.s.claims.is_empty());
    assert!(h.s.lanes.iter().all(|l| l.pid != p.pid), "it has no lanes");
    h.event(&p, resumed());
    let ops = p.drain();
    let next = opened(&ops)[0].clone();
    assert_ne!(next, sid);
    let names: Vec<String> = volumes(&ops).into_iter().map(|v| v.2).collect();
    assert!(names[0].ends_with("A/V2.cbz"), "{names:?}");
    assert!(names[1].ends_with("A/V3.cbz"), "{names:?}");
    assert!(h.s.failures.is_empty() && h.s.strikes.is_empty());
    assert!(h.s.start_backoff.is_empty());
}

/// What fails while the OCR worker is being replaced has failed as at any other time: the
/// volume that was being read is blamed, a session that finished nothing is a strike, and
/// a runner that did not start backs its row off. (Nothing of it is anybody's failure
/// while the machine is paused by its owner.) What was given back before is not blamed.
#[test]
fn a_crash_during_a_replacement_is_judged_as_any_crash() {
    for was_ready in [true, false] {
        // What is recorded of a crash after the machine said `said`.
        let after = |said: Option<Event>| {
            let mut h = harness(vec![primary()]);
            for rel in ["A/V1.cbz", "A/V2.cbz"] {
                h.add(rel, 2);
            }
            h.at(0.0);
            let mut p = h.connect("box", 1);
            let ops = p.drain();
            let sid = opened(&ops)[0].clone();
            let v = volumes(&ops);
            if was_ready {
                h.event(&p, ready(&sid));
                h.event(&p, started(&sid, &v[0].1, 2));
            }
            if let Some(said) = said {
                h.event(&p, said);
                h.event(&p, released(&[&v[1].1]));
            }
            let had: &[&str] = if was_ready { &[&v[0].1] } else { &[] };
            h.event(&p, volume_fatal(&sid));
            h.event(&p, ended(&sid, Some(3), had));
            let failed: Vec<String> = h.s.failures.keys().cloned().collect();
            let strikes: u32 = h.s.strikes.values().sum();
            (failed, h.s.start_backoff.len(), strikes)
        };
        let any = after(None);
        assert_eq!(any.0.len(), usize::from(was_ready), "{any:?}");
        assert!(any.0.iter().all(|f| f.contains("A/V1.cbz")), "{any:?}");
        assert_eq!((any.1, any.2), (usize::from(!was_ready), 1));
        assert_eq!(after(Some(replacing())), any);
        assert_eq!(after(Some(paused(None))), (Vec::new(), 0, 0));
    }
}

/// The queue files of a library with one machine say nothing of a replacement: nobody
/// paused the queue, and what is read goes on. The owner's pause is said, as before.
#[test]
fn the_queue_files_do_not_call_a_replacement_a_pause() {
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let p = h.connect("box", 1);
    // Whether the queue is held, and each listed job's state.
    let said = |h: &mut H| {
        let (held, vols, _) = h.s.queue_document();
        let states: Vec<String> = vols
            .iter()
            .flat_map(|v| v["jobs"].as_array().unwrap().clone())
            .map(|j| j["state"].as_str().unwrap().to_string())
            .collect();
        let pending = h.s.volume_pending("A/V3.cbz", None);
        (
            held,
            states,
            pending.len(),
            h.s.series_queue_snapshot().held,
        )
    };
    let before = said(&mut h);
    assert_eq!((before.0, before.3.as_deref()), (None, None));
    assert!(before.1.iter().any(|s| s == "queued"), "{before:?}");
    h.event(&p, replacing());
    assert_eq!(said(&mut h), before, "during");
    h.event(&p, resumed());
    assert_eq!(said(&mut h), before, "after");
    h.event(&p, paused(None));
    assert_eq!(said(&mut h).0, Some("paused"), "the owner's pause");
}

/// The two pauses of one machine follow each other in any order, and each is logged and
/// judged as what it is.
#[test]
fn an_owners_pause_and_a_replacement_take_turns() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sid = opened(&p.drain())[0].clone();
    h.event(&p, replacing());
    assert!(h.s.machine_paused(&p.pid) && !h.s.machine_excused(&p.pid));
    h.event(&p, paused(None));
    assert!(h.s.machine_excused(&p.pid));
    h.event(&p, replacing());
    assert!(h.s.machine_paused(&p.pid) && !h.s.machine_excused(&p.pid));
    // (Its `open_session` crossed the word of it.)
    h.event(&p, ended(&sid, None, &[]));
    assert!(opened(&p.drain()).is_empty());
    h.event(&p, resumed());
    assert!(!h.s.machine_paused(&p.pid));
    assert_eq!(opened(&p.drain()).len(), 1);
    assert!(h.s.failures.is_empty() && h.s.start_backoff.is_empty());
}

fn benches(ops: &[Op]) -> Vec<bunko_proto::BenchOp> {
    let benches = ops.iter().filter_map(|o| match o {
        Op::Bench(b) => Some(b.clone()),
        _ => None,
    });
    benches.collect()
}

fn enqueue(h: &mut H, p: &Proc) -> serde_json::Value {
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: p.name.clone(),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued")
}

/// A benchmark that crosses the word that its machine replaces its OCR worker is refused
/// there, nothing of it ran, and it is sent again when the machine takes work again. One
/// asked for meanwhile waits too, as does one whose sample was still being packed. One
/// refused by the owner's pause ends, as before. The owner may pause the machine at any
/// point of that (`hidden`), or resume: the pause shown is then not why it was refused.
#[test]
fn a_benchmark_waits_for_the_new_worker() {
    #[derive(Clone, Copy, PartialEq)]
    enum Asked {
        Sent,
        Packing,
        Meanwhile,
    }
    let all = [Asked::Sent, Asked::Packing, Asked::Meanwhile];
    for (asked, hidden) in all.into_iter().flat_map(|a| [(a, false), (a, true)]) {
        let mut h = harness(vec![primary()]);
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        h.event(&p, exit(&opened(&ops)[0], None));
        p.drain();
        let mut first = None;
        if asked != Asked::Meanwhile {
            enqueue(&mut h, &p);
        }
        if asked == Asked::Sent {
            h.at(0.0);
            first = benches(&p.drain()).pop();
            assert!(first.is_some(), "it is on its way");
        }
        // (Hidden from the start where a sample is packed: that is over with the first
        // word of a pause.)
        if !(hidden && asked == Asked::Packing) {
            h.event(&p, replacing());
        }
        if let Some(first) = &first {
            h.event(
                &p,
                Event::Fatal {
                    sid: first.bid.clone(),
                    error: Availability::REPLACING_REFUSAL.into(),
                },
            );
        }
        if asked == Asked::Meanwhile {
            enqueue(&mut h, &p);
        }
        if hidden {
            h.event(&p, paused(None));
        }
        if let Some(first) = &first {
            h.event(&p, exit(&first.bid, None));
        }
        // (However long the old one takes to go.)
        let ops = wait(&mut h, &mut p, 0.0, 200.0);
        assert!(benches(&ops).is_empty(), "it would be refused");
        let waiting = h.s.bench_get("g-1", "box");
        // (One that packed its sample has begun, as far as anyone is told.)
        let state = if asked == Asked::Packing {
            "running"
        } else {
            "queued"
        };
        assert_eq!(waiting["state"], state, "{waiting:#}");
        assert_eq!(waiting["error"], serde_json::Value::Null);
        h.event(&p, resumed());
        h.at(201.0);
        let ops = p.drain();
        let sent = benches(&ops);
        assert_eq!(sent.len(), 1, "sent once: {ops:?}");
        assert!(opened(&ops).is_empty(), "the benchmark has the machine");
        // (An old answer names the old attempt.)
        assert!(first.is_none_or(|first| first.bid != sent[0].bid));
        assert_eq!(h.s.bench_get("g-1", "box")["state"], "running");
    }
    for owner_resumed in [false, true] {
        let mut h = harness(vec![primary()]);
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        h.event(&p, exit(&opened(&ops)[0], None));
        enqueue(&mut h, &p);
        h.at(0.0);
        let bid = benches(&p.drain())[0].bid.clone();
        h.event(&p, paused(None));
        if owner_resumed {
            let error = "this processor is paused by its owner".into();
            let sid = bid.clone();
            h.event(&p, Event::Fatal { sid, error });
            h.event(&p, replacing());
        }
        h.event(&p, exit(&bid, None));
        assert_eq!(h.s.bench_get("g-1", "box")["state"], "failed");
    }
}

/// The clock moves on from `from` to `to`, the processor alive all the while: what it was
/// sent.
fn wait(h: &mut H, p: &mut Proc, from: f64, to: f64) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut t = from;
    while t < to {
        t = (t + 20.0).min(to);
        h.s.handle(Msg::Seen { pid: p.pid.clone() });
        h.at(t);
        ops.extend(p.drain());
    }
    ops
}

/// The models of a session still load while the machine drains for a new OCR worker. It
/// has given everything back and was closed, and the load fails long after a closed
/// session is usually given up: that is a start that failed, as at any other time, also
/// when the owner's pause was the one shown for a while. One of which nothing more is ever
/// heard is let go of when the machine is back (or gone).
#[test]
fn a_load_that_fails_after_its_session_was_closed_backs_its_row_off() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Then {
        Fails,
        Back,
        Gone,
    }
    for then in [Then::Fails, Then::Back, Then::Gone] {
        let mut h = harness(vec![primary()]);
        for rel in ["A/V1.cbz", "A/V2.cbz"] {
            h.add(rel, 2);
        }
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, replacing());
        h.event(&p, released(&[&v[0].1, &v[1].1]));
        assert!(closes(&p.drain(), &sid) && h.s.claims.is_empty());
        let ops = wait(&mut h, &mut p, 0.0, 31.0);
        assert!(ops.is_empty(), "{ops:?}");
        let ops = wait(&mut h, &mut p, 31.0, 400.0);
        assert!(ops.is_empty(), "{ops:?}");
        assert!(h.s.sessions.contains_key(&sid), "{then:?}");
        h.event(&p, paused(None));
        h.at(401.0);
        assert!(h.s.sessions.contains_key(&sid), "{then:?}");
        h.event(&p, replacing());
        if then == Then::Gone {
            h.s.handle(Msg::Drop {
                pid: p.pid.clone(),
                reason: "the socket closed".into(),
            });
            assert!(h.s.sessions.is_empty());
        }
        if then == Then::Fails {
            h.event(&p, volume_fatal(&sid));
            h.event(&p, ended(&sid, Some(1), &[]));
            assert!(h.s.sessions.is_empty());
        }
        let failed = usize::from(then == Then::Fails);
        assert_eq!(h.s.start_backoff.len(), failed, "{then:?}");
        assert_eq!(h.s.strikes.values().sum::<u32>() as usize, failed);
        assert!(h.s.failures.is_empty(), "nobody read anything");
        if then == Then::Gone {
            continue;
        }
        h.event(&p, resumed());
        h.at(402.0);
        assert!(!h.s.sessions.contains_key(&sid));
        // The same load is not tried again at once; without a failure work goes on.
        assert_eq!(opened(&p.drain()).len(), 1 - failed, "{then:?}");
    }
}

/// The owner's pause may hide that the machine replaces its OCR worker. What is queued
/// there waits all the same: the next benchmark in line does not start when the first is
/// called off, which would cancel the volume that still finishes, only to be refused.
#[test]
fn a_queued_benchmark_waits_whatever_pause_is_shown() {
    let mut h = harness(vec![primary(), layer("g-2", "Second")]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let v = volumes(&ops);
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 2));
    h.event(&p, replacing());
    enqueue(&mut h, &p);
    let second = bunko_server::ocr::sched::BenchRequest {
        key: "g-2".into(),
        processor: p.name.clone(),
        ..Default::default()
    };
    h.s.bench_enqueue(second).expect("queued");
    h.event(&p, paused(None));
    h.s.bench_cancel("g-1", "box").unwrap();
    let ops = wait(&mut h, &mut p, 0.0, 60.0);
    assert!(benches(&ops).is_empty(), "it would be refused: {ops:?}");
    let cancels = |o: &Op| matches!(o, Op::Cancel { .. });
    assert!(!ops.iter().any(cancels), "V1 still finishes: {ops:?}");
    assert!(h.s.claims.contains_key(&Job::new("A/V1.cbz", "g-1")));
    assert_eq!(h.s.bench_get("g-2", "box")["state"], "queued");
    h.done(&p, &sid, &v[0].1, "V1.mokuro", 2, 60.0);
    h.event(&p, exit(&sid, Some(0)));
    assert!(h.s.failures.is_empty() && h.s.strikes.is_empty());
    h.event(&p, resumed());
    h.at(61.0);
    let sent = benches(&p.drain());
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].spec.id, "g-2");
}

/// With automatic benchmarks on and the machine measured, replacements ask for none and
/// leave what was measured there as it is. A search that was due anyway comes once: not
/// while the worker is being replaced, however long that takes, and not twice after.
#[test]
fn a_replacement_asks_for_no_benchmark() {
    const DAY: f64 = 86_400.0;
    for due in [false, true] {
        let row = primary();
        let recipe = row.output_affecting();
        let mut h = harness(vec![row.clone()]);
        h.s.settings.autobench = true;
        for n in 1..=6 {
            h.add(&format!("A/V{n}.cbz"), 2);
        }
        h.at(0.0);
        // An automatic search of this release, for this one lane (an old one is asked
        // again, when the machine is idle).
        let prof = Profiles::new(&h.storage());
        let measured = json!({"pages_per_second": 0.4, "precision": "fp32"});
        prof.set_bench("box", &row.id, measured.as_object().unwrap(), Some(&recipe));
        let age = if due { 31.0 * DAY } else { DAY };
        let record = json!({"evidence": bunko_proto::BENCH_EVIDENCE, "lanes": 1, "at": h.t0 - age});
        let pools =
            json!({"stage_workers": {"detect": 2}, "queue_capacity": {}, "stage_device": {}});
        prof.set_pools_marked(
            "box",
            &row.id,
            pools.as_object().unwrap(),
            Some(&recipe),
            false,
            Some(record.as_object().unwrap()),
        );
        let profile = |h: &H| {
            let kept = Profiles::new(&h.storage()).row("box", &row.id, Some(&recipe));
            let kept = kept.expect("measured");
            assert!(!kept.stale_bench);
            (kept.bench, kept.pools, kept.auto_search)
        };
        let before = profile(&h);
        assert!(before.0.is_some());
        let catalog = json!({"engines": ENGINES, "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
            "engine_revisions": current_revisions(ENGINES)});
        let host = json!({"cpu": "Test CPU (8 cores)", "backend": "cpu",
            "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
        let mut p = h.connect_host("box", 1, catalog, host);
        let mut now = 0.0;
        let mut ops = p.drain();
        let mut rounds = 0;
        while let Some(sid) = opened(&ops).first().cloned() {
            rounds += 1;
            let v = volumes(&ops);
            h.event(&p, ready(&sid));
            h.event(&p, started(&sid, &v[0].1, 2));
            h.event(&p, replacing());
            if let Some(next) = v.get(1) {
                h.event(&p, released(&[&next.1]));
            }
            let file = v[0].2.rsplit('/').next().unwrap();
            h.done(&p, &sid, &v[0].1, &file.replace(".cbz", ".mokuro"), 2, 1.0);
            h.event(&p, exit(&sid, Some(0)));
            // (The last one takes its time, with nothing left to read.)
            let long = if rounds == 6 { 300.0 } else { 1.0 };
            ops = p.drain();
            ops.extend(wait(&mut h, &mut p, now, now + long));
            now += long;
            assert!(benches(&ops).is_empty(), "{ops:?}");
            h.event(&p, resumed());
            ops = p.drain();
            assert!(benches(&ops).is_empty() || rounds == 6, "{ops:?}");
        }
        assert_eq!(rounds, 6);
        assert_eq!(profile(&h), before);
        ops.extend(wait(&mut h, &mut p, now, now + 600.0));
        now += 600.0;
        let sent = benches(&ops);
        assert_eq!(sent.len(), usize::from(due), "{ops:?}");
        let Some(op) = sent.first() else { continue };
        assert_eq!(op.mode, None, "the full search: {op:?}");
        assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "refresh");
        let on = |keys: &[&str], v: serde_json::Value| {
            let all = keys.iter().map(|k| (k.to_string(), v.clone()));
            serde_json::Value::Object(all.collect())
        };
        let mut said = Said::new(
            on(row.device_stage_keys(), json!("cpu")),
            on(row.stage_keys(), json!(1)),
        );
        let best = said.trial("auto", Some("fp32"), json!({}), json!({}), 4.0);
        said.done(best, Some("fp32"), "auto-accuracy");
        h.say(&p, op, &said);
        assert_eq!(h.s.bench_get(&row.id, "box")["state"], "done");
        p.drain();
        h.event(&p, replacing());
        let mut ops = wait(&mut h, &mut p, now, now + 300.0);
        h.event(&p, resumed());
        ops.extend(wait(&mut h, &mut p, now + 300.0, now + 900.0));
        assert!(benches(&ops).is_empty(), "once: {ops:?}");
    }
}
