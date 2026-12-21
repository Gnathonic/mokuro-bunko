//! PROPFIND: property values and the multistatus writer (spec §8.2, §8.3.2).

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::PathBuf;

use parking_lot::Mutex;
use std::collections::HashMap;

use bunko_core::reader_tree::Caller;

use crate::locks::LockManager;
use crate::resource::{
    FileKind, Resource, Roots, content_type, now_secs, push_http_date, push_rfc3339,
};
#[cfg(test)]
use crate::resource::{http_date, rfc3339};
use crate::xml::{self, DAV_NS, Element};

/// What a PROPFIND asks for.
#[derive(Debug, Clone)]
pub enum Mode {
    AllProp,
    /// RFC `<propname/>` (and WsgiDAV's `<name/>`): names only.
    PropName,
    Named(Vec<Element>),
}

/// Parse a PROPFIND body (WsgiDAV rules): `None` = 400.
pub fn parse_mode(body: &[u8]) -> Option<Mode> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Some(Mode::AllProp);
    }
    let root = xml::parse(body).ok()?;
    if !root.is_dav("propfind") {
        return None;
    }
    let mut mode: Option<Mode> = None;
    for child in &root.children {
        if child.is_dav("allprop") {
            if mode.is_some() {
                return None;
            }
            mode = Some(Mode::AllProp);
        } else if child.is_dav("propname") || child.is_dav("name") {
            if mode.is_some() {
                return None;
            }
            mode = Some(Mode::PropName);
        } else if child.is_dav("prop") {
            match &mut mode {
                None => mode = Some(Mode::Named(child.children.clone())),
                Some(Mode::Named(list)) => list.extend(child.children.iter().cloned()),
                Some(_) => return None,
            }
        }
        // <include> and unknown elements: ignored.
    }
    // A propfind with no recognised child: WsgiDAV answers "named" with an empty list.
    Some(mode.unwrap_or(Mode::Named(Vec::new())))
}

const FILE_PROPS: [&str; 7] = [
    "resourcetype",
    "creationdate",
    "getcontentlength",
    "getcontenttype",
    "getlastmodified",
    "displayname",
    "getetag",
];
const FOLDER_PROPS: [&str; 5] = [
    "resourcetype",
    "creationdate",
    "getlastmodified",
    "displayname",
    "getetag",
];

/// In-memory dead properties (WsgiDAV `PropertyManager`), keyed by lock key. Lost on
/// restart, as in 0.5.2. Bounded.
#[derive(Debug, Default)]
pub struct DeadProps {
    map: Mutex<HashMap<String, Vec<Element>>>,
}

pub const MAX_DEAD_RESOURCES: usize = 10_000;
pub const MAX_DEAD_PER_RESOURCE: usize = 64;
/// What one resource's properties come to together, as XML: a client's own notes
/// (Windows keeps four short values on each file).
pub const MAX_DEAD_BYTES: usize = 4096;

fn xml_len(e: &Element) -> usize {
    let mut s = String::new();
    e.to_xml(&mut s);
    s.len()
}

impl DeadProps {
    pub fn get(&self, key: &str, ns: Option<&str>, local: &str) -> Option<Element> {
        self.map
            .lock()
            .get(key)?
            .iter()
            .find(|e| e.ns.as_deref() == ns && e.local == local)
            .cloned()
    }

    /// Set (`Some`) or remove (`None`) one property. `false` when the store is full.
    pub fn set(&self, key: &str, ns: Option<&str>, local: &str, value: Option<Element>) -> bool {
        let mut map = self.map.lock();
        if value.is_some() && !map.contains_key(key) && map.len() >= MAX_DEAD_RESOURCES {
            return false;
        }
        let list = map.entry(key.to_string()).or_default();
        let same = |e: &Element| e.ns.as_deref() == ns && e.local == local;
        // Refused, a new value leaves the one there.
        if let Some(v) = &value {
            let others = list.iter().filter(|e| !same(e));
            let bytes: usize = others.clone().chain([v]).map(xml_len).sum();
            if others.count() >= MAX_DEAD_PER_RESOURCE || bytes > MAX_DEAD_BYTES {
                if list.is_empty() {
                    map.remove(key);
                }
                return false;
            }
        }
        list.retain(|e| !same(e));
        list.extend(value);
        if list.is_empty() {
            map.remove(key);
        }
        true
    }

