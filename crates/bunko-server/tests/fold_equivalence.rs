//! Sidecar names rule 2 through the whole server: a crafted spelling decides exactly as
//! its canonical twin. Every request on a crafted name (`Q.ed\u{200B}it.edit.cbz`,
//! `STRASSE.mokuro`, `V.EDIT.mokuro`, ...) gets the same status, and leaves the same
//! listing as each account sees it (names compared by their fold), as the same request on
//! the twin (`Q.edit.edit.cbz`, `Straße.mokuro`, `V.edit.mokuro`) in a library set up the
//! same way: for the volume's uploader, another uploader, an editor or admin and a
//! registered reader; PUT, GET, MKCOL, COPY, DELETE and MOVE; on a local library and on
//! a cloud one (the fake Drive). This replaces the either-fold era's `ambiguous-name`
//! refusals: with one fold there is nothing left for two folds to disagree about.
//!
//! The one refusal kept is stateless hygiene: a new name whose volume-file suffix only
//! its fold shows (`V.mo\u{212A}uro`, `V.cb\u{200B}z`) is created by nobody, and one
//! already listed is never refused.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::names::fold_name;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_remote::fake::FakeBackend;
use bunko_server::app::{ServeOptions, Services, assemble, start_library_services};
use http::Request;
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";

/// `(the archives the volume's uploader puts first, the crafted name, its canonical
/// twin)`: every leak shape of the either-fold era.
const CASES: [(&[&str], &str, &str); 19] = [
    // A reserved-layer hider: refused beside its volume, handed up when listed first.
    (
        &["Q.edit.cbz"],
        "Q.ed\u{200B}it.edit.cbz",
        "Q.edit.edit.cbz",
    ),
    (
        &["Q.curated.cbz"],
        "Q.cura\u{200B}ted.curated.cbz",
        "Q.curated.curated.cbz",
    ),
    (
        &["V.edit.cbz"],
        "V.ed\u{131}t.curated.cbz",
        "V.edit.curated.cbz",
    ),
    (
        &["Q.curated.cbz"],
        "Q.cura\u{200B}ted.edit.cbz",
        "Q.curated.edit.cbz",
    ),
    (&["X.cbz"], "X\u{200B}.curated.cbz", "X.curated.cbz"),
    (&["X.cbz"], "X.ed\u{200B}it.cbz", "X.edit.cbz"),
    // Nearest stem (OWN-1) and the decimal volume's primary (R4).
    (&["X.5.cbz"], "X\u{200B}.cbz", "X.cbz"),
    (
        &["\u{39F}\u{394}\u{39F}\u{3A3}.cbz"],
        "\u{39F}\u{394}\u{39F}\u{3C2}.gcv.cbz",
        "\u{39F}\u{394}\u{39F}\u{3A3}.gcv.cbz",
    ),
    (
        &["Caf\u{e9}.cbz"],
        "Cafe\u{301}.gcv.cbz",
        "Caf\u{e9}.gcv.cbz",
    ),
    (
        &["Stra\u{df}e.cbz"],
        "STRASSE.curated.cbz",
        "Stra\u{df}e.curated.cbz",
    ),
    // A volume's files in a spelling only the fold joins with its stem.
    (&["Stra\u{df}e.cbz"], "STRASSE.mokuro", "Stra\u{df}e.mokuro"),
    (&["Vol1.cbz"], "Vol\u{200B}1.webp", "Vol1.webp"),
    // Miscased and padded layer ids: the layer itself.
    (&["V.cbz"], "V.EDIT.mokuro", "V.edit.mokuro"),
    (&["V.cbz"], "V.ed\u{200B}it.mokuro", "V.edit.mokuro"),
    (&["V.cbz"], "V.ed\u{131}t.mokuro", "V.edit.mokuro"),
    (&["X.cbz"], "X.cura\u{200B}ted.mokuro", "X.curated.mokuro"),
    // A name with a `:` in it, and one that a cloud library shows with a mark.
    (
        &["Re:Zero 1.cbz"],
        "RE:ZERO 1.ed\u{131}t.mokuro",
        "Re:Zero 1.edit.mokuro",
    ),
    (
        &["Ranma 1\u{241B}\u{FF0F}2.cbz"],
        "RANMA 1\u{241B}\u{FF0F}2.curated.cbz",
        "Ranma 1\u{241B}\u{FF0F}2.curated.cbz",
    ),
    (
        &["Ranma 1\u{241B}\u{FF0F}2.cbz"],
        "Ranma 1\u{200B}\u{241B}\u{FF0F}2.EDIT.mokuro",
        "Ranma 1\u{241B}\u{FF0F}2.edit.mokuro",
    ),
];

