//! What the window shows and what it hands to the system browser.
//!
//! Only the control channel's own origin loads in the window (the origin of the last
//! address the tray gave, or of the last hand-over, [`Nav::Rehome`]). A link or a
//! new-window request to any other web address (a Google or Microsoft sign-in, MEGA,
//! documentation, Mokuro Reader, the web admin page) goes to the system browser:
//! Google refuses sign-ins in embedded views, and the window is not a browser.
//! Everything else (`file:`, `data:`, `javascript:`, ...) is refused.

use std::fmt;
use std::path::{Path, PathBuf};
use url::{Host, Url};

/// The longest address accepted on standard input (a sign-in address is ~120 bytes).
const MAX_LEN: usize = 4096;

/// Why a start address was refused (never includes the address: it carries a code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BadUrl {
    Empty,
    TooLong,
    Unparsable,
    NotHttp,
    NotLoopback,
    NoPort,
    Credentials,
    NotAnAppPage,
}

impl fmt::Display for BadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BadUrl::Empty => "no address",
            BadUrl::TooLong => "the address is too long",
            BadUrl::Unparsable => "not a web address",
            BadUrl::NotHttp => "not http",
            BadUrl::NotLoopback => "not 127.0.0.1 or [::1]",
            BadUrl::NoPort => "no port",
            BadUrl::Credentials => "a user name or password in the address",
            BadUrl::NotAnAppPage => "not a page under /app/",
        })
    }
}

impl std::error::Error for BadUrl {}

/// A page of a control channel the window may open: `http`, `127.0.0.1` or `[::1]`,
/// an explicit port, a path under `/app/`, no user name or password.
pub fn start_url(line: &str) -> Result<Url, BadUrl> {
    let line = line.trim_end_matches(['\r', '\n']).trim();
    if line.is_empty() {
        return Err(BadUrl::Empty);
    }
    if line.len() > MAX_LEN {
        return Err(BadUrl::TooLong);
    }
    let url = Url::parse(line).map_err(|_| BadUrl::Unparsable)?;
    if url.scheme() != "http" {
        return Err(BadUrl::NotHttp);
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() && ip.octets() == [127, 0, 0, 1] => {}
        Some(Host::Ipv6(ip)) if ip.is_loopback() => {}
        _ => return Err(BadUrl::NotLoopback),
    }
    // `Url::port` is None for a missing port and for http's default 80; the control
    // channel always has an ephemeral one.
    if url.port().is_none() {
        return Err(BadUrl::NoPort);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(BadUrl::Credentials);
    }
    if !url.path().starts_with("/app/") {
        return Err(BadUrl::NotAnAppPage);
    }
    Ok(url)
}

/// The control channel's origin: what loads in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    host: Host<String>,
    port: u16,
}

impl Origin {
    /// The origin of a [`start_url`].
    pub fn of(start: &Url) -> Origin {
        Origin {
            host: start
                .host()
                .map(|h| h.to_owned())
                .unwrap_or(Host::Domain(String::new())),
            port: start.port().unwrap_or(0),
        }
    }

    fn is(&self, url: &Url) -> bool {
        url.scheme() == "http"
            && url.host().map(|h| h.to_owned()).as_ref() == Some(&self.host)
            && url.port() == Some(self.port)
    }
}

/// `http://127.0.0.1:4100` (no path: never a code).
impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http://{}:{}", self.host, self.port)
    }
}

/// What to do with an address the page navigates to or asks a new window for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nav {
    /// The control channel's own page: show it in the window.
    Show,
    /// The sign-in page of another control channel of this computer (a hand-over,
    /// [`is_hand_over`]): show it, and its origin becomes the window's home.
    Rehome(Origin),
    /// Another site: the system browser shows it (the address, normalised).
    Browser(String),
    /// Nothing: not a web page the window or the browser should open.
    Refuse,
}

