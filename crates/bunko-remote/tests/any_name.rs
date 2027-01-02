//! Names no path can hold as they are, through a store on each kind of storage: listed
//! under their marks (`bunko_remote::names::mark`), read, written beside, renamed,
//! merged and deleted, while the storage keeps its own names.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response};
use bunko_remote::fake::{FakeBackend, FakeOp};
#[cfg(target_os = "linux")]
use bunko_remote::folder::{FolderBackend, FolderConfig};
use bunko_remote::index::Index;
use bunko_remote::status::LeaseEvent;
use bunko_remote::webdav::{WebDavBackend, WebDavConfig};
use bunko_remote::{
    Backend, CaseMergePolicy, ChangeItem, EngineState, MergeChoice, MergeRecord, RemoteStore,
    RemoteStoreConfig,
};
use bunko_store::{Durability, LibraryStore, Mode, MountGuard, Origin, WriteIntent, fs};
use parking_lot::Mutex;
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(30);

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---- the storages, as another program sees them -------------------------------------

/// A name in the storage and its bytes, `None` for a folder.
type Item = (Vec<u8>, Option<Vec<u8>>);

/// The library folder in the storage, by the storage's own names.
trait Side {
    fn make(&self, dir: &[&[u8]], name: &[u8]);
    fn put(&self, dir: &[&[u8]], name: &[u8], bytes: &[u8]);
    /// What is in `dir`, sorted.
    fn list(&self, dir: &[&[u8]]) -> Vec<Item>;
}

impl Side for FakeBackend {
    fn make(&self, dir: &[&[u8]], name: &[u8]) {
        self.reader_mkdir_in(&walk_to(self, dir), std::str::from_utf8(name).unwrap());
    }
    fn put(&self, dir: &[&[u8]], name: &[u8], bytes: &[u8]) {
        let name = std::str::from_utf8(name).unwrap();
        self.reader_put_in(&walk_to(self, dir), name, bytes);
    }
    fn list(&self, dir: &[&[u8]]) -> Vec<Item> {
        let mut out: Vec<Item> = nodes(self, &walk_to(self, dir))
            .into_iter()
            .map(|n| {
                let bytes = (!n.is_dir).then(|| self.content(&n.pid).unwrap());
                (n.name_raw, bytes)
            })
            .collect();
        out.sort();
        out
    }
}

/// The children of a folder of the fake, which marks nothing.
fn nodes(fake: &FakeBackend, dir: &str) -> Vec<bunko_remote::RNode> {
    let mut out = Vec::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fake.list_dir(dir, &mut |n| out.push(n)))
        .unwrap();
    out
}

fn walk_to(fake: &FakeBackend, dir: &[&[u8]]) -> String {
    let mut pid = fake.node_at(FOLDER).unwrap().pid;
    for name in dir {
        let kids = nodes(fake, &pid);
        let hit = kids.into_iter().find(|n| n.is_dir && n.name_raw == *name);
        pid = hit.unwrap_or_else(|| panic!("no folder {name:?}")).pid;
    }
    pid
}

/// A WebDAV server on Linux: any bytes are a name, no conditional requests.
struct Dav {
    rt: tokio::runtime::Runtime,
    url: String,
    state: Arc<Mutex<DavState>>,
}

#[derive(Default)]
struct DavState {
    /// Every path (no edge slashes), and its bytes; `None` for a folder.
    tree: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Paths the server only gives an error for in an answer about their folder.
    failing: BTreeSet<Vec<u8>>,
    /// Folders an answer about their parent shows, and the server does not find itself (404).
    lost: BTreeSet<Vec<u8>>,
    /// Folders the server does not move (403).
    fixed: BTreeSet<Vec<u8>>,
    /// Paths that stay where they are when a folder they are in is moved or deleted (207).
    stuck: BTreeSet<Vec<u8>>,
    /// Names go into an answer as they are, `?` and `#` too.
    raw_hrefs: bool,
    /// A folder is moved or deleted only when it is named with a final `/` (nginx).
    wants_slash: bool,
    /// A path that is not UTF-8 is read as ISO 8859-1: an answer about another entry, and a
    /// request that reaches that one (Nextcloud).
    guesses: bool,
    /// What it says to a name of more than 255 bytes.
    long: Long,
    /// Folders whose listing breaks off (500).
    broken: BTreeSet<Vec<u8>>,
    /// A file that is to get the name of a folder is redirected (Apache).
    redirects: bool,
    /// A path that goes on after a file is no address: 405 to a PROPFIND (SFTPGo).
    ends_at_files: bool,
    /// The server's own disk goes with the next DELETE it answers.
    goes_after_delete: bool,
    /// The answer to a PUT in this folder waits as long as this names it.
    slow_in: Option<Vec<u8>>,
    /// One waits.
    waits: bool,
    /// The paths of every DELETE.
    deletes: Vec<Vec<u8>>,
    /// The paths of every MOVE the server did.
    moves: Vec<Vec<u8>>,
}

/// What a server says to a name that no disk of it holds.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Long {
    /// 500 to the file.
    #[default]
    Fails,
    /// 403 to every request with it (Apache).
    Refused,
    /// 405 to the file. A MOVE to it answers 403, and the folder is not listed afterwards
    /// (rclone).
    Breaks,
}

const DAV_ROOT: &str = "dav/mokuro-reader";

fn decode(path: &str) -> Vec<u8> {
    percent_encoding::percent_decode_str(path.trim_matches('/')).collect()
}

fn encode(path: &[u8]) -> String {
    percent_encoding::percent_encode(path, percent_encoding::NON_ALPHANUMERIC)
        .to_string()
        .replace("%2F", "/")
}

/// What a MOVE or DELETE of `p` leaves there: the stuck paths and the folders around them.
fn stays_behind(st: &DavState, p: &[u8]) -> BTreeSet<Vec<u8>> {
    let around = |k: &Vec<u8>, s: &Vec<u8>| s == k || s.starts_with(&[&k[..], b"/"].concat());
    st.tree
        .keys()
        .filter(|k| k.starts_with(p) && st.stuck.iter().any(|s| around(k, s)))
        .cloned()
        .collect()
}

