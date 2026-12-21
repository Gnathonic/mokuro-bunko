//! The community fetcher against a local mock of AniList and Jikan.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod library_support;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bunko_server::library::{CommunityFetcher, CommunitySettings};
use library_support::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
struct Mock {
    anilist_bodies: Mutex<Vec<Value>>,
    user_agents: Mutex<Vec<String>>,
    jikan_calls: Mutex<Vec<i64>>,
    throttled_once: Mutex<bool>,
}

async fn anilist(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    mock.user_agents.lock().push(
        headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned(),
    );
    mock.anilist_bodies.lock().push(body.clone());
    let ids: Vec<i64> = body["variables"]["ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    let media: Vec<Value> = ids
        .iter()
        .filter(|id| **id != 999) // an id AniList does not know is simply absent
        .map(|id| {
            json!({"id": id, "meanScore": 77, "genres": ["Adventure", ""],
                   "tags": [{"name": "Science", "rank": 91}, {"name": "Minor", "rank": 12}]})
        })
        .collect();
    Json(json!({"data": {"Page": {"media": media}}}))
}

async fn jikan(State(mock): State<Arc<Mock>>, Path(id): Path<i64>) -> Response {
    mock.jikan_calls.lock().push(id);
    if id == 404 {
        return StatusCode::NOT_FOUND.into_response();
    }
    {
        let mut throttled = mock.throttled_once.lock();
        if !*throttled {
            *throttled = true;
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "1")],
                "slow down",
            )
                .into_response();
        }
    }
    Json(json!({"data": {"score": 8.47, "genres": [{"name": "Drama"}], "themes": [{"name": "School"}], "demographics": []}}))
        .into_response()
}

async fn serve_mock(mock: Arc<Mock>) -> String {
    let app = Router::new()
        .route("/graphql", post(anilist))
        .route("/jikan/{id}", get(jikan))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn settings(base: &str) -> CommunitySettings {
    CommunitySettings {
        anilist_url: format!("{base}/graphql"),
        jikan_url: format!("{base}/jikan/{{id}}"),
        request_gap: Duration::ZERO,
        poll: Duration::from_secs(3600),
        start_delay: Duration::from_secs(3600),
        timeout: Duration::from_secs(5),
        ..CommunitySettings::default()
    }
}

fn facts(key: &str, ids: Value) -> bunko_db::SeriesFacts {
    bunko_db::SeriesFacts {
        series_key: key.into(),
        series_title: key.into(),
        external_ids: ids.as_object().unwrap().clone(),
        facts_updated_at: "2026-08-18T19:36:24.324Z".into(),
        ..Default::default()
    }
}

/// Store `facts` for a series the library holds (its folder has a catalog row).
fn put_present(db: &bunko_db::Database, facts: &bunko_db::SeriesFacts) {
    db.put_series_facts(facts).unwrap();
    db.upsert_catalog_series(&bunko_db::CatalogSeries {
        series_key: facts.series_key.clone(),
        folder_name: facts.series_title.clone(),
        ..Default::default()
    })
    .unwrap();
}

fn stamp(days_ago: f64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    bunko_library::isodate::iso_seconds_stamp(now - days_ago * 86400.0).unwrap()
}

/// Details fetched `days_ago`, with `score`.
fn put_details(db: &bunko_db::Database, key: &str, source: &str, score: f64, days_ago: f64) {
    db.upsert_community_details(&bunko_db::CommunityDetails {
        series_key: key.into(),
        score: Some(score),
        source: source.into(),
        fetched_at: stamp(days_ago),
        ..Default::default()
    })
    .unwrap();
}

/// The score kept for `key`; the outer `None`: no details are.
fn score_of(db: &bunko_db::Database, key: &str) -> Option<Option<f64>> {
    let rows = db.list_community_details().unwrap();
    rows.iter().find(|r| r.series_key == key).map(|r| r.score)
}

/// A series that left the library is no longer asked for every week.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_left_is_not_fetched() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    let base = serve_mock(mock.clone()).await;
    for (name, key, id) in [("Here", "here", 1), ("Gone", "gone", 2)] {
        write_cbz(&env.series_dir(name).join("v1.cbz"), 1);
        env.db
            .put_series_facts(&facts(key, json!({"anilist": id})))
            .unwrap();
        put_details(&env.db, key, "anilist", 50.0, 40.0);
    }
    env.runtime.recompile_all_now().await;
    std::fs::remove_dir_all(env.library.join("Gone")).unwrap();
    env.runtime.recompile_all_now().await;
    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    assert_eq!(fetcher.run_once(None, false).await, 1);
    assert_eq!(asked(&mock), [json!([1])]);
}

