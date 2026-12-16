//! The scheduler, driven deterministically: a manual clock, inline helper work, fake
//! processors on channels (spec ocr-scheduling §5–§16).

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::sync::Arc;

use bunko_proto::{Event, Op};
use bunko_server::ocr::sched::Msg;
use bunko_server::ocr::types::{FileFacts, Job, LibraryFacts};
use ocr_common::*;

fn names(v: &[(String, String, String)]) -> Vec<String> {
    v.iter()
        .map(|(_, _, a)| a.trim_start_matches("/mokuro-reader/").to_string())
        .collect()
}

#[test]
fn nothing_runs_without_a_processor() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 3);
    h.at(0.0);
    assert!(h.s.processing_hold().is_some());
    assert!(h.s.claims.is_empty());
    let hold = h.s.processing_hold().unwrap();
    assert_eq!(hold["reason"], "no-processor");
    assert_eq!(h.s.queue_hold(), Some("no-processor"));
}

/// Regression (upgrade test): with `local_processing` on, the server logged "OCR is
/// waiting for hardware: local processing is off and no processor is connected" at
/// startup, about 30 ms before its own OCR came up. That wait is no wait.
#[test]
fn no_hold_line_while_this_servers_ocr_starts() {
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 3);
    h.at(0.0);
    assert!(h.s.processing_hold().is_some(), "held until it is up");
    assert_eq!(h.s.hold_notice(), None);
    assert!(!h.s.hold_logged, "nothing was logged");
    let _ops = local_up(&mut h, &["fp32"]);
    assert!(h.s.processing_hold().is_none());
    // It went away: now the wait is real, and says what it is.
    h.s.handle(Msg::Drop {
        pid: "local".into(),
        reason: "the local processor stopped".into(),
    });
    h.at(31.0);
    assert!(h.s.processing_hold().is_some());
    assert_eq!(
        h.s.hold_notice(),
        Some(
            "OCR is waiting for hardware: this server's OCR stopped and no processor is connected"
        )
    );
    assert!(h.s.hold_logged);
    // Off: the wait is the owner's choice, said once.
    let mut off = harness(vec![primary()]);
    off.add("A/V1.cbz", 3);
    off.at(0.0);
    assert_eq!(
        off.s.hold_notice(),
        Some("OCR is waiting for hardware: local processing is off and no processor is connected")
    );
    assert!(off.s.hold_logged);
}

#[test]
fn claim_order_round_robin_and_lookahead() {
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz", "B/V2.cbz"] {
        h.add(rel, 4);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    // The session opens with the head of the queue and fills its 2-deep lookahead, series
    // taking turns.
    let v = volumes(&ops);
    assert_eq!(names(&v), vec!["A/V1.cbz", "B/V1.cbz"]);
    let sid = opened(&ops)[0].clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &v[0].1, 4));
    h.done(&p, &sid, &v[0].1, "V1.mokuro", 4, 2.0);
    // Installed beside the archive; the session topped up with the next turn.
    assert!(h.library().join("A/V1.mokuro").is_file());
    let v2 = volumes(&p.drain());
    assert_eq!(names(&v2), vec!["A/V2.cbz"]);
    h.event(&p, started(&sid, &v[1].1, 4));
    h.done(&p, &sid, &v[1].1, "V1.mokuro", 4, 2.0);
    assert!(h.library().join("B/V1.mokuro").is_file());
    assert_eq!(names(&volumes(&p.drain())), vec!["B/V2.cbz"]);
    assert_eq!(h.s.sessions[&sid].order.len(), 2);
}

#[test]
fn session_closes_when_the_queue_is_empty() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    h.done(&p, &sid, &claim, "V1.mokuro", 2, 1.0);
    let ops = p.drain();
    assert!(
        ops.iter()
            .any(|o| matches!(o, Op::CloseSession { sid: s } if *s == sid)),
        "{ops:?}"
    );
    h.event(&p, exit(&sid, Some(0)));
    assert!(h.s.sessions.is_empty());
    assert!(h.s.claims.is_empty());
    assert!(h.s.failures.is_empty());
}

#[test]
fn eft_leaves_a_volume_to_the_faster_lane() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 100);
    h.at(0.0);
    // Evidence: slow reads 1 page/s, fast 10 pages/s (steady volumes).
    for _ in 0..2 {
        h.s.rates().record_volume("g-1@slow", 100.0, 100.0, false);
        h.s.rates().record_volume("g-1@fast", 100.0, 10.0, false);
    }
    // Hold the queue while both connect, so neither claims before the other is a lane.
    h.run(|s| s.hold_queue("slow"));
    h.run(|s| s.hold_queue("fast"));
    let mut slow = h.connect("slow", 1);
    let mut fast = h.connect("fast", 1);
    // Both released at once: the slow lane (older) asks first.
    h.run(|s| {
        s.release_queue("slow");
        s.release_queue("fast");
    });
    assert!(
        volumes(&slow.drain()).is_empty(),
        "slow took the volume a faster lane finishes first"
    );
    let v = volumes(&fast.drain());
    assert_eq!(names(&v), vec!["A/V1.cbz"]);
    let claim = &h.s.claims[&Job::new("A/V1.cbz", "g-1")];
    assert_eq!(claim.pid, fast.pid);
}

#[test]
fn eft_lets_the_slow_lane_take_what_the_fast_lane_cannot_finish_sooner() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 100);
    h.add("B/V1.cbz", 100);
    h.at(0.0);
    for _ in 0..2 {
        h.s.rates().record_volume("g-1@slow", 100.0, 20.0, false);
        h.s.rates().record_volume("g-1@fast", 100.0, 10.0, false);
    }
    h.run(|s| s.hold_queue("slow"));
    h.run(|s| s.hold_queue("fast"));
    let mut slow = h.connect("slow", 1);
    let mut fast = h.connect("fast", 1);
    h.run(|s| {
        s.release_queue("slow");
        s.release_queue("fast");
    });
    // fast takes the head; the second volume would wait ~30 s behind it on fast but is
    // done in ~40 s on slow (both pay the 20 s default startup): within the margin, slow
    // keeps it.
    let f = names(&volumes(&fast.drain()));
    let s = names(&volumes(&slow.drain()));
    assert_eq!(f.len() + s.len(), 2, "fast {f:?} slow {s:?}");
    assert!(!s.is_empty(), "the slow lane took nothing: fast {f:?}");
}

/// Regression: a processor older than the release that taught the OCR a page format
/// (JPEG XL: 0.7.5) was handed volumes of those pages, failed every one with "no page
/// images found", and each failure held the volume back an hour for everyone. It is
/// offered only volumes it can read; the others wait, unrecorded, for one that can.
#[test]
fn a_processor_is_never_offered_pages_its_release_cannot_read() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 3);
    h.add_jxl("B/J1.cbz", 3);
    h.at(0.0);
    let mut old = h.connect_version("old", 2, "0.7.4");
    let got = names(&volumes(&old.drain()));
    assert_eq!(got, vec!["A/V1.cbz"], "0.7.4 cannot read JPEG XL pages");
    assert!(h.s.failures.is_empty());
    let mut new = h.connect_version("new", 1, "0.7.5");
    assert_eq!(names(&volumes(&new.drain())), vec!["B/J1.cbz"]);
}

/// Regression: the earliest-finish walk left a JPEG XL volume to a faster lane whose
/// release cannot read it, so the lane that could kept stepping aside.
#[test]
fn eft_never_leaves_a_volume_to_a_lane_that_cannot_read_it() {
    let mut h = harness(vec![primary()]);
    h.add_jxl("A/J1.cbz", 100);
    h.at(0.0);
    for _ in 0..2 {
        h.s.rates().record_volume("g-1@able", 100.0, 100.0, false);
        h.s.rates()
            .record_volume("g-1@fast-old", 100.0, 10.0, false);
    }
    h.run(|s| s.hold_queue("able"));
    h.run(|s| s.hold_queue("fast-old"));
    let mut able = h.connect_version("able", 1, "0.7.5");
    let mut fast_old = h.connect_version("fast-old", 1, "0.7.4");
    h.run(|s| {
        s.release_queue("able");
        s.release_queue("fast-old");
    });
    assert!(
        volumes(&fast_old.drain()).is_empty(),
        "0.7.4 cannot read it"
    );
    assert_eq!(
        names(&volumes(&able.drain())),
        vec!["A/J1.cbz"],
        "the lane that can read it stepped aside for one that cannot"
    );
}

/// Regression: a row's last volume was left to a warm session on a faster machine whose
/// release cannot read it.
#[test]
fn a_warm_session_that_cannot_read_the_last_volume_does_not_keep_it() {
    /// Page counts from the zip directory (what the metadata cache gives a server): the
    /// warm-session handoff needs one.
    struct ZipFacts;
    impl LibraryFacts for ZipFacts {
        fn missing_pages(&self, cbz: &std::path::Path) -> i64 {
            LibraryFacts::missing_pages(&bunko_server::ocr::types::FileFacts, cbz)
        }
        fn page_count(&self, cbz: &std::path::Path) -> Option<i64> {
            bunko_server::ocr::owed::archive_pages(cbz)
        }
    }
    let mut h = harness_with(vec![primary()], Arc::new(ZipFacts));
    h.add("A/V1.cbz", 100);
    h.add_jxl("B/J1.cbz", 100);
    h.at(0.0);
    for _ in 0..2 {
        h.s.rates().record_volume("g-1@able", 100.0, 100.0, false);
        h.s.rates()
            .record_volume("g-1@fast-old", 100.0, 10.0, false);
    }
    let mut fast_old = h.connect_version("fast-old", 1, "0.7.4");
    let ops = fast_old.drain();
    assert_eq!(names(&volumes(&ops)), vec!["A/V1.cbz"]);
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&fast_old, ready(&sid));
    h.event(&fast_old, started(&sid, &claim, 100));
    let mut able = h.connect_version("able", 1, "0.7.5");
    assert_eq!(
        names(&volumes(&able.drain())),
        vec!["B/J1.cbz"],
        "the last volume waited for a warm session that cannot read it"
    );
}

#[test]
fn two_dead_sessions_stop_the_row_on_that_machine() {
    let mut h = harness(vec![primary()]);
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    for round in 0..2 {
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let claim = volumes(&ops)[0].1.clone();
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &claim, 2));
        h.event(
            &p,
            Event::Fatal {
                sid: sid.clone(),
                error: "CUDA out of memory".into(),
            },
        );
        h.event(&p, exit(&sid, Some(1)));
        assert_eq!(
            h.s.failures.len(),
            round + 1,
            "the oldest delivered volume is blamed"
        );
    }
    assert!(
        h.s.stopped
            .contains(&("g-1".to_string(), "box".to_string()))
    );
    assert!(
        opened(&p.drain()).is_empty(),
        "a stopped row opens no session on that machine"
    );
    // Another machine still runs the row.
    let mut q = h.connect("other", 1);
    assert_eq!(opened(&q.drain()).len(), 1);
    assert!(
        opened(&p.drain()).is_empty(),
        "a connect between polls does not forgive the row"
    );
    let rec = h.s.failures.values().next().unwrap();
    assert!(
        rec["error"]
            .as_str()
            .unwrap()
            .contains("CUDA out of memory"),
        "{rec}"
    );
}

#[test]
fn a_runner_that_never_starts_backs_off_and_blames_nothing() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    h.event(
        &p,
        Event::Fatal {
            sid: sid.clone(),
            error: "model file missing".into(),
        },
    );
    h.event(&p, exit(&sid, Some(1)));
    assert!(
        h.s.failures.is_empty(),
        "an environment failure blames no volume"
    );
    assert!(h.s.claims.is_empty());
    let backoff =
        h.s.start_backoff
            .get(&("g-1".to_string(), "box".to_string()))
            .expect("backoff recorded");
    assert_eq!(backoff.failures, 1);
    assert!(
        opened(&p.drain()).is_empty(),
        "backed off: no new session yet"
    );
    // The wait (poll interval × 4^0 = 30 s) runs out: the next scan tries again.
    h.at(31.0);
    assert_eq!(opened(&p.drain()).len(), 1);
}

#[test]
fn disconnect_returns_claims_unrecorded() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    assert!(h.s.failures.is_empty());
    assert!(h.s.sessions.is_empty());
    assert!(
        !h.s.attempted.contains(&Job::new("A/V1.cbz", "g-1")),
        "offered again this scan"
    );
    // A late volume_done from the dropped processor is ignored.
    h.done(&p, &sid, &claim, "V1.mokuro", 2, 1.0);
    assert!(!h.library().join("A/V1.mokuro").exists());
    // Another processor takes it in the same scan.
    let mut q = h.connect("other", 1);
    assert_eq!(names(&volumes(&q.drain())), vec!["A/V1.cbz"]);
}

#[test]
fn returned_claims_open_the_breaker() {
    let mut h = harness(vec![primary()]);
    for i in 1..=5 {
        h.add(&format!("A/V{i}.cbz"), 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let mut returned = 0;
    let mut proven = false;
    for _ in 0..20 {
        let ops = p.drain();
        for (sid, claim, _) in volumes(&ops) {
            if !proven {
                // One delivered archive proves the path.
                proven = true;
                h.event(
                    &p,
                    Event::Fetch {
                        sid: sid.clone(),
                        id: claim.clone(),
                        state: "ready".into(),
                        detail: Default::default(),
                    },
                );
                h.event(&p, started(&sid, &claim, 2));
                continue;
            }
            h.event(
                &p,
                Event::VolumeReturned {
                    sid,
                    id: claim,
                    class: "rejected".into(),
                    error: "403 from a proxy".into(),
                    detail: Default::default(),
                },
            );
            returned += 1;
        }
        if h.s.breaker_open(&p.pid) {
            break;
        }
    }
    assert_eq!(returned, 3, "the third return in a row opens the breaker");
    assert!(h.s.breaker_open(&p.pid));
    assert!(
        h.s.failures.is_empty(),
        "returns are never failures of a volume"
    );
    assert!(
        h.s.every_machine_held(),
        "a held breaker holds that machine"
    );
    assert!(volumes(&p.drain()).is_empty());
}

/// The catalog's "OCR failed" badge: a volume whose primary row has a live failure
/// record, with the public text of its kind (never the error, which names a
/// processor's paths). A replaced archive makes the record void: pending again.
#[test]
fn failing_volumes_carry_the_public_text_of_their_failure() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(
        &p,
        Event::VolumeFailed {
            sid: sid.clone(),
            id: claim,
            error: "no page images found in V1.cbz".into(),
        },
    );
    let failing = h.s.failing_volumes();
    assert_eq!(
        failing.get("a/v1.cbz").map(String::as_str),
        Some("This volume has no pages that could be decoded."),
        "{failing:?}"
    );
    // A new archive in its place: the record no longer speaks for it.
    let cbz = h.add("A/V1.cbz", 3);
    let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(h.t0 + 5.0);
    std::fs::File::options()
        .write(true)
        .open(&cbz)
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert!(h.s.failing_volumes().is_empty());
}

/// A failure of the volume itself (nothing in it decodes) is parked: no backoff
/// brings it back to the release that failed it, however long it waits; a machine of a
/// release that has not tried it gets it at once.
#[test]
fn a_failure_of_the_volume_is_parked_until_another_release_can_try() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.7.6");
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(
        &p,
        Event::VolumeFailed {
            sid: sid.clone(),
            id: claim,
            error: "no page images found in V1.cbz".into(),
        },
    );
    let rec = &h.s.failures["A/V1.cbz"];
    assert_eq!(rec["tried_by"], serde_json::json!(["0.7.6"]));
    assert_eq!(rec["library_version"], "0.7.0-test");
    h.event(&p, exit(&sid, Some(0)));
    h.at(365.0 * 86400.0);
    assert!(
        volumes(&p.drain()).is_empty(),
        "retried by the release that failed it"
    );
    let mut newer = h.connect_version("newer", 1, "0.7.7");
    assert_eq!(names(&volumes(&newer.drain())), vec!["A/V1.cbz"]);
}

/// An admin's "retry": the failure records go (one volume's, or all), so a parked
/// volume is offered again at once, even to the release that failed it.
#[test]
fn an_admin_retry_brings_a_parked_volume_back() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.add("B/V2.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_version("box", 2, "0.7.6");
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    h.event(&p, ready(&sid));
    for (_, claim, _) in volumes(&ops) {
        h.event(
            &p,
            Event::VolumeFailed {
                sid: sid.clone(),
                id: claim,
                error: "no page images found".into(),
            },
        );
    }
    h.event(&p, exit(&sid, Some(0)));
    assert_eq!(h.s.failures.len(), 2);
    h.at(86400.0);
    assert!(volumes(&p.drain()).is_empty());
    assert_eq!(h.s.retry_failed(Some("A/V1.cbz")), 1);
    assert!(h.s.failures.contains_key("B/V2.cbz"));
    h.at(86401.0);
    assert_eq!(names(&volumes(&p.drain())), vec!["A/V1.cbz"]);
    assert_eq!(h.s.retry_failed(None), 1);
    assert!(h.s.failures.is_empty());
}

/// A failure record stays while its archive is listed in any letter case, as on a
/// disk that ignores case: the series and volume in another case (and `.CBZ`) are the
/// one the library lists, the same on every host. Gone in every spelling, it goes.
#[test]
fn a_failure_record_follows_its_archive_in_any_case() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(
        &p,
        Event::VolumeFailed {
            sid: sid.clone(),
            id: claim,
            error: "no page images found".into(),
        },
    );
    h.event(&p, exit(&sid, Some(0)));
    assert!(h.s.failures.contains_key("A/V1.cbz"));
    let lib = h.library();
    std::fs::remove_dir_all(lib.join("A")).unwrap();
    write_cbz(&lib.join("a/v1.CBZ"), 2);
    h.s.prune_failures();
    assert!(h.s.failures.contains_key("A/V1.cbz"), "kept in any case");
    std::fs::remove_dir_all(lib.join("a")).unwrap();
    h.s.prune_failures();
    assert!(h.s.failures.is_empty(), "gone in every spelling");
}

#[test]
fn failure_backoff_waits_the_retry_delay() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(
        &p,
        Event::VolumeFailed {
            sid: sid.clone(),
            id: claim,
            error: "CUDA out of memory".into(),
        },
    );
    let rec =
        h.s.failures
            .get("A/V1.cbz")
            .expect("recorded under the bare key");
    assert_eq!(rec["attempts"], 1);
    h.event(&p, exit(&sid, Some(0)));
    assert!(p.drain().iter().all(|o| !matches!(o, Op::Volume(_))));
    h.at(29.0);
    assert!(volumes(&p.drain()).is_empty(), "still backing off at 29 s");
    h.at(31.0);
    assert_eq!(
        names(&volumes(&p.drain())),
        vec!["A/V1.cbz"],
        "retried after poll × 4^0 = 30 s"
    );
}

#[test]
fn settings_change_cancels_the_running_row() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    h.event(&p, ready(&sid));
    let mut changed = primary();
    changed.engine = "paddle-manga".into();
    let mut s = h.s.settings().clone();
    s.rows = vec![changed];
    h.s.handle(Msg::Apply {
        settings: Box::new(s),
        reply: None,
    });
    let ops = p.drain();
    assert!(
        ops.iter()
            .any(|o| matches!(o, Op::Cancel { sid: Some(s), .. } if *s == sid)),
        "{ops:?}"
    );
    assert!(h.s.failures.is_empty(), "a cancellation records nothing");
    assert!(!h.s.sessions.contains_key(&sid));
}

#[test]
fn pool_or_name_changes_never_cancel() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sid = opened(&p.drain())[0].clone();
    let mut renamed = primary();
    renamed.name = "nova".into();
    let mut s = h.s.settings().clone();
    s.rows = vec![renamed];
    h.s.handle(Msg::Apply {
        settings: Box::new(s),
        reply: None,
    });
    assert!(h.s.sessions.contains_key(&sid));
    assert!(!p.drain().iter().any(|o| matches!(o, Op::Cancel { .. })));
}

struct Short;
impl LibraryFacts for Short {
    fn missing_pages(&self, cbz: &std::path::Path) -> i64 {
        if cbz.ends_with("A/V1.cbz") { 5 } else { 0 }
    }
}

#[test]
fn missing_pages_withhold_layers() {
    let mut h = harness_with(vec![primary(), layer("g-2", "fast")], Arc::new(Short));
    h.add("A/V1.cbz", 2);
    h.add("A/V2.cbz", 2);
    std::fs::write(h.library().join("A/V1.mokuro"), "{}").unwrap();
    std::fs::write(h.library().join("A/V2.mokuro"), "{}").unwrap();
    h.at(0.0);
    let v1 = &h.s.owed.volumes["A/V1.cbz"];
    assert!(v1.rows.is_empty(), "no layer for a volume short of pages");
    assert_eq!(v1.skipped.len(), 1);
    assert_eq!(
        h.s.owed.volumes["A/V2.cbz"].rows.len(),
        1,
        "a whole volume still gets its layer"
    );
    let skipped = h.s.skipped_missing_pages();
    assert_eq!(skipped[0]["volume"], "V1");
    assert_eq!(skipped[0]["missing_pages"], 5);
    assert_eq!(skipped[0]["generations"][0], "fast");
}

#[test]
fn collection_discards_a_result_whose_archive_changed() {
    let mut h = harness(vec![primary()]);
    let cbz = h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    // The archive is replaced while it is read.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_cbz(&cbz, 3);
    h.done(&p, &sid, &claim, "V1.mokuro", 2, 1.0);
    assert!(
        !h.library().join("A/V1.mokuro").exists(),
        "a stale result is never installed"
    );
    assert!(h.s.failures.is_empty(), "and not a failure of the volume");
    // Released for a fresh claim of the new file, at once.
    let again = volumes(&p.drain());
    assert_eq!(again.len(), 1, "re-offered this scan");
    assert_ne!(again[0].1, claim);
}

#[test]
fn a_layer_is_stamped_and_named_after_its_row() {
    let mut h = harness(vec![primary(), layer("g-2", "fast")]);
    h.add("A/V1.cbz", 2);
    std::fs::write(
        h.library().join("A/V1.mokuro"),
        r#"{"version":"0.2.5","volume_uuid":"u-1","pages":[]}"#,
    )
    .unwrap();
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let (_, claim, _) = volumes(&ops)[0].clone();
    let name = match ops.iter().find_map(|o| {
        if let Op::Volume(v) = o {
            Some(v.sidecar_name.clone())
        } else {
            None
        }
    }) {
        Some(n) => n,
        None => panic!("no volume op"),
    };
    assert_eq!(name, "V1.fast.mokuro");
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    h.done(&p, &sid, &claim, &name, 2, 1.0);
    let text = std::fs::read_to_string(h.library().join("A/V1.fast.mokuro")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["volume_uuid"], "u-1",
        "a layer inherits the primary's volume id"
    );
    assert_eq!(v["title"], "A");
    assert_eq!(v["ocr_engine"]["generation"], "fast");
}

#[test]
fn a_replaced_archive_cancels_its_session() {
    let mut h = harness(vec![primary()]);
    let cbz = h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sid = opened(&p.drain())[0].clone();
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_cbz(&cbz, 5);
    h.s.handle(Msg::ArchiveArrived(cbz.clone()));
    let ops = p.drain();
    assert!(
        ops.iter()
            .any(|o| matches!(o, Op::Cancel { sid: Some(s), .. } if *s == sid)),
        "{ops:?}"
    );
    assert!(h.s.failures.is_empty());
    // And it is queued again at once (the new file).
    assert!(
        !volumes(&p.drain()).is_empty()
            || !h.s.claims.is_empty()
            || h.s.owed.volumes.contains_key("A/V1.cbz")
    );
}

fn bench_op(ops: &[Op]) -> Option<bunko_proto::BenchOp> {
    ops.iter().find_map(|o| match o {
        Op::Bench(b) => Some(b.clone()),
        _ => None,
    })
}

fn detail(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().unwrap().clone()
}

/// Enqueue a benchmark of `key` on `machine` and run what it caused (the sample is
/// packed inline): the op the processor got.
fn bench_on(
    h: &mut H,
    p: &mut Proc,
    key: &str,
    spec: Option<serde_json::Value>,
) -> bunko_proto::BenchOp {
    let req = bunko_server::ocr::sched::BenchRequest {
        key: key.into(),
        processor: p.name.clone(),
        spec,
        ..Default::default()
    };
    let v = h.s.bench_enqueue(req).expect("bench queued");
    assert_eq!(v["state"], "running");
    assert_eq!(v["waiting_for_queue"], false);
    h.at(0.0);
    bench_op(&p.drain()).expect("the bench op was sent")
}

#[test]
fn bench_preempts_and_holds_its_machine() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.add("A/V2.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sid = opened(&p.drain())[0].clone();
    assert!(!h.s.claims.is_empty());
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        ..Default::default()
    };
    let v = h.s.bench_enqueue(req).expect("bench queued");
    assert_eq!(v["state"], "running");
    h.at(0.0);
    let ops = p.drain();
    assert!(
        ops.iter()
            .any(|o| matches!(o, Op::Cancel { sid: Some(s), .. } if *s == sid)),
        "the machine's OCR was pre-empted: {ops:?}"
    );
    let op = bench_op(&ops).expect("bench sent");
    assert!(
        op.sample.ends_with(&format!("/bench/{}/sample", op.bid)),
        "{}",
        op.sample
    );
    assert_eq!(op.pages, 4, "two 2-page volumes: every page");
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", op.bid));
    assert!(sample.is_file(), "the sample waits for the processor");
    assert!(h.s.claims.is_empty());
    assert!(h.s.failures.is_empty());
    assert_eq!(h.s.queue_hold(), Some("benchmarking"));
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["sample"], serde_json::json!({"pages": 4, "volumes": 2}));
    assert_eq!(got["host"]["gpu"], "Test GPU");
    assert_eq!(got["preempted"][0]["volume"], "V1");
    let mut said = Said::new(
        serde_json::json!({"engine": "cpu"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.trial(
        "auto",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        4.0,
    );
    let best = said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        5.0,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "done");
    assert!(!sample.exists(), "the sample is removed with the run");
    assert!(
        h.s.queue_hold().is_none(),
        "the hold is released when the line empties"
    );
    assert!(
        !opened(&p.drain()).is_empty(),
        "OCR resumes on that machine"
    );
    // The machine's profile now carries its bench (never `.ocr-bench.json`).
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let row = prof
        .row("box", "g-1", Some(&primary().output_affecting()))
        .unwrap();
    assert_eq!(row.bench_pages_per_second(), Some(5.0));
    assert!(!h.storage().join(".ocr-bench.json").exists());
}

/// A benchmark says where it is and how long it has been there, so a slow one (a model
/// download, a card's first-run tuning, a page a minute on an old CPU) never looks hung:
/// `phase`, `phase_seconds`, `elapsed_seconds`, `quiet_seconds`, and a live rate in pages
/// a minute; it stays cancellable throughout.
#[test]
fn a_running_benchmark_reports_its_phase_and_clock() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        ..Default::default()
    };
    let v = h.s.bench_enqueue(req).expect("bench queued");
    assert_eq!(v["phase"], "sampling", "{v:#}");
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("the bench op was sent");
    // The machine is fetching and loading the model: no progress yet, but the clock runs.
    h.at(20.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "running");
    assert_eq!(got["phase"], "loading");
    assert_eq!(got["phase_seconds"], 20.0);
    assert_eq!(got["elapsed_seconds"], 20.0);
    assert_eq!(got["quiet_seconds"], 20.0);
    h.at(25.0);
    h.event(
        &p,
        Event::BenchReady {
            bid: op.bid.clone(),
            detail: detail(serde_json::json!({"startup_seconds": 24.0, "pages": 4, "tunable": true, "max_trials": 3})),
        },
    );
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["phase"], "measuring");
    assert_eq!(got["phase_seconds"], 0.0);
    h.at(40.0);
    h.event(
        &p,
        Event::BenchProgress {
            bid: op.bid.clone(),
            detail: detail(serde_json::json!({"trial": 1, "pages_done": 1, "pages": 4,
                "pages_per_second": 0.0125, "window_seconds": 0.0, "pages_measured": 1})),
        },
    );
    h.at(55.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["phase"], "measuring");
    assert_eq!(got["phase_seconds"], 30.0);
    assert_eq!(got["quiet_seconds"], 15.0);
    assert_eq!(got["elapsed_seconds"], 55.0);
    assert_eq!(got["progress"]["pages_done"], 1);
    assert_eq!(got["progress"]["rate_text"], "0.75 pages/min");
    let got =
        h.s.bench_cancel("g-1", "box")
            .expect("cancellable while measuring");
    assert_eq!(got["state"], "cancelled");
    assert_eq!(got["phase"], "cancelled");
}