fn dav_answer(st: &mut DavState, req: &axum::http::request::Parts, body: &[u8]) -> (u16, Vec<u8>) {
    let guesses = st.guesses;
    let read = |path: &str| match decode(path) {
        p if guesses && std::str::from_utf8(&p).is_err() => {
            p.into_iter().map(char::from).collect::<String>().into()
        }
        p => p,
    };
    let p = read(req.uri.path());
    let head = |k: &str| req.headers.get(k).and_then(|v| v.to_str().ok());
    let below = |p: &[u8]| [p, b"/"].concat();
    let parent = |p: &[u8]| p[..p.iter().rposition(|b| *b == b'/').unwrap_or(0)].to_vec();
    let short = st.wants_slash && st.tree.get(&p) == Some(&None) && !req.uri.path().ends_with('/');
    let long = |p: &[u8]| p.split(|b| *b == b'/').any(|n| n.len() > 255);
    let to = head("destination").map(|to| read(to.splitn(4, '/').nth(3).unwrap()));
    match (st.long, req.method.as_str()) {
        (Long::Refused, _) if long(&p) || to.as_deref().is_some_and(long) => {
            return (403, vec![]);
        }
        (Long::Breaks, "PUT") if long(&p) => return (405, vec![]),
        (Long::Breaks, "MOVE") if to.as_deref().is_some_and(long) => {
            st.broken.insert(parent(&to.unwrap()));
            return (403, vec![]);
        }
        _ => {}
    }
    match req.method.as_str() {
        "DELETE" if short => (409, vec![]),
        "MOVE"
            if short
                || st.wants_slash
                    && head("destination").unwrap().ends_with('/')
                        != req.uri.path().ends_with('/') =>
        {
            (400, vec![])
        }
        "MOVE"
            if st.redirects
                && !req.uri.path().ends_with('/')
                && st.tree.get(to.as_ref().unwrap()) == Some(&None) =>
        {
            (301, vec![])
        }
        "OPTIONS" => (200, vec![]),
        "GET" => match st.tree.get(&p) {
            Some(Some(bytes)) => (200, bytes.clone()),
            _ => (404, vec![]),
        },
        // What a disk allows (NAME_MAX).
        "PUT" if long(&p) => (500, vec![]),
        "PUT" if st.tree.get(&parent(&p)) != Some(&None) => (409, vec![]),
        "PUT" => {
            st.tree.insert(p, Some(body.to_vec()));
            (201, vec![])
        }
        "MKCOL" if st.tree.contains_key(&p) => (405, vec![]),
        "MKCOL" => {
            st.tree.insert(p, None);
            (201, vec![])
        }
        "DELETE" => {
            st.deletes.push(p.clone());
            if !st.tree.contains_key(&p) {
                return (404, vec![]);
            }
            let stays = stays_behind(st, &p);
            st.tree
                .retain(|k, _| *k != p && !k.starts_with(&below(&p)) || stays.contains(k));
            if st.goes_after_delete {
                st.tree.clear();
            }
            (if stays.is_empty() { 204 } else { 207 }, vec![])
        }
        "MOVE" if !st.tree.contains_key(&p) => (404, vec![]),
        "MOVE" if st.fixed.contains(&p) => (403, vec![]),
        "MOVE" => {
            let to = to.unwrap();
            if st.tree.contains_key(&to) && head("overwrite") == Some("F") {
                return (412, vec![]);
            }
            st.moves.push(p.clone());
            let moved: Vec<Vec<u8>> = st
                .tree
                .keys()
                .filter(|k| **k == p || k.starts_with(&below(&p)))
                .cloned()
                .collect();
            let stays = stays_behind(st, &p);
            for k in moved {
                let bytes = st.tree[&k].clone();
                if !stays.contains(&k) {
                    st.tree.remove(&k);
                }
                if !st.stuck.contains(&k) {
                    st.tree.insert([&to[..], &k[p.len()..]].concat(), bytes);
                }
            }
            (if stays.is_empty() { 201 } else { 207 }, vec![])
        }
        "PROPFIND" if st.broken.contains(&p) => (500, vec![]),
        "PROPFIND"
            if st.ends_at_files
                && (0..p.len())
                    .filter(|i| p[*i] == b'/')
                    .any(|i| matches!(st.tree.get(&p[..i]), Some(Some(_)))) =>
        {
            (405, vec![])
        }
        "PROPFIND" if !st.tree.contains_key(&p) || st.lost.contains(&p) => (404, vec![]),
        "PROPFIND" if head("depth") == Some("infinity") => (403, vec![]),
        "PROPFIND" => {
            let deep = head("depth") == Some("1");
            let mut out = String::from("<D:multistatus xmlns:D=\"DAV:\">");
            for (k, bytes) in &st.tree {
                if *k != p && !(deep && parent(k) == p) {
                    continue;
                }
                let href = match st.raw_hrefs {
                    true => String::from_utf8(k.clone()).unwrap(),
                    false => encode(k),
                };
                if st.failing.contains(k) {
                    out.push_str(&format!(
                        "<D:response><D:href>/{href}</D:href>\
                         <D:status>HTTP/1.1 500 Internal Server Error</D:status></D:response>"
                    ));
                    continue;
                }
                let (kind, len) = match bytes {
                    None => ("<D:collection/>", 0),
                    Some(b) => ("", b.len()),
                };
                out.push_str(&format!(
                    "<D:response><D:href>/{href}</D:href><D:propstat><D:prop>\
                     <D:resourcetype>{kind}</D:resourcetype>\
                     <D:getcontentlength>{len}</D:getcontentlength>\
                     <D:getlastmodified>Tue, 01 Dec 2026 10:00:00 GMT</D:getlastmodified>\
                     </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
                ));
            }
            out.push_str("</D:multistatus>");
            (207, out.into_bytes())
        }
        _ => (405, vec![]),
    }
}

/// Does the server make the PUT of `path` wait?
fn waits_in(st: &mut DavState, path: &str) -> bool {
    let slow = st.slow_in.as_ref();
    let waits = slow.is_some_and(|dir| decode(path).starts_with(dir));
    st.waits |= waits;
    waits
}

impl Dav {
    fn start() -> Dav {
        let state = Arc::new(Mutex::new(DavState {
            tree: [(b"dav".to_vec(), None), (DAV_ROOT.into(), None)].into(),
            ..Default::default()
        }));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let st = state.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let st = st.clone();
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                while parts.method == "PUT" && waits_in(&mut st.lock(), parts.uri.path()) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let (status, out) = dav_answer(&mut st.lock(), &parts, &body);
                Response::builder()
                    .status(status)
                    .body(Body::from(out))
                    .unwrap()
            }
        });
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}/dav/", listener.local_addr().unwrap());
        rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
        Dav { rt, url, state }
    }

    fn connect(&self, state_dir: &TempDir) -> WebDavBackend {
        self.rt
            .block_on(WebDavBackend::connect(WebDavConfig {
                url: self.url.clone(),
                username: "admin".into(),
                password: "secret".into(),
                folder: FOLDER.into(),
                allow_http: true,
                state_dir: state_dir.path().to_path_buf(),
                ..Default::default()
            }))
            .unwrap()
    }
}

fn dav_path(dir: &[&[u8]], name: &[u8]) -> Vec<u8> {
    let mut p = DAV_ROOT.as_bytes().to_vec();
    for s in dir.iter().chain([&name]) {
        p.push(b'/');
        p.extend_from_slice(s);
    }
    p
}

impl Side for Dav {
    fn make(&self, dir: &[&[u8]], name: &[u8]) {
        self.state.lock().tree.insert(dav_path(dir, name), None);
    }
    fn put(&self, dir: &[&[u8]], name: &[u8], bytes: &[u8]) {
        let p = dav_path(dir, name);
        self.state.lock().tree.insert(p, Some(bytes.to_vec()));
    }
    fn list(&self, dir: &[&[u8]]) -> Vec<Item> {
        let below = dav_path(dir, b"");
        let st = self.state.lock();
        st.tree
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(&below[..])?.to_vec(), v.clone())))
            .filter(|(k, _)| !k.contains(&b'/'))
            .collect()
    }
}

/// A library folder on a disk that takes any name.
#[cfg(target_os = "linux")]
struct Disk(PathBuf);

#[cfg(target_os = "linux")]
impl Disk {
    fn at(&self, dir: &[&[u8]], name: &[u8]) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let mut p = self.0.clone();
        p.extend(
            dir.iter()
                .chain([&name])
                .map(|s| std::ffi::OsStr::from_bytes(s)),
        );
        p
    }

    fn open(&self, tmp: &TempDir) -> Lib<FolderBackend> {
        let backend = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(FolderBackend::connect(FolderConfig {
                path: self.0.clone(),
                root_name: FOLDER.into(),
                state_dir: tmp.path().join("cloud/s"),
                watch: false,
            }))
            .unwrap();
        Lib::open(Arc::new(backend), tmp)
    }
}

#[cfg(target_os = "linux")]
impl Side for Disk {
    fn make(&self, dir: &[&[u8]], name: &[u8]) {
        std::fs::create_dir(self.at(dir, name)).unwrap();
    }
    fn put(&self, dir: &[&[u8]], name: &[u8], bytes: &[u8]) {
        std::fs::write(self.at(dir, name), bytes).unwrap();
    }
    fn list(&self, dir: &[&[u8]]) -> Vec<Item> {
        use std::os::unix::ffi::OsStringExt;
        let mut out: Vec<Item> = std::fs::read_dir(self.at(dir, b""))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let bytes = e
                    .file_type()
                    .unwrap()
                    .is_file()
                    .then(|| std::fs::read(e.path()).unwrap());
                (e.file_name().into_vec(), bytes)
            })
            .filter(|(n, _)| n != b".mokuro-bunko-trash")
            .collect();
        out.sort();
        out
    }
}

// ---- the store ----------------------------------------------------------------------

/// Merges start by themselves; the first spelling wins.
struct Merge;

impl CaseMergePolicy for Merge {
    fn prefer_main(&self, _: &std::path::Path, _: &std::path::Path) -> MergeChoice {
        MergeChoice::Block
    }
    fn busy(&self, _: &std::path::Path) -> bool {
        false
    }
    fn audit(&self, _: &MergeRecord) {}
}

struct Lib<B: Backend + 'static> {
    _mount: MountGuard,
    store: Arc<RemoteStore<B>>,
    root: PathBuf,
    tmp: PathBuf,
}

