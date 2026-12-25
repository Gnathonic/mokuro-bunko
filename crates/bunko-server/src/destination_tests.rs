//! One table of `Destination` headers, asked of everything that reads one: authorization,
//! the queue-file guard, analytics, the path guard, the path-case rewrite, WebDAV and the
//! whole server. All of them must see the same path.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use crate::auth::{self, AnonymousAccess, AuthBackend, AuthUser, Grant, Identity};
use bunko_core::Role;
use bunko_core::reader_tree::Caller;
use http::{Method, StatusCode};
use std::path::Path;

const HOST: &str = "library.example.com:8080";

/// What the path names.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Names {
    /// A library file any editor may move something to.
    File,
    /// `catalog.json` or a series' `series.json`: Bunko's to write.
    Compiled,
    /// A generated queue file.
    Queue,
    /// The library's marker file.
    Marker,
    /// The caller's own correction.
    Correction,
    /// The caller's own tree, with the path in it.
    Own(&'static str),
}
use Names::*;

/// The path as sent, and what it means (`None`: refused).
const TABLE: &[(&str, Option<(&str, Names)>)] = &[
    (
        "/mokuro-reader/S/a%20b.zip",
        Some(("/mokuro-reader/S/a b.zip", File)),
    ),
    // Escaped, these belong to the name.
    (
        "/mokuro-reader/S/Vol%20%232.zip",
        Some(("/mokuro-reader/S/Vol #2.zip", File)),
    ),
    (
        "/mokuro-reader/S/Who%3F.zip",
        Some(("/mokuro-reader/S/Who?.zip", File)),
    ),
    (
        "/mokuro-reader/S/100%25.zip",
        Some(("/mokuro-reader/S/100%.zip", File)),
    ),
    (
        "/mokuro-reader/S/100%.zip",
        Some(("/mokuro-reader/S/100%.zip", File)),
    ),
    // Decoded once.
    (
        "/mokuro-reader/S/a%2523b.zip",
        Some(("/mokuro-reader/S/a%23b.zip", File)),
    ),
    (
        "/mokuro-reader/S/a%252Fb.zip",
        Some(("/mokuro-reader/S/a%2Fb.zip", File)),
    ),
    // Written as they are, they end the path.
    (
        "/mokuro-reader/S/V.zip?x=/../y",
        Some(("/mokuro-reader/S/V.zip", File)),
    ),
    (
        "/mokuro-reader/S/V.zip#/../y",
        Some(("/mokuro-reader/S/V.zip", File)),
    ),
    (
        "/mokuro-reader/S/V.zip#a?b",
        Some(("/mokuro-reader/S/V.zip", File)),
    ),
    (
        "/mokuro-reader/S/V.zip?u=http://library.example.com:8080/mokuro-reader/S/series.json",
        Some(("/mokuro-reader/S/V.zip", File)),
    ),
    // An escaped slash separates, as in a request's own path.
    (
        "/mokuro-reader/S%2Fslash.zip",
        Some(("/mokuro-reader/S/slash.zip", File)),
    ),
    // `://` inside a path starts no address.
    (
        "/mokuro-reader/S:%2F%2Fx.zip",
        Some(("/mokuro-reader/S://x.zip", File)),
    ),
    (
        "/mokuro-reader/S://x.zip",
        Some(("/mokuro-reader/S://x.zip", File)),
    ),
    (
        "/mokuro-reader/S%3A%2F%2Fmokuro-reader/x.zip",
        Some(("/mokuro-reader/S://mokuro-reader/x.zip", File)),
    ),
    (
        "/mokuro-reader/S/series.json",
        Some(("/mokuro-reader/S/series.json", Compiled)),
    ),
    (
        "/mokuro-reader/S%2Fseries.json",
        Some(("/mokuro-reader/S/series.json", Compiled)),
    ),
    (
        "/mokuro-reader/S/series.json?x",
        Some(("/mokuro-reader/S/series.json", Compiled)),
    ),
    (
        "/mokuro-reader/Who%3F/series.json",
        Some(("/mokuro-reader/Who?/series.json", Compiled)),
    ),
    (
        "/mokuro-reader/No%20%231/series.json",
        Some(("/mokuro-reader/No #1/series.json", Compiled)),
    ),
    (
        "/mokuro-reader/S:%2F%2Fseries.json",
        Some(("/mokuro-reader/S://series.json", Compiled)),
    ),
    (
        "/mokuro-reader/catalog.json",
        Some(("/mokuro-reader/catalog.json", Compiled)),
    ),
    (
        "/mokuro-reader/S/series.json%23.zip",
        Some(("/mokuro-reader/S/series.json#.zip", File)),
    ),
    (
        "/mokuro-reader/.mokuro-queue.json",
        Some(("/mokuro-reader/.mokuro-queue.json", Queue)),
    ),
    (
        "/mokuro-reader/Who%3F/.mokuro-series-queue.json",
        Some(("/mokuro-reader/Who?/.mokuro-series-queue.json", Queue)),
    ),
    (
        "/mokuro-reader/No%20%231/.mokuro-bunko.json",
        Some(("/mokuro-reader/No #1/.mokuro-bunko.json", Marker)),
    ),
    (
        "/mokuro-reader/S:%2F%2F.mokuro-bunko.json",
        Some(("/mokuro-reader/S://.mokuro-bunko.json", Marker)),
    ),
    (
        "/mokuro-reader/S/Vol%20%232.edit.mokuro",
        Some(("/mokuro-reader/S/Vol #2.edit.mokuro", Correction)),
    ),
    (
        "/mokuro-reader/S/100%25.edit.mokuro#x",
        Some(("/mokuro-reader/S/100%.edit.mokuro", Correction)),
    ),
    (
        "/mokuro-reader/goals.json",
        Some(("/mokuro-reader/goals.json", Own("goals.json"))),
    ),
    (
        "/mokuro-reader/goals.json?x",
        Some(("/mokuro-reader/goals.json", Own("goals.json"))),
    ),
    (
        "/mokuro-reader/goals.json%23.zip",
        Some(("/mokuro-reader/goals.json#.zip", File)),
    ),
    (
        "/mokuro-reader/history/d/x",
        Some(("/mokuro-reader/history/d/x", Own("history/d/x"))),
    ),
    (
        "/mokuro-reader/history%23.zip",
        Some(("/mokuro-reader/history#.zip", File)),
    ),
    ("/mokuro-reader/S/../x.zip", None),
    ("/mokuro-reader/S/%2e%2E/x.zip", None),
    ("/mokuro-reader/S/..%2Fx.zip", None),
    ("/mokuro-reader/S/..%5Cx.zip", None),
    ("/mokuro-reader/S/x%00.zip", None),
    ("/mokuro-reader/S/x%FF.zip", None),
    // Windows separates folders at a `\` too, and no name there has one.
    #[cfg(windows)]
    ("/mokuro-reader/S/.%5C/series.json", None),
    #[cfg(windows)]
    ("/mokuro-reader/S/.%5C/.mokuro-series-queue.json", None),
    #[cfg(windows)]
    ("/mokuro-reader/.%5C/.mokuro-queue.json", None),
    (
        "/mokuro-reader/S/a%5Cb.zip",
        if cfg!(windows) {
            None
        } else {
            Some(("/mokuro-reader/S/a\\b.zip", File))
        },
    ),
];