#[test]
fn bench_done_is_completed_and_stored_as_0_5_2_did() {
    let mut row = primary();
    row.precision = "auto-balanced".into();
    row.pools.stage_workers.insert("detect".into(), 3);
    row.pools.stage_workers.insert("post".into(), 2);
    row.pools
        .stage_device
        .insert("engine".into(), "gpu:0".into());
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 6);
    h.add("B/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32", "fp16", "bf16"]);
    p.drain();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    // The measured row's own pools go out; the processor strips the widths.
    assert_eq!(op.spec.pools.stage_workers.get("detect"), Some(&3));
    assert_eq!(op.spec.precision, "auto-balanced");
    assert_eq!(op.spec.precision_pick, None);
    let bid = op.bid.clone();
    h.event(
        &p,
        Event::BenchReady {
            bid: bid.clone(),
            detail: detail(serde_json::json!({
                "startup_seconds": 9.952, "model_load_seconds": 7.1, "min_window_seconds": 20.0,
                "pages": 12, "tunable": true, "max_trials": 10,
                "stage_keys": ["detect", "engine", "post"],
                "stage_device": {"detect": "cpu", "engine": "gpu:0"},
            })),
        },
    );
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["progress"]["max_trials"], 10);
    assert_eq!(got["progress"]["trial"], 0);
    assert_eq!(got["host"]["devices"]["engine"], "gpu:0");
    assert_eq!(got["startup_seconds"], 9.952);
    h.event(
        &p,
        Event::BenchProgress {
            bid: bid.clone(),
            detail: detail(serde_json::json!({"trial": 1, "pass_index": 2, "pages_done": 7, "pages": 24,
                "stage_workers": {"detect": 3}, "pages_per_second": 4.9, "window_seconds": 3.1, "pages_measured": 6})),
        },
    );
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["progress"]["pass_index"], 2);
    assert_eq!(got["progress"]["max_trials"], 10);
    // The runner ran post at 1, not at its pin of 2.
    let mut said = Said::new(
        serde_json::json!({"detect": "cpu", "engine": "gpu:0"}),
        serde_json::json!({"detect": 3, "engine": 1, "post": 1}),
    );
    said.ready = detail(merged(
        &serde_json::Value::Object(said.ready.clone()),
        &serde_json::json!({"startup_seconds": 9.952, "max_trials": 10}),
    ));
    let bf16 = said.format("bf16", 5.1157);
    said.format("fp32", 1.5431);
    said.trial_mut(bf16)
        .insert("gpu_busy_pct".into(), serde_json::json!(80.8));
    said.done(bf16, Some("bf16"), "auto-balanced");
    said.done
        .insert("peak_vram_mb".into(), serde_json::json!(994));
    said.done.insert(
        "precision_why".into(),
        serde_json::json!("benchmark: bf16 5.12 p/s beat fp32 1.54 p/s"),
    );
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "done", "{got:#}");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    let best = &got["best"];
    // No width was compared: every pin stays as set, post's too, though the runner ran
    // it at 1 (a pin is reset only by its own pool's search; finding 3 of #163).
    assert_eq!(
        best["stage_workers"],
        serde_json::json!({"detect": 3, "post": 2})
    );
    assert_eq!(best["queue_capacity"], serde_json::json!({}));
    assert_eq!(best["stage_device"], serde_json::json!({"engine": "gpu:0"}));
    assert_eq!(best["same_as_spec"], true, "nothing to apply");
    assert!(
        best.get("precision").is_none(),
        "a precision is never a pool"
    );
    assert_eq!(
        best["gpu_busy_pct"], 80.8,
        "the winning trial's busy numbers"
    );
    assert_eq!(got["precision"], "bf16");
    assert_eq!(got["precision_mode"], "auto-balanced");
    assert_eq!(got["precision_trials"].as_array().unwrap().len(), 2);
    assert_eq!(got["peak_vram_mb"], 994);
    assert_eq!(got["progress"], serde_json::Value::Null);
    assert_eq!(got["estimates"]["volume_200_pages_seconds"], 39);
    assert_eq!(got["can_apply"], true, "{got:#}");
    assert_eq!(got["estimates"]["remaining_pages"], 12);
    assert_eq!(got["estimates"]["remaining_seconds"], 2);
    // The machine's profile: the 0.5.2 bench summary.
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let stored = prof
        .row("box", "g-1", Some(&row.output_affecting()))
        .unwrap();
    let bench = stored.bench.unwrap();
    let keys: Vec<&str> = bench.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "pages_per_second",
            "window_seconds",
            "gpu_busy_pct",
            "cpu_busy_pct",
            "startup_seconds",
            "host",
            "at",
            "precision",
            "precision_mode",
            "precision_trials",
            "precision_why"
        ]
    );
    assert_eq!(bench["host"]["devices"]["engine"], "gpu:0");
    assert_eq!(bench["at"], got["finished_at"]);
    // ... and the machine now runs the row at its pick.
    let spec = h.s.row_spec("box", &row);
    assert_eq!(spec.precision_pick.as_deref(), Some("bf16"));
    assert_eq!(
        spec.precision_why,
        "benchmark: bf16 5.12 p/s beat fp32 1.54 p/s"
    );
    // Where the precision stands on that machine, for every mode.
    let on = h.s.precision_on(&row);
    assert_eq!(on["box"]["auto-balanced"]["precision"], "bf16");
    assert_eq!(on["box"]["auto-balanced"]["bench"], "done");
    assert_eq!(on["box"]["auto-balanced"]["trials"][1]["precision"], "fp32");
    assert_eq!(
        on["box"]["auto-speed"]["bench"], "off",
        "autobench is off here"
    );
    assert_eq!(on["box"]["auto-accuracy"]["precision"], "bf16");
    assert!(on["box"]["auto-accuracy"].get("bench").is_none());
    assert_eq!(on["box"]["fp16"]["eligible"], true);
    // A mode change makes the stored bench stale: no pick any more.
    let mut speed = row.clone();
    speed.precision = "auto-speed".into();
    assert_eq!(h.s.row_spec("box", &speed).precision_pick, None);
}

#[test]
fn a_failed_benchmark_says_why_with_the_processors_words() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    h.event(
        &p,
        Event::Fatal {
            sid: op.bid.clone(),
            error: "could not load hayai-nova: no package".into(),
        },
    );
    assert_eq!(
        h.s.bench_get("g-1", "box")["state"],
        "running",
        "fatal waits for exit"
    );
    h.event(&p, exit(&op.bid, None));
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "failed");
    assert_eq!(
        got["error"],
        "the hayai-nova benchmark ended: could not load hayai-nova: no package"
    );
    // Without a fatal, with a status.
    let op = bench_on(&mut h, &mut p, "g-1", None);
    h.event(&p, exit(&op.bid, Some(1)));
    assert_eq!(
        h.s.bench_get("g-1", "box")["error"],
        "the hayai-nova benchmark ended with status 1 before it produced a result"
    );
}

#[test]
fn a_draft_is_measured_from_its_spec_and_kept_in_memory_only() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let spec = serde_json::json!({"engine": "ppocr-manga", "pools": {"stage_device": {}}});
    let op = bench_on(&mut h, &mut p, "draft-x1", Some(spec));
    assert_eq!(op.spec.engine, "ppocr-manga");
    h.event(
        &p,
        Event::BenchDone {
            bid: op.bid,
            detail: detail(serde_json::json!({"best": {"trial": 1, "pages_per_second": 9.0}})),
        },
    );
    let got = h.s.bench_get("draft-x1", "box");
    assert_eq!(got["state"], "done");
    assert_eq!(got["spec"]["engine"], "ppocr-manga");
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    assert!(
        prof.row("box", "draft-x1", None).is_none(),
        "a draft is never kept"
    );
}

#[test]
fn autobench_runs_first_then_the_row_runs_untuned_when_it_fails() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let ops = p.drain();
    assert!(
        opened(&ops).is_empty(),
        "an unmeasured row is not offered: {ops:?}"
    );
    let op = bench_op(&ops).expect("autobench sent");
    assert!(!op.precision_only);
    // A full search, whose evidence the library checks: a result cut short by a
    // tighter bound would never be kept.
    assert_eq!(op.budget_seconds, None);
    assert_eq!(op.evidence, bunko_proto::BENCH_EVIDENCE);
    assert!(h.s.bench_get("g-1", "box")["autobench"] == true);
    h.event(
        &p,
        Event::Fatal {
            sid: op.bid.clone(),
            error: "the models would not load".into(),
        },
    );
    h.event(&p, exit(&op.bid, None));
    // Failed: the pair runs untuned from now on.
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
}

#[test]
fn autobench_applies_best_where_nobody_set_pools_and_then_offers_the_row() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("autobench sent");
    let mut said = Said::new(
        serde_json::json!({"engine": "cpu"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.trial(
        "auto",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        4.0,
    );
    let best = said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        5.0,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    h.say(&p, &op, &said);
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let stored = prof
        .row("box", "g-1", Some(&primary().output_affecting()))
        .unwrap();
    assert_eq!(
        stored.pools["stage_workers"],
        serde_json::json!({"detect": 2})
    );
    let raw = prof.load("box");
    // Marked automatic, with what decided them: this evidence, one lane, now.
    let marker = &raw["rows"]["g-1"]["pools_autobench"];
    assert_eq!(marker["evidence"], bunko_proto::BENCH_EVIDENCE);
    assert_eq!(marker["lanes"], 1);
    assert!(marker["at"].is_number(), "{marker}");
    // Measured: the row is offered there now, with the found pools.
    h.at(1.0);
    let ops = p.drain();
    let open = ops.iter().find_map(|o| match o {
        Op::OpenSession { generation, .. } => Some(generation.clone()),
        _ => None,
    });
    let open = open.expect("the row runs there now");
    assert_eq!(open.pools.stage_workers.get("detect"), Some(&2));
}

#[test]
fn hand_set_pools_get_a_precision_only_autobench_and_keep_their_pools() {
    let mut row = primary();
    row.precision = "auto-balanced".into();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    // A person set this machine's pools: no width tuning there, but a pick is owed.
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let pools = serde_json::json!({"stage_workers": {"detect": 1}, "queue_capacity": {}, "stage_device": {}});
    prof.set_pools(
        "gpubox",
        "g-1",
        pools.as_object().unwrap(),
        Some(&row.output_affecting()),
        false,
        false,
    );
    h.at(0.0);
    let mut p = h.connect_gpu("gpubox", &["fp32", "fp16", "bf16"]);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("a precision bench");
    assert!(op.precision_only);
    assert_eq!(
        op.spec.pools.stage_workers.get("detect"),
        Some(&1),
        "its pools as set"
    );
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    )
    .precision_only();
    let bf16 = said.format("bf16", 5.0);
    said.format("fp32", 2.0);
    said.done(bf16, Some("bf16"), "auto-balanced");
    h.say(&p, &op, &said);
    let stored = prof
        .row("gpubox", "g-1", Some(&row.output_affecting()))
        .unwrap();
    assert_eq!(
        stored.pools["stage_workers"],
        serde_json::json!({"detect": 1}),
        "never a pool from a precision-only run"
    );
    assert_eq!(stored.bench.unwrap()["precision"], "bf16");
    h.at(1.0);
    let open = p.drain().into_iter().find_map(|o| match o {
        Op::OpenSession { generation, .. } => Some(generation),
        _ => None,
    });
    let open = open.expect("the row runs there now");
    assert_eq!(open.precision_pick.as_deref(), Some("bf16"));
}

/// Regression (review finding): a mismatched result name used to be joined under
/// `.processing/<sid>/<claim>/` and its PARENT removed — `../keep/x.mokuro` removed a
/// sibling directory (on Windows `C:x.mokuro` replaced the whole path). The cleanup now
/// removes `.processing/<sid>/<claim>` built from the server's ids only.
#[test]
fn a_mismatched_result_name_removes_only_its_claim_directory() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 3);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    let processing = h.storage().join(".processing");
    let claim_dir = processing.join(&sid).join(&claim);
    let keep = processing.join(&sid).join("keep");
    std::fs::create_dir_all(&claim_dir).unwrap();
    std::fs::create_dir_all(&keep).unwrap();
    std::fs::write(keep.join("precious"), b"x").unwrap();
    std::fs::write(claim_dir.join("V1.mokuro"), b"{}").unwrap();
    for name in ["../keep/x.mokuro", "..", "C:x.mokuro", "/abs/x.mokuro"] {
        h.s.handle(Msg::ResultStored {
            pid: p.pid.clone(),
            sid: sid.clone(),
            claim: claim.clone(),
            name: name.into(),
            sha256: "0".repeat(64),
        });
        assert!(keep.join("precious").is_file(), "{name}");
    }
    assert!(!claim_dir.exists());
    // Ids that are not the server's own never reach the filesystem either.
    std::fs::create_dir_all(&claim_dir).unwrap();
    h.s.handle(Msg::ResultStored {
        pid: p.pid.clone(),
        sid: format!("{sid}/keep"),
        claim: "..".into(),
        name: "x.mokuro".into(),
        sha256: "0".repeat(64),
    });
    assert!(keep.join("precious").is_file());
    assert!(claim_dir.is_dir());
}

/// Regression (review finding): a processor that dropped off between uploading a result
/// and its `volume_done` left that result in `.processing/<sid>/<claim>` for good: the
/// drop forgot the upload, and nothing ever swept the directory. A session's end
/// removes its uploads; the drop now does too, and its claim goes back as before.
#[test]
fn a_processor_that_drops_off_leaves_no_uploaded_result_behind() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 3);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let (claim, sidecar) = ops
        .iter()
        .find_map(|o| match o {
            Op::Volume(v) => Some((v.claim.clone(), v.sidecar_name.clone())),
            _ => None,
        })
        .expect("a volume was sent");
    // Its result arrived, as the upload stores it; its `volume_done` never does.
    let session_dir = h.storage().join(".processing").join(&sid);
    let claim_dir = session_dir.join(&claim);
    std::fs::create_dir_all(&claim_dir).unwrap();
    std::fs::write(claim_dir.join(bunko_proto::RESULT_FILE), b"{}").unwrap();
    // A half-written upload of the same session.
    std::fs::create_dir_all(session_dir.join("v99")).unwrap();
    std::fs::write(
        session_dir
            .join("v99")
            .join(format!("{}.part", bunko_proto::RESULT_FILE)),
        b"{",
    )
    .unwrap();
    h.s.handle(Msg::ResultStored {
        pid: p.pid.clone(),
        sid: sid.clone(),
        claim: claim.clone(),
        name: sidecar,
        sha256: "0".repeat(64),
    });
    assert!(claim_dir.join(bunko_proto::RESULT_FILE).is_file());

    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });

    assert!(h.s.claims.is_empty(), "{:?}", h.s.claims);
    assert!(h.s.results.is_empty());
    assert!(!session_dir.exists(), "its uploads were left behind");
    assert!(h.s.failures.is_empty(), "a drop records nothing");
    assert!(!h.library().join("A/V1.mokuro").exists());
    // The volume goes to the next processor, whose upload has a directory of its own.
    let mut q = h.connect("other", 1);
    assert_eq!(names(&volumes(&q.drain())), ["A/V1.cbz"]);
}

/// This server's own hardware: a local machine on a channel, as `LocalUp` makes it.
fn local_up(h: &mut H, formats: &[&str]) -> tokio::sync::mpsc::UnboundedReceiver<Op> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": formats, "provider": "rocm", "arch": "gfx1201"}],
        "engine_revisions": current_revisions(ENGINES),
    }))
    .unwrap();
    let host = bunko_proto::HostInfo {
        cpu: "Test CPU".into(),
        gpu: Some("Test GPU".into()),
        backend: "rocm".into(),
        ..Default::default()
    };
    h.s.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host,
    });
    rx
}

fn drain_rx(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Op>) -> Vec<Op> {
    let mut out = Vec::new();
    while let Ok(op) = rx.try_recv() {
        out.push(op);
    }
    out
}

#[test]
fn this_servers_autobench_lands_in_its_own_profile_and_bench_file() {
    let mut row = primary();
    row.precision = "auto-speed".into();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut ops = local_up(&mut h, &["fp32", "fp16", "bf16"]);
    h.at(0.0);
    let sent = drain_rx(&mut ops);
    assert!(opened(&sent).is_empty(), "measured first: {sent:?}");
    let op = bench_op(&sent).expect("an autobench of this server");
    assert!(!op.precision_only);
    assert!(
        std::path::Path::new(&op.sample).is_file(),
        "the in-process processor reads the sample in place: {}",
        op.sample
    );
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.format("bf16", 8.1);
    said.format("fp16", 8.6);
    said.format("fp32", 1.9);
    let best = said.trial(
        "widen detect to 8",
        Some("fp16"),
        serde_json::json!({"detect": 8}),
        serde_json::json!({}),
        10.0,
    );
    said.done(best, Some("fp16"), "auto-speed");
    h.say_local(&op, &said);
    let got = h.s.bench_get("g-1", "local");
    assert_eq!(got["state"], "done");
    assert_eq!(
        got["host"]["cpu"]
            .as_str()
            .map(|c| c.starts_with("Test CPU")),
        Some(true)
    );
    // This server's result: `.ocr-bench.json` AND (an autobench) its own profile.
    let saved = bunko_sched::bench_file::BenchFile::new(&h.storage()).load();
    assert_eq!(saved["g-1"]["precision"], "fp16");
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let mine = prof
        .row(
            bunko_server::ocr::profiles::LOCAL_PROFILE,
            "g-1",
            Some(&row.output_affecting()),
        )
        .unwrap();
    assert_eq!(
        mine.pools["stage_workers"],
        serde_json::json!({"detect": 8})
    );
    assert_eq!(mine.bench.as_ref().unwrap()["precision"], "fp16");
    // ... and runs the row with them, at its pick.
    h.at(1.0);
    let sent = drain_rx(&mut ops);
    let open = sent.iter().find_map(|o| match o {
        Op::OpenSession { generation, .. } => Some(generation.clone()),
        _ => None,
    });
    let open = open.expect("the row runs here now");
    assert_eq!(open.precision_pick.as_deref(), Some("fp16"));
    assert_eq!(open.pools.stage_workers.get("detect"), Some(&8));
    // Its rate prior is the benchmark's until real runs come in.
    let bench = h.s.machine_bench("g-1", "local").unwrap();
    assert_eq!(bench.pages_per_second, Some(10.0));
}

#[test]
fn hand_set_pools_on_this_server_are_never_width_tuned() {
    let mut row = primary();
    row.pools.stage_workers.insert("detect".into(), 2);
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut ops = local_up(&mut h, &["fp32", "fp16", "bf16"]);
    h.at(0.0);
    let sent = drain_rx(&mut ops);
    assert!(bench_op(&sent).is_none(), "{sent:?}");
    assert_eq!(opened(&sent).len(), 1, "the table is used as written");
}

/// Regression (a fresh desktop install): the owner benchmarked the row on this server by
/// hand, and the scheduler then benchmarked it again ("before it runs there") because a
/// benchmark by hand reached `.ocr-bench.json` but not this server's profile, the one
/// thing the autobench looks at. One benchmark per engine and machine: the volume runs
/// straight after it, untuned (a run by hand never changes the pools).
#[test]
fn a_benchmark_by_hand_on_this_server_is_not_run_again_before_its_first_volume() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 6);
    let mut ops = local_up(&mut h, &["fp32", "fp16", "bf16"]);
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        ..Default::default()
    };
    let v = h.s.bench_enqueue(req).expect("bench queued");
    assert_eq!(v["autobench"], false);
    h.at(0.0);
    let sent = drain_rx(&mut ops);
    let op = bench_op(&sent).expect("the benchmark asked for");
    assert!(opened(&sent).is_empty(), "the benchmark holds the queue");
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.trial(
        "auto",
        Some("bf16"),
        serde_json::json!({}),
        serde_json::json!({}),
        8.0,
    );
    let best = said.trial(
        "widen detect to 5",
        Some("bf16"),
        serde_json::json!({"detect": 5}),
        serde_json::json!({}),
        8.9,
    );
    said.done(best, Some("bf16"), "auto-accuracy");
    h.say_local(&op, &said);
    assert_eq!(h.s.bench_get("g-1", "local")["state"], "done");
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let mine = prof
        .row(
            bunko_server::ocr::profiles::LOCAL_PROFILE,
            "g-1",
            Some(&row.output_affecting()),
        )
        .expect("the run by hand is this server's benchmark of the row");
    assert_eq!(mine.bench.as_ref().unwrap()["pages_per_second"], 8.9);
    assert!(mine.pools.is_empty(), "a run by hand never sets pools");
    for t in [1.0, 2.0, 30.0] {
        h.at(t);
        let sent = drain_rx(&mut ops);
        assert!(
            bench_op(&sent).is_none(),
            "measured again at {t}s: {sent:?}"
        );
        if !opened(&sent).is_empty() {
            break;
        }
    }
    assert!(
        !h.s.claims.is_empty(),
        "the volume runs after the benchmark"
    );
    assert!(h.s.bench_get("g-1", "local")["autobench"] != true);
}