/// The ids of every AniList request so far.
fn asked(mock: &Mock) -> Vec<Value> {
    let bodies = mock.anilist_bodies.lock();
    bodies
        .iter()
        .map(|b| b["variables"]["ids"].clone())
        .collect()
}

/// The details of a series that left are kept for 30 days, counted from the first scan
/// that did not find it (never from when they were fetched) and from the start again
/// after a return. A scan that saw no library counts for nothing. The facts stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn details_of_a_series_that_left_go_thirty_days_after_it() {
    use bunko_library::service::{DebouncePolicy, NoHooks, NoPathLocks};
    const DAY: f64 = 86_400.0;
    let env = Env::new(|_| {});
    let now = Arc::new(Mutex::new(1_800_000_000.0));
    let clock = now.clone();
    let service = bunko_library::MetadataService::new(
        &env.library,
        env.runtime.store().clone(),
        Arc::new(NoHooks),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    )
    .with_clock(move || *clock.lock());
    for name in ["Stays", "Leaves"] {
        write_cbz(&env.series_dir(name).join("v1.cbz"), 1);
    }
    env.db
        .put_series_facts(&facts("leaves", json!({"anilist": 2})))
        .unwrap();
    // Fetched long before: a month without the fetcher.
    put_details(&env.db, "leaves", "anilist", 50.0, 40.0);
    put_details(&env.db, "stays", "anilist", 60.0, 40.0);
    let away = env.library.with_file_name("away");
    let series = env.library.join("Leaves");
    let scan = |day: f64| {
        *now.lock() = 1_800_000_000.0 + day * DAY;
        service.recompile_all().unwrap();
        score_of(&env.db, "leaves").is_some()
    };
    assert!(scan(0.0));
    std::fs::rename(&series, &away).unwrap();
    assert!(scan(1.0), "gone for one scan");
    assert!(scan(30.9));
    std::fs::rename(&away, &series).unwrap();
    assert!(scan(31.5), "back in time");
    std::fs::rename(&series, &away).unwrap();
    assert!(scan(40.0), "counted from the start again");
    assert!(scan(69.9));

    // The disk is not there: neither what is counted nor what is due changes.
    let unmounted = env.library.with_file_name("unmounted");
    std::fs::rename(&env.library, &unmounted).unwrap();
    assert!(scan(200.0), "no root");
    std::fs::create_dir(&env.library).unwrap();
    assert!(scan(201.0), "an empty mount point");
    assert!(score_of(&env.db, "stays").is_some());
    std::fs::remove_dir_all(&env.library).unwrap();
    std::fs::rename(&unmounted, &env.library).unwrap();

    assert!(!scan(202.0), "seen to be gone for over 30 days");
    assert_eq!(score_of(&env.db, "stays"), Some(Some(60.0)));
    assert!(env.db.get_series_facts("leaves").unwrap().is_some());
}

/// An id the provider no longer has is asked for weekly, not every cycle, and what an
/// earlier answer for it gave stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_id_the_provider_dropped_is_not_asked_every_cycle() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    *mock.throttled_once.lock() = true;
    let base = serve_mock(mock.clone()).await;
    put_present(&env.db, &facts("a", json!({"anilist": 999})));
    put_present(&env.db, &facts("m", json!({"mal": 404})));
    put_details(&env.db, "a", "anilist", 50.0, 8.0);
    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    for _ in 0..3 {
        assert_eq!(fetcher.run_once(None, false).await, 0);
    }
    assert_eq!(mock.anilist_bodies.lock().len(), 1);
    assert_eq!(*mock.jikan_calls.lock(), [404]);
    assert_eq!(score_of(&env.db, "a"), Some(Some(50.0)));
    assert_eq!(score_of(&env.db, "m"), Some(None));
}

