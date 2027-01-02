//! `xtask web-pack`: the browser OCR package, `bunko-web-<version>.tar.gz`
//! (crates/bunko-web/README.md, docs/rust-port/PACKAGING.md).
//!
//! It is the build input of Mokuro Reader's in-browser OCR, not a download for people:
//! the reader vendors these files from a bunko release. Layout 1, one top directory:
//!
//! ```text
//! bunko-web/SOURCE.json              what was built, from which commit, how; sha256 of the rest
//! bunko-web/bunko_web.js             wasm-bindgen's glue (--target web)
//! bunko-web/bunko_web.d.ts
//! bunko-web/bunko_web_bg.wasm
//! bunko-web/bunko_web_bg.wasm.d.ts
//! bunko-web/ctc-steps.onnx           the graph the browser chains after the recognizer
//! ```
//!
//! The wasm is built with std rebuilt and without reference types or multi-value
//! ([`RUSTFLAGS`]): WebKit on iOS crashes in externref table writes otherwise. Every
//! folder the build reads or writes is remapped to a fixed name ([`Paths`]), so the
//! wasm's source paths (panic locations) do not depend on where it is built. The
//! wasm-bindgen CLI is the version Cargo.lock pins for the `wasm-bindgen` crate,
//! installed (`cargo install --locked`) into the target folder when it is not there.
//! The archive is reproducible: sorted entries, the commit time as every mtime, uid and
//! gid 0, no gzip timestamp.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{archive, names, util};

/// The package's layout number (`SOURCE.json` `layout`): bump it when the file set or
/// the meaning of a `SOURCE.json` key changes.
pub const LAYOUT: u32 = 1;
/// The package's top directory.
pub const TOP: &str = "bunko-web";
pub const SOURCE_JSON: &str = "SOURCE.json";
/// What wasm-bindgen writes for `--target web`.
const BINDGEN_FILES: [&str; 4] = [
    "bunko_web.js",
    "bunko_web.d.ts",
    "bunko_web_bg.wasm",
    "bunko_web_bg.wasm.d.ts",
];
const ONNX: &str = "ctc-steps.onnx";
/// The files `SOURCE.json` hashes (everything else in the package).
pub const FILES: [&str; 5] = [
    BINDGEN_FILES[0],
    BINDGEN_FILES[1],
    BINDGEN_FILES[2],
    BINDGEN_FILES[3],
    ONNX,
];

const TARGET: &str = "wasm32-unknown-unknown";
const PROFILE: &str = "web";
const PACKAGE: &str = "bunko-web";
/// No reference types, no multi-value: see the module docs.
pub const RUSTFLAGS: &str = "-Ctarget-feature=-reference-types,-multivalue";
/// The cargo arguments (after `cargo`): std rebuilt with the flags above (`-Zbuild-std`
/// needs `RUSTC_BOOTSTRAP=1` on a stable toolchain, and the `rust-src` component).
const CARGO_ARGS: [&str; 9] = [
    "build",
    "-Zbuild-std=std,panic_abort",
    "--locked",
    "-p",
    PACKAGE,
    "--profile",
    PROFILE,
    "--target",
    TARGET,
];
const TARGET_NOTE: &str = "Build std and the crate without reference types to avoid WebKit crashes in externref table writes on iOS. \
The --remap-path-prefix flags make the bytes independent of where it is built (the wasm keeps source paths for panic locations): \
$WORKSPACE is the checkout, $CARGO_HOME cargo's home, $SYSROOT `rustc --print sysroot` (std is compiled from its rust-src), \
$TARGET_DIR and $BUILD_DIR cargo's target and build directories (`cargo metadata`: target_directory, build_directory; \
the same folder unless build-dir is set). Later flags win where prefixes nest.";

/// Where the build's sources and outputs are, each mapped to a fixed name in the wasm
/// (`--remap-path-prefix`), in the order the flags are given: rustc takes the last
/// matching one, so a folder inside another (the target folder inside the checkout)
/// comes after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub workspace: PathBuf,
    pub cargo_home: PathBuf,
    pub sysroot: PathBuf,
    pub target_dir: PathBuf,
    pub build_dir: PathBuf,
}

