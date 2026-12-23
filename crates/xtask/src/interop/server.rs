//! One throwaway Bunko server for a scenario: an isolated config and data dir, setup
//! completed over the API, catalog on, nothing reaching the network. A rig server can
//! also keep its library in a cloud account (cloudsim, or rclone's WebDAV), or in a
//! library folder on this disk, signed in the way a connected server is: its
//! credentials file and `storage.library`.

use super::http;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use std::net::{SocketAddr, TcpListener};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(300);

/// The password of every [`SeedUser`] the rig creates.
pub const SEED_PASSWORD: &str = "rig-password-1";

pub struct Server {
    bin: PathBuf,
    dir: PathBuf,
    env: Vec<(String, String)>,
    pub addr: SocketAddr,
    /// `Basic …` for the admin account (WebDAV writes).
    pub auth: String,
    child: Option<Child>,
}

/// Where a rig server keeps its library. A few per run: the size of a login is no
/// concern.
#[derive(Debug, Clone, Default)]
#[allow(clippy::large_enum_variant)]
pub enum Backend {
    /// `<dir>/library` on this disk.
    #[default]
    Local,
    /// A cloud folder the server is already signed in to.
    Cloud(CloudLogin),
}

/// A cloud sign-in as a connected server keeps it: the `storage.library` backend and
/// one entry of `<base>/cloud/credentials.json`. A library folder keeps one too: a stub
/// with no secret, as the connect flow writes it. `Debug` leaves out the credential
/// and the extra configuration, which hold secrets on a live account.
#[derive(Clone, Default)]
pub struct CloudLogin {
    /// `storage.library.backend`: `gdrive`, `onedrive`, `mega`, `webdav` or `folder`.
    pub backend: &'static str,
    /// The account id the store id is made from (WebDAV: `user@url`; a folder: its
    /// path, [`folder_account_id`]).
    pub account_id: String,
    /// The credentials entry, `provider` and `account_id` filled in on write.
    pub credential: serde_json::Value,
    /// WebDAV: the server's URL and user (`storage.library.webdav`).
    pub webdav: Option<(String, String)>,
    /// A folder: the library folder (`storage.library.path`).
    pub path: Option<PathBuf>,
    /// The library folder in the account (`storage.library.folder`); default
    /// [`CLOUD_FOLDER`]. A live run's sandbox has a name of its own.
    pub folder: Option<String>,
    /// The Google pairing part of the store id; default `release` for Drive.
    pub pairing: Option<String>,
    /// More `storage.library` keys, as YAML lines indented four spaces (a live Drive
    /// run's `oauth.google` client).
    pub library_yaml: Option<String>,
}

impl std::fmt::Debug for CloudLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudLogin")
            .field("backend", &self.backend)
            .field("account_id", &self.account_id)
            .field("webdav", &self.webdav.as_ref().map(|(url, _)| url))
            .field("path", &self.path)
            .field("folder", &self.folder)
            .field("pairing", &self.pairing)
            .finish_non_exhaustive()
    }
}

impl CloudLogin {
    /// `storage.library.folder`.
    pub fn folder(&self) -> &str {
        self.folder.as_deref().unwrap_or(CLOUD_FOLDER)
    }
}

/// A folder library's sign-in: the stub the connect flow writes (`provider: folder`,
/// the path as both account id and label) and `storage.library.path`.
pub fn folder_login(path: &Path) -> CloudLogin {
    let account_id = folder_account_id(path);
    CloudLogin {
        backend: "folder",
        account_id: account_id.clone(),
        credential: serde_json::json!({"account_label": account_id}),
        webdav: None,
        path: Some(path.to_path_buf()),
        ..CloudLogin::default()
    }
}

/// The account id of a folder library, `bunko_remote::folder::account_id` for a path
/// with no `~`: lexically normalised (no `.` or `..`, no trailing separator), never
/// resolved. Copied, not shared, as [`store_id`] is.
pub fn folder_account_id(path: &Path) -> String {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for c in path.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(s) => {
                out.push(s);
                depth += 1;
            }
        }
    }
    out.to_string_lossy().into_owned()
}

/// An account the rig creates through the admin API after setup.
#[derive(Debug, Clone)]
pub struct SeedUser {
    pub username: String,
    /// `registered`, `uploader`, `editor`, `inviter`, `admin` or `processor`.
    pub role: String,
}