/// One autobench round on a device whose auto modes run fp32 (bf16 emulated or a CPU),
/// then the row runs there; the fp32 benchmark stays current through later scans.
fn fp32_device_autobenches_once(device: serde_json::Value, runs_on: &str) {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 4);
    h.add("A/V2.cbz", 4);
    h.at(0.0);
    let catalog = serde_json::json!({
        "engines": ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU", "formats": ["fp32", "bf16"], "provider": "cpu", "arch": "x86_64"}, device.clone()],
        "engine_revisions": current_revisions(ENGINES),
    });
    let mut p = h.connect_catalog("box", 1, catalog);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("one autobench");
    // auto-accuracy on this device is fp32: what the engines there will run.
    let row = primary();
    let on = h.s.precision_on(&row);
    assert_eq!(
        on["box"]["auto-accuracy"]["precision"], "fp32",
        "{device}: {on:#?}"
    );
    let mut said = Said::new(
        serde_json::json!({"engine": runs_on}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let best = said.trial(
        "auto",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        2.7,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    h.say(&p, &op, &said);
    h.event(&p, exit(&op.bid, None));
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    let judged = h.s.machine_profile("box", &row).unwrap();
    assert!(!judged.stale_bench && judged.bench.is_some(), "{device}");
    assert!(
        prof.row("box", "g-1", Some(&row.output_affecting()))
            .unwrap()
            .bench
            .is_some()
    );
    // The volume runs there now, and later scans ask for no benchmark again.
    let mut benches = 0;
    let mut opened_any = false;
    for t in [1.0, 31.0, 62.0, 93.0] {
        h.at(t);
        let ops = p.drain();
        benches += ops.iter().filter(|o| matches!(o, Op::Bench(_))).count();
        opened_any |= !opened(&ops).is_empty();
        for sid in opened(&ops) {
            h.event(&p, ready(&sid));
        }
    }
    assert_eq!(benches, 0, "{device}: benchmarked again");
    assert!(opened_any, "{device}: the row never ran");
}

#[test]
fn rdna2_with_bf16_packages_runs_auto_modes_at_fp32_and_benchmarks_once() {
    fp32_device_autobenches_once(
        serde_json::json!(
            {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "rocm", "arch": "gfx1030"}
        ),
        "gpu:0",
    );
    fp32_device_autobenches_once(
        serde_json::json!(
            {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "rocm", "arch": "gfx1032"}
        ),
        "gpu:0",
    );
}

#[test]
fn turing_runs_auto_modes_at_fp32_and_benchmarks_once() {
    fp32_device_autobenches_once(
        serde_json::json!(
            {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_75"}
        ),
        "gpu:0",
    );
}

#[test]
fn a_bf16_cpu_runs_auto_modes_at_fp32_and_benchmarks_once() {
    // A GPU with no package for it: the engines run the row on the CPU (AVX512_BF16,
    // a bf16 package), and the CPU's auto modes are fp32.
    fp32_device_autobenches_once(
        serde_json::json!(
            {"id": "gpu:0", "label": "no package", "formats": [], "provider": "cuda", "arch": "sm_89"}
        ),
        "cpu",
    );
}

#[test]
fn forced_bf16_still_runs_where_a_package_exists() {
    let mut row = primary();
    row.precision = "bf16".into();
    let h = {
        let mut h = harness(vec![row.clone()]);
        h.add("A/V1.cbz", 4);
        h.at(0.0);
        h
    };
    let mut h = h;
    let rdna2 = serde_json::json!({
        "engines": ["hayai-nova", "ppocr-manga"], "detectors": ["ppocr-manga"],
        "engine_revisions": current_revisions(["hayai-nova", "ppocr-manga"]),
        "devices": [{"id": "cpu", "label": "CPU", "provider": "cpu", "arch": "x86_64", "formats": ["fp32"]},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "rocm", "arch": "gfx1030"}],
    });
    let mut p = h.connect_catalog("rdna2", 1, rdna2);
    let on = h.s.precision_on(&row);
    assert_eq!(on["rdna2"]["bf16"]["eligible"], true);
    assert_eq!(on["rdna2"]["auto-accuracy"]["precision"], "fp32");
    h.at(1.0);
    assert_eq!(
        opened(&p.drain()).len(),
        1,
        "a forced bf16 row runs on RDNA2"
    );
    let turing = serde_json::json!({
        "engines": ["hayai-nova", "ppocr-manga"], "detectors": ["ppocr-manga"],
        "engine_revisions": current_revisions(["hayai-nova", "ppocr-manga"]),
        "devices": [{"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_75"}],
    });
    let _q = h.connect_catalog("turing", 1, turing);
    let on = h.s.precision_on(&row);
    assert_eq!(on["turing"]["bf16"]["eligible"], false, "{on:#?}");
    // A CPU with a bf16 package runs a forced bf16 row (the engines allow it there).
    let cpu = serde_json::json!({
        "engines": ["hayai-nova", "ppocr-manga"], "detectors": ["ppocr-manga"],
        "engine_revisions": current_revisions(["hayai-nova", "ppocr-manga"]),
        "devices": [{"id": "cpu", "label": "CPU", "formats": ["fp32", "bf16"], "provider": "cpu", "arch": "x86_64"},
                    {"id": "gpu:0", "label": "no package", "formats": [], "provider": "cuda", "arch": "sm_89"}],
    });
    let _c = h.connect_catalog("zen4", 1, cpu);
    let on = h.s.precision_on(&row);
    assert_eq!(on["zen4"]["bf16"]["eligible"], true, "{on:#?}");
    assert_eq!(on["zen4"]["auto-accuracy"]["precision"], "fp32");
}

/// A processor whose build of the row's engine is older than this library's revision
/// is offered none of its work: its output would be outdated the moment it landed, and
/// the upgrade would queue the volume again. One announcing the current revision is. A
/// 0.7 processor announces none, which counts as revision 1: refused like any other
/// older build once the engine is past its first revision.
#[test]
fn a_processor_with_an_older_engine_revision_gets_no_work() {
    let engine = primary().engine;
    let now = bunko_layout::sidecar::engine_revision(&engine);
    let older = now - 1;
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let catalog = |revision: u32| {
        serde_json::json!({
            "engines": [&engine],
            "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
            "engine_revisions": {&engine: revision},
        })
    };
    let mut stale = h.connect_catalog("stale", 1, catalog(older));
    assert!(
        opened(&stale.drain()).is_empty(),
        "offered to revision {older}"
    );
    let why = h.s.refusal(&stale.pid, &primary()).expect("a refusal");
    assert!(why.contains(&format!("revision {older},")), "{why}");
    let mut current = h.connect_catalog("current", 1, catalog(now));
    assert_eq!(opened(&current.drain()).len(), 1);
    assert!(h.s.refusal(&current.pid, &primary()).is_none());
    // A 0.7 processor announces no revisions: that is revision 1, whatever the engine
    // is at today. Refused when 1 is older than the library's, with those words.
    let old = h.connect_catalog(
        "old",
        1,
        serde_json::json!({
            "engines": [&engine],
            "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
        }),
    );
    let why = h.s.refusal(&old.pid, &primary());
    if now > 1 {
        let why = why.expect("a refusal of a 0.7 processor");
        assert!(why.contains("revision 1,"), "{why}");
    } else {
        assert!(why.is_none(), "{why:?}");
    }
}

/// A registering processor is told the engines of the enabled rows, and a row's detector
/// when it is not the default one: a block detector's compiled package is fetched ahead
/// of work too. Each want once; a disabled row wants nothing.
#[test]
fn a_registration_names_the_detector_of_a_row_that_reads_with_another_one() {
    let row = |id: &str, engine: &str, detector: Option<&str>| {
        let mut g = layer(id, id);
        g.engine = engine.into();
        g.detector = detector.map(str::to_string);
        g
    };
    let mut off = row("g-6", &primary().engine, Some("ctd-lines"));
    off.enabled = false;
    let mut h = harness(vec![
        primary(),
        row("g-2", "nar-small", Some("animetext-blocks")),
        row("g-3", "nar-small", Some("animetext-blocks")),
        row("g-4", "nar-small", None),
        row("g-5", "charspot-small", Some("animetext-blocks")),
        off,
    ]);
    h.at(0.0);
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::Register {
        input: bunko_server::ocr::sched::RegisterInput {
            username: "acct-tower".into(),
            body: serde_json::json!({
                "protocol": 3,
                "name": "tower",
                "host": {"cpu": "Test CPU (8 cores)", "backend": "cpu"},
                "catalog": {"engines": ENGINES, "detectors": ["ppocr-manga"],
                            "devices": [{"id": "cpu", "label": "CPU"}],
                            "engine_revisions": current_revisions(ENGINES)},
                "max_sessions": 1,
            }),
            account_stamp: None,
        },
        reply,
    });
    let bunko_server::ocr::sched::RegisterOutcome::Ok(reg) = rx.try_recv().unwrap() else {
        panic!("register refused")
    };
    let want = |engine: &str, detector: Option<&str>| bunko_proto::EngineWant {
        engine: engine.into(),
        precision: primary().precision,
        detector: detector.map(str::to_string),
    };
    assert_eq!(
        reg.engines,
        Some(vec![
            want(&primary().engine, None),
            want("nar-small", Some("animetext-blocks")),
            want("nar-small", None),
            want("charspot-small", Some("animetext-blocks")),
        ])
    );
    // On the wire: the default detector is left out, another one is named.
    let wire = serde_json::to_value(&reg).unwrap();
    assert_eq!(wire["engines"][0].get("detector"), None, "{wire}");
    assert_eq!(wire["engines"][1]["detector"], "animetext-blocks", "{wire}");
}

/// An installed sidecar carries its install time, its revision (1 where the runner
/// wrote none) and a v1 content seal over the block that holds both.
#[test]
fn an_installed_sidecar_is_dated_revisioned_and_sealed() {
    let mut h = harness(vec![primary(), layer("g-2", "fast")]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let (_, claim, _) = volumes(&ops)[0].clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    h.done_with(
        &p,
        &sid,
        &claim,
        "V1.mokuro",
        2,
        1.0,
        br#"{"version":"0.2.5","title":"x","volume":"y","ocr_engine":{"id":"hayai-nova","generator":"mokuro-bunko"},"pages":[]}"#,
    );
    let bytes = std::fs::read(h.library().join("A/V1.mokuro")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let block = &v["ocr_engine"];
    assert_eq!(block["revision"], 1);
    let created = block["created"].as_str().expect("an install time");
    assert!(created.ends_with('Z') && created.len() >= 20, "{created}");
    assert!(block["seal"].as_str().unwrap().starts_with("v1:"));
    assert!(bunko_layout::seal::is_sealed(&bytes));
}

/// A processor's first job: `(processor, sid, claim, sidecar name)`, the volume started.
fn first_job(h: &mut H, pages: u32) -> (Proc, String, String, String) {
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let (_, claim, _) = volumes(&ops)[0].clone();
    let name = ops
        .iter()
        .find_map(|o| match o {
            Op::Volume(v) => Some(v.sidecar_name.clone()),
            _ => None,
        })
        .expect("a volume op");
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, pages));
    (p, sid, claim, name)
}

/// The `ocr_sidecar_rejected` audit reasons.
fn rejected_reasons(h: &H) -> Vec<String> {
    h.db.as_ref()
        .unwrap()
        .list_audit_events(200, None)
        .unwrap()
        .into_iter()
        .filter(|e| e.action == "ocr_sidecar_rejected")
        .filter_map(|e| {
            let d: serde_json::Value = serde_json::from_str(e.details.as_deref()?).ok()?;
            d["reason"].as_str().map(str::to_string)
        })
        .collect()
}

/// Every file name in `dir`, sorted.
fn listing(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const SUPERSEDED: &str = "a sidecar was already at the destination; the result was discarded";

/// A result in the shape a hayai-nova runner writes, at `revision`.
fn hayai_result(revision: u32) -> Vec<u8> {
    format!(
        r#"{{"version":"0.2.5","title":"x","volume":"y","ocr_engine":{{"id":"hayai-nova","revision":{revision},"detector":"ppocr-manga","generator":"mokuro-bunko"}},"pages":[]}}"#
    )
    .into_bytes()
}

/// The rename race (critique S6): a reader renamed a volume and PUT its main sidecar
/// while the OCR of the new name ran. The person's file stays, the result is
/// discarded (no `Vol_1.mokuro` beside it, ever), the job is not failed, and the next
/// walk owes nothing.
#[test]
fn a_main_sidecar_that_arrived_during_the_job_is_kept_and_the_result_discarded() {
    let mut h = harness_db(vec![primary()], Arc::new(FileFacts), None);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let (p, sid, claim, name) = first_job(&mut h, 2);
    let reader = r#"{"version":"0.2.5","title":"A","volume":"V1","pages":[]}"#;
    std::fs::write(h.library().join("A/V1.mokuro"), reader).unwrap();
    h.done_with(&p, &sid, &claim, &name, 2, 1.0, &hayai_result(1));
    assert_eq!(
        std::fs::read_to_string(h.library().join("A/V1.mokuro")).unwrap(),
        reader
    );
    assert_eq!(listing(&h.library().join("A")), ["V1.cbz", "V1.mokuro"]);
    assert_eq!(rejected_reasons(&h), [SUPERSEDED]);
    assert!(h.s.failures.is_empty(), "not a failure of the volume");
    assert!(h.s.claims.is_empty());
    h.at(31.0);
    assert!(h.s.claims.is_empty(), "owed nothing on the next walk");
    assert!(h.s.pending_jobs().is_empty());
}

/// A layer a reader rename moved in while the row ran (sealed, the same revision): kept
/// as it is, no `Vol.fast_1.mokuro`. A person's file at the row's name, Bunko's output a
/// person corrected and another engine's are kept even against a newer revision.
#[test]
fn a_layer_already_at_the_destination_is_kept() {
    let edited = {
        let mut v: serde_json::Value = serde_json::from_str(&sealed(
            r#"{"ocr_engine":{"id":"hayai-nova","revision":1},"pages":[]}"#,
        ))
        .unwrap();
        v["edited"] = serde_json::json!({"by": "mokuro-reader", "at": "2026-10-29T00:00:00Z"});
        v.to_string()
    };
    for (existing, result_revision) in [
        (
            sealed(
                r#"{"volume":"V1","ocr_engine":{"id":"hayai-nova","revision":1,"generation":"fast"},"pages":[]}"#,
            ),
            1,
        ),
        (
            r#"{"version":"0.2.5","pages":[{"img_path":"a.jpg","blocks":[]}]}"#.to_string(),
            2,
        ),
        (edited, 2),
        (
            sealed(r#"{"ocr_engine":{"id":"paddle-manga","revision":1},"pages":[]}"#),
            2,
        ),
        // Unsealed: only a stamp, which anyone can write.
        (
            r#"{"ocr_engine":{"id":"hayai-nova","revision":1},"pages":[]}"#.to_string(),
            2,
        ),
    ] {
        let mut h = harness_db(
            vec![primary(), layer("g-2", "fast")],
            Arc::new(FileFacts),
            None,
        );
        h.add("A/V1.cbz", 2);
        std::fs::write(
            h.library().join("A/V1.mokuro"),
            r#"{"version":"0.2.5","pages":[]}"#,
        )
        .unwrap();
        h.at(0.0);
        let (p, sid, claim, name) = first_job(&mut h, 2);
        assert_eq!(name, "V1.fast.mokuro");
        std::fs::write(h.library().join("A/V1.fast.mokuro"), &existing).unwrap();
        h.done_with(
            &p,
            &sid,
            &claim,
            &name,
            2,
            1.0,
            &hayai_result(result_revision),
        );
        assert_eq!(
            std::fs::read_to_string(h.library().join("A/V1.fast.mokuro")).unwrap(),
            existing
        );
        assert_eq!(
            listing(&h.library().join("A")),
            ["V1.cbz", "V1.fast.mokuro", "V1.mokuro"]
        );
        assert_eq!(rejected_reasons(&h), [SUPERSEDED]);
        assert!(h.s.failures.is_empty());
    }
}

/// Bunko's own sealed output of the same engine at a lower revision is replaced in
/// place by the newer result; nothing is kept beside it.
#[test]
fn bunkos_own_older_revision_at_the_destination_is_replaced_in_place() {
    let mut h = harness_db(
        vec![primary(), layer("g-2", "fast")],
        Arc::new(FileFacts),
        None,
    );
    h.add("A/V1.cbz", 2);
    std::fs::write(
        h.library().join("A/V1.mokuro"),
        r#"{"version":"0.2.5","pages":[]}"#,
    )
    .unwrap();
    h.at(0.0);
    let (p, sid, claim, name) = first_job(&mut h, 2);
    std::fs::write(
        h.library().join("A/V1.fast.mokuro"),
        sealed(r#"{"ocr_engine":{"id":"hayai-nova","revision":1,"generation":"fast"},"pages":[]}"#),
    )
    .unwrap();
    h.done_with(&p, &sid, &claim, &name, 2, 1.0, &hayai_result(2));
    let bytes = std::fs::read(h.library().join("A/V1.fast.mokuro")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["ocr_engine"]["revision"], 2);
    assert!(bunko_layout::seal::is_sealed(&bytes));
    assert_eq!(
        listing(&h.library().join("A")),
        ["V1.cbz", "V1.fast.mokuro", "V1.mokuro"]
    );
    assert!(rejected_reasons(&h).is_empty());
}

// --- a large queue, and processors that come and go -------------------------------------

/// The ids of the benchmarks queued or running on `machine`, in line order.
fn line_bids(h: &H, machine: &str) -> Vec<String> {
    h.s.bench
        .lines
        .get(machine)
        .map(|l| l.iter().map(|r| r.bid.clone()).collect())
        .unwrap_or_default()
}

/// A processor that has measured none of its rows takes nothing until its benchmarks
/// land. Once a row's benchmark is asked for, its claims pass over that row's other
/// volumes without looking at them in the library. Each look lists the volume's folder
/// several times (a provider index read on a cloud library), and claims that looked at
/// every one of a large queue's volumes stalled the scheduler for seconds per claim.
/// What shows it here: volumes gone since the walk stay listed, as nothing looked.
#[test]
fn an_unmeasured_processor_passes_over_the_volumes_of_a_row_it_waits_to_measure() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    for v in 1..=4 {
        h.add(&format!("A/V{v}.cbz"), 2);
    }
    h.at(0.0);
    for v in 2..=4 {
        std::fs::remove_file(h.library().join(format!("A/V{v}.cbz"))).unwrap();
    }
    let mut p = h.connect_gpu("box", &["fp32"]);
    assert!(
        bench_op(&p.drain()).is_some(),
        "the row's benchmark is asked for"
    );
    for v in 2..=4 {
        assert!(
            h.s.owed.volumes.contains_key(&format!("A/V{v}.cbz")),
            "V{v} was looked at"
        );
    }
}

/// A processor reconnects whenever its link drops or its backend changes. One that
/// comes back unchanged carries on with the benchmarks it had queued: the one it was
/// running is sent again with the sample already packed, and none is asked for again.
/// Each ask packed a new sample from the library and logged "Benchmarking ...", for
/// every row on every reconnect.
#[test]
fn a_processor_back_unchanged_carries_on_with_its_benchmarks() {
    let mut h = harness(vec![primary(), layer("g-2", "fast")]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    let bids = line_bids(&h, "box");
    assert_eq!(bids.len(), 2, "one benchmark per row");
    assert_eq!(bids[0], first.bid);
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", first.bid));
    assert!(sample.is_file());
    let mut last = first.bid.clone();
    for _ in 0..3 {
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "the socket closed".into(),
        });
        assert!(line_bids(&h, "box").is_empty(), "no line while it is away");
        assert!(!h.s.held("box"), "nothing is held for a machine away");
        p = h.connect_gpu("box", &["fp32"]);
        let again = bench_op(&p.drain()).expect("the running benchmark is sent again");
        // The same run, as a new attempt.
        assert!(
            again.bid.starts_with(&format!("{}-a", first.bid)),
            "{}",
            again.bid
        );
        assert!(
            again
                .sample
                .ends_with(&format!("/bench/{}/sample", first.bid)),
            "the sample it packed: {}",
            again.sample
        );
        last = again.bid;
        assert_eq!(line_bids(&h, "box"), bids, "no benchmark asked for again");
        assert!(sample.is_file(), "its sample is kept");
    }
    // It ends as any benchmark does, and the queued one follows.
    h.event(
        &p,
        Event::BenchDone {
            bid: last,
            detail: detail(serde_json::json!({"evidence": bunko_proto::BENCH_EVIDENCE, "best": {"trial": 1, "pages_per_second": 4.0}, "precision": "fp32", "precision_mode": "auto-accuracy"})),
        },
    );
    assert_eq!(h.s.bench_get("g-1", "box")["state"], "done");
    let next = bench_op(&p.drain()).expect("the queued benchmark follows");
    assert_eq!(next.bid, bids[1]);
}

/// A processor back with another catalog (a pack installed, a card gone) is measured
/// for what it is now: what it had queued is given up and asked for again.
#[test]
fn a_processor_back_changed_has_its_benchmarks_asked_again() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let mut p = h.connect_gpu("box", &["fp32", "fp16"]);
    let again = bench_op(&p.drain()).expect("asked for again");
    assert_ne!(again.bid, first.bid);
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", first.bid));
    assert!(!sample.exists(), "the old sample is removed");
}

/// A processor that stays away has its benchmarks given up after
/// [`BENCH_PARK_SECONDS`], as one that left did at once before; back later, it is
/// measured afresh.
#[test]
fn a_processor_away_too_long_has_its_benchmarks_given_up() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    h.at(bunko_server::ocr::sched::BENCH_PARK_SECONDS + 60.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "failed", "{got}");
    assert_eq!(got["error"], "box disconnected");
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", first.bid));
    assert!(!sample.exists(), "its sample is removed");
    let mut p = h.connect_gpu("box", &["fp32"]);
    let again = bench_op(&p.drain()).expect("measured afresh");
    assert_ne!(again.bid, first.bid);
}

/// A processor back while it installs its backend runs no benchmark (one would fail
/// there and leave the row unmeasured): its line carries on once it is available.
#[test]
fn a_processor_back_while_installing_carries_on_once_available() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    let catalog = h.s.machines[&p.pid].catalog_value.clone();
    let host = h.s.machines[&p.pid].host_value.clone();
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    // It registers again, unchanged but still installing (a pack it fetches).
    let mut p = reconnect_installing(&mut h, "box", host, catalog);
    assert!(
        bench_op(&p.drain()).is_none(),
        "nothing runs while it installs"
    );
    h.event(
        &p,
        Event::Availability(bunko_proto::Availability::default()),
    );
    let again = bench_op(&p.drain()).expect("its benchmark carries on");
    assert!(
        again.bid.starts_with(&format!("{}-a", first.bid)),
        "{}",
        again.bid
    );
}

/// Register `name` again with `host` and `catalog`, paused while it installs, and open
/// its socket.
fn reconnect_installing(
    h: &mut H,
    name: &str,
    host: serde_json::Value,
    catalog: serde_json::Value,
) -> Proc {
    let username = format!("acct-{name}");
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::Register {
        input: bunko_server::ocr::sched::RegisterInput {
            username: username.clone(),
            body: serde_json::json!({
                "protocol": 3, "name": name, "host": host, "catalog": catalog,
                "max_sessions": 1,
                "availability": {"paused": true, "reason": "installing"},
            }),
            account_stamp: None,
        },
        reply,
    });
    let pid = match rx.try_recv().unwrap() {
        bunko_server::ocr::sched::RegisterOutcome::Ok(r) => r.processor_id,
        other => panic!("register refused: {other:?}"),
    };
    let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::SocketOpen {
        pid: pid.clone(),
        username,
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

/// A benchmark parked for its machine's return shows as queued and can be cancelled.
/// It used to read as idle (or an old result) for up to ten minutes, and cancelling it
/// was refused.
#[test]
fn a_parked_benchmark_shows_as_queued_and_cancels() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "queued", "{got}");
    assert_eq!(got["waiting_for_machine"], true, "{got}");
    let got = h.s.bench_cancel("g-1", "box").expect("cancelled");
    assert_eq!(got["state"], "cancelled", "{got}");
    assert!(h.s.bench.parked.is_empty());
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", first.bid));
    assert!(!sample.exists(), "its sample is removed");
}

/// A clean stop ends the runs parked for processors that dropped off earlier and
/// removes their samples: no processor returns to this process, and nothing else
/// removes them from `.processing`.
#[test]
fn a_stop_removes_the_samples_of_parked_benchmarks() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    let first = bench_op(&p.drain()).expect("the first autobench");
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", first.bid));
    assert!(sample.is_file(), "kept for the return");
    h.s.handle(Msg::Stop);
    assert!(h.s.bench.parked.is_empty());
    assert!(!sample.exists(), "a parked sample outlived the stop");
}

/// A machine back but still paused when its parked runs expire did not disconnect: the
/// error says it never became available.
#[test]
fn a_parked_benchmark_of_a_paused_machine_expires_as_unavailable() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32"]);
    bench_op(&p.drain()).expect("the first autobench");
    let catalog = h.s.machines[&p.pid].catalog_value.clone();
    let host = h.s.machines[&p.pid].host_value.clone();
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let _p = reconnect_installing(&mut h, "box", host, catalog);
    h.at(bunko_server::ocr::sched::BENCH_PARK_SECONDS + 60.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "failed", "{got}");
    assert_eq!(
        got["error"], "box did not become available within 10 minutes",
        "{got}"
    );
}

/// This server's own OCR turned on or off, as a settings save applies it (`Msg::Apply`).
fn set_local_processing(h: &mut H, on: bool) {
    let mut s = h.s.settings.clone();
    s.local_processing = on;
    h.s.handle(Msg::Apply {
        settings: Box::new(s),
        reply: None,
    });
}

/// Regression (owner report): this server's OCR, turned off in the settings mid-queue,
/// went on claiming volumes for itself for minutes, still weighed itself when placing
/// volumes and still showed as a machine. The setting retired only its idle lanes; the
/// busy one stayed, and its session never drained. Turned off, it stops at once: what it
/// ran goes back to the queue unrecorded and on to the processor that is connected,
/// nothing more is sent to it, it is no machine any more, nothing it ran is installed,
/// and its scratch directory goes once its processor has wound down. Turned on again,
/// it takes work as before.
#[test]
fn turning_local_processing_off_stops_this_servers_ocr_at_once() {
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    for rel in ["A/V1.cbz", "A/V2.cbz"] {
        h.add(rel, 4);
    }
    h.at(0.0);
    let mut local = local_up(&mut h, &["fp32"]);
    h.at(1.0);
    let sent = drain_rx(&mut local);
    let sid = opened(&sent)[0].clone();
    let held = volumes(&sent);
    assert_eq!(held.len(), 2, "{sent:?}");
    let event = |h: &mut H, event: Event| {
        h.s.handle(Msg::Event {
            pid: "local".into(),
            event,
        })
    };
    event(&mut h, ready(&sid));
    event(&mut h, started(&sid, &held[0].1, 4));
    // The runner finished the other volume just as it was told to stop: its result
    // waits in the scratch directory, as the in-process processor leaves it.
    let scratch = h.storage().join(".processing").join(&sid);
    let result_dir = scratch.join(&held[1].1);
    std::fs::create_dir_all(&result_dir).unwrap();
    std::fs::write(result_dir.join(bunko_proto::RESULT_FILE), b"{}").unwrap();
    // A processor connects with nothing left to take.
    let mut p = h.connect("box", 1);
    assert!(volumes(&p.drain()).is_empty());

    set_local_processing(&mut h, false);

    assert!(!h.s.machines.contains_key("local"), "still a machine");
    assert!(
        h.s.lanes.iter().all(|l| l.pid != "local"),
        "{:?}",
        h.s.lanes
    );
    assert!(h.s.sessions.values().all(|s| !s.local));
    assert!(
        h.s.claims.values().all(|c| c.pid == p.pid),
        "{:?}",
        h.s.claims
    );
    assert!(h.s.failures.is_empty(), "turning it off records nothing");
    // What it held went to the processor that is connected.
    let mut taken = names(&volumes(&p.drain()));
    taken.sort();
    assert_eq!(taken, ["A/V1.cbz", "A/V2.cbz"]);
    // Nothing more goes to this server: its link is closed.
    for dt in [2.0, 40.0, 80.0] {
        h.at(dt);
    }
    let sent = drain_rx(&mut local);
    assert!(volumes(&sent).is_empty(), "{sent:?}");
    assert!(matches!(
        local.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
    assert!(h.s.processors().iter().all(|m| m["local"] != true));
    assert!(
        h.s.connected_machines()
            .iter()
            .all(|m| m["machine"] != "local")
    );
    assert!(!h.library().join("A/V1.mokuro").exists());
    assert!(!h.library().join("A/V2.mokuro").exists());
    // Its scratch directory goes once its processor has wound down.
    assert!(
        scratch.is_dir(),
        "kept while its runner may still write there"
    );
    h.run(|s| s.sweep_local_scratch());
    assert!(!scratch.exists(), "left behind");

    // Turned on again: it comes up and takes work again.
    set_local_processing(&mut h, true);
    let mut local = local_up(&mut h, &["fp32"]);
    let arrived = h.add("B/V1.cbz", 4);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(81.0);
    let sent = drain_rx(&mut local);
    assert!(
        volumes(&sent)
            .iter()
            .any(|(_, _, a)| std::path::Path::new(a).ends_with("B/V1.cbz")),
        "{sent:?}"
    );
}

/// A lane of this server claims nothing while its own OCR is off, and its open session
/// drains, however the setting got there (defense in depth: turning it off drops this
/// server's machine, lanes and sessions at once).
#[test]
fn a_lane_of_this_server_claims_nothing_while_local_processing_is_off() {
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 4);
    }
    h.at(0.0);
    let mut local = local_up(&mut h, &["fp32"]);
    h.at(1.0);
    let sent = drain_rx(&mut local);
    let sid = opened(&sent)[0].clone();
    let held = volumes(&sent);
    assert_eq!(held.len(), 2, "{sent:?}");
    let lane = h.s.lanes.iter().find(|l| l.pid == "local").unwrap().id;
    // The setting flips under the lane, without the settings path.
    h.s.settings.local_processing = false;
    assert_eq!(h.s.claim(lane, Some("g-1")), (None, false));
    assert_eq!(h.s.claim(lane, None), (None, false));
    // A volume that ends frees a slot of its session that nothing refills.
    h.s.handle(Msg::Event {
        pid: "local".into(),
        event: Event::VolumeFailed {
            sid: sid.clone(),
            id: held[0].1.clone(),
            error: "the page pipeline failed".into(),
        },
    });
    let sent = drain_rx(&mut local);
    assert!(volumes(&sent).is_empty(), "{sent:?}");
    assert!(
        h.s.sessions[&sid].draining.is_some(),
        "{:?}",
        h.s.sessions[&sid]
    );
}

/// A local claim's archive fetched from a cloud library for a session that is gone
/// (this server's OCR was turned off meanwhile) names a job that may be another
/// machine's claim by then: the late fetch leaves that claim alone. It used to give it
/// back to the queue, and the processor's result was then thrown away as late.
#[test]
fn a_late_cloud_fetch_leaves_another_machines_claim_alone() {
    let mut h = harness(vec![primary()]);
    let cbz = h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let sent = p.drain();
    assert_eq!(names(&volumes(&sent)), ["A/V1.cbz"]);
    let job = Job::new("A/V1.cbz", "g-1");
    let hold = bunko_server::ocr::sched::SpoolHold(Arc::new(bunko_store::LocalPath::InPlace(cbz)));
    let late = job.clone();
    h.run(move |s| s.spooled("a-session-that-ended", &late, Ok(hold)));
    assert_eq!(
        h.s.claims.get(&job).map(|c| c.pid.clone()),
        Some(p.pid.clone()),
        "the processor's claim was given back"
    );
    let late = job.clone();
    h.run(move |s| s.spooled("a-session-that-ended", &late, Err("gone".into())));
    assert_eq!(
        h.s.claims.get(&job).map(|c| c.pid.clone()),
        Some(p.pid.clone()),
        "the processor's claim was given back"
    );
}

/// A benchmark on this server cut short by turning its OCR off says so: it failed with
/// "local disconnected", the internal machine id, as if a processor had dropped off.
#[test]
fn a_benchmark_cut_short_by_turning_this_servers_ocr_off_says_so() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut ops = local_up(&mut h, &["fp32"]);
    h.at(0.0);
    let op = bench_op(&drain_rx(&mut ops)).expect("an autobench of this server");

    set_local_processing(&mut h, false);

    let got = h.s.bench_get("g-1", "local");
    assert_eq!(got["state"], "failed", "{got}");
    assert_eq!(got["error"], "OCR on this machine was turned off", "{got}");
    let sample = h
        .storage()
        .join(".processing")
        .join(format!("{}.cbz", op.bid));
    assert!(!sample.exists(), "its sample is removed");
}

/// The ended sessions kept for late events (a `volume_done` or result upload after a
/// session ended answers 409 `session_ended`) stay an hour: after that the map holds
/// none of them, so a server that runs for months does not keep every session it ever
/// ended.
#[test]
fn ended_sessions_are_forgotten_after_an_hour() {
    let mut h = harness(vec![primary()]);
    for rel in [
        "A/V1.cbz", "A/V2.cbz", "B/V1.cbz", "B/V2.cbz", "C/V1.cbz", "C/V2.cbz",
    ] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut sids = Vec::new();
    for name in ["a", "b", "c"] {
        let mut p = h.connect(name, 1);
        let ops = p.drain();
        sids.push(opened(&ops)[0].clone());
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "the socket closed".into(),
        });
    }
    for sid in &sids {
        assert!(
            h.s.ended_sessions.contains_key(sid),
            "{sid} kept for late events"
        );
    }
    h.at(1800.0);
    assert_eq!(h.s.ended_sessions.len(), 3, "half an hour on: still kept");
    h.at(3601.0);
    assert!(
        h.s.ended_sessions.is_empty(),
        "an hour on: forgotten ({:?})",
        h.s.ended_sessions
    );
}

/// However many sessions end within the hour, the map keeps the newest
/// `ENDED_SESSIONS_MAX` of them.
#[test]
fn ended_sessions_keep_at_most_the_newest_few_thousand() {
    use bunko_server::ocr::sched::ENDED_SESSIONS_MAX;
    let mut h = harness(vec![primary()]);
    h.at(0.0);
    let extra = 10;
    for i in 0..ENDED_SESSIONS_MAX + extra {
        h.s.ended_sessions
            .insert(format!("s{i}"), h.t0 + i as f64 * 0.1);
    }
    h.at(600.0);
    assert_eq!(h.s.ended_sessions.len(), ENDED_SESSIONS_MAX);
    for i in 0..extra {
        assert!(
            !h.s.ended_sessions.contains_key(&format!("s{i}")),
            "s{i} is among the oldest"
        );
    }
    assert!(h.s.ended_sessions.contains_key(&format!("s{extra}")));
    assert!(
        h.s.ended_sessions
            .contains_key(&format!("s{}", ENDED_SESSIONS_MAX + extra - 1))
    );
}

// ---- A benchmark's result is checked before it is kept (spec B1; the reviews of #163
// and #168). A processor is the owner's own machine running this release: it says
// whether its search finished and what it searched (its own tests prove that). The
// library keeps a result only when it answers the request it sent that machine, says it
// is complete, reads within its bounds and is still about the row and machine as they
// are; then it believes it.