impl<B: Backend + 'static> Lib<B> {
    fn open(backend: Arc<B>, tmp: &TempDir) -> Lib<B> {
        let t = Self::opened(backend, tmp, false);
        t.store.set_lease_gate(Arc::new(|| true));
        t
    }

    /// As in a server: the library is this Bunko's once its marker is in it.
    fn leased(backend: Arc<B>, tmp: &TempDir) -> Lib<B> {
        let t = Self::opened(backend, tmp, true).steady();
        wait_until("the lease", || {
            t.store.lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
        });
        t
    }

    fn opened(backend: Arc<B>, tmp: &TempDir, lease: bool) -> Lib<B> {
        let root = tmp.path().join("cloud/s/library");
        let mut cfg = RemoteStoreConfig::new(&root, tmp.path().join("cloud/s"), FOLDER);
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = lease;
        cfg.retry_base = Duration::from_millis(20);
        cfg.mount_id = 11;
        cfg.quiet = Duration::from_millis(200);
        cfg.merge_interval = Duration::from_millis(50);
        let store = RemoteStore::open_shared(cfg, backend).unwrap();
        Lib {
            _mount: bunko_store::mount(store.clone() as Arc<dyn LibraryStore>),
            store,
            root,
            tmp: tmp.path().to_path_buf(),
        }
    }

    fn steady(self) -> Self {
        assert!(
            self.store.wait_steady(WAIT),
            "{:?}",
            self.store.engine_state()
        );
        wait_until("adoption", || self.store.adopted());
        self
    }

    /// The feed stops with what it has just seen, until the guard goes: what changes in
    /// the storage meanwhile is not in the index. (Its first look goes on while the store
    /// is steady already.)
    fn hold_feed(&self) -> HeldFeed<'_, B> {
        let (seen, looked) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let (seen, wait) = (Mutex::new(seen), Mutex::new(wait));
        let hook = move |_: &[ChangeItem]| {
            let _ = seen.lock().send(());
            let _ = wait.lock().recv_timeout(WAIT);
        };
        self.store.feed().set_page_hook(Some(Arc::new(hook)));
        self.store.feed().poll_now();
        looked.recv_timeout(WAIT).expect("the feed looks");
        HeldFeed(self, go)
    }

    fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        p.extend(rel.split('/').filter(|s| !s.is_empty()));
        p
    }

    fn names(&self, rel: &str) -> BTreeSet<String> {
        fs::read_dir(self.abs(rel))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().to_string())
            .collect()
    }

    fn put(&self, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
        let src = self.tmp.join("staged");
        std::fs::write(&src, bytes).unwrap();
        fs::publish(
            &src,
            self.abs(rel),
            &WriteIntent::new(Mode::CreateNew, Origin::Admin, Durability::Sync),
        )
        .map(drop)
    }

    fn idle(&self) {
        assert!(
            self.store.wait_outbox_idle(WAIT),
            "{:?}",
            self.store.outbox()
        );
    }
}