/// Details belong to a provider and id. Linked to another, a series shows nothing of the
/// old one: not when the nudged fetch fails, nor after a restart, nor when the provider
/// does not know the new id. A change of the id nobody asks for leaves them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn details_do_not_outlive_the_id_they_came_from() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    let base = serve_mock(mock.clone()).await;
    let relink = |key: &str, from: Value, to: Value| {
        put_present(&env.db, &facts(key, from));
        put_details(&env.db, key, "anilist", 50.0, 1.0);
        put_present(&env.db, &facts(key, to));
    };
    relink("other id", json!({"anilist": 1}), json!({"anilist": 999}));
    relink("other site", json!({"anilist": 1}), json!({"mal": 404}));
    relink("unlinked", json!({"anilist": 1}), json!({}));
    relink(
        "same",
        json!({"anilist": 999, "mal": 4}),
        json!({"anilist": 999, "mal": 5}),
    );
    let scores = || {
        ["other id", "other site", "unlinked", "same"].map(|key| score_of(&env.db, key).flatten())
    };
    assert_eq!(scores(), [None, None, None, Some(50.0)]);
    // The nudge meets a provider that is down.
    let down = CommunityFetcher::new(env.db.clone(), settings("http://127.0.0.1:9"));
    let nudged = ["other id", "other site", "same"].map(str::to_owned);
    assert_eq!(down.run_once(Some(nudged.clone().into()), true).await, 0);
    assert_eq!(scores(), [None, None, None, Some(50.0)]);
    // A restart, then an ordinary cycle: neither provider has the new id.
    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    fetcher.run_once(None, false).await;
    assert_eq!(asked(&mock), [json!([999])]);
    assert_eq!(*mock.jikan_calls.lock(), [404]);
    assert_eq!(scores(), [None, None, None, Some(50.0)]);
    // A nudge for the id nobody asks for: the answer for the one that is stays.
    fetcher.run_once(Some(nudged.into()), true).await;
    assert_eq!(scores(), [None, None, None, Some(50.0)]);
}