/// A GPU processor that also runs the text-box recognizer and the AnimeText detector.
fn connect_textbox(h: &mut H, name: &str) -> Proc {
    let engines = ["hayai-nova", "paddle-manga", "ppocr-manga", "nar-small"];
    let catalog = serde_json::json!({
        "engines": engines,
        "detectors": ["ppocr-manga", "animetext-blocks"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(engines),
    });
    h.connect_catalog(name, 1, catalog)
}

fn textbox_row() -> bunko_core::generations::Generation {
    let mut row = primary();
    row.engine = "nar-small".into();
    row.detector = Some("animetext-blocks".into());
    row
}

/// A benchmark of `key` by hand on `p` whose processor says `said`: the result as the
/// panel reads it.
fn bench_said(h: &mut H, p: &mut Proc, key: &str, said: &Said) -> serde_json::Value {
    let op = bench_on(h, p, key, None);
    h.say(p, &op, said);
    h.s.bench_get(key, &p.name.clone())
}

/// The bench the machine's profile keeps for `row`.
fn kept(
    h: &H,
    machine: &str,
    row: &bunko_core::generations::Generation,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    bunko_server::ocr::profiles::Profiles::new(&h.storage())
        .row(machine, &row.id, Some(&row.output_affecting()))
        .and_then(|r| r.bench)
}

/// The GPU format contest of an auto-balanced row (bf16 against fp32), then a width
/// that pays: what an honest search of it says.
fn balanced_search() -> Said {
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.format("bf16", 5.0);
    said.format("fp32", 2.0);
    let best = said.trial(
        "widen detect to 2",
        Some("bf16"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        6.0,
    );
    said.done(best, Some("bf16"), "auto-balanced");
    said
}

fn balanced_harness() -> (H, Proc, bunko_core::generations::Generation) {
    let mut row = primary();
    row.precision = "auto-balanced".into();
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32", "fp16", "bf16"]);
    p.drain();
    (h, p, row)
}

/// A truthful search of PP-OCR's own road (`detect` on a device, then `layout`) on a
/// CPU machine: the auto widths, then a wider layout that pays.
fn ppocr_search() -> Said {
    let mut said = Said::new(
        serde_json::json!({"detect": "cpu"}),
        serde_json::json!({"detect": 2, "layout": 1}),
    );
    said.trial(
        "auto",
        None,
        serde_json::json!({}),
        serde_json::json!({}),
        4.0,
    );
    let best = said.trial(
        "widen layout to 2",
        None,
        serde_json::json!({"layout": 2}),
        serde_json::json!({}),
        5.0,
    );
    said.done(best, None, "auto-accuracy");
    said
}

/// Every truthful shape of a complete search is kept and offered (R2, R3, #13 of the
/// #168 review): a CPU-only machine, a GPU format contest with a format that would not
/// load, PP-OCR's own road (detect and layout, only detect on a device), a text-box
/// engine whose CPU side would not load, one whose CPU side wins, a detect placement the
/// GPU keeps, and precision-only runs on hand-set pools (queue and device pins, and a
/// pin the engine clamps to what the card holds).
#[test]
fn an_honest_full_search_is_kept_on_every_row_shape() {
    // CPU only.
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let mut said = Said::new(
        serde_json::json!({"engine": "cpu"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.trial(
        "auto",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        4.0,
    );
    let best = said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        5.0,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["can_apply"], true, "{got:#}");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"detect": 2})
    );
    assert!(kept(&h, "box", &primary()).is_some());

    // A GPU format contest; fp32 would not load there.
    let (mut h, mut p, row) = balanced_harness();
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let bf16 = said.format("bf16", 5.0);
    said.no_format("fp32");
    said.done(bf16, Some("bf16"), "auto-balanced");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["precision"], "bf16");
    assert_eq!(kept(&h, "box", &row).unwrap()["precision"], "bf16");

    // PP-OCR's own road.
    let mut row = primary();
    row.engine = "ppocr-manga".into();
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let got = bench_said(&mut h, &mut p, "g-1", &ppocr_search());
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["can_apply"], true, "{got:#}");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"layout": 2})
    );
    assert!(kept(&h, "box", &row).is_some());

    // A text-box engine on the GPU whose CPU side would not load.
    let row = textbox_row();
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = connect_textbox(&mut h, "tb");
    p.drain();
    let mut said = Said::new(
        serde_json::json!({"detect": "cpu", "engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let gpu = said.trial(
        "engine on gpu:0",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        3.0,
    );
    said.no_cpu("engine_placement");
    said.done(gpu, Some("fp32"), "auto-accuracy");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["best"]["stage_device"], serde_json::json!({}));

    // Its CPU side measured faster: the engine moves, and is widened there.
    let mut said = Said::new(
        serde_json::json!({"detect": "cpu", "engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.trial(
        "engine on gpu:0",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        2.0,
    );
    let cpu = serde_json::json!({"engine": "cpu"});
    said.trial(
        "engine on cpu",
        Some("fp32"),
        serde_json::json!({"engine": 6}),
        cpu.clone(),
        4.0,
    );
    let best = said.trial(
        "widen engine to 7",
        Some("fp32"),
        serde_json::json!({"engine": 7}),
        cpu,
        4.5,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(
        got["best"]["stage_device"],
        serde_json::json!({"engine": "cpu"})
    );
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"engine": 7})
    );
    assert_eq!(got["can_apply"], true);

    // AnimeText on the GPU (the engine pinned there), its CPU side within the tie.
    let mut pinned = textbox_row();
    pinned
        .pools
        .stage_device
        .insert("engine".into(), "gpu:0".into());
    let mut h = harness(vec![pinned.clone()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = connect_textbox(&mut h, "tb");
    p.drain();
    let mut said = Said::new(
        serde_json::json!({"detect": "gpu:0", "engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let gpu = said.trial(
        "detect on gpu:0",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({}),
        3.0,
    );
    said.trial(
        "detect on cpu",
        Some("fp32"),
        serde_json::json!({}),
        serde_json::json!({"detect": "cpu"}),
        3.1,
    );
    said.done(gpu, Some("fp32"), "auto-accuracy");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(
        got["best"]["stage_device"],
        serde_json::json!({"engine": "gpu:0"})
    );

    // Precision only, on pools a person set (a queue and a device pinned too).
    let (mut h, mut p, mut row) = balanced_harness();
    row.pools.stage_workers.insert("detect".into(), 2);
    row.pools.queue_capacity.insert("post".into(), 8);
    row.pools
        .stage_device
        .insert("engine".into(), "gpu:0".into());
    let spec = row.to_value();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        spec: Some(spec),
        precision_only: true,
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("sent");
    assert!(op.precision_only);
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 2, "engine": 1, "post": 1}),
    )
    .precision_only();
    let bf16 = said.format("bf16", 5.0);
    let fp32 = said.format("fp32", 2.0);
    for n in [bf16, fp32] {
        said.trial_mut(n)["queue_capacity"]["post"] = serde_json::json!(8);
    }
    said.done(bf16, Some("bf16"), "auto-balanced");
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"detect": 2})
    );
    assert_eq!(
        got["best"]["queue_capacity"],
        serde_json::json!({"post": 8})
    );

    // Precision only, with an engine pin of 12 the card runs at 8 (the engine's own
    // structural limit): what ran is what the processor says, and the pin is the
    // owner's, kept as set.
    let (mut h, mut p, mut row) = balanced_harness();
    row.pools.stage_workers.insert("engine".into(), 12);
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        spec: Some(row.to_value()),
        precision_only: true,
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("sent");
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 8, "post": 1}),
    )
    .precision_only();
    let bf16 = said.format("bf16", 5.0);
    said.format("fp32", 2.0);
    said.done(bf16, Some("bf16"), "auto-balanced");
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["precision"], "bf16");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"engine": 12})
    );
    assert_eq!(kept(&h, "box", &row).unwrap()["precision"], "bf16");
}

/// A processor that says more than any search does is refused cheaply: trials past the
/// limit, a report or a `bench_done` over its size bound, a table longer than a road.
/// Nothing of it is held past its bound, and nothing is kept.
#[test]
fn a_flood_of_trials_or_stage_keys_is_refused_and_never_held() {
    // Far more trials than any search makes: the server holds a bounded number.
    let (mut h, mut p, row) = balanced_harness();
    let mut said = balanced_search();
    let copy = said.trial_mut(1).clone();
    for n in 0..5000u64 {
        let mut t = copy.clone();
        t.insert("n".into(), serde_json::json!(1000 + n));
        said.trials.push(t);
    }
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "unverified", "{:#}", got["reason"]);
    let held = got["trials"].as_array().map_or(0, Vec::len);
    assert!(held <= 64, "the server held {held} trials");
    assert!(kept(&h, "box", &row).is_none());

    type Spoil = fn(&mut Said);
    let cases: [(&str, Spoil); 5] = [
        ("a bench_ready over its bound", |s| {
            let keys: Vec<String> = (0..5000).map(|i| format!("k{i}")).collect();
            s.ready.insert("stage_keys".into(), serde_json::json!(keys));
        }),
        ("a bench_done over its bound", |s| {
            s.done.insert(
                "precision_why".into(),
                serde_json::json!("x".repeat(100_000)),
            );
        }),
        ("a best table with stages no row has", |s| {
            let wide: serde_json::Map<String, serde_json::Value> = (0..40)
                .map(|i| (format!("k{i}"), serde_json::json!(2)))
                .collect();
            s.done["best"]["stage_workers"] = serde_json::Value::Object(wide);
        }),
        ("a width no machine runs", |s| {
            s.done["best"]["stage_workers"]["detect"] = serde_json::json!(100_000);
        }),
        (
            "a placement table longer than a road, within the byte bound",
            |s| {
                let long: serde_json::Map<String, serde_json::Value> = (0..17)
                    .map(|i| (format!("k{i}"), serde_json::json!("cpu")))
                    .collect();
                s.ready
                    .insert("stage_device".into(), serde_json::Value::Object(long));
            },
        ),
    ];
    for (case, spoil) in cases {
        let (mut h, mut p, row) = balanced_harness();
        let mut said = balanced_search();
        spoil(&mut said);
        let got = bench_said(&mut h, &mut p, "g-1", &said);
        assert_eq!(got["outcome"], "unverified", "{case}: {got:#}");
        assert_eq!(got["can_apply"], false, "{case}");
        assert!(kept(&h, "box", &row).is_none(), "{case}: kept");
        let size = serde_json::to_vec(&got).unwrap().len();
        assert!(size < 64 * 1024, "{case}: the panel holds {size} bytes");
    }

    // A phase report over its bound: read for its size before anything it says.
    let (mut h, mut p, row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let mut events = balanced_search().events(&op);
    let mut flood = serde_json::Map::new();
    flood.insert("phase".into(), serde_json::json!("loading"));
    flood.insert("padding".into(), serde_json::json!("x".repeat(100_000)));
    events.insert(
        1,
        Event::BenchProgress {
            bid: op.bid.clone(),
            detail: flood,
        },
    );
    for e in events {
        h.event(&p, e);
    }
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(
        got["outcome"], "unverified",
        "a flooded phase report: {got:#}"
    );
    assert!(kept(&h, "box", &row).is_none());
}

/// R6: every value a result would write into a stored table is held to the rules an
/// owner's own edit is: known stages, device ids, a width an owner may set, a known
/// precision mode. A result that breaks one is shown, never stored or applied. A
/// placement the machine really fell back to is still read.
#[test]
fn a_malformed_setting_is_never_stored_or_applied() {
    let pinned = |h: &mut H| {
        h.s.settings.rows[0]
            .pools
            .stage_device
            .insert("engine".into(), "gpu:0".into());
    };
    type Spoil = fn(&mut Said);
    let cases: [(&str, Spoil); 3] = [
        ("a placement that is no device", |s| {
            s.ready["stage_device"]["engine"] = serde_json::json!("vulkan:0");
        }),
        ("more workers than an owner may set", |s| {
            s.done["best"]["stage_workers"]["detect"] = serde_json::json!(65);
        }),
        ("a precision mode that does not exist", |s| {
            s.done
                .insert("precision_mode".into(), serde_json::json!("auto-turbo"));
        }),
    ];
    for (case, spoil) in cases {
        let (mut h, mut p, _) = balanced_harness();
        pinned(&mut h);
        let row = h.s.settings.rows[0].clone();
        let mut said = balanced_search();
        spoil(&mut said);
        let got = bench_said(&mut h, &mut p, "g-1", &said);
        assert_eq!(got["outcome"], "unverified", "{case}: {got:#}");
        assert_eq!(got["can_apply"], false, "{case}");
        assert_eq!(got["best"]["stage_device"], serde_json::json!({}), "{case}");
        assert!(kept(&h, "box", &row).is_none(), "{case}: kept");
    }

    // The pinned card could not take it, and the engine ran on the CPU: a real
    // fallback, read and kept.
    let (mut h, mut p, _) = balanced_harness();
    pinned(&mut h);
    let row = h.s.settings.rows[0].clone();
    let mut said = balanced_search();
    said.ready["stage_device"]["engine"] = serde_json::json!("cpu");
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["can_apply"], true, "{got:#}");
    assert_eq!(got["best"]["stage_device"]["engine"], "cpu", "{got:#}");
    assert!(kept(&h, "box", &row).is_some());
}

/// A search the processor says stopped short, or one from an attempt that never said
/// it was ready, is shown for what it is and never kept: not in the profile, not
/// offered for Apply.
#[test]
fn a_search_cut_short_or_unproven_is_never_kept() {
    let (mut h, mut p, row) = balanced_harness();
    let mut said = balanced_search();
    said.done
        .insert("outcome".into(), serde_json::json!("incomplete"));
    said.done
        .insert("reason".into(), serde_json::json!("deadline"));
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "incomplete", "{got:#}");
    assert_eq!(got["status"], "incomplete");
    assert_eq!(got["reason"], "deadline");
    assert_eq!(got["can_apply"], false);
    assert_eq!(got["best"]["stage_workers"], serde_json::json!({}));
    assert!(got.get("precision").is_none_or(|p| p.is_null()), "{got:#}");
    // The numbers it measured are still shown.
    assert_eq!(got["best"]["pages_per_second"], 6.0, "{got:#}");
    assert!(kept(&h, "box", &row).is_none());

    // Trials and a result, but no `bench_ready` from this attempt.
    let (mut h, mut p, row) = balanced_harness();
    let said = balanced_search();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    for e in said.events(&op).into_iter().skip(1) {
        h.event(&p, e);
    }
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert!(kept(&h, "box", &row).is_none());
}

/// The pin-erasure defect (`cb58e5c8`): a pool changes only where the processor names
/// it as searched. Here the engine's width differs between the GPU and CPU placements
/// (the CPU derives its own) and only detect was searched: the engine's and post's pins
/// stay. A pool it searched whose derivation won goes back to auto.
#[test]
fn an_unsearched_pin_is_never_reset_to_auto() {
    let mut row = textbox_row();
    row.pools.stage_workers.insert("detect".into(), 3);
    row.pools.stage_workers.insert("engine".into(), 3);
    row.pools.stage_workers.insert("post".into(), 3);
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = connect_textbox(&mut h, "tb");
    p.drain();
    // The runner ran each stage at 1, not at its pin.
    let said_of = || {
        let mut said = Said::new(
            serde_json::json!({"detect": "cpu", "engine": "gpu:0"}),
            serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
        );
        said.trial(
            "engine on gpu:0",
            Some("fp32"),
            serde_json::json!({}),
            serde_json::json!({}),
            5.0,
        );
        said.trial(
            "engine on cpu",
            Some("fp32"),
            serde_json::json!({"engine": 4}),
            serde_json::json!({"engine": "cpu"}),
            2.0,
        );
        said
    };
    let mut said = said_of();
    let best = said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        6.0,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    said.done["coverage"]["width"]["searched_keys"] = serde_json::json!(["detect"]);
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"detect": 2, "engine": 3, "post": 3})
    );

    // Detect searched and the derivation won: its pin goes back to auto.
    let mut said = said_of();
    said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        4.0,
    );
    said.done(1, Some("fp32"), "auto-accuracy");
    said.done["coverage"]["width"]["searched_keys"] = serde_json::json!(["detect"]);
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(
        got["best"]["stage_workers"],
        serde_json::json!({"detect": "auto", "engine": 3, "post": 3})
    );
}

/// Finding 10 and N2 (#163): Apply is offered for a result proven by these rules, of the
/// row's recipe as it is now (an equivalent spelling of it too), on the hardware it was
/// measured on, while that machine is connected; an older result is shown only.
#[test]
fn apply_is_offered_only_for_a_proven_result_of_this_recipe_on_this_hardware() {
    let (mut h, mut p, _) = balanced_harness();
    let got = bench_said(&mut h, &mut p, "g-1", &balanced_search());
    assert_eq!(got["can_apply"], true, "{got:#}");
    // Other pools on the row are no other recipe.
    h.s.settings.rows[0]
        .pools
        .stage_workers
        .insert("post".into(), 2);
    assert_eq!(h.s.bench_get("g-1", "box")["can_apply"], true);
    // Another precision mode is.
    h.s.settings.rows[0].precision = "auto-speed".into();
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false);
    assert!(
        got["cannot_apply"].as_str().unwrap().contains("recipe"),
        "{got:#}"
    );
    h.s.settings.rows[0].precision = "auto-balanced".into();
    // The machine away, then back with other hardware.
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false, "{got:#}");
    // Registered again with the same hardware, its socket not open yet: not connected.
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let catalog = serde_json::json!({
        "engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(ENGINES),
    });
    h.s.handle(Msg::Register {
        input: bunko_server::ocr::sched::RegisterInput {
            username: "acct-box".into(),
            body: serde_json::json!({"protocol": 3, "name": "box", "max_sessions": 1, "catalog": catalog,
                "host": {"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda"}}),
            account_stamp: None,
        },
        reply,
    });
    assert!(matches!(
        rx.try_recv().unwrap(),
        bunko_server::ocr::sched::RegisterOutcome::Ok(_)
    ));
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(
        got["can_apply"], false,
        "registered, not connected: {got:#}"
    );
    let _p = h.connect_gpu("box", &["fp32", "fp16"]);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false);
    assert!(
        got["cannot_apply"].as_str().unwrap().contains("hardware"),
        "{got:#}"
    );

    // The engine owns detection: a row that names that detector, or a patch budget the
    // engine has none of, is the same recipe (N2); another engine is not. PP-OCR's own
    // road: detect (on a device) and layout.
    let mut row = primary();
    row.engine = "ppocr-manga".into();
    let mut h = harness(vec![row]);
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let got = bench_said(&mut h, &mut p, "g-1", &ppocr_search());
    assert_eq!(got["can_apply"], true, "{got:#}");
    h.s.settings.rows[0].detector = Some("ppocr-manga".into());
    h.s.settings.rows[0].patch_budget += 128;
    assert_eq!(h.s.bench_get("g-1", "box")["can_apply"], true);
    h.s.settings.rows[0].engine = "hayai-nova".into();
    assert_eq!(h.s.bench_get("g-1", "box")["can_apply"], false);

    // A precision-only result measured the machine's pools as they are: nothing of it is
    // a table to apply.
    let (mut h, mut p, row) = balanced_harness();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        spec: Some(row.to_value()),
        precision_only: true,
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("sent");
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    )
    .precision_only();
    let bf16 = said.format("bf16", 5.0);
    said.format("fp32", 2.0);
    said.done(bf16, Some("bf16"), "auto-balanced");
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["can_apply"], false, "{got:#}");

    // This server's result from an earlier release in `.ocr-bench.json`.
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    let mut old = serde_json::Map::new();
    for (k, v) in [
        ("state", serde_json::json!("done")),
        ("key", serde_json::json!("g-1")),
        ("processor", serde_json::json!("local")),
        (
            "best",
            serde_json::json!({"trial": 2, "stage_workers": {"detect": 2}, "queue_capacity": {}, "stage_device": {}, "pages_per_second": 5.0, "window_seconds": 25.0}),
        ),
    ] {
        old.insert(k.into(), v);
    }
    bunko_sched::bench_file::BenchFile::new(&h.storage())
        .save("g-1", old, &["g-1".to_string()])
        .unwrap();
    let _rx = local_up(&mut h, &["fp32"]);
    let got = h.s.bench_get("g-1", "local");
    assert_eq!(got["state"], "done");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert_eq!(got["can_apply"], false);
    // One that says it is complete and applicable, of this very recipe and hardware,
    // but was not checked by these rules: shown only.
    let hardware = serde_json::to_value(
        &h.s.machines
            .values()
            .find(|m| m.local)
            .unwrap()
            .catalog
            .devices,
    )
    .unwrap();
    let mut claimed = serde_json::Map::new();
    for (k, v) in [
        ("state", serde_json::json!("done")),
        ("key", serde_json::json!("g-1")),
        ("processor", serde_json::json!("local")),
        ("outcome", serde_json::json!("complete")),
        ("can_apply", serde_json::json!(true)),
        ("hardware", hardware),
        (
            "spec",
            serde_json::json!({"engine": primary().engine, "patch_budget": primary().patch_budget, "pools": {}}),
        ),
        (
            "best",
            serde_json::json!({"trial": 2, "stage_workers": {"detect": 2}, "queue_capacity": {}, "stage_device": {}, "pages_per_second": 5.0, "window_seconds": 25.0}),
        ),
    ] {
        claimed.insert(k.into(), v);
    }
    bunko_sched::bench_file::BenchFile::new(&h.storage())
        .save("g-1", claimed, &["g-1".to_string()])
        .unwrap();
    let got = h.s.bench_get("g-1", "local");
    assert_eq!(got["can_apply"], false, "{got:#}");
}

/// R1: a result that answers another recipe than the saved row's never touches what is
/// saved for it. Benchmarking an unsaved edit under the saved id, or a save that lands
/// while the benchmark runs, leaves the machine's profile (its pools, its run history)
/// and this server's bench file as they were; the result is shown, never applied.
#[test]
fn a_result_for_an_edited_or_obsolete_recipe_never_overwrites_what_is_saved() {
    use bunko_server::ocr::profiles::Profiles;
    let tuned = || {
        let mut m = serde_json::Map::new();
        m.insert("stage_workers".into(), serde_json::json!({"detect": 3}));
        m.insert("queue_capacity".into(), serde_json::json!({}));
        m.insert("stage_device".into(), serde_json::json!({}));
        m
    };
    let saved_intact = |h: &H, machine: &str, row: &bunko_core::generations::Generation| {
        let r = Profiles::new(&h.storage())
            .row(machine, &row.id, Some(&row.output_affecting()))
            .expect("the saved recipe's entry is still there");
        assert_eq!(r.pools["stage_workers"], serde_json::json!({"detect": 3}));
        assert_eq!(r.runs["volumes"], 1, "{:?}", r.runs);
        assert!(r.bench.is_none(), "{:?}", r.bench);
    };
    let edit = |row: &bunko_core::generations::Generation| {
        let mut b = row.clone();
        b.engine = "paddle-manga".into();
        b
    };

    // An unsaved edit, benchmarked under the saved id.
    let (mut h, mut p, row) = balanced_harness();
    let prof = Profiles::new(&h.storage());
    prof.set_pools(
        "box",
        "g-1",
        &tuned(),
        Some(&row.output_affecting()),
        false,
        false,
    );
    prof.record_run(
        "box",
        "g-1",
        100,
        50.0,
        None,
        Some(&row.output_affecting()),
        false,
        0.0,
    );
    let op = bench_on(&mut h, &mut p, "g-1", Some(edit(&row).to_value()));
    h.say(&p, &op, &balanced_search());
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert_eq!(got["can_apply"], false, "{got:#}");
    assert!(got["superseded"].is_string(), "{got:#}");
    assert_eq!(got["status"], "superseded", "the panel labels it by this");
    saved_intact(&h, "box", &row);
    assert!(kept(&h, "box", &edit(&row)).is_none());
    // Saving the edit afterwards does not make it the saved row's answer.
    h.s.settings.rows[0] = edit(&row);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false, "the edit saved later: {got:#}");

    // The same unsaved edit, saved before its benchmark finishes: still not kept.
    let (mut h, mut p, row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", Some(edit(&row).to_value()));
    let events = balanced_search().events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    h.s.settings.rows[0] = edit(&row);
    h.event(&p, done.clone());
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "done", "{got:#}");
    assert_eq!(got["can_apply"], false, "saved before it finished: {got:#}");
    assert!(got["superseded"].is_string(), "{got:#}");
    assert!(kept(&h, "box", &edit(&row)).is_none());

    // The row saved with another recipe while its benchmark ran.
    let (mut h, mut p, row) = balanced_harness();
    let prof = Profiles::new(&h.storage());
    prof.set_pools(
        "box",
        "g-1",
        &tuned(),
        Some(&row.output_affecting()),
        false,
        false,
    );
    prof.record_run(
        "box",
        "g-1",
        100,
        50.0,
        None,
        Some(&row.output_affecting()),
        false,
        0.0,
    );
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let events = balanced_search().events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    h.s.settings.rows[0] = edit(&row);
    h.event(&p, done.clone());
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "done", "{got:#}");
    assert!(got["superseded"].is_string(), "{got:#}");
    assert_eq!(got["can_apply"], false, "{got:#}");
    saved_intact(&h, "box", &row);
    assert!(kept(&h, "box", &edit(&row)).is_none());
    // The row saved back as it was measured: superseded is for good.
    h.s.settings.rows[0] = row.clone();
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false, "the recipe restored: {got:#}");

    // The machine's hardware changed while it measured (a card appeared): the result
    // describes the machine it was sent to, so it is not kept.
    let (mut h, mut p, row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let events = balanced_search().events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "cuda", "arch": "sm_89"},
                    {"id": "gpu:1", "label": "GPU 1", "formats": ["fp32"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(ENGINES),
    }))
    .unwrap();
    h.event(&p, Event::Catalog { catalog });
    h.event(&p, done.clone());
    let got = h.s.bench_get("g-1", "box");
    assert!(got["superseded"].is_string(), "{got:#}");
    assert!(kept(&h, "box", &row).is_none());
    // The card gone again: the machine is what it measured, and still nothing applies.
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(ENGINES),
    }))
    .unwrap();
    h.event(&p, Event::Catalog { catalog });
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false, "the hardware restored: {got:#}");

    // An automatic benchmark superseded the same way settles as neither kept nor
    // failed: its ask is cleared, so the machine as it is now is judged afresh, with
    // no backoff.
    let mut row = primary();
    row.precision = "auto-balanced".into();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32", "fp16", "bf16"]);
    h.at(0.0);
    let ask = ("box".to_string(), row.id.clone());
    assert!(h.s.autobench.asked.contains(&ask), "the claim asked for it");
    let op = bench_op(&p.drain()).expect("the bench op was sent");
    let events = balanced_search().events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    h.s.settings.rows[0] = edit(&row);
    h.event(&p, done.clone());
    let old = &h.s.bench.recent[&("g-1".to_string(), "box".to_string())];
    assert!(old["superseded"].is_string(), "{old:#?}");
    assert!(h.s.autobench.failed.is_empty(), "nothing failed");
    // Asked again at once, for the recipe the row has now.
    let again = bench_op(&p.drain()).expect("benchmarked again, with no backoff");
    assert_ne!(again.bid, op.bid);
    assert_eq!(again.spec.engine, "paddle-manga");
    assert!(h.s.autobench.asked.contains(&ask));
    assert!(kept(&h, "box", &row).is_none() && kept(&h, "box", &edit(&row)).is_none());

    // This server: an unsaved edit leaves its bench file alone.
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut ops = local_up(&mut h, &["fp32", "bf16"]);
    h.at(0.0);
    drain_rx(&mut ops);
    let mut b = primary();
    b.engine = "paddle-manga".into();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        spec: Some(b.to_value()),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(0.0);
    let op = bench_op(&drain_rx(&mut ops)).expect("sent");
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    said.format("bf16", 5.0);
    said.format("fp32", 2.0);
    let best = said.trial(
        "widen detect to 2",
        Some("bf16"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        6.0,
    );
    said.done(best, Some("bf16"), "auto-accuracy");
    h.say_local(&op, &said);
    let got = h.s.bench_get("g-1", "local");
    assert_eq!(got["state"], "done", "{got:#}");
    assert!(got["superseded"].is_string(), "{got:#}");
    let file = bunko_sched::bench_file::BenchFile::new(&h.storage()).load();
    assert!(file.get("g-1").is_none(), "{file:?}");

    // An automatic search asked again (older evidence) answers unverified after the
    // row was saved with another recipe and a table was saved for the new one: the
    // reply records nothing, and the new table stays.
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let prof = Profiles::new(&h.storage());
    prof.set_bench(
        "box",
        "g-1",
        serde_json::json!({"pages_per_second": 1.0, "precision": "fp32"})
            .as_object()
            .unwrap(),
        Some(&row.output_affecting()),
    );
    prof.set_pools(
        "box",
        "g-1",
        &tuned(),
        Some(&row.output_affecting()),
        false,
        true,
    );
    let mut p = h.connect_gpu("box", &["fp32"]);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("searched again");
    assert_eq!(h.s.bench_get("g-1", "box")["search_reason"], "evidence");
    let mut said = Said::new(
        serde_json::json!({"engine": "gpu:0"}),
        serde_json::json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let best = said.trial(
        "widen detect to 2",
        Some("fp32"),
        serde_json::json!({"detect": 2}),
        serde_json::json!({}),
        6.0,
    );
    said.done(best, Some("fp32"), "auto-accuracy");
    said.done.remove("evidence");
    let events = said.events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    let edited = edit(&row);
    h.s.settings.rows[0] = edited.clone();
    prof.set_pools(
        "box",
        "g-1",
        &tuned(),
        Some(&edited.output_affecting()),
        false,
        false,
    );
    h.event(&p, done.clone());
    assert_eq!(h.s.bench_get("g-1", "box")["outcome"], "unverified");
    let now = prof
        .row("box", "g-1", Some(&edited.output_affecting()))
        .expect("the new recipe's entry is still there");
    assert_eq!(now.pools["stage_workers"], serde_json::json!({"detect": 3}));
    assert!(!now.autobench, "still the owner's table");
    assert!(now.evidence_asked.is_none(), "{:?}", now.evidence_asked);

    // The same unverified answer after the machine's hardware changed (same recipe,
    // still marked): obsolete, so nothing is recorded either.
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let prof = Profiles::new(&h.storage());
    prof.set_bench(
        "box",
        "g-1",
        serde_json::json!({"pages_per_second": 1.0, "precision": "fp32"})
            .as_object()
            .unwrap(),
        Some(&row.output_affecting()),
    );
    prof.set_pools(
        "box",
        "g-1",
        &tuned(),
        Some(&row.output_affecting()),
        false,
        true,
    );
    let mut p = h.connect_gpu("box", &["fp32"]);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("searched again");
    let events = said.events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32"], "provider": "cuda", "arch": "sm_89"},
                    {"id": "gpu:1", "label": "GPU 1", "formats": ["fp32"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(ENGINES),
    }))
    .unwrap();
    h.event(&p, Event::Catalog { catalog });
    h.event(&p, done.clone());
    let now = prof
        .row("box", "g-1", Some(&row.output_affecting()))
        .expect("the entry");
    assert!(now.autobench);
    assert!(now.evidence_asked.is_none(), "{:?}", now.evidence_asked);
}