/// See [`Lib::hold_feed`]. Its end ends the wait, for every later look too.
struct HeldFeed<'a, B: Backend + 'static>(&'a Lib<B>, #[allow(dead_code)] mpsc::Sender<()>);

impl<B: Backend + 'static> Drop for HeldFeed<'_, B> {
    fn drop(&mut self) {
        self.0.store.feed().set_page_hook(None);
    }
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// Everything a library does with a file and a folder of that name.
fn every_use<B: Backend + 'static>(side: &dyn Side, open: &dyn Fn() -> Lib<B>, raw: &[u8]) {
    let shown = bunko_remote::names::mark(raw);
    let what = shown.as_str();
    side.make(&[], b"Plain");
    side.put(&[b"Plain"], raw, b"zip");
    side.put(&[b"Plain"], b"Vol 2.cbz", b"two");
    side.make(&[], raw);
    side.put(&[raw], b"Vol 1.cbz", b"one");
    side.make(&[], b"Fate");
    side.put(&[b"Fate"], b"Vol 1.cbz", b"one");
    side.make(&[], b"fate");
    side.put(&[b"fate"], raw, b"zero");
    let t = open().steady();

    // Listed, and read.
    assert_eq!(t.names(""), set(&["Plain", "Fate", "fate", what]), "{what}");
    assert_eq!(t.names("Plain"), set(&["Vol 2.cbz", what]), "{what}");
    assert_eq!(t.names(what), set(&["Vol 1.cbz"]), "{what}");
    let file = format!("Plain/{shown}");
    assert_eq!(fs::read(t.abs(&file)).unwrap(), b"zip", "{what}");
    let below = format!("{shown}/Vol 1.cbz");
    assert_eq!(fs::read(t.abs(&below)).unwrap(), b"one", "{what}");

    // Written beside, and inside: the storage gets its own names.
    t.put(&format!("Plain/{shown}.mokuro"), b"{}").unwrap();
    t.put(&format!("{shown}/Vol 1.mokuro"), b"{}").unwrap();
    t.idle();
    // (The marks of `..` and of an empty name are due to the whole name only.)
    let beside = bunko_remote::names::unmark(&format!("{shown}.mokuro"));
    let beside = beside.unwrap_or_else(|| panic!("{what}: no name beside"));
    let mut want: Vec<Item> = vec![
        (b"Vol 2.cbz".to_vec(), Some(b"two".to_vec())),
        (raw.to_vec(), Some(b"zip".to_vec())),
        (beside.clone(), Some(b"{}".to_vec())),
    ];
    want.sort();
    assert_eq!(side.list(&[b"Plain"]), want, "{what}");
    assert_eq!(side.list(&[raw]).len(), 2, "{what}");

    // Renamed, and named so again.
    fs::rename(t.abs(&file), t.abs("Plain/Vol 3.cbz")).unwrap();
    t.idle();
    assert!(side.list(&[b"Plain"]).iter().all(|(n, _)| n != raw));
    fs::rename(t.abs("Plain/Vol 3.cbz"), t.abs(&file)).unwrap();
    t.idle();
    assert_eq!(side.list(&[b"Plain"]), want, "{what}");
    assert_eq!(fs::read(t.abs(&file)).unwrap(), b"zip", "{what}");
    fs::rename(t.abs(&shown), t.abs("Other")).unwrap();
    t.idle();
    assert_eq!(side.list(&[b"Other"]).len(), 2, "{what}");
    assert_eq!(t.names("Other"), set(&["Vol 1.cbz", "Vol 1.mokuro"]));

    // Two spellings of one folder become one, with the file in it.
    t.store.set_case_merge_policy(Arc::new(Merge));
    wait_until(&format!("{what}: the merge"), || {
        t.store.recent_merges().iter().any(|m| m.state == "done")
    });
    let mut both: Vec<Item> = vec![
        (b"Vol 1.cbz".to_vec(), Some(b"one".to_vec())),
        (raw.to_vec(), Some(b"zero".to_vec())),
    ];
    both.sort();
    assert_eq!(side.list(&[b"Fate"]), both, "{what}");
    assert_eq!(t.names("Fate"), set(&["Vol 1.cbz", what]), "{what}");
    assert_eq!(t.names(""), set(&["Plain", "Fate", "Other"]), "{what}");

    // Deleted: that file, and no other.
    fs::remove_file(t.abs(&file)).unwrap();
    t.idle();
    want.retain(|(n, _)| n != raw);
    assert_eq!(side.list(&[b"Plain"]), want, "{what}");
    assert_eq!(side.list(&[b"Fate"]), both, "{what}");
    assert!(
        t.store.conflicts().is_empty(),
        "{what}: {:?}",
        t.store.conflicts()
    );
}

/// Names every kind of storage but OneDrive and a Windows disk can hold.
const ANYWHERE: [&[u8]; 4] = [
    b"a:b.cbz",
    b"a\\b.cbz",
    b"Icon\r",
    "Fate \u{241B}／ Zero".as_bytes(),
];

/// A Drive folder, and one on MEGA, holds a name with a `/` too, and names that a path
/// reads as something else.
#[test]
fn drive_and_mega_use_every_name() {
    for make in [FakeBackend::drive_like, FakeBackend::mega_like] {
        for raw in ANYWHERE
            .into_iter()
            .chain([&b"Ranma 1/2.cbz"[..], b"/", b"../../x"])
        {
            let fake = Arc::new(make());
            fake.reader_mkdir(FOLDER);
            let tmp = TempDir::new().unwrap();
            every_use(&*fake, &|| Lib::open(fake.clone(), &tmp), raw);
        }
    }
}

#[test]
fn a_webdav_server_uses_every_name() {
    for raw in ANYWHERE.into_iter().chain([&b"caf\xe9.cbz"[..]]) {
        let dav = Dav::start();
        let tmp = TempDir::new().unwrap();
        every_use(&dav, &|| Lib::open(Arc::new(dav.connect(&tmp)), &tmp), raw);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_library_folder_uses_every_name() {
    for raw in ANYWHERE.into_iter().chain([&b"caf\xe9.cbz"[..]]) {
        let tmp = TempDir::new().unwrap();
        let disk = Disk(tmp.path().join("Manga"));
        std::fs::create_dir(&disk.0).unwrap();
        every_use(&disk, &|| disk.open(&tmp), raw);
    }
}

fn merges_done<B: Backend + 'static>(t: &Lib<B>) -> usize {
    let merges = t.store.recent_merges();
    merges.iter().filter(|m| m.state == "done").count()
}

/// A losing folder in which the server only reports an error for a file, or names one so
/// that its address leads elsewhere, is never deleted. It keeps the file, under a name of
/// its own, and the series can be written to at once. A client's delete of that folder, and
/// of a series with such a file in it, is refused too.
#[test]
fn a_webdav_folder_with_an_unlisted_file_is_never_deleted() {
    for (odd, raw_hrefs, slash) in [
        (&b"Vol 2.cbz"[..], false, false),
        (b"Vol 2.cbz", false, true),
        (b"What?.cbz", true, false),
    ] {
        let what = format!("{}, slash {slash}", String::from_utf8_lossy(odd));
        let dav = Dav::start();
        dav.make(&[], b"Fate");
        dav.put(&[b"Fate"], b"Vol1.cbz", b"one");
        dav.make(&[], b"fate");
        dav.put(&[b"fate"], b"Vol3.cbz", b"three");
        dav.put(&[b"fate"], odd, b"unseen");
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol1.cbz", b"one");
        dav.make(&[b"Saga"], b"extras");
        dav.put(&[b"Saga", b"extras"], odd, b"unseen");
        {
            let mut st = dav.state.lock();
            st.raw_hrefs = raw_hrefs;
            st.wants_slash = slash;
            if !raw_hrefs {
                st.failing.insert(dav_path(&[b"fate"], odd));
                st.failing.insert(dav_path(&[b"fate (not merged)"], odd));
                st.failing.insert(dav_path(&[b"Saga", b"extras"], odd));
            }
        }
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
        dav.state.lock().deletes.clear(); // the probe's
        t.store.set_case_merge_policy(Arc::new(Merge));
        wait_until(&format!("{what}: the merge"), || merges_done(&t) > 0);
        let unseen = vec![(odd.to_vec(), Some(b"unseen".to_vec()))];
        assert_eq!(dav.list(&[b"fate (not merged)"]), unseen, "{what}");
        assert_eq!(dav.list(&[b"Fate"]).len(), 2, "{what}");
        assert_eq!(
            t.names(""),
            set(&["Fate", "Saga", "fate (not merged)"]),
            "{what}"
        );
        t.put("Fate/Vol 4.cbz", b"four").unwrap();
        t.idle();
        assert_eq!(dav.list(&[b"Fate"]).len(), 3, "{what}");

        for dir in ["fate (not merged)", "Saga"] {
            let e = fs::remove_dir_all(t.abs(dir)).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{what}");
        }
        assert_eq!(dav.list(&[b"Saga"]).len(), 2, "{what}");
        assert_eq!(dav.list(&[b"Saga", b"extras"]), unseen, "{what}");
        assert_eq!(
            dav.state.lock().deletes,
            Vec::<Vec<u8>>::new(),
            "{what}: no DELETE was sent"
        );
    }
}

/// A folder has taken the place of a file Bunko still shows: neither a delete of that file
/// nor of the series takes what is in the folder along.
#[test]
fn a_webdav_folder_in_the_place_of_a_file_is_never_deleted() {
    for series in [true, false] {
        let dav = Dav::start();
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        dav.put(&[b"Saga"], b"extras", b"a file");
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
        let held = t.hold_feed();
        dav.make(&[b"Saga"], b"extras");
        dav.put(&[b"Saga", b"extras"], b"Vol 9.cbz", b"nine");
        dav.state.lock().deletes.clear(); // the probe's
        let e = match series {
            true => fs::remove_dir_all(t.abs("Saga")),
            false => fs::remove_file(t.abs("Saga/extras")),
        }
        .unwrap_err();
        drop(held);
        match series {
            true => assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}"),
            false => assert!(bunko_store::is_conflict(&e), "{e}"),
        }
        assert_eq!(dav.state.lock().deletes, Vec::<Vec<u8>>::new());
        assert_eq!(
            dav.list(&[b"Saga", b"extras"]),
            vec![(b"Vol 9.cbz".to_vec(), Some(b"nine".to_vec()))]
        );
        wait_until("the folder is shown", || {
            fs::exists(t.abs("Saga/extras/Vol 9.cbz"))
        });
    }
}

/// The other way round: a file has the place of a folder Bunko still shows, or of one in the
/// folder that is deleted. It stays, and is shown.
#[test]
fn a_webdav_file_in_the_place_of_a_folder_is_never_deleted() {
    for (dir, slash) in [
        ("Saga", false),
        ("Saga/extras", false),
        ("Saga", true),
        ("Saga/extras", true),
    ] {
        let dav = Dav::start();
        dav.state.lock().wants_slash = slash;
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        dav.make(&[b"Saga"], b"extras");
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
        let held = t.hold_feed();
        dav.put(&[b"Saga"], b"extras", b"a file");
        dav.state.lock().deletes.clear(); // the probe's
        let e = fs::remove_dir_all(t.abs(dir)).unwrap_err();
        drop(held);
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::DirectoryNotEmpty,
            "{dir}: {e}"
        );
        assert_eq!(dav.state.lock().deletes, Vec::<Vec<u8>>::new(), "{dir}");
        assert_eq!(dav.list(&[b"Saga"]).len(), 2, "{dir}");
        wait_until("the file is shown", || fs::is_file(t.abs("Saga/extras")));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_in_the_place_of_a_folder_in_a_library_folder_is_never_deleted() {
    for dir in ["Saga", "Saga/extras"] {
        let tmp = TempDir::new().unwrap();
        let disk = Disk(tmp.path().join("Manga"));
        std::fs::create_dir(&disk.0).unwrap();
        disk.make(&[], b"Saga");
        disk.make(&[b"Saga"], b"extras");
        let t = disk.open(&tmp).steady();
        // Bunko still shows the folder: once it shows the file, a delete takes that.
        let held = t.hold_feed();
        std::fs::remove_dir(disk.at(&[b"Saga"], b"extras")).unwrap();
        disk.put(&[b"Saga"], b"extras", b"a file");
        assert!(fs::is_dir(t.abs("Saga/extras")), "{dir}");
        let e = fs::remove_dir_all(t.abs(dir)).unwrap_err();
        drop(held);
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::DirectoryNotEmpty,
            "{dir}: {e}"
        );
        assert_eq!(disk.list(&[b"Saga"]).len(), 1, "{dir}");
        wait_until("the file is shown", || fs::is_file(t.abs("Saga/extras")));
    }
}

/// Bunko renames `from`, and `back` undoes that in the storage before the next look, with
/// everything as it was: the look finds `from` again, and nothing under the new name.
fn renamed_and_put_back<B: Backend + 'static>(
    t: &Lib<B>,
    (from, to): (&str, &str),
    file: &str,
    back: impl FnOnce(),
) {
    fs::rename(t.abs(from), t.abs(to)).unwrap();
    assert!(!fs::exists(t.abs(from)));
    back();
    t.store.feed().poll_now();
    wait_until(&format!("{from} is shown again"), || {
        fs::is_file(t.abs(&format!("{from}{file}"))) && !fs::exists(t.abs(to))
    });
    assert!(fs::read(t.abs(&format!("{from}{file}"))).is_ok());
}

