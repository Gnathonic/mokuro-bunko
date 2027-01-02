//! Whose storage the OCR tools (`install-ocr`, `models`, `doctor`) work on: the
//! library server's (`<storage.base_path>`, default `~/.local/share/mokuro-bunko`) or
//! the processor's (`processor.storage`, default `~/.local/share/mokuro-bunko-processor`,
//! `%LOCALAPPDATA%\mokuro-bunko-processor`). Each keeps `backends/` (the libtorch pack)
//! and `models/` there.
//!
//! `--processor` picks the processor; without it, a machine with a `processor.yaml`
//! and no library configuration is a processor machine. A processor also looks for
//! packs in the library's storage ([`library_fallback_backends`]), so a pack installed
//! the earlier 0.7 development builds' way (into the library storage) is not wasted.

use crate::cfgfile;
use crate::cmd::Ctx;
use crate::machine;
use crate::out::Fail;
use bunko_engines::{Backend, EngineConfig};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Library,
    Processor,
}

/// The decision, separate from the file system for the tests.
pub fn decide(processor_flag: bool, library_configured: bool, has_processor_config: bool) -> Role {
    if processor_flag || (!library_configured && has_processor_config) {
        Role::Processor
    } else {
        Role::Library
    }
}

/// Whose tools a run with this configuration is, `--processor` given or not.
pub fn role(config_path: &Path, processor_flag: bool) -> Role {
    let library_configured = machine::library_configured(config_path);
    role_and_config(
        processor_flag,
        library_configured,
        machine::find_processor_config,
    )
    .0
}

/// [`decide`] with the `processor.yaml` it went by, if there is one: looked for once, so
/// that the role and the processor's storage come from the same answer.
fn role_and_config(
    processor_flag: bool,
    library_configured: bool,
    find: impl FnOnce() -> Option<PathBuf>,
) -> (Role, Option<PathBuf>) {
    let found = find();
    let role = decide(processor_flag, library_configured, found.is_some());
    (role, found)
}

/// The device preference of `role`, as [`OcrTarget::backend_preference`] says it, before
/// there is a target. A library configuration that does not load has none (the command
/// itself says what is wrong with it).
pub fn preference(role: Role, config_path: &Path) -> String {
    match role {
        Role::Library => cfgfile::load_effective_quiet(config_path)
            .map(|c| c.ocr.effective_backend().to_string())
            .unwrap_or_default(),
        Role::Processor => processor_backend(std::env::var("MOKURO_OCR_BACKEND").ok()).0,
    }
}

pub struct OcrTarget {
    pub role: Role,
    /// `<storage>`: `backends/` and `models/` live under it.
    pub storage: PathBuf,
    /// The processor's config file (processor role, when there is one).
    pub processor_config: Option<PathBuf>,
    /// The library's effective configuration (library role).
    pub library: Option<bunko_core::Config>,
    /// Why this target, for the first line the tools print.
    pub reason: String,
}

/// A processor's device preference from `MOKURO_OCR_BACKEND` (`raw`): unset or blank is
/// `auto`; `webgpu`, removed in 0.8.0-beta.3, is read as `vulkan` (the bool says so, for the one
/// warning `processor serve` logs). What `processor serve`, `install-ocr`, `doctor` and
/// `models` all go by.
pub fn processor_backend(raw: Option<String>) -> (String, bool) {
    match raw.filter(|b| !b.trim().is_empty()) {
        Some(b) => bunko_core::config::backend_without_webgpu(&b),
        None => ("auto".into(), false),
    }
}

impl OcrTarget {
    pub fn models_dir(&self) -> PathBuf {
        self.storage.join("models")
    }

    /// The engines' configuration for this storage: a processor's also searches the
    /// library's backends directories.
    pub fn engine_config(&self, backend: Backend) -> EngineConfig {
        let mut c = EngineConfig::new(self.models_dir(), backend);
        if self.role == Role::Processor {
            c.fallback_backends = library_fallback_backends();
        }
        c.fallback_backends.extend(shipped_backends());
        c
    }

    /// The owner's device preference (`ocr.backend`): the library's configuration
    /// (with its `MOKURO_OCR_BACKEND` override); for a processor `MOKURO_OCR_BACKEND`,
    /// as `processor serve` reads it ([`processor_backend`]), else `auto` (what its
    /// hardware offers).
    pub fn backend_preference(&self) -> String {
        match (&self.role, &self.library) {
            (Role::Library, Some(c)) => c.ocr.effective_backend().to_string(),
            _ => processor_backend(std::env::var("MOKURO_OCR_BACKEND").ok()).0,
        }
    }