/// R1: a result is tied to the machine it measured, host included. The same name back
/// with the same devices but another processor is another machine: its result is not
/// applied there. Another release on the same machine is the same machine.
#[test]
fn a_result_is_applied_only_on_the_machine_it_measured() {
    let (mut h, mut p, _row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    h.say(&p, &op, &balanced_search());
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], true, "{got:#}");
    assert_eq!(got["status"], "verified");
    let catalog = serde_json::json!({
        "engines": ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16", "bf16"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": current_revisions(ENGINES),
    });
    let back = |h: &mut H, pid: &str, cpu: &str, build: &str| {
        h.s.handle(Msg::Drop {
            pid: pid.to_string(),
            reason: "the socket closed".into(),
        });
        h.connect_host(
            "box",
            1,
            catalog.clone(),
            serde_json::json!({"cpu": cpu, "gpu": "Test GPU", "backend": "cuda", "runner_build": build}),
        )
    };
    let p = back(&mut h, &p.pid, "Test CPU (8 cores)", "another build");
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], true, "another release: {got:#}");
    let _p = back(&mut h, &p.pid, "Another CPU (8 cores)", "another build");
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["can_apply"], false, "another processor: {got:#}");
    assert!(
        got["cannot_apply"]
            .as_str()
            .is_some_and(|w| w.contains("hardware")),
        "{got:#}"
    );
}

/// The server's own consistency rule: a result that echoes another benchmark id, mode
/// or spec than the request the server sent that machine is not stored and not offered
/// for Apply. One truthful cause: a late completion of an earlier request, sent before
/// the row was edited. One case per echoed field.
#[test]
fn a_result_that_answers_another_request_is_never_kept() {
    // The row as it was before an edit to another engine.
    let other_spec = |sent: &serde_json::Value| {
        let mut v = sent.clone();
        v["engine"] = serde_json::json!("paddle-manga");
        v
    };
    type Echo = fn(&serde_json::Value) -> serde_json::Value;
    let cases: [(&str, &str, Echo); 3] = [
        ("benchmark id", "bid", |_| {
            serde_json::json!("bench-000000000000")
        }),
        ("mode", "precision_only", |_| serde_json::json!(true)),
        ("spec", "spec", |_| serde_json::Value::Null),
    ];
    for (case, field, echoed) in cases {
        let (mut h, mut p, row) = balanced_harness();
        let op = bench_on(&mut h, &mut p, "g-1", None);
        let mut events = balanced_search().events(&op);
        if let Some(Event::BenchDone { detail, .. }) = events.last_mut() {
            let sent = detail["request"][field].clone();
            detail["request"][field] = if field == "spec" {
                other_spec(&sent)
            } else {
                echoed(&sent)
            };
            assert_ne!(detail["request"][field], sent, "{case}");
        }
        for e in events {
            h.event(&p, e);
        }
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["state"], "done", "{case}: {got:#}");
        assert_eq!(got["outcome"], "unverified", "{case}: {got:#}");
        assert_eq!(got["can_apply"], false, "{case}");
        assert_eq!(
            got["best"]["stage_workers"],
            serde_json::json!({}),
            "{case}"
        );
        assert!(kept(&h, "box", &row).is_none(), "{case}: kept");
    }

    // V1: an echo that matches, from a processor whose evidence is a version this
    // library does not know (a newer one): shown, never kept.
    let (mut h, mut p, row) = balanced_harness();
    let mut said = balanced_search();
    said.done.insert(
        "evidence".into(),
        serde_json::json!(bunko_proto::BENCH_EVIDENCE + 1),
    );
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert_eq!(got["can_apply"], false);
    assert!(kept(&h, "box", &row).is_none(), "an unknown version: kept");

    // V2: the same from an older processor (evidence 1: its search may time a GPU before
    // it is warm): shown, never kept, and the reason says to update it.
    let (mut h, mut p, row) = balanced_harness();
    let mut said = balanced_search();
    said.done.insert(
        "evidence".into(),
        serde_json::json!(bunko_proto::BENCH_EVIDENCE - 1),
    );
    let got = bench_said(&mut h, &mut p, "g-1", &said);
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert_eq!(got["can_apply"], false);
    assert!(
        got["reason"]
            .as_str()
            .is_some_and(|r| r.contains("update the processor")),
        "{got:#}"
    );
    assert!(kept(&h, "box", &row).is_none(), "an older version: kept");
}

/// R4: one attempt's words never count for another. A processor that said `fatal` has
/// failed, whatever it says next; a run sent again after its processor dropped off is a
/// new attempt, so the old attempt's late result reaches nothing, and the new one
/// counts only once it says `bench_ready` itself.
#[test]
fn a_failed_or_restarted_attempt_is_never_the_result() {
    // Fatal, then a result, then the exit.
    let (mut h, mut p, row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let events = balanced_search().events(&op);
    let (done, rest) = events.split_last().unwrap();
    for e in rest {
        h.event(&p, e.clone());
    }
    h.event(
        &p,
        Event::Fatal {
            sid: op.bid.clone(),
            error: "the card fell off the bus".into(),
        },
    );
    h.event(&p, done.clone());
    h.event(&p, exit(&op.bid, Some(1)));
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "failed", "{got:#}");
    assert!(kept(&h, "box", &row).is_none());

    // An automatic run parked when its processor dropped off, sent again on its return.
    let mut row = primary();
    row.precision = "auto-balanced".into();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 6);
    h.at(0.0);
    let mut p = h.connect_gpu("box", &["fp32", "fp16", "bf16"]);
    let first = bench_op(&p.drain()).expect("an autobench");
    let old = balanced_search().events(&first);
    h.event(&p, old[0].clone());
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    p = h.connect_gpu("box", &["fp32", "fp16", "bf16"]);
    let again = bench_op(&p.drain()).expect("sent again");
    assert_ne!(again.bid, first.bid, "a new attempt has its own id");
    // The first attempt's result, late.
    for e in &old[1..] {
        h.event(&p, e.clone());
    }
    assert_eq!(h.s.bench_get("g-1", "box")["state"], "running");
    assert!(kept(&h, "box", &row).is_none());
    // The new attempt's trials and result with no `bench_ready` of its own.
    let new = balanced_search().events(&again);
    for e in &new[1..] {
        h.event(&p, e.clone());
    }
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert!(kept(&h, "box", &row).is_none());
}

/// R5: an automatic benchmark that failed or was not kept is asked for again after a
/// backoff that doubles (bounded), not never: the machine runs its volumes meanwhile,
/// and the run statistics they leave in its profile do not stand in for a benchmark. A
/// processor back as another machine (an upgrade, another card) is asked at once.
#[test]
fn a_failed_automatic_benchmark_is_asked_again_after_a_backoff() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.add("A/V2.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    // An answer that cannot be verified (it names no request): a failure. (An older
    // processor's is not: older evidence is asked nothing more.)
    let older = |h: &mut H, p: &Proc, bid: &str| {
        h.event(
            p,
            Event::BenchDone {
                bid: bid.into(),
                detail: detail(serde_json::json!({
                    "evidence": bunko_proto::BENCH_EVIDENCE,
                    "baseline": {"pages_per_second": 4.0},
                    "best": {"trial": 1, "stage_workers": {}, "queue_capacity": {}, "stage_device": {}, "pages_per_second": 4.0},
                })),
            },
        );
    };
    let op = bench_op(&p.drain()).expect("autobench sent");
    older(&mut h, &p, &op.bid);
    assert_eq!(h.s.bench_get("g-1", "box")["outcome"], "unverified");
    // The row runs untuned meanwhile, and its run is recorded.
    bunko_server::ocr::profiles::Profiles::new(&h.storage()).record_run(
        "box",
        "g-1",
        2,
        4.0,
        None,
        Some(&primary().output_affecting()),
        false,
        0.0,
    );
    let first = bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS;
    let owed = |h: &H, pid: &str| h.s.autobench_kind(pid, &primary());
    // The processor stays connected throughout (it says something every 30 s).
    let mut now = 0.0;
    let mut until = |h: &mut H, p: &Proc, t: f64| {
        while now < t {
            now = (now + 30.0).min(t);
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
            h.at(now);
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
        }
    };
    for t in [1.0, 31.0, first - 1.0] {
        until(&mut h, &p, t);
        assert_eq!(owed(&h, &p.pid), None, "owed again at {t}s");
    }
    until(&mut h, &p, first + 1.0);
    assert_eq!(owed(&h, &p.pid), Some("full"), "owed after the backoff");
    // Asked again (here by hand, as a claim would), and failing again: twice as long.
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        autobench: true,
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    until(&mut h, &p, first + 2.0);
    let op = bench_op(&p.drain()).expect("sent");
    older(&mut h, &p, &op.bid);
    for t in [first + 3.0, 3.0 * first] {
        until(&mut h, &p, t);
        assert_eq!(owed(&h, &p.pid), None, "owed again at {t}s");
    }
    until(&mut h, &p, 3.0 * first + 3.0);
    assert_eq!(
        owed(&h, &p.pid),
        Some("full"),
        "owed after the longer backoff"
    );
    let retry = h.s.autobench.failed.values().next().copied().unwrap();
    assert_eq!(retry.failures, 2);
    // Back unchanged: still the same backoff.
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let p = h.connect("box", 1);
    assert_eq!(h.s.autobench.failed.values().next().copied(), Some(retry));
    // Back as another machine (a card): owed at once.
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let p = h.connect_gpu("box", &["fp32"]);
    assert!(h.s.autobench.failed.is_empty());
    assert_eq!(owed(&h, &p.pid), Some("full"));
}

/// R5: a machine whose automatic retry came due while two volumes were out (the
/// session asks for more after one finishes), its first volume finished: the retry
/// waits for the second, which still reads (`claims`, `sid`, `v`); new work is held.
struct Waiting {
    h: H,
    p: Proc,
    sid: String,
    v: Vec<(String, String, String)>,
    /// The volume reading now, which reports a page while the clock runs.
    reading: Option<String>,
    now: f64,
}

impl Waiting {
    /// This server's OCR (`local`) or a connected processor.
    fn new(local: bool) -> Waiting {
        Waiting::with(local, &["fp32"], &primary().precision, None)
    }

    /// This server's OCR with a GPU in `formats` (or a connected processor; with a GPU
    /// in `formats` when the row's engine is pinned to `pin`), the row in precision
    /// mode `mode`.
    fn with(local: bool, formats: &[&str], mode: &str, pin: Option<&str>) -> Waiting {
        let mut row = primary();
        row.precision = mode.into();
        if let Some(device) = pin {
            row.pools
                .stage_device
                .insert("engine".into(), device.into());
        }
        let mut h = harness(vec![row]);
        h.s.settings.autobench = true;
        for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"] {
            h.add(rel, 2);
        }
        h.at(0.0);
        let (mut p, machine) = if local {
            h.s.settings.local_processing = true;
            let ops = local_up(&mut h, formats);
            let p = Proc {
                pid: "local".into(),
                name: "local".into(),
                ops,
            };
            (p, "local")
        } else if pin.is_some() {
            (h.connect_gpu("box", formats), "box")
        } else {
            (h.connect("box", 1), "box")
        };
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("the first automatic benchmark");
        // An answer that cannot be verified (it names no request): display-only, a
        // failure, and the row runs untuned until the retry. (Not an older processor's:
        // older evidence is no failure, it is asked nothing more.)
        h.event(
            &p,
            Event::BenchDone {
                bid: op.bid.clone(),
                detail: detail(serde_json::json!({
                    "evidence": bunko_proto::BENCH_EVIDENCE,
                    "baseline": {"pages_per_second": 4.0},
                    "best": {"trial": 1, "stage_workers": {}, "queue_capacity": {}, "stage_device": {}, "pages_per_second": 4.0},
                })),
            },
        );
        assert_eq!(h.s.bench_get("g-1", machine)["outcome"], "unverified");
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        assert_eq!(v.len(), 2, "two volumes out: {ops:?}");
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &v[0].1, 2));
        let first = v[0].1.clone();
        let mut w = Waiting {
            h,
            p,
            sid,
            v,
            reading: Some(first),
            now: 0.0,
        };
        w.until(bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS + 1.0);
        let waited = w.p.drain();
        assert!(waited.is_empty(), "{waited:?}");
        // The first volume finishes after the wait: the retry is due.
        let (sid, first) = (w.sid.clone(), w.v[0].1.clone());
        w.h.done(&w.p, &sid, &first, "V1.mokuro", 2, 1.0);
        let ops = w.p.drain();
        assert_eq!(cancels(&ops), 0, "nothing running was cancelled: {ops:?}");
        assert_eq!(
            benches(&ops),
            0,
            "it waits for the volume still out: {ops:?}"
        );
        assert!(
            volumes(&ops).is_empty(),
            "no new work starts meanwhile: {ops:?}"
        );
        assert_eq!(w.h.s.claims.len(), 1);
        assert!(w.h.s.autobench_asked(machine, "g-1"));
        assert_eq!(w.h.s.holds.get(machine), Some(&1));
        let second = w.v[1].1.clone();
        w.h.event(&w.p, started(&sid, &second, 2));
        w.reading = Some(second);
        assert_eq!(w.failures(), 1, "the older processor's answer");
        w
    }

    /// The row's automatic benchmark failures in a row on this machine.
    fn failures(&self) -> u32 {
        self.h.s.autobench.failed.values().map(|r| r.failures).sum()
    }

    /// The processor stays connected, the volume its session reads reporting (both say
    /// something every 30 s): a long volume, not a wedged one. With none reading, the
    /// machine's heartbeats alone.
    fn until(&mut self, t: f64) {
        while self.now < t {
            self.now = (self.now + 30.0).min(t);
            self.h.s.handle(Msg::Seen {
                pid: self.p.pid.clone(),
            });
            if let Some(id) = self.reading.clone() {
                self.h.event(
                    &self.p,
                    Event::Page {
                        sid: self.sid.clone(),
                        id,
                        done: 1,
                        total: 2,
                    },
                );
            }
            self.h.at(self.now);
            self.h.s.handle(Msg::Seen {
                pid: self.p.pid.clone(),
            });
        }
    }

    /// The second volume finishes.
    fn second_done(&mut self) {
        let (sid, second) = (self.sid.clone(), self.v[1].1.clone());
        self.h.done(&self.p, &sid, &second, "V2.mokuro", 2, 1.0);
        self.reading = None;
    }
}

fn cancels(ops: &[Op]) -> usize {
    ops.iter()
        .filter(|o| matches!(o, Op::Cancel { .. }))
        .count()
}

fn benches(ops: &[Op]) -> usize {
    ops.iter().filter(|o| matches!(o, Op::Bench(_))).count()
}

/// R5: an automatic benchmark never cancels work in progress. A retry that comes due
/// while volumes are out stops new work from starting, lets the claims still out
/// finish, then runs, once.
#[test]
fn an_automatic_benchmark_never_cancels_the_work_in_progress() {
    let mut w = Waiting::new(false);
    // The other volume finishes: the retry runs, once.
    w.second_done();
    let ops = w.p.drain();
    assert_eq!(cancels(&ops), 0, "{ops:?}");
    assert_eq!(benches(&ops), 1, "{ops:?}");
    assert!(volumes(&ops).is_empty(), "{ops:?}");
    w.until(bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS + 61.0);
    assert_eq!(benches(&w.p.drain()), 0, "once");
    assert!(w.h.library().join("A/V1.mokuro").is_file());
    assert!(w.h.library().join("A/V2.mokuro").is_file());
    assert!(w.h.s.failures.is_empty(), "{:?}", w.h.s.failures);
}

/// R5a: a benchmark asked for by hand, queued behind the waiting retry, starts when
/// the retry is cancelled: it cancels the volume still out first (its line already
/// held the machine), holds it once, and the hold ends with it. Its record of what it
/// cancelled survives an update's drain that held it back after its sample was
/// packed: it starts again then, with nothing left to cancel.
#[test]
fn a_manual_benchmark_behind_a_waiting_retry_cancels_the_work_when_it_starts() {
    for through_drain in [false, true] {
        let mut w = Waiting::new(false);
        let req = bunko_server::ocr::sched::BenchRequest {
            key: "draft-b".into(),
            processor: "box".into(),
            spec: Some(primary().to_value()),
            ..Default::default()
        };
        w.h.run(move |s| {
            s.bench_enqueue(req).expect("queued behind the retry");
        });
        let ops = w.p.drain();
        assert_eq!((cancels(&ops), benches(&ops)), (0, 0), "{ops:?}");
        let helpers = through_drain.then(|| {
            // Packed on a helper thread: the drain begins before its answer.
            let (tx, rx) = std::sync::mpsc::channel();
            w.h.s.deps.exec = bunko_server::ocr::sched::Exec::Threads(tx);
            rx
        });
        w.h.run(|s| {
            s.bench_cancel("g-1", "box")
                .expect("the retry is cancelled");
        });
        let mut ops = w.p.drain();
        if let Some(rx) = helpers {
            let packed = loop {
                let msg = rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the sample is packed");
                if matches!(msg, Msg::BenchSample { .. }) {
                    break msg;
                }
                w.h.s.handle(msg);
            };
            w.h.s.deps.exec = bunko_server::ocr::sched::Exec::Inline;
            w.h.run(|s| s.set_update_drain(true));
            w.h.s.handle(packed);
            ops.extend(w.p.drain());
            assert_eq!(benches(&ops), 0, "held by the drain: {ops:?}");
            w.h.run(|s| s.set_update_drain(false));
            ops.extend(w.p.drain());
        }
        let cancel = ops.iter().position(|o| matches!(o, Op::Cancel { .. }));
        let bench = ops.iter().position(|o| matches!(o, Op::Bench(_)));
        assert!(
            cancel.is_some() && bench.is_some() && cancel < bench,
            "the volume still out is cancelled before the benchmark starts ({through_drain}): {ops:?}"
        );
        assert_eq!(cancels(&ops), 1, "{ops:?}");
        let b = bench_op(&ops).unwrap();
        let got = w.h.s.bench_get("draft-b", "box");
        assert_eq!(
            got["preempted"],
            serde_json::json!([{"generation": "hayai-nova", "volume": "V2"}]),
            "the volume it cancelled, once ({through_drain}): {got:#}"
        );
        assert_eq!(w.h.s.holds.get("box"), Some(&1), "held once");
        w.h.event(
            &w.p,
            Event::Fatal {
                sid: b.bid.clone(),
                error: "stopped".into(),
            },
        );
        w.h.event(&w.p, exit(&b.bid, Some(1)));
        assert_eq!(w.h.s.bench_get("draft-b", "box")["state"], "failed");
        assert_eq!(w.h.s.holds.get("box"), None, "the hold ended with the line");
    }
}

/// A manual benchmark on this server while its OCR still fetches a volume from a cloud
/// library: that claim has no card and is in no session's order, so it outlives the
/// session the benchmark closes. Held back by an update's drain after its sample was
/// packed, the benchmark starts again with the claim still there: the volume is in its
/// record of what it cancelled once, and the fetch that ends afterwards gives it back.
#[test]
fn a_local_claim_still_fetching_is_recorded_once_across_an_update_drain() {
    let mut h = harness(vec![primary()]);
    h.s.settings.local_processing = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V3.cbz"] {
        h.add(rel, 2);
    }
    let cbz = h.add("C/V4.cbz", 2);
    h.at(0.0);
    let mut local = local_up(&mut h, &["fp32"]);
    h.at(0.0);
    drain_rx(&mut local);
    // This server's OCR fetching C/V4 for a session (a cloud library's `spooling` step).
    let job = Job::new("C/V4.cbz", "g-1");
    assert!(!h.s.claims.contains_key(&job), "{:?}", h.s.claims.keys());
    h.s.claims.insert(
        job.clone(),
        bunko_server::ocr::sched::Claimed {
            lane: 1,
            pid: "local".into(),
            machine: "local".into(),
            sid: Some("fetching".into()),
            claim: None,
            stamp: None,
            settling: false,
            row: primary(),
            spool: None,
        },
    );
    let (tx, rx) = std::sync::mpsc::channel();
    h.s.deps.exec = bunko_server::ocr::sched::Exec::Threads(tx);
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "draft-b".into(),
        processor: "local".into(),
        spec: Some(primary().to_value()),
        ..Default::default()
    };
    h.run(move |s| {
        s.bench_enqueue(req).expect("a benchmark asked for by hand");
    });
    let packed = loop {
        let msg = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the sample is packed");
        if matches!(msg, Msg::BenchSample { .. }) {
            break msg;
        }
        h.s.handle(msg);
    };
    h.s.deps.exec = bunko_server::ocr::sched::Exec::Inline;
    h.run(|s| s.set_update_drain(true));
    h.s.handle(packed);
    let mut ops = drain_rx(&mut local);
    assert_eq!(benches(&ops), 0, "held by the drain: {ops:?}");
    h.run(|s| s.set_update_drain(false));
    ops.extend(drain_rx(&mut local));
    assert_eq!(benches(&ops), 1, "started when the drain ended: {ops:?}");
    assert!(h.s.claims.contains_key(&job), "still fetching");
    let once = serde_json::json!([
        {"generation": "hayai-nova", "volume": "V1"},
        {"generation": "hayai-nova", "volume": "V3"},
        {"generation": "hayai-nova", "volume": "V4"},
    ]);
    let got = h.s.bench_get("draft-b", "local");
    assert_eq!(
        got["preempted"], once,
        "each volume once, V4 the fetching one: {got:#}"
    );
    // The fetch ends: its session is gone, so the claim goes back.
    let hold = bunko_server::ocr::sched::SpoolHold(Arc::new(bunko_store::LocalPath::InPlace(cbz)));
    let late = job.clone();
    h.run(move |s| s.spooled("fetching", &late, Ok(hold)));
    assert!(
        !h.s.claims.contains_key(&job),
        "given back when the fetch ends"
    );
    assert_eq!(h.s.bench_get("draft-b", "local")["preempted"], once);
}

/// R5b: a connected processor's retry of a row pinned to its card waits for its last
/// volume; meanwhile the card leaves the machine's catalog. A fresh request would be
/// refused there: the retry is retired with no failure, and nothing is sent.
#[test]
fn a_waiting_retry_whose_device_left_is_retired_when_its_wait_ends() {
    let mut w = Waiting::with(false, &["fp32"], &primary().precision, Some("gpu:0"));
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": current_revisions(ENGINES),
    }))
    .unwrap();
    w.h.event(&w.p, Event::Catalog { catalog });
    w.second_done();
    let ops = w.p.drain();
    assert_eq!(benches(&ops), 0, "nothing is sent: {ops:?}");
    let recent = &w.h.s.bench.recent[&("g-1".to_string(), "box".to_string())];
    assert!(
        recent["superseded"]
            .as_str()
            .is_some_and(|s| s.contains("cannot run it now")),
        "{recent:#?}"
    );
    assert!(w.h.s.failures.is_empty(), "{:?}", w.h.s.failures);
    assert_eq!(w.failures(), 1, "no new failure, no longer backoff");
    assert_eq!(w.h.s.holds.get("box"), None, "the hold ended");
}

/// R5b: the retry is decided again when its wait ends. This server's row gets a
/// worker width saved while the retry waits: hand-set pools are not tuned, so a fresh
/// decision measures nothing (one format), or only the precision (two formats, a
/// speed mode). The full retry is retired with no failure and the hold ends: the work
/// goes on, or the next claim asks for what is owed now.
#[test]
fn a_waiting_retry_that_is_no_longer_owed_is_retired_when_its_wait_ends() {
    for (formats, mode, why, next) in [
        (&["fp32"][..], primary().precision, "nothing is owed", false),
        (
            &["fp32", "bf16"][..],
            "auto-speed".to_string(),
            "a precision benchmark",
            true,
        ),
    ] {
        let mut w = Waiting::with(true, formats, &mode, None);
        w.h.s.settings.rows[0]
            .pools
            .stage_workers
            .insert("engine".into(), 2);
        w.second_done();
        let ops = w.p.drain();
        assert_eq!(
            benches(&ops),
            0,
            "nothing obsolete is sent ({mode}): {ops:?}"
        );
        let got = w.h.s.bench_get("g-1", "local");
        assert!(
            got["superseded"].as_str().is_some_and(|s| s.contains(why)),
            "{mode}: {got:#}"
        );
        assert!(w.h.s.failures.is_empty(), "{:?}", w.h.s.failures);
        assert_eq!(w.failures(), 1, "no new failure, no longer backoff");
        assert_eq!(w.h.s.holds.get("local"), None, "the hold ended");
        // The session of the old pools closes; the work goes on at the saved width.
        assert!(
            ops.iter()
                .any(|o| matches!(o, Op::CloseSession { sid } if *sid == w.sid)),
            "{ops:?}"
        );
        let sid = w.sid.clone();
        w.h.event(&w.p, exit(&sid, Some(0)));
        let now = w.now + 1.0;
        w.h.at(now);
        let ops = w.p.drain();
        if next {
            // What is owed now, at the width saved: the precision alone.
            let op = bench_op(&ops).expect("the next claim asks for it");
            assert!(op.precision_only, "{op:?}");
            assert_eq!(op.spec.pools.stage_workers.get("engine"), Some(&2));
            assert!(w.h.s.autobench_asked("local", "g-1"));
        } else {
            assert_eq!(benches(&ops), 0, "{ops:?}");
            assert!(
                !volumes(&ops).is_empty(),
                "the work goes on ({mode}): {ops:?}"
            );
            assert!(!w.h.s.autobench_asked("local", "g-1"));
        }
        let stored =
            w.h.s
                .profiles
                .row(bunko_server::ocr::profiles::LOCAL_PROFILE, "g-1", None);
        assert!(
            stored.is_none_or(|p| p.bench.is_none() && p.pools.is_empty()),
            "nothing stored over the saved width"
        );
    }
}

/// R5b: a connected processor's retry is the whole search of the row as saved when it
/// was asked for. A width saved on the row while it waits makes a fresh decision
/// another spec: it is retired with no failure, and nothing of the old spec is sent.
#[test]
fn a_waiting_retry_of_settings_that_changed_is_retired_when_its_wait_ends() {
    let mut w = Waiting::new(false);
    w.h.s.settings.rows[0]
        .pools
        .stage_workers
        .insert("engine".into(), 2);
    w.second_done();
    let ops = w.p.drain();
    assert!(
        ops.iter().all(|o| match o {
            Op::Bench(b) => b.spec.pools.stage_workers.get("engine") == Some(&2),
            _ => true,
        }),
        "nothing of the old spec is sent: {ops:?}"
    );
    let got = w.h.s.bench_get("g-1", "box");
    let recent = &w.h.s.bench.recent[&("g-1".to_string(), "box".to_string())];
    assert!(
        recent["superseded"]
            .as_str()
            .is_some_and(|s| s.contains("settings")),
        "{recent:#?} {got:#}"
    );
    assert!(w.h.s.failures.is_empty(), "{:?}", w.h.s.failures);
    assert_eq!(w.failures(), 1, "no new failure, no longer backoff");
}