impl Paths {
    /// `(placeholder in SOURCE.json's build, the path, its fixed name)`.
    fn remaps(&self) -> [(&'static str, &Path, &'static str); 5] {
        [
            ("$WORKSPACE", &self.workspace, "/bunko"),
            ("$CARGO_HOME", &self.cargo_home, "/cargo"),
            ("$SYSROOT", &self.sysroot, "/rust"),
            ("$TARGET_DIR", &self.target_dir, "/target"),
            ("$BUILD_DIR", &self.build_dir, "/build"),
        ]
    }

    /// RUSTFLAGS for this machine.
    pub fn rustflags(&self) -> Result<String> {
        let mut flags = vec![RUSTFLAGS.to_string()];
        for (_, path, to) in self.remaps() {
            let path = path.to_string_lossy();
            // RUSTFLAGS is split on whitespace
            ensure!(
                !path.chars().any(char::is_whitespace),
                "{path}: a path with whitespace cannot go into RUSTFLAGS; build from another folder"
            );
            flags.push(format!("--remap-path-prefix={path}={to}"));
        }
        Ok(flags.join(" "))
    }

    fn find(root: &Path) -> Result<Paths> {
        let meta = util::metadata(root, &["--no-deps".into()])?;
        let dir = |key: &str| meta[key].as_str().map(PathBuf::from);
        let target_dir = dir("target_directory").context("cargo metadata: no target_directory")?;
        // cargo before build-dir: the target folder
        let build_dir = dir("build_directory").unwrap_or_else(|| target_dir.clone());
        let workspace = dir("workspace_root").context("cargo metadata: no workspace_root")?;
        let cargo_home = match std::env::var_os("CARGO_HOME") {
            Some(h) => PathBuf::from(h),
            None => std::env::home_dir()
                .context("no home directory for ~/.cargo")?
                .join(".cargo"),
        };
        let out = Command::new(rustc_path())
            .args(["--print", "sysroot"])
            .output()
            .context("rustc --print sysroot")?;
        ensure!(out.status.success(), "rustc --print sysroot failed");
        let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        Ok(Paths {
            workspace,
            cargo_home,
            sysroot,
            target_dir,
            build_dir,
        })
    }
}

#[derive(Debug, clap::Args)]
pub struct WebPackArgs {
    #[arg(long, default_value = "dist")]
    pub out: PathBuf,
    /// The wasm-bindgen CLI to use (default: the pinned version in
    /// `target/wasm-bindgen-cli-<version>/`, installed there when missing). Its version
    /// must be the one Cargo.lock pins.
    #[arg(long)]
    pub wasm_bindgen: Option<PathBuf>,
    /// Build from a working tree with uncommitted changes (SOURCE.json still names HEAD).
    #[arg(long)]
    pub allow_dirty: bool,
    /// Build nothing: check this package (its entries and SOURCE.json's digests) and
    /// print its SOURCE.json.
    #[arg(long, value_name = "ARCHIVE")]
    pub check: Option<PathBuf>,
}

/// `SOURCE.json`, its keys in this order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub about: String,
    pub layout: u32,
    pub bunko_version: String,
    pub bunko_commit: String,
    pub rustc: String,
    pub wasm_bindgen: String,
    pub build: String,
    pub target_note: String,
    /// file name → sha256 (hex) of the five other files.
    pub sha256: BTreeMap<String, String>,
}

/// What a build is made of, besides its files.
#[derive(Debug, Clone)]
pub struct Meta {
    pub version: String,
    pub commit: String,
    pub rustc: String,
    pub wasm_bindgen: String,
}

/// The cargo command as `SOURCE.json` records it: as it runs, with the folders of the
/// path remapping as `$NAME`s (see [`TARGET_NOTE`]).
pub fn build_command() -> String {
    let remaps: Vec<String> = [
        ("$WORKSPACE", "/bunko"),
        ("$CARGO_HOME", "/cargo"),
        ("$SYSROOT", "/rust"),
        ("$TARGET_DIR", "/target"),
        ("$BUILD_DIR", "/build"),
    ]
    .iter()
    .map(|(var, to)| format!(" --remap-path-prefix={var}={to}"))
    .collect();
    format!(
        "RUSTC_BOOTSTRAP=1 RUSTFLAGS=\"{RUSTFLAGS}{}\" cargo {}",
        remaps.concat(),
        CARGO_ARGS.join(" ")
    )
}

