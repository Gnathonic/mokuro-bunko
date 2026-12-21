//! `xtask docker-context`: lay out the Linux release binaries for the Dockerfiles'
//! `BIN_FROM=prebuilt` stage, so images reuse the signed release builds instead of
//! compiling again (and arm64 images need no emulated compile).
//!
//! Layout: `<out>/<amd64|arm64>/<lite|full>/` holding the archive's files plus
//! `bunko-init` (the PUID/PGID entrypoint from `packaging/docker-init`). The images
//! carry no OCR backend pack: the full image downloads the one its container's GPU
//! needs on first start (`install-ocr --if-needed`). `--bake-pack <variant>` (opt-in,
//! never in a release) installs that pack, complete (cu130 with NVIDIA's libraries
//! from PyPI), under `full/backends/` for an air-gapped self-build.

use crate::archive;
use crate::names;
use crate::util;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, clap::Args)]
pub struct DockerContextArgs {
    /// Release version of the archives.
    #[arg(long)]
    pub version: Option<String>,
    /// Directory holding the release archives.
    #[arg(long, default_value = "dist")]
    pub dir: PathBuf,
    /// Output directory (the Dockerfiles expect `dist/docker`).
    #[arg(long, default_value = "dist/docker")]
    pub out: PathBuf,
    /// Build bunko-init with `cargo zigbuild` (needed for arm64 on an x86_64 host).
    #[arg(long)]
    pub zig: bool,
    /// Don't build bunko-init (it must then be copied in by hand).
    #[arg(long)]
    pub no_init: bool,
    /// Bake this backend pack (cpu, cu130, rocm7.1; its archive must be in --dir) into
    /// the full image, for an air-gapped self-build. Releases bake nothing: the image
    /// downloads the pack its GPU needs on first start.
    #[arg(long, value_name = "VARIANT")]
    pub bake_pack: Option<String>,
}