/// Headers that name nothing on this server, with the path the parser reads. WebDAV
/// answers them with 502.
const ELSEWHERE: &[(&str, &str)] = &[
    ("", ""),
    ("mokuro-reader/S/x.zip", "mokuro-reader/S/x.zip"),
    // An escaped address is none.
    (
        "http%3A%2F%2Flibrary.example.com:8080%2Fmokuro-reader%2FS%2Fx.zip",
        "http://library.example.com:8080/mokuro-reader/S/x.zip",
    ),
    (
        "http://library.example.net:8080/mokuro-reader/S/x.zip",
        "/mokuro-reader/S/x.zip",
    ),
    (
        "http://editor@library.example.com:8080/mokuro-reader/S/x.zip",
        "/mokuro-reader/S/x.zip",
    ),
];

/// Every row as a bare path and as a full address: `(header, meaning)`.
fn headers() -> impl Iterator<Item = (String, Option<(&'static str, Names)>)> {
    TABLE.iter().flat_map(|(raw, want)| {
        [raw.to_string(), format!("http://{HOST}{raw}")].map(|header| (header, *want))
    })
}

/// A name this system's disk can hold.
fn on_this_disk(path: &str) -> bool {
    !(cfg!(windows) && path.contains(['?', ':']))
}

struct NoAccounts;

impl AuthBackend for NoAccounts {
    fn resolve_token(&self, _: &str) -> Option<AuthUser> {
        None
    }
    fn check_password(&self, _: &str, _: &str) -> Option<AuthUser> {
        None
    }
    fn physical_exists(&self, _: &str, _: Option<Caller<'_>>) -> bool {
        false
    }
}

#[test]
fn the_shared_parser() {
    for (header, want) in headers() {
        assert_eq!(
            auth::paths::destination_path(&header).as_deref(),
            want.map(|(path, _)| path),
            "{header}"
        );
    }
    for (header, want) in [
        ("http://library.example.com", "/"),
        ("http://library.example.com?x=/mokuro-reader/S/V.zip", "/"),
        ("http://library.example.com#/mokuro-reader/S/V.zip", "/"),
    ]
    .iter()
    .chain(ELSEWHERE)
    {
        assert_eq!(
            auth::paths::destination_path(header).as_deref(),
            Some(*want),
            "{header}"
        );
    }
}

#[test]
fn the_path_guard() {
    for (header, want) in headers() {
        assert_eq!(
            crate::http::headers::destination_is_clean(&header),
            want.is_some(),
            "{header}"
        );
    }
}

#[test]
fn authorization() {
    let editor = Identity {
        user: Some(AuthUser {
            id: 1,
            username: "editor".into(),
            role: Role::Editor,
        }),
        ..Default::default()
    };
    let anon = AnonymousAccess {
        browse: true,
        download: true,
    };
    let decide = |method: &str, from: &str, header: &str| {
        auth::authorize_grant(
            &Method::from_bytes(method.as_bytes()).unwrap(),
            from,
            Some(header),
            &editor,
            anon,
            &NoAccounts,
        )
        .map_err(|d| d.status)
    };
    let refused = Err(StatusCode::FORBIDDEN);
    for (header, want) in headers() {
        let Some((path, names)) = want else {
            // No path to decide by: the path guard and WebDAV refuse the request.
            continue;
        };
        for method in ["MOVE", "COPY"] {
            let library = match names {
                Compiled | Correction => refused,
                Own(rel) if rel.starts_with("history/") => refused,
                File | Queue | Marker | Own(_) => Ok(Grant::Table),
            };
            assert_eq!(
                decide(method, "/mokuro-reader/S/from.zip", &header),
                library,
                "{method} of a library file to {header} ({path})"
            );
            let correction = match names {
                Correction => Ok(Grant::Personal),
                _ => refused,
            };
            assert_eq!(
                decide(method, "/mokuro-reader/S/V.edit.mokuro", &header),
                correction,
                "{method} of a correction to {header} ({path})"
            );
        }
    }
}

#[test]
fn the_queue_file_guard() {
    for (header, want) in headers() {
        let status = match want {
            Some((_, Queue)) => Some(StatusCode::METHOD_NOT_ALLOWED),
            Some((_, Marker)) => Some(StatusCode::FORBIDDEN),
            _ => None,
        };
        for method in ["MOVE", "COPY"] {
            let got = crate::ocr::queue_file::refusal(
                &Method::from_bytes(method.as_bytes()).unwrap(),
                "/mokuro-reader/S/from.zip",
                Some(&header),
            );
            assert_eq!(got.map(|r| r.status()), status, "{method} to {header}");
        }
    }
}

#[test]
fn analytics() {
    for (header, want) in headers() {
        let own = match want {
            Some((_, Own(rel))) => Some(rel),
            _ => None,
        };
        let mut map = http::HeaderMap::new();
        map.insert("destination", header.parse().unwrap());
        assert_eq!(
            crate::analytics::per_user_destination(&map).as_deref(),
            own,
            "{header}"
        );
    }
}

struct Env {
    _dir: tempfile::TempDir,
    storage: std::path::PathBuf,
    services: crate::app::Services,
    app: axum::Router,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        for folder in ["S", "No #1", "Who?", "S:/mokuro-reader"] {
            if on_this_disk(folder) {
                std::fs::create_dir_all(storage.join("library").join(folder)).unwrap();
            }
        }
        let mut config = bunko_core::Config::default();
        config.storage.base_path = storage.clone();
        config.ocr.autobench = false;
        let opts = crate::app::ServeOptions::default();
        let services = crate::app::Services::new(config, None, &opts).unwrap();
        services
            .db
            .create_user(
                "editor",
                "pass1234",
                Role::Editor,
                bunko_db::UserStatus::Active,
                "",
            )
            .unwrap();
        let app = crate::app::assemble(&services, &opts);
        Env {
            _dir: dir,
            storage,
            services,
            app,
        }
    }

    /// The file `path` names, on the disk.
    fn on_disk(&self, path: &str, names: Names) -> std::path::PathBuf {
        let rel = path.strip_prefix("/mokuro-reader/").unwrap();
        // `S://x`: the empty segment is none.
        let rel = rel.split('/').filter(|s| !s.is_empty());
        let base = match names {
            Correction => self.storage.join("users/editor/edits"),
            _ => self.storage.join("library"),
        };
        base.join(rel.collect::<std::path::PathBuf>())
    }

    /// Put the file to move in place: `(request path, its file)`.
    fn source(&self, names: Names, content: &str) -> (&'static str, std::path::PathBuf) {
        let path = match names {
            Correction => "/mokuro-reader/S/from.edit.mokuro",
            _ => "/mokuro-reader/S/from.zip",
        };
        let file = self.on_disk(path, names);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        (path, file)
    }

    fn request(path: &str, header: &str) -> http::Request<axum::body::Body> {
        use base64::Engine;
        let login = base64::engine::general_purpose::STANDARD.encode("editor:pass1234");
        http::Request::builder()
            .method("MOVE")
            .uri(path)
            .header("host", HOST)
            .header("authorization", format!("Basic {login}"))
            .header("destination", header)
            .body(axum::body::Body::empty())
            .unwrap()
    }
}