    pub fn remove_tree(&self, key: &str) {
        let prefix = format!("{}/", key.trim_end_matches('/'));
        self.map
            .lock()
            .retain(|k, _| k != key && !k.starts_with(&prefix));
    }

    pub fn can_hold(&self, key: &str, value: &Element) -> bool {
        let map = self.map.lock();
        (map.contains_key(key) || map.len() < MAX_DEAD_RESOURCES)
            && xml_len(value) <= MAX_DEAD_BYTES
    }
}

/// The lock / dead-property key of a resource: its normalised path, with the username for
/// a per-user file or folder (so two users' copies at the same URL are distinct).
pub fn resource_key(res: &Resource, username: Option<&str>) -> String {
    let path = crate::paths::normalize(res.path());
    match res.kind() {
        Some(FileKind::Progress | FileKind::Personal) => {
            format!("{path}\0{}", username.unwrap_or(""))
        }
        _ => path,
    }
}

/// Everything property values may consult besides the resource itself.
pub struct PropCtx<'a> {
    /// Whose per-user tree a listing shows (`None`: the shared, anonymous view).
    pub caller: Option<Caller<'a>>,
    pub locks: Option<&'a LockManager>,
    pub dead: Option<&'a DeadProps>,
    /// Where a walk renders the physical personal files it hides from `caller` (the
    /// shared cache keeps them for the cloud-root owner, D27).
    pub hidden_personal: Option<&'a RefCell<String>>,
}

impl PropCtx<'_> {
    fn username(&self) -> Option<&str> {
        self.caller.map(|c| c.username)
    }
}

/// Reusable scratch buffers for [`write_response_with`], avoiding per-resource allocations
/// during multi-entry PROPFIND walks.
#[derive(Default)]
struct ResponseScratch {
    ok: String,
    missing: String,
}

/// One `<D:response>` for `res`.
pub fn write_response(out: &mut String, res: &Resource, mode: &Mode, ctx: &PropCtx<'_>) {
    let mut scratch = ResponseScratch::default();
    write_response_with(out, res, mode, ctx, &mut scratch);
}

fn write_response_with(
    out: &mut String,
    res: &Resource,
    mode: &Mode,
    ctx: &PropCtx<'_>,
    scratch: &mut ResponseScratch,
) {
    out.push_str("<D:response><D:href>");
    crate::paths::push_href(out, res.path(), res.is_collection());
    out.push_str("</D:href>");
    let names: &[&str] = if res.is_collection() {
        &FOLDER_PROPS
    } else {
        &FILE_PROPS
    };
    match mode {
        Mode::AllProp => {
            if !matches!(res, Resource::Virtual { .. }) {
                // Every property in FOLDER_PROPS / FILE_PROPS is present on physical
                // folders and files, so stream directly into `out` with no scratch copy.
                out.push_str("<D:propstat><D:prop>");
                for name in names {
                    let present = write_live_prop(out, res, name);
                    debug_assert!(present);
                }
                out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
            } else {
                scratch.ok.clear();
                scratch.missing.clear();
                for name in names {
                    if !write_live_prop(&mut scratch.ok, res, name) {
                        push_prop(&mut scratch.missing, Some(DAV_NS), name, None);
                    }
                }
                push_propstat(out, &scratch.ok, "200 OK");
                push_propstat(out, &scratch.missing, "404 Not Found");
            }
        }
        Mode::PropName => {
            out.push_str("<D:propstat><D:prop>");
            for name in names {
                xml::push_prop_open_tag(out, Some(DAV_NS), name, true);
            }
            out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
        }
        Mode::Named(list) => {
            scratch.ok.clear();
            scratch.missing.clear();
            for el in list {
                let ns = el.ns.as_deref();
                if ns == Some(DAV_NS) {
                    match el.local.as_str() {
                        "lockdiscovery" => match ctx.locks {
                            Some(l) => {
                                let v = lockdiscovery(res, l, ctx.username());
                                push_prop(&mut scratch.ok, ns, &el.local, Some(v.as_str()));
                            }
                            None => push_prop(&mut scratch.missing, ns, &el.local, None),
                        },
                        "supportedlock" => {
                            push_prop(&mut scratch.ok, ns, &el.local, Some(SUPPORTED_LOCK));
                        }
                        name => {
                            if !write_live_prop(&mut scratch.ok, res, name) {
                                push_prop(&mut scratch.missing, ns, name, None);
                            }
                        }
                    }
                } else {
                    let value = ctx
                        .dead
                        .and_then(|d| d.get(&resource_key(res, ctx.username()), ns, &el.local))
                        .map(|e| dead_inner(&e));
                    match value {
                        Some(v) => push_prop(&mut scratch.ok, ns, &el.local, Some(v.as_str())),
                        None => push_prop(&mut scratch.missing, ns, &el.local, None),
                    }
                }
            }
            push_propstat(out, &scratch.ok, "200 OK");
            push_propstat(out, &scratch.missing, "404 Not Found");
        }
    }
    out.push_str("</D:response>");
}