#[test]
fn what_was_renamed_and_put_back_is_shown_on_a_webdav_server() {
    let dav = Dav::start();
    for dir in [&b"Saga"[..], b"Tale"] {
        dav.make(&[], dir);
        dav.put(&[dir], b"Vol 1.cbz", b"one");
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    let gone = |p: &[u8]| {
        dav.state.lock().tree.remove(p).unwrap();
    };
    renamed_and_put_back(&t, ("Saga/Vol 1.cbz", "Saga/Vol 2.cbz"), "", || {
        gone(&dav_path(&[b"Saga"], b"Vol 2.cbz"));
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
    });
    renamed_and_put_back(&t, ("Tale", "Story"), "/Vol 1.cbz", || {
        gone(&dav_path(&[b"Story"], b"Vol 1.cbz"));
        gone(&dav_path(&[], b"Story"));
        dav.make(&[], b"Tale");
        dav.put(&[b"Tale"], b"Vol 1.cbz", b"one");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn what_was_renamed_and_put_back_is_shown_in_a_library_folder() {
    let tmp = TempDir::new().unwrap();
    let disk = Disk(tmp.path().join("Manga"));
    std::fs::create_dir(&disk.0).unwrap();
    for dir in [&b"Saga"[..], b"Tale"] {
        disk.make(&[], dir);
        disk.put(&[dir], b"Vol 1.cbz", b"one");
    }
    let t = disk.open(&tmp).steady();
    for (from, to, file) in [
        ("Saga/Vol 1.cbz", "Saga/Vol 2.cbz", ""),
        ("Tale", "Story", "/Vol 1.cbz"),
    ] {
        renamed_and_put_back(&t, (from, to), file, || {
            std::fs::rename(disk.0.join(to), disk.0.join(from)).unwrap();
        });
    }
}

/// Nor does a rename of that file move the folder, also not on a server that wants a folder
/// named with a final `/` and so is asked twice.
#[test]
fn a_webdav_folder_in_the_place_of_a_file_is_never_renamed() {
    for slash in [false, true] {
        let dav = Dav::start();
        dav.state.lock().wants_slash = slash;
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"extras", b"a file");
        let tmp = TempDir::new().unwrap();
        let backend = Arc::new(dav.connect(&tmp));
        let t = Lib::open(backend.clone(), &tmp).steady();
        let held = t.hold_feed();
        dav.make(&[b"Saga"], b"extras");
        dav.put(&[b"Saga", b"extras"], b"Vol 9.cbz", b"nine");
        dav.state.lock().moves.clear(); // the probe's
        let (from, to) = (t.abs("Saga/extras"), t.abs("Saga/more"));
        let e = fs::rename(&from, &to).unwrap_err();
        drop(held);
        assert!(bunko_store::is_conflict(&e), "{e}");
        if slash {
            // The driver by itself: what a look before it cannot rule out.
            let r = backend.update("Saga/extras", None, Some("more"), None);
            let r = dav.rt.block_on(r);
            assert!(
                matches!(r, Err(bunko_remote::BErr::PreconditionFailed)),
                "{r:?}"
            );
        }
        assert_eq!(dav.state.lock().moves, Vec::<Vec<u8>>::new());
        wait_until("the folder is shown", || fs::exists(from.join("Vol 9.cbz")));
        fs::rename(&from, &to).unwrap();
        assert_eq!(dav.list(&[b"Saga", b"more"]).len(), 1);
    }
}

/// A server can take a name that is not UTF-8 for another one, and so do to that entry what
/// it was asked to do to this one: nothing is renamed or deleted by such a name.
#[test]
fn a_webdav_server_never_renames_or_deletes_the_neighbour() {
    let (stray, meant) = (&b"caf\xe9"[..], "café".as_bytes());
    let dav = Dav::start();
    dav.make(&[], b"Saga");
    for name in [stray, meant] {
        dav.make(&[], name);
        dav.put(&[name], b"Vol 1.cbz", b"one");
        dav.put(&[b"Saga"], name, name);
    }
    dav.make(&[], b"Kept");
    dav.put(&[b"Saga"], b"kept", b"kept");
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    {
        let mut st = dav.state.lock();
        st.guesses = true;
        st.deletes.clear(); // the probe's
        st.moves.clear();
    }
    let shown = bunko_remote::names::mark(stray);
    for (rel, onto) in [
        (shown.clone(), "Kept"),
        (format!("Saga/{shown}"), "Saga/kept"),
    ] {
        let from = t.abs(&rel);
        fs::rename(&from, t.abs("Saga/more")).expect_err(&rel);
        // Nor does what has the new name go for it.
        let e = fs::rename(&from, t.abs(onto)).expect_err(&rel);
        assert!(bunko_store::is_conflict(&e), "{rel}: {e}");
        assert!(fs::exists(t.abs(onto)), "{rel}");
        match fs::is_dir(&from) {
            true => {
                let e = fs::remove_dir_all(&from).expect_err(&rel);
                assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}");
            }
            false => {
                let e = fs::remove_file(&from).expect_err(&rel);
                assert!(bunko_store::is_conflict(&e), "{rel}: {e}");
            }
        }
        assert!(fs::exists(&from), "{rel}");
    }
    {
        let st = dav.state.lock();
        assert_eq!((&st.deletes, &st.moves), (&vec![], &vec![]));
    }
    assert_eq!(dav.list(&[b"Saga"]).len(), 3);
    assert_eq!(dav.list(&[meant]).len(), 1);
    fs::rename(t.abs("Saga/café"), t.abs("Saga/more")).unwrap();
}

/// A folder the server shows in its parent and then does not find itself: nothing says what
/// is in it. Neither it nor a folder it is in is deleted, whether the index shows a file
/// there or not.
#[test]
fn a_webdav_folder_that_only_its_parent_shows_is_never_deleted() {
    let dav = Dav::start();
    for series in [&b"Saga"[..], b"Bare"] {
        dav.make(&[], series);
        dav.make(&[series], b"a+b");
        dav.put(&[series, b"a+b"], b"Vol 2.cbz", b"unseen");
        let lost = dav_path(&[series], b"a+b");
        dav.state.lock().lost.insert(lost);
    }
    dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
    dav.make(&[], b"Gone");
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    dav.state.lock().deletes.clear(); // the probe's
    assert_eq!(t.names("Saga"), set(&["Vol 1.cbz", "a+b"]));
    for dir in ["Saga", "Bare", "Saga/a+b", "Bare/a+b"] {
        let e = fs::remove_dir_all(t.abs(dir)).expect_err(dir);
        assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{dir}");
        assert!(fs::is_dir(t.abs(dir)), "{dir}");
    }
    assert_eq!(dav.state.lock().deletes, Vec::<Vec<u8>>::new());
    for series in [&b"Saga"[..], b"Bare"] {
        assert_eq!(dav.list(&[series, b"a+b"]).len(), 1);
    }
    // One that is gone from its parent too was not deleted by this; the feed drops it.
    let held = t.hold_feed();
    dav.state.lock().tree.remove(&dav_path(&[], b"Gone"));
    let e = fs::remove_dir_all(t.abs("Gone")).unwrap_err();
    drop(held);
    assert!(bunko_store::is_unavailable(&e), "{e}");
    wait_until("the feed", || !fs::exists(t.abs("Gone")));
}

/// A name that is nearly as long as a disk allows is written and replaced like any other:
/// what Bunko calls the file on its way does not depend on it.
#[test]
fn a_long_name_is_uploaded_to_a_webdav_server() {
    let dav = Dav::start();
    let title = "巻".repeat(82);
    let tmp = TempDir::new().unwrap();
    dav.make(&[], b"Saga");
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    for (ext, len) in [("cbz", 250), ("mokuro", 253)] {
        let name = format!("{title}.{ext}");
        assert_eq!(name.len(), len);
        for bytes in [&b"one"[..], b"another"] {
            fs::write(t.abs(&format!("Saga/{name}")), bytes).expect(ext);
            assert!(
                dav.list(&[b"Saga"])
                    .contains(&(name.clone().into_bytes(), Some(bytes.to_vec()))),
                "{ext}"
            );
        }
    }
    assert_eq!(dav.list(&[b"Saga"]).len(), 2, "no file on its way is left");
}

/// The result for a volume whose name leaves no room for it has a name that no disk holds.
/// It ends with one entry, whatever the server says to such a name, and the rest of the
/// series is written, listed and renamed as ever.
#[test]
fn a_name_the_server_does_not_hold_holds_nothing_up() {
    let title = "巻".repeat(83);
    for long in [Long::Fails, Long::Refused, Long::Breaks] {
        let dav = Dav::start();
        dav.state.lock().long = long;
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        dav.put(&[b"Saga"], format!("{title}.cbz").as_bytes(), b"long");
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
        let deferred = |rel: &str, origin: Origin, mode: Mode| {
            let src = t.tmp.join("staged");
            std::fs::write(&src, b"{}").unwrap();
            let w = WriteIntent::new(mode, origin, Durability::Deferred);
            fs::publish(&src, t.abs(rel), &w).unwrap();
        };
        let result = format!("Saga/{title}.mokuro");
        assert_eq!(result.len() - "Saga/".len(), 256);
        let ocr = Origin::Ocr { claim: "c1".into() };
        deferred(&result, ocr, Mode::CreateNew);
        for rel in ["Saga/series.json", "catalog.json"] {
            deferred(rel, Origin::Compiler, Mode::Replace { base: None });
        }
        t.idle();
        let held = |dir: &[&[u8]], name: &[u8]| dav.list(dir).iter().any(|(n, _)| n == name);
        assert!(held(&[b"Saga"], b"series.json"), "{long:?}");
        assert!(held(&[], b"catalog.json"), "{long:?}");
        let entries = t.store.conflicts();
        assert!(
            matches!(&entries[..], [(_, path, _)] if *path == result),
            "{long:?}: {entries:?}"
        );

        // A client that asks for such a name hears so, and nothing is moved to it.
        t.put(&result, b"{}").expect_err("no such name");
        let vol = t.abs(&format!("Saga/{title}.cbz"));
        fs::rename(&vol, t.abs(&format!("Saga/{title}.mokuro"))).expect_err("no such name");
        assert_eq!(fs::read(&vol).unwrap(), b"long", "{long:?}");
        assert!(dav.state.lock().broken.is_empty(), "{long:?}");
        dav.put(&[b"Saga"], b"Vol 2.cbz", b"two");
        t.store.feed().poll_now();
        wait_until("the next volume", || fs::exists(t.abs("Saga/Vol 2.cbz")));
        assert_eq!(t.store.health(), bunko_store::Health::Online, "{long:?}");
    }
}

/// A folder has taken a name that the library does not show yet, on a server that redirects
/// a file away from it: a rename to that name is refused as one to a taken name, and the
/// folder is shown.
#[test]
fn a_rename_onto_an_unlisted_folder_is_refused_as_a_taken_name() {
    for redirects in [false, true] {
        let dav = Dav::start();
        dav.state.lock().redirects = redirects;
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
        let held = t.hold_feed();
        dav.make(&[b"Saga"], b"Vol 2.cbz");
        dav.put(&[b"Saga", b"Vol 2.cbz"], b"Vol 9.cbz", b"nine");
        let (from, to) = (t.abs("Saga/Vol 1.cbz"), t.abs("Saga/Vol 2.cbz"));
        let e = fs::rename(&from, &to).unwrap_err();
        drop(held);
        assert!(bunko_store::is_conflict(&e), "{redirects}: {e}");
        assert_eq!(fs::read(&from).unwrap(), b"one", "{redirects}");
        assert_eq!(dav.list(&[b"Saga"]).len(), 2, "{redirects}");
        wait_until("the folder is shown", || fs::exists(to.join("Vol 9.cbz")));
    }
}

/// A file in the place of a folder whose files the library shows: they are gone, whatever
/// the server answers to an address that goes on after the file. The library goes on, also
/// where Bunko finds it so when it lists everything.
#[test]
fn a_file_in_the_place_of_a_full_folder_does_not_stop_the_library() {
    for ends_at_files in [false, true] {
        for listed_anew in [false, true] {
            let what = format!("405 {ends_at_files}, listed anew {listed_anew}");
            let dav = Dav::start();
            dav.make(&[], b"Saga");
            dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
            dav.make(&[b"Saga"], b"extras");
            dav.make(&[b"Saga", b"extras"], b"deep");
            dav.put(&[b"Saga", b"extras", b"deep"], b"Vol 9.cbz", b"nine");
            dav.put(&[b"Saga", b"extras"], b"Vol 8.cbz", b"eight");
            // The driver keeps what it has listed there.
            let (tmp, driver) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let mut t = Lib::open(Arc::new(dav.connect(&driver)), &tmp).steady();
            assert!(fs::exists(t.abs("Saga/extras/deep/Vol 9.cbz")), "{what}");
            {
                let mut st = dav.state.lock();
                st.ends_at_files = ends_at_files;
                let extras = dav_path(&[b"Saga"], b"extras");
                st.tree.retain(|k, _| !k.starts_with(&extras));
                st.tree.insert(extras, Some(b"a file".to_vec()));
            }
            if listed_anew {
                drop(t);
                let driver = TempDir::new().unwrap();
                t = Lib::open(Arc::new(dav.connect(&driver)), &tmp).steady();
            } else {
                t.store.feed().poll_now();
            }
            wait_until(&what, || fs::is_file(t.abs("Saga/extras")));
            assert!(!fs::exists(t.abs("Saga/extras/Vol 8.cbz")), "{what}");
            // The next look finds its way too.
            dav.put(&[b"Saga"], b"Vol 2.cbz", b"two");
            t.store.feed().poll_now();
            wait_until(&what, || fs::exists(t.abs("Saga/Vol 2.cbz")));
            assert_eq!(t.store.health(), bunko_store::Health::Online, "{what}");
        }
    }
}

/// A merge on a server that wants a folder's final `/` takes the subfolder along and removes
/// the emptied folder there.
#[test]
fn a_merge_leaves_no_folder_on_a_webdav_server_that_wants_final_slashes() {
    let dav = Dav::start();
    dav.state.lock().wants_slash = true;
    dav.make(&[], b"Fate");
    dav.put(&[b"Fate"], b"Vol 1.cbz", b"one");
    dav.make(&[], b"fate");
    dav.put(&[b"fate"], b"Vol 2.cbz", b"two");
    dav.make(&[b"fate"], b"extras");
    dav.put(&[b"fate", b"extras"], b"Vol 9.cbz", b"nine");
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    t.store.set_case_merge_policy(Arc::new(Merge));
    wait_until("the merge", || merges_done(&t) > 0);
    t.idle();
    assert_eq!(t.names("").len(), 1, "{:?}", t.names(""));
    assert_eq!(dav.list(&[]).len(), 1, "{:?}", dav.list(&[]));
    let series = dav.list(&[]).remove(0).0;
    let volumes = dav.list(&[&series]);
    let held = |name: &[u8], bytes: &[u8]| volumes.contains(&(name.to_vec(), Some(bytes.to_vec())));
    assert!(
        held(b"Vol 1.cbz", b"one") && held(b"Vol 2.cbz", b"two"),
        "{volumes:?}"
    );
    let extras = dav.list(&[&series, b"extras"]);
    assert_eq!(extras, [(b"Vol 9.cbz".to_vec(), Some(b"nine".to_vec()))]);
}

/// A server that answers 403 to the rename: the folder stays, one entry says so, the
/// library stays online, and no merge is recorded again and again.
#[test]
fn a_webdav_folder_the_server_does_not_rename_stays() {
    let dav = Dav::start();
    dav.make(&[], b"Fate");
    dav.put(&[b"Fate"], b"Vol 1.cbz", b"one");
    dav.make(&[], b"fate");
    dav.put(&[b"fate"], b"Vol 2.cbz", b"unseen");
    {
        let mut st = dav.state.lock();
        st.failing.insert(dav_path(&[b"fate"], b"Vol 2.cbz"));
        st.fixed.insert(dav_path(&[], b"fate"));
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    dav.state.lock().deletes.clear(); // the probe's
    t.store.set_case_merge_policy(Arc::new(Merge));
    wait_until("the entry", || !t.store.conflict_rows().is_empty());
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(300));
        t.store.expire_merge_memos();
    }
    let rows = t.store.conflict_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].detail.contains("403"), "{rows:?}");
    assert_eq!(t.store.recent_merges().len(), 1);
    assert_eq!(t.store.health(), bunko_store::Health::Online);
    assert_eq!(dav.list(&[b"fate"]).len(), 1);
    assert_eq!(dav.state.lock().deletes, Vec::<Vec<u8>>::new());
}