/// `from` went to `to`, with its content; `to` is taken away again.
fn assert_moved(from: &Path, to: &Path, content: &str, what: &str) {
    assert!(!from.exists(), "{what}: still at its old place");
    assert_eq!(
        std::fs::read_to_string(to).ok().as_deref(),
        Some(content),
        "{what}: not at {to:?}"
    );
    std::fs::remove_file(to).unwrap();
}

/// The rewrite to the spelling on disk hands on the same path.
#[tokio::test]
async fn the_path_case_rewrite() {
    let env = Env::new();
    let rewritten = |header: &str| {
        let (mut parts, _) = Env::request("/mokuro-reader/S/from.zip", header).into_parts();
        env.services.dav.path_case().rewrite_request(&mut parts);
        parts.headers["destination"].to_str().unwrap().to_string()
    };
    for (header, want) in headers() {
        let got = rewritten(&header);
        // A name on disk is found by its canonical spelling: empty segments go.
        let segments = |p: &str| {
            p.split('/')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("/")
        };
        assert_eq!(
            auth::paths::destination_path(&got).as_deref().map(segments),
            want.map(|(path, _)| segments(path)),
            "{header} became {got}"
        );
    }
    assert_eq!(
        rewritten("/mokuro-reader/NO%20%231/V%3F.zip?x#y"),
        "/mokuro-reader/No%20%231/V%3F.zip?x#y"
    );
    if on_this_disk("Who?") {
        assert_eq!(
            rewritten("http://library.example.com:8080/mokuro-reader/WHO%3F/series.json"),
            "http://library.example.com:8080/mokuro-reader/Who%3F/series.json"
        );
    }
}