/// Two editions linked to one id: one request, and its answer, or that there is none,
/// is both's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_id_shared_by_two_series_is_asked_for_once() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    *mock.throttled_once.lock() = true;
    let base = serve_mock(mock.clone()).await;
    for (key, ids) in [
        ("dropped", json!({"anilist": 999})),
        ("known", json!({"anilist": 5})),
        ("mal dropped", json!({"mal": 404})),
        ("mal known", json!({"mal": 4})),
    ] {
        for edition in ["one", "two"] {
            put_present(&env.db, &facts(&format!("{key} {edition}"), ids.clone()));
        }
    }
    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    assert_eq!(fetcher.run_once(None, false).await, 4);
    assert_eq!(fetcher.run_once(None, false).await, 0);
    assert_eq!(asked(&mock), [json!([5, 999])]);
    assert_eq!(*mock.jikan_calls.lock(), [4, 404]);
    for edition in ["one", "two"] {
        let score = |key: &str| score_of(&env.db, &format!("{key} {edition}"));
        assert_eq!(score("dropped"), Some(None));
        assert_eq!(score("known"), Some(Some(77.0)));
        assert_eq!(score("mal dropped"), Some(None));
        assert_eq!(score("mal known"), Some(Some(84.7)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cycle_fetches_anilist_in_batches_and_mal_only_series_from_jikan() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    let base = serve_mock(mock.clone()).await;
    put_present(
        &env.db,
        &facts("dr stone", json!({"anilist": 98416, "mal": 103897})),
    );
    put_present(&env.db, &facts("aria", json!({"mal": 4})));
    put_present(&env.db, &facts("ghost", json!({"anilist": 999})));
    put_present(&env.db, &facts("unlinked", json!({})));
    for i in 0..60 {
        put_present(
            &env.db,
            &facts(&format!("bulk {i:02}"), json!({"anilist": 1000 + i})),
        );
    }

    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    let updated = fetcher.run_once(None, false).await;
    assert_eq!(updated, 62); // 61 AniList (not the unknown id) + 1 Jikan

    let bodies = mock.anilist_bodies.lock().clone();
    assert_eq!(bodies.len(), 2, "62 ids in batches of 50");
    let first: Vec<i64> = bodies[0]["variables"]["ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(first.len(), 50);
    assert!(first.windows(2).all(|w| w[0] < w[1]), "ids sorted");
    assert!(
        bodies[0]["query"]
            .as_str()
            .unwrap()
            .contains("media(id_in: $ids, type: MANGA)")
    );
    assert!(mock.user_agents.lock()[0].starts_with("mokuro-bunko/"));
    // The 429 was waited out and retried.
    assert_eq!(*mock.jikan_calls.lock(), vec![4, 4]);

    let rows = env.db.list_community_details().unwrap();
    let dr = rows.iter().find(|r| r.series_key == "dr stone").unwrap();
    assert_eq!(dr.score, Some(77.0));
    assert_eq!(dr.tags, vec![json!("Science")]);
    assert_eq!(dr.genres, vec![json!("Adventure")]);
    assert_eq!(dr.source, "anilist");
    let aria = rows.iter().find(|r| r.series_key == "aria").unwrap();
    assert_eq!((aria.score, aria.source.as_str()), (Some(84.7), "mal"));
    assert_eq!(aria.genres, vec![json!("Drama"), json!("School")]);
    assert!(!rows.iter().any(|r| r.series_key == "unlinked"));
    let ghost = rows.iter().find(|r| r.series_key == "ghost").unwrap();
    assert_eq!((ghost.score, ghost.tags.len()), (None, 0));

    // Everything is fresh now, the id AniList did not return too (0.5.2 kept retrying
    // it every cycle): the next sweep asks for nothing.
    assert_eq!(fetcher.run_once(None, false).await, 0);
    assert_eq!(mock.anilist_bodies.lock().len(), 2);
    assert_eq!(mock.jikan_calls.lock().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nudge_fetches_at_once_even_during_the_start_delay() {
    let env = Env::new(|_| {});
    let mock = Arc::new(Mock::default());
    let base = serve_mock(mock.clone()).await;
    put_present(&env.db, &facts("dr stone", json!({"anilist": 98416})));
    put_present(&env.db, &facts("other", json!({"anilist": 5})));
    // A fresh row would normally be skipped; a nudge ignores freshness.
    env.db
        .upsert_community_details(&bunko_db::CommunityDetails {
            series_key: "dr stone".into(),
            score: Some(1.0),
            source: "anilist".into(),
            fetched_at: bunko_library::isodate::iso_seconds_stamp(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64(),
            )
            .unwrap(),
            ..Default::default()
        })
        .unwrap();
    let fetcher = CommunityFetcher::new(env.db.clone(), settings(&base));
    fetcher.start();
    fetcher.request_fetch("dr stone");
    let db = env.db.clone();
    let got = wait_for(Duration::from_secs(5), || {
        db.list_community_details()
            .unwrap()
            .iter()
            .any(|r| r.series_key == "dr stone" && r.score == Some(77.0))
    })
    .await;
    assert!(got, "nudge not served");
    // Only the nudged series was fetched (the full sweep is still 1 h away).
    let ids: Vec<Value> = mock
        .anilist_bodies
        .lock()
        .iter()
        .map(|b| b["variables"]["ids"].clone())
        .collect();
    assert_eq!(ids, vec![json!([98416])]);
    fetcher.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_id_change_nudges_the_running_fetcher() {
    let mock = Arc::new(Mock::default());
    let base = serve_mock(mock.clone()).await;
    let env = Env::with(
        |c| c.catalog.enrich_community = true,
        Options {
            community: Some(settings(&base)),
            ..Options::default()
        },
    );
    let dir = env.series_dir("Dr Stone");
    write_cbz(&dir.join("v1.cbz"), 1);
    env.runtime.start();
    assert!(
        env.runtime.community().is_some(),
        "started with catalog.enabled && enrich_community"
    );
    let update =
        br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z","external_ids":{"anilist":98416}}"#;
    assert!(
        env.runtime
            .on_series_put("Dr Stone", update.to_vec(), Some("ed"))
            .await
            .unwrap()
    );
    let db = env.db.clone();
    assert!(
        wait_for(Duration::from_secs(5), || db
            .list_community_details()
            .unwrap()
            .iter()
            .any(|r| r.series_key == "dr stone"))
        .await,
        "the id change did not reach the fetcher"
    );
    // The same ids again: accepted, but no nudge (nothing changed).
    let before = mock.anilist_bodies.lock().len();
    assert!(
        env.runtime
            .on_series_put("Dr Stone", update.to_vec(), Some("ed"))
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mock.anilist_bodies.lock().len(), before);
    env.runtime.stop().await;
    assert!(env.runtime.community().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_fetcher_without_enrichment() {
    let env = Env::new(|c| c.catalog.enrich_community = false);
    env.runtime.start();
    assert!(env.runtime.community().is_none());
    env.runtime.stop().await;
}
