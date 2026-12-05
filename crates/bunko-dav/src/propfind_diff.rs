//! Differential test: the direct multistatus writer ([`write_response`],
//! [`write_response_with`] with one scratch reused across calls) against the a8150c0f
//! writer (`live_value` + `prop_open_tag`, and the old `http_date`, `content_type`,
//! `href` and escaping from [`crate::diff_gen::old`]), byte for byte, on generated
//! resources, modes and contexts.

// Fixtures are written with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use super::*;
use crate::diff_gen::{self, Rng, old};
use crate::locks::Scope;
use crate::resource::Stat;

/// `live_value` at a8150c0f.
fn old_live_value(res: &Resource, name: &str) -> Option<String> {
    let stat = res.stat();
    match name {
        "resourcetype" => Some(if res.is_collection() {
            "<D:collection />".to_string()
        } else {
            String::new()
        }),
        "creationdate" => Some(old::rfc3339(
            stat.map(|s| s.ctime_secs).unwrap_or_else(now_secs),
        )),
        "getcontentlength" => match res {
            Resource::File { stat, .. } => Some(stat.size.to_string()),
            _ => None,
        },
        "getcontenttype" => match res {
            Resource::File { phys, .. } => {
                Some(old::content_type(&crate::paths::file_name(phys)).to_string())
            }
            _ => None,
        },
        "getlastmodified" => Some(old::http_date(res.last_modified())),
        "displayname" => Some(old::escape_text(&res.display_name())),
        "getetag" => res.etag().map(|e| old::escape_text(&e)),
        _ => None,
    }
}

fn old_push_prop(out: &mut String, ns: Option<&str>, local: &str, value: Option<&str>) {
    match value {
        Some("") => out.push_str(&old::prop_open_tag(ns, local, true)),
        Some(v) => {
            out.push_str(&old::prop_open_tag(ns, local, false));
            out.push_str(v);
            out.push_str(&old::prop_close_tag(ns, local));
        }
        None => out.push_str(&old::prop_open_tag(ns, local, true)),
    }
}

/// `write_response` at a8150c0f.
fn old_write_response(out: &mut String, res: &Resource, mode: &Mode, ctx: &PropCtx<'_>) {
    out.push_str("<D:response><D:href>");
    out.push_str(&old::escape_text(&old::href(
        res.path(),
        res.is_collection(),
    )));
    out.push_str("</D:href>");
    let names: &[&str] = if res.is_collection() {
        &FOLDER_PROPS
    } else {
        &FILE_PROPS
    };
    match mode {
        Mode::AllProp => {
            let mut ok = String::new();
            let mut missing = String::new();
            for name in names {
                match old_live_value(res, name) {
                    Some(v) => old_push_prop(&mut ok, Some(DAV_NS), name, Some(v.as_str())),
                    None => old_push_prop(&mut missing, Some(DAV_NS), name, None),
                }
            }
            push_propstat(out, &ok, "200 OK");
            push_propstat(out, &missing, "404 Not Found");
        }
        Mode::PropName => {
            let mut ok = String::new();
            for name in names {
                old_push_prop(&mut ok, Some(DAV_NS), name, None);
            }
            push_propstat(out, &ok, "200 OK");
        }
        Mode::Named(list) => {
            let mut ok = String::new();
            let mut missing = String::new();
            for el in list {
                let ns = el.ns.as_deref();
                let value = if ns == Some(DAV_NS) {
                    match el.local.as_str() {
                        "lockdiscovery" => ctx.locks.map(|l| lockdiscovery(res, l, ctx.username())),
                        "supportedlock" => Some(SUPPORTED_LOCK.to_string()),
                        name => old_live_value(res, name),
                    }
                } else {
                    ctx.dead
                        .and_then(|d| d.get(&resource_key(res, ctx.username()), ns, &el.local))
                        .map(|e| dead_inner(&e))
                };
                match value {
                    Some(v) => old_push_prop(&mut ok, ns, &el.local, Some(v.as_str())),
                    None => old_push_prop(&mut missing, ns, &el.local, None),
                }
            }
            push_propstat(out, &ok, "200 OK");
            push_propstat(out, &missing, "404 Not Found");
        }
    }
    out.push_str("</D:response>");
}