fn docker_arch(target: &str) -> Option<&'static str> {
    match target.split('-').next()? {
        "x86_64" => Some("amd64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// Docker platform arch and the image flavor dirs a release archive goes into.
fn slots(target: &str, flavor: &str) -> Vec<(&'static str, &'static str)> {
    let Some(arch) = docker_arch(target) else {
        return vec![];
    };
    match (
        flavor,
        target.ends_with("-unknown-linux-musl"),
        target.ends_with("-unknown-linux-gnu"),
    ) {
        ("lite", true, _) => vec![(arch, "lite")],
        // One full image for every GPU (`-cuda` is a tag of it, not another build).
        ("full", _, true) => vec![(arch, "full")],
        _ => vec![],
    }
}

/// The image flavor dir a baked backend pack goes into (`--bake-pack`).
fn pack_slot(target: &str, variant: &str) -> Option<(&'static str, &'static str)> {
    if !target.ends_with("-unknown-linux-gnu") {
        return None;
    }
    let arch = docker_arch(target)?;
    match variant {
        "cpu" | "cu130" | "rocm7.1" => Some((arch, "full")),
        _ => None,
    }
}

pub fn run(args: &DockerContextArgs) -> Result<()> {
    let root = util::workspace_root();
    let version = match &args.version {
        Some(v) => names::strip_v(v).to_string(),
        None => util::workspace_version(&root)?,
    };
    let dir = if args.dir.is_absolute() {
        args.dir.clone()
    } else {
        root.join(&args.dir)
    };
    let out = if args.out.is_absolute() {
        args.out.clone()
    } else {
        root.join(&args.out)
    };
    let mut slots: Vec<(String, PathBuf)> = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let Some((target, flavor)) = names::parse_archive_name(&name, &version) else {
            continue;
        };
        for (arch, flavor_dir) in self::slots(target, &flavor) {
            let dest = out.join(arch).join(flavor_dir);
            if dest.exists() {
                std::fs::remove_dir_all(&dest)?;
            }
            let mut files = archive::extract_flat(&path, &dest)?;
            if !dest.join(names::BIN).is_file() {
                bail!("{name} has no {} at its top level", names::BIN);
            }
            // Images have no desktop: drop the menu/autostart entries and icons (the
            // tray in the full binary never starts there: nothing runs `tray`).
            let _ = std::fs::remove_dir_all(dest.join("share"));
            files.retain(|f| !f.starts_with("share"));
            // Nor Bunko's window (a desktop program, and its libraries are not there).
            let _ = std::fs::remove_file(dest.join(names::WINDOW_BIN));
            files.retain(|f| f != Path::new(names::WINDOW_BIN));
            eprintln!("    {arch}/{flavor_dir}: {} files from {name}", files.len());
            slots.push((arch.to_string(), dest));
        }
    }
    // The baked backend pack, if asked for, after the binaries (whose extraction
    // resets the slot dirs).
    let mut packs: std::collections::BTreeMap<(String, String), Vec<PathBuf>> =
        std::collections::BTreeMap::new();
    for e in std::fs::read_dir(&dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some((target, variant, _)) = crate::torch_pack::parse_pack_name(&name, &version)
            && args.bake_pack.as_deref() == Some(variant)
        {
            packs
                .entry((target.to_string(), variant.to_string()))
                .or_default()
                .push(e.path());
        }
    }
    if let Some(v) = &args.bake_pack
        && packs.is_empty()
    {
        bail!(
            "--bake-pack {v}: no mokuro-bunko-backend-{version}-*-{v}.tar.zst in {}",
            dir.display()
        );
    }
    let cache = crate::torch_pack::default_cache(&root);
    for ((target, variant), mut parts) in packs {
        let Some((arch, flavor_dir)) = pack_slot(&target, &variant) else {
            continue;
        };
        let slot_dir = out.join(arch).join(flavor_dir);
        if !slot_dir.join(names::BIN).is_file() {
            eprintln!("    skipping the {variant} pack: no {arch}/{flavor_dir} binary");
            continue;
        }
        parts.sort();
        let pack = crate::torch_pack::install_complete(&parts, &slot_dir.join("backends"), &cache)?;
        eprintln!("    {arch}/{flavor_dir}: backend pack {}", pack.display());
    }
    if slots.is_empty() {
        bail!(
            "no Linux release archives for {version} in {}",
            dir.display()
        );
    }
    if !args.no_init {
        let mut arches: Vec<_> = slots.iter().map(|(a, _)| a.clone()).collect();
        arches.dedup();
        for arch in arches {
            let init = build_init(&root, &arch, args.zig)?;
            for (_, dest) in slots.iter().filter(|(a, _)| *a == arch) {
                std::fs::copy(&init, dest.join("bunko-init"))?;
            }
        }
    }
    println!("{}", out.display());
    Ok(())
}

fn build_init(root: &Path, arch: &str, zig: bool) -> Result<PathBuf> {
    let target = match arch {
        "amd64" => "x86_64-unknown-linux-musl",
        _ => "aarch64-unknown-linux-musl",
    };
    let manifest = root.join("packaging/docker-init/Cargo.toml");
    let target_dir = util::target_dir(root).join("docker-init");
    let mut cmd = util::cargo();
    cmd.arg(if zig { "zigbuild" } else { "build" })
        .args([
            "--release",
            "--locked",
            "--target",
            target,
            "--manifest-path",
        ])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir);
    util::run(&mut cmd)?;
    let bin = target_dir.join(target).join("release/bunko-init");
    bin.is_file()
        .then_some(bin.clone())
        .with_context(|| format!("{} was not built", bin.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deploy(rel: &str) -> String {
        std::fs::read_to_string(util::workspace_root().join("deploy").join(rel)).unwrap()
    }

    /// Docker keeps a container's log without a limit unless it is told one: every
    /// service of every compose file, and both Unraid templates, tell it.
    #[test]
    fn every_container_has_a_log_limit() {
        let dir = util::workspace_root().join("deploy");
        let mut services = 0;
        for e in std::fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            if path.extension().is_none_or(|x| x != "yml") {
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap();
            let doc: serde_json::Value = serde_yaml_ng::from_str(&deploy(name)).unwrap();
            for (service, s) in doc["services"].as_object().unwrap() {
                let log = &s["logging"];
                assert_eq!(log["driver"], "json-file", "{name}: {service}");
                assert_eq!(log["options"]["max-size"], "10m", "{name}: {service}");
                assert_eq!(log["options"]["max-file"], "3", "{name}: {service}");
                services += 1;
            }
        }
        assert!(services >= 7, "{services}");
        for name in ["unraid/mokuro-bunko.xml", "unraid/mokuro-bunko-lite.xml"] {
            let xml = deploy(name);
            let extra = xml
                .split_once("<ExtraParams>")
                .and_then(|(_, r)| r.split_once("</ExtraParams>"))
                .unwrap_or_else(|| panic!("{name}: no ExtraParams"))
                .0;
            for want in [
                "--log-driver=json-file",
                "--log-opt max-size=10m",
                "--log-opt max-file=3",
            ] {
                assert!(extra.contains(want), "{name}: {extra}");
            }
        }
    }

    /// The bundled nginx writes no line per request into that log.
    #[test]
    fn the_bundled_nginx_logs_no_requests() {
        let conf = deploy("nginx-internal.conf.template");
        let logs: Vec<&str> = conf
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("access_log"))
            .collect();
        assert_eq!(logs, ["access_log off;"]);
        assert!(conf.contains("error_log /dev/stderr"));
    }

    /// The processor's storage is in the volume the file mounts (it reads no
    /// `MOKURO_STORAGE`), and its name outlives the container.
    #[test]
    fn the_processor_keeps_its_storage_and_its_name() {
        let doc: serde_json::Value =
            serde_yaml_ng::from_str(&deploy("docker-compose.processor.yml")).unwrap();
        let p = &doc["services"]["processor"];
        let list = |k: &str| -> Vec<String> {
            let of = p[k].as_array().unwrap();
            of.iter().map(|v| v.as_str().unwrap().to_string()).collect()
        };
        assert!(list("volumes").contains(&"processor-data:/data".to_string()));
        assert!(list("environment").contains(&"XDG_DATA_HOME=/data".to_string()));
        assert_eq!(p["hostname"], "mokuro-bunko-processor");
    }

    #[test]
    fn image_slots() {
        assert_eq!(
            slots("x86_64-unknown-linux-musl", "lite"),
            vec![("amd64", "lite")]
        );
        assert_eq!(
            slots("x86_64-unknown-linux-gnu", "full"),
            vec![("amd64", "full")]
        );
        assert_eq!(
            slots("aarch64-unknown-linux-gnu", "full"),
            vec![("arm64", "full")]
        );
        assert!(slots("x86_64-unknown-linux-gnu", "full-cuda").is_empty());
        assert!(slots("x86_64-unknown-linux-gnu", "lite").is_empty());
        assert!(slots("x86_64-pc-windows-msvc", "full").is_empty());
        assert_eq!(
            pack_slot("x86_64-unknown-linux-gnu", "cpu"),
            Some(("amd64", "full"))
        );
        assert_eq!(
            pack_slot("x86_64-unknown-linux-gnu", "cu130"),
            Some(("amd64", "full"))
        );
        assert_eq!(
            pack_slot("x86_64-unknown-linux-gnu", "rocm7.1"),
            Some(("amd64", "full"))
        );
        assert_eq!(pack_slot("x86_64-unknown-linux-gnu", "rocm9"), None);
        assert_eq!(pack_slot("x86_64-pc-windows-msvc", "cpu"), None);
    }
}