/// The sign-in address of a control channel: exactly what the tray may give on
/// standard input ([`start_url`]: `http`, 127.0.0.1 or `[::1]`, an explicit port, no
/// user name or password) with the path `/app/login` and a sign-in code (`c=`, 32 hex
/// digits, the shape `bunko_control` mints).
///
/// The pages hand the window over with it: the first screen's library purposes, the
/// processor's pairing page and the overview's library link send the page to
/// `/app/api/instances/<role>/dashboard` on their own listener, which answers with a
/// redirect to the started instance's `/app/login?c=<code>&next=...` on ITS control
/// listener (another port). In the window that address is shown, and its origin becomes
/// the home ([`Nav::Rehome`]); before, it went to the system browser.
///
/// What this lets a page do that it could not before: a page the window shows (only
/// the home origin's: every other site goes to the browser) can move the window,
/// with its clipboard access and its message channel, to another listener on this
/// computer's loopback address, one the tray did not name. It can do no more than
/// that: the address is one the tray could have given (never another host, `https`,
/// a name such as `localhost` or another 127.x address, a user name, or a path outside
/// `/app/`), and only a sign-in entry: no other page of another port loads in the
/// window, so a Bunko listener is entered only through its own `/app/login`, which
/// lets in only with a single-use code it minted for a holder of its token. The same
/// address went to the system browser before, which showed it all the same. Every
/// other address keeps its rule: the library's own web address and any other page of
/// another port go to the browser. What could still be shown is whatever answers on
/// that port, so the trust behind the hand-over is the tray's own: Bunko's pages take
/// these addresses only from the instances' `.control.json` files, which they read
/// only when they are this user's and owner-only (`bunko_control::read_private_file`),
/// the same files the tray takes its own addresses from. A safer-looking design, the
/// window asking the tray to check the port against the instances it watches, needs a
/// second channel back from the window and loses to a race: the redirect comes while
/// the tray has not yet seen the instance just started (it looks every 3 s).
pub fn is_hand_over(url: &Url) -> bool {
    start_url(url.as_str()).is_ok()
        && url.path() == "/app/login"
        && url
            .query_pairs()
            .any(|(k, v)| k == "c" && v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Decide for `target`, given the window's `home` origin. `about:blank` and
/// `about:srcdoc` stay in the window (an empty frame); a relative address is refused
/// (the web views always pass absolute ones).
pub fn decide(home: &Origin, target: &str) -> Nav {
    let Ok(url) = Url::parse(target.trim()) else {
        return Nav::Refuse;
    };
    match url.scheme() {
        "about" if matches!(url.path(), "blank" | "srcdoc") => Nav::Show,
        "http" if home.is(&url) => {
            if url.username().is_empty() && url.password().is_none() {
                Nav::Show
            } else {
                Nav::Refuse
            }
        }
        "http" if is_hand_over(&url) => Nav::Rehome(Origin::of(&url)),
        "http" | "https" => match url.host() {
            Some(_) => Nav::Browser(url.into()),
            None => Nav::Refuse,
        },
        "mailto" => Nav::Browser(url.into()),
        _ => Nav::Refuse,
    }
}

/// `url` for a log line: scheme, host and port only (never a path or query: an
/// address of the control channel carries a sign-in code, a provider's sign-in page
/// its request).
pub fn for_log(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) if u.has_host() => u.origin().ascii_serialization(),
        Ok(u) => format!("{}:", u.scheme()),
        Err(_) => "(not an address)".into(),
    }
}

/// A message from the pages' script (shim.js).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ipc {
    /// `{"open": "<absolute address>"}`: the window's `window.open` stand-in.
    Open(String),
    /// `{"pick_folder": {"start": "<the field's text>"}}`: the system's folder dialog,
    /// opened at [`dialog_start`] of that text. The answer is only a path the page
    /// puts in its field ([`folder_answer`]); the server checks it as any typed path.
    PickFolder(String),
}