/// R5b: the processor pauses while its last volume drains, before the retry is
/// packed, or while it is packed: the retry waits for it to resume (nothing failed,
/// no backoff), then runs, once.
#[test]
fn a_waiting_retry_waits_for_a_paused_processor_to_resume() {
    let paused = || {
        Event::Availability(bunko_proto::Availability {
            paused: true,
            until: None,
            reason: Some("user".into()),
            install: None,
        })
    };
    let resumed = || Event::Availability(bunko_proto::Availability::default());
    for while_packing in [false, true] {
        let mut w = Waiting::new(false);
        let ops = if while_packing {
            // Packed on a helper thread: the pause comes before its answer.
            let (tx, rx) = std::sync::mpsc::channel();
            w.h.s.deps.exec = bunko_server::ocr::sched::Exec::Threads(tx);
            w.second_done();
            let packed = loop {
                let msg = rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the sample is packed");
                if matches!(msg, Msg::BenchSample { .. }) {
                    break msg;
                }
                w.h.s.handle(msg);
            };
            w.h.s.deps.exec = bunko_server::ocr::sched::Exec::Inline;
            w.h.event(&w.p, paused());
            w.h.s.handle(packed);
            w.p.drain()
        } else {
            w.h.event(&w.p, paused());
            w.second_done();
            w.p.drain()
        };
        assert_eq!(
            benches(&ops),
            0,
            "not while paused ({while_packing}): {ops:?}"
        );
        if !while_packing {
            // It never started: it shows as waiting, its sample not packed.
            let got = w.h.s.bench_get("g-1", "box");
            assert_eq!(got["state"], "queued", "{got:#}");
        }
        assert!(w.h.s.failures.is_empty(), "{:?}", w.h.s.failures);
        assert_eq!(w.failures(), 1, "no new failure, no longer backoff");
        assert!(w.h.s.autobench_asked("box", "g-1"));
        w.h.event(&w.p, resumed());
        let ops = w.p.drain();
        assert_eq!(
            benches(&ops),
            1,
            "it runs once resumed ({while_packing}): {ops:?}"
        );
        assert!(volumes(&ops).is_empty(), "{ops:?}");
        assert_eq!(w.failures(), 1);
    }
}

/// Finding 9: an update's drain holds a benchmark that was not sent yet, so that one
/// must not hold the drain: only a benchmark a machine is running does.
#[test]
fn a_queued_benchmark_never_holds_an_update_drain() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    h.s.set_update_drain(true);
    let mut p = h.connect("box", 1);
    p.drain();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(1.0);
    assert!(bench_op(&p.drain()).is_none(), "held by the drain");
    assert_eq!(h.s.in_flight(), None, "nothing holds the update");
    // Once the drain ends it goes out, and then it is what an update waits for.
    h.s.set_update_drain(false);
    h.at(2.0);
    assert!(bench_op(&p.drain()).is_some());
    assert!(h.s.in_flight().is_some_and(|w| w.contains("benchmark")));
}

/// N3 (#163): a processor that keeps saying it is loading, then measuring, then
/// loading, is still stopped at the benchmark's absolute bound, and the machine's hold
/// is released.
#[test]
fn alternating_phase_reports_never_hold_a_benchmark_past_its_bound() {
    let mut h = harness(vec![primary()]);
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    p.drain();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let bound = bunko_server::ocr::sched::BENCH_BUDGET_SECONDS
        + bunko_server::ocr::sched::BENCH_SLACK_SECONDS;
    let mut t = 0.0;
    let mut loading = true;
    while t + 60.0 < bound {
        t += 60.0;
        h.at(t);
        let phase = if loading { "loading" } else { "measuring" };
        loading = !loading;
        h.event(
            &p,
            Event::BenchProgress {
                bid: op.bid.clone(),
                detail: detail(serde_json::json!({"phase": phase})),
            },
        );
        assert_eq!(h.s.bench_get("g-1", "box")["phase"], phase, "at {t}s");
    }
    assert_eq!(h.s.bench_get("g-1", "box")["state"], "running");
    assert_eq!(h.s.queue_hold(), Some("benchmarking"));
    // Its last word: loading again.
    h.event(
        &p,
        Event::BenchProgress {
            bid: op.bid.clone(),
            detail: detail(serde_json::json!({"phase": "loading"})),
        },
    );
    h.at(bound + 1.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "failed", "{got:#}");
    assert!(h.s.queue_hold().is_none(), "the hold is released");
    assert!(
        p.drain()
            .iter()
            .any(|o| matches!(o, Op::Cancel { bid: Some(b), .. } if *b == op.bid)),
        "the processor is told to stop"
    );
}

/// Finding 8 (#163): a later model open (another format, the CPU placement) can take
/// minutes with nothing measured; it is no stall, and the search finishes.
#[test]
fn a_long_model_open_between_trials_is_no_stall() {
    let (mut h, mut p, row) = balanced_harness();
    let op = bench_on(&mut h, &mut p, "g-1", None);
    let said = balanced_search();
    let events = said.events(&op);
    let (ready, rest) = events.split_first().unwrap();
    h.at(5.0);
    h.event(&p, ready.clone());
    h.event(
        &p,
        Event::BenchProgress {
            bid: op.bid.clone(),
            detail: detail(serde_json::json!({"phase": "loading"})),
        },
    );
    h.at(905.0);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "running");
    assert_eq!(got["phase"], "loading");
    assert_eq!(got["phase_seconds"], 900.0);
    for e in rest {
        h.event(&p, e.clone());
    }
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["outcome"], "complete", "{got:#}");
    assert!(kept(&h, "box", &row).is_some());
}

