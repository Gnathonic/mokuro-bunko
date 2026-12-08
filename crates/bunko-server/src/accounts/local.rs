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

use http::{HeaderMap, header};

use super::util::Client;
use crate::core::Core;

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
/// headers name a different one. An unknown peer (no `ConnectInfo`) is not local.
pub fn is_local(client: &Client) -> bool {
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

/// No page of another origin is behind the request: an `Origin`, when present, is this
/// server's own (it names the request's `Host`), and a `Sec-Fetch-Site`, when present,
/// is `same-origin` or `none` (a typed address, a bookmark). A request with neither
/// (curl, a top-level navigation) passes.
fn not_cross_origin(headers: &HeaderMap) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let own = match (origin.to_str(), host) {
            (Ok(o), Some(h)) => crate::http::csrf::origin_names_host(o, h),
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
/// code-free setup, the folder browser and the passwordless sign-in go by it.
pub fn browser_on_this_machine(client: &Client, headers: &HeaderMap) -> bool {
    is_local(client)
        && host_header_is_local(headers)
        && !FORWARDED.iter().any(|h| headers.contains_key(*h))
        && not_cross_origin(headers)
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
/// known: not local) and the client address the server resolved for it.
pub fn request_on_this_machine(
    peer: Option<std::net::IpAddr>,
    client_ip: &str,
    headers: &HeaderMap,
) -> bool {
    let Some(peer) = peer else {
        return false;
    };
    let client = Client {
        peer,
        peer_known: true,
        ip: client_ip.to_string(),
    };
    browser_on_this_machine(&client, headers)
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
        };
        assert!(!browser_on_this_machine(&far, &HeaderMap::new()));
    }
}
