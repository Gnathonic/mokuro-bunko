//! A server reachable from this computer only, and the passwordless admin it may have.
//!
//! The setup wizard lets the owner of such a server skip the admin password. That
//! account has no password hash, so no password (Basic auth included) ever matches
//! it; it signs in with an empty password, and only when every check here holds:
//! - Bunko is closed to everyone else ([`closed_to_others`]): it listens on a loopback
//!   address, serves no readers, lets nobody register, and no Dynamic DNS name or
//!   Cloudflare tunnel points at it;
//! - the request is this computer's own ([`browser_on_this_machine`]): a loopback
//!   connection, a `Host` naming this machine (a DNS-rebinding page names its own), no
//!   header a proxy or tunnel adds, and no page of another origin behind it (`Origin`,
//!   `Sec-Fetch-Site`).
//!
//! Every program on this computer that can open a connection to Bunko is its owner
//! then; and anything that forwards outside connections to it without saying so (a
//! raw TCP forward, a proxy that adds no forwarding header) makes every remote client
//! the admin. Hence the documented rule: set a password before putting anything in
//! front of it.
//!
//! That path is for a server run from the command line on a computer with a browser.
//! A server the desktop app made (`admin.in_app`) has no passwordless admin at all: its
//! pages are the app's ([`InApp`]).

use http::{HeaderMap, header};

use super::util::Client;
use crate::core::Core;

/// A request the desktop app's private control channel brought (a request extension
/// that only the binary's control listener inserts, after its token check; nothing on
/// the network port can set it).
///
/// The trust rule: whoever holds the control token is this Bunko's owner. The token is
/// in `<storage>/.control.json`, a file only the operating-system user that runs Bunko
/// can read (mode 0600, checked by every reader of it); the listener is on 127.0.0.1
/// only and checks the `Host` (no DNS rebinding) and, for a page signed in by its
/// cookie, that a change comes from its own origin. A browser gets the token only as
/// an HttpOnly cookie, through a single-use sign-in code that a token holder asks for.
/// So such a request is the owner's, an admin with no account: the setup wizard and
/// the admin API take it as one ([`crate::core::RequestCtx`], [`Client`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InApp;

/// The name the desktop app's owner acts under ([`InApp`]): in logs and the audit
/// trail. Never an account's name (a username has no spaces or parentheses).
pub const IN_APP_ACTOR: &str = "(desktop app)";

/// The request came through the desktop app's control channel ([`InApp`]).
pub fn in_app(extensions: &http::Extensions) -> bool {
    extensions.get::<InApp>().is_some()
}

/// The setup and admin pages are the desktop app's and the network port is closed:
/// `admin.in_app` is set, and readers are not served or no admin account with a
/// password exists yet (`has_admin`). The network port opens when readers connect with
/// such an admin ([`Core::open_network`]).
pub fn app_interface(config: &bunko_core::Config, has_admin: bool) -> bool {
    config.admin.in_app && !(config.server.serve_readers && has_admin)
}

