//! The capability probe run at connect (spec §6 "WebDAV gotchas"), and the name probe
//! ([`names`]) run when a new name first needs it.
//!
//! Everything they write lives in `.bunko-probe-d/` inside the folder and is removed at
//! the end. A missing folder leaves the write probes for later: `create_root` runs the
//! probe again once the folder exists.

use percent_encoding::{percent_decode_str, percent_encode};

use super::{SEGMENT, WebDavBackend, is_bad_listing, status_err, xml};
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
    /// PROPFIND `Depth: infinity` answered 207.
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

pub(super) async fn run(b: &WebDavBackend) -> Result<Probe, BErr> {
    let mut p = Probe::default();
    let opts = b.send("OPTIONS", &b.url("", true), &[], None).await?;
    p.bunko = opts.headers().contains_key("x-mokuro-put");
    if p.bunko && !b.allow_bunko {
        // Before anything is written there.
        return Err(BErr::Fatal(super::BUNKO_BACKEND_REFUSED.into()));
    }
    match b.stat_node("", true).await? {
        (Some(n), _) if n.is_dir => p.folder_exists = true,
        _ => return Ok(p),
    }
    if !make_dir(b).await?.status().is_success() {
        return Ok(p);
    }
    let r = write_probes(b, &mut p).await;
    b.delete_quietly(DIR).await;
    r?;
    Ok(p)
}

/// The probe folder, made new: the answer of its MKCOL.
async fn make_dir(b: &WebDavBackend) -> Result<reqwest::Response, BErr> {
    let resp = mkcol(b, DIR).await?;
    if resp.status().as_u16() != 405 {
        return Ok(resp);
    }
    // A leftover from an interrupted probe.
    b.delete_quietly(DIR).await;
    mkcol(b, DIR).await
}

async fn mkcol(b: &WebDavBackend, pid: &str) -> Result<reqwest::Response, BErr> {
    b.send("MKCOL", &b.url(pid, true), &[], None).await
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
    let mut h: Vec<(&str, String)> = vec![("content-length", body.len().to_string())];
    h.extend(headers.iter().cloned());
    let resp = b
        .send("PUT", &b.url(pid, false), &h, Some(body.into()))
        .await?;
    if resp.headers().contains_key("x-mokuro-put") {
        // Bunko answers .cbz PUTs with it; harmless to notice on any PUT.
        tracing::debug!("webdav probe: X-Mokuro-Put on PUT");
    }
    let tag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((resp.status().as_u16(), tag))
}

/// The ETag the server reports for `pid` (no fallback).
async fn etag(b: &WebDavBackend, pid: &str) -> Result<Option<String>, BErr> {
    Ok(raw_entry(b, pid).await?.and_then(|e| e.etag))
}