const NAME_CHARS: &[&str] = &[
    "a",
    "Z",
    "0",
    " ",
    "%",
    "%20",
    "#",
    "?",
    "+",
    "&",
    "<",
    ">",
    "\"",
    "'",
    "\u{1}",
    "\u{1F}",
    "\u{7F}",
    "\u{E9}",
    "e\u{301}",
    "\u{65E5}",
    "\u{1F600}",
    "\u{FFFD}",
    "~",
    "!",
    "*",
    "(",
    ")",
    ",",
    "$",
    "|",
    ".",
    "-",
    "_",
    ";",
    "=",
    "@",
    ":",
    "[",
    "]",
    "\\",
    "\u{2028}",
    "\u{200B}",
    "\u{212A}",
    "&amp;",
    "]]>",
];

fn gen_name(rng: &mut Rng) -> String {
    let len = rng.below(10);
    let mut s = String::new();
    for _ in 0..len {
        s.push_str(rng.pick(NAME_CHARS));
    }
    s
}

/// Unix seconds worth formatting: before 1970, the epoch, leap days, 2^31, the last
/// second `httpdate` formats, random ones in between.
fn gen_secs(rng: &mut Rng) -> i64 {
    const MAX: i64 = 253_402_300_799;
    match rng.below(8) {
        0 => *rng.pick(&[-86_400 * 365 * 100, -1, 0, 1]),
        1 => *rng.pick(&[951_782_400, 951_868_799, 1_709_164_800, 4_107_542_400]),
        2 => *rng.pick(&[2_147_483_647, 2_147_483_648, 4_294_967_296, MAX]),
        3 => -((rng.next() % 10_000_000_000) as i64),
        _ => (rng.next() % (MAX as u64)) as i64,
    }
}

fn gen_stat(rng: &mut Rng, is_dir: bool) -> Stat {
    Stat {
        size: match rng.below(5) {
            0 => 0,
            1 => (4u64 << 30) + rng.next() % 1000,
            2 => u64::MAX,
            _ => rng.next() % 1_000_000,
        },
        mtime_secs: gen_secs(rng),
        mtime_nanos: match rng.below(4) {
            0 => 0,
            1 => 999_999_999,
            2 => 500_000,
            _ => (rng.next() % 1_000_000_000) as u32,
        },
        ctime_secs: gen_secs(rng),
        is_dir,
    }
}

fn gen_resource(rng: &mut Rng) -> Resource {
    let segs = 1 + rng.below(3);
    let mut path = String::from("/mokuro-reader");
    for _ in 0..segs {
        path.push('/');
        path.push_str(&gen_name(rng));
    }
    if rng.below(5) == 0 {
        path.push('/');
    }
    let last = crate::paths::uri_name(&path).to_string();
    let phys = match rng.below(6) {
        // The physical name is usually the virtual one, sometimes not (per-user trees),
        // not UTF-8, or not there at all.
        0 => PathBuf::from("/lib").join(gen_name(rng)),
        1 => PathBuf::from("/lib").join(OsStr::from_bytes(b"Vol \xff.CBZ")),
        2 => PathBuf::from("/"),
        _ => PathBuf::from("/lib").join(&last),
    };
    let kind = *rng.pick(&[FileKind::Library, FileKind::Progress, FileKind::Personal]);
    match rng.below(9) {
        0 => Resource::Virtual {
            path: rng
                .pick(&["/", "", "//", "/mokuro-reader", "/mokuro-reader/", "/x/./"])
                .to_string(),
        },
        1..=3 => Resource::Folder {
            path,
            phys,
            stat: gen_stat(rng, true),
            kind,
        },
        _ => Resource::File {
            path,
            phys,
            stat: gen_stat(rng, false),
            kind,
        },
    }
}

const DAV_LOCALS: &[&str] = &[
    "resourcetype",
    "creationdate",
    "getcontentlength",
    "getcontenttype",
    "getlastmodified",
    "displayname",
    "getetag",
    "lockdiscovery",
    "supportedlock",
    "quota-used-bytes",
    "getcontentlanguage",
    "executable",
];