/// An active admin account with a password exists (blocking).
pub fn admin_with_password(db: &bunko_db::Database) -> bunko_db::Result<bool> {
    for u in db.list_users(None)? {
        if u.role == bunko_core::Role::Admin
            && u.status == bunko_db::UserStatus::Active
            && db.passwordless_user(&u.username)?.is_none()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The active admin accounts without a password (blocking).
pub fn passwordless_admins(db: &bunko_db::Database) -> bunko_db::Result<Vec<String>> {
    let mut out = Vec::new();
    for u in db.list_users(None)? {
        if u.role == bunko_core::Role::Admin && db.passwordless_user(&u.username)?.is_some() {
            out.push(u.username);
        }
    }
    Ok(out)
}

/// A bearer token whose account has no password (`passwordless`) is honoured on this
/// request only while Bunko is closed to others ([`closed_to_others`]): a token issued
/// before Bunko was opened (readers, registration, a tunnel, Dynamic DNS, another
/// listen address) stops working at once, not only at the next start. Nor on a request
/// a proxy, CDN or tunnel forwarded ([`forwarded`]): such a token was issued to a
/// browser on this computer only.
pub fn token_honoured(core: &Core, passwordless: bool, headers: &HeaderMap) -> bool {
    !passwordless || (closed_to_others(core) && !forwarded(headers))
}

/// The live account a bearer token signs in, as [`token_honoured`] allows (blocking).
pub fn token_user(
    core: &Core,
    db: &bunko_db::Database,
    token: &str,
    headers: &HeaderMap,
) -> bunko_db::Result<Option<bunko_db::User>> {
    Ok(db
        .resolve_auth_token_detail(token)?
        .filter(|(_, passwordless)| token_honoured(core, *passwordless, headers))
        .map(|(user, _)| user))
}

/// The request carries a header a proxy, a CDN or a tunnel adds when it forwards one.
pub fn forwarded(headers: &HeaderMap) -> bool {
    FORWARDED.iter().any(|h| headers.contains_key(*h))
}

/// `server.host` is a loopback address: nothing off this machine can connect.
pub fn loopback_host(host: &str) -> bool {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// This server listens on this computer only: `server.host` is a loopback address, and
/// so is the socket it is bound to (a setup that moves `server.host` to this computer
/// takes effect at the restart; until then the old listener still takes every address).
pub fn local_only(core: &Core) -> bool {
    loopback_host(&core.config.read().server.host)
        && core.listener.read().is_none_or(|ip| ip.is_loopback())
}

/// What sets `server.host` at every start, beating the config file: `MOKURO_HOST` or
/// `MOKURO_SERVER_HOST` (set, even empty), or `serve --host` (a restart runs the same
/// command line again).
pub fn listen_pinned_by() -> Option<String> {
    listen_pinned_in(
        |name| std::env::var_os(name).is_some(),
        std::env::args_os().skip(1),
    )
}

/// [`listen_pinned_by`] over a given environment (`set`: is the variable set) and
/// command line (without the program name).
pub fn listen_pinned_in(
    set: impl Fn(&str) -> bool,
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Option<String> {
    if let Some(name) = ["MOKURO_HOST", "MOKURO_SERVER_HOST"]
        .into_iter()
        .find(|n| set(n))
    {
        return Some(name.to_string());
    }
    args.any(|a| a == "--host" || a.to_string_lossy().starts_with("--host="))
        .then(|| "--host".to_string())
}

/// The loopback address a server moving to this computer listens on: `::1` for a
/// browser that named it (`http://[::1]:…`), else `127.0.0.1`.
pub fn loopback_for(headers: &HeaderMap) -> &'static str {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if host.starts_with("[::1]") {
        "::1"
    } else {
        "127.0.0.1"
    }
}

/// 0.5.2 `_is_local_request`: loopback peer, and a loopback client address if proxy
/// headers name a different one. An unknown peer (no `ConnectInfo`) is not local. The
/// desktop app's control channel ([`InApp`]) is this computer.
pub fn is_local(client: &Client) -> bool {
    if client.in_app {
        return true;
    }
    if !client.peer_known || !client.peer.is_loopback() {
        return false;
    }
    client.ip == client.peer.to_string() || crate::http::client_ip::is_loopback(&client.ip)
}

/// The `Host` header names this machine (`localhost`, `127.0.0.1`, `[::1]`, any port).
fn host_header_is_local(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        // `[::1]:8080` or `host:8080`; a bare IPv6 address has more than one colon.
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) && !name.ends_with(':') => {
            name
        }
        _ => host,
    };
    loopback_host(name)
}

/// Headers a proxy, a CDN or a tunnel adds when it forwards a request.
const FORWARDED: [&str; 8] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
    "true-client-ip",
    "via",
];