/// A server that moves or deletes a part of a folder and answers 207: that is no success.
/// What stayed behind stays in the library, and what the server did is looked up at once.
#[test]
fn a_webdav_folder_the_server_moves_or_deletes_in_part_is_not_done() {
    let dav = Dav::start();
    for series in [&b"Saga"[..], b"Other"] {
        dav.make(&[], series);
        dav.put(&[series], b"Vol 1.cbz", b"one");
        dav.put(&[series], b"Vol 2.cbz", b"two");
        let stuck = dav_path(&[series], b"Vol 2.cbz");
        dav.state.lock().stuck.insert(stuck);
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    fs::rename(t.abs("Saga"), t.abs("Saga 2")).unwrap_err();
    assert_eq!(fs::read(t.abs("Saga/Vol 2.cbz")).unwrap(), b"two");
    wait_until("both folders are shown", || {
        fs::is_file(t.abs("Saga 2/Vol 1.cbz")) && !fs::exists(t.abs("Saga/Vol 1.cbz"))
    });
    assert_eq!(fs::read(t.abs("Saga/Vol 2.cbz")).unwrap(), b"two");

    fs::remove_dir_all(t.abs("Other")).unwrap_err();
    wait_until("what is left of it is shown", || {
        !fs::exists(t.abs("Other/Vol 1.cbz"))
    });
    assert_eq!(fs::read(t.abs("Other/Vol 2.cbz")).unwrap(), b"two");
    t.idle();
}

/// A delete that could not reach the storage is an error. The library may list the files no
/// more then; once they are back, the next try takes them, with hours to go to the next poll.
#[test]
fn a_delete_that_does_not_reach_a_webdav_server_is_an_error() {
    let all = |rel: &str| rel == "Saga";
    let one = |away: &str, rel: &str| {
        let what = format!("{away}: {rel}");
        let dav = Dav::start();
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        let tmp = TempDir::new().unwrap();
        let t = Lib::leased(Arc::new(dav.connect(&tmp)), &tmp);
        t.put("Saga/own.cbz", b"own").unwrap();
        // The look that a start ends with is over: one that is running now could find a part
        // of the tree gone. The first round can leave one more to come, the second does not.
        for name in ["one.txt", "two.txt"] {
            dav.put(&[], name.as_bytes(), b"a look");
            t.store.feed().poll_now();
            wait_until("a look", || fs::exists(t.abs(name)));
            std::thread::sleep(Duration::from_millis(100));
        }
        let remove = || match all(rel) {
            true => fs::remove_dir_all(t.abs(rel)),
            false => fs::remove_file(t.abs(rel)),
        };
        let tree = dav.state.lock().tree.clone();
        {
            let mut st = dav.state.lock();
            st.tree.clear();
            if away == "series" {
                st.tree = tree.clone();
                st.tree
                    .retain(|k, _| !k.starts_with(&dav_path(&[b"Saga"], b"")));
            } else if away != "nothing" {
                st.tree.insert(b"dav".to_vec(), None);
                st.tree.insert(DAV_ROOT.into(), None);
            }
            if away == "stray" {
                st.tree
                    .insert(dav_path(&[], b"notes.txt"), Some(b"mine".to_vec()));
            }
        }
        let e = remove().expect_err(&what);
        assert!(bunko_store::is_unavailable(&e), "{what}: {e}");
        let gone = [DAV_ROOT, "/", rel].concat().into_bytes();
        assert!(!dav.state.lock().deletes.contains(&gone), "{what}");
        // The feed looks again soon. It leaves out what it does not find, but nothing when
        // the library folder itself is not there.
        if away == "nothing" {
            wait_until("the look", || {
                matches!(t.store.engine_state(), EngineState::Suspect { .. })
            });
            assert!(fs::exists(t.abs(rel)), "{what}");
        } else {
            wait_until("the look", || !fs::exists(t.abs("Saga/Vol 1.cbz")));
        }
        dav.state.lock().tree = tree;
        wait_until("the next try", || remove().is_ok());
        let left = dav.state.lock().tree.keys().cloned().collect::<Vec<_>>();
        assert!(!left.contains(&gone), "{what}");
        assert!(!fs::exists(t.abs(rel)), "{what}");
    };
    // All at once: the feed rests between two looks.
    std::thread::scope(|s| {
        for away in ["nothing", "empty", "stray", "series"] {
            for rel in ["Saga/Vol 1.cbz", "Saga/own.cbz", "Saga"] {
                s.spawn(move || one(away, rel));
            }
        }
    });
}

/// The same for a delete that waits for an upload of Bunko's own.
#[test]
fn a_waiting_delete_that_does_not_reach_a_webdav_server_is_an_error() {
    for rel in ["Saga", "Saga/Vol 1.cbz"] {
        let dav = Dav::start();
        for series in [b"Saga", b"More"] {
            dav.make(&[], series);
            dav.put(&[series], b"Vol 1.cbz", b"one");
        }
        let tmp = TempDir::new().unwrap();
        let t = Lib::leased(Arc::new(dav.connect(&tmp)), &tmp);
        t.idle();
        dav.state.lock().slow_in = Some(dav_path(&[], b"Saga"));
        let (state, store, abs) = (dav.state.clone(), Arc::downgrade(&t.store), t.abs(rel));
        t.store.set_failpoint(Some(Arc::new(move |at: &str| {
            // The delete has found the upload on its way, and waits for it from here on.
            if at == "settle" && state.lock().slow_in.is_some() {
                {
                    let mut st = state.lock();
                    st.tree.clear();
                    st.tree.insert(b"dav".to_vec(), None);
                    st.tree.insert(DAV_ROOT.into(), None);
                }
                wait_until("the feed to drop it", || {
                    store.upgrade().unwrap().feed().poll_now();
                    std::thread::sleep(Duration::from_millis(100));
                    !fs::exists(&abs)
                });
                state.lock().slow_in = None;
            }
            false
        })));
        // For the series its cover, for the volume a new version of it.
        let (to, mode) = match rel {
            "Saga" => ("Saga/Vol 1.webp", Mode::CreateNew),
            _ => (rel, Mode::Replace { base: None }),
        };
        let src = tmp.path().join("bytes");
        std::fs::write(&src, b"by Bunko").unwrap();
        let own = WriteIntent::new(mode, Origin::Compiler, Durability::Deferred);
        fs::publish(&src, t.abs(to), &own).unwrap();
        wait_until("the upload", || dav.state.lock().waits);
        let r = match rel {
            "Saga" => fs::remove_dir_all(t.abs(rel)),
            _ => fs::remove_file(t.abs(rel)),
        };
        assert!(dav.state.lock().slow_in.is_none(), "{rel}: it did not wait");
        t.store.set_failpoint(None);
        let e = r.expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        let gone = [DAV_ROOT, "/", rel].concat().into_bytes();
        assert!(!dav.state.lock().deletes.contains(&gone), "{rel}");
    }
}

/// The server took a part, and does not say what became of the rest.
#[test]
fn a_webdav_folder_delete_that_breaks_off_is_not_done() {
    let dav = Dav::start();
    dav.make(&[], b"Saga");
    dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
    dav.put(&[b"Saga"], b"Vol 2.cbz", b"two");
    let tmp = TempDir::new().unwrap();
    let t = Lib::leased(Arc::new(dav.connect(&tmp)), &tmp);
    {
        let mut st = dav.state.lock();
        st.stuck.insert(dav_path(&[b"Saga"], b"Vol 2.cbz"));
        st.goes_after_delete = true;
    }
    let e = fs::remove_dir_all(t.abs("Saga")).unwrap_err();
    assert!(bunko_store::is_unavailable(&e), "{e}");
    assert!(fs::exists(t.abs("Saga/Vol 2.cbz")));
}

/// Another program deleted it a moment ago. A server whose disk is away answers the same, so
/// that is an error, and the library shows it no more after the next look.
#[test]
fn what_is_gone_from_a_webdav_server_already_is_an_error_once() {
    for rel in ["Saga/Vol 1.cbz", "Saga/own.cbz", "Saga"] {
        let dav = Dav::start();
        dav.make(&[], b"Saga");
        dav.put(&[b"Saga"], b"Vol 1.cbz", b"one");
        let tmp = TempDir::new().unwrap();
        let t = Lib::leased(Arc::new(dav.connect(&tmp)), &tmp);
        t.put("Saga/own.cbz", b"own").unwrap();
        let gone = [DAV_ROOT, "/", rel].concat().into_bytes();
        dav.state.lock().tree.retain(|k, _| !k.starts_with(&gone));
        let e = match rel {
            "Saga" => fs::remove_dir_all(t.abs(rel)),
            _ => fs::remove_file(t.abs(rel)),
        }
        .expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        wait_until("the feed", || !fs::exists(t.abs(rel)));
    }
}

/// The same when a folder is set aside after a merge: it stays, and one entry says why.
#[test]
fn a_webdav_folder_set_aside_in_part_stays() {
    let dav = Dav::start();
    dav.make(&[], b"Fate");
    dav.put(&[b"Fate"], b"Vol 1.cbz", b"one");
    dav.make(&[], b"fate");
    dav.put(&[b"fate"], b"Vol 2.cbz", b"unseen");
    {
        let mut st = dav.state.lock();
        st.failing.insert(dav_path(&[b"fate"], b"Vol 2.cbz"));
        st.stuck.insert(dav_path(&[b"fate"], b"Vol 2.cbz"));
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(Arc::new(dav.connect(&tmp)), &tmp).steady();
    dav.state.lock().deletes.clear(); // the probe's
    t.store.set_case_merge_policy(Arc::new(Merge));
    wait_until("the entry", || !t.store.conflict_rows().is_empty());
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(300));
        t.store.expire_merge_memos();
    }
    let rows = t.store.conflict_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].path, "fate");
    assert!(rows[0].detail.contains("207"), "{rows:?}");
    assert_eq!(dav.list(&[b"fate"]).len(), 1);
    // The part the server did make is shown, and no more of the kind follow it.
    wait_until("the new folder", || {
        t.names("") == set(&["Fate", "fate", "fate (not merged)"])
    });
    assert_eq!(dav.state.lock().deletes, Vec::<Vec<u8>>::new());
}

