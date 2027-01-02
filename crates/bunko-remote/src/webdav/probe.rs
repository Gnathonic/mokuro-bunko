//! The capability probe run at connect (spec §6 "WebDAV gotchas"), and two that run when a
//! name first needs them: which names the server keeps ([`names`]), and which ones a MOVE can
//! give a file ([`lands`]).
//!
//! Everything they write lives in folders of their own inside the library folder ([`DIR`],
//! [`NAMES_DIR`], [`MOVES_DIR`]) and is removed at the end. A missing library folder leaves the
//! write probes for later: `create_root` runs the probe again once it exists.

use percent_encoding::{percent_decode_str, percent_encode};
use reqwest::{RequestBuilder, Response};

use super::{
    LONGEST_NAME, PROBING, SEGMENT, WebDavBackend, join_pid, net_err, split_pid, status_err,
    temp_name, unique_token, xml,
};
use crate::backend::{BErr, HashKind};

/// What a WebDAV server can do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The folder URL exists (otherwise nothing below was probed).
    pub folder_exists: bool,
    /// The probe could create files there.
    pub writable: bool,
    /// `X-Mokuro-Put` on OPTIONS: a Bunko server.
    pub bunko: bool,
    /// PROPFIND `Depth: infinity` lists what is in a folder of the folder asked about, too.
    pub depth_infinity: bool,
    /// `Range: bytes=0-0` answered 206.
    pub range: bool,
    /// Files carry strong ETags.
    pub strong_etags: bool,
    /// A wrong `If-Match` on PUT gives 412 and the right one succeeds.
    pub if_match: bool,
    /// How the `ETag` of a PUT's answer reads in a listing (the Status fast path
    /// takes the new version from it instead of a PROPFIND).
    pub put_etag: PutEtag,
    /// `If-None-Match: *` on PUT gives 412 for an existing name and succeeds for a new one.
    pub if_none_match: bool,
    /// `Some(false)` when `.bunko-probe-aa` found `.bunko-probe-Aa`.
    pub case_sensitive: Option<bool>,
    /// A create and an in-place write two levels down both change the folder's ETag.
    pub nested_propagation: bool,
    /// The hash `oc:checksums` reported for the probe file.
    pub hash_kind: Option<HashKind>,
    /// A MOVE puts a file in place, and never over another one with `Overwrite: F`. Not asked
    /// where the path of the library folder has a sign in it that a MOVE may lose.
    pub moves: bool,
    /// Only with the bare path as its `Destination`: a server behind a proxy may not know the
    /// address Bunko has.
    pub path_destination: bool,
}

/// The signs in a name that a server may read in another way in a `Destination` than in the
/// address of a request, each with the piece of a name it is tried with. `␛0` is how the ASCII
/// control characters start as Bunko shows them; the tab stands for them.
const SIGNS: [(&str, &str); 6] = [
    ("#", "#"),
    ("%", "%41"),
    ("+", "+"),
    ("?", "?"),
    (";", ";"),
    ("␛0", "␛009"),
];

/// A piece of a name with those of the [`SIGNS`] that are in `path`.
pub(super) fn signs(path: &str) -> String {
    let there = SIGNS.iter().filter(|(sign, _)| path.contains(sign));
    there.map(|(_, piece)| *piece).collect()
}

/// How the `ETag` a PUT answers with relates to the `getetag` a listing then reports
/// for the file, as the probe saw it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PutEtag {
    /// No `ETag`, a weak one, or another value than the listing's: a stat follows.
    #[default]
    Unusable,
    /// The same text.
    Same,
    /// The listing's text is the `ETag` without its quotes (a `getetag` some servers
    /// send unquoted).
    Unquoted,
}

impl PutEtag {
    /// The version a listing would report, from a PUT answer's `ETag` header.
    pub fn listing_form(self, header: Option<&str>) -> Option<String> {
        let h = header?.trim();
        if h.is_empty() || h.starts_with("W/") {
            return None;
        }
        match self {
            PutEtag::Unusable => None,
            PutEtag::Same => Some(h.to_string()),
            PutEtag::Unquoted => h
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .filter(|t| !t.is_empty())
                .map(str::to_string),
        }
    }