pub fn run(args: &WebPackArgs) -> Result<PathBuf> {
    if let Some(path) = &args.check {
        let source = check_archive(path)?;
        println!("{}", serde_json::to_string_pretty(&source)?);
        return Ok(path.clone());
    }
    let root = util::workspace_root();
    let version = util::workspace_version(&root)?;
    let commit = git(&root, &["rev-parse", "HEAD"])?;
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "git rev-parse HEAD gave {commit:?}"
    );
    let dirty = git(&root, &["status", "--porcelain", "--untracked-files=no"])?;
    if !dirty.is_empty() {
        if !args.allow_dirty {
            bail!(
                "the working tree has uncommitted changes, so SOURCE.json could not name \
                 the commit it was built from (--allow-dirty builds anyway):\n{dirty}"
            );
        }
        eprintln!("warning: uncommitted changes; SOURCE.json names HEAD {commit} anyway");
    }
    // Every mtime in the archive: the commit's time, so a commit gives one archive.
    let epoch: u64 = git(&root, &["log", "-1", "--format=%ct"])?
        .parse()
        .context("commit time")?;
    let wb_version = locked_version(
        &std::fs::read_to_string(root.join("Cargo.lock"))?,
        "wasm-bindgen",
    )?;
    let bindgen = wasm_bindgen_cli(&root, &wb_version, args.wasm_bindgen.as_deref())?;
    let rustc = rustc_release()?;
    let paths = Paths::find(&root)?;

    let mut cmd = util::cargo();
    cmd.current_dir(&root)
        .args(CARGO_ARGS)
        .env("RUSTC_BOOTSTRAP", "1")
        .env("RUSTFLAGS", paths.rustflags()?)
        // It would win over RUSTFLAGS.
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    eprintln!("+ {}", build_command());
    for (var, path, _) in paths.remaps() {
        eprintln!("    {var}={}", path.display());
    }
    util::run(&mut cmd)?;
    let wasm = paths
        .target_dir
        .join(TARGET)
        .join(PROFILE)
        .join("bunko_web.wasm");

    let stage = util::target_dir(&root).join("web-pack").join(TOP);
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    std::fs::create_dir_all(&stage)?;
    util::run(
        Command::new(&bindgen)
            .args(["--target", "web", "--out-dir"])
            .arg(&stage)
            .arg(&wasm),
    )?;
    let wasm_bytes = std::fs::read(stage.join("bunko_web_bg.wasm"))?;
    ios_safe(&wasm_bytes).context("bunko_web_bg.wasm is not the iOS-safe build")?;
    // the remapping took: none of this machine's folders is left in it
    for (var, path, _) in paths.remaps() {
        let path = path.to_string_lossy();
        ensure!(
            !wasm_bytes.windows(path.len()).any(|w| w == path.as_bytes()),
            "bunko_web_bg.wasm still names {var} ({path})"
        );
    }
    std::fs::copy(
        root.join("crates/bunko-web/assets").join(ONNX),
        stage.join(ONNX),
    )
    .context("copying ctc-steps.onnx")?;

    let meta = Meta {
        version,
        commit,
        rustc,
        wasm_bindgen: wb_version,
    };
    let archive = package(&stage, &meta, &args.out, epoch)?;
    let (sha256, size) = util::sha256_file(&archive)?;
    println!("{}  {sha256}  {size} bytes", archive.display());
    Ok(archive)
}