    /// Why this role runs no local OCR (`ocr.backend: skip`, `ocr.local_processing:
    /// false`), or None. A processor always runs OCR.
    pub fn local_ocr_off(&self) -> Option<String> {
        let c = self
            .library
            .as_ref()
            .filter(|_| self.role == Role::Library)?;
        if c.ocr.backend == "skip" {
            Some("ocr.backend is skip".into())
        } else if !c.ocr.local_processing {
            Some("ocr.local_processing is false (remote processors do the OCR)".into())
        } else {
            None
        }
    }

    /// Where `install-ocr` installs (`MOKURO_BACKENDS_DIR`, else `<storage>/backends`).
    pub fn backends_dir(&self) -> PathBuf {
        self.engine_config(Backend::Auto).backends_dir()
    }

    /// Every directory the OCR runtime of this role looks in, in order.
    pub fn backends_dirs(&self) -> Vec<PathBuf> {
        self.engine_config(Backend::Auto).backends_dirs()
    }

    pub fn describe(&self) -> String {
        match self.role {
            Role::Library => format!(
                "For the library server (storage: {})",
                self.storage.display()
            ),
            Role::Processor => format!(
                "For the processor{} (storage: {}){}",
                self.processor_config
                    .as_ref()
                    .map(|p| format!(" of {}", p.display()))
                    .unwrap_or_default(),
                self.storage.display(),
                if self.reason.is_empty() {
                    String::new()
                } else {
                    format!(": {}", self.reason)
                }
            ),
        }
    }
}

/// Packs shipped next to the executable (`<exe dir>/backends`: a Docker image built
/// with `BAKE_PACK=1`), searched after the storage's, so a pack installed into the
/// storage (`install-ocr`, the images' automatic install) comes first. None when there
/// is no such directory.
pub fn shipped_backends() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join("backends");
    dir.is_dir().then_some(dir)
}

/// The library's backends directories a processor also searches: the configured
/// library storage's (when a library config loads here) and the default one.
pub fn library_fallback_backends() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let config_path = cfgfile::resolve(None);
    if config_path.is_file()
        && let Ok(c) = bunko_core::config::load_config(Some(&config_path))
    {
        dirs.push(c.storage.base_path.join("backends"));
    }
    dirs.push(bunko_core::storage::default_storage_path().join("backends"));
    dirs.dedup();
    dirs
}

/// The processor's storage from its config (the default storage without one).
fn processor_storage(config: Option<&Path>) -> Result<PathBuf, Fail> {
    match config {
        Some(path) => bunko_processor::load_processor_config(path)
            .map(|c| c.processor.storage)
            .map_err(|e| Fail::msg(format!("{}: {e}", path.display()))),
        None => Ok(bunko_processor::config::default_storage_path()),
    }
}

/// Pick the target for this run.
pub fn resolve(ctx: &Ctx, processor_flag: bool) -> Result<OcrTarget, Fail> {
    let library_configured = machine::library_configured(&ctx.config_path);
    let find = machine::find_processor_config;
    resolve_with(&ctx.config_path, processor_flag, library_configured, find)
}