fn gen_mode(rng: &mut Rng) -> Mode {
    match rng.below(4) {
        0 => Mode::AllProp,
        1 => Mode::PropName,
        _ => {
            let n = rng.below(12);
            Mode::Named(
                (0..n)
                    .map(|_| {
                        let ns = match rng.below(6) {
                            0 => Some("urn:x".to_string()),
                            1 => Some("http://example.com/ns?a=1&b=\"2\"<>".to_string()),
                            2 => None,
                            _ => Some(DAV_NS.to_string()),
                        };
                        let local = if ns.as_deref() == Some(DAV_NS) {
                            rng.pick(DAV_LOCALS).to_string()
                        } else {
                            rng.pick(&["dead", "Win32FileAttributes", "x"]).to_string()
                        };
                        Element {
                            ns,
                            local,
                            children: vec![],
                            text: String::new(),
                        }
                    })
                    .collect(),
            )
        }
    }
}

#[test]
fn direct_writer_is_byte_identical_to_the_old_writer() {
    let cases = 300_000 * diff_gen::scale();
    let mut rng = Rng::new(0x9_20F_F1D);
    let locks = LockManager::default();
    let dead = DeadProps::default();
    let mut scratch = ResponseScratch::default();
    let (mut bytes, mut virtual_retries, mut old_panics) = (0usize, 0usize, 0usize);
    for case in 0..cases {
        let res = gen_resource(&mut rng);
        // Some resources carry dead properties and locks.
        if rng.below(10) == 0 {
            let key = resource_key(&res, Some("alice"));
            let el = Element {
                ns: Some("urn:x".into()),
                local: "dead".into(),
                children: vec![Element {
                    ns: Some("urn:y".into()),
                    local: "inner".into(),
                    children: vec![],
                    text: gen_name(&mut rng),
                }],
                text: gen_name(&mut rng),
            };
            dead.set(&key, Some("urn:x"), "dead", Some(el.clone()));
            dead.set(&resource_key(&res, None), Some("urn:x"), "dead", Some(el));
        }
        if rng.below(20) == 0 {
            let key = resource_key(&res, None);
            let _ = locks.acquire(
                &key,
                &old::href(res.path(), res.is_collection()),
                Scope::Shared,
                rng.below(2) == 0,
                format!(
                    "<D:owner>{}</D:owner>",
                    old::escape_text(&gen_name(&mut rng))
                ),
                // Infinite: a `Second-N` countdown would tick between the two writers.
                -1,
                "alice",
            );
        }
        let mode = gen_mode(&mut rng);
        let caller = Caller {
            username: "alice",
            owns_cloud_root: false,
        };
        let ctx = PropCtx {
            caller: if rng.below(2) == 0 {
                Some(caller)
            } else {
                None
            },
            locks: if rng.below(3) == 0 {
                None
            } else {
                Some(&locks)
            },
            dead: if rng.below(3) == 0 { None } else { Some(&dead) },
            hidden_personal: None,
        };
        for attempt in 0..2 {
            // The old writer panics (in `httpdate`) on a last-modified past 9999-12-31,
            // which an mtime of its last second plus a fraction rounds up to.
            let Ok(want) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut want = String::new();
                old_write_response(&mut want, &res, &mode, &ctx);
                want
            })) else {
                old_panics += 1;
                let mut fresh = String::new();
                write_response(&mut fresh, &res, &mode, &ctx);
                break;
            };
            let mut got = String::from("prefix");
            write_response_with(&mut got, &res, &mode, &ctx, &mut scratch);
            let mut fresh = String::new();
            write_response(&mut fresh, &res, &mode, &ctx);
            // A virtual resource reports "now": a second boundary between the two writers
            // is no difference.
            if (got[6..] != want || fresh != want)
                && attempt == 0
                && matches!(res, Resource::Virtual { .. })
            {
                virtual_retries += 1;
                continue;
            }
            assert_eq!(&got[6..], want, "case {case}: {res:?} {mode:?}");
            assert_eq!(fresh, want, "case {case}: {res:?} {mode:?}");
            bytes += want.len();
            break;
        }
    }
    eprintln!(
        "propfind: {cases} responses ({bytes} bytes) identical, {virtual_retries} virtual retries across a second boundary, \
         {old_panics} the old writer panicked on (new answered)"
    );
}