/// The passwordless admin's rule for the server (module docs): it signs in only while
/// nothing but this computer can reach Bunko: the listener is on a loopback address
/// ([`local_only`]), readers are not served (`server.serve_readers`), nobody may
/// register (`registration.mode: disabled`), Dynamic DNS is off (`dyndns.enabled`) and
/// no Cloudflare tunnel runs ([`Core::tunnel_up`]). Read per request, so a change
/// applies to the next one.
pub fn closed_to_others(core: &Core) -> bool {
    if !local_only(core) {
        return false;
    }
    {
        let c = core.config.read();
        if c.server.serve_readers || c.registration.mode != "disabled" || c.dyndns.enabled {
            return false;
        }
    }
    let tunnel = core.tunnel_up.read().clone();
    !tunnel.is_some_and(|up| up())
}

/// A passwordless account may sign in on this request (module docs).
pub fn passwordless_sign_in(core: &Core, client: &Client, headers: &HeaderMap) -> bool {
    closed_to_others(core) && browser_on_this_machine(client, headers)
}

/// `host[:port]` (`[v6]:port` too) as (host, port); `None` when the port is not a
/// number.
fn host_and_port(authority: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?),
        };
        (v6, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            Some(_) => return None,
            None => (authority, None),
        }
    };
    let port = match port {
        None => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => Some(p.parse().ok()?),
        Some(_) => return None,
    };
    (!host.is_empty()).then_some((host, port))
}

/// `origin` is exactly this request's own origin: the scheme it was served with
/// (`https`: a TLS connection), the `Host`'s name and its port, a scheme's default port
/// written or left out alike on either side. Nothing looser: another port of the same
/// name (a dev server on `localhost:5173`), the other scheme, or a `Host` without a
/// port standing for any port, are other origins.
pub fn origin_is_own(origin: &str, host: &str, https: bool) -> bool {
    let (scheme, default) = if https { ("https", 443) } else { ("http", 80) };
    let Some((o_scheme, o_authority)) = origin.trim().split_once("://") else {
        return false;
    };
    if !o_scheme.eq_ignore_ascii_case(scheme) || o_authority.contains(['/', '?', '#', '@']) {
        return false;
    }
    match (host_and_port(o_authority), host_and_port(host.trim())) {
        (Some((oh, op)), Some((hh, hp))) => {
            oh.eq_ignore_ascii_case(hh) && op.unwrap_or(default) == hp.unwrap_or(default)
        }
        _ => false,
    }
}

/// No page of another origin is behind the request: an `Origin`, when present, is
/// exactly this request's own ([`origin_is_own`], also when the browser sends no
/// `Sec-Fetch-Site`), and a `Sec-Fetch-Site`, when present, is `same-origin` or `none`
/// (a typed address, a bookmark). A request with neither (curl, a top-level
/// navigation) passes.
fn not_cross_origin(headers: &HeaderMap, https: bool) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let own = match (origin.to_str(), host) {
            (Ok(o), Some(h)) => origin_is_own(o, h, https),
            _ => false,
        };
        if !own {
            return false;
        }
    }
    match headers.get("sec-fetch-site").map(|v| v.to_str()) {
        None => true,
        Some(Ok(site)) => matches!(site, "same-origin" | "none"),
        Some(Err(_)) => false,
    }
}

/// A browser on this computer: a local connection ([`is_local`]) that no proxy
/// forwarded, whose `Host` names this machine (every HTTP/1.1 request has one: this
/// server speaks HTTP/1 only), and that no page of another origin sent. A
/// DNS-rebinding page reaches the server over loopback too, but names its own host; a
/// page on another local origin (a dev server, a web app) names its own origin. The
/// code-free setup, the folder browser and the passwordless sign-in go by it. The
/// desktop app's control channel ([`InApp`]) is the owner's (its own checks ran).
pub fn browser_on_this_machine(client: &Client, headers: &HeaderMap) -> bool {
    if client.in_app {
        return true;
    }
    is_local(client)
        && host_header_is_local(headers)
        && !forwarded(headers)
        && not_cross_origin(headers, client.https)
}