/// WebDAV alone, with nothing in front of it that could refuse first.
#[tokio::test]
async fn webdav() {
    let env = Env::new();
    let send = async |path: &str, header: &str| {
        let mut ctx = bunko_dav::DavContext::anonymous(std::sync::Arc::new(bunko_dav::NoHooks));
        ctx.username = Some("editor".into());
        ctx.role = Role::Editor;
        let req = Env::request(path, header);
        env.services.dav.handle(req, ctx).await.status()
    };
    for (header, want) in headers() {
        let names = want.map_or(File, |(_, names)| names);
        if want.is_some_and(|(path, _)| !on_this_disk(path)) {
            continue;
        }
        let (path, from) = env.source(names, &header);
        let status = send(path, &header).await;
        match want {
            None => assert_eq!(status, StatusCode::BAD_REQUEST, "{header}"),
            Some((_, Own(_))) => assert_eq!(status, StatusCode::FORBIDDEN, "{header}"),
            // Refused before WebDAV; what it answers itself is not asked here.
            Some((_, Queue | Marker)) => {}
            Some((to, File | Compiled | Correction)) => {
                assert!(status.is_success(), "{header}: {status}");
                assert_moved(&from, &env.on_disk(to, names), &header, &header);
            }
        }
    }
    for (header, _) in ELSEWHERE {
        let (path, from) = env.source(File, header);
        assert_eq!(
            send(path, header).await,
            StatusCode::BAD_GATEWAY,
            "{header}"
        );
        assert_eq!(std::fs::read_to_string(&from).unwrap(), *header);
    }
}

#[tokio::test]
async fn the_whole_server() {
    use tower::ServiceExt;
    let env = Env::new();
    let send = async |path: &str, header: &str| {
        let req = Env::request(path, header);
        env.app.clone().oneshot(req).await.unwrap().status()
    };
    for (header, want) in headers() {
        let names = want.map_or(File, |(_, names)| names);
        let (path, from) = env.source(names, &header);
        let status = send(path, &header).await;
        let refused = match want {
            None => StatusCode::BAD_REQUEST,
            Some((_, Queue)) => StatusCode::METHOD_NOT_ALLOWED,
            Some((_, Compiled | Marker | Own(_))) => StatusCode::FORBIDDEN,
            Some((to, File | Correction)) => {
                if on_this_disk(to) {
                    assert!(status.is_success(), "{header}: {status}");
                    assert_moved(&from, &env.on_disk(to, names), &header, &header);
                }
                continue;
            }
        };
        assert_eq!(status, refused, "{header}");
        assert_eq!(std::fs::read_to_string(&from).unwrap(), header);
    }
    for (header, _) in ELSEWHERE {
        let (path, from) = env.source(File, header);
        assert_eq!(
            send(path, header).await,
            StatusCode::BAD_GATEWAY,
            "{header}"
        );
        assert_eq!(std::fs::read_to_string(&from).unwrap(), *header);
    }
}