/// Mixed versions: an older processor's `bench_done` says nothing of its coverage. It is
/// shown as unverified and never kept; the library does not ask for it again at once
/// (the row runs untuned there; [`a_failed_automatic_benchmark_is_asked_again_after_a_backoff`]),
/// and nothing is offered for Apply.
#[test]
fn an_older_processors_result_is_shown_and_never_kept() {
    let mut h = harness(vec![primary()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let op = bench_op(&p.drain()).expect("autobench sent");
    h.event(
        &p,
        Event::BenchDone {
            bid: op.bid.clone(),
            detail: detail(serde_json::json!({
                "baseline": {"pages_per_second": 4.0},
                "best": {"trial": 2, "stage_workers": {"detect": 2}, "queue_capacity": {}, "stage_device": {}, "pages_per_second": 5.0},
                "precision": "fp32", "precision_mode": "auto-accuracy",
            })),
        },
    );
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["state"], "done");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert_eq!(got["can_apply"], false);
    assert_eq!(got["best"]["stage_workers"], serde_json::json!({}));
    let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
    assert!(
        prof.row("box", "g-1", Some(&primary().output_affecting()))
            .is_none()
    );
    let mut opened_any = false;
    for t in [1.0, 31.0, 62.0] {
        h.at(t);
        let ops = p.drain();
        assert!(bench_op(&ops).is_none(), "asked again at {t}s: {ops:?}");
        opened_any |= !opened(&ops).is_empty();
    }
    assert!(opened_any, "the row runs untuned");
}

/// Part B: the quick first estimate. Where a machine would be held for its first
/// automatic benchmark of a row, it is asked for a short estimate, released as soon as
/// it answers, runs the row's volumes with the settings it has, and gets the full
/// search after its first volume (or once it has no work it could take). An estimate is
/// never a result.
mod quick {
    use super::*;
    use serde_json::json;

    /// A processor that runs the quick first estimate (it says so as it registers).
    pub(super) fn connect_quick(h: &mut H, name: &str, sessions: u32) -> Proc {
        let catalog = json!({"engines": ENGINES, "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
            "engine_revisions": current_revisions(ENGINES)});
        let host = json!({"cpu": "Test CPU (8 cores)", "backend": "cpu",
            "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
        h.connect_host(name, sessions, catalog, host)
    }

    /// The processor's answer to a quick estimate: `rate` pages a second over a 5 s
    /// window, or no estimate (`sparse`).
    pub(super) fn answer(h: &mut H, p: &Proc, op: &bunko_proto::BenchOp, rate: Option<f64>) {
        h.event(
            p,
            Event::BenchReady {
                bid: op.bid.clone(),
                detail: detail(
                    json!({"startup_seconds": 1.0, "pages": 32, "tunable": false,
                    "stage_device": {"engine": "cpu"}, "stage_workers": {"engine": 1},
                    "mode": "quick"}),
                ),
            },
        );
        h.event(
            p,
            Event::BenchDone {
                bid: op.bid.clone(),
                detail: said(op, rate),
            },
        );
    }

    pub(super) fn said(
        op: &bunko_proto::BenchOp,
        rate: Option<f64>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let estimate = rate.map(|r| {
            json!({"pages_per_second": r, "window_seconds": 5.0,
                   "pages_measured": (r * 5.0).round() as u64 + 1})
        });
        detail(json!({
            "evidence": bunko_proto::BENCH_EVIDENCE, "mode": "quick", "outcome": "estimate",
            "reason": if rate.is_some() { serde_json::Value::Null } else { json!("sparse") },
            "estimate": estimate, "precision": "fp32", "best": null, "baseline": null,
            "request": {"bid": op.bid, "precision_only": false,
                        "spec": serde_json::to_value(&op.spec).unwrap(), "mode": "quick"},
        }))
    }

    /// A full search's answer that is kept (one trial, complete).
    pub(super) fn full_answer(h: &mut H, p: &Proc, op: &bunko_proto::BenchOp) {
        let mut said = Said::new(
            json!({"engine": "cpu"}),
            json!({"detect": 1, "engine": 1, "post": 1}),
        );
        let best = said.trial("auto", Some("fp32"), json!({}), json!({}), 4.0);
        said.done(best, Some("fp32"), "auto-accuracy");
        h.say(p, op, &said);
    }

    /// Start every volume sent and finish it, one by one: what the processor got meanwhile.
    pub(super) fn finish_all(
        h: &mut H,
        p: &mut Proc,
        sid: &str,
        v: &[(String, String, String)],
    ) -> Vec<Op> {
        let mut ops = Vec::new();
        for (_, claim, path) in v {
            h.event(p, started(sid, claim, 2));
            let name = format!(
                "{}.mokuro",
                std::path::Path::new(path)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
            );
            h.done(p, sid, claim, &name, 2, 1.0);
            ops.extend(p.drain());
        }
        ops
    }

    fn quick_harness(volumes: &[&str]) -> H {
        let mut h = harness(vec![primary()]);
        h.s.settings.autobench = true;
        for rel in volumes {
            h.add(rel, 2);
        }
        h.at(0.0);
        h
    }

    /// The whole first use on one machine: estimate, volumes, full search, tuned.
    #[test]
    fn a_first_use_asks_for_an_estimate_then_runs_volumes_then_the_full_search() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let ops = p.drain();
        let op = bench_op(&ops).expect("an estimate is asked for");
        assert_eq!(op.mode.as_deref(), Some("quick"));
        assert!(!op.precision_only);
        assert!(volumes(&ops).is_empty(), "nothing runs before it: {ops:?}");
        assert_eq!(
            op.spec,
            h.s.row_spec("box", &primary()),
            "the row as it runs there"
        );
        assert_eq!(h.s.holds.get("box"), Some(&1), "held while it measures");
        answer(&mut h, &p, &op, Some(4.0));
        assert_eq!(
            h.s.holds.get("box"),
            None,
            "released as soon as it answered"
        );
        assert!(h.s.autobench.failed.is_empty());
        // The volumes run now, with the settings the machine has.
        h.at(1.0);
        let ops = p.drain();
        assert_eq!(benches(&ops), 0, "{ops:?}");
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        assert!(!v.is_empty(), "the row runs there now: {ops:?}");
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["quick_estimate"]["state"], "estimate", "{got:#}");
        assert_eq!(got["quick_estimate"]["pages_per_minute"], 240.0);
        assert_eq!(got["quick_estimate"]["full_search"], "after_first_volume");
        assert_eq!(got["state"], "idle", "no result to show or apply: {got:#}");
        assert!(
            got.get("best").is_none() && got.get("can_apply").is_none(),
            "{got:#}"
        );
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        assert!(
            prof.row("box", "g-1", Some(&primary().output_affecting()))
                .is_none(),
            "nothing of it is stored"
        );
        // The first volume finishes: the full search is asked for, as an ordinary
        // automatic benchmark that waits for what is out.
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &v[..1]);
        assert!(
            h.s.autobench_asked("box", "g-1"),
            "the full search is owed and asked"
        );
        ops.extend(finish_all(&mut h, &mut p, &sid, &v[1..]));
        h.at(2.0);
        ops.extend(p.drain());
        let full = bench_op(&ops).unwrap_or_else(|| {
            panic!(
                "the full search is sent once the volumes are in: {ops:?} v={v:?} claims={:?} holds={:?} get={:#}",
                h.s.claims.keys().collect::<Vec<_>>(),
                h.s.holds,
                h.s.bench_get("g-1", "box")
            )
        });
        assert_eq!(full.mode, None, "the full search");
        assert!(!full.precision_only);
        assert_eq!(cancels(&ops), 0, "it cancelled nothing: {ops:?}");
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(
            got["quick_estimate"]["full_search"], "running",
            "said beside the full search as it runs: {got:#}"
        );
        assert_eq!(
            h.s.bench_finished("g-1", "box"),
            None,
            "nothing finished yet"
        );
        full_answer(&mut h, &p, &full);
        let stored = prof.row("box", "g-1", Some(&primary().output_affecting()));
        assert!(stored.is_some(), "the full search's result is kept");
        // What a pool save answers with (the admin page's baseline): the run a read
        // shows when nothing runs.
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["state"], "done", "{got:#}");
        assert_eq!(
            h.s.bench_finished("g-1", "box").as_deref(),
            got["started_at"].as_str(),
            "{got:#}"
        );
        assert!(got["started_at"].is_string(), "{got:#}");
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(
            got["quick_estimate"],
            serde_json::Value::Null,
            "replaced: {got:#}"
        );
        assert!(h.s.autobench.quick.is_empty());
    }

    /// The scheduler's log lines (`info!` messages) written while `f` runs on this
    /// thread.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        use std::sync::Mutex;
        use tracing::field::{Field, Visit};
        struct Lines(Arc<Mutex<Vec<String>>>);
        struct Message<'a>(&'a mut String);
        impl Visit for Message<'_> {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    *self.0 = format!("{value:?}");
                }
            }
        }
        impl tracing::Subscriber for Lines {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut line = String::new();
                event.record(&mut Message(&mut line));
                self.0.lock().unwrap().push(line);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let lines = Arc::new(Mutex::new(Vec::new()));
        let out = tracing::subscriber::with_default(Lines(lines.clone()), f);
        let lines = lines.lock().unwrap().clone();
        (out, lines)
    }

    /// The full search after a first estimate is said as what it is, the tuning of a
    /// row that has already run there (or found nothing to do), not as a benchmark
    /// "before it runs there"; a first benchmark with no estimate still says that.
    #[test]
    fn the_full_search_after_an_estimate_is_said_as_tuning() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        let (_, lines) = logged(|| {
            h.event(&p, ready(&sid));
            finish_all(&mut h, &mut p, &sid, &v);
            h.at(2.0);
            p.drain()
        });
        let name = primary().name;
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("Now tuning {name} on box"))
                    && l.ends_with(": the full search that follows its first estimate")),
            "{lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("before it runs there")),
            "{lines:#?}"
        );
        // No estimate first (an older processor): before it runs there, as before.
        let mut h = quick_harness(&["A/V1.cbz"]);
        let (_, lines) = logged(|| {
            let mut p = h.connect("box", 1);
            h.at(0.0);
            p.drain()
        });
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("Benchmarking {name} on box"))
                    && l.ends_with(" before it runs there")),
            "{lines:#?}"
        );
    }

    /// A processor that names no quick mode (an older one) gets today's first
    /// benchmark: the full search, and the row's volumes wait for it.
    #[test]
    fn an_older_processor_gets_the_full_search_first_as_before() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = h.connect("box", 1);
        h.at(0.0);
        let ops = p.drain();
        let op = bench_op(&ops).expect("a benchmark");
        assert_eq!(op.mode, None);
        assert!(volumes(&ops).is_empty());
        assert!(h.s.autobench.quick.is_empty());
    }

    /// No estimate (too few pages in the window) is no failure: no backoff, the
    /// volumes run, and the full search follows after the first one.
    #[test]
    fn no_estimate_is_no_failure_and_the_volumes_run() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, None);
        assert!(
            h.s.autobench.failed.is_empty(),
            "{:?}",
            h.s.autobench.failed
        );
        h.at(1.0);
        let ops = p.drain();
        assert!(!volumes(&ops).is_empty(), "{ops:?}");
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["quick_estimate"]["state"], "none", "{got:#}");
        assert_eq!(
            got["quick_estimate"]["reason"],
            "too few pages came out within the window"
        );
    }

    /// The processor fails while it measures (a model that would not load): no
    /// estimate and no failure; the volumes run, and fail or succeed on their own.
    #[test]
    fn a_failed_estimate_is_no_failure_and_the_volumes_run() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        h.event(
            &p,
            Event::Fatal {
                sid: op.bid.clone(),
                error: "could not load".into(),
            },
        );
        h.event(&p, exit(&op.bid, Some(1)));
        assert!(h.s.autobench.failed.is_empty());
        assert_eq!(h.s.holds.get("box"), None);
        h.at(1.0);
        assert!(!volumes(&p.drain()).is_empty());
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "none"
        );
    }

    /// Ready, then silence: past its limit the estimate is stopped (the processor is
    /// told), with no failure, and the volumes run. Messages that switch its phase do
    /// not extend the limit.
    #[test]
    fn an_estimate_past_its_limit_is_stopped_and_the_volumes_run() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        h.event(
            &p,
            Event::BenchReady {
                bid: op.bid.clone(),
                detail: detail(json!({"pages": 32, "mode": "quick"})),
            },
        );
        let limit = bunko_server::ocr::sched::QUICK_MEASURE_LIMIT_SECONDS;
        for t in [30.0, 60.0, 90.0] {
            for phase in ["loading", "measuring"] {
                h.event(
                    &p,
                    Event::BenchProgress {
                        bid: op.bid.clone(),
                        detail: detail(json!({"phase": phase})),
                    },
                );
            }
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
            h.at(t);
        }
        assert!(p.drain().is_empty(), "still within its limit");
        h.s.handle(Msg::Seen { pid: p.pid.clone() });
        h.at(limit + 31.0);
        let ops = p.drain();
        assert!(
            ops.iter()
                .any(|o| matches!(o, Op::Cancel { bid: Some(b), .. } if *b == op.bid)),
            "{ops:?}"
        );
        assert!(h.s.autobench.failed.is_empty());
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "none"
        );
        assert!(
            !volumes(&ops).is_empty(),
            "the volumes run at once: {ops:?}"
        );
    }

    /// Cancelled by hand while it measures: no estimate, no failure; the volumes run.
    #[test]
    fn an_estimate_cancelled_by_hand_lets_the_volumes_run() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let _op = bench_op(&p.drain()).unwrap();
        h.run(|s| {
            s.bench_cancel("g-1", "box").expect("cancelled");
        });
        assert!(h.s.autobench.failed.is_empty());
        h.at(1.0);
        assert!(!volumes(&p.drain()).is_empty());
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "none"
        );
    }

    /// The machine leaves while it measures: nothing was measured, nothing is parked;
    /// back, it is asked again (one estimate per question).
    #[test]
    fn a_machine_that_leaves_while_measuring_is_asked_again_when_back() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let _ = bench_op(&p.drain()).unwrap();
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "the socket closed".into(),
        });
        assert!(h.s.autobench.quick.is_empty());
        assert!(h.s.bench.parked.is_empty(), "an estimate is not parked");
        assert!(h.s.autobench.failed.is_empty());
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(1.0);
        let op = bench_op(&p.drain()).expect("asked again");
        assert_eq!(op.mode.as_deref(), Some("quick"));
    }

    /// One estimate per question: after it, nothing asks for another while the row and
    /// the machine stay as they were, however many claims look.
    #[test]
    fn one_estimate_per_row_and_machine() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"]);
        let mut p = connect_quick(&mut h, "box", 2);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        for t in 1..20 {
            h.at(f64::from(t));
            assert_eq!(benches(&p.drain()), 0, "no second estimate");
        }
    }

    /// A save that changes the row is another question: a fresh estimate is asked for
    /// it, and the old one is not shown.
    #[test]
    fn a_changed_row_gets_a_fresh_estimate() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        let mut row = primary();
        row.patch_budget = 256;
        let mut s = settings(vec![row]);
        s.autobench = true;
        h.s.handle(Msg::Apply {
            settings: Box::new(s),
            reply: None,
        });
        // The old one is not shown: the fresh one is measuring already.
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            json!({"state": "measuring"})
        );
        h.at(1.0);
        let ops = p.drain();
        let again = bench_op(&ops).expect("a fresh estimate");
        assert_eq!(again.mode.as_deref(), Some("quick"));
        assert_eq!(again.spec.patch_budget, 256);
    }

    /// A benchmark asked for by hand is always the full search.
    #[test]
    fn a_benchmark_by_hand_is_always_the_full_search() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        h.s.settings.autobench = false;
        let mut p = connect_quick(&mut h, "box", 1);
        // Even a request that says `quick`: only the scheduler's own may be one.
        let req = bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            quick: true,
            ..Default::default()
        };
        h.s.bench_enqueue(req).expect("bench queued");
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("the bench op was sent");
        assert_eq!(op.mode, None);
        assert!(h.s.autobench.quick.is_empty());
    }

    /// The full search after an estimate fails: its backoff, with the volumes still
    /// running; after it, the full search again (never a second estimate).
    #[test]
    fn a_full_search_that_fails_after_an_estimate_is_retried_in_full() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        h.at(2.0);
        ops.extend(p.drain());
        let full = bench_op(&ops).expect("the full search");
        assert_eq!(full.mode, None);
        h.event(
            &p,
            Event::Fatal {
                sid: full.bid.clone(),
                error: "gone".into(),
            },
        );
        h.event(&p, exit(&full.bid, Some(1)));
        assert_eq!(
            h.s.autobench.failed.len(),
            1,
            "a full search's failure backs off"
        );
        // Meanwhile the volumes run.
        h.at(3.0);
        let ops = p.drain();
        assert!(!volumes(&ops).is_empty(), "{ops:?}");
        assert_eq!(benches(&ops), 0);
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        let wait = bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS;
        h.at(wait + 10.0);
        ops.extend(p.drain());
        let again = bench_op(&ops).expect("asked again after the backoff");
        assert_eq!(
            again.mode, None,
            "the full search again, no second estimate"
        );
    }

    /// The full search after an estimate fails, and its retry is answered at older
    /// evidence: the processor version waits for an update, and the kept estimate says
    /// so, not the earlier failure's backoff (no retry is asked of that version).
    #[test]
    fn an_update_needed_wins_over_an_earlier_failure_on_the_estimate() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        h.at(2.0);
        ops.extend(p.drain());
        let full = bench_op(&ops).expect("the full search");
        h.event(
            &p,
            Event::Fatal {
                sid: full.bid.clone(),
                error: "gone".into(),
            },
        );
        h.event(&p, exit(&full.bid, Some(1)));
        assert_eq!(h.s.autobench.failed.len(), 1);
        h.at(3.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        h.at(bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS + 10.0);
        ops.extend(p.drain());
        let again = bench_op(&ops).expect("asked again after the backoff");
        let mut said = Said::new(
            json!({"engine": "cpu"}),
            json!({"detect": 1, "engine": 1, "post": 1}),
        );
        let best = said.trial("auto", Some("fp32"), json!({}), json!({}), 4.0);
        said.done(best, Some("fp32"), "auto-accuracy");
        said.done.insert("evidence".into(), json!(1));
        h.say(&p, &again, &said);
        assert!(h.s.evidence_unavailable("box"));
        assert_eq!(
            h.s.autobench.failed.len(),
            1,
            "the failure is still on record"
        );
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["quick_estimate"]["state"], "estimate", "{got:#}");
        assert_eq!(
            got["quick_estimate"]["full_search"], "update_needed",
            "{got:#}"
        );
    }

    /// Nothing an estimate says is kept: no profile entry, no `.ocr-bench.json`, no
    /// rate for the queue's prices or the presets, no pick.
    #[test]
    fn an_estimate_is_never_stored_or_used_as_a_rate() {
        let mut h = harness(vec![primary()]);
        h.s.settings.autobench = true;
        h.s.settings.local_processing = true;
        h.add("A/V1.cbz", 2);
        h.add("A/V2.cbz", 2);
        h.at(0.0);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let catalog: bunko_proto::Catalog = serde_json::from_value(json!({
            "engines": ENGINES, "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
            "engine_revisions": current_revisions(ENGINES)}))
        .unwrap();
        let host = bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            bench_modes: vec!["quick".into()],
            ..Default::default()
        };
        h.s.handle(Msg::LocalUp {
            ops: tx,
            catalog,
            host,
        });
        h.at(0.0);
        let op = bench_op(&drain_rx(&mut rx)).expect("this server's estimate");
        assert_eq!(op.mode.as_deref(), Some("quick"));
        let local = h.s.machines.values().find(|m| m.local).unwrap().pid.clone();
        for e in [
            Event::BenchReady {
                bid: op.bid.clone(),
                detail: detail(json!({"pages": 32, "mode": "quick"})),
            },
            Event::BenchDone {
                bid: op.bid.clone(),
                detail: said(&op, Some(4.0)),
            },
        ] {
            h.s.handle(Msg::Event {
                pid: local.clone(),
                event: e,
            });
        }
        assert_eq!(
            h.s.bench_get("g-1", "local")["quick_estimate"]["state"],
            "estimate"
        );
        assert!(
            !h.storage().join(".ocr-bench.json").exists(),
            "no .ocr-bench.json"
        );
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        assert!(
            prof.row(" local", "g-1", None).is_none(),
            "no profile entry"
        );
        assert!(h.s.machine_bench("g-1", "local").is_none(), "no price");
        let speeds = h.s.admin_speed(None);
        assert!(
            speeds
                .iter()
                .all(|m| m["layers"].as_array().is_none_or(Vec::is_empty)),
            "no rate shown or used for the presets: {speeds:?}"
        );
        assert!(h.s.bench.recent.is_empty(), "nothing shown as a result");
    }

    /// A machine that answers everything at once (estimates at `rate`, full searches
    /// with one trial, volumes started and finished), the clock stepping a second a
    /// round: what it was sent, in order (`quick g-1`, `full g-2`, `volume g-1 V1`).
    pub(super) fn run_machine(
        h: &mut H,
        p: &mut Proc,
        rounds: u32,
        rate: Option<f64>,
    ) -> Vec<String> {
        run_machine_from(h, p, Vec::new(), rounds, rate).0
    }

    /// [`run_machine`], with `first` (ops it was sent already) served first; also every
    /// benchmark op it was sent.
    pub(super) fn run_machine_from(
        h: &mut H,
        p: &mut Proc,
        first: Vec<Op>,
        rounds: u32,
        rate: Option<f64>,
    ) -> (Vec<String>, Vec<bunko_proto::BenchOp>) {
        let mut sent = Vec::new();
        let mut first = Some(first);
        let mut log = Vec::new();
        let mut rows: std::collections::HashMap<String, String> = Default::default();
        let mut t = 0.0;
        for _ in 0..rounds {
            h.at(t);
            t += 1.0;
            let mut pending: std::collections::VecDeque<Op> =
                first.take().unwrap_or_default().into();
            pending.extend(p.drain());
            // A round serves what was sent, and what that caused, up to a bound (an op
            // that keeps coming back at once would otherwise never end it).
            let mut served = 0;
            while let Some(op) = pending.pop_front() {
                served += 1;
                assert!(served < 1000, "ops without end in one round: {log:#?}");
                match op {
                    Op::Bench(b) => {
                        sent.push(b.clone());
                        if b.mode.is_some() {
                            log.push(format!("quick {}", b.spec.id));
                            answer(h, p, &b, rate);
                        } else {
                            log.push(format!("full {}", b.spec.id));
                            full_answer(h, p, &b);
                        }
                    }
                    Op::OpenSession { sid, generation } => {
                        rows.insert(sid.clone(), generation.id.clone());
                        h.event(p, ready(&sid));
                    }
                    Op::Volume(v) => {
                        let row = rows.get(&v.sid).cloned().unwrap_or_default();
                        log.push(format!("volume {row} {}", v.volume_title));
                        h.event(p, started(&v.sid, &v.claim, 2));
                        h.done(p, &v.sid, &v.claim, &v.sidecar_name, 2, 1.0);
                    }
                    _ => {}
                }
                pending.extend(p.drain());
            }
        }
        (log, sent)
    }

    /// A preset with several rows on one machine: its first minutes, as the report
    /// states them.
    #[test]
    fn a_preset_of_several_rows_on_one_machine() {
        let mut h = harness(vec![primary(), layer("g-2", "fast"), layer("g-3", "third")]);
        h.s.settings.autobench = true;
        for v in 1..=4 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        let log = run_machine(&mut h, &mut p, 60, Some(4.0));
        let first_volume = log.iter().position(|l| l.starts_with("volume")).unwrap();
        assert_eq!(
            log[..first_volume],
            ["quick g-1", "quick g-2", "quick g-3"],
            "one estimate per row, in the rows' order, before the first claim: {log:#?}"
        );
        // The volumes out when the first one finished (the session's lookahead) finish
        // too; then the full searches, one after another, none between volumes.
        let fulls: Vec<usize> = (0..log.len())
            .filter(|i| log[*i].starts_with("full"))
            .collect();
        assert_eq!(fulls.len(), 3, "{log:#?}");
        assert_eq!(
            fulls,
            (fulls[0]..fulls[0] + 3).collect::<Vec<_>>(),
            "{log:#?}"
        );
        assert_eq!(
            log[first_volume..fulls[0] + 3],
            [
                "volume g-1 V1",
                "volume g-1 V2",
                "full g-1",
                "full g-2",
                "full g-3"
            ],
            "{log:#?}"
        );
        assert_eq!(
            log.get(fulls[2] + 1).map(String::as_str),
            Some("volume g-1 V3"),
            "the volumes go on after the full searches: {log:#?}"
        );
        assert!(
            log[fulls[2] + 1..].iter().all(|l| l.starts_with("volume")),
            "no estimate after the full searches: {log:#?}"
        );
        // Before (an older processor): the three full searches first.
        let mut h = harness(vec![primary(), layer("g-2", "fast"), layer("g-3", "third")]);
        h.s.settings.autobench = true;
        for v in 1..=4 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let mut p = h.connect("box", 1);
        let older = run_machine(&mut h, &mut p, 60, Some(4.0));
        assert_eq!(
            older[..4],
            ["full g-1", "full g-2", "full g-3", "volume g-1 V1"],
            "{older:#?}"
        );
    }

    /// The idle trigger: the estimate ended, and the machine has nothing of the row to
    /// take (its only volume was read elsewhere before it looked): the full search is
    /// asked for then, with no volume finished.
    #[test]
    fn a_machine_with_no_work_gets_its_full_search() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        // Read elsewhere meanwhile: its sidecar appears.
        std::fs::write(
            h.library().join("A/V1.mokuro"),
            br#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
        )
        .unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        let mut ops = p.drain();
        for t in 1..4 {
            h.at(f64::from(t));
            ops.extend(p.drain());
        }
        assert!(volumes(&ops).is_empty(), "{ops:?}");
        let full = bench_op(&ops).unwrap_or_else(|| {
            panic!(
                "the full search, with nothing else to do: {ops:?} lanes={:?} scan={} g={} claims={} q={:?} queue={:?}",
                h.s.lanes.iter().map(|l| (&l.pid, &l.session, l.idle_at)).collect::<Vec<_>>(),
                h.s.scan_active,
                h.s.queue_generation,
                h.s.claims.len(),
                h.s.autobench.quick,
                h.s.queue_hold(),
            )
        });
        assert_eq!(full.mode, None);
    }

    /// Paused after its estimate: no full search is asked for while it is paused, even
    /// with a volume finished; it is asked for once the machine is back.
    #[test]
    fn a_paused_machine_is_asked_for_its_full_search_once_back() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        // What it held finishes as its session drains.
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        h.at(2.0);
        ops.extend(p.drain());
        assert_eq!(benches(&ops), 0, "nothing while paused: {ops:?}");
        assert!(!h.s.autobench_asked("box", "g-1"));
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability::default()),
        );
        h.at(3.0);
        let ops = p.drain();
        let full = bench_op(&ops).expect("the full search once back");
        assert_eq!(full.mode, None);
        assert!(volumes(&ops).is_empty(), "{ops:?}");
    }

    /// An update's drain: no work starts while it holds, the estimate's answer
    /// included; the volumes run once it ends.
    #[test]
    fn an_update_drain_holds_the_volumes_after_an_estimate() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        h.run(|s| s.set_update_drain(true));
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        assert!(volumes(&ops).is_empty(), "{ops:?}");
        assert_eq!(benches(&ops), 0, "{ops:?}");
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "estimate"
        );
        h.run(|s| s.set_update_drain(false));
        h.at(2.0);
        let ops = p.drain();
        assert!(!volumes(&ops).is_empty(), "{ops:?}");
        assert_eq!(benches(&ops), 0, "no second estimate: {ops:?}");
    }

    /// A row disabled while its estimate waits in the line: the estimate is dropped,
    /// nothing failed, and the other row's runs; enabled again, it is asked afresh.
    #[test]
    fn a_row_disabled_while_its_estimate_waits_is_dropped() {
        let mut h = harness(vec![primary(), layer("g-2", "fast")]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.add("A/V2.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let ops = p.drain();
        let first = bench_op(&ops).unwrap();
        assert_eq!(first.spec.id, "g-1");
        assert_eq!(benches(&ops), 1, "one at a time: {ops:?}");
        let apply = |h: &mut H, enabled: bool| {
            let mut g2 = layer("g-2", "fast");
            g2.enabled = enabled;
            let mut s = settings(vec![primary(), g2]);
            s.autobench = true;
            h.s.handle(Msg::Apply {
                settings: Box::new(s),
                reply: None,
            });
        };
        apply(&mut h, false);
        answer(&mut h, &p, &first, Some(4.0));
        let mut ops = p.drain();
        h.at(1.0);
        ops.extend(p.drain());
        assert_eq!(
            benches(&ops),
            0,
            "the disabled row's estimate is not sent: {ops:?}"
        );
        assert!(!volumes(&ops).is_empty(), "{ops:?}");
        assert!(h.s.autobench.failed.is_empty());
        assert!(
            !h.s.autobench.quick.keys().any(|(_, g)| g == "g-2"),
            "{:?}",
            h.s.autobench.quick
        );
        apply(&mut h, true);
        let (log, _) = run_machine_from(&mut h, &mut p, ops, 20, Some(4.0));
        assert!(
            log.contains(&"quick g-2".to_string()),
            "asked afresh: {log:#?}"
        );
    }

    /// A valid estimate at evidence 1, asked for at the current evidence: that says
    /// what this processor version can give. The estimate is kept and shown, its
    /// volumes run, and no full search follows it, after a finished volume, on idle
    /// ticks, nor for a second row. Registered with another version, it is asked again.
    #[test]
    fn an_older_quick_answer_keeps_its_estimate_and_asks_no_full_search() {
        let got = an_older_quick_answer(Some(4.0));
        assert_eq!(got["quick_estimate"]["state"], "estimate", "kept: {got:#}");
        assert_eq!(
            got["quick_estimate"]["full_search"], "update_needed",
            "{got:#}"
        );
    }

    /// The same answer without a rate (too few pages came out in the window: a slow
    /// model) says the same of the processor version: no full search follows it either.
    #[test]
    fn an_older_quick_answer_without_a_rate_asks_no_full_search() {
        let got = an_older_quick_answer(None);
        assert_eq!(got["quick_estimate"]["state"], "none", "{got:#}");
        assert_eq!(
            got["quick_estimate"]["full_search"], "update_needed",
            "{got:#}"
        );
    }

    /// Serve an older processor's quick answers (`rate`, or none) and check that no full
    /// search follows them, then that another version is asked again; returns the row's
    /// benchmark view as it was before the version changed.
    fn an_older_quick_answer(rate: Option<f64>) -> serde_json::Value {
        let mut h = harness(vec![primary(), layer("g-2", "fast")]);
        h.s.settings.autobench = true;
        for v in 1..=3 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let connect = |h: &mut H, version: &str| {
            let catalog = json!({"engines": ENGINES, "detectors": ["ppocr-manga"],
                "devices": [{"id": "cpu", "label": "CPU"}],
                "engine_revisions": current_revisions(ENGINES)});
            let host = json!({"cpu": "Test CPU (8 cores)", "backend": "cpu",
                "version": version, "bench_modes": ["quick"]});
            h.connect_host("box", 1, catalog, host)
        };
        // Serve what the processor is sent for `rounds` seconds from `t`: estimates at
        // `evidence`, full searches kept, volumes started and finished.
        let serve = |h: &mut H, p: &mut Proc, t: f64, rounds: u32, evidence: u32| {
            let mut log = Vec::new();
            let mut rows: std::collections::HashMap<String, String> = Default::default();
            for i in 0..rounds {
                h.at(t + f64::from(i));
                let mut pending: std::collections::VecDeque<Op> = p.drain().into();
                while let Some(op) = pending.pop_front() {
                    match op {
                        Op::Bench(b) if b.mode.is_some() => {
                            log.push(format!("quick {}", b.spec.id));
                            let mut done = said(&b, rate);
                            done.insert("evidence".into(), json!(evidence));
                            h.event(
                                p,
                                Event::BenchReady {
                                    bid: b.bid.clone(),
                                    detail: detail(json!({"startup_seconds": 1.0, "pages": 32,
                                        "tunable": false, "stage_device": {"engine": "cpu"},
                                        "stage_workers": {"engine": 1}, "mode": "quick"})),
                                },
                            );
                            h.event(
                                p,
                                Event::BenchDone {
                                    bid: b.bid.clone(),
                                    detail: done,
                                },
                            );
                        }
                        Op::Bench(b) => {
                            log.push(format!("full {}", b.spec.id));
                            full_answer(h, p, &b);
                        }
                        Op::OpenSession { sid, generation } => {
                            rows.insert(sid.clone(), generation.id.clone());
                            h.event(p, ready(&sid));
                        }
                        Op::Volume(v) => {
                            let row = rows.get(&v.sid).cloned().unwrap_or_default();
                            log.push(format!("volume {row} {}", v.volume_title));
                            h.event(p, started(&v.sid, &v.claim, 2));
                            h.done(p, &v.sid, &v.claim, &v.sidecar_name, 2, 1.0);
                        }
                        _ => {}
                    }
                    pending.extend(p.drain());
                }
            }
            log
        };
        let mut p = connect(&mut h, "0.8.0-old");
        let log = serve(&mut h, &mut p, 0.0, 40, 1);
        assert_eq!(
            log.first().map(String::as_str),
            Some("quick g-1"),
            "{log:#?}"
        );
        assert!(
            log.iter().filter(|l| l.starts_with("volume")).count() >= 3,
            "its volumes ran: {log:#?}"
        );
        assert!(
            log.iter()
                .all(|l| l == "quick g-1" || l.starts_with("volume")),
            "no full search, no estimate of the second row: {log:#?}"
        );
        assert_eq!(
            log.iter().filter(|l| *l == "quick g-1").count(),
            1,
            "{log:#?}"
        );
        assert!(h.s.evidence_unavailable("box"));
        assert!(h.s.autobench.failed.is_empty());
        let got = h.s.bench_get("g-1", "box");
        // Another version: asked again (with a volume to run).
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "updated".into(),
        });
        let arrived = h.add("A/V4.cbz", 2);
        h.s.handle(Msg::ArchiveArrived(arrived));
        let mut p = connect(&mut h, "0.8.1-new");
        assert!(!h.s.evidence_unavailable("box"));
        let log = serve(&mut h, &mut p, 100.0, 40, bunko_proto::BENCH_EVIDENCE);
        assert!(
            log.iter().any(|l| l == "full g-1" || l == "quick g-1"),
            "asked again: {log:#?}"
        );
        assert!(
            log.iter().any(|l| l.ends_with("g-2")),
            "the second row too: {log:#?}"
        );
        got
    }

    /// The answer is checked before it is shown; one that does not pass is no
    /// estimate, and no failure.
    #[test]
    fn an_estimate_is_checked_before_it_is_shown() {
        use bunko_server::ocr::sched::bench_verify::{QuickAsked, verify_estimate};
        let spec = json!({"id": "g-1", "engine": "hayai-nova"});
        let asked = QuickAsked {
            bid: "b-1",
            spec: &spec,
        };
        let good = || {
            detail(json!({
                "evidence": 1, "mode": "quick", "outcome": "estimate",
                "estimate": {"pages_per_second": 4.0, "window_seconds": 5.0, "pages_measured": 21},
                "precision": "fp16",
                "request": {"bid": "b-1", "precision_only": false, "spec": spec, "mode": "quick"},
            }))
        };
        let ready = detail(json!({"mode": "quick"}));
        let other_ready = detail(json!({"mode": "full"}));
        let kept = verify_estimate(&asked, &good(), Some(&ready), false).expect("passes");
        assert_eq!(kept["pages_per_second"], 4.0);
        assert_eq!(kept["precision"], "fp16");
        type Change = Box<dyn Fn(&mut serde_json::Map<String, serde_json::Value>)>;
        type Ready<'a> = Option<&'a serde_json::Map<String, serde_json::Value>>;
        let bad: Vec<(&str, Change, Ready)> = vec![
            (
                "another bid",
                Box::new(|d| d["request"]["bid"] = json!("b-2")),
                Some(&ready),
            ),
            (
                "the full search's echo",
                Box::new(|d| {
                    d["request"].as_object_mut().unwrap().remove("mode");
                }),
                Some(&ready),
            ),
            (
                "precision only",
                Box::new(|d| d["request"]["precision_only"] = json!(true)),
                Some(&ready),
            ),
            (
                "another spec",
                Box::new(|d| d["request"]["spec"]["engine"] = json!("x")),
                Some(&ready),
            ),
            (
                "a full result",
                Box::new(|d| d["outcome"] = json!("done")),
                Some(&ready),
            ),
            (
                "older evidence",
                Box::new(|d| d["evidence"] = json!(0)),
                Some(&ready),
            ),
            ("never ready", Box::new(|_| {}), None),
            (
                "ready for another kind",
                Box::new(|_| {}),
                Some(&other_ready),
            ),
            (
                "a bench_done of another kind",
                Box::new(|d| d["mode"] = json!("full")),
                Some(&ready),
            ),
            (
                "a rate not its window's",
                Box::new(|d| d["estimate"]["pages_per_second"] = json!(4.5)),
                Some(&ready),
            ),
            (
                // 20 intervals in 5.000 s rounded: 3.9992 to 4.0008 pages/s, never 4.03.
                "a rate no rounding of its window explains",
                Box::new(|d| d["estimate"]["pages_per_second"] = json!(4.03)),
                Some(&ready),
            ),
            (
                "a window under five seconds",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(4.0);
                    d["estimate"]["pages_measured"] = json!(17);
                }),
                Some(&ready),
            ),
            (
                "a window past the limit",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(21.0);
                    d["estimate"]["pages_measured"] = json!(85);
                }),
                Some(&ready),
            ),
            (
                "too few pages",
                Box::new(|d| {
                    d["estimate"]["pages_per_second"] = json!(2.8);
                    d["estimate"]["pages_measured"] = json!(15);
                }),
                Some(&ready),
            ),
            (
                "no rate",
                Box::new(|d| d["estimate"]["pages_per_second"] = json!(0.0)),
                Some(&ready),
            ),
            (
                "a feed boundary counted in the rate",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(5.6);
                    d["estimate"]["pages_per_second"] = json!(20.0 / 5.6);
                    d["estimate"]["boundaries"] = json!(1);
                    d["estimate"]["boundary_seconds"] = json!(0.6);
                }),
                Some(&ready),
            ),
            (
                "more boundaries than intervals",
                Box::new(|d| {
                    d["estimate"]["boundaries"] = json!(30);
                    d["estimate"]["boundary_seconds"] = json!(0.6);
                }),
                Some(&ready),
            ),
            (
                "seconds left out for no boundary",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(5.6);
                    d["estimate"]["boundaries"] = json!(0);
                    d["estimate"]["boundary_seconds"] = json!(0.6);
                }),
                Some(&ready),
            ),
            (
                "seconds left out with no boundary count",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(5.6);
                    d["estimate"]["boundary_seconds"] = json!(0.6);
                }),
                Some(&ready),
            ),
            (
                "a boundary count with no seconds",
                Box::new(|d| d["estimate"]["boundaries"] = json!(1)),
                Some(&ready),
            ),
            (
                "a boundary in one feed",
                Box::new(|d| {
                    d["estimate"]["window_seconds"] = json!(5.6);
                    d["estimate"]["pages_per_second"] = json!(3.8);
                    d["estimate"]["boundaries"] = json!(1);
                    d["estimate"]["boundary_seconds"] = json!(0.6);
                    d.insert("feeds".into(), json!(1));
                }),
                Some(&ready),
            ),
            (
                "more feeds than a window takes",
                Box::new(|d| {
                    d.insert("feeds".into(), json!(9));
                }),
                Some(&ready),
            ),
            (
                "in-feed seconds that are not the window less its boundaries",
                Box::new(|d| {
                    // The rate is these seconds' own: only the tie to the window fails.
                    d["estimate"]["in_feed_seconds"] = json!(4.0);
                    d["estimate"]["pages_per_second"] = json!(5.0);
                }),
                Some(&ready),
            ),
            (
                "no in-feed seconds",
                Box::new(|d| d["estimate"]["in_feed_seconds"] = json!(0.0)),
                Some(&ready),
            ),
            (
                "boundaries of negative seconds",
                Box::new(|d| {
                    d["estimate"]["pages_per_second"] = json!(19.0 / 5.6);
                    d["estimate"]["boundaries"] = json!(1);
                    d["estimate"]["boundary_seconds"] = json!(-0.6);
                }),
                Some(&ready),
            ),
            (
                "boundaries as long as the window",
                Box::new(|d| {
                    d["estimate"]["boundaries"] = json!(1);
                    d["estimate"]["boundary_seconds"] = json!(5.0);
                }),
                Some(&ready),
            ),
            (
                "boundaries not counted",
                Box::new(|d| {
                    d["estimate"]["boundaries"] = json!(-1);
                    d["estimate"]["boundary_seconds"] = json!(0.0);
                }),
                Some(&ready),
            ),
            (
                "no estimate",
                Box::new(|d| {
                    d["estimate"] = serde_json::Value::Null;
                    d.insert("reason".into(), json!("unstable"));
                }),
                Some(&ready),
            ),
        ];
        for (what, change, ready) in bad {
            let mut d = good();
            change(&mut d);
            assert!(
                verify_estimate(&asked, &d, ready, false).is_err(),
                "{what} passed"
            );
        }
        assert!(
            verify_estimate(&asked, &good(), Some(&ready), true).is_err(),
            "oversized"
        );
        // Sixteen pages are enough; a ready that names no mode is no conflict.
        let mut d = good();
        d["estimate"]["pages_per_second"] = json!(3.0);
        d["estimate"]["pages_measured"] = json!(16);
        assert!(
            verify_estimate(&asked, &d, Some(&detail(json!({}))), false).is_ok(),
            "sixteen pages"
        );
        let mut d = good();
        d["estimate"]["window_seconds"] = json!(20.0);
        d["estimate"]["pages_measured"] = json!(81);
        assert!(
            verify_estimate(&asked, &d, Some(&ready), false).is_ok(),
            "the full window passes"
        );
        // Ruling A: a pause between feeds is out of the rate (19 intervals over 5 s),
        // not out of the window (5.6 s by the clock); the kept estimate says it.
        let mut d = good();
        d["estimate"]["window_seconds"] = json!(5.6);
        d["estimate"]["pages_per_second"] = json!(3.8);
        d["estimate"]["boundaries"] = json!(1);
        d["estimate"]["boundary_seconds"] = json!(0.6);
        d.insert("feeds".into(), json!(2));
        let kept = verify_estimate(&asked, &d, Some(&ready), false).expect("a boundary");
        assert_eq!(kept["boundaries"], 1);
        assert_eq!(kept["boundary_seconds"], 0.6);
        assert_eq!(kept["feeds"], 2);
        assert_eq!(kept["window_seconds"], 5.6);
        // With the seconds it divided by, checked on exactly them.
        d["estimate"]["in_feed_seconds"] = json!(5.0);
        assert!(verify_estimate(&asked, &d, Some(&ready), false).is_ok());
        // Zero boundaries with zero seconds is a summary of none.
        let mut d = good();
        d["estimate"]["boundaries"] = json!(0);
        d["estimate"]["boundary_seconds"] = json!(0.0);
        assert!(verify_estimate(&asked, &d, Some(&ready), false).is_ok());
    }

    /// Reviews #15 and B1, and both final checks: a window that is mostly a refill, through the processor's
    /// own arithmetic (`bunko_sched::quick`) and wire form, then the check. Rounded
    /// separately, the clock span and the boundary seconds once put the rate outside
    /// the check's 1%; the in-feed seconds as measured make the check exact (to the
    /// rate's four decimals), and a round-three answer without them is read within the
    /// millisecond either way.
    #[test]
    fn an_estimate_that_is_mostly_a_refill_passes_the_check() {
        use bunko_sched::quick::{QuickVerdict, quick_verdict};
        use bunko_server::ocr::sched::bench_verify::{QuickAsked, verify_estimate};
        let spec = json!({"id": "g-1", "engine": "hayai-nova"});
        let asked = QuickAsked {
            bid: "b-1",
            spec: &spec,
        };
        let ready = detail(json!({"mode": "quick"}));
        // (gap inside a feed, the refill edge after the 12th measured page), four fill
        // pages first.
        // Then the final checks' cases, where the in-feed seconds are well under a
        // millisecond and both durations round to the same 5.000 s (or, rounded, differ
        // by a float a hair under a millisecond): 25 us gaps (40000 pages/s), gaps of
        // 1/32768 s (32768 pages/s, exact), and 50 us gaps with a 5.001 s refill.
        for (gap, refill) in [
            (0.00506, 4.9406),
            (0.0698 / 14.0, 4.9306),
            (25e-6, 5.0),
            (1.0 / 32768.0, 5.0),
            (50e-6, 5.001),
        ] {
            let mut e = vec![0.0, 0.001, 0.002, 0.003];
            let mut t = 0.004;
            for i in 0..15 {
                e.push(t);
                t += if i == 11 { refill } else { gap };
            }
            e.push(t);
            let n = (1..=e.len())
                .find(|n| {
                    let marks: Vec<usize> = [16].into_iter().filter(|m| m < n).collect();
                    !matches!(
                        quick_verdict(&e[..*n], &marks, 4, 20.0, false),
                        QuickVerdict::Measuring
                    )
                })
                .expect("decided");
            let QuickVerdict::Estimate(q) = quick_verdict(&e[..n], &[16], 4, 20.0, false) else {
                panic!("no estimate at {n}")
            };
            let mut estimate = serde_json::Map::new();
            let rate = (q.window.pages_per_second * 1e4).round() / 1e4;
            estimate.insert("pages_per_second".into(), json!(rate));
            estimate.extend(q.to_map());
            let said = |estimate: &serde_json::Map<String, serde_json::Value>| {
                detail(json!({
                    "evidence": bunko_proto::BENCH_EVIDENCE, "mode": "quick", "outcome": "estimate", "feeds": 2,
                    "estimate": estimate, "precision": "fp16",
                    "request": {"bid": "b-1", "precision_only": false, "spec": spec, "mode": "quick"},
                }))
            };
            let kept = verify_estimate(&asked, &said(&estimate), Some(&ready), false);
            assert!(kept.is_ok(), "{gap} {refill}: {kept:?} {estimate:?}");
            // The check is exact: the same seconds rounded to a millisecond before they
            // were sent are not what the rate was divided by.
            let mut rounded = estimate.clone();
            let t = rounded["in_feed_seconds"].as_f64().unwrap();
            rounded.insert("in_feed_seconds".into(), json!((t * 1e3).round() / 1e3));
            let kept = verify_estimate(&asked, &said(&rounded), Some(&ready), false);
            assert!(kept.is_err(), "{gap} {refill} sent rounded: {rounded:?}");
            // Without the measured seconds (a round-three processor).
            estimate.remove("in_feed_seconds");
            let kept = verify_estimate(&asked, &said(&estimate), Some(&ready), false);
            assert!(
                kept.is_ok(),
                "{gap} {refill} rounded: {kept:?} {estimate:?}"
            );
        }
    }

    /// An answer that does not pass the check is shown as no estimate (in words), and
    /// the volumes run; nothing failed.
    #[test]
    fn an_answer_that_fails_the_check_is_no_estimate() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        let mut done = said(&op, Some(4.0));
        done["estimate"]["pages_per_second"] = json!(9.0);
        h.event(
            &p,
            Event::BenchReady {
                bid: op.bid.clone(),
                detail: detail(json!({"pages": 32, "mode": "quick"})),
            },
        );
        h.event(
            &p,
            Event::BenchDone {
                bid: op.bid.clone(),
                detail: done,
            },
        );
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["quick_estimate"]["state"], "none", "{got:#}");
        assert_eq!(
            got["quick_estimate"]["reason"],
            "the estimate's rate is not its window's"
        );
        assert!(h.s.autobench.failed.is_empty());
        h.at(1.0);
        assert!(!volumes(&p.drain()).is_empty());
    }

    /// A machine whose benchmarks answer after `secs(op)` seconds of the clock (the
    /// processor's measure on its own clock), stepping a tenth of a second: when the
    /// first benchmark was sent, and when the first volume was.
    fn first_claim(
        h: &mut H,
        p: &mut Proc,
        secs: impl Fn(&bunko_proto::BenchOp) -> f64,
    ) -> (f64, f64) {
        let mut asked = None;
        let mut due: Option<(f64, bunko_proto::BenchOp)> = None;
        for step in 0..20_000 {
            let t = f64::from(step) / 10.0;
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
            h.at(t);
            if let Some((at, op)) = due.take() {
                if t >= at {
                    if op.mode.is_some() {
                        answer(h, p, &op, Some(4.0));
                    } else {
                        full_answer(h, p, &op);
                    }
                } else {
                    due = Some((at, op));
                }
            }
            for op in p.drain() {
                match op {
                    Op::Bench(b) => {
                        asked.get_or_insert(t);
                        due = Some((t + secs(&b), b));
                    }
                    Op::Volume(_) => return (asked.unwrap_or(t), t),
                    _ => {}
                }
            }
        }
        panic!("no volume was offered");
    }

    /// The report's measure on the server's clock: from the first benchmark asked to
    /// the first volume offered, before (a processor with no quick mode: the full
    /// search first) and after, for one row and for a preset of three, with the
    /// processor's own clock times of the CPU case in
    /// `bunko-processor/tests/bench.rs` (`the_first_answer_comes_sooner_on_the_clock`).
    #[test]
    fn the_first_claim_comes_sooner_on_the_clock() {
        const FULL: f64 = 101.3;
        const QUICK: f64 = 12.3;
        for rows in [1usize, 3] {
            let mut took = Vec::new();
            for quick in [false, true] {
                let all = [primary(), layer("g-2", "fast"), layer("g-3", "third")];
                let mut h = harness(all[..rows].to_vec());
                h.s.settings.autobench = true;
                h.add("A/V1.cbz", 2);
                h.add("A/V2.cbz", 2);
                h.at(0.0);
                let mut p = if quick {
                    connect_quick(&mut h, "box", 1)
                } else {
                    h.connect("box", 1)
                };
                let (asked, offered) =
                    first_claim(
                        &mut h,
                        &mut p,
                        |op| {
                            if op.mode.is_some() { QUICK } else { FULL }
                        },
                    );
                took.push(offered - asked);
            }
            eprintln!(
                "SERVER TIMING {rows} row(s): first benchmark asked to first volume offered: before {:.1} s, after {:.1} s",
                took[0], took[1]
            );
            let n = rows as f64;
            assert!((took[0] - n * FULL).abs() < 0.5, "{took:?}");
            assert!((took[1] - n * QUICK).abs() < 0.5, "{took:?}");
        }
    }

    /// The estimate measures the row as this machine runs it: the widths its full
    /// search found there go with it (a full search starts from the saved row, which has
    /// none). Here the row's precision mode changes after it was tuned, which owes the
    /// machine a precision benchmark, and that starts with an estimate.
    #[test]
    fn an_estimate_measures_the_row_as_the_machine_runs_it() {
        let mut row = primary();
        row.engine = "hayai-nova".into();
        row.precision = "auto-accuracy".into();
        let mut h = harness(vec![row.clone()]);
        h.s.settings.autobench = true;
        for v in 1..=8 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let catalog = json!({
            "engines": ENGINES, "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"},
                        {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_89"}],
            "engine_revisions": current_revisions(ENGINES)});
        let host = json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda",
            "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
        let mut p = h.connect_host("box", 1, catalog, host);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        assert_eq!(op.mode.as_deref(), Some("quick"));
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        h.event(&p, ready(&sid));
        let mut ops = finish_all(&mut h, &mut p, &sid, &volumes(&ops));
        h.at(2.0);
        ops.extend(p.drain());
        let full = bench_op(&ops).expect("the full search");
        let mut said = Said::new(
            json!({"engine": "gpu:0"}),
            json!({"detect": 1, "engine": 1, "post": 1}),
        );
        said.trial("auto", Some("fp32"), json!({}), json!({}), 4.0);
        let best = said.trial(
            "widen detect to 2",
            Some("fp32"),
            json!({"detect": 2}),
            json!({}),
            5.0,
        );
        said.done(best, Some("fp32"), "auto-accuracy");
        h.say(&p, &full, &said);
        assert_eq!(
            h.s.row_spec("box", &row).pools.stage_workers.get("detect"),
            Some(&2),
            "tuned there"
        );
        // The precision mode changes: a precision benchmark is owed there.
        row.precision = "auto-speed".into();
        let mut s = settings(vec![row.clone()]);
        s.autobench = true;
        h.s.handle(Msg::Apply {
            settings: Box::new(s),
            reply: None,
        });
        let (log, sent) = run_machine_from(&mut h, &mut p, Vec::new(), 10, Some(4.0));
        // The two volumes handed out before the change finish first.
        assert_eq!(
            log.iter()
                .find(|l| !l.starts_with("volume"))
                .map(String::as_str),
            Some("quick g-1"),
            "{log:#?}"
        );
        assert_eq!(
            sent[0].spec.pools.stage_workers.get("detect"),
            Some(&2),
            "the widths it runs with there: {:?}",
            sent[0].spec
        );
        assert_eq!(sent[0].spec.precision, "auto-speed");
    }

    /// An estimate is about the row as it was: after a change it is not shown, even
    /// before the machine is asked again (here: paused meanwhile).
    #[test]
    fn an_estimate_of_a_row_since_changed_is_not_shown() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        answer(&mut h, &p, &op, Some(4.0));
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "estimate"
        );
        let mut row = primary();
        row.patch_budget = 256;
        let mut s = settings(vec![row]);
        s.autobench = true;
        h.s.handle(Msg::Apply {
            settings: Box::new(s),
            reply: None,
        });
        assert!(
            h.s.autobench.quick.is_empty(),
            "dropped with the change: {:?}",
            h.s.autobench.quick
        );
        let got = h.s.bench_get("g-1", "box");
        assert_eq!(got["quick_estimate"], serde_json::Value::Null, "{got:#}");
        assert!(h.s.quick_views().is_empty());
    }

    /// What the setup wizard reads: while the estimate runs, the queue's pause says it
    /// is one; once it answered, an admin's status lists it (a visitor's does not).
    #[test]
    fn the_queue_status_says_what_the_wizard_shows() {
        use bunko_server::ocr::shape::shape_status;
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        let raw = h.s.raw_status();
        let admin = shape_status(&raw, "normal", true, &mut Default::default());
        assert_eq!(admin["paused_for_benchmark"]["quick"], true, "{admin:#}");
        answer(&mut h, &p, &op, Some(4.0));
        let raw = h.s.raw_status();
        let admin = shape_status(&raw, "normal", true, &mut Default::default());
        let listed = admin["first_estimates"].as_array().expect("listed");
        assert_eq!(listed.len(), 1, "{admin:#}");
        assert_eq!(listed[0]["state"], "estimate");
        assert_eq!(listed[0]["pages_per_minute"], 240.0);
        assert_eq!(listed[0]["generation"], "g-1");
        assert_eq!(listed[0]["full_search"], "after_first_volume");
        assert!(admin["paused_for_benchmark"].is_null());
        let visitor = shape_status(&raw, "normal", false, &mut Default::default());
        assert!(visitor.get("first_estimates").is_none(), "{visitor:#}");
        // A full search's pause is no estimate.
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = h.connect("box", 1);
        h.at(0.0);
        assert!(bench_op(&p.drain()).is_some());
        let raw = h.s.raw_status();
        let admin = shape_status(&raw, "normal", true, &mut Default::default());
        assert_eq!(admin["paused_for_benchmark"]["quick"], false);
    }

    /// Paused while it measures: whatever the processor does with the run then (here
    /// it ends it), there is no estimate and no failure; back, the volumes run and no
    /// second estimate is asked.
    #[test]
    fn a_pause_while_measuring_ends_it_with_no_estimate() {
        let mut h = quick_harness(&["A/V1.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).unwrap();
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        h.event(&p, exit(&op.bid, Some(1)));
        assert!(h.s.autobench.failed.is_empty());
        h.at(1.0);
        assert!(volumes(&p.drain()).is_empty(), "nothing while paused");
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability::default()),
        );
        h.at(2.0);
        let ops = p.drain();
        assert!(!volumes(&ops).is_empty(), "{ops:?}");
        assert_eq!(benches(&ops), 0, "{ops:?}");
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "none"
        );
    }

    /// The first use up to its full search: the estimate answered, the first volume
    /// done; the full search's op, and the volumes' session.
    fn to_the_full_search(h: &mut H, p: &mut Proc) -> bunko_proto::BenchOp {
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        answer(h, p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(p, ready(&sid));
        let mut ops = finish_all(h, p, &sid, &v);
        h.at(2.0);
        ops.extend(p.drain());
        let full = bench_op(&ops).expect("the full search");
        assert_eq!(full.mode, None);
        full
    }

    /// The full search is asked with no mode: an answer that names one (in its echo,
    /// its `bench_done` or its ready) answers another kind of benchmark and is not
    /// kept.
    #[test]
    fn a_full_answer_that_names_a_mode_is_not_kept() {
        type Change = fn(&mut Said);
        let changes: [(&str, Change); 3] = [
            ("the echo", |s| {
                s.done.insert("request".into(), json!({"mode": "quick"}));
            }),
            ("the bench_done", |s| {
                s.done.insert("mode".into(), json!("quick"));
            }),
            ("the ready", |s| {
                s.ready.insert("mode".into(), json!("quick"));
            }),
        ];
        for (what, change) in changes {
            let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
            let mut p = connect_quick(&mut h, "box", 1);
            let full = to_the_full_search(&mut h, &mut p);
            let mut said = Said::new(
                json!({"engine": "cpu"}),
                json!({"detect": 1, "engine": 1, "post": 1}),
            );
            let best = said.trial("auto", Some("fp32"), json!({}), json!({}), 4.0);
            said.done(best, Some("fp32"), "auto-accuracy");
            change(&mut said);
            if let Some(serde_json::Value::Object(r)) = said.done.get_mut("request") {
                // The rest of the echo as sent: only the mode differs.
                r.insert("bid".into(), json!(full.bid));
                r.insert("precision_only".into(), json!(false));
                r.insert("spec".into(), serde_json::to_value(&full.spec).unwrap());
            }
            h.say(&p, &full, &said);
            let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
            assert!(
                prof.row("box", "g-1", Some(&primary().output_affecting()))
                    .and_then(|r| r.bench)
                    .is_none(),
                "{what}: kept"
            );
            let got = h.s.bench_get("g-1", "box");
            assert_ne!(got["can_apply"], true, "{what}: {got:#}");
        }
    }

    /// A machine that comes back in two steps (it registers, then opens its socket)
    /// while its full search was out: nothing is asked of it between the two, nothing
    /// failed, and the full search carries on once it is connected. The first
    /// attempt's answer is read as nothing.
    #[test]
    fn a_machine_back_in_two_steps_carries_its_full_search_on() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        let full = to_the_full_search(&mut h, &mut p);
        let catalog = h.s.machines[&p.pid].catalog_value.clone();
        let host = h.s.machines[&p.pid].host_value.clone();
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "the socket closed".into(),
        });
        let username = "acct-box".to_string();
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        h.s.handle(Msg::Register {
            input: bunko_server::ocr::sched::RegisterInput {
                username: username.clone(),
                body: json!({"protocol": 3, "name": "box", "host": host,
                             "catalog": catalog, "max_sessions": 1}),
                account_stamp: None,
            },
            reply,
        });
        let pid = match rx.try_recv().unwrap() {
            bunko_server::ocr::sched::RegisterOutcome::Ok(r) => r.processor_id,
            other => panic!("register refused: {other:?}"),
        };
        h.at(3.0);
        assert!(
            h.s.autobench.failed.is_empty(),
            "nothing failed: {:?}",
            h.s.autobench.failed
        );
        let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        h.s.handle(Msg::SocketOpen {
            pid: pid.clone(),
            username,
            ops: tx,
            reply,
        });
        rx.try_recv().unwrap().unwrap();
        let mut p = Proc {
            pid,
            name: "box".into(),
            ops,
        };
        h.at(4.0);
        let again = bench_op(&p.drain()).expect("the full search carries on");
        assert_eq!(again.mode, None);
        assert_ne!(again.bid, full.bid);
        // The first attempt's answer: read as nothing.
        full_answer(&mut h, &p, &full);
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        let kept = || {
            prof.row("box", "g-1", Some(&primary().output_affecting()))
                .and_then(|r| r.bench)
                .is_some()
        };
        assert!(!kept(), "the first attempt's answer was kept");
        full_answer(&mut h, &p, &again);
        assert!(kept(), "this attempt's answer is kept");
        assert!(h.s.autobench.failed.is_empty());
    }

    /// An estimate that answers after its row was disabled is read as nothing: enabled
    /// again, the row has no estimate and is asked for a fresh one.
    #[test]
    fn a_late_estimate_of_a_row_disabled_meanwhile_is_not_kept() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        let apply = |h: &mut H, enabled: bool| {
            let mut row = primary();
            row.enabled = enabled;
            let mut s = settings(vec![row]);
            s.autobench = true;
            h.s.handle(Msg::Apply {
                settings: Box::new(s),
                reply: None,
            });
        };
        apply(&mut h, false);
        answer(&mut h, &p, &op, Some(4.0));
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        apply(&mut h, true);
        // Not the late one: a fresh one, measuring.
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            json!({"state": "measuring"})
        );
        assert!(h.s.autobench.failed.is_empty());
        let first = p.drain();
        let (log, _) = run_machine_from(&mut h, &mut p, first, 10, Some(4.0));
        assert_eq!(
            log.first().map(String::as_str),
            Some("quick g-1"),
            "asked afresh: {log:#?}"
        );
    }

    /// A row edited and put back: its estimate went with the edit (it was of another
    /// recipe then), and is not revived by the revert; a fresh one is asked for.
    #[test]
    fn an_edit_and_its_revert_do_not_revive_an_estimate() {
        let mut h = harness(vec![primary()]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        // Paused, so no claim asks afresh between the edit and the revert.
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        let apply = |h: &mut H, budget: u32| {
            let mut row = primary();
            row.patch_budget = budget;
            let mut s = settings(vec![row]);
            s.autobench = true;
            h.s.handle(Msg::Apply {
                settings: Box::new(s),
                reply: None,
            });
        };
        let before = primary().patch_budget;
        apply(&mut h, 256);
        answer(&mut h, &p, &op, Some(4.0));
        apply(&mut h, before);
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            serde_json::Value::Null
        );
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability::default()),
        );
        h.at(1.0);
        let again = bench_op(&p.drain()).expect("asked afresh");
        assert_eq!(again.mode.as_deref(), Some("quick"));
    }

    /// The row pins its detector to a GPU this machine does not have; the machine's
    /// own profile runs it on the CPU. The estimate is judged, and sent, as the
    /// machine runs the row, and the precision pick owed after it too.
    #[test]
    fn an_estimate_is_judged_on_the_placement_the_machine_runs() {
        let mut row = primary();
        row.engine = "hayai-nova".into();
        row.precision = "auto-speed".into();
        row.pools
            .stage_device
            .insert("detect".into(), "gpu:1".into());
        let mut h = harness(vec![row.clone()]);
        h.s.settings.autobench = true;
        for v in 1..=3 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        let mut pools = serde_json::Map::new();
        pools.insert("stage_device".into(), json!({"detect": "cpu"}));
        prof.set_pools(
            "box",
            "g-1",
            &pools,
            Some(&row.output_affecting()),
            false,
            false,
        );
        let catalog = json!({
            "engines": ENGINES, "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"},
                        {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_89"}],
            "engine_revisions": current_revisions(ENGINES)});
        let host = json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda",
            "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
        let mut p = h.connect_host("box", 1, catalog, host);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate is sent");
        assert_eq!(op.mode.as_deref(), Some("quick"));
        assert_eq!(
            op.spec.pools.stage_device.get("detect").map(String::as_str),
            Some("cpu"),
            "{:?}",
            op.spec
        );
        let (_, sent) = run_machine_from(&mut h, &mut p, vec![Op::Bench(op)], 10, Some(4.0));
        let pick = sent
            .iter()
            .find(|b| b.mode.is_none())
            .expect("the precision pick follows");
        assert!(pick.precision_only, "{pick:?}");
    }

    /// While an ended estimate waits for its machine's first volume, the scheduler's
    /// messages read no profile: the follow-up looks only at memory until a volume
    /// finished or the machine has nothing to do.
    #[test]
    fn an_outstanding_estimate_reads_no_profile_per_message() {
        let mut h = harness(vec![primary(), layer("g-2", "fast"), layer("g-3", "third")]);
        h.s.settings.autobench = true;
        for v in 1..=4 {
            h.add(&format!("A/V{v}.cbz"), 2);
        }
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        let mut ops = Vec::new();
        // The three estimates, then the first volume starts and runs long.
        for t in 0..6 {
            h.at(f64::from(t));
            for op in p.drain() {
                match &op {
                    Op::Bench(b) => answer(&mut h, &p, b, Some(4.0)),
                    _ => ops.push(op),
                }
            }
        }
        assert_eq!(h.s.autobench.quick.len(), 3, "{:?}", h.s.autobench.quick);
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        assert!(!v.is_empty(), "{ops:?}");
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &v[0].1, 2));
        let before = h_reads(&h);
        for _ in 0..50 {
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
        }
        assert_eq!(h_reads(&h) - before, 0, "profile reads in 50 messages");
    }

    fn h_reads(h: &H) -> u64 {
        h.s.profiles
            .reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A benchmark by hand of the row whose estimate runs there takes its place: the
    /// estimate is stopped and dropped, its late answer is read as nothing, the
    /// machine stays held, and the full search by hand runs and is kept.
    #[test]
    fn a_benchmark_by_hand_takes_the_place_of_a_running_estimate() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let quick = bench_op(&p.drain()).expect("an estimate");
        let req = bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            ..Default::default()
        };
        h.s.bench_enqueue(req)
            .expect("the benchmark by hand is queued");
        let mut ops = p.drain();
        assert!(
            ops.iter()
                .any(|o| matches!(o, Op::Cancel { bid: Some(b), .. } if *b == quick.bid)),
            "the estimate is stopped: {ops:?}"
        );
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        assert_eq!(h.s.holds.get("box"), Some(&1), "still held");
        // Its answer comes anyway.
        answer(&mut h, &p, &quick, Some(4.0));
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        h.at(1.0);
        ops.extend(p.drain());
        assert!(volumes(&ops).is_empty(), "no volume before it: {ops:?}");
        let manual = ops
            .iter()
            .find_map(|o| match o {
                Op::Bench(b) if b.bid != quick.bid => Some(b.clone()),
                _ => None,
            })
            .expect("the benchmark by hand is sent");
        assert_eq!(manual.mode, None);
        full_answer(&mut h, &p, &manual);
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        assert!(
            prof.row("box", "g-1", Some(&primary().output_affecting()))
                .and_then(|r| r.bench)
                .is_some(),
            "kept"
        );
        assert!(h.s.autobench.failed.is_empty());
        h.at(2.0);
        let ops = p.drain();
        assert!(
            !volumes(&ops).is_empty(),
            "the volumes run after it: {ops:?}"
        );
        assert_eq!(benches(&ops), 0, "no estimate after it: {ops:?}");
    }

    /// The same with the estimate still queued (behind another row's): it is never
    /// sent, and the benchmark by hand takes its turn.
    #[test]
    fn a_benchmark_by_hand_takes_the_place_of_a_queued_estimate() {
        let mut h = harness(vec![primary(), layer("g-2", "fast")]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.add("A/V2.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let first = bench_op(&p.drain()).expect("the first row's estimate");
        assert_eq!(first.spec.id, "g-1");
        assert!(
            h.s.bench.lines["box"]
                .iter()
                .any(|r| r.key == "g-2" && r.quick && !r.sent),
            "the second row's estimate waits"
        );
        let req = bunko_server::ocr::sched::BenchRequest {
            key: "g-2".into(),
            processor: "box".into(),
            ..Default::default()
        };
        h.s.bench_enqueue(req)
            .expect("the benchmark by hand is queued");
        assert!(!h.s.autobench.quick.keys().any(|(_, g)| g == "g-2"));
        answer(&mut h, &p, &first, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let next = bench_op(&ops).expect("the benchmark by hand");
        assert_eq!(next.spec.id, "g-2");
        assert_eq!(next.mode, None, "{ops:?}");
    }

    /// The rows of `box`'s benchmark line, in order: (row, a first estimate).
    fn line_of(h: &H) -> Vec<(String, bool)> {
        h.s.bench.lines["box"]
            .iter()
            .map(|r| (r.key.clone(), r.quick))
            .collect()
    }

    /// Three rows' estimates in line, the first running: a benchmark by hand of the
    /// running one takes its place at the head, before the other two.
    #[test]
    fn a_benchmark_by_hand_keeps_the_running_estimates_place_in_line() {
        let mut h = harness(vec![primary(), layer("g-2", "fast"), layer("g-3", "third")]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let first = bench_op(&p.drain()).expect("the first row's estimate");
        assert_eq!(first.spec.id, "g-1");
        h.s.bench_enqueue(bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            ..Default::default()
        })
        .expect("the benchmark by hand is queued");
        assert_eq!(
            line_of(&h),
            [
                ("g-1".to_string(), false),
                ("g-2".to_string(), true),
                ("g-3".to_string(), true)
            ]
        );
        assert_eq!(h.s.bench.order[0], ("g-1".to_string(), "box".to_string()));
        assert_eq!(h.s.holds.get("box"), Some(&1), "still held");
        h.at(1.0);
        let next = bench_op(&p.drain()).expect("the benchmark by hand is sent");
        assert_eq!((next.spec.id.as_str(), next.mode.as_deref()), ("g-1", None));
    }

    /// The same with the replaced estimate in the middle of the line: the benchmark by
    /// hand runs second, before the third row's estimate.
    #[test]
    fn a_benchmark_by_hand_keeps_a_queued_estimates_place_in_line() {
        let mut h = harness(vec![primary(), layer("g-2", "fast"), layer("g-3", "third")]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let first = bench_op(&p.drain()).expect("the first row's estimate");
        h.s.bench_enqueue(bunko_server::ocr::sched::BenchRequest {
            key: "g-2".into(),
            processor: "box".into(),
            ..Default::default()
        })
        .expect("the benchmark by hand is queued");
        assert_eq!(
            line_of(&h),
            [
                ("g-1".to_string(), true),
                ("g-2".to_string(), false),
                ("g-3".to_string(), true)
            ]
        );
        let at = |key: &str| h.s.bench.order.iter().position(|(k, _)| k == key);
        assert!(at("g-2") < at("g-3"), "{:?}", h.s.bench.order);
        answer(&mut h, &p, &first, Some(4.0));
        h.at(1.0);
        let next = bench_op(&p.drain()).expect("the next benchmark");
        assert_eq!((next.spec.id.as_str(), next.mode.as_deref()), ("g-2", None));
    }

    /// A paused machine whose next estimate is queued and unsent (the one before it
    /// ended while paused): the scheduler's messages read no profile for it while the
    /// pause lasts, and on resume it is decided afresh and sent once.
    #[test]
    fn a_paused_machine_with_an_unsent_estimate_reads_no_profile_per_message() {
        let mut h = harness(vec![primary(), layer("g-2", "fast")]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let first = bench_op(&p.drain()).expect("the first row's estimate");
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        h.event(&p, exit(&first.bid, Some(1)));
        assert_eq!(line_of(&h), [("g-2".to_string(), true)]);
        let before = h_reads(&h);
        for _ in 0..50 {
            h.s.handle(Msg::Seen { pid: p.pid.clone() });
        }
        assert_eq!(h_reads(&h) - before, 0, "profile reads in 50 messages");
        assert!(p.drain().iter().all(|o| !matches!(o, Op::Bench(_))));
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability::default()),
        );
        h.at(1.0);
        let ops = p.drain();
        assert_eq!(benches(&ops), 1, "{ops:?}");
        let next = bench_op(&ops).unwrap();
        assert_eq!(
            (next.spec.id.as_str(), next.mode.as_deref()),
            ("g-2", Some("quick"))
        );
    }

    /// The machine's own pools saved while its estimate runs (no settings applied: the
    /// per-machine save writes the profile only), paused so nothing asks afresh. The
    /// estimate answers for the old pools: it is forgotten, and putting the old pools
    /// back does not revive it; on resume a fresh estimate is asked.
    #[test]
    fn an_estimate_of_pools_saved_over_meanwhile_is_forgotten() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability {
                paused: true,
                reason: Some("user".into()),
                ..Default::default()
            }),
        );
        let prof = bunko_server::ocr::profiles::Profiles::new(&h.storage());
        let save = |pools: serde_json::Value| {
            prof.set_pools(
                "box",
                "g-1",
                pools.as_object().unwrap(),
                Some(&primary().output_affecting()),
                false,
                false,
            )
        };
        let old = serde_json::to_value(&op.spec.pools).unwrap();
        save(json!({"stage_workers": {"engine": 3}}));
        answer(&mut h, &p, &op, Some(4.0));
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        save(old);
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            serde_json::Value::Null
        );
        h.event(
            &p,
            Event::Availability(bunko_proto::Availability::default()),
        );
        h.at(1.0);
        let again = bench_op(&p.drain()).expect("asked afresh");
        assert_eq!(again.mode.as_deref(), Some("quick"));
    }

    /// A full search started by hand after the estimate ended is the full search that
    /// follows it: the estimate says it runs, not that one will come.
    #[test]
    fn a_full_search_by_hand_after_an_estimate_is_the_one_that_follows() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        answer(&mut h, &p, &op, Some(4.0));
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["full_search"],
            "after_first_volume"
        );
        h.s.bench_enqueue(bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            ..Default::default()
        })
        .expect("the benchmark by hand is queued");
        let shown = h.s.bench_get("g-1", "box")["quick_estimate"]["full_search"].clone();
        assert!(shown == "running" || shown == "queued", "{shown}");
    }

    /// A benchmark by hand that took a running estimate's place, then cancelled: the
    /// estimate went with the replacement and nothing was kept, so the row still owes
    /// its automatic benchmark there; the next claim asks a fresh estimate first.
    #[test]
    fn a_benchmark_by_hand_that_replaced_an_estimate_and_was_cancelled_asks_again() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let quick = bench_op(&p.drain()).expect("an estimate");
        h.s.bench_enqueue(bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            ..Default::default()
        })
        .expect("the benchmark by hand is queued");
        h.event(&p, exit(&quick.bid, Some(1)));
        h.at(1.0);
        let manual = bench_op(&p.drain()).expect("the benchmark by hand is sent");
        assert_eq!(manual.mode, None);
        h.s.bench_cancel("g-1", "box").expect("cancelled");
        h.event(&p, exit(&manual.bid, Some(1)));
        h.at(2.0);
        let ops = p.drain();
        let again = bench_op(&ops).expect("asked afresh");
        assert_eq!(again.mode.as_deref(), Some("quick"), "{ops:?}");
        assert!(volumes(&ops).is_empty(), "no volume before it: {ops:?}");
    }

    /// An ended estimate whose machine's own pools are saved by hand (the profile only)
    /// while its first volume runs: the row is configured by hand there now, so
    /// nothing is owed; when the follow-up is due the estimate is dropped, no benchmark
    /// is asked, and the volumes run on.
    #[test]
    fn an_ended_estimate_is_dropped_when_pools_saved_by_hand_settle_the_row() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        let mut pools = serde_json::Map::new();
        pools.insert("stage_workers".into(), json!({"engine": 3}));
        bunko_server::ocr::profiles::Profiles::new(&h.storage()).set_pools(
            "box",
            "g-1",
            &pools,
            Some(&primary().output_affecting()),
            false,
            false,
        );
        let mut ops = finish_all(&mut h, &mut p, &sid, &v);
        h.at(2.0);
        ops.extend(p.drain());
        assert!(h.s.autobench.quick.is_empty(), "{:?}", h.s.autobench.quick);
        assert_eq!(benches(&ops), 0, "nothing owed: {ops:?}");
        assert!(!volumes(&ops).is_empty(), "the volumes run on: {ops:?}");
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            serde_json::Value::Null
        );
    }

    /// A full search that failed is backing off when the row is benchmarked by hand
    /// and kept: the failure and the estimate are answered; nothing waits or shows,
    /// before the backoff would have ended and after.
    #[test]
    fn a_benchmark_by_hand_kept_during_a_backoff_answers_it() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        let full = to_the_full_search(&mut h, &mut p);
        h.event(
            &p,
            Event::Fatal {
                sid: full.bid.clone(),
                error: "gone".into(),
            },
        );
        h.event(&p, exit(&full.bid, Some(1)));
        assert_eq!(h.s.autobench.failed.len(), 1);
        let req = bunko_server::ocr::sched::BenchRequest {
            key: "g-1".into(),
            processor: "box".into(),
            ..Default::default()
        };
        h.s.bench_enqueue(req)
            .expect("the benchmark by hand is queued");
        // Serve the volumes out until it is sent.
        let mut manual = None;
        let mut pending: std::collections::VecDeque<Op> = p.drain().into();
        for t in 3..40 {
            h.at(f64::from(t));
            pending.extend(p.drain());
            while let Some(op) = pending.pop_front() {
                match op {
                    Op::Bench(b) => manual = Some(b),
                    Op::OpenSession { sid, .. } => h.event(&p, ready(&sid)),
                    Op::Volume(v) => {
                        h.event(&p, started(&v.sid, &v.claim, 2));
                        h.done(&p, &v.sid, &v.claim, &v.sidecar_name, 2, 1.0);
                    }
                    _ => {}
                }
                pending.extend(p.drain());
            }
            if manual.is_some() {
                break;
            }
        }
        let manual = manual.expect("the benchmark by hand is sent");
        assert_eq!(manual.mode, None);
        full_answer(&mut h, &p, &manual);
        for at in [
            100.0,
            bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS + 100.0,
        ] {
            h.at(at);
            let ops = p.drain();
            assert_eq!(benches(&ops), 0, "at {at}: {ops:?}");
            assert!(h.s.autobench.failed.is_empty(), "at {at}");
            assert!(h.s.autobench.quick.is_empty(), "at {at}");
            assert_eq!(
                h.s.bench_get("g-1", "box")["quick_estimate"],
                serde_json::Value::Null,
                "at {at}"
            );
        }
    }

    /// Automatic benchmarking turned off and on again while the first volume runs:
    /// the estimate is hidden meanwhile, not forgotten, and none is asked again.
    #[test]
    fn automatic_benchmarking_off_and_on_keeps_the_estimate() {
        let mut h = quick_harness(&["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"]);
        let mut p = connect_quick(&mut h, "box", 1);
        h.at(0.0);
        let op = bench_op(&p.drain()).expect("an estimate");
        answer(&mut h, &p, &op, Some(4.0));
        h.at(1.0);
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let v = volumes(&ops);
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &v[0].1, 2));
        let apply = |h: &mut H, on: bool| {
            let mut s = settings(vec![primary()]);
            s.autobench = on;
            h.s.handle(Msg::Apply {
                settings: Box::new(s),
                reply: None,
            });
        };
        apply(&mut h, false);
        h.at(2.0);
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"],
            serde_json::Value::Null,
            "hidden while off"
        );
        // Its volumes finish while it is off: nothing is asked, nothing forgotten.
        let mut ops = p.drain();
        ops.extend(finish_all(&mut h, &mut p, &sid, &v));
        h.at(3.0);
        ops.extend(p.drain());
        assert_eq!(benches(&ops), 0, "nothing asked while off: {ops:?}");
        apply(&mut h, true);
        assert_eq!(
            h.s.bench_get("g-1", "box")["quick_estimate"]["state"],
            "estimate"
        );
        h.at(4.0);
        ops.extend(p.drain());
        // Asked as the full search: it waits for the volume handed out meanwhile.
        assert!(
            h.s.autobench_asked("box", "g-1"),
            "{:?}",
            h.s.autobench.quick
        );
        let rest = volumes(&ops);
        let rest: Vec<_> = rest
            .into_iter()
            .filter(|(_, c, _)| !v.iter().any(|(_, d, _)| d == c))
            .collect();
        ops.extend(finish_all(&mut h, &mut p, &sid, &rest));
        h.at(5.0);
        ops.extend(p.drain());
        let next = bench_op(&ops).expect("the full search");
        assert_eq!(next.mode, None, "no second estimate: {ops:?}");
    }
}