fn push_prop(out: &mut String, ns: Option<&str>, local: &str, value: Option<&str>) {
    match value {
        Some("") | None => xml::push_prop_open_tag(out, ns, local, true),
        Some(v) => {
            xml::push_prop_open_tag(out, ns, local, false);
            out.push_str(v);
            xml::push_prop_close_tag(out, ns, local);
        }
    }
}

/// Write a `DAV:` live property element (`<D:name>...</D:name>` or `<D:name />`) directly
/// into `out`. Returns `false` (leaving `out` unchanged) when `res` has no such property.
fn write_live_prop(out: &mut String, res: &Resource, name: &str) -> bool {
    match name {
        "resourcetype" => {
            if res.is_collection() {
                out.push_str("<D:resourcetype><D:collection /></D:resourcetype>");
            } else {
                out.push_str("<D:resourcetype />");
            }
            true
        }
        "creationdate" => {
            out.push_str("<D:creationdate>");
            push_rfc3339(
                out,
                res.stat().map(|s| s.ctime_secs).unwrap_or_else(now_secs),
            );
            out.push_str("</D:creationdate>");
            true
        }
        "getcontentlength" => match res {
            Resource::File { stat, .. } => {
                let _ = write!(
                    out,
                    "<D:getcontentlength>{}</D:getcontentlength>",
                    stat.size
                );
                true
            }
            _ => false,
        },
        "getcontenttype" => match res {
            Resource::File { phys, .. } => {
                let ct = match phys.file_name().and_then(|n| n.to_str()) {
                    Some(n) => content_type(n),
                    None => content_type(&crate::paths::file_name(phys)),
                };
                out.push_str("<D:getcontenttype>");
                out.push_str(ct);
                out.push_str("</D:getcontenttype>");
                true
            }
            _ => false,
        },
        "getlastmodified" => {
            out.push_str("<D:getlastmodified>");
            push_http_date(out, res.last_modified());
            out.push_str("</D:getlastmodified>");
            true
        }
        "displayname" => {
            let borrowed: Option<&str> = match res {
                Resource::Virtual { path } => {
                    let trimmed = path.trim_matches('/');
                    if trimmed.is_empty() {
                        Some("mokuro-bunko")
                    } else {
                        Some(crate::paths::uri_name(path))
                    }
                }
                Resource::Folder { phys, .. } | Resource::File { phys, .. } => {
                    phys.file_name().and_then(|n| n.to_str())
                }
            };
            let owned;
            let dn = match borrowed {
                Some(s) => s,
                None => {
                    owned = res.display_name();
                    owned.as_str()
                }
            };
            if dn.is_empty() {
                out.push_str("<D:displayname />");
            } else {
                out.push_str("<D:displayname>");
                xml::push_escaped_text(out, dn);
                out.push_str("</D:displayname>");
            }
            true
        }
        "getetag" => match res {
            Resource::Folder { stat, .. } => {
                let _ = write!(out, "<D:getetag>{:.6}</D:getetag>", stat.mtime_f64());
                true
            }
            Resource::File { stat, .. } => {
                let _ = write!(
                    out,
                    "<D:getetag>{:.6}-{}</D:getetag>",
                    stat.mtime_f64(),
                    stat.size
                );
                true
            }
            Resource::Virtual { .. } => false,
        },
        _ => false,
    }
}