/// Writes `SOURCE.json` into `stage` (which must hold exactly [`FILES`]) and the archive
/// `<out_dir>/bunko-web-<version>.tar.gz`, then reads the archive back.
pub fn package(stage: &Path, meta: &Meta, out_dir: &Path, epoch: u64) -> Result<PathBuf> {
    let mut found: Vec<String> = archive::list_files(stage)?
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    found.retain(|f| f != SOURCE_JSON);
    let mut want: Vec<String> = FILES.iter().map(|f| f.to_string()).collect();
    want.sort();
    ensure!(
        found == want,
        "{}: expected exactly {want:?}, found {found:?}",
        stage.display()
    );
    let mut sha256 = BTreeMap::new();
    for f in FILES {
        sha256.insert(f.to_string(), util::sha256_file(&stage.join(f))?.0);
    }
    let source = Source {
        about: format!(
            "mokuro-bunko's browser OCR (crates/bunko-web): its PP-OCR page reader and \
             line layout compiled to wasm32, with the models run by onnxruntime-web. Built by \
             `cargo xtask web-pack` and published as {} with every bunko release; Mokuro \
             Reader vendors these files from there. Never edit by hand.",
            names::web_package_name(&meta.version)
        ),
        layout: LAYOUT,
        bunko_version: meta.version.clone(),
        bunko_commit: meta.commit.clone(),
        rustc: meta.rustc.clone(),
        wasm_bindgen: meta.wasm_bindgen.clone(),
        build: build_command(),
        target_note: TARGET_NOTE.to_string(),
        sha256,
    };
    let mut json = serde_json::to_vec_pretty(&source)?;
    json.push(b'\n');
    std::fs::write(stage.join(SOURCE_JSON), json)?;

    std::fs::create_dir_all(out_dir)?;
    let out = out_dir.join(names::web_package_name(&meta.version));
    archive::write_tar_gz(stage, TOP, &out, epoch)?;
    let back = check_archive(&out)?;
    ensure!(
        back == source,
        "{}: SOURCE.json reads back changed",
        out.display()
    );
    Ok(out)
}

/// Reads a package: its entries must be `bunko-web/` and the six files, each file must
/// have the digest `SOURCE.json` gives it, and the wasm must be [`ios_safe`]. Returns
/// `SOURCE.json`.
pub fn check_archive(path: &Path) -> Result<Source> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?,
    ));
    let mut names = Vec::new();
    let mut digests = BTreeMap::new();
    let mut source = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        names.push(name.clone());
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let mut body = Vec::new();
        entry.read_to_end(&mut body)?;
        let file = name
            .strip_prefix(&format!("{TOP}/"))
            .unwrap_or(&name)
            .to_string();
        if file == SOURCE_JSON {
            source = Some(serde_json::from_slice::<Source>(&body).context("SOURCE.json")?);
        } else {
            if file == "bunko_web_bg.wasm" {
                ios_safe(&body).context("bunko_web_bg.wasm is not the iOS-safe build")?;
            }
            digests.insert(file, hex::encode(Sha256::digest(&body)));
        }
    }
    let mut want = vec![format!("{TOP}/"), format!("{TOP}/{SOURCE_JSON}")];
    let mut files: Vec<String> = FILES.iter().map(|f| format!("{TOP}/{f}")).collect();
    files.sort();
    want.extend(files);
    ensure!(
        names == want,
        "{}: entries {names:?}, expected {want:?}",
        path.display()
    );
    let source = source.context("no SOURCE.json")?;
    ensure!(
        source.layout == LAYOUT,
        "layout {} is not {LAYOUT}",
        source.layout
    );
    ensure!(
        source.sha256 == digests,
        "{}: SOURCE.json sha256 {:?} != the files' {digests:?}",
        path.display(),
        source.sha256
    );
    Ok(source)
}

/// The wasm features WebKit on iOS must not be given (see the module docs).
const UNSAFE_FEATURES: [&str; 2] = ["reference-types", "multivalue"];