/// The message in `body`, when it is one. Anything else is ignored.
pub fn ipc(body: &str) -> Option<Ipc> {
    if body.len() > 2 * MAX_LEN {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = v.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    if let Some(open) = obj.get("open") {
        let s = open.as_str()?;
        return (s.len() <= MAX_LEN).then(|| Ipc::Open(s.to_string()));
    }
    let pick = obj.get("pick_folder")?.as_object()?;
    let start = match pick.get("start") {
        None | Some(serde_json::Value::Null) => "",
        Some(v) => v.as_str()?,
    };
    (start.len() <= MAX_LEN).then(|| Ipc::PickFolder(start.to_string()))
}

/// `{"open": ...}` of [`ipc`].
pub fn ipc_open(body: &str) -> Option<String> {
    match ipc(body)? {
        Ipc::Open(url) => Some(url),
        Ipc::PickFolder(_) => None,
    }
}

/// The message a page sent, when the window takes it from that page: `page` is the
/// address the web view names for it. A new tab from a page the window shows
/// ([`decide`]); the folder dialog only from a page of the home origin itself (never
/// `about:blank` or another site's page).
pub fn ipc_request(home: &Origin, page: &str, body: &str) -> Option<Ipc> {
    if decide(home, page) != Nav::Show {
        return None;
    }
    let msg = ipc(body)?;
    if let Ipc::PickFolder(_) = msg {
        let url = Url::parse(page.trim()).ok()?;
        if !home.is(&url) {
            return None;
        }
    }
    Some(msg)
}

/// Where the folder dialog opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogStart {
    /// The folder it shows.
    pub folder: PathBuf,
    /// `folder` is the one the field names: the dialog selects it (in its parent)
    /// where it can.
    pub select: bool,
}

/// Where the folder dialog opens for the field's text `typed`: the folder it names,
/// else the nearest folder above it that exists, else `home`. The text is only a
/// starting point: never a network share or device path (Windows would connect to
/// that computer to show it), never a relative path, and nothing at all of a text
/// too long or with a NUL. `is_dir` is the disk's answer (a parameter for the tests).
pub fn dialog_start(typed: &str, home: &Path, is_dir: &dyn Fn(&Path) -> bool) -> DialogStart {
    let at_home = DialogStart {
        folder: home.to_path_buf(),
        select: false,
    };
    let t = typed.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(t)
        .trim();
    if t.is_empty() || t.len() > MAX_LEN || t.contains('\0') {
        return at_home;
    }
    let mut c = t.chars();
    let sep = |c: Option<char>| matches!(c, Some('\\' | '/'));
    if (sep(c.next()) && sep(c.next())) || t.starts_with(r"\??\") {
        return at_home;
    }
    let path = if t == "~" {
        home.to_path_buf()
    } else if let Some(rest) = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\")) {
        home.join(rest)
    } else {
        PathBuf::from(t)
    };
    if !path.is_absolute() {
        return at_home;
    }
    for (i, dir) in path.ancestors().enumerate() {
        if is_dir(dir) {
            return DialogStart {
                folder: dir.to_path_buf(),
                select: i == 0 && dir != home && dir.parent().is_some(),
            };
        }
    }
    at_home
}