    /// Compare the `ETag` a PUT answered with to the `getetag` listed after it.
    fn judge(header: Option<&str>, listed: Option<&str>) -> PutEtag {
        let (Some(h), Some(l)) = (header.map(str::trim), listed) else {
            return PutEtag::Unusable;
        };
        if h.starts_with("W/") || l.starts_with("W/") {
            PutEtag::Unusable
        } else if h == l {
            PutEtag::Same
        } else if h.len() == l.len() + 2
            && h.starts_with('"')
            && h.ends_with('"')
            && &h[1..h.len() - 1] == l
        {
            PutEtag::Unquoted
        } else {
            PutEtag::Unusable
        }
    }
}

const DIR: &str = ".bunko-probe-d";

/// The name probe's folder. Not [`DIR`]: a server may take one of its files and then
/// not delete it, and the next connect probe must not find its own folder taken.
const NAMES_DIR: &str = ".bunko-probe-names";

/// The folder of [`lands`]. A server may not delete a file in it either.
const MOVES_DIR: &str = ".bunko-probe-moves";

/// Send a request of the probe. A failure that can pass is no answer: the request goes again, up
/// to three times, after a pause (of a second at first, with the usual 30 for a request). Then
/// it is the probe's failure, and the probe runs again later. Only what the server says each
/// time of an error of its own is an answer; about a MOVE, [`rename`] asks. A 401 is one at
/// once: servers lock an account after a few refused passwords.
pub(super) async fn send(
    b: &WebDavBackend,
    m: &str,
    req: RequestBuilder,
) -> Result<Response, BErr> {
    let req = req.timeout(b.probe_timeout);
    let mut pause = b.probe_timeout / 30;
    let mut left = 3;
    loop {
        let e = match req.try_clone().expect("a body of bytes").send().await {
            Ok(resp) => {
                let s = resp.status().as_u16();
                let own = matches!(s, 500 | 501 | 507) || s == 502 && m == "MOVE";
                if s == 401 || !passing(s) || own && (left == 0 || m == "MOVE") {
                    return Ok(resp);
                }
                status_err(&resp)
            }
            Err(e) => net_err(e),
        };
        let wait = match e {
            BErr::Throttled(Some(asked)) => asked,
            _ => pause,
        };
        if left == 0 || wait > b.probe_timeout {
            return Err(e);
        }
        tokio::time::sleep(wait).await;
        pause *= 2;
        left -= 1;
    }
}

pub(super) async fn run(b: &WebDavBackend) -> Result<Probe, BErr> {
    let mut p = Probe::default();
    let opts = b.send("OPTIONS", &b.url("", true)?, &[], None).await?;
    p.bunko = opts.headers().contains_key("x-mokuro-put");
    if p.bunko && !b.allow_bunko {
        // Before anything is written there.
        return Err(BErr::Fatal(super::BUNKO_BACKEND_REFUSED.into()));
    }
    // 401: not a second time, servers lock an account after a few refused passwords.
    if matches!(opts.status().as_u16(), 401 | 408 | 423 | 429 | 502..=504) {
        return Err(status_err(&opts));
    }
    match b.stat_node("", true).await? {
        (Some(n), _) if n.is_dir => p.folder_exists = true,
        _ => return Ok(p),
    }
    let asked = PROBING.scope(true, async {
        let made = make_dir(b, DIR).await?;
        // 405: a leftover the server does not delete, or not now. Its files are written again.
        // Another refusal is the answer (a read-only folder, a full storage).
        if !matches!(made.status().as_u16(), 200..=299 | 405) {
            return Ok(());
        }
        let r = write_probes(b, &mut p).await;
        b.delete_quietly(DIR, true).await;
        r
    });
    asked.await?;
    Ok(p)
}

/// The probe folder `dir`, made new: the answer of its MKCOL.
async fn make_dir(b: &WebDavBackend, dir: &str) -> Result<Response, BErr> {
    let resp = mkcol(b, dir).await?;
    if resp.status().as_u16() != 405 {
        return Ok(resp);
    }
    // A leftover from an interrupted probe.
    b.delete_quietly(dir, true).await;
    mkcol(b, dir).await
}

async fn mkcol(b: &WebDavBackend, pid: &str) -> Result<Response, BErr> {
    b.send("MKCOL", &b.url(pid, true)?, &[], None).await
}