pub fn push_propstat(out: &mut String, props: &str, status: &str) {
    if props.is_empty() {
        return;
    }
    out.push_str("<D:propstat><D:prop>");
    out.push_str(props);
    out.push_str("</D:prop><D:status>HTTP/1.1 ");
    out.push_str(status);
    out.push_str("</D:status></D:propstat>");
}

/// A dead property's stored element, re-serialised as the content of its own element.
fn dead_inner(el: &Element) -> String {
    let mut s = xml::escape_text(&el.text);
    for c in &el.children {
        c.to_xml(&mut s);
    }
    s
}

/// The inner XML of a `DAV:` live property, or `None` when the resource has none.
#[cfg(test)]
pub fn live_value(res: &Resource, name: &str) -> Option<String> {
    let stat = res.stat();
    match name {
        "resourcetype" => Some(if res.is_collection() {
            "<D:collection />".to_string()
        } else {
            String::new()
        }),
        "creationdate" => Some(rfc3339(stat.map(|s| s.ctime_secs).unwrap_or_else(now_secs))),
        "getcontentlength" => match res {
            Resource::File { stat, .. } => Some(stat.size.to_string()),
            _ => None,
        },
        "getcontenttype" => match res {
            Resource::File { phys, .. } => {
                Some(content_type(&crate::paths::file_name(phys)).to_string())
            }
            _ => None,
        },
        "getlastmodified" => Some(http_date(res.last_modified())),
        "displayname" => Some(xml::escape_text(&res.display_name())),
        "getetag" => res.etag().map(|e| xml::escape_text(&e)),
        _ => None,
    }
}

pub const SUPPORTED_LOCK: &str = "<D:lockentry><D:lockscope><D:exclusive /></D:lockscope><D:locktype><D:write /></D:locktype></D:lockentry><D:lockentry><D:lockscope><D:shared /></D:lockscope><D:locktype><D:write /></D:locktype></D:lockentry>";

/// `<D:activelock>` elements of the locks set on `res`.
pub fn lockdiscovery(res: &Resource, locks: &LockManager, username: Option<&str>) -> String {
    let mut out = String::new();
    for lock in locks.locks_on(&resource_key(res, username)) {
        out.push_str(&activelock(&lock));
    }
    out
}

pub fn activelock(lock: &crate::locks::Lock) -> String {
    format!(
        "<D:activelock><D:locktype><D:write /></D:locktype><D:lockscope><D:{} /></D:lockscope><D:depth>{}</D:depth>{}<D:timeout>{}</D:timeout><D:locktoken><D:href>{}</D:href></D:locktoken><D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock>",
        lock.scope.as_str(),
        if lock.infinite_depth { "infinity" } else { "0" },
        lock.owner_xml,
        lock.timeout_text(),
        xml::escape_text(&lock.token),
        xml::escape_text(&lock.root_href),
    )
}