/// A request path as a client sends it: spaces and every non-ASCII byte
/// percent-encoded.
fn enc(path: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ');
    percent_encoding::utf8_percent_encode(path, SET).to_string()
}

fn basic(user: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"))
    )
}

/// A `.cbz` of `pages` small PNG pages (real images: the cover loop decodes them).
fn cbz(pages: usize) -> Vec<u8> {
    use std::io::Write as _;
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        let img = image::RgbImage::from_fn(24, 32, |x, y| {
            image::Rgb([(x * 9) as u8, (y * 7) as u8, (i * 40) as u8])
        });
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        z.start_file(format!("{:03}.png", i + 1), opts).unwrap();
        z.write_all(&png).unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// A `.cbz` whose only page is no picture: Bunko makes no cover for it.
fn no_cover() -> Vec<u8> {
    use std::io::Write as _;
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    z.start_file("001.png", opts).unwrap();
    z.write_all(b"not a picture").unwrap();
    z.finish().unwrap().into_inner()
}

/// One server, its library local or on the fake Drive. `admin` is the account that
/// controls everything (an editor on the local library, the admin on the cloud one);
/// `reader` a registered account.
struct Env {
    _dir: tempfile::TempDir,
    // Kept open: the cloud store closes with it.
    _services: Services,
    app: Router,
    admin: &'static str,
    stop: CancellationToken,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Env {
    async fn new(cloud: bool) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let storage: PathBuf = dir.path().join("storage");
        let mut config = Config::default();
        config.storage.base_path = storage.clone();
        config.ocr.autobench = false;
        config.catalog.enrich_community = false;
        if cloud {
            let fake = Arc::new(FakeBackend::drive_like());
            // A shared folder, made in the cloud: nobody owns it.
            fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
            fake.reader_put(&format!("{ROOT}/S/notes.txt"), b"shared");
            fake.reader_put(&format!("{ROOT}/Elsewhere/notes.txt"), b"shared");
            fn tune(c: &mut bunko_remote::RemoteStoreConfig) {
                c.lease = false;
                c.retry_base = Duration::from_millis(50);
            }
            bunko_server::storage::testing::register_tuned(&storage, fake, Some(tune));
            config.storage.library.backend = LibraryBackend::GDrive;
            config.storage.library.progress_user = Some("owner".into());
            config.server.serve_readers = true;
        } else {
            config.ocr.local_processing = false;
            // A shared folder, made by hand: nobody owns it.
            std::fs::create_dir_all(storage.join("library/S")).unwrap();
            std::fs::create_dir_all(storage.join("library/Elsewhere")).unwrap();
        }
        // Six accounts for each of many servers: at the real cost the hashes alone take
        // most of a minute.
        let opts = ServeOptions {
            bcrypt_cost: Some(4),
            ..Default::default()
        };
        let services = Services::new(config, None, &opts).unwrap();
        let admin = if cloud { "boss" } else { "editor" };
        for (name, role) in [
            ("alice", Role::Uploader),
            ("bob", Role::Uploader),
            ("editor", Role::Editor),
            ("boss", Role::Admin),
            ("owner", Role::Registered),
            ("reader", Role::Registered),
        ] {
            services
                .db
                .create_user(name, "pass1234", role, UserStatus::Active, "")
                .unwrap();
        }
        if let Some(storage) = services.storage.clone() {
            let steady =
                tokio::task::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
                    .await
                    .unwrap();
            assert!(steady, "the first sync finishes");
        }
        let stop = CancellationToken::new();
        let _running = start_library_services(&services, stop.clone());
        let app = assemble(&services, &opts);
        Env {
            _dir: dir,
            _services: services,
            app,
            admin,
            stop,
        }
    }

    async fn send(
        &self,
        user: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (u16, Vec<u8>) {
        // The cover worker holds a volume's cover for the moment it looks at the volume.
        let t0 = std::time::Instant::now();
        loop {
            let answer = self.send_once(user, method, path, headers, &body).await;
            if answer.0 != 423 || t0.elapsed() > Duration::from_secs(10) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn send_once(
        &self,
        user: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut b = Request::builder()
            .method(method)
            .uri(enc(path))
            .header("host", "localhost:8080")
            .header("authorization", basic(user))
            .header("content-length", body.len().to_string());
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let resp = self
            .app
            .clone()
            .oneshot(b.body(Body::from(body.to_vec())).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// The names `user` sees in `S/` (the library's, and its own corrections beside
    /// them), each folded. What the server writes on its own time is left out: covers
    /// and the staging file of one being written (`<cover>.webp.tmp`), but for `keep`
    /// (the name a script is about), and the compiled `series.json` and queue file.
    async fn listing(&self, user: &str, keep: &str) -> BTreeSet<String> {
        let (status, body) = self
            .send(
                user,
                "PROPFIND",
                "/mokuro-reader/S/",
                &[("depth", "1")],
                vec![],
            )
            .await;
        assert_eq!(status, 207, "{user} PROPFIND");
        let text = String::from_utf8(body).unwrap();
        text.split("<D:href>")
            .skip(1)
            .filter_map(|rest| rest.split_once("</D:href>").map(|(href, _)| href))
            .filter_map(|href| href.strip_prefix("/mokuro-reader/S/"))
            .filter(|name| !name.is_empty())
            .map(|name| {
                let name = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
                fold_name(name.trim_end_matches('/'))
            })
            .filter(|name| {
                !(name.ends_with(".webp") || name.ends_with(".webp.tmp"))
                    || *name == fold_name(keep)
            })
            // What the compiler writes on its own time (a cloud library's own copies), and
            // the mark of a volume without a cover.
            .filter(|name| !name.ends_with(".nocover"))
            .filter(|name| {
                !["series.json", ".mokuro-series-queue.json"]
                    .iter()
                    .any(|fixed| bunko_core::names::is_fixed_name(name, fixed))
            })
            .collect()
    }
}

/// What a request left: its status and, for a refused write, its reason code.
fn outcome(status: u16, body: &[u8]) -> (u16, Option<String>) {
    let reason = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["reason"].as_str().map(str::to_string));
    (status, reason)
}

/// The same script on one library, with `target` the name every request is about. Each
/// step's outcome, and the listings after it, in order.
async fn script(cloud: bool, archives: &[&str], target: &str) -> Vec<String> {
    let env = Env::new(cloud).await;
    let admin = env.admin;
    let at = |name: &str| format!("/mokuro-reader/S/{name}");
    let mut log = Vec::new();
    for archive in archives {
        // Bunko's own cover would come at some moment of a script about a cover.
        let volume = if fold_name(target).ends_with(".webp") {
            no_cover()
        } else {
            cbz(1)
        };
        let (status, body) = env.send("alice", "PUT", &at(archive), &[], volume).await;
        assert_eq!(
            status,
            201,
            "alice PUT {archive:?}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let is_archive = fold_name(target).ends_with(".cbz");
    let body = |user: &str| {
        if is_archive {
            cbz(2)
        } else {
            format!(r#"{{"pages":[],"by":"{user}"}}"#).into_bytes()
        }
    };
    let users = ["bob", "reader", "alice", admin];
    for user in users {
        let (status, b) = env.send(user, "PUT", &at(target), &[], body(user)).await;
        log.push(format!("{user} PUT: {:?}", outcome(status, &b)));
    }
    for user in users {
        let (status, b) = env.send(user, "GET", &at(target), &[], vec![]).await;
        let got = (status == 200).then(|| {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            b.hash(&mut h);
            h.finish()
        });
        log.push(format!("{user} GET: {status} {got:?}"));
    }
    for user in ["alice", "bob", "reader", "editor", "boss"] {
        log.push(format!("{user} sees {:?}", env.listing(user, target).await));
    }
    let (status, b) = env.send(admin, "MKCOL", &at(target), &[], vec![]).await;
    log.push(format!("{admin} MKCOL: {:?}", outcome(status, &b)));
    let to = format!("http://localhost:8080{}", enc(&at(target)));
    for user in ["bob", "alice", admin] {
        let (status, b) = env
            .send(
                user,
                "COPY",
                &at(archives[0]),
                &[("destination", to.as_str())],
                vec![],
            )
            .await;
        log.push(format!("{user} COPY onto: {:?}", outcome(status, &b)));
    }
    for user in users {
        let (status, b) = env.send(user, "DELETE", &at(target), &[], vec![]).await;
        log.push(format!("{user} DELETE: {:?}", outcome(status, &b)));
    }
    for user in ["alice", "bob", "reader", "editor", "boss"] {
        log.push(format!("{user} sees {:?}", env.listing(user, target).await));
    }
    // Written again, then moved away and back.
    let (status, b) = env.send(admin, "PUT", &at(target), &[], body(admin)).await;
    log.push(format!("{admin} PUT again: {:?}", outcome(status, &b)));
    let away = format!(
        "http://localhost:8080{}",
        enc("/mokuro-reader/Elsewhere/moved")
    );
    for user in ["bob", admin] {
        let (status, b) = env
            .send(
                user,
                "MOVE",
                &at(target),
                &[("destination", away.as_str())],
                vec![],
            )
            .await;
        log.push(format!("{user} MOVE away: {:?}", outcome(status, &b)));
    }
    let (status, b) = env
        .send(
            admin,
            "MOVE",
            "/mokuro-reader/Elsewhere/moved",
            &[("destination", to.as_str())],
            vec![],
        )
        .await;
    log.push(format!("{admin} MOVE back: {:?}", outcome(status, &b)));
    for user in ["alice", "bob", "reader", "editor", "boss"] {
        log.push(format!("{user} sees {:?}", env.listing(user, target).await));
    }
    log
}

async fn crafted_names_behave_as_their_fold(cloud: bool) {
    for (archives, crafted, canonical) in CASES {
        assert_eq!(fold_name(crafted), fold_name(canonical), "{crafted:?}");
        if !cloud && cfg!(windows) && crafted.contains(':') {
            continue; // no file on a Windows disk has this name
        }
        let got = script(cloud, archives, crafted).await;
        let want = script(cloud, archives, canonical).await;
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(
                g,
                w,
                "{}\nstep {i}: {crafted:?} beside {archives:?} decides otherwise than {canonical:?}",
                got.iter()
                    .zip(&want)
                    .take(i + 1)
                    .map(|(g, w)| format!("  {g}\n  {w}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            assert_eq!(
                g, w,
                "step {i}: {crafted:?} beside {archives:?} decides otherwise than {canonical:?}"
            );
        }
        assert_eq!(got.len(), want.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafted_names_behave_as_their_fold_on_a_local_library() {
    crafted_names_behave_as_their_fold(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafted_names_behave_as_their_fold_on_a_cloud_library() {
    crafted_names_behave_as_their_fold(true).await;
}

/// A name that is shown with a mark belongs to its account in every spelling of it, as a
/// series and as a volume: a mark goes by the fold as well, so the spelling without it is
/// no name Bunko shows (400).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_marked_name_is_one_entry_in_every_spelling() {
    let env = Env::new(true).await;
    let put = async |user: &str, name: &str| {
        let at = format!("/mokuro-reader/S/{name}");
        let body = if name.ends_with(".cbz") {
            cbz(1)
        } else {
            br#"{"pages":[]}"#.to_vec()
        };
        env.send(user, "PUT", &at, &[], body).await.0
    };
    for (owned, other) in [
        ("D: Gray", "D\u{200B}: Gray"),
        ("E: Gray", "\u{200B}E: Gray"),
        ("K: Movie", "\u{212A}: Movie"),
        ("S: Two", "\u{17F}: Two"),
        ("I: One", "\u{131}: One"),
    ] {
        let shown = |name: &str| name.replace(':', "\u{241B}\u{FF1A}");
        let mkcol = async |user: &str, name: &str| {
            let at = format!("/mokuro-reader/{name}");
            env.send(user, "MKCOL", &at, &[], vec![]).await.0
        };
        assert_eq!(mkcol("alice", &shown(owned)).await, 201, "{owned:?}");
        assert_eq!(mkcol("bob", &shown(other)).await, 403, "{other:?}");
        assert_eq!(mkcol("bob", other).await, 400, "{other:?}");
        let vol = shown(owned);
        assert_eq!(put("alice", &format!("{vol} 1.cbz")).await, 201);
        for suffix in ["mokuro", "webp"] {
            let name = format!("{} 1.{suffix}", shown(other));
            assert_eq!(put("bob", &name).await, 403, "{name:?}");
            let name = format!("{other} 1.{suffix}");
            assert_eq!(put("bob", &name).await, 400, "{name:?}");
        }
    }
    // A dot before the name changes nothing about its mark, so an upload can be staged.
    for name in ["X\u{241B}\u{FF1A} 1.cbz", ".X\u{241B}\u{FF1A} 1.cbz"] {
        assert_eq!(put("alice", name).await, 201, "{name:?}");
        let to = format!(
            "http://localhost:8080{}",
            enc("/mokuro-reader/S/.Y\u{241B}\u{FF1A} 1.cbz")
        );
        let from = format!("/mokuro-reader/S/{name}");
        let to = [("destination", to.as_str())];
        let (status, _) = env.send("boss", "COPY", &from, &to, vec![]).await;
        assert!(matches!(status, 201 | 204), "{name:?}: {status}");
    }
}

/// The stateless hygiene refusal: a name whose volume-file suffix only its fold shows is
/// created by nobody (409), its volume listed or not; one already listed (made by hand,
/// or before 0.8) is read and replaced as any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suffix_only_the_fold_shows_is_never_created() {
    let env = Env::new(false).await;
    let (status, _) = env
        .send("alice", "PUT", "/mokuro-reader/S/W.cbz", &[], cbz(1))
        .await;
    assert_eq!(status, 201);
    // `W.cb\u{200B}z` is the listed `W.cbz` (one entry): a write of it replaces it.
    let (status, _) = env
        .send(
            "alice",
            "PUT",
            "/mokuro-reader/S/W.cb\u{200B}z",
            &[],
            cbz(2),
        )
        .await;
    assert_eq!(status, 204);
    for name in [
        "N.cb\u{200B}z",
        "N.cbz\u{200B}",
        "W.mo\u{212A}uro",
        "N.mo\u{212A}uro",
    ] {
        let path = format!("/mokuro-reader/S/{name}");
        let body = if fold_name(name).ends_with(".cbz") {
            cbz(1)
        } else {
            b"{}".to_vec()
        };
        for user in ["alice", "editor"] {
            let (status, body) = env.send(user, "PUT", &path, &[], body.clone()).await;
            assert_eq!(
                outcome(status, &body),
                (409, Some("unsupported-name".to_string())),
                "{user} PUT {name:?}"
            );
        }
        let (status, _) = env.send("editor", "MKCOL", &path, &[], vec![]).await;
        assert_eq!(status, 409, "MKCOL {name:?}");
    }
    // Listed already: never refused.
    let dir = env._dir.path().join("storage/library/S");
    std::fs::write(dir.join("W.mo\u{212A}uro"), b"{}").unwrap();
    let (status, _) = env
        .send(
            "alice",
            "PUT",
            "/mokuro-reader/S/W.mo\u{212A}uro",
            &[],
            br#"{"pages":[]}"#.to_vec(),
        )
        .await;
    assert_eq!(status, 204);
    let (status, body) = env
        .send("reader", "GET", "/mokuro-reader/S/W.mokuro", &[], vec![])
        .await;
    assert_eq!((status, body), (200, br#"{"pages":[]}"#.to_vec()));
}

/// `(the base volume another uploader puts, the crafted nested archive, its canonical
/// twin)`: the archive names of the either-fold era's leaks, nested under a volume.
const NESTED: [(&str, &str, &str); 8] = [
    ("Q.edit.cbz", "Q.ed\u{200B}it.edit.cbz", "Q.edit.edit.cbz"),
    (
        "Q.curated.cbz",
        "Q.cura\u{200B}ted.curated.cbz",
        "Q.curated.curated.cbz",
    ),
    (
        "Q.curated.cbz",
        "Q.cura\u{200B}ted.edit.cbz",
        "Q.curated.edit.cbz",
    ),
    ("Caf\u{e9}.cbz", "Cafe\u{301}.gcv.cbz", "Caf\u{e9}.gcv.cbz"),
    (
        "Stra\u{df}e.cbz",
        "STRASSE.curated.cbz",
        "Stra\u{df}e.curated.cbz",
    ),
    ("X.cbz", "X\u{200B}.curated.cbz", "X.curated.cbz"),
    (
        "V.edit.cbz",
        "V.ed\u{131}t.curated.cbz",
        "V.edit.curated.cbz",
    ),
    ("V.cbz", "V.ed\u{131}t.cbz", "V.edit.cbz"),
];

fn stem(archive: &str) -> &str {
    bunko_core::sidecar_names::cbz_stem(archive).unwrap()
}

/// What `user` reads at `name` in `S/`: the status, and whose body it is.
async fn read_as(env: &Env, user: &str, name: &str) -> String {
    let (status, body) = env
        .send(
            user,
            "GET",
            &format!("/mokuro-reader/S/{name}"),
            &[],
            vec![],
        )
        .await;
    let by = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["by"].as_str().map(str::to_string));
    format!("{status} {by:?}")
}

/// Two uploaders in a shared series: bob puts the volume `base`, alice the nested
/// archive `nested`, in that order or the other (`nested_first`). Then each pushes the
/// volume files and layers of the other's and its own, replaces and finally deletes.
/// Each step's outcome, what each reads, and the listings, in order. Checks as it goes
/// that bob, the base volume's uploader, keeps it: its upload, its layers and its
/// replacement are never refused, alice can neither replace nor delete it nor write
/// its files, and what bob wrote is what everyone reads (nothing captured).
async fn uploaders(cloud: bool, base: &str, nested: &str, nested_first: bool) -> Vec<String> {
    let env = Env::new(cloud).await;
    let at = |name: &str| format!("/mokuro-reader/S/{name}");
    let layer = |user: &str| format!(r#"{{"pages":[],"by":"{user}"}}"#).into_bytes();
    let mut log = Vec::new();
    let (b, n) = (stem(base), stem(nested));
    let put_base = async |log: &mut Vec<String>| {
        let (status, body) = env.send("bob", "PUT", &at(base), &[], cbz(1)).await;
        assert_eq!(
            status,
            201,
            "bob's volume {base:?} is never refused: {}",
            String::from_utf8_lossy(&body)
        );
        log.push(format!("bob PUT base: {:?}", outcome(status, &body)));
    };
    let put_nested = async |log: &mut Vec<String>| {
        let (status, body) = env.send("alice", "PUT", &at(nested), &[], cbz(2)).await;
        log.push(format!("alice PUT nested: {:?}", outcome(status, &body)));
    };
    if nested_first {
        put_nested(&mut log).await;
        put_base(&mut log).await;
    } else {
        put_base(&mut log).await;
        put_nested(&mut log).await;
    }
    // bob's volume files and layers: accepted, and read as bob's by everyone they are
    // shared with.
    for suffix in [".mokuro", ".curated.mokuro", ".edit.mokuro"] {
        let name = format!("{b}{suffix}");
        let (status, body) = env.send("bob", "PUT", &at(&name), &[], layer("bob")).await;
        assert!(
            (200..300).contains(&status),
            "bob's {name:?} beside {nested:?} ({}): {status} {}",
            if nested_first {
                "nested first"
            } else {
                "base first"
            },
            String::from_utf8_lossy(&body)
        );
        log.push(format!("bob PUT {suffix}: {:?}", outcome(status, &body)));
        let got = read_as(&env, "bob", &name).await;
        assert_eq!(got, "200 Some(\"bob\")", "bob reads his {name:?}");
        log.push(format!("bob GET {suffix}: {got}"));
    }
    // alice can take none of it.
    for suffix in [".mokuro", ".curated.mokuro"] {
        let name = format!("{b}{suffix}");
        let (status, body) = env
            .send("alice", "PUT", &at(&name), &[], layer("alice"))
            .await;
        assert_eq!(status, 403, "alice writes no {name:?} of bob's");
        log.push(format!(
            "alice PUT {suffix} of base: {:?}",
            outcome(status, &body)
        ));
        let got = read_as(&env, "reader", &name).await;
        assert_eq!(got, "200 Some(\"bob\")", "{name:?} stays bob's");
        log.push(format!("reader GET {suffix} of base: {got}"));
    }
    // alice's own correction of bob's volume is hers alone (or, where the nested
    // archive's primary takes that name, nothing of hers).
    let edit = format!("{b}.edit.mokuro");
    let (status, body) = env
        .send("alice", "PUT", &at(&edit), &[], layer("alice"))
        .await;
    log.push(format!(
        "alice PUT .edit of base: {:?}",
        outcome(status, &body)
    ));
    assert_eq!(read_as(&env, "bob", &edit).await, "200 Some(\"bob\")");
    log.push(format!(
        "alice GET .edit of base: {}",
        read_as(&env, "alice", &edit).await
    ));
    for (what, target) in [
        ("base", base.to_string()),
        ("primary", format!("{b}.mokuro")),
    ] {
        let (status, body) = env.send("alice", "PUT", &at(&target), &[], cbz(3)).await;
        assert_eq!(status, 403, "alice replaces no {target:?}");
        log.push(format!(
            "alice replace {what}: {:?}",
            outcome(status, &body)
        ));
        let (status, body) = env.send("alice", "DELETE", &at(&target), &[], vec![]).await;
        assert_eq!(status, 403, "alice deletes no {target:?}");
        log.push(format!("alice DELETE {what}: {:?}", outcome(status, &body)));
    }
    // The nested archive's own files: as its canonical twin's.
    for (user, suffix) in [
        ("alice", ".mokuro"),
        ("alice", ".gcv.mokuro"),
        ("bob", ".mokuro"),
    ] {
        let name = format!("{n}{suffix}");
        let (status, body) = env.send(user, "PUT", &at(&name), &[], layer(user)).await;
        log.push(format!(
            "{user} PUT nested{suffix}: {:?}",
            outcome(status, &body)
        ));
        log.push(format!(
            "reader GET nested{suffix}: {}",
            read_as(&env, "reader", &name).await
        ));
    }
    let (status, body) = env.send("alice", "PUT", &at(nested), &[], cbz(4)).await;
    log.push(format!(
        "alice replace nested: {:?}",
        outcome(status, &body)
    ));
    for user in ["alice", "bob", "reader"] {
        log.push(format!("{user} sees {:?}", env.listing(user, base).await));
    }
    // bob keeps control of his volume: replaced, then deleted with its files.
    let (status, body) = env.send("bob", "PUT", &at(base), &[], cbz(5)).await;
    assert_eq!(
        status,
        204,
        "bob replaces his {base:?}: {}",
        String::from_utf8_lossy(&body)
    );
    log.push(format!("bob replace base: {:?}", outcome(status, &body)));
    let (status, body) = env.send("bob", "DELETE", &at(base), &[], vec![]).await;
    assert_eq!(
        status,
        204,
        "bob deletes his {base:?}: {}",
        String::from_utf8_lossy(&body)
    );
    log.push(format!("bob DELETE base: {:?}", outcome(status, &body)));
    let (status, body) = env.send("alice", "DELETE", &at(nested), &[], vec![]).await;
    log.push(format!("alice DELETE nested: {:?}", outcome(status, &body)));
    for user in ["alice", "bob", "reader"] {
        log.push(format!("{user} sees {:?}", env.listing(user, base).await));
    }
    log
}

async fn uploaders_in_a_shared_series(cloud: bool) {
    for (base, crafted, canonical) in NESTED {
        assert_eq!(fold_name(crafted), fold_name(canonical), "{crafted:?}");
        for nested_first in [true, false] {
            let got = uploaders(cloud, base, crafted, nested_first).await;
            let want = uploaders(cloud, base, canonical, nested_first).await;
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert_eq!(
                    g, w,
                    "step {i}: {crafted:?} beside {base:?} (nested first: {nested_first}) \
                     decides otherwise than {canonical:?}\n{got:#?}\n{want:#?}"
                );
            }
            assert_eq!(got.len(), want.len());
        }
    }
}

/// The leak shapes by two uploaders in one shared series, in both upload orders: every
/// step decides as for the canonical twin, and the base volume's uploader keeps it, its
/// layers included (never accepted and then refused its own layers, nothing captured).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploaders_in_a_shared_series_on_a_local_library() {
    uploaders_in_a_shared_series(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploaders_in_a_shared_series_on_a_cloud_library() {
    uploaders_in_a_shared_series(true).await;
}