/// PUT `body` to `pid` with `headers`; the status.
async fn put(
    b: &WebDavBackend,
    pid: &str,
    body: &'static [u8],
    headers: &[(&str, String)],
) -> Result<u16, BErr> {
    Ok(put_tagged(b, pid, body, headers).await?.0)
}

/// [`put`], with the `ETag` the answer carries.
async fn put_tagged(
    b: &WebDavBackend,
    pid: &str,
    body: &'static [u8],
    headers: &[(&str, String)],
) -> Result<(u16, Option<String>), BErr> {
    let resp = put_answer(b, pid, body, headers).await?;
    let tag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((resp.status().as_u16(), tag))
}

async fn put_answer(
    b: &WebDavBackend,
    pid: &str,
    body: &'static [u8],
    headers: &[(&str, String)],
) -> Result<Response, BErr> {
    let mut h: Vec<(&str, String)> = vec![("content-length", body.len().to_string())];
    h.extend(headers.iter().cloned());
    let resp = b
        .send("PUT", &b.url(pid, false)?, &h, Some(body.into()))
        .await?;
    if resp.headers().contains_key("x-mokuro-put") {
        // Bunko answers .cbz PUTs with it; harmless to notice on any PUT.
        tracing::debug!("webdav probe: X-Mokuro-Put on PUT");
    }
    Ok(resp)
}

/// The ETag the server reports for the file (`dir`: the folder) `pid` (no fallback).
async fn etag(b: &WebDavBackend, pid: &str, dir: bool) -> Result<Option<String>, BErr> {
    Ok(raw_entry(b, pid, dir).await?.and_then(|e| e.etag))
}