fn resolve_with(
    config_path: &Path,
    processor_flag: bool,
    library_configured: bool,
    find: impl FnOnce() -> Option<PathBuf>,
) -> Result<OcrTarget, Fail> {
    let (role, found) = role_and_config(processor_flag, library_configured, find);
    match role {
        Role::Processor => Ok(OcrTarget {
            role: Role::Processor,
            storage: processor_storage(found.as_deref())?,
            reason: if processor_flag {
                String::new()
            } else {
                "this machine has a processor.yaml and no library configuration".into()
            },
            processor_config: found,
            library: None,
        }),
        Role::Library => {
            let config = cfgfile::load_effective(config_path)?;
            Ok(OcrTarget {
                role: Role::Library,
                storage: config.storage.base_path.clone(),
                processor_config: found,
                library: Some(config),
                reason: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_gets_the_install() {
        // The flag always wins.
        assert_eq!(decide(true, true, false), Role::Processor);
        assert_eq!(decide(true, false, false), Role::Processor);
        // A processor-only machine.
        assert_eq!(decide(false, false, true), Role::Processor);
        // A library (with or without a processor too), or nothing set up yet.
        assert_eq!(decide(false, true, true), Role::Library);
        assert_eq!(decide(false, true, false), Role::Library);
        assert_eq!(decide(false, false, false), Role::Library);
    }

    /// A `processor.yaml` written while a tool starts counts from its next look, whole: never
    /// as the processor with the default storage.
    #[test]
    fn the_role_and_the_storage_come_from_one_look() {
        let dir = tempfile::tempdir().unwrap();
        let (yaml, storage) = (dir.path().join("processor.yaml"), dir.path().join("mine"));
        let text = format!(
            "library:\n  url: http://127.0.0.1:1\n  username: u\n  password: p\nprocessor:\n  storage: {}\n",
            serde_json::to_string(&storage).unwrap()
        );
        std::fs::write(&yaml, text).unwrap();
        let looks = std::cell::Cell::new(0);
        // It is there from the second look on.
        let find = || {
            looks.set(looks.get() + 1);
            (looks.get() > 1).then(|| yaml.clone())
        };
        let resolve = || {
            resolve_with(&dir.path().join("config.yaml"), false, false, find)
                .unwrap_or_else(|_| panic!("no target"))
        };
        let first = resolve();
        assert_eq!((first.role, looks.get()), (Role::Library, 1));
        assert_eq!(first.processor_config, None);
        let second = resolve();
        assert_eq!((second.role, looks.get()), (Role::Processor, 2));
        assert_eq!(second.processor_config, Some(yaml.clone()));
        assert_eq!(second.storage, storage);
    }

    /// Review I2: a processor's `MOKURO_OCR_BACKEND=webgpu` is `vulkan` for every tool
    /// that reads the preference (install-ocr then asks for the Vulkan pack), not an
    /// unknown name that falls back to the ordinary libtorch choice.
    #[test]
    fn a_processors_webgpu_preference_is_vulkan_everywhere() {
        assert_eq!(
            processor_backend(Some("webgpu".into())),
            ("vulkan".into(), true)
        );
        assert_eq!(processor_backend(Some(" WebGPU ".into())).0, "vulkan");
        assert_eq!(
            processor_backend(Some("rocm".into())),
            ("rocm".into(), false)
        );
        assert_eq!(processor_backend(Some("  ".into())), ("auto".into(), false));
        assert_eq!(processor_backend(None), ("auto".into(), false));
        let hw = crate::hwdetect::Hardware::default();
        let pref = processor_backend(Some("webgpu".into())).0;
        assert!(crate::hwdetect::vulkan_wanted(&pref, &hw, "x86_64-unknown-linux-gnu").is_some());
    }

    #[test]
    fn preference_and_local_ocr_switches() {
        let lib = |f: &dyn Fn(&mut bunko_core::Config)| {
            let mut c = bunko_core::Config::default();
            f(&mut c);
            OcrTarget {
                role: Role::Library,
                storage: PathBuf::from("/srv/lib"),
                processor_config: None,
                library: Some(c),
                reason: String::new(),
            }
        };
        let t = lib(&|_| {});
        assert_eq!(t.backend_preference(), "auto");
        assert_eq!(t.local_ocr_off(), None);
        let t = lib(&|c| c.ocr.backend = "rocm".into());
        assert_eq!(t.backend_preference(), "rocm");
        let t = lib(&|c| c.ocr.backend = "cpu".into());
        assert_eq!(t.backend_preference(), "cpu");
        let t = lib(&|c| c.ocr.backend = "skip".into());
        assert!(t.local_ocr_off().unwrap().contains("skip"));
        let t = lib(&|c| c.ocr.local_processing = false);
        assert!(t.local_ocr_off().unwrap().contains("local_processing"));
        // A processor always runs OCR.
        let p = OcrTarget {
            role: Role::Processor,
            ..lib(&|c| c.ocr.backend = "skip".into())
        };
        assert_eq!(p.local_ocr_off(), None);
    }

    #[test]
    fn processor_searches_its_own_then_the_library_backends() {
        if std::env::var_os(bunko_engines::BACKENDS_DIR_ENV).is_some() {
            return;
        }
        let t = OcrTarget {
            role: Role::Processor,
            storage: PathBuf::from("/srv/proc"),
            processor_config: None,
            library: None,
            reason: String::new(),
        };
        let dirs = t.backends_dirs();
        assert_eq!(dirs[0], PathBuf::from("/srv/proc/backends"));
        assert_eq!(t.backends_dir(), PathBuf::from("/srv/proc/backends"));
        assert!(
            dirs.contains(&bunko_core::storage::default_storage_path().join("backends")),
            "{dirs:?}"
        );
        assert_eq!(t.models_dir(), PathBuf::from("/srv/proc/models"));
        let lib = OcrTarget {
            role: Role::Library,
            storage: PathBuf::from("/srv/lib"),
            processor_config: None,
            library: None,
            reason: String::new(),
        };
        assert_eq!(
            lib.backends_dirs(),
            vec![PathBuf::from("/srv/lib/backends")]
        );
    }
}
