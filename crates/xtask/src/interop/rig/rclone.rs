//! `rclone serve webdav`, the rig's plain WebDAV cloud: a pinned release, downloaded
//! once into `target/interop/tools` and checked against its sha256 before use.

use crate::children::Tied;
use crate::torch_pack;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const RCLONE_VERSION: &str = "v1.75.2";

/// One release archive: its sha256 (rclone's SHA256SUMS) and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pin {
    pub os_arch: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

const PINS: &[Pin] = &[
    Pin {
        os_arch: "linux-amd64",
        sha256: "349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702",
        size: 31_615_572,
    },
    Pin {
        os_arch: "linux-arm64",
        sha256: "7e1e8d69654941b7b7df84ee74c5f7fb09cce7d5496947fb7bf16b55ff427d10",
        size: 28_773_641,
    },
    Pin {
        os_arch: "osx-amd64",
        sha256: "574e1f31cf1c464e5fb0325cb66fcbdeaf1efa1802bd9b17f13c256fd74b6561",
        size: 35_069_545,
    },
    Pin {
        os_arch: "osx-arm64",
        sha256: "610ab7d48615135dfc60b763858b11a426a0d3d1160c1bb76fb0ae6011b02edd",
        size: 32_648_708,
    },
    Pin {
        os_arch: "windows-amd64",
        sha256: "8a9db2bad1dc79a65b3348fd857069598e2aab7cf4d118b77b1df23055aff818",
        size: 31_634_900,
    },
    Pin {
        os_arch: "windows-arm64",
        sha256: "7eb9844c9e5b723b9ef28821891caa17f6d9d1a375c49365cbe04114cec8dcd9",
        size: 28_556_640,
    },
];

/// The pin for `os` and `arch` (`std::env::consts` names).
pub fn pin_for(os: &str, arch: &str) -> Option<Pin> {
    let os = match os {
        "linux" => "linux",
        "macos" => "osx",
        "windows" => "windows",
        _ => return None,
    };
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let want = format!("{os}-{arch}");
    PINS.iter().copied().find(|p| p.os_arch == want)
}

fn url(pin: &Pin) -> String {
    format!(
        "https://downloads.rclone.org/{RCLONE_VERSION}/rclone-{RCLONE_VERSION}-{}.zip",
        pin.os_arch
    )
}

/// Download `url` into `cache` unless a copy matching `pin` is there; a download that
/// does not match the pin is deleted and refused.
pub fn fetch_archive(url: &str, pin: &Pin, cache: &Path) -> Result<PathBuf> {
    torch_pack::fetch_url(url, pin.sha256, pin.size, cache)
}

/// `rclone version`'s first line names the pinned release, exactly.
pub fn check_version(output: &str) -> Result<()> {
    let first = output.lines().next().unwrap_or_default().trim();
    if first != format!("rclone {RCLONE_VERSION}") {
        bail!("rclone says {first:?}; the rig pins {RCLONE_VERSION}");
    }
    Ok(())
}

/// `--rclone-bin` when given (an installed rclone, checked to be the pinned release:
/// no download), else the pinned download under `tools`.
pub fn binary(given: Option<&Path>, tools: &Path) -> Result<PathBuf> {
    let Some(bin) = given else {
        return install(tools);
    };
    let out = Command::new(bin)
        .arg("version")
        .output()
        .with_context(|| format!("running {} version", bin.display()))?;
    check_version(&String::from_utf8_lossy(&out.stdout))
        .with_context(|| format!("--rclone-bin {}", bin.display()))?;
    Ok(bin.to_path_buf())
}

/// `rclone-v<number>.<number>.<number>-<a pinned platform>`: the name of a release's
/// folder here, and of its archive without the `.zip`.
fn is_release(name: &str) -> bool {
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix("rclone-v")
        .and_then(|r| r.split_once('-'))
        .is_some_and(|(version, platform)| {
            version.split('.').count() == 3
                && version.split('.').all(number)
                && PINS.iter().any(|p| p.os_arch == platform)
        })
}