/// The script that gives the page the dialog's answer: the event `bunko-folder` with
/// `{path}` (`null`: cancelled), or `{error}` when the folder's name is not text the
/// page can hold.
pub fn folder_answer(picked: Option<&Path>) -> String {
    let detail = match picked {
        None => serde_json::json!({"path": null}),
        Some(p) => match p.to_str() {
            Some(s) => serde_json::json!({"path": s}),
            None => serde_json::json!({
                "path": null,
                "error": "The name of that folder cannot be used here: type its path instead.",
            }),
        },
    };
    // JSON is a JavaScript expression; the two line separators JSON leaves as they are
    // are escaped too.
    let detail = detail
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("window.dispatchEvent(new CustomEvent('bunko-folder', {{detail: {detail}}}));")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "0123456789abcdef0123456789abcdef";

    fn ok(s: &str) -> Url {
        start_url(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn a_sign_in_address_of_the_control_channel_is_accepted() {
        let u = ok(&format!(
            "http://127.0.0.1:43123/app/login?c={CODE}&next=/app/library/\n"
        ));
        assert_eq!(u.port(), Some(43123));
        ok("http://[::1]:9/app/");
        ok("http://127.0.0.1:9/app/library/_admin\r\n");
        ok("  http://127.0.0.1:9/app/dashboard  ");
    }

    #[test]
    fn anything_else_is_refused() {
        let bad = |s: &str, why: BadUrl| assert_eq!(start_url(s), Err(why), "{s}");
        bad("", BadUrl::Empty);
        bad("\n", BadUrl::Empty);
        bad("not a url", BadUrl::Unparsable);
        bad("/app/login", BadUrl::Unparsable);
        bad("https://127.0.0.1:9/app/", BadUrl::NotHttp);
        bad("file:///etc/passwd", BadUrl::NotHttp);
        bad("javascript:alert(1)", BadUrl::NotHttp);
        bad("http://localhost:9/app/", BadUrl::NotLoopback);
        bad("http://example.com:9/app/", BadUrl::NotLoopback);
        bad("http://192.0.2.1:9/app/", BadUrl::NotLoopback);
        bad("http://127.0.0.2:9/app/", BadUrl::NotLoopback);
        bad("http://0.0.0.0:9/app/", BadUrl::NotLoopback);
        bad("http://127.0.0.1/app/", BadUrl::NoPort);
        bad("http://127.0.0.1:80/app/", BadUrl::NoPort);
        bad("http://u:p@127.0.0.1:9/app/", BadUrl::Credentials);
        bad("http://127.0.0.1:9/", BadUrl::NotAnAppPage);
        bad("http://127.0.0.1:9/app", BadUrl::NotAnAppPage);
        bad("http://127.0.0.1:9/control/status", BadUrl::NotAnAppPage);
        bad("http://127.0.0.1:9/apple/", BadUrl::NotAnAppPage);
        // Dot segments are resolved before the check.
        bad(
            "http://127.0.0.1:9/app/../control/stop",
            BadUrl::NotAnAppPage,
        );
        bad(
            &format!("http://127.0.0.1:9/app/{}", "x".repeat(5000)),
            BadUrl::TooLong,
        );
    }

    #[test]
    fn a_refusal_never_repeats_the_address() {
        let e = start_url(&format!("http://localhost:9/app/login?c={CODE}")).unwrap_err();
        assert!(!e.to_string().contains(CODE));
    }

    #[test]
    fn only_the_control_channel_loads_in_the_window() {
        let home = Origin::of(&ok("http://127.0.0.1:4000/app/"));
        assert_eq!(
            decide(&home, "http://127.0.0.1:4000/app/library/_admin"),
            Nav::Show
        );
        assert_eq!(
            decide(&home, "http://127.0.0.1:4000/_static/x.css"),
            Nav::Show
        );
        assert_eq!(decide(&home, "about:blank"), Nav::Show);
        // Another port of this machine (the library's own web address, another
        // instance) is another site.
        assert_eq!(
            decide(&home, "http://127.0.0.1:8090/_admin"),
            Nav::Browser("http://127.0.0.1:8090/_admin".into())
        );
        assert_eq!(
            decide(&home, "http://localhost:4000/app/"),
            Nav::Browser("http://localhost:4000/app/".into())
        );
        assert_eq!(
            decide(&home, "https://login.example.com/oauth2/authorize?state=x"),
            Nav::Browser("https://login.example.com/oauth2/authorize?state=x".into())
        );
        assert_eq!(
            decide(&home, "mailto:someone@example.com"),
            Nav::Browser("mailto:someone@example.com".into())
        );
        for refused in [
            "file:///etc/passwd",
            "data:text/html,<p>x</p>",
            "javascript:alert(1)",
            "blob:http://127.0.0.1:4000/1234",
            "ftp://example.com/",
            "about:config",
            "bunko://x",
            "/app/",
            "",
            "http://u:p@127.0.0.1:4000/app/",
        ] {
            assert_eq!(decide(&home, refused), Nav::Refuse, "{refused}");
        }
    }

    /// The first screen's hand-over: the sign-in address of another control listener of this
    /// computer is shown, and its origin becomes the home; nothing else of another port.
    #[test]
    fn a_sign_in_on_another_control_listener_rehomes_the_window() {
        let home = Origin::of(&ok("http://127.0.0.1:4000/app/"));
        let server = format!("http://127.0.0.1:4100/app/login?c={CODE}&next=/app/library/");
        assert_eq!(
            decide(&home, &server),
            Nav::Rehome(Origin::of(&ok(&server)))
        );
        let v6 = format!("http://[::1]:4100/app/login?next=/app/dashboard&c={CODE}");
        assert_eq!(decide(&home, &v6), Nav::Rehome(Origin::of(&ok(&v6))));
        // Once there, the new home's pages show; the old origin's go to the browser
        // (the setup app exits after the hand-over: nothing reloads it).
        let Nav::Rehome(new_home) = decide(&home, &server) else {
            unreachable!()
        };
        assert_eq!(
            decide(&new_home, "http://127.0.0.1:4100/app/library/setup"),
            Nav::Show
        );
        assert!(matches!(
            decide(&new_home, "http://127.0.0.1:4000/app/"),
            Nav::Browser(_)
        ));
        // A sign-in on the home's own origin is just a page of it.
        assert_eq!(
            decide(&home, &format!("http://127.0.0.1:4000/app/login?c={CODE}")),
            Nav::Show
        );
        // Other pages of another port of this computer (the library's own web address,
        // another instance's page past its sign-in) still go to the browser.
        for other in [
            "http://127.0.0.1:8090/".to_string(),
            "http://127.0.0.1:8090/_admin".to_string(),
            "http://127.0.0.1:8090/setup".to_string(),
            "http://127.0.0.1:4100/app/library/_admin".to_string(),
            "http://127.0.0.1:4100/app/dashboard".to_string(),
            "http://127.0.0.1:4100/app/login".to_string(),
            "http://127.0.0.1:4100/app/login?c=short".to_string(),
            format!("http://127.0.0.1:4100/app/login?code={CODE}"),
            format!("http://127.0.0.1:4100/app/login/?c={CODE}"),
            format!("http://127.0.0.1:4100/app/../app/loginx?c={CODE}"),
            // Not this computer's loopback address as the tray gives it.
            format!("http://localhost:4100/app/login?c={CODE}"),
            format!("http://127.0.0.2:4100/app/login?c={CODE}"),
            format!("http://example.com:4100/app/login?c={CODE}"),
            format!("http://192.0.2.1:4100/app/login?c={CODE}"),
            // Not http, or no port.
            format!("https://127.0.0.1:4100/app/login?c={CODE}"),
            format!("http://127.0.0.1/app/login?c={CODE}"),
            // A user name or password in it.
            format!("http://u:p@127.0.0.1:4100/app/login?c={CODE}"),
            format!("http://u@127.0.0.1:4100/app/login?c={CODE}"),
        ] {
            let got = decide(&home, &other);
            assert!(
                matches!(got, Nav::Browser(_)),
                "{other}: {got:?}, not to the browser"
            );
        }
        for refused in [
            format!("file:///app/login?c={CODE}"),
            format!("javascript:location='http://127.0.0.1:4100/app/login?c={CODE}'"),
        ] {
            assert_eq!(decide(&home, &refused), Nav::Refuse, "{refused}");
        }
    }

    #[test]
    fn the_home_is_the_origin_of_the_last_page_given() {
        let a = Origin::of(&ok("http://127.0.0.1:4000/app/"));
        let b = Origin::of(&ok("http://[::1]:4001/app/dashboard"));
        assert_ne!(a, b);
        assert_eq!(decide(&b, "http://[::1]:4001/app/x"), Nav::Show);
        assert!(matches!(
            decide(&b, "http://127.0.0.1:4000/app/"),
            Nav::Browser(_)
        ));
    }

    #[test]
    fn logs_keep_only_the_origin() {
        assert_eq!(
            Origin::of(&ok(&format!("http://[::1]:4100/app/login?c={CODE}"))).to_string(),
            "http://[::1]:4100"
        );
        assert_eq!(
            for_log(&format!("http://127.0.0.1:4000/app/login?c={CODE}")),
            "http://127.0.0.1:4000"
        );
        assert_eq!(
            for_log("https://login.example.com/authorize?client_id=x&state=y"),
            "https://login.example.com"
        );
        assert_eq!(for_log("mailto:someone@example.com"), "mailto:");
        assert_eq!(for_log("::"), "(not an address)");
    }

    /// The folder dialog: asked for by a page of the home origin only; a malformed
    /// message is ignored.
    #[test]
    fn only_the_home_origins_pages_open_the_folder_dialog() {
        let home = Origin::of(&ok("http://127.0.0.1:4000/app/"));
        let page = "http://127.0.0.1:4000/app/library/setup";
        let ask = r#"{"pick_folder":{"start":"/srv/manga"}}"#;
        assert_eq!(
            ipc_request(&home, page, ask),
            Some(Ipc::PickFolder("/srv/manga".into()))
        );
        assert_eq!(
            ipc_request(&home, page, r#"{"pick_folder":{}}"#),
            Some(Ipc::PickFolder(String::new()))
        );
        assert_eq!(
            ipc_request(&home, page, r#"{"pick_folder":{"start":null}}"#),
            Some(Ipc::PickFolder(String::new()))
        );
        for other in [
            "about:blank",
            "http://127.0.0.1:8090/setup",
            "http://127.0.0.1:4100/app/library/setup",
            "http://localhost:4000/app/library/setup",
            "https://login.example.com/",
            "file:///app/library/setup",
            "not a page",
        ] {
            assert_eq!(ipc_request(&home, other, ask), None, "{other}");
        }
        // A new tab keeps its rule (about:blank may ask, another site may not).
        let open = r#"{"open":"https://login.example.com/a"}"#;
        assert!(ipc_request(&home, "about:blank", open).is_some());
        assert!(ipc_request(&home, page, open).is_some());
        assert_eq!(ipc_request(&home, "http://127.0.0.1:8090/", open), None);
        for bad in [
            "",
            "pick_folder",
            "[]",
            "null",
            r#"{"pick_folder":"/srv"}"#,
            r#"{"pick_folder":{"start":7}}"#,
            r#"{"pick_folder":{"start":["/srv"]}}"#,
            r#"{"pick_folder":{"start":"/a"},"open":"https://example.com/"}"#,
            r#"{"pick_folders":{"start":"/srv"}}"#,
            r#"{"Pick_Folder":{"start":"/srv"}}"#,
        ] {
            assert_eq!(ipc_request(&home, page, bad), None, "{bad}");
        }
        let long = format!(r#"{{"pick_folder":{{"start":"/{}"}}}}"#, "x".repeat(5000));
        assert_eq!(ipc_request(&home, page, &long), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_dialog_starts_at_the_named_folder_or_above_it() {
        let home = Path::new("/home/me");
        let dirs = [
            "/",
            "/home",
            "/home/me",
            "/srv",
            "/srv/manga",
            "/srv/My Manga",
        ];
        let is_dir = |p: &Path| dirs.iter().any(|d| Path::new(d) == p);
        let at = |t: &str| dialog_start(t, home, &is_dir);
        let start = |f: &str, select: bool| DialogStart {
            folder: PathBuf::from(f),
            select,
        };
        assert_eq!(at("/srv/manga"), start("/srv/manga", true));
        assert_eq!(at("  \"/srv/My Manga\"  "), start("/srv/My Manga", true));
        assert_eq!(at("/srv/manga/"), start("/srv/manga", true));
        // A folder not made yet: the nearest one above it.
        assert_eq!(at("/srv/manga/new/deeper"), start("/srv/manga", false));
        assert_eq!(at("/gone/away"), start("/", false));
        // The home folder, and nothing to go on.
        for t in ["", "  ", "~", "manga", "Manga/Series", "C:", "\u{0}/srv"] {
            assert_eq!(at(t), start("/home/me", false), "{t:?}");
        }
        assert_eq!(at("~/gone"), start("/home/me", false));
        // Never a network share or a device path, whatever the disk says.
        let any = |_: &Path| true;
        for t in [
            "//files.example.com/manga",
            r"\\files.example.com\manga",
            r"\\?\UNC\files.example.com\manga",
            r"\\.\pipe\x",
            r"\??\C:\Manga",
        ] {
            assert_eq!(dialog_start(t, home, &any), start("/home/me", false), "{t}");
        }
        assert_eq!(
            dialog_start(&format!("/{}", "x".repeat(5000)), home, &any),
            start("/home/me", false)
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_dialog_starts_at_a_drive_folder_or_above_it() {
        let home = Path::new(r"C:\Users\me");
        let dirs = [r"C:\", r"C:\Users", r"C:\Users\me", r"D:\", r"D:\Manga"];
        let is_dir = |p: &Path| dirs.iter().any(|d| Path::new(d) == p);
        let at = |t: &str| dialog_start(t, home, &is_dir);
        assert_eq!(at(r"D:\Manga").folder, PathBuf::from(r"D:\Manga"));
        assert!(at(r"D:\Manga").select);
        assert_eq!(at("D:/Manga/New").folder, PathBuf::from(r"D:\Manga"));
        assert_eq!(at("D:Manga").folder, PathBuf::from(r"C:\Users\me"));
        let any = |_: &Path| true;
        for t in [
            r"\\files.example.com\manga",
            r"\\?\D:\Manga",
            "//files.example.com/m",
        ] {
            assert_eq!(
                dialog_start(t, home, &any).folder,
                PathBuf::from(r"C:\Users\me"),
                "{t}"
            );
        }
    }

    #[test]
    fn the_answer_is_one_event_with_the_path() {
        assert_eq!(
            folder_answer(Some(Path::new("/srv/My \"Manga\"</script>"))),
            r#"window.dispatchEvent(new CustomEvent('bunko-folder', {detail: {"path":"/srv/My \"Manga\"</script>"}}));"#
        );
        assert_eq!(
            folder_answer(None),
            r#"window.dispatchEvent(new CustomEvent('bunko-folder', {detail: {"path":null}}));"#
        );
        let odd = folder_answer(Some(Path::new("/srv/a\u{2028}b")));
        assert!(odd.contains(r"a\u2028b"), "{odd}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = std::ffi::OsStr::from_bytes(b"/srv/\xff");
            let a = folder_answer(Some(Path::new(raw)));
            assert!(
                a.contains(r#""path":null"#) && a.contains("type its path"),
                "{a}"
            );
        }
    }

    #[test]
    fn the_pages_ask_for_a_new_tab_with_one_message() {
        assert_eq!(
            ipc_open(r#"{"open":"https://login.example.com/a"}"#).as_deref(),
            Some("https://login.example.com/a")
        );
        assert_eq!(ipc_open(r#"{"open":1}"#), None);
        assert_eq!(ipc_open(r#"{"close":"x"}"#), None);
        assert_eq!(ipc_open("open https://example.com"), None);
    }
}