#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    pub backend: Backend,
    /// `server.serve_readers` (the reader's WebDAV and bridge).
    pub readers: bool,
    /// Created with [`SEED_PASSWORD`].
    pub users: Vec<SeedUser>,
    /// Remote OCR processors may connect (`ocr.sessions`), polled every second.
    pub ocr_remote: bool,
    /// Extra environment of the server process (cloudsim's addresses, the store tune).
    pub env: Vec<(String, String)>,
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Does `text`, what a server said as it gave up, blame a port that is taken? Bunko's
/// (the system's message, as Unix and Windows word it) and vite's.
fn port_taken(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "address already in use",
        "only one usage of each socket address",
    ]
    .iter()
    .any(|t| text.contains(t))
        || text
            .lines()
            .any(|l| l.contains("port ") && l.contains("is already in use"))
}

/// Start `what`, which must be told its port, on one that is free. Nothing holds the
/// port between the pick and the bind, so another program can take it first: then
/// again on another port, a few times.
pub fn on_a_free_port<T>(what: &str, mut start: impl FnMut(u16) -> Result<T>) -> Result<T> {
    const TRIES: usize = 5;
    let mut taken = Vec::new();
    loop {
        let port = free_port()?;
        match start(port) {
            Err(e) if port_taken(&format!("{e:#}")) => {
                taken.push(port);
                if taken.len() == TRIES {
                    return Err(e.context(format!("{what}: the ports {taken:?} were all taken")));
                }
                eprintln!("{what}: port {port} was taken before it was bound; trying another");
            }
            r => return r,
        }
    }
}

/// The caller's `MOKURO_LOG`, with the line [`Server::listens`] waits for let through.
fn with_the_listen_line(filter: &str) -> String {
    format!("{filter},bunko_server::app=info")
}

fn yaml_str(text: &str) -> String {
    serde_json::to_string(text).expect("a string")
}

/// The server's `storage::store_id`, which names a store's credentials entry and data
/// folder. Copied, not shared (xtask links no server crate): a mismatch shows as a
/// library that never connects, which [`Server::wait_storage`] reports.
pub fn store_id(provider: &str, pairing: &str, account_id: &str, folder: &str) -> String {
    let mut h = Sha256::new();
    for (i, part) in [provider, pairing, account_id, folder].iter().enumerate() {
        if i > 0 {
            h.update([0u8]);
        }
        h.update(part.as_bytes());
    }
    hex::encode(h.finalize())[..16].to_string()
}

/// The library folder in every cloud account the rig uses.
pub const CLOUD_FOLDER: &str = "mokuro-reader";

fn config_yaml(dir: &Path, port: u16, o: &ServerOptions) -> String {
    let mut y = format!(
        "server:\n  host: \"127.0.0.1\"\n  port: {port}\n\
         storage:\n  base_path: {base}\n",
        base = yaml_str(&dir.to_string_lossy()),
    );
    if let Backend::Cloud(login) = &o.backend {
        // Short quiet and poll periods: the rig waits on what the feed sees.
        y.push_str(&format!(
            "  library:\n    backend: {}\n    folder: {}\n    quiet_s: 1\n\
             \x20   poll:\n      active_s: 2\n      idle_s: 2\n",
            login.backend,
            login.folder(),
        ));
        if let Some(extra) = &login.library_yaml {
            y.push_str(extra);
            if !extra.ends_with('\n') {
                y.push('\n');
            }
        }
        if let Some((url, user)) = &login.webdav {
            y.push_str(&format!(
                "    webdav:\n      url: {}\n      username: {}\n",
                yaml_str(url),
                yaml_str(user)
            ));
        }
        if let Some(path) = &login.path {
            y.push_str(&format!(
                "    path: {}\n",
                yaml_str(&path.to_string_lossy())
            ));
        }
    }
    y.push_str(&format!(
        "catalog:\n  enabled: true\n  enrich_community: false\n\
         ocr:\n  local_processing: false\n  autobench: false\n  sessions: {}\n{}\
         update:\n  check: false\n  auto: false\n\
         registration:\n  mode: disabled\n",
        o.ocr_remote,
        if o.ocr_remote {
            "  poll_interval: 1\n"
        } else {
            ""
        },
    ));
    y
}