/// Fails when a wasm module uses what [`RUSTFLAGS`] turns off: its `target_features`
/// section (which rustc writes and wasm-bindgen keeps) names one of
/// [`UNSAFE_FEATURES`], or it has an externref table (wasm-bindgen's for JS values when
/// reference types are on).
pub fn ios_safe(wasm: &[u8]) -> Result<()> {
    fn leb(b: &[u8], i: &mut usize) -> Result<u64> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let x = *b.get(*i).context("truncated wasm")?;
            *i += 1;
            v |= u64::from(x & 0x7f) << shift;
            if x & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            ensure!(shift < 64, "bad LEB128 in wasm");
        }
    }
    ensure!(
        wasm.len() >= 8 && wasm[..4] == *b"\0asm",
        "not a wasm module"
    );
    let mut i = 8;
    let mut features = None;
    while i < wasm.len() {
        let id = wasm[i];
        i += 1;
        let n = leb(wasm, &mut i)? as usize;
        let body = wasm.get(i..i + n).context("truncated wasm section")?;
        i += n;
        let mut k = 0;
        match id {
            0 => {
                let len = leb(body, &mut k)? as usize;
                if body.get(k..k + len) != Some(b"target_features".as_slice()) {
                    continue;
                }
                k += len;
                let mut list = Vec::new();
                for _ in 0..leb(body, &mut k)? {
                    let prefix = *body.get(k).context("truncated target_features")?;
                    k += 1;
                    let len = leb(body, &mut k)? as usize;
                    let name = body.get(k..k + len).context("truncated target_features")?;
                    k += len;
                    if prefix == b'+' {
                        list.push(String::from_utf8_lossy(name).into_owned());
                    }
                }
                features = Some(list);
            }
            // tables: the first byte of each is its element type (0x6f = externref)
            4 => {
                for _ in 0..leb(body, &mut k)? {
                    let ty = *body.get(k).context("truncated table section")?;
                    ensure!(ty != 0x6f, "an externref table (reference types are on)");
                    ensure!(ty == 0x70, "a table of type {ty:#x}: cannot read it");
                    k += 1;
                    let flags = leb(body, &mut k)?;
                    leb(body, &mut k)?;
                    if flags & 1 != 0 {
                        leb(body, &mut k)?;
                    }
                }
            }
            _ => {}
        }
    }
    let features = features.context("no target_features section: cannot tell how it was built")?;
    for f in UNSAFE_FEATURES {
        ensure!(
            !features.iter().any(|x| x == f),
            "it uses {f} (target_features: {features:?})"
        );
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .context("running git")?;
    ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The version Cargo.lock resolves `name` to (exactly one).
pub fn locked_version(lock: &str, name: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Lock {
        package: Vec<Pkg>,
    }
    #[derive(Deserialize)]
    struct Pkg {
        name: String,
        version: String,
    }
    let lock: Lock = toml::from_str(lock).context("parsing Cargo.lock")?;
    let v: Vec<String> = lock
        .package
        .into_iter()
        .filter(|p| p.name == name)
        .map(|p| p.version)
        .collect();
    match v.as_slice() {
        [one] => Ok(one.clone()),
        _ => bail!("Cargo.lock has {} versions of {name}: {v:?}", v.len()),
    }
}

/// `rustc -vV`'s release (`1.99.1`) of the toolchain the cargo that builds belongs to.
fn rustc_release() -> Result<String> {
    let rustc = rustc_path();
    let out = Command::new(&rustc)
        .arg("-vV")
        .output()
        .with_context(|| format!("running {} -vV", rustc.display()))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .map(|s| s.trim().to_string())
        .context("rustc -vV printed no release line")
}

/// The rustc of the toolchain the cargo that builds belongs to.
fn rustc_path() -> PathBuf {
    std::env::var_os("RUSTC")
        .map(PathBuf::from)
        .or_else(|| {
            let cargo = PathBuf::from(std::env::var_os("CARGO")?);
            let sibling = cargo.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
            sibling.is_file().then_some(sibling)
        })
        .unwrap_or_else(|| "rustc".into())
}

/// The wasm-bindgen CLI of exactly `version`: `given`, or the one in
/// `target/wasm-bindgen-cli-<version>/`, which `cargo install --locked` puts there
/// when it is missing.
fn wasm_bindgen_cli(root: &Path, version: &str, given: Option<&Path>) -> Result<PathBuf> {
    let bin = match given {
        Some(b) => b.to_path_buf(),
        None => {
            let dir = util::target_dir(root).join(format!("wasm-bindgen-cli-{version}"));
            let bin = dir
                .join("bin")
                .join(format!("wasm-bindgen{}", std::env::consts::EXE_SUFFIX));
            if !bin.is_file() {
                let mut cmd = util::cargo();
                cmd.args(["install", "wasm-bindgen-cli", "--locked", "--version"])
                    .arg(format!("={version}"))
                    .arg("--root")
                    .arg(&dir)
                    .env_remove("CARGO_ENCODED_RUSTFLAGS");
                util::run(&mut cmd)?;
            }
            bin
        }
    };
    let out = Command::new(&bin)
        .arg("--version")
        .output()
        .with_context(|| format!("running {} --version", bin.display()))?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ensure!(
        said == format!("wasm-bindgen {version}"),
        "{} says {said:?}; the wasm-bindgen crate is {version} (Cargo.lock), and the CLI must be the same version",
        bin.display()
    );
    Ok(bin)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Mokuro Reader 1.12.2's vendored copy names this command; it is the iOS-safe one.
    #[test]
    fn the_build_command() {
        assert_eq!(
            build_command(),
            "RUSTC_BOOTSTRAP=1 RUSTFLAGS=\"-Ctarget-feature=-reference-types,-multivalue \
             --remap-path-prefix=$WORKSPACE=/bunko --remap-path-prefix=$CARGO_HOME=/cargo \
             --remap-path-prefix=$SYSROOT=/rust --remap-path-prefix=$TARGET_DIR=/target \
             --remap-path-prefix=$BUILD_DIR=/build\" \
             cargo build -Zbuild-std=std,panic_abort --locked -p bunko-web --profile web --target wasm32-unknown-unknown"
        );
        // and what runs is that, with this machine's folders
        let p = Paths {
            workspace: "/w".into(),
            cargo_home: "/h/.cargo".into(),
            sysroot: "/h/.rustup/toolchains/x".into(),
            target_dir: "/w/target".into(),
            build_dir: "/w/target".into(),
        };
        assert_eq!(
            p.rustflags().unwrap(),
            "-Ctarget-feature=-reference-types,-multivalue --remap-path-prefix=/w=/bunko \
             --remap-path-prefix=/h/.cargo=/cargo --remap-path-prefix=/h/.rustup/toolchains/x=/rust \
             --remap-path-prefix=/w/target=/target --remap-path-prefix=/w/target=/build"
        );
        let spaced = Paths {
            workspace: "/my files/w".into(),
            ..p
        };
        assert!(spaced.rustflags().is_err());
    }

    #[test]
    fn lock_versions() {
        let lock = "version = 4\n\n[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.130\"\n\n\
                    [[package]]\nname = \"wasm-bindgen-shared\"\nversion = \"0.2.130\"\n\n\
                    [[package]]\nname = \"two\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"two\"\nversion = \"2.0.0\"\n";
        assert_eq!(locked_version(lock, "wasm-bindgen").unwrap(), "0.2.130");
        assert!(locked_version(lock, "two").is_err());
        assert!(locked_version(lock, "none").is_err());
        // The workspace's own lock pins exactly one.
        let ws = std::fs::read_to_string(util::workspace_root().join("Cargo.lock")).unwrap();
        locked_version(&ws, "wasm-bindgen").unwrap();
    }

    fn stage(dir: &Path) -> PathBuf {
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        write_files(&stage);
        stage
    }

    /// Stand-ins for the five files (the wasm an iOS-safe module).
    pub fn write_files(stage: &Path) {
        for (i, f) in FILES.iter().enumerate() {
            let body = if *f == "bunko_web_bg.wasm" {
                module(&["bulk-memory", "sign-ext"], 0x70)
            } else {
                format!("file {i}").repeat(100).into_bytes()
            };
            std::fs::write(stage.join(f), body).unwrap();
        }
    }

    fn meta() -> Meta {
        Meta {
            version: "0.8.0-beta.2".into(),
            commit: "7a53edd124bc3e830c11f33ad4a57ad5d82ae65e".into(),
            rustc: "1.99.1".into(),
            wasm_bindgen: "0.2.130".into(),
        }
    }

    #[test]
    fn layout_1() {
        let dir = tempfile::tempdir().unwrap();
        let stage = stage(dir.path());
        let out = package(&stage, &meta(), &dir.path().join("out"), 1_765_000_000).unwrap();
        assert_eq!(out.file_name().unwrap(), "bunko-web-0.8.0-beta.2.tar.gz");

        let bytes = std::fs::read(&out).unwrap();
        // gzip: no timestamp
        assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
        assert_eq!(&bytes[4..8], &[0, 0, 0, 0]);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let mut names = Vec::new();
        for e in tar.entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            assert_eq!(h.mtime().unwrap(), 1_765_000_000);
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (0, 0));
            names.push(e.path().unwrap().to_string_lossy().into_owned());
        }
        assert_eq!(
            names,
            [
                "bunko-web/",
                "bunko-web/SOURCE.json",
                "bunko-web/bunko_web.d.ts",
                "bunko-web/bunko_web.js",
                "bunko-web/bunko_web_bg.wasm",
                "bunko-web/bunko_web_bg.wasm.d.ts",
                "bunko-web/ctc-steps.onnx",
            ]
        );

        // SOURCE.json: the keys in order, the values the reader reads
        let text = std::fs::read_to_string(stage.join(SOURCE_JSON)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "about",
                "layout",
                "bunko_version",
                "bunko_commit",
                "rustc",
                "wasm_bindgen",
                "build",
                "target_note",
                "sha256"
            ]
        );
        assert_eq!(v["layout"], 1);
        assert_eq!(v["bunko_version"], "0.8.0-beta.2");
        assert_eq!(v["wasm_bindgen"], "0.2.130");
        assert_eq!(v["build"], build_command());
        let sums = v["sha256"].as_object().unwrap();
        let mut files: Vec<&str> = sums.keys().map(String::as_str).collect();
        files.sort();
        let mut want = FILES.to_vec();
        want.sort();
        assert_eq!(files, want);
        assert_eq!(
            sums["ctc-steps.onnx"],
            util::sha256_file(&stage.join("ctc-steps.onnx")).unwrap().0
        );

        // the same inputs give the same bytes
        let again = package(&stage, &meta(), &dir.path().join("again"), 1_765_000_000).unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), bytes);
    }

    /// A module with one table and a `target_features` section.
    pub fn module(features: &[&str], table: u8) -> Vec<u8> {
        let mut m = b"\0asm\x01\0\0\0".to_vec();
        m.extend([4, 4, 1, table, 0, 1]);
        let mut body = vec![15];
        body.extend(b"target_features");
        body.push(features.len() as u8);
        for f in features {
            body.push(b'+');
            body.push(f.len() as u8);
            body.extend(f.as_bytes());
        }
        m.push(0);
        m.push(body.len() as u8);
        m.extend(body);
        m
    }

    #[test]
    fn ios_safe_wasm() {
        ios_safe(&module(&["bulk-memory", "sign-ext"], 0x70)).unwrap();
        assert!(ios_safe(&module(&["bulk-memory", "reference-types"], 0x70)).is_err());
        assert!(ios_safe(&module(&["multivalue"], 0x70)).is_err());
        assert!(ios_safe(&module(&["sign-ext"], 0x6f)).is_err());
        // without the section nothing can be told
        assert!(ios_safe(b"\0asm\x01\0\0\0").is_err());
    }

    #[test]
    fn refuses_a_wrong_file_set() {
        let dir = tempfile::tempdir().unwrap();
        let stage = stage(dir.path());
        std::fs::write(stage.join("package.json"), "{}").unwrap();
        assert!(package(&stage, &meta(), dir.path(), 0).is_err());
        std::fs::remove_file(stage.join("package.json")).unwrap();
        std::fs::remove_file(stage.join(ONNX)).unwrap();
        assert!(package(&stage, &meta(), dir.path(), 0).is_err());
    }

    #[test]
    fn check_archive_catches_a_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let stage = stage(dir.path());
        let out = package(&stage, &meta(), &dir.path().join("out"), 0).unwrap();
        check_archive(&out).unwrap();
        // a file changed after SOURCE.json was written
        std::fs::write(stage.join("bunko_web.js"), "changed").unwrap();
        let bad = dir.path().join("bad.tar.gz");
        archive::write_tar_gz(&stage, TOP, &bad, 0).unwrap();
        assert!(check_archive(&bad).is_err());
        // a wasm with reference types, whatever SOURCE.json says
        write_files(&stage);
        std::fs::write(
            stage.join("bunko_web_bg.wasm"),
            module(&["reference-types"], 0x70),
        )
        .unwrap();
        let out = package(&stage, &meta(), &dir.path().join("rt"), 0);
        assert!(out.is_err(), "{out:?}");
    }
}