/// Walk `res` to `depth` (`0`, `1`, or `None` = infinity) in pre-order, writing one
/// response per resource into `sink` in chunks. Blocking (stats and directory reads).
pub fn walk(
    roots: &Roots,
    res: &Resource,
    depth: Option<u32>,
    mode: &Mode,
    ctx: &PropCtx<'_>,
    sink: &mut dyn FnMut(&str),
) {
    let cap = if depth == Some(0) || !res.is_collection() {
        1024
    } else if depth == Some(1) {
        8 * 1024
    } else {
        64 * 1024
    };
    let mut buf = String::with_capacity(cap);
    let mut scratch = ResponseScratch::default();
    let mut ancestors: Vec<PathBuf> = Vec::new();
    // `ancestors` is only consulted when descending beyond depth 1 (i.e. Depth: infinity),
    // so skip the `canonicalize` syscall for Depth 0 and Depth 1 walks.
    if depth.is_none() || depth.is_some_and(|d| d > 1) {
        match res.phys() {
            Some(p) => ancestors.extend(bunko_store::fs::canonicalize(p).ok()),
            // The virtual roots list the library itself.
            None => ancestors.push(roots.library.clone()),
        }
    }
    walk_inner(
        roots,
        res,
        depth,
        mode,
        ctx,
        sink,
        &mut buf,
        &mut scratch,
        &mut ancestors,
    );
    if !buf.is_empty() {
        sink(&buf);
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_inner(
    roots: &Roots,
    res: &Resource,
    depth: Option<u32>,
    mode: &Mode,
    ctx: &PropCtx<'_>,
    sink: &mut dyn FnMut(&str),
    buf: &mut String,
    scratch: &mut ResponseScratch,
    ancestors: &mut Vec<PathBuf>,
) {
    write_response_with(buf, res, mode, ctx, scratch);
    if buf.len() >= 64 * 1024 {
        sink(buf);
        buf.clear();
    }
    if !res.is_collection() || depth == Some(0) {
        return;
    }
    let child_depth = depth.map(|d| d.saturating_sub(1));
    let members = match ctx.hidden_personal {
        Some(tail) => {
            let mut hidden = Vec::new();
            let members = roots.members_hiding(res, ctx.caller, Some(&mut hidden));
            let mut tail = tail.borrow_mut();
            for res in &hidden {
                write_response_with(&mut tail, res, mode, ctx, scratch);
            }
            members
        }
        None => roots.members(res, ctx.caller),
    };
    for child in members {
        if !child.is_collection() || child_depth == Some(0) {
            write_response_with(buf, &child, mode, ctx, scratch);
            if buf.len() >= 64 * 1024 {
                sink(buf);
                buf.clear();
            }
            continue;
        }
        match &child {
            Resource::Folder { .. } => match roots.walkable(&child, ancestors, ctx.caller) {
                Some(canon) => {
                    ancestors.push(canon);
                    walk_inner(
                        roots,
                        &child,
                        child_depth,
                        mode,
                        ctx,
                        sink,
                        buf,
                        scratch,
                        ancestors,
                    );
                    ancestors.pop();
                }
                // Listed, not descended (symlink out of the library, or a loop).
                None => write_response_with(buf, &child, mode, ctx, scratch),
            },
            _ => walk_inner(
                roots,
                &child,
                child_depth,
                mode,
                ctx,
                sink,
                buf,
                scratch,
                ancestors,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::Stat;

    /// Reference serializer using the pre-optimization `live_value` + `prop_open_tag` path,
    /// pinned to verify byte-identical XML output across resource kinds and modes.
    fn reference_write_response(res: &Resource, mode: &Mode, ctx: &PropCtx<'_>) -> String {
        let mut out = String::new();
        out.push_str("<D:response><D:href>");
        out.push_str(&xml::escape_text(&res.href()));
        out.push_str("</D:href>");
        let names: &[&str] = if res.is_collection() {
            &FOLDER_PROPS
        } else {
            &FILE_PROPS
        };
        let push =
            |buf: &mut String, ns: Option<&str>, local: &str, value: Option<&str>| match value {
                Some("") | None => buf.push_str(&xml::prop_open_tag(ns, local, true)),
                Some(v) => {
                    buf.push_str(&xml::prop_open_tag(ns, local, false));
                    buf.push_str(v);
                    buf.push_str(&xml::prop_close_tag(ns, local));
                }
            };
        match mode {
            Mode::AllProp => {
                let mut ok = String::new();
                let mut missing = String::new();
                for name in names {
                    match live_value(res, name) {
                        Some(v) => push(&mut ok, Some(DAV_NS), name, Some(v.as_str())),
                        None => push(&mut missing, Some(DAV_NS), name, None),
                    }
                }
                push_propstat(&mut out, &ok, "200 OK");
                push_propstat(&mut out, &missing, "404 Not Found");
            }
            Mode::PropName => {
                let mut ok = String::new();
                for name in names {
                    push(&mut ok, Some(DAV_NS), name, None);
                }
                push_propstat(&mut out, &ok, "200 OK");
            }
            Mode::Named(list) => {
                let mut ok = String::new();
                let mut missing = String::new();
                for el in list {
                    let ns = el.ns.as_deref();
                    let value = if ns == Some(DAV_NS) {
                        match el.local.as_str() {
                            "lockdiscovery" => {
                                ctx.locks.map(|l| lockdiscovery(res, l, ctx.username()))
                            }
                            "supportedlock" => Some(SUPPORTED_LOCK.to_string()),
                            name => live_value(res, name),
                        }
                    } else {
                        ctx.dead
                            .and_then(|d| d.get(&resource_key(res, ctx.username()), ns, &el.local))
                            .map(|e| dead_inner(&e))
                    };
                    match value {
                        Some(v) => push(&mut ok, ns, &el.local, Some(v.as_str())),
                        None => push(&mut missing, ns, &el.local, None),
                    }
                }
                push_propstat(&mut out, &ok, "200 OK");
                push_propstat(&mut out, &missing, "404 Not Found");
            }
        }
        out.push_str("</D:response>");
        out
    }

    #[test]
    fn direct_propfind_response_is_byte_identical_to_reference() {
        let folder_stat = Stat {
            size: 4096,
            mtime_secs: 1_790_878_208,
            mtime_nanos: 881_310_000,
            ctime_secs: 1_790_878_000,
            is_dir: true,
        };
        let file_stat = Stat {
            size: 123_456,
            mtime_secs: 1_790_878_208,
            mtime_nanos: 500_000_000,
            ctime_secs: 1_790_878_100,
            is_dir: false,
        };
        let resources = [
            Resource::Folder {
                path: "/mokuro-reader/A & B <日本語>".into(),
                phys: PathBuf::from("/lib/A & B <日本語>"),
                stat: folder_stat,
                kind: FileKind::Library,
            },
            Resource::File {
                path: "/mokuro-reader/A & B/Vol #1 & <2>.CBZ".into(),
                phys: PathBuf::from("/lib/A & B/Vol #1 & <2>.CBZ"),
                stat: file_stat,
                kind: FileKind::Library,
            },
            Resource::File {
                path: "/mokuro-reader/S/Vol.mokuro.gz".into(),
                phys: PathBuf::from("/lib/S/Vol.mokuro.gz"),
                stat: file_stat,
                kind: FileKind::Library,
            },
        ];
        let locks = LockManager::default();
        let dead = DeadProps::default();
        let ctx = PropCtx {
            caller: None,
            locks: Some(&locks),
            dead: Some(&dead),
            hidden_personal: None,
        };
        let named = Mode::Named(vec![
            Element {
                ns: Some(DAV_NS.into()),
                local: "displayname".into(),
                children: vec![],
                text: String::new(),
            },
            Element {
                ns: Some(DAV_NS.into()),
                local: "getcontentlength".into(),
                children: vec![],
                text: String::new(),
            },
            Element {
                ns: Some(DAV_NS.into()),
                local: "getetag".into(),
                children: vec![],
                text: String::new(),
            },
            Element {
                ns: Some(DAV_NS.into()),
                local: "supportedlock".into(),
                children: vec![],
                text: String::new(),
            },
            Element {
                ns: Some("urn:custom".into()),
                local: "missing".into(),
                children: vec![],
                text: String::new(),
            },
        ]);
        let modes = [Mode::AllProp, Mode::PropName, named];
        let mut scratch = ResponseScratch::default();
        for res in &resources {
            for mode in &modes {
                let mut got = String::new();
                write_response_with(&mut got, res, mode, &ctx, &mut scratch);
                let want = reference_write_response(res, mode, &ctx);
                assert_eq!(got, want, "mismatch for {} in {mode:?}", res.path());
            }
        }
    }
}

#[cfg(test)]
#[path = "propfind_diff.rs"]
mod diff;