/// Write the credentials file a connected server keeps (plain, unsealed: the rig sets
/// no secrets key).
fn write_credentials(dir: &Path, login: &CloudLogin) -> Result<()> {
    let cloud = dir.join("cloud");
    std::fs::create_dir_all(&cloud)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&cloud, std::fs::Permissions::from_mode(0o700))?;
    }
    // Only Drive has a pairing part; the rig's servers use the release pairing.
    let pairing = match (&login.pairing, login.backend) {
        (Some(p), _) => p.as_str(),
        (None, "gdrive") => "release",
        (None, _) => "",
    };
    let id = store_id(login.backend, pairing, &login.account_id, login.folder());
    let mut cred = login.credential.clone();
    cred["provider"] = login.backend.into();
    cred["account_id"] = login.account_id.clone().into();
    let doc = serde_json::json!({"version": 1, "stores": {id: cred}});
    let path = cloud.join("credentials.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&doc)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

impl Server {
    /// Start a server whose storage base is `dir` (the library is `dir/library`).
    pub fn start(bin: &Path, dir: &Path) -> Result<Server> {
        Server::start_with(
            bin,
            dir,
            ServerOptions {
                readers: true,
                ..ServerOptions::default()
            },
        )
    }

    /// Start a server as `o` describes, setup completed and its users created.
    pub fn start_with(bin: &Path, dir: &Path, o: ServerOptions) -> Result<Server> {
        std::fs::create_dir_all(dir)?;
        let mut server =
            on_a_free_port("the server", |port| Server::first_start(bin, dir, &o, port))?;
        server.complete_setup(o.readers)?;
        for u in &o.users {
            server.create_user(u)?;
        }
        Ok(server)
    }

    /// Configure the server for `port` and start it, its setup still to do.
    fn first_start(bin: &Path, dir: &Path, o: &ServerOptions, port: u16) -> Result<Server> {
        // Each attempt is judged by its own output.
        let _ = std::fs::remove_file(dir.join("serve.log"));
        std::fs::write(dir.join("config.yaml"), config_yaml(dir, port, o))?;
        if let Backend::Cloud(login) = &o.backend {
            write_credentials(dir, login)?;
            // A live Drive login puts its client's secret in the config.
            #[cfg(unix)]
            if login.library_yaml.is_some() {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(
                    dir.join("config.yaml"),
                    std::fs::Permissions::from_mode(0o600),
                )?;
            }
        }
        let mut server = Server {
            bin: bin.to_path_buf(),
            dir: dir.to_path_buf(),
            env: o.env.clone(),
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            auth: String::new(),
            child: None,
        };
        server.spawn()?;
        Ok(server)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// `Basic …` for a [`SeedUser`].
    pub fn basic(user: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{SEED_PASSWORD}"))
        )
    }

    fn create_user(&self, u: &SeedUser) -> Result<()> {
        let body = serde_json::json!({
            "username": u.username, "password": SEED_PASSWORD, "role": u.role,
        });
        let reply = http::request(
            self.addr,
            "POST",
            "/_admin/api/users",
            &[
                ("Authorization", &self.auth),
                ("Content-Type", "application/json"),
            ],
            &serde_json::to_vec(&body)?,
        )?;
        if !(200..300).contains(&reply.status) {
            bail!(
                "creating {} answered {}: {}",
                u.username,
                reply.status,
                String::from_utf8_lossy(&reply.body)
            );
        }
        Ok(())
    }

    /// The admin Storage panel's document (`GET /_admin/api/storage`).
    pub fn storage(&self) -> Result<serde_json::Value> {
        let reply = http::request(
            self.addr,
            "GET",
            "/_admin/api/storage",
            &[("Authorization", &self.auth)],
            &[],
        )?;
        if reply.status != 200 {
            bail!("the storage panel answered {}", reply.status);
        }
        reply.json()
    }

    /// Wait until the cloud library is connected and its lease is in `state` (`held`,
    /// `standby`, …). Returns the panel's document.
    pub fn wait_storage(&mut self, state: &str, timeout: Duration) -> Result<serde_json::Value> {
        let start = Instant::now();
        let mut last = serde_json::Value::Null;
        while start.elapsed() < timeout {
            self.check_alive()?;
            if let Ok(v) = self.storage() {
                if v["connected"] == true && v["lease"]["state"] == state {
                    return Ok(v);
                }
                last = v;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        bail!(
            "the library did not reach lease state {state:?} in {} s; last: connected={} \
             problem={} lease={}\n{}",
            timeout.as_secs(),
            last["connected"],
            last["problem"],
            last["lease"],
            self.log_tail()
        )
    }

    fn spawn(&mut self) -> Result<()> {
        let xdg = self.dir.join("xdg");
        let tmp = self.dir.join("tmp");
        for sub in ["config", "data", "cache"] {
            std::fs::create_dir_all(xdg.join(sub))?;
        }
        std::fs::create_dir_all(&tmp)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("serve.log"))?;
        let said_before = log.metadata()?.len();
        let mut cmd = Command::new(&self.bin);
        if let Ok(filter) = std::env::var("MOKURO_LOG") {
            cmd.env("MOKURO_LOG", with_the_listen_line(&filter));
        }
        let child = cmd
            .arg("-c")
            .arg(self.dir.join("config.yaml"))
            .arg("serve")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env("XDG_CONFIG_HOME", xdg.join("config"))
            .env("XDG_DATA_HOME", xdg.join("data"))
            .env("XDG_CACHE_HOME", xdg.join("cache"))
            .env("TMPDIR", &tmp)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", self.bin.display()))?;
        self.child = Some(child);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60) {
            // An answer alone could be another program's, which took the port first.
            if self.listens(said_before) && http::get(self.addr, "/setup/").is_ok() {
                return Ok(());
            }
            self.check_alive()?;
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("the server did not answer in 60 s\n{}", self.log_tail())
    }

    /// What the server wrote to its log after the first `from` bytes.
    fn log_since(&self, from: u64) -> String {
        let log = std::fs::read(self.dir.join("serve.log")).unwrap_or_default();
        let from = log.len().min(from as usize);
        String::from_utf8_lossy(&log[from..]).into_owned()
    }

    /// The server started at `from` in the log says that it holds its port.
    fn listens(&self, from: u64) -> bool {
        self.log_since(from)
            .contains(&format!("server on http://{}", self.addr))
    }

    pub fn check_alive(&mut self) -> Result<()> {
        if let Some(child) = &mut self.child
            && let Some(status) = child.try_wait()?
        {
            bail!("the server exited ({status})\n{}", self.log_tail());
        }
        Ok(())
    }

    fn complete_setup(&mut self, readers: bool) -> Result<()> {
        use rand::Rng as _;
        let mut bytes = [0u8; 18];
        rand::rng().fill_bytes(&mut bytes);
        let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let secret = self.dir.join("admin-password.txt");
        std::fs::write(&secret, &password)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))?;
        }
        let body = serde_json::json!({
            "admin": {"username": "admin", "password": password},
            "registration": {"mode": "disabled"},
            "library": {"serve_readers": readers, "link_progress": false},
            "ocr": {"on": false},
        });
        let reply = http::request(
            self.addr,
            "POST",
            "/setup/api/complete",
            &[("Content-Type", "application/json")],
            &serde_json::to_vec(&body)?,
        )?;
        if !(200..300).contains(&reply.status) {
            bail!(
                "setup answered {}: {}",
                reply.status,
                String::from_utf8_lossy(&reply.body)
            );
        }
        self.auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("admin:{password}"))
        );
        let config = http::get(self.addr, "/catalog/api/config")?;
        if readers && config.status != 200 {
            bail!("the catalog is off after setup ({})", config.status);
        }
        Ok(())
    }

    /// Wait until the startup pass has materialized every series (each listing row has
    /// its totals), so warm timings read the database and not the index fallback.
    pub fn wait_ready(&mut self, expected_series: usize) -> Result<Duration> {
        let start = Instant::now();
        let mut last = String::new();
        while start.elapsed() < READY_TIMEOUT {
            self.check_alive()?;
            if let Ok(reply) = http::get(self.addr, "/catalog/api/library")
                && reply.status == 200
                && let Ok(doc) = reply.json()
            {
                let rows = doc["series"].as_array().cloned().unwrap_or_default();
                let done = rows
                    .iter()
                    .filter(|row| row.get("total_pages").is_some())
                    .count();
                if rows.len() == expected_series && done == expected_series {
                    return Ok(start.elapsed());
                }
                last = format!("{done}/{} of {expected_series} series compiled", rows.len());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        bail!(
            "the library was not ready after {} s ({last})\n{}",
            READY_TIMEOUT.as_secs(),
            self.log_tail()
        )
    }

    /// Stop and start again on the same config and data (setup already done). Returns
    /// once the server answers.
    pub fn restart(&mut self) -> Result<()> {
        self.stop();
        self.spawn()
    }

    /// Start a stopped server again (after [`Server::stop`]), on the same config and
    /// data and its environment as it stands now. Returns once the server answers.
    pub fn start_again(&mut self) -> Result<()> {
        if self.child.is_some() {
            bail!("the server is running");
        }
        self.spawn()
    }

    /// Started and not stopped since (it may have exited: [`Server::check_alive`]).
    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    /// One variable of the server process's extra environment.
    pub fn env_var(&self, key: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Set a variable of the extra environment, for the next start.
    pub fn set_env(&mut self, key: &str, value: &str) {
        match self.env.iter_mut().find(|(k, _)| k == key) {
            Some(e) => e.1 = value.to_string(),
            None => self.env.push((key.to_string(), value.to_string())),
        }
    }

    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Ended already: its pid may be another process's by now.
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(20) {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.dir.join("serve.log")).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Someone else takes the first `n` ports picked, then a start tries to bind them.
    fn with_thief(n: usize) -> (Result<u16>, Vec<u16>) {
        let (mut thieves, mut tried) = (Vec::new(), Vec::new());
        let r = on_a_free_port("a server", |port| {
            tried.push(port);
            if tried.len() <= n {
                thieves.push(TcpListener::bind(("127.0.0.1", port))?);
            }
            let bound = TcpListener::bind(("127.0.0.1", port)).context("the server exited")?;
            Ok(bound.local_addr()?.port())
        });
        (r, tried)
    }

    #[test]
    fn a_port_taken_before_the_bind_is_left_for_another() {
        let (r, tried) = with_thief(2);
        // More than three only if yet another program took the third.
        assert!(tried.len() >= 3, "{tried:?}");
        let (last, taken) = tried.split_last().unwrap();
        assert_eq!(r.unwrap(), *last);
        assert!(!taken.contains(last), "{tried:?}");
    }

    #[test]
    fn the_search_for_a_port_ends_and_names_the_taken_ones() {
        let (r, tried) = with_thief(usize::MAX);
        assert_eq!(tried.len(), 5);
        let e = format!("{:#}", r.unwrap_err());
        assert!(e.contains(&format!("{tried:?}")), "{e}");
    }

    #[test]
    fn a_quiet_log_still_lets_the_listen_line_through() {
        assert_eq!(with_the_listen_line("warn"), "warn,bunko_server::app=info");
    }

    #[test]
    fn only_a_taken_port_is_tried_again() {
        let mut starts = 0;
        let r: Result<()> = on_a_free_port("a server", |_| {
            starts += 1;
            bail!("the server exited (exit status: 1)\nError: no such library")
        });
        assert!(r.unwrap_err().to_string().contains("no such library"));
        assert_eq!(starts, 1);
        assert!(port_taken("Error: Port 4173 is already in use"));
        assert!(!port_taken("Error: the library is already in use"));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_account_is_its_path_lexically_normalised() {
        assert_eq!(folder_account_id(Path::new("/srv/manga")), "/srv/manga");
        assert_eq!(folder_account_id(Path::new("/srv/manga/")), "/srv/manga");
        assert_eq!(
            folder_account_id(Path::new("/srv/./x/../manga//")),
            "/srv/manga"
        );
        assert_eq!(folder_account_id(Path::new("/../srv")), "/srv");
        assert_eq!(folder_account_id(Path::new("/")), "/");
    }

    #[test]
    fn a_folder_library_is_configured_by_its_path_and_keeps_a_stub() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("shelf").join("Library");
        let login = folder_login(&folder);
        let o = ServerOptions {
            backend: Backend::Cloud(login.clone()),
            ..ServerOptions::default()
        };
        let y = config_yaml(dir.path(), 1, &o);
        let want = format!("  library:\n    backend: folder\n    folder: {CLOUD_FOLDER}\n");
        assert!(y.contains(&want), "{y}");
        let path_line = format!("    path: {}\n", yaml_str(&folder.to_string_lossy()));
        assert!(y.contains(&path_line), "{y}");
        assert!(!y.contains("webdav:"), "{y}");

        write_credentials(dir.path(), &login).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("cloud/credentials.json")).unwrap(),
        )
        .unwrap();
        let account = folder_account_id(&folder);
        let id = store_id("folder", "", &account, CLOUD_FOLDER);
        assert_eq!(
            doc["stores"][&id],
            serde_json::json!({"provider": "folder", "account_id": account,
                               "account_label": account})
        );
    }
}