/// On a disk that keeps two spellings of one name, a link in the emptied folder is in it.
#[cfg(target_os = "linux")]
#[test]
fn a_library_folder_with_a_link_in_it_is_set_aside() {
    let tmp = TempDir::new().unwrap();
    let disk = Disk(tmp.path().join("Manga"));
    std::fs::create_dir(&disk.0).unwrap();
    disk.make(&[], b"Fate");
    disk.put(&[b"Fate"], b"Vol 1.cbz", b"one");
    disk.make(&[], b"fate");
    disk.put(&[b"fate"], b"Vol 2.cbz", b"two");
    std::os::unix::fs::symlink("/elsewhere", disk.at(&[b"fate"], b"Vol 3.cbz")).unwrap();
    let t = disk.open(&tmp).steady();
    t.store.set_case_merge_policy(Arc::new(Merge));
    wait_until("the merge", || merges_done(&t) > 0);
    assert_eq!(t.names(""), set(&["Fate", "fate (not merged)"]));
    assert_eq!(t.names("Fate"), set(&["Vol 1.cbz", "Vol 2.cbz"]));
    let link = disk.at(&[b"fate (not merged)"], b"Vol 3.cbz");
    assert!(link.symlink_metadata().unwrap().is_symlink());
}

/// `..` and the empty name: listed, read, moved away, and never used as a path.
#[test]
fn the_names_that_are_paths_themselves_are_shown_too() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_mkdir(FOLDER);
    let side: &FakeBackend = &fake;
    for raw in [&b".."[..], b".", b""] {
        side.make(&[], raw);
        side.put(&[raw], b"Vol 1.cbz", raw);
        side.put(&[raw], raw, b"in itself");
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(fake.clone(), &tmp).steady();
    assert_eq!(t.names(""), set(&["␛", "␛046", "␛046␛046"]));
    for (raw, shown) in [(&b".."[..], "␛046␛046"), (b".", "␛046"), (b"", "␛")] {
        assert_eq!(t.names(shown), set(&["Vol 1.cbz", shown]));
        assert_eq!(fs::read(t.abs(&format!("{shown}/Vol 1.cbz"))).unwrap(), raw);
        assert_eq!(
            fs::read(t.abs(&format!("{shown}/{shown}"))).unwrap(),
            b"in itself"
        );
    }
    fs::rename(t.abs("␛046␛046"), t.abs("Two dots")).unwrap();
    fs::remove_dir_all(t.abs("␛046")).unwrap();
    t.idle();
    let left: Vec<Vec<u8>> = side.list(&[]).into_iter().map(|(n, _)| n).collect();
    assert_eq!(left, [&b""[..], b"Two dots"]);
}