/// The rclone binary for this machine, under `tools` (`target/interop/tools`).
pub fn install(tools: &Path) -> Result<PathBuf> {
    let pin = pin_for(std::env::consts::OS, std::env::consts::ARCH).with_context(|| {
        format!(
            "no pinned rclone for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let exe = format!("rclone{}", std::env::consts::EXE_SUFFIX);
    let release = format!("rclone-{RCLONE_VERSION}-{}", pin.os_arch);
    let dir = tools.join(&release);
    let bin = dir.join(&exe);
    // The archive in the cache is re-checked against the pin on every run; the
    // binary is extracted from it only once.
    let zip_path = fetch_archive(&url(&pin), &pin, &tools.join("downloads"))?;
    // A release the pin has left is deleted once no run used it for a while.
    super::reader::mark_used(tools, &release)?;
    super::reader::prune(tools, &release, is_release, |_| true);
    let zip = |n: &str| n.strip_suffix(".zip").is_some_and(is_release);
    let downloads = tools.join("downloads");
    super::reader::prune(&downloads, &format!("{release}.zip"), zip, |_| true);
    if bin.is_file() {
        return Ok(bin);
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&zip_path)?)?;
    // A name the zip crate cannot decode is an error, as for every archive xtask reads.
    let mut index = None;
    for (i, name) in zip.file_names().enumerate() {
        if name?.rsplit('/').next() == Some(exe.as_str()) {
            index = Some(i);
            break;
        }
    }
    let index = index.with_context(|| format!("{} holds no {exe}", zip_path.display()))?;
    let mut bytes = Vec::new();
    zip.by_index(index)?.read_to_end(&mut bytes)?;
    std::fs::create_dir_all(&dir)?;
    let part = dir.join(format!("{exe}.part"));
    std::fs::write(&part, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&part, &bin)?;
    Ok(bin)
}

/// `rclone serve webdav` over a local folder.
pub struct Rclone {
    child: Child,
    pub addr: SocketAddr,
    pub user: String,
    pub password: String,
    /// The folder it serves (the cloud account's root).
    pub root: PathBuf,
    pub log: PathBuf,
}

impl Rclone {
    /// Serve `root` on a free port. `origin`: the reader's origin, allowed by CORS.
    pub fn start(bin: &Path, root: &Path, dir: &Path, origin: Option<&str>) -> Result<Rclone> {
        use rand::Rng as _;
        std::fs::create_dir_all(root)?;
        std::fs::create_dir_all(dir)?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let mut bytes = [0u8; 18];
        rand::rng().fill_bytes(&mut bytes);
        let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let log = dir.join("rclone.log");
        // An empty config of its own: never the user's remotes.
        let conf = dir.join("rclone.conf");
        std::fs::write(&conf, "")?;
        let mut cmd = Command::new(bin);
        cmd.arg("serve")
            .arg("webdav")
            .arg(root)
            .args(["--addr", &format!("127.0.0.1:{port}")])
            .args(["--user", "rig", "--pass", &password])
            .arg("--config")
            .arg(&conf);
        if let Some(o) = origin {
            cmd.args(["--allow-origin", o]);
        }
        let file = std::fs::File::create(&log)?;
        let child = cmd
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file)
            .tied()
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let mut r = Rclone {
            child,
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            user: "rig".into(),
            password,
            root: root.to_path_buf(),
            log,
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if std::net::TcpStream::connect(r.addr).is_ok() {
                return Ok(r);
            }
            if let Some(status) = r.child.try_wait()? {
                bail!(
                    "rclone exited ({status})\n{}",
                    std::fs::read_to_string(&r.log).unwrap_or_default()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("rclone did not listen in 30 s")
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The CORS preflight a browser sends before the reader's first PROPFIND, from
    /// `origin` (the one `start` allowed): it must pass without credentials, since a
    /// preflight never carries them.
    pub fn preflight(&self, origin: &str) -> Result<()> {
        let r = crate::interop::http::request(
            self.addr,
            "OPTIONS",
            "/",
            &[
                ("Origin", origin),
                ("Access-Control-Request-Method", "PROPFIND"),
                ("Access-Control-Request-Headers", "authorization,depth"),
            ],
            &[],
        )?;
        check_preflight(r.status, &r.headers, origin)
            .with_context(|| format!("rclone's CORS preflight from {origin}"))
    }

    /// Write `(path, bytes)` straight into the served folder (rclone serves the disk).
    pub fn seed(&self, files: &[(String, Vec<u8>)]) -> Result<()> {
        for (path, data) in files {
            let dest = self.root.join(path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(dest, data)?;
        }
        Ok(())
    }
}

impl Drop for Rclone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether a preflight answer lets `origin` send a PROPFIND carrying `Authorization`.
/// `*` stands for any header except `Authorization`, which must be named.
pub fn check_preflight(status: u16, headers: &[(String, String)], origin: &str) -> Result<()> {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let list = |name: &str| -> Vec<String> {
        get(name)
            .unwrap_or_default()
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .collect()
    };
    if !(200..300).contains(&status) {
        bail!("the preflight answered {status}");
    }
    match get("Access-Control-Allow-Origin") {
        Some(o) if o == origin || o == "*" => {}
        o => bail!("Access-Control-Allow-Origin is {o:?}, want {origin}"),
    }
    let methods = list("Access-Control-Allow-Methods");
    if !methods.iter().any(|m| m == "propfind" || m == "*") {
        bail!("Access-Control-Allow-Methods {methods:?} leaves out PROPFIND");
    }
    let allowed = list("Access-Control-Allow-Headers");
    if !allowed.iter().any(|h| h == "authorization") {
        bail!("Access-Control-Allow-Headers {allowed:?} leaves out Authorization");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_releases_whole_name_is_one() {
        assert!(is_release(&format!("rclone-{RCLONE_VERSION}-linux-amd64")));
        assert!(is_release("rclone-v1.9.0-osx-arm64"));
        for other in [
            "rclone-v1.75.2",
            "rclone-v1.75-linux-amd64",
            "rclone-v1.75.2-linux-amd64-mine",
            "rclone-v1.75.x-linux-amd64",
            "rclone-vault",
            "my-rclone-v1.75.2-linux-amd64",
        ] {
            assert!(!is_release(other), "{other}");
        }
    }

    #[test]
    fn a_given_rclone_must_be_the_pinned_release() {
        check_version("rclone v1.75.2\n- os/version: x\n").unwrap();
        for bad in [
            "rclone v1.75.1\n",
            "rclone v1.75.20\n",
            "",
            "v1.75.2\n",
            "rclone v1.75.2-beta\n",
        ] {
            let err = check_version(bad).unwrap_err().to_string();
            assert!(err.contains("v1.75.2"), "{bad:?}: {err}");
        }
    }

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The reader's WebDAV client sends `Authorization` itself, so a preflight must
    /// name it: `Access-Control-Allow-Headers: *` does not cover it.
    #[test]
    fn a_preflight_must_allow_the_origin_propfind_and_authorization() {
        const O: &str = "http://127.0.0.1:4173";
        let good = h(&[
            ("Access-Control-Allow-Origin", O),
            (
                "access-control-allow-methods",
                "GET, PUT, PROPFIND, OPTIONS",
            ),
            (
                "Access-Control-Allow-Headers",
                "Depth, authorization, Content-Type",
            ),
        ]);
        check_preflight(200, &good, O).unwrap();
        check_preflight(204, &good, O).unwrap();
        for (status, headers, why) in [
            (401, good.clone(), "401"),
            (200, h(&[]), "Access-Control-Allow-Origin"),
            (
                200,
                h(&[
                    ("Access-Control-Allow-Origin", "http://elsewhere"),
                    ("Access-Control-Allow-Methods", "PROPFIND"),
                    ("Access-Control-Allow-Headers", "Authorization"),
                ]),
                "Access-Control-Allow-Origin",
            ),
            (
                200,
                h(&[
                    ("Access-Control-Allow-Origin", O),
                    ("Access-Control-Allow-Methods", "GET, PUT"),
                    ("Access-Control-Allow-Headers", "Authorization"),
                ]),
                "PROPFIND",
            ),
            (
                200,
                h(&[
                    ("Access-Control-Allow-Origin", O),
                    ("Access-Control-Allow-Methods", "PROPFIND"),
                    ("Access-Control-Allow-Headers", "*"),
                ]),
                "Authorization",
            ),
        ] {
            let err = check_preflight(status, &headers, O)
                .unwrap_err()
                .to_string();
            assert!(err.contains(why), "{why}: {err}");
        }
    }

    #[test]
    fn every_ci_platform_has_a_pin() {
        for (os, arch) in [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("windows", "x86_64"),
        ] {
            let pin = pin_for(os, arch).unwrap_or_else(|| panic!("{os}-{arch}"));
            assert_eq!(pin.sha256.len(), 64);
            assert!(pin.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert_eq!(pin_for("freebsd", "x86_64"), None);
        assert_eq!(
            url(&pin_for("linux", "x86_64").unwrap()),
            "https://downloads.rclone.org/v1.75.2/rclone-v1.75.2-linux-amd64.zip"
        );
    }

    // A file:// URL for curl; unix paths only.
    #[cfg(unix)]
    #[test]
    fn a_download_that_does_not_match_its_pin_is_refused_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("rclone-v1.75.2-linux-amd64.zip");
        std::fs::write(&bad, b"not the release archive").unwrap();
        let cache = dir.path().join("cache");
        // Right size, wrong bytes: the sha256 check is what refuses it.
        let pin = Pin {
            os_arch: "linux-amd64",
            sha256: "349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702",
            size: 23,
        };
        let url = format!("file://{}", bad.display());
        let err = fetch_archive(&url, &pin, &cache).unwrap_err().to_string();
        assert!(err.contains("pinned"), "{err}");
        assert!(
            std::fs::read_dir(&cache).unwrap().next().is_none(),
            "nothing is left in the cache"
        );
        // A cached copy that does not match is not used either: it is fetched again
        // (and refused again).
        std::fs::write(cache.join("rclone-v1.75.2-linux-amd64.zip"), b"tampered").unwrap();
        assert!(fetch_archive(&url, &pin, &cache).is_err());
        assert!(!cache.join("rclone-v1.75.2-linux-amd64.zip").exists());
    }
}