async fn raw_entry(b: &WebDavBackend, pid: &str, dir: bool) -> Result<Option<xml::DavEntry>, BErr> {
    let mut first = None;
    match b
        .propfind(pid, dir, "0", xml::PROPFIND_NODE, &mut |e| {
            if first.is_none() {
                first = Some(e);
            }
        })
        .await
    {
        Ok(_) => Ok(first),
        Err(BErr::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn write_probes(b: &WebDavBackend, p: &mut Probe) -> Result<(), BErr> {
    let file = format!("{DIR}/.bunko-probe-Aa");
    let first = put_answer(b, &file, b"bunko-probe", &[]).await?;
    if !first.status().is_success() {
        return Ok(());
    }
    p.writable = true;
    let Some(entry) = raw_entry(b, &file, false).await? else {
        return Ok(());
    };
    let tag = entry.etag.clone();
    p.strong_etags = tag.as_deref().is_some_and(|t| !t.starts_with("W/"));
    p.hash_kind = entry
        .checksums
        .as_deref()
        .and_then(xml::best_checksum)
        .map(|(k, _)| k);

    // Range.
    let r = b
        .send(
            "GET",
            &b.url(&file, false)?,
            &[("range", "bytes=0-0".into())],
            None,
        )
        .await?;
    p.range = r.status().as_u16() == 206;
    drop(r);

    // If-Match: a wrong tag must fail, the right one must pass.
    let wrong = put(
        b,
        &file,
        b"bunko-probe-2",
        &[("if-match", "\"bunko-probe-wrong-tag\"".into())],
    )
    .await?;
    if wrong == 412 && p.strong_etags {
        // Twice: where an answer got lost, the PUT has gone again with the tag it replaced.
        for _ in 0..2 {
            let Some(cur) = etag(b, &file, false).await? else {
                break;
            };
            let right = [("if-match", super::quote_tag(&cur))];
            let (right, put_tag) = put_tagged(b, &file, b"bunko-probe-3", &right).await?;
            p.if_match = (200..300).contains(&right);
            if p.if_match {
                let listed = etag(b, &file, false).await?;
                p.put_etag = PutEtag::judge(put_tag.as_deref(), listed.as_deref());
                break;
            }
        }
    }

    // If-None-Match: * must refuse an existing name and accept a new one.
    let existing = put(b, &file, b"bunko-probe-4", &[("if-none-match", "*".into())]).await?;
    if existing == 412 {
        let new = format!("{DIR}/.bunko-probe-new");
        let if_new = [("if-none-match", "*".to_string())];
        let create = || put(b, &new, b"bunko-probe", &if_new);
        let mut fresh = create().await?;
        if fresh == 412 {
            // It can be there from an interrupted probe.
            b.delete_quietly(&new, false).await;
            fresh = create().await?;
        }
        p.if_none_match = (200..300).contains(&fresh);
    }

    // Case: does the other spelling find the file?
    let other = format!("{DIR}/.bunko-probe-aa");
    let resp = b
        .send(
            "PROPFIND",
            &b.url(&other, false)?,
            &[("depth", "0".into())],
            Some(xml::PROPFIND_NODE.into()),
        )
        .await?;
    p.case_sensitive = match resp.status().as_u16() {
        207 => Some(false),
        404 => Some(true),
        _ => None,
    };
    drop(resp);

    // Nested and in-place change propagation to the folder's ETag.
    let nested = format!("{DIR}/n");
    if matches!(make_dir(b, &nested).await?.status().as_u16(), 201 | 405) {
        let f = format!("{nested}/f");
        let e0 = etag(b, DIR, true).await?;
        let created = put(b, &f, b"one", &[]).await?;
        let e1 = etag(b, DIR, true).await?;
        let rewritten = put(b, &f, b"two!", &[]).await?;
        let e2 = etag(b, DIR, true).await?;
        p.nested_propagation = (200..300).contains(&created)
            && (200..300).contains(&rewritten)
            && e0.is_some()
            && e0 != e1
            && e1 != e2;
        // Some servers answer Depth: infinity like Depth 1.
        let mut deep = false;
        let listed = b
            .propfind(DIR, true, "infinity", xml::PROPFIND_NODE, &mut |e| {
                deep |= b.pid_from_href(&e.href).as_ref() == Some(&f);
            })
            .await;
        p.depth_infinity = listed.is_ok() && deep;
    }

    // A server that reads a sign in the folder's own path in another way would move the file
    // out of the library.
    if !b.signed_base()
        && let Some(by_path) = moves(b, &file).await?
    {
        p.moves = true;
        p.path_destination = by_path;
    }
    Ok(())
}

/// Does a MOVE put a new file over `file`, but not with `Overwrite: F`, and in a free place?
/// `Some(true)`: with the bare path as `Destination`.
///
/// What is there in the end tells, not each answer: one can get lost, and the MOVE goes again
/// and finds nothing to move.
async fn moves(b: &WebDavBackend, file: &str) -> Result<Option<bool>, BErr> {
    // As the files that go this way later are called.
    let new = format!("{DIR}/{}", temp_name(DIR, "probe"));
    let free = format!("{DIR}/.bunko-probe-{}", unique_token());
    match put(b, &new, b"one", &[]).await? {
        200..=299 => {}
        s if passing(s) => return Err(no_probe(s)),
        _ => return Ok(None),
    }
    for by_path in [false, true] {
        if rename(b, &new, file, by_path, "F").await? == 412 {
            rename(b, &new, file, by_path, "T").await?;
            rename(b, file, &free, by_path, "F").await?;
            let there = raw_entry(b, &free, false).await?;
            return Ok((there.and_then(|e| e.size) == Some(3)).then_some(by_path));
        }
    }
    Ok(None)
}

/// MOVE `from` to `to`: the status.
///
/// A server error, or a 401, can pass, or be what the server always says (WsgiDAV: 502 to the
/// address that only its proxy has). It counts when the server takes a plain file right after
/// it, and says it again.
async fn rename(
    b: &WebDavBackend,
    from: &str,
    to: &str,
    by_path: bool,
    overwrite: &str,
) -> Result<u16, BErr> {
    let headers = [
        ("destination", b.destination(to, false, by_path)?),
        ("overwrite", overwrite.to_string()),
    ];
    let url = b.url(from, false)?;
    let ask = async || {
        let resp = b.send("MOVE", &url, &headers, None).await?;
        Ok::<_, BErr>(resp.status().as_u16())
    };
    let status = ask().await?;
    if !passing(status) {
        return Ok(status);
    }
    put_new(b, &join_pid(split_pid(from).0, "plain")).await?;
    tokio::time::sleep(b.probe_timeout / 30).await;
    ask().await
}

/// PUT a small file to `pid`, a name the server takes.
async fn put_new(b: &WebDavBackend, pid: &str) -> Result<(), BErr> {
    match put(b, pid, b"bunko-probe", &[]).await? {
        200..=299 => Ok(()),
        s => Err(no_probe(s)),
    }
}

/// Does a MOVE put a file exactly where it is told to, with the [`signs`] `dir` in the name of
/// the folder and `name` in its own? As with [`names`], an error is no answer: the next name
/// asks again.
pub(super) async fn lands(b: &WebDavBackend, [dir, name]: &[String; 2]) -> Result<bool, BErr> {
    let made = make_dir(b, MOVES_DIR).await?;
    if !matches!(made.status().as_u16(), 200..=299 | 405) {
        return Err(status_err(&made));
    }
    let folder = format!("{MOVES_DIR}/d{dir}x");
    // Never the name of a file from an interrupted probe.
    let to = format!("{folder}/f{name}{}", unique_token());
    let there = async {
        // Where it is refused, no MOVE gets a file into it.
        mkcol(b, &folder).await?;
        let from = format!("{MOVES_DIR}/{}", temp_name(MOVES_DIR, "probe"));
        put_new(b, &from).await?;
        let by_path = b.probe.read().path_destination;
        rename(b, &from, &to, by_path, "F").await?;
        match b.stat_node(&to, false).await {
            // Not a name it takes in an address.
            Err(BErr::Fatal(_)) => Ok(None),
            r => r.map(|(n, _)| n),
        }
    };
    let there = there.await;
    b.delete_quietly(MOVES_DIR, true).await;
    let there = there?.is_some_and(|n| n.pid == to && n.size > 0);
    if !there {
        tracing::warn!(
            "webdav: the server does not move a file to a name like {name:?} in a folder like \
             {dir:?}; others can see it there while Bunko is still uploading it"
        );
    }
    Ok(there)
}

/// What some servers do not keep in a name, or not take at all: what a name holds
/// ([`NameKinds::of`]), or what a server was seen to keep ([`names`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct NameKinds {
    /// `:`, which opens another stream of the file on a Windows disk.
    colon: bool,
    /// `\`, which separates folders on Windows.
    backslash: bool,
    /// An ASCII control character.
    control: bool,
    /// Bytes that are not UTF-8.
    stray_byte: bool,
    /// More bytes than most disks allow ([`LONGEST_NAME`]).
    long: bool,
}

impl NameKinds {
    /// The kinds in `name`, as the bytes the server would get.
    pub fn of(name: &[u8]) -> NameKinds {
        NameKinds {
            colon: name.contains(&b':'),
            backslash: name.contains(&b'\\'),
            control: name.iter().any(u8::is_ascii_control),
            stray_byte: std::str::from_utf8(name).is_err(),
            long: name.len() > LONGEST_NAME,
        }
    }

    /// No kind at all: a name every server keeps.
    pub fn is_empty(self) -> bool {
        self == NameKinds::default()
    }

    /// Is every kind here also in `kept`?
    pub fn within(self, kept: NameKinds) -> bool {
        (!self.colon || kept.colon)
            && (!self.backslash || kept.backslash)
            && (!self.control || kept.control)
            && (!self.stray_byte || kept.stray_byte)
            && (!self.long || kept.long)
    }

    fn add(&mut self, other: NameKinds) {
        self.colon |= other.colon;
        self.backslash |= other.backslash;
        self.control |= other.control;
        self.stray_byte |= other.stray_byte;
        self.long |= other.long;
    }
}

/// The files of the name probe, one of each kind. More than one letter stands before
/// the `:` (`C:` names a drive), and the control characters are the ones servers
/// treat differently: the first, tab, carriage return, the last, and DEL. None starts with
/// a `.`: some servers list no such file.
const NAMES: [&[u8]; 4] = [
    b"bunko-probe-colon:x",
    b"bunko-probe-back\\x",
    b"bunko-probe-control\x01\t\r\x1f\x7fx",
    b"bunko-probe-byte\xffx",
];

/// One byte more than most disks allow, in 98 letters: a server on Windows or macOS counts
/// those.
const LONG: &str = concat!(
    "bunko-probe-long-xx",
    "巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻",
    "巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻巻",
);

/// A name every server takes: while it does, a failure is about the odd name.
const PLAIN: &[u8] = b"plain";

/// How often a request with an odd name may fail in a passing way.
const TRIES: usize = 3;

/// Which kinds of names the server gives back exactly as they were sent.
///
/// Each kind is judged by its own file. One that the server refuses, or takes and then
/// lists under another name or not at all, is not kept: there a name can lead to another
/// file or folder. The others may still be fine. A server whose listing the files break
/// is trusted with none: a name can hide the rest of its folder.
///
/// An error means that the server could not be asked: it takes no file at all now, a
/// plain one included, or the request failed. It is a passing one, and the next new name
/// asks again. A request that fails only for an odd name has answered ([`settled`]), so
/// a server that works is asked once.
pub(super) async fn names(b: &WebDavBackend) -> Result<NameKinds, BErr> {
    let resp = make_dir(b, NAMES_DIR).await?;
    match resp.status().as_u16() {
        // 405: a leftover the server does not delete. Its files are written again.
        200..=299 | 405 => {}
        s if passing(s) => return Err(status_err(&resp)),
        s => return Err(no_probe(s)),
    }
    let r = write_names(b).await;
    b.delete_quietly(NAMES_DIR, true).await;
    if let Ok(kept) = &r {
        tracing::info!(?kept, "webdav name probe");
    }
    r
}

async fn write_names(b: &WebDavBackend) -> Result<NameKinds, BErr> {
    put_plain(b).await?;
    let mut taken = Vec::new();
    for name in NAMES {
        if matches!(settled(b, || put_name(b, name)).await?, Some(200..=299)) {
            taken.push(name);
        }
    }
    let listed = match settled(b, || list_names(b)).await {
        Ok(Some(l)) => l,
        // These names break the server's own listing.
        Ok(None) => return Ok(NameKinds::default()),
        Err(BErr::NotFound) => {
            return Err(BErr::Transient("the probe folder is gone".into()));
        }
        Err(e) => return Err(e),
    };
    if !listed.iter().any(|l| l == PLAIN) {
        // Not the folder just written: another program's doing, not an answer.
        return Err(BErr::Transient("the probe folder changed".into()));
    }
    let mut kept = NameKinds::default();
    for name in taken {
        if listed.iter().any(|l| l == name) {
            kept.add(NameKinds::of(name));
        }
    }
    // The long one last, and a PUT: a MOVE to one makes some servers break off every listing
    // of the folder for a while. What it does to the listing is not laid on the others.
    let long = LONG.as_bytes();
    if matches!(settled(b, || put_name(b, long)).await?, Some(200..=299))
        && let Some(listed) = settled(b, || list_names(b)).await?
        && listed.iter().any(|l| l == long)
    {
        kept.add(NameKinds::of(long));
    }
    Ok(kept)
}

/// The answer to `ask`, a request that has to do with an odd name. When it fails in a
/// passing way, the server is asked for a plain name: if it fails there too, that is
/// the error. If not, `ask` goes again, and `None` means that it failed each time: the
/// odd name is the reason (a proxy answers 502 when its server drops the request).
async fn settled<T, F>(b: &WebDavBackend, mut ask: impl FnMut() -> F) -> Result<Option<T>, BErr>
where
    F: Future<Output = Result<T, BErr>>,
{
    for _ in 0..TRIES {
        match ask().await {
            Err(BErr::Transient(_)) => put_plain(b).await?,
            r => return r.map(Some),
        }
    }
    Ok(None)
}

/// PUT a small file called `name` into the probe folder: the server's answer.
async fn put_name(b: &WebDavBackend, name: &[u8]) -> Result<u16, BErr> {
    let url = format!(
        "{}{}",
        b.url(NAMES_DIR, true)?,
        percent_encode(name, SEGMENT)
    );
    let body: &'static [u8] = b"bunko-probe";
    let len = [("content-length", body.len().to_string())];
    let resp = b.send("PUT", &url, &len, Some(body.into())).await?;
    if passing(resp.status().as_u16()) {
        return Err(status_err(&resp));
    }
    Ok(resp.status().as_u16())
}

async fn put_plain(b: &WebDavBackend) -> Result<(), BErr> {
    match put_name(b, PLAIN).await? {
        s if (200..300).contains(&s) => Ok(()),
        s => Err(no_probe(s)),
    }
}

/// The server refused the probe itself with `status`: that says nothing about a name.
/// The folder may take files later.
fn no_probe(status: u16) -> BErr {
    BErr::Transient(format!(
        "the server takes no new file in the library folder now ({status}), so it could \
         not be asked which names it keeps"
    ))
}

/// The names of the files in the probe folder, as the bytes the server lists.
async fn list_names(b: &WebDavBackend) -> Result<Vec<Vec<u8>>, BErr> {
    let mut listed = Vec::new();
    b.propfind(NAMES_DIR, true, "1", xml::PROPFIND_NODE, &mut |e| {
        if !e.failed && !e.is_dir {
            listed.push(last_segment(&e.href));
        }
    })
    .await?;
    Ok(listed)
}

/// A status that says nothing by itself about the name in the request: the next try may
/// get another one. (Some servers refuse a name with 500: [`settled`] tells.)
fn passing(status: u16) -> bool {
    matches!(status, 401 | 408 | 423 | 429 | 500..=599)
}

/// The bytes of the last name in `href`.
fn last_segment(href: &str) -> Vec<u8> {
    let path = href.split(['?', '#']).next().unwrap_or("");
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    percent_decode_str(last).collect()
}

#[cfg(test)]
mod tests {
    use super::{LONG, NAMES, NameKinds, PutEtag, last_segment};

    #[test]
    fn a_put_etag_is_used_only_in_the_form_the_listing_has() {
        let j = PutEtag::judge;
        assert_eq!(j(Some("\"a-1\""), Some("\"a-1\"")), PutEtag::Same);
        assert_eq!(j(Some("\"a-1\""), Some("a-1")), PutEtag::Unquoted);
        assert_eq!(j(Some(" \"a-1\" "), Some("a-1")), PutEtag::Unquoted);
        assert_eq!(j(Some("\"a-2\""), Some("a-1")), PutEtag::Unusable);
        assert_eq!(j(Some("W/\"a-1\""), Some("W/\"a-1\"")), PutEtag::Unusable);
        assert_eq!(j(None, Some("a-1")), PutEtag::Unusable);
        assert_eq!(j(Some("\"a-1\""), None), PutEtag::Unusable);

        assert_eq!(
            PutEtag::Same.listing_form(Some("\"b-2\"")).as_deref(),
            Some("\"b-2\"")
        );
        assert_eq!(
            PutEtag::Unquoted.listing_form(Some("\"b-2\"")).as_deref(),
            Some("b-2")
        );
        // Whatever the probe saw, a weak, empty or missing tag is no version.
        assert_eq!(PutEtag::Same.listing_form(Some("W/\"b-2\"")), None);
        assert_eq!(PutEtag::Unquoted.listing_form(Some("b-2")), None);
        assert_eq!(PutEtag::Unquoted.listing_form(Some("\"\"")), None);
        assert_eq!(PutEtag::Same.listing_form(None), None);
        assert_eq!(PutEtag::Unusable.listing_form(Some("\"b-2\"")), None);
    }
    #[test]
    fn the_kinds_of_a_name() {
        let of = NameKinds::of;
        assert!(of("Vol 1 ? * \" < > | # % é 巻\u{85}.cbz".as_bytes()).is_empty());
        let colon = of(b"Re:Zero 1.cbz");
        assert!(colon.colon && !colon.backslash && !colon.control && !colon.stray_byte);
        assert!(of(b"a\\b").backslash);
        assert!(of(b"Icon\r").control && of(b"\x7f").control);
        assert!(of(b"caf\xe9").stray_byte);
        assert_eq!(LONG.len(), 256);
        assert!(of(&LONG.as_bytes()[..255 - 2]).is_empty());
        // Each file of the probe stands for one kind, and together for all of them.
        let mut all = NameKinds::default();
        for n in NAMES.into_iter().chain([LONG.as_bytes()]) {
            let k = of(n);
            let count = [k.colon, k.backslash, k.control, k.stray_byte, k.long];
            assert_eq!(count.iter().filter(|x| **x).count(), 1, "{k:?}");
            all.add(k);
        }
        assert!(all.colon && all.backslash && all.control && all.stray_byte && all.long);
        assert!(of(b"a:\\\r\xff").within(all));
        assert!(!of(b"a:\\").within(colon));
        assert!(NameKinds::default().within(NameKinds::default()));
    }

    #[test]
    fn the_last_name_of_an_href_is_its_bytes() {
        assert_eq!(last_segment("/dav/d/a%3Ab"), b"a:b");
        assert_eq!(last_segment("https://h/dav/d/a:b%5cc%FF"), b"a:b\\c\xff");
        assert_eq!(last_segment("/dav/d/"), b"d");
        assert_eq!(last_segment(""), b"");
    }
}