async fn raw_entry(b: &WebDavBackend, pid: &str) -> Result<Option<xml::DavEntry>, BErr> {
    let mut first = None;
    match b
        .propfind(pid, false, "0", xml::PROPFIND_NODE, &mut |e| {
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
    // Depth: infinity, on the (tiny) probe folder.
    let mut n = 0usize;
    p.depth_infinity = b
        .propfind(DIR, true, "infinity", xml::PROPFIND_NODE, &mut |_| n += 1)
        .await
        .is_ok()
        && n >= 1;

    let file = format!("{DIR}/.bunko-probe-Aa");
    if !(200..300).contains(&put(b, &file, b"bunko-probe", &[]).await?) {
        return Ok(());
    }
    p.writable = true;
    let Some(entry) = raw_entry(b, &file).await? else {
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
            &b.url(&file, false),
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
    if wrong == 412
        && p.strong_etags
        && let Some(cur) = etag(b, &file).await?
    {
        let (right, put_tag) = put_tagged(
            b,
            &file,
            b"bunko-probe-3",
            &[("if-match", super::quote_tag(&cur))],
        )
        .await?;
        p.if_match = (200..300).contains(&right);
        if p.if_match {
            let listed = etag(b, &file).await?;
            p.put_etag = PutEtag::judge(put_tag.as_deref(), listed.as_deref());
        }
    }

    // If-None-Match: * must refuse an existing name and accept a new one.
    let existing = put(b, &file, b"bunko-probe-4", &[("if-none-match", "*".into())]).await?;
    if existing == 412 {
        let fresh = put(
            b,
            &format!("{DIR}/.bunko-probe-new"),
            b"bunko-probe",
            &[("if-none-match", "*".into())],
        )
        .await?;
        p.if_none_match = (200..300).contains(&fresh);
    }

    // Case: does the other spelling find the file?
    let other = format!("{DIR}/.bunko-probe-aa");
    let resp = b
        .send(
            "PROPFIND",
            &b.url(&other, false),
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
    if mkcol(b, &nested).await?.status().as_u16() == 201 {
        let f = format!("{nested}/f");
        let e0 = etag(b, DIR).await?;
        let created = put(b, &f, b"one", &[]).await?;
        let e1 = etag(b, DIR).await?;
        let rewritten = put(b, &f, b"two!", &[]).await?;
        let e2 = etag(b, DIR).await?;
        p.nested_propagation = (200..300).contains(&created)
            && (200..300).contains(&rewritten)
            && e0.is_some()
            && e0 != e1
            && e1 != e2;
    }
    Ok(())
}

/// The kinds of characters that some servers do not keep in a name: what a name holds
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
}

impl NameKinds {
    /// The kinds in `name`, as the bytes the server would get.
    pub fn of(name: &[u8]) -> NameKinds {
        NameKinds {
            colon: name.contains(&b':'),
            backslash: name.contains(&b'\\'),
            control: name.iter().any(u8::is_ascii_control),
            stray_byte: std::str::from_utf8(name).is_err(),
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
    }

    fn add(&mut self, other: NameKinds) {
        self.colon |= other.colon;
        self.backslash |= other.backslash;
        self.control |= other.control;
        self.stray_byte |= other.stray_byte;
    }
}

/// The files of the name probe, one of each kind. More than one letter stands before
/// the `:` (`C:` names a drive), and the control characters are the ones servers
/// treat differently: the first, tab, carriage return, the last, and DEL.
const NAMES: [&[u8]; 4] = [
    b".bunko-probe-colon:x",
    b".bunko-probe-back\\x",
    b".bunko-probe-control\x01\t\r\x1f\x7fx",
    b".bunko-probe-byte\xffx",
];

/// Which kinds of names the server gives back exactly as they were sent.
///
/// A kind whose file the server refuses is one it does not have; the others may still
/// be fine. A server that takes a file and then lists it under another name, or not at
/// all, is trusted with none: there a name can lead to another file or folder.
///
/// An error is a passing one: the server could not be asked now.
pub(super) async fn names(b: &WebDavBackend) -> Result<NameKinds, BErr> {
    let resp = make_dir(b).await?;
    if !resp.status().is_success() {
        return Err(match resp.status().as_u16() {
            s if passing(s) => status_err(&resp),
            // No probe, no such name. Asked again for the next one: the folder may
            // take files by then.
            _ => BErr::InvalidName,
        });
    }
    let r = write_names(b).await;
    b.delete_quietly(DIR).await;
    if let Ok(kept) = &r {
        tracing::info!(?kept, "webdav name probe");
    }
    r
}

async fn write_names(b: &WebDavBackend) -> Result<NameKinds, BErr> {
    let mut taken = Vec::new();
    for name in NAMES {
        let url = format!("{}{}", b.url(DIR, true), percent_encode(name, SEGMENT));
        let body: &'static [u8] = b"bunko-probe";
        let len = [("content-length", body.len().to_string())];
        let resp = b.send("PUT", &url, &len, Some(body.into())).await?;
        if resp.status().is_success() {
            taken.push(name);
        } else if passing(resp.status().as_u16()) {
            return Err(status_err(&resp));
        }
    }
    let mut listed: Vec<Vec<u8>> = Vec::new();
    let r = b
        .propfind(DIR, true, "1", xml::PROPFIND_NODE, &mut |e| {
            if !e.failed && !e.is_dir {
                listed.push(last_segment(&e.href));
            }
        })
        .await;
    match r {
        Ok(_) => {}
        // These names break the server's own listing.
        Err(e) if is_bad_listing(&e) => return Ok(NameKinds::default()),
        // The folder just made is gone: another program's doing, not an answer.
        Err(BErr::NotFound) => {
            return Err(BErr::Transient("the probe folder is gone".into()));
        }
        Err(e) => return Err(e),
    }
    let mut kept = NameKinds::default();
    for name in taken {
        if !listed.iter().any(|l| l == name) {
            return Ok(NameKinds::default());
        }
        kept.add(NameKinds::of(name));
    }
    Ok(kept)
}

/// A status that says nothing about the name in the request: the next try may get
/// another one. (500 is how some servers refuse a name.)
fn passing(status: u16) -> bool {
    matches!(status, 401 | 408 | 423 | 429 | 502 | 503 | 504 | 507)
}

/// The bytes of the last name in `href`.
fn last_segment(href: &str) -> Vec<u8> {
    let path = href.split(['?', '#']).next().unwrap_or("");
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    percent_decode_str(last).collect()
}

#[cfg(test)]
mod tests {
    use super::{NAMES, NameKinds, PutEtag, last_segment};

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
        // Each file of the probe stands for one kind, and together for all of them.
        let mut all = NameKinds::default();
        for n in NAMES {
            let k = of(n);
            let count = [k.colon, k.backslash, k.control, k.stray_byte];
            assert_eq!(count.iter().filter(|x| **x).count(), 1, "{k:?}");
            all.add(k);
        }
        assert!(all.colon && all.backslash && all.control && all.stray_byte);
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