#[test]
fn escaping_matches_the_old_char_loop() {
    let mut rng = Rng::new(0xE5C);
    for case in 0..200_000 * diff_gen::scale() {
        let s = gen_name(&mut rng);
        assert_eq!(
            xml::escape_text(&s),
            old::escape_text(&s),
            "case {case}: {s:?}"
        );
        assert_eq!(
            xml::escape_attr(&s),
            old::escape_attr(&s),
            "case {case}: {s:?}"
        );
        let collection = rng.below(2) == 0;
        let path = format!("/{s}/{}", gen_name(&mut rng));
        assert_eq!(
            crate::paths::href(&path, collection),
            old::href(&path, collection),
            "case {case}: {path:?}"
        );
        for ns in [Some(DAV_NS), Some(s.as_str()), None] {
            for empty in [false, true] {
                assert_eq!(
                    xml::prop_open_tag(ns, "p", empty),
                    old::prop_open_tag(ns, "p", empty)
                );
            }
            assert_eq!(xml::prop_close_tag(ns, "p"), old::prop_close_tag(ns, "p"));
        }
    }
}

/// The direction of the headline claim, cheaply: allocations (count and bytes requested)
/// of a root `Depth: 1` listing (list the folder, write one response per member) and of
/// one root path lookup, old code against new, on a library of 1,000 ASCII series
/// folders and 20 non-ASCII ones.
#[test]
fn root_listing_and_lookup_allocate_less() {
    use crate::diff_gen::count::measure;
    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    for i in 0..1000 {
        std::fs::create_dir(library.join(format!("Series Title {i:04}"))).unwrap();
    }
    for i in 0..20 {
        std::fs::create_dir(library.join(format!("\u{65E5}\u{672C} {i}"))).unwrap();
    }
    let library = library.canonicalize().unwrap();
    let roots = Roots {
        library: library.clone(),
        users: library.clone(),
        history: Default::default(),
    };
    let ctx = PropCtx {
        caller: None,
        locks: None,
        dead: None,
        hidden_personal: None,
    };
    let vpath = "/mokuro-reader";
    let (old_xml, old_n, old_b) = measure(|| {
        let mut out = String::new();
        for res in roots.old_list_dir(&library, vpath, true, FileKind::Library) {
            old_write_response(&mut out, &res, &Mode::AllProp, &ctx);
        }
        out
    });
    let mut scratch = ResponseScratch::default();
    let (new_xml, new_n, new_b) = measure(|| {
        let mut out = String::new();
        for res in roots.list_dir_for_measure(&library, vpath, true, FileKind::Library) {
            write_response_with(&mut out, &res, &Mode::AllProp, &ctx, &mut scratch);
        }
        out
    });
    assert_eq!(new_xml, old_xml);
    // The split: listing the folder, and writing the responses.
    let (members, old_list_n, _) =
        measure(|| roots.old_list_dir(&library, vpath, true, FileKind::Library));
    let (_, new_list_n, _) =
        measure(|| roots.list_dir_for_measure(&library, vpath, true, FileKind::Library));
    let (_, old_write_n, _) = measure(|| {
        let mut out = String::with_capacity(old_xml.len());
        for res in &members {
            old_write_response(&mut out, res, &Mode::AllProp, &ctx);
        }
    });
    let (_, new_write_n, _) = measure(|| {
        let mut out = String::with_capacity(old_xml.len());
        for res in &members {
            write_response_with(&mut out, res, &Mode::AllProp, &ctx, &mut scratch);
        }
    });
    eprintln!(
        "  of which listing the folder: old {old_list_n}, new {new_list_n}; writing the responses: old {old_write_n}, new {new_write_n}"
    );
    let lookup = |f: &dyn Fn() -> Option<String>| measure(f);
    let (old_hit, old_ln, old_lb) = lookup(&|| {
        crate::path_case::diff::old_on_disk_name_for_measure(&library, "series title 0500", true)
    });
    let (new_hit, new_ln, new_lb) =
        lookup(&|| crate::path_case::on_disk_name(&library, "series title 0500", true));
    assert_eq!(new_hit, old_hit);
    assert_eq!(new_hit.as_deref(), Some("Series Title 0500"));
    eprintln!(
        "root Depth:1 listing of 1,020 folders ({} bytes of XML): old {old_n} allocations / {old_b} bytes, new {new_n} / {new_b}",
        new_xml.len()
    );
    eprintln!(
        "root lookup among 1,020 folders: old {old_ln} allocations / {old_lb} bytes, new {new_ln} / {new_lb}"
    );
    assert!(new_n < old_n && new_ln < old_ln);
}