/// A name with a `/` and one with the full-width sign the mark uses are two names.
#[test]
fn a_mark_never_covers_another_name() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_mkdir(FOLDER);
    let side: &FakeBackend = &fake;
    for (raw, bytes) in [
        ("Ranma 1/2", &b"half"[..]),
        ("Ranma 1／2", b"wide"),
        ("Ranma 1\u{241B}／2", b"marked"),
    ] {
        side.make(&[], raw.as_bytes());
        side.put(&[raw.as_bytes()], b"Vol 1.cbz", bytes);
        side.put(&[], format!("{raw}.txt").as_bytes(), bytes);
    }
    let tmp = TempDir::new().unwrap();
    let t = Lib::open(fake.clone(), &tmp).steady();
    for (shown, bytes) in [
        ("Ranma 1␛／2", &b"half"[..]),
        ("Ranma 1／2", b"wide"),
        ("Ranma 1␛␛／2", b"marked"),
    ] {
        let vol = format!("{shown}/Vol 1.cbz");
        assert_eq!(fs::read(t.abs(&vol)).unwrap(), bytes, "{shown}");
        let text = format!("{shown}.txt");
        assert_eq!(fs::read(t.abs(&text)).unwrap(), bytes, "{shown}");
    }
    assert_eq!(t.names("").len(), 6);
    t.store.set_case_merge_policy(Arc::new(Merge));
    std::thread::sleep(Duration::from_millis(500));
    assert!(t.store.recent_merges().is_empty(), "nothing to merge");
}

/// Two spellings with one fold are one series however they are marked: they are merged, and
/// the storage keeps a name of its own.
#[test]
fn marked_spellings_of_one_name_are_merged() {
    for (one, other) in [
        ("D: Gray", "D\u{200B}: Gray"),
        ("S: 1", "\u{17F}: 1"),
        ("..", "..\u{200B}"),
    ] {
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_mkdir(FOLDER);
        let side: &FakeBackend = &fake;
        for (dir, vol) in [(one, &b"Vol 1.cbz"[..]), (other, b"Vol 2.cbz")] {
            side.make(&[], dir.as_bytes());
            side.put(&[dir.as_bytes()], vol, vol);
        }
        let tmp = TempDir::new().unwrap();
        let t = Lib::open(fake.clone(), &tmp).steady();
        assert_eq!(t.names("").len(), 2, "{one}");
        t.store.set_case_merge_policy(Arc::new(Merge));
        wait_until("the merge", || merges_done(&t) > 0);
        let shown = bunko_remote::names::mark(one.as_bytes());
        assert_eq!(t.names(""), set(&[&shown]), "{one}");
        assert_eq!(t.names(&shown), set(&["Vol 1.cbz", "Vol 2.cbz"]), "{one}");
        assert_eq!(side.list(&[one.as_bytes()]).len(), 2, "{one}");
        assert!(t.store.conflicts().is_empty(), "{one}");
    }
}

/// An index without the current name rule is listed again once and answers with what it
/// holds meanwhile. No other name changes.
#[test]
fn an_index_with_another_name_rule_is_listed_once() {
    for older_fold in [false, true] {
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_mkdir(FOLDER);
        let side: &FakeBackend = &fake;
        side.make(&[], b"Plain");
        side.put(&[b"Plain"], b"Vol 1.cbz", b"one");
        side.put(&[b"Plain"], b"1/2.cbz", b"half");
        side.make(&[], b"Ranma 1/2");
        side.put(&[b"Ranma 1/2"], b"Vol 1.cbz", b"ranma");
        let tmp = TempDir::new().unwrap();
        drop(Lib::open(fake.clone(), &tmp).steady());

        let db = tmp.path().join("cloud/s/index.sqlite");
        {
            // An index with other names than the rule gives: as they are, without an entry.
            let idx = Index::open(&db).unwrap();
            let roots: Vec<_> = nodes(&fake, &walk_to(&fake, &[]));
            let odd = roots.iter().find(|n| n.name_raw == b"Ranma 1/2").unwrap();
            let plain = roots.iter().find(|n| n.name_raw == b"Plain").unwrap();
            let half = nodes(&fake, &plain.pid)
                .into_iter()
                .find(|n| n.name_raw == b"1/2.cbz")
                .unwrap();
            let vol = nodes(&fake, &odd.pid).remove(0);
            let tx = idx.begin().unwrap();
            for n in [&vol, odd, &half] {
                idx.remove(&tx, &n.pid).unwrap();
            }
            for n in [odd, &vol, &half] {
                idx.upsert(&tx, n, idx.generation(), 1_000_000).unwrap();
            }
            tx.commit().unwrap();
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute("DELETE FROM meta WHERE k = 'name_rule'", [])
                .unwrap();
            if older_fold {
                conn.execute("UPDATE meta SET v = '3' WHERE k = 'fold_rule'", [])
                    .unwrap();
            }
        }
        fake.reset_calls();
        // The listing waits until the test has looked at what is served without it.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        fake.set_list_hook(Some(Arc::new(move |n| {
            if n == 1 {
                let _ = wait.lock().recv_timeout(WAIT);
            }
        })));
        let t = Lib::open(fake.clone(), &tmp);
        wait_until("the listing", || fake.calls(FakeOp::ListAll) == 1);
        assert_eq!(t.names(""), set(&["Plain"]));
        assert_eq!(t.names("Plain"), set(&["Vol 1.cbz"]));
        assert_eq!(fs::read(t.abs("Plain/Vol 1.cbz")).unwrap(), b"one");
        go.send(()).unwrap();
        let t = t.steady();
        fake.set_list_hook(None);
        assert_eq!(t.names(""), set(&["Plain", "Ranma 1␛／2"]));
        assert_eq!(t.names("Plain"), set(&["Vol 1.cbz", "1␛／2.cbz"]));
        assert_eq!(fs::read(t.abs("Ranma 1␛／2/Vol 1.cbz")).unwrap(), b"ranma");
        assert!(t.store.conflicts().is_empty(), "{:?}", t.store.conflicts());
        assert_eq!(fake.calls(FakeOp::ListAll), 1, "one listing for both rules");
        drop(t);
        drop(Lib::open(fake.clone(), &tmp).steady());
        assert_eq!(fake.calls(FakeOp::ListAll), 1, "and none after it");
    }
}