/// At a start (and whenever the rule may no longer hold): when Bunko is not closed to
/// others ([`closed_to_others`]), the tokens of every admin without a password are
/// revoked, so none issued while it was outlives the change. The number revoked.
pub fn revoke_passwordless_tokens_if_open(core: &Core, db: &bunko_db::Database) -> usize {
    if closed_to_others(core) {
        return 0;
    }
    let Ok(users) = db.list_users(None) else {
        return 0;
    };
    let mut revoked = 0;
    for u in users {
        if u.role == bunko_core::Role::Admin
            && db.passwordless_user(&u.username).ok().flatten().is_some()
        {
            revoked += db.revoke_user_auth_tokens(&u.username).unwrap_or(0);
        }
    }
    if revoked > 0 {
        tracing::warn!(
            "{revoked} sign-in(s) of an admin without a password were revoked: Bunko is reachable by others now (set a password in Account)"
        );
    }
    revoked
}

/// [`browser_on_this_machine`] from a request's parts: its connection's address (none
/// known: not local), whether it is a TLS connection, the desktop app's mark
/// ([`InApp`]), and the client address the server resolved for it.
pub fn request_on_this_machine(parts: &http::request::Parts, client_ip: &str) -> bool {
    let client = Client {
        peer: crate::core::RequestCtx::peer_of(parts),
        peer_known: parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .is_some(),
        ip: client_ip.to_string(),
        https: crate::serve::is_tls(&parts.extensions),
        in_app: in_app(&parts.extensions),
    };
    (client.peer_known || client.in_app) && browser_on_this_machine(&client, &parts.headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        for h in [
            "127.0.0.1",
            "::1",
            "[::1]",
            "localhost",
            "LOCALHOST",
            "127.0.0.2",
        ] {
            assert!(loopback_host(h), "{h}");
        }
        for h in [
            "0.0.0.0",
            "::",
            "192.168.1.2",
            "example.com",
            "",
            "localhost.example",
        ] {
            assert!(!loopback_host(h), "{h}");
        }
    }

    #[test]
    fn host_headers() {
        let of = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, v.parse().unwrap());
            host_header_is_local(&h)
        };
        assert!(of("127.0.0.1:18100"));
        assert!(of("localhost:18100"));
        assert!(of("[::1]:18100"));
        assert!(of("localhost"));
        assert!(!of("evil.example.com:18100"));
        assert!(!of("127.0.0.1.nip.io:18100"));
        assert!(!host_header_is_local(&HeaderMap::new()));
    }

    #[test]
    fn the_folder_browser_wants_a_browser_here() {
        let here = Client {
            peer: "127.0.0.1".parse().unwrap(),
            peer_known: true,
            ip: "127.0.0.1".into(),
            https: false,
            in_app: false,
        };
        let with = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, v.parse().unwrap());
            }
            h
        };
        // Every HTTP/1.1 request names a host: none is not this computer's browser.
        assert!(!browser_on_this_machine(&here, &HeaderMap::new()));
        assert!(browser_on_this_machine(
            &here,
            &with(&[("host", "localhost:18100")])
        ));
        assert!(!browser_on_this_machine(
            &here,
            &with(&[("host", "rebind.example.com")])
        ));
        assert!(!browser_on_this_machine(
            &here,
            &with(&[("host", "localhost"), ("x-real-ip", "203.0.113.4")])
        ));
        let far = Client {
            peer: "203.0.113.4".parse().unwrap(),
            peer_known: true,
            ip: "203.0.113.4".into(),
            https: false,
            in_app: false,
        };
        assert!(!browser_on_this_machine(&far, &HeaderMap::new()));
        // The desktop app's control channel is the owner's.
        let app = Client {
            in_app: true,
            ..far
        };
        assert!(browser_on_this_machine(&app, &HeaderMap::new()));
        assert!(is_local(&app));
    }

    /// The own-origin rule of this computer's browser: scheme, host and port exactly
    /// (default ports normalised on both sides), never another port of the same name.
    #[test]
    fn the_own_origin_is_exact() {
        // Another local origin: a dev server beside Bunko.
        assert!(!origin_is_own(
            "http://localhost:5173",
            "localhost:8080",
            false
        ));
        assert!(!origin_is_own(
            "http://127.0.0.1:8081",
            "127.0.0.1:8080",
            false
        ));
        // A `Host` without a port is the scheme's default port, not any port.
        assert!(!origin_is_own("http://localhost:8080", "localhost", false));
        // The other scheme.
        assert!(!origin_is_own(
            "https://localhost:8080",
            "localhost:8080",
            false
        ));
        assert!(!origin_is_own(
            "http://localhost:8080",
            "localhost:8080",
            true
        ));
        // Default ports, written or not, on either side.
        assert!(origin_is_own("http://localhost", "localhost:80", false));
        assert!(origin_is_own("http://localhost:80", "localhost", false));
        assert!(origin_is_own("https://localhost", "localhost:443", true));
        assert!(origin_is_own("https://localhost:443", "localhost", true));
        assert!(!origin_is_own("http://localhost:443", "localhost", false));
        assert!(!origin_is_own("https://localhost", "localhost:80", true));
        // The same origin, any case; IPv6.
        assert!(origin_is_own(
            "http://LocalHost:8080",
            "localhost:8080",
            false
        ));
        assert!(origin_is_own("http://[::1]:8080", "[::1]:8080", false));
        assert!(!origin_is_own("http://[::1]:8081", "[::1]:8080", false));
        // Not an origin.
        assert!(!origin_is_own("null", "localhost:8080", false));
        assert!(!origin_is_own(
            "http://localhost:8080/x",
            "localhost:8080",
            false
        ));
        assert!(!origin_is_own("http://localhost:x", "localhost:x", false));
        assert!(!origin_is_own(
            "http://user@localhost:8080",
            "localhost:8080",
            false
        ));
    }

    /// `browser_on_this_machine` goes by the exact own origin, with or without
    /// `Sec-Fetch-Site`.
    #[test]
    fn this_computer_refuses_a_page_on_another_local_origin() {
        let here = Client {
            peer: "127.0.0.1".parse().unwrap(),
            peer_known: true,
            ip: "127.0.0.1".into(),
            https: false,
            in_app: false,
        };
        let with = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, v.parse().unwrap());
            }
            h
        };
        let host = ("host", "localhost:8080");
        for origin in [
            "http://localhost:5173",
            "http://localhost:8081",
            "https://localhost:8080",
            "http://localhost",
        ] {
            assert!(
                !browser_on_this_machine(&here, &with(&[host, ("origin", origin)])),
                "{origin}"
            );
            assert!(
                !browser_on_this_machine(
                    &here,
                    &with(&[host, ("origin", origin), ("sec-fetch-site", "same-site")])
                ),
                "{origin}"
            );
        }
        assert!(browser_on_this_machine(
            &here,
            &with(&[host, ("origin", "http://localhost:8080")])
        ));
        assert!(browser_on_this_machine(
            &here,
            &with(&[
                host,
                ("origin", "http://localhost:8080"),
                ("sec-fetch-site", "same-origin")
            ])
        ));
        // Served over TLS: only the https origin is its own.
        let tls = Client {
            https: true,
            ..here.clone()
        };
        assert!(!browser_on_this_machine(
            &tls,
            &with(&[host, ("origin", "http://localhost:8080")])
        ));
        assert!(browser_on_this_machine(
            &tls,
            &with(&[host, ("origin", "https://localhost:8080")])
        ));
    }
}
