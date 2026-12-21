//! The model store: a typed manifest of model files and their local copies under
//! `<storage>/models/`, verified by sha256, downloaded on first use (resumable, then
//! an atomic rename).
//!
//! Sources are tried in order: the manifest's mirror URLs (GitHub release assets,
//! to be filled when the `models-v1` release exists), then the upstream URL (the
//! Hugging Face `resolve/<pinned revision>/` URL — never `main`). `file://` URLs
//! copy a local file, which is how air-gapped hosts and tests seed the store.
//!
//! Dev override: `MOKURO_MODELS_DIR` (or 0.5.2's `MOKURO_PPOCR_MODELS`) names a
//! directory searched first, in the store's own layout, the upstream repo layout and
//! flat. Files found there are used as they are; they count as `pinned` only if
//! their sha256 matches the manifest.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::error::{Error, Result};

/// Environment variable naming a directory of model files to use instead of the store.
pub const MODELS_DIR_ENV: &str = "MOKURO_MODELS_DIR";
/// 0.5.2's name for the same override (PP-OCR files only), still honoured.
pub const LEGACY_MODELS_DIR_ENV: &str = "MOKURO_PPOCR_MODELS";
/// `0`, `false`, `no` or `off` disables downloads.
pub const DOWNLOAD_ENV: &str = "MOKURO_MODELS_DOWNLOAD";
const LEGACY_DOWNLOAD_ENV: &str = "MOKURO_PPOCR_DOWNLOAD";

/// Where a model file comes from upstream (recorded in sidecar provenance).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// e.g. `Kellenok/PP-OCRv6_manga` on Hugging Face.
    pub repo: String,
    /// The pinned commit.
    pub revision: String,
    /// Path inside the repo.
    pub path: String,
}

/// One file of the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    /// The engine the file belongs to (`ppocr-manga`, `hayai-nova`, `paddle-manga`).
    #[serde(default)]
    pub engine: String,
    /// What the file is to its engine (`detector`, `vision`, `decoder`, `embed`, ...).
    #[serde(default)]
    pub role: String,
    /// `fp32` / `fp16` for weights that come in both; none for shared files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<String>,
    /// For ONNX external data: the `.onnx` file (manifest id) that loads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_of: Option<String>,
    /// Stable id, e.g. `ppocr-manga/det-v0.3`.
    pub id: String,
    /// Path under `<storage>/models/`.
    pub path: String,
    /// Upstream download URL.
    pub url: String,
    /// Mirrors tried before `url` (GitHub release assets).
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// Lowercase hex sha256.
    pub sha256: String,
    pub size: u64,
    /// SPDX licence id.
    pub license: String,
    pub source: Source,
    /// libtorch packages (`tools/torch_export`'s `torch-models.json`): the compile
    /// target of an AOTInductor graph (`linux-cuda-sm_89`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The store directory a `.pt2` (a stored zip) is unpacked into at install; the
    /// runtime loads that directory in place and the zip is not kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpack_to: Option<String>,
    /// Manifest ids of the files a graph needs besides itself (its shared weights).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// The list of model files this build knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: Vec<ModelFile>,
}

/// Pinned PP-OCRv6 manga repository and revision ("v0.3", 2026-11-05). The repo names
/// its files without a version (`det/manga_det.onnx`); the store and the manifest ids
/// carry it, so a models folder shared with an older build keeps both sets apart.
pub const PPOCR_REPO: &str = "Kellenok/PP-OCRv6_manga";
pub const PPOCR_REVISION: &str = "d65838996a00ef6b1c73ca3a700d7a8c5fbbef8a";
/// Manifest ids of the PP-OCR manga files (fp32).
pub const PPOCR_DETECTOR: &str = "ppocr-manga/det-v0.3";
pub const PPOCR_RECOGNIZER: &str = "ppocr-manga/rec-v0.3";
pub const PPOCR_DICTIONARY: &str = "ppocr-manga/dict-v0.3";

/// comic-text-detector's ONNX export as its authors published it (GPL-3.0): the asset
/// of that name in the manga-image-translator release it was first shipped with. The
/// Hugging Face copy is the same file.
#[cfg(feature = "gpl-models")]
pub const CTD_DETECTOR: &str = "ctd/detector";
#[cfg(feature = "gpl-models")]
pub const CTD_REPO: &str = "zyddnys/manga-image-translator";
#[cfg(feature = "gpl-models")]
pub const CTD_REVISION: &str = "beta-0.2.1";
#[cfg(feature = "gpl-models")]
const CTD_FILE: &str = "comictextdetector.pt.onnx";
#[cfg(feature = "gpl-models")]
const CTD_COPY: (&str, &str, &str) = (
    "mayocream/comic-text-detector-onnx",
    "a5d67ec772adef819ef5b0e7aa701fcf4c8bf74a",
    "comic-text-detector.onnx",
);

/// AnimeText YOLO12-x (deepghs; GPL-3.0): `yolo12x_animetext/model.onnx` of the repo
/// at this revision. The repo is gated (a download needs an account that accepted its
/// terms), so the program fetches the same file from our release of mirrored models.
#[cfg(feature = "gpl-models")]
pub const ANIMETEXT_DETECTOR: &str = "animetext/yolo12x";
#[cfg(feature = "gpl-models")]
pub const ANIMETEXT_SOURCE: (&str, &str) = (
    "deepghs/AnimeText_yolo",
    "a180c191bfdb9f0e31b57e7de567e7b6bac50f84",
);
#[cfg(feature = "gpl-models")]
const ANIMETEXT_FILE: &str = "animetext_yolo12x.onnx";

/// The release that carries upstream model files as they are, for the ones their own
/// repository does not hand out freely.
pub const MIRROR_RELEASE: &str = "upstream-models-v1";

/// The upstream repo an exported engine's weights come from (the sidecar's
/// `ocr_engine.weights` names every source; this is the primary one).
fn release_source(engine: &str) -> (&'static str, &'static str) {
    match engine {
        "hayai-nova" => (
            "JustANormalTinkerer/hayai-ocr-v2.5-nova",
            "e46d79138499600564f810d44ab6bdea7230dee1",
        ),
        "paddle-manga" => (
            "sorryhyun/paddleocr-vl-1.6-manga-lora",
            "26292839d1469c14212a12a1e01b5b1fe01bff15",
        ),
        _ => ("", ""),
    }
}

/// The text-box recognizers (muscgab; weights CC BY-NC-SA 4.0), fetched from their
/// repos at these revisions: `(repo, revision)` and the manifest ids of their files.
#[cfg(feature = "nc-models")]
pub const CHARSPOT_SOURCE: (&str, &str) = (
    "muscgab/manga-ocr-charspot-small",
    "72ca29202673880ca9c67b1c02c107535be4472b",
);
#[cfg(feature = "nc-models")]
pub const CHARSPOT_MODEL: &str = "charspot-small/model";
#[cfg(feature = "nc-models")]
pub const CHARSPOT_VOCABULARY: &str = "charspot-small/vocabulary";
/// The authors' `model.safetensors`: the weights charspot-small's GPU route binds to
/// its weightless compiled graphs (`textbox-torch-v1`). The CPU route reads the ONNX
/// file, which carries its own weights.
#[cfg(feature = "nc-models")]
pub const CHARSPOT_WEIGHTS: &str = "charspot-small/weights";
/// nar-small is the model of the repo's `r16` branch (161 output slots). Its author
/// publishes it as `model.safetensors` and PyTorch code only, so the graph is ours
/// (`tools/textbox_export`): an ONNX graph holding no trained weights, whose weight
/// entries point into the author's `model.safetensors`, fetched from the author's repo
/// at this commit. ONNX Runtime gets that file from memory under the name the graph
/// gives it ([`NAR_WEIGHTS_LOCATION`]).
#[cfg(feature = "nc-models")]
pub const NAR_SOURCE: (&str, &str) = (
    "muscgab/manga-ocr-nar-small",
    "8cc14c152ccb21da3aa88fa51a92766537c12da2",
);
#[cfg(feature = "nc-models")]
pub const NAR_MODEL: &str = "nar-small/graph-r16";
#[cfg(feature = "nc-models")]
pub const NAR_WEIGHTS: &str = "nar-small/weights-r16";
#[cfg(feature = "nc-models")]
pub const NAR_VOCABULARY: &str = "nar-small/vocabulary";
/// The external-data location the nar-small graph's weight entries name.
#[cfg(feature = "nc-models")]
pub const NAR_WEIGHTS_LOCATION: &str = "model.safetensors";
/// Our release of weightless graphs for the text-box recognizers.
#[cfg(feature = "nc-models")]
pub const TEXTBOX_RELEASE: &str = "textbox-graphs-v1";

/// One file of a text-box recognizer.
#[cfg(feature = "nc-models")]
struct TextboxFile {
    id: &'static str,
    engine: &'static str,
    role: &'static str,
    /// The path in the author's repo, or for [`TextboxFile::ours`] the asset name in
    /// [`TEXTBOX_RELEASE`].
    file: &'static str,
    /// The name under `<storage>/models/<engine>/`.
    stored: &'static str,
    /// The name a local mirror and an override directory may hold it as.
    flat: &'static str,
    sha256: &'static str,
    size: u64,
    /// A file of our release (the weightless graph) rather than the author's repo.
    ours: bool,
    /// For a graph: the manifest id of the weights file it reads.
    requires: Option<&'static str>,
    /// For a weights file: the manifest id of the graph that reads it.
    part_of: Option<&'static str>,
}

#[cfg(feature = "nc-models")]
const TEXTBOX_FILES: [TextboxFile; 6] = [
    TextboxFile {
        id: CHARSPOT_MODEL,
        engine: "charspot-small",
        role: "recognizer",
        file: "model.onnx",
        stored: "model.onnx",
        flat: "charspot-small_model.onnx",
        sha256: "05fb79760f8e3dbc989b61f23a34c46b511818a2166573ce7e41d994f4403843",
        size: 43_992_111,
        ours: false,
        requires: None,
        part_of: None,
    },
    TextboxFile {
        id: CHARSPOT_VOCABULARY,
        engine: "charspot-small",
        role: "dictionary",
        file: "vocab.json",
        stored: "vocab.json",
        flat: "charspot-small_vocab.json",
        sha256: "9f72fc7852b1432bcb61b3b94b2e4cd8abef52b01e9051550a6a3070e2b314d5",
        size: 62_244,
        ours: false,
        requires: None,
        part_of: None,
    },
    TextboxFile {
        id: CHARSPOT_WEIGHTS,
        engine: "charspot-small",
        role: "weights",
        file: "model.safetensors",
        stored: "model.safetensors",
        flat: "charspot-small_model.safetensors",
        sha256: "3dec28460e10353b8a12d0e6d252bff9b892ec2d12ffb7a3d81ae02532963286",
        size: 43_860_012,
        ours: false,
        requires: None,
        part_of: None,
    },
    TextboxFile {
        id: NAR_MODEL,
        engine: "nar-small",
        role: "recognizer",
        file: "nar-small_r16_graph.onnx",
        stored: "nar-small_r16_graph.onnx",
        flat: "nar-small_r16_graph.onnx",
        sha256: "d630455db967a243ca70e887db5a96866bbd6e052e56f27297495aa136159948",
        size: 714_861,
        ours: true,
        requires: Some(NAR_WEIGHTS),
        part_of: None,
    },
    TextboxFile {
        id: NAR_WEIGHTS,
        engine: "nar-small",
        role: "weights",
        file: "model.safetensors",
        stored: "r16_model.safetensors",
        flat: "nar-small_r16_model.safetensors",
        sha256: "bc7418e27d476f86bb5984b45974d69cf9f7623eff6b9b57012df2c8fc9920a3",
        size: 217_035_140,
        ours: false,
        requires: None,
        part_of: Some(NAR_MODEL),
    },
    TextboxFile {
        id: NAR_VOCABULARY,
        engine: "nar-small",
        role: "dictionary",
        file: "nar_vocabulary_6817.json",
        stored: "nar_vocabulary_6817.json",
        flat: "nar-small_vocabulary_6817.json",
        sha256: "9f1059427b54216c869dbf1244157f86bef74b1a0061c46a6001402c6f0c1dbf",
        size: 48_538,
        ours: false,
        requires: None,
        part_of: None,
    },
];

fn hf(repo: &str, rev: &str, path: &str) -> String {
    format!("https://huggingface.co/{repo}/resolve/{rev}/{path}")
}

/// The flat name of a file that is fetched from its upstream repo: what a local mirror
/// (`MOKURO_MODELS_MIRROR`) and an override directory may hold it as. Files of our own
/// releases are flat-named already.
fn flat_name(id: &str) -> Option<&'static str> {
    #[cfg(feature = "gpl-models")]
    if id == CTD_DETECTOR {
        return Some("ctd_comictextdetector.pt.onnx");
    }
    #[cfg(feature = "gpl-models")]
    if id == ANIMETEXT_DETECTOR {
        return Some(ANIMETEXT_FILE);
    }
    #[cfg(feature = "nc-models")]
    if let Some(f) = TEXTBOX_FILES.iter().find(|f| f.id == id) {
        return Some(f.flat);
    }
    crate::models_release::PPOCR_RELEASE_NAMES
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, f)| *f)
}

impl Manifest {
    /// The manifest compiled into this build.
    pub fn builtin() -> Self {
        // `file` is the path in the pinned repo, `stored` the name under
        // `<storage>/models/ppocr-manga/`.
        let ppocr =
            |id: &str, file: &str, stored: &str, role: &str, sha256: &str, size: u64| ModelFile {
                engine: "ppocr-manga".into(),
                role: role.into(),
                precision: file.ends_with(".onnx").then(|| "fp32".into()),
                part_of: None,
                id: id.into(),
                path: format!("ppocr-manga/{stored}"),
                url: hf(PPOCR_REPO, PPOCR_REVISION, file),
                // A local mirror holds the same bytes under a flat name. No release carries
                // the v0.3 files: they come from the pinned repo.
                mirrors: flat_name(id).map(local_mirror).unwrap_or_default(),
                sha256: sha256.into(),
                size,
                license: "Apache-2.0".into(),
                source: Source {
                    repo: PPOCR_REPO.into(),
                    revision: PPOCR_REVISION.into(),
                    path: file.into(),
                },
                target: None,
                unpack_to: None,
                requires: Vec::new(),
            };
        let mut files = vec![
            ppocr(
                PPOCR_DETECTOR,
                "det/manga_det.onnx",
                "manga_det_v0.3.onnx",
                "detector",
                "97c434ae8deaad83513fb132b605d5085a3af8ffac2cb15e2aa096815c206172",
                1_816_958,
            ),
            ppocr(
                PPOCR_RECOGNIZER,
                "rec/manga_rec.onnx",
                "manga_rec_v0.3.onnx",
                "recognizer",
                "5288bd221a9a047c6b7d1ff56bb98de8c875fb613df98ebe8754946448bda540",
                21_334_702,
            ),
            ppocr(
                PPOCR_DICTIONARY,
                "ppocrv6_dict.txt",
                "ppocrv6_dict_v0.3.txt",
                "dictionary",
                "4f0f8971ecb95e3a4d278985d6eaac154413e81fda0b4c941db17389580e9e9b",
                76_327,
            ),
        ];
        for f in crate::models_release::FILES {
            let (repo, revision) = release_source(f.engine);
            files.push(ModelFile {
                engine: f.engine.into(),
                role: f.role.into(),
                precision: f.precision.map(str::to_string),
                part_of: f.part_of.and_then(|onnx| {
                    crate::models_release::FILES
                        .iter()
                        .find(|g| g.file == onnx)
                        .map(|g| g.id.to_string())
                }),
                id: f.id.into(),
                // Flat, as released: an `.onnx` finds its external data beside it by name.
                path: f.file.into(),
                url: format!("{}/{}", crate::models_release::RELEASE_BASE_URL, f.file),
                mirrors: local_mirror(f.file),
                sha256: f.sha256.into(),
                size: f.size,
                license: "Apache-2.0".into(),
                source: Source {
                    repo: repo.into(),
                    revision: revision.into(),
                    path: format!("{}/{}", crate::models_release::RELEASE, f.file),
                },
                target: None,
                unpack_to: None,
                requires: Vec::new(),
            });
        }
        files.extend(torch_release_files());
        #[cfg(feature = "nc-models")]
        files.extend(textbox_torch_release_files());
        #[cfg(feature = "gpl-models")]
        files.extend(detector_torch_release_files());
        files.extend(vulkan_release_files());
        #[cfg(feature = "gpl-models")]
        files.push(ModelFile {
            engine: "ctd-lines".into(),
            role: "detector".into(),
            precision: Some("fp32".into()),
            part_of: None,
            id: CTD_DETECTOR.into(),
            path: format!("ctd/{CTD_FILE}"),
            // The authors' release asset first, then the Hugging Face copy.
            url: hf(CTD_COPY.0, CTD_COPY.1, CTD_COPY.2),
            mirrors: {
                let mut m = flat_name(CTD_DETECTOR)
                    .map(local_mirror)
                    .unwrap_or_default();
                m.push(format!(
                    "https://github.com/{CTD_REPO}/releases/download/{CTD_REVISION}/{CTD_FILE}"
                ));
                m
            },
            sha256: "1a86ace74961413cbd650002e7bb4dcec4980ffa21b2f19b86933372071d718f".into(),
            size: 94_669_756,
            license: "GPL-3.0".into(),
            source: Source {
                repo: CTD_REPO.into(),
                revision: CTD_REVISION.into(),
                path: CTD_FILE.into(),
            },
            target: None,
            unpack_to: None,
            requires: Vec::new(),
        });
        #[cfg(feature = "gpl-models")]
        files.push(ModelFile {
            engine: "animetext-blocks".into(),
            role: "detector".into(),
            precision: Some("fp32".into()),
            part_of: None,
            id: ANIMETEXT_DETECTOR.into(),
            path: "animetext/yolo12x.onnx".into(),
            url: format!(
                "https://github.com/Gnathonic/mokuro-bunko/releases/download/{MIRROR_RELEASE}/{ANIMETEXT_FILE}"
            ),
            mirrors: local_mirror(ANIMETEXT_FILE),
            sha256: "5dd2bb9f3bd1562d4a2207e38ccbfa4c81b8161552b3120cd0f7936399fe1fdd".into(),
            size: 236_662_175,
            license: "GPL-3.0".into(),
            source: Source {
                repo: ANIMETEXT_SOURCE.0.into(),
                revision: ANIMETEXT_SOURCE.1.into(),
                path: "yolo12x_animetext/model.onnx".into(),
            },
            target: None,
            unpack_to: None,
            requires: Vec::new(),
        });
        #[cfg(feature = "nc-models")]
        for f in &TEXTBOX_FILES {
            let (repo, revision) = if f.engine == "nar-small" {
                NAR_SOURCE
            } else {
                CHARSPOT_SOURCE
            };
            files.push(ModelFile {
                engine: f.engine.into(),
                role: f.role.into(),
                precision: (f.file.ends_with(".onnx") || f.file.ends_with(".safetensors"))
                    .then(|| "fp32".into()),
                part_of: f.part_of.map(str::to_string),
                id: f.id.into(),
                path: format!("{}/{}", f.engine, f.stored),
                // The weights come from the author's repo at the pin and are not
                // rehosted; only our weightless graph comes from our release.
                url: if f.ours {
                    format!(
                        "https://github.com/Gnathonic/mokuro-bunko/releases/download/{TEXTBOX_RELEASE}/{}",
                        f.file
                    )
                } else {
                    hf(repo, revision, f.file)
                },
                mirrors: local_mirror(f.flat),
                sha256: f.sha256.into(),
                size: f.size,
                // The graph is a translation of the author's Apache-2.0 model code.
                license: if f.ours {
                    "Apache-2.0"
                } else {
                    "CC-BY-NC-SA-4.0"
                }
                .into(),
                source: Source {
                    repo: repo.into(),
                    revision: revision.into(),
                    path: if f.ours {
                        format!("{TEXTBOX_RELEASE}/{}", f.file)
                    } else {
                        f.file.into()
                    },
                },
                target: None,
                unpack_to: None,
                requires: f.requires.map(str::to_string).into_iter().collect(),
            });
        }
        Manifest { files }
    }

    /// Every file of one engine (all precisions).
    pub fn engine_files(&self, engine: &str) -> Vec<&ModelFile> {
        self.files.iter().filter(|f| f.engine == engine).collect()
    }

    pub fn get(&self, id: &str) -> Option<&ModelFile> {
        self.files.iter().find(|f| f.id == id)
    }
}

/// How the store looks for and fetches files.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// `<storage>/models`.
    pub root: PathBuf,
    /// A directory searched first (dev override).
    pub override_dir: Option<PathBuf>,
    /// Allowed to download missing files.
    pub download: bool,
}

impl StoreOptions {
    /// Store under `<storage>/models`, with the override and download switch from the
    /// environment.
    pub fn from_env(storage: &Path) -> Self {
        let dir = std::env::var_os(MODELS_DIR_ENV)
            .or_else(|| std::env::var_os(LEGACY_MODELS_DIR_ENV))
            .filter(|v| !v.is_empty())
            .map(|v| expand_home(Path::new(&v)));
        let flag = std::env::var(DOWNLOAD_ENV)
            .or_else(|_| std::env::var(LEGACY_DOWNLOAD_ENV))
            .unwrap_or_default();
        let flag = flag.trim().to_ascii_lowercase();
        let download = !matches!(flag.as_str(), "0" | "false" | "no" | "off");
        Self {
            root: storage.join("models"),
            override_dir: dir,
            download,
        }
    }
}

fn expand_home(p: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| p.to_path_buf()),
        Err(_) => p.to_path_buf(),
    }
}

/// A file the store resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub path: PathBuf,
    /// The bytes match the manifest's sha256.
    pub verified: bool,
}

/// The model store.
#[derive(Debug, Clone)]
pub struct ModelStore {
    opts: StoreOptions,
    manifest: Manifest,
}

/// What [`ModelStore::unreferenced`] found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Unreferenced {
    /// Files (with their `.verified` stamps) and package directories (`.unpacked` stamp)
    /// the store itself put there, by those stamps: these may go.
    pub files: Vec<PathBuf>,
    /// Files nothing shows to be the store's: an owner may have put them there.
    pub unknown: Vec<PathBuf>,
}

impl Unreferenced {
    /// The bytes of [`Unreferenced::files`].
    pub fn size(&self) -> u64 {
        let size = |p: &PathBuf| match fs::metadata(p) {
            Ok(m) if m.is_dir() => tree_size(p),
            Ok(m) => m.len(),
            Err(_) => 0,
        };
        self.files.iter().map(size).sum()
    }
}

/// How long a partial download of a current model is kept to go on from.
const RESUME_FOR: Duration = Duration::from_secs(14 * 24 * 3600);
/// When a partial download or unpack that nothing goes on from is left over, not under way.
const STALE_PART: Duration = Duration::from_secs(24 * 3600);

/// Last written at least `age` before `now`.
fn untouched_for(meta: &fs::Metadata, age: Duration, now: SystemTime) -> bool {
    meta.modified()
        .is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d >= age))
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The size and the mtime a `.verified` stamp (`<sha256> <size> <mtime>`) records.
fn read_stamp(stamp: &Path) -> Option<(u64, u128)> {
    let text = fs::read_to_string(stamp).ok()?;
    let mut words = text.split_whitespace();
    let (sha, size, mtime) = (words.next()?, words.next()?, words.next()?);
    if !is_sha256(sha) || words.next().is_some() {
        return None;
    }
    Some((size.parse().ok()?, mtime.parse().ok()?))
}

/// The stamp was written for this very file: nobody has put another there since.
fn stamp_fits(stamp: &Path, file: &fs::Metadata) -> bool {
    read_stamp(stamp) == Some((file.len(), mtime_nanos(file)))
}

fn mtime_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// Where the download of `path` is written until it is complete.
fn part_of(path: &Path) -> PathBuf {
    path.with_extension(format!(
        "{}.part",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ))
}

/// Delete the folders in `dir` that an unpack of a stopped process left
/// (`.<name>.part-<pid>`, [`unpack_zip`]), untouched for a day.
fn sweep_unpacks(dir: &Path, now: SystemTime) -> Vec<PathBuf> {
    let ours = |name: &str| {
        name.starts_with('.')
            && name
                .rsplit_once(".part-")
                .is_some_and(|(n, pid)| n.len() > 1 && is_number(pid))
    };
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| ours(&e.file_name().to_string_lossy()))
        .filter(|e| {
            e.metadata()
                .is_ok_and(|m| m.is_dir() && untouched_for(&m, STALE_PART, now))
        })
        .map(|e| e.path())
        .filter(|p| fs::remove_dir_all(p).is_ok())
        .collect()
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// sha256 of a file, lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::io(path, e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

impl ModelStore {
    pub fn new(opts: StoreOptions, manifest: Manifest) -> Self {
        Self { opts, manifest }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn options(&self) -> &StoreOptions {
        &self.opts
    }

    /// Path of a manifest file inside the store (whether or not it exists).
    pub fn store_path(&self, file: &ModelFile) -> PathBuf {
        self.opts.root.join(&file.path)
    }

    /// Where the override directory may hold `file`: the store's layout, the upstream
    /// repo layout, the bare upstream name, the release asset name and the flat name.
    fn override_candidates(&self, file: &ModelFile) -> Vec<PathBuf> {
        let Some(dir) = &self.opts.override_dir else {
            return Vec::new();
        };
        let mut out = vec![dir.join(&file.path), dir.join(&file.source.path)];
        if let Some(name) = Path::new(&file.source.path).file_name() {
            out.push(dir.join(name));
        }
        for url in file.mirrors.iter().chain(std::iter::once(&file.url)) {
            if let Some(name) = url.rsplit('/').next().filter(|n| !n.is_empty()) {
                out.push(dir.join(name));
            }
        }
        if let Some(name) = flat_name(&file.id) {
            out.push(dir.join(name));
        }
        out.dedup();
        out
    }

    /// The local copy of `id` if there is one, without hashing or downloading:
    /// an override-directory file, or a store file of the manifest's size.
    pub fn locate(&self, id: &str) -> Option<PathBuf> {
        let file = self.manifest.get(id)?;
        if let Some(found) = self
            .override_candidates(file)
            .into_iter()
            .find(|c| c.is_file())
        {
            return Some(found);
        }
        if let Some(dir) = self.unpacked_dir(file) {
            return Some(dir);
        }
        let path = self.store_path(file);
        fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file() && m.len() == file.size)
            .map(|_| path)
    }

    /// For a package entry (`unpack_to`): its unpacked directory, when the unpack of
    /// exactly the manifest's bytes completed (stamp `.unpacked` = its sha256).
    fn unpacked_dir(&self, file: &ModelFile) -> Option<PathBuf> {
        let dir = self.opts.root.join(file.unpack_to.as_deref()?);
        let stamp = fs::read_to_string(dir.join(UNPACKED_STAMP)).ok()?;
        let mut lines = stamp.lines();
        if lines.next().map(str::trim) != Some(file.sha256.as_str()) {
            return None;
        }
        if lines.next().map(str::trim) != Some(UNPACK_LAYOUT) {
            // Unpacked before the archive's top folder was stripped: move it up.
            flatten_unpacked(&dir, &file.sha256);
        }
        Some(dir)
    }

    /// What of the store this build's manifest does not name (a model a later release
    /// replaced or dropped), for [`ModelStore::prune`]: see [`Unreferenced`].
    ///
    /// Not looked at: what a manifest entry names (its file, its `.verified` stamp, its
    /// package directory), hidden names, partial downloads
    /// ([`ModelStore::sweep_partials`]), links, and the override directories
    /// (`MOKURO_MODELS_DIR` and the like), which are the owner's.
    pub fn unreferenced(&self) -> Unreferenced {
        let mut out = Unreferenced::default();
        let mut keep_files: std::collections::HashSet<PathBuf> = Default::default();
        for f in &self.manifest.files {
            let p = self.store_path(f);
            keep_files.insert(stamp_of(&p));
            keep_files.insert(p);
        }
        self.walk(&mut |path, meta| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.ends_with(".part") || keep_files.contains(path) {
                return false;
            }
            if meta.is_dir() {
                let package = fs::read_to_string(path.join(UNPACKED_STAMP))
                    .is_ok_and(|t| t.lines().next().is_some_and(|l| is_sha256(l.trim())));
                if package {
                    out.files.push(path.to_path_buf());
                }
                return !package;
            }
            let ours = match name.strip_suffix(".verified") {
                // A stamp goes with its file; one without a file is of no use.
                Some(of) => match fs::symlink_metadata(path.with_file_name(of)) {
                    Ok(m) => m.is_file() && stamp_fits(path, &m),
                    Err(e) => {
                        e.kind() == std::io::ErrorKind::NotFound && read_stamp(path).is_some()
                    }
                },
                None => stamp_fits(&stamp_of(path), meta),
            };
            if ours {
                out.files.push(path.to_path_buf());
            } else {
                out.unknown.push(path.to_path_buf());
            }
            false
        });
        out.files.sort();
        out.unknown.sort();
        out
    }

    /// Visit what is in the store outside the package directories the manifest names and
    /// the override directories; no links, no hidden names. `visit` returns whether to
    /// look into a directory.
    fn walk(&self, visit: &mut dyn FnMut(&Path, &fs::Metadata) -> bool) {
        let root = &self.opts.root;
        let mut skip: Vec<PathBuf> = Vec::new();
        for f in &self.manifest.files {
            skip.extend(f.unpack_to.as_ref().map(|u| root.join(u)));
        }
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let overrides: Vec<PathBuf> = [
            self.opts.override_dir.clone(),
            torch_override_dir(),
            vulkan_override_dir(),
        ]
        .into_iter()
        .flatten()
        .map(|d| real(&d))
        .collect();
        if overrides.iter().any(|o| real(root).starts_with(o)) {
            return;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = e.path();
                // Not through links: `DirEntry::metadata` does not follow them.
                let Ok(meta) = e.metadata() else { continue };
                if e.file_name().to_string_lossy().starts_with('.')
                    || !(meta.is_dir() || meta.is_file())
                    || skip.iter().any(|k| path.starts_with(k))
                    || (meta.is_dir() && overrides.contains(&real(&path)))
                {
                    continue;
                }
                if visit(&path, &meta) && meta.is_dir() {
                    stack.push(path);
                }
            }
        }
    }

    /// Delete the [`Unreferenced::files`], and the directories that leaves empty. Returns
    /// what was removed. At a start, before anything loads a model: nothing running then
    /// needs them.
    pub fn prune(&self) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        for p in self.unreferenced().files {
            let r = if p.is_dir() {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
            match r {
                Ok(()) => {
                    // Up to the store, as far as nothing else is in them.
                    let mut dir = p.parent();
                    while let Some(d) = dir.filter(|d| *d != self.opts.root) {
                        if fs::remove_dir(d).is_err() {
                            break;
                        }
                        dir = d.parent();
                    }
                    removed.push(p);
                }
                // Another process pruned it first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(path = %p.display(), "could not remove an old model file: {e}"),
            }
        }
        removed
    }

    /// Delete the partial downloads and unpacks nothing goes on from: a `.part` whose
    /// file this manifest does not name, untouched for a day; one it does name (a
    /// download goes on from it), for two weeks; the unpack folder of a stopped process,
    /// for a day. By age, since another process may be downloading. Only in the folders
    /// the store writes to: those this manifest names, and those with something stamped
    /// in them (so before [`ModelStore::prune`], which takes the stamps away). Returns
    /// what was removed.
    pub fn sweep_partials(&self, now: SystemTime) -> Vec<PathBuf> {
        let current: std::collections::HashSet<PathBuf> = self
            .manifest
            .files
            .iter()
            .map(|f| part_of(&self.store_path(f)))
            .collect();
        // The kinds of files the store downloads.
        let kinds: std::collections::HashSet<&str> = self
            .manifest
            .files
            .iter()
            .filter_map(|f| Path::new(&f.path).extension()?.to_str())
            .collect();
        let mut old = Vec::new();
        let mut dirs: std::collections::HashSet<PathBuf> = Default::default();
        for f in &self.manifest.files {
            dirs.extend(self.store_path(f).parent().map(Path::to_path_buf));
            let to = f.unpack_to.as_ref().map(|u| self.opts.root.join(u));
            dirs.extend(to.and_then(|d| Some(d.parent()?.to_path_buf())));
        }
        self.walk(&mut |path, meta| {
            let stamped = if meta.is_dir() {
                path.join(UNPACKED_STAMP).is_file()
            } else {
                stamp_fits(&stamp_of(path), meta)
            };
            if stamped {
                dirs.extend(path.parent().map(Path::to_path_buf));
            }
            meta.is_dir()
        });
        self.walk(&mut |path, meta| {
            if meta.is_dir() {
                return true;
            }
            let ours = path
                .to_str()
                .and_then(|p| p.strip_suffix(".part"))
                .and_then(|p| Path::new(p).extension()?.to_str())
                .is_some_and(|k| kinds.contains(k));
            let keep = if current.contains(path) {
                RESUME_FOR
            } else {
                STALE_PART
            };
            let here = path.parent().is_some_and(|d| dirs.contains(d));
            if ours && here && untouched_for(meta, keep, now) {
                old.push(path.to_path_buf());
            }
            false
        });
        let mut removed: Vec<PathBuf> = old
            .into_iter()
            .filter(|p| fs::remove_file(p).is_ok())
            .collect();
        for d in dirs {
            removed.extend(sweep_unpacks(&d, now));
        }
        removed.sort();
        removed
    }

    /// Whether missing files may be fetched (the `download` feature and
    /// `MOKURO_MODELS_DOWNLOAD`).
    pub fn can_download(&self) -> bool {
        self.opts.download && cfg!(feature = "download")
    }

    /// Hash the local copy of `id` against the manifest (`models verify`): `None`
    /// when there is no local copy. An unpacked package (`unpack_to`) has no archive
    /// left to hash: its archive was checked before the unpack, and the directory
    /// counts only while its `.unpacked` stamp names the manifest's sha256 (which
    /// [`ModelStore::locate`] already requires).
    pub fn verify(&self, id: &str) -> Result<Option<(PathBuf, bool)>> {
        let Some(path) = self.locate(id) else {
            return Ok(None);
        };
        let file = self.manifest.get(id).ok_or_else(|| Error::Model {
            id: id.into(),
            msg: "not in the manifest".into(),
        })?;
        let ok = if path.is_dir() {
            self.unpacked_dir(file).as_deref() == Some(path.as_path())
        } else {
            sha256_file(&path)? == file.sha256
        };
        Ok(Some((path, ok)))
    }

    /// Local path of `id`, downloading it if needed and allowed. A package entry
    /// (`unpack_to`) resolves to its unpacked directory: the downloaded zip is verified,
    /// unpacked and deleted (one copy on disk).
    pub fn ensure(&self, id: &str) -> Result<Resolved> {
        let file = self.manifest.get(id).ok_or_else(|| Error::Model {
            id: id.into(),
            msg: "not in the manifest".into(),
        })?;
        if file.unpack_to.is_some() {
            return self.ensure_unpacked(file);
        }
        for candidate in self.override_candidates(file) {
            if candidate.is_file() {
                let verified = override_verified(&candidate, &file.sha256)?;
                if !verified {
                    warn!(id, path = %candidate.display(), "model file from the override directory does not match the manifest");
                }
                return Ok(Resolved {
                    path: candidate,
                    verified,
                });
            }
        }
        let path = self.store_path(file);
        if path.is_file() {
            if self.is_verified(file, &path)? {
                return Ok(Resolved {
                    path,
                    verified: true,
                });
            }
            warn!(id, path = %path.display(), "stored model file fails verification; fetching it again");
        }
        if !self.opts.download {
            return Err(Error::Model {
                id: id.into(),
                msg: format!(
                    "missing from {} and downloading is disabled; fetch {}",
                    path.display(),
                    file.url
                ),
            });
        }
        self.fetch(file, &path)?;
        Ok(Resolved {
            path,
            verified: true,
        })
    }

    fn ensure_unpacked(&self, file: &ModelFile) -> Result<Resolved> {
        if let Some(dir) = self.unpacked_dir(file) {
            return Ok(Resolved {
                path: dir,
                verified: true,
            });
        }
        // An override directory's zip is used as it is (the runtime unpacks it).
        for candidate in self.override_candidates(file) {
            if candidate.is_file() {
                let verified = override_verified(&candidate, &file.sha256)?;
                return Ok(Resolved {
                    path: candidate,
                    verified,
                });
            }
        }
        let zip = self.store_path(file);
        let have = zip.is_file() && self.is_verified(file, &zip)?;
        if !have {
            if !self.opts.download {
                return Err(Error::Model {
                    id: file.id.clone(),
                    msg: format!(
                        "missing from {} and downloading is disabled; fetch {}",
                        zip.display(),
                        file.url
                    ),
                });
            }
            self.fetch(file, &zip)?;
        }
        let rel = file.unpack_to.as_deref().unwrap_or_default();
        let dir = self.opts.root.join(rel);
        unpack_zip(&zip, &dir, &file.sha256).map_err(|msg| Error::Model {
            id: file.id.clone(),
            msg,
        })?;
        let _ = fs::remove_file(&zip);
        let _ = fs::remove_file(stamp_of(&zip));
        info!(id = %file.id, dir = %dir.display(), "package unpacked");
        Ok(Resolved {
            path: dir,
            verified: true,
        })
    }

    /// Size + sha256 check, remembered in a `<file>.verified` stamp (size, mtime) so
    /// multi-gigabyte files are hashed once.
    fn is_verified(&self, file: &ModelFile, path: &Path) -> Result<bool> {
        let meta = fs::metadata(path).map_err(|e| Error::io(path, e))?;
        if meta.len() != file.size {
            return Ok(false);
        }
        let mtime = mtime_nanos(&meta);
        let stamp_path = stamp_of(path);
        let stamp = format!("{} {} {}", file.sha256, meta.len(), mtime);
        if fs::read_to_string(&stamp_path).is_ok_and(|s| s.trim() == stamp) {
            return Ok(true);
        }
        let ok = sha256_file(path)? == file.sha256;
        if ok {
            let _ = fs::write(&stamp_path, &stamp);
        }
        Ok(ok)
    }

    fn fetch(&self, file: &ModelFile, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let part = part_of(path);
        let mut errors: Vec<String> = Vec::new();
        for url in file.mirrors.iter().chain(std::iter::once(&file.url)) {
            info!(id = %file.id, %url, size = file.size, "downloading model file");
            match fetch_to(url, &part, file.size) {
                Ok(()) => {
                    let got = sha256_file(&part)?;
                    if got != file.sha256 {
                        let _ = fs::remove_file(&part);
                        errors.push(format!("{url}: sha256 {got} != {}", file.sha256));
                        continue;
                    }
                    fs::rename(&part, path).map_err(|e| Error::io(path, e))?;
                    let _ = self.is_verified(file, path);
                    info!(id = %file.id, path = %path.display(), "model file installed");
                    return Ok(());
                }
                Err(e) => errors.push(format!("{url}: {e}")),
            }
        }
        Err(Error::Model {
            id: file.id.clone(),
            msg: format!("download failed: {}", errors.join("; ")),
        })
    }
}

/// sha256 checks of override-directory files, remembered for the process by
/// (path, size, mtime): the override is never written to, and multi-gigabyte
/// exports should be hashed once, not at every session open.
fn override_verified(path: &Path, sha256: &str) -> Result<bool> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, u64, u128, String);
    static SEEN: OnceLock<Mutex<HashMap<Key, bool>>> = OnceLock::new();
    let meta = fs::metadata(path).map_err(|e| Error::io(path, e))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = (path.to_path_buf(), meta.len(), mtime, sha256.to_string());
    let seen = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&ok) = seen.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Ok(ok);
    }
    let ok = sha256_file(path)? == sha256;
    seen.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, ok);
    Ok(ok)
}

/// The stamp an unpacked package directory carries: the sha256 of the zip it came from.
pub const UNPACKED_STAMP: &str = ".unpacked";
/// The stamp's second line: the layout of the unpack. `2`: the archive's one top folder
/// (`<role>/`, which `unpack_to` already names) stripped, so `data/aotinductor/` sits
/// right in `unpack_to`. A stamp without it is a 1 (`<role>/<role>/data/...`).
const UNPACK_LAYOUT: &str = "layout 2";

fn stamp_text(sha256: &str) -> String {
    format!("{sha256}\n{UNPACK_LAYOUT}\n")
}

/// The single top folder every entry of `names` sits in, when there is one and it is
/// not the package's own `data/` (strip it).
fn common_top<'a>(names: impl Iterator<Item = &'a Path>) -> Option<std::ffi::OsString> {
    let mut top: Option<std::ffi::OsString> = None;
    let mut nested = false;
    for n in names {
        let mut c = n.components();
        let first = c.next()?.as_os_str().to_owned();
        nested |= c.next().is_some();
        match &top {
            None => top = Some(first),
            Some(t) if *t == first => {}
            Some(_) => return None,
        }
    }
    top.filter(|t| nested && t != "data")
}

/// A layout-1 unpack (`<dir>/<role>/data/...`) moved to layout 2 in place; the stamp is
/// rewritten last. Best effort: a failure leaves the old layout, which still loads on
/// Linux and macOS.
fn flatten_unpacked(dir: &Path, sha256: &str) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    let subdirs: Vec<&PathBuf> = entries
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n != UNPACKED_STAMP))
        .collect();
    let [inner] = subdirs.as_slice() else { return };
    if !inner.is_dir() || dir.join("data").exists() {
        return;
    }
    let moved = (|| -> std::io::Result<()> {
        for e in fs::read_dir(inner)?.flatten() {
            fs::rename(e.path(), dir.join(e.file_name()))?;
        }
        fs::remove_dir(inner)
    })();
    if moved.is_ok() {
        let _ = fs::write(dir.join(UNPACKED_STAMP), stamp_text(sha256));
    }
}

/// Unpacks `zip` into `dest` (replacing what is there): into a sibling temp directory
/// first (zip-slip checked), then renamed; the stamp is written last.
fn unpack_zip(zip: &Path, dest: &Path, sha256: &str) -> std::result::Result<(), String> {
    let parent = dest.parent().ok_or("no parent directory")?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    sweep_unpacks(parent, SystemTime::now());
    let tmp = parent.join(format!(".{name}.part-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        let f = File::open(zip).map_err(|e| format!("{}: {e}", zip.display()))?;
        let mut archive = zip::ZipArchive::new(f).map_err(|e| format!("{}: {e}", zip.display()))?;
        // A `.pt2` holds one top folder named after its role, which `dest` already is.
        let names: Vec<PathBuf> = (0..archive.len())
            .map(|i| {
                let e = archive.by_index_raw(i).map_err(|e| e.to_string())?;
                e.enclosed_name().ok_or_else(|| {
                    format!(
                        "unsafe entry {:?} in {}",
                        String::from_utf8_lossy(e.name_raw()),
                        zip.display()
                    )
                })
            })
            .collect::<std::result::Result<_, _>>()?;
        let top = common_top(names.iter().map(PathBuf::as_path));
        for (i, rel) in names.iter().enumerate() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let rel = match &top {
                Some(t) => rel.strip_prefix(t).unwrap_or(rel),
                None => rel.as_path(),
            };
            if rel.as_os_str().is_empty() {
                continue;
            }
            let out = tmp.join(rel);
            if entry.is_dir() {
                fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(p) = out.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            let mut w = File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            std::io::copy(&mut entry, &mut w).map_err(|e| format!("{}: {e}", out.display()))?;
        }
        fs::write(tmp.join(UNPACKED_STAMP), stamp_text(sha256)).map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(dest);
        fs::rename(&tmp, dest).map_err(|e| format!("{}: {e}", dest.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

fn stamp_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".verified");
    PathBuf::from(s)
}

/// Fetch `url` into `part`, resuming a previous partial download when the server
/// honours `Range`.
fn fetch_to(url: &str, part: &Path, expected: u64) -> Result<()> {
    if let Some(local) = url.strip_prefix("file://") {
        let src = Path::new(local);
        fs::copy(src, part).map_err(|e| Error::io(src, e))?;
        return Ok(());
    }
    download(url, part, expected)
}

#[cfg(feature = "download")]
fn download(url: &str, part: &Path, expected: u64) -> Result<()> {
    download_in_slices(url, part, expected, std::time::Duration::from_secs(120))
}

/// Requests in a row that may end without adding a byte before the download fails.
#[cfg(feature = "download")]
const STALLED_REQUESTS: u32 = 4;

/// Downloads `url` into `part` as a series of requests, each allowed `slice` of body
/// time (ureq has no idle timeout, only a total one). A request that times out or drops
/// part-way is followed by a `Range` request for the rest, so a slow link still finishes
/// a multi-gigabyte file; the download fails only after [`STALLED_REQUESTS`] requests
/// in a row add nothing (a dead link, or a server that ignores `Range`).
#[cfg(feature = "download")]
fn download_in_slices(
    url: &str,
    part: &Path,
    expected: u64,
    slice: std::time::Duration,
) -> Result<()> {
    use std::time::{Duration, Instant};
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(slice))
        .build()
        .into();
    let err = |msg: String| Error::Download {
        url: url.to_string(),
        msg,
    };
    let name = url.rsplit('/').next().unwrap_or(url);
    let started = Instant::now();
    let mut last_report = started;
    let mut fetched: u64 = 0;
    // The most bytes on disk so far: a request that does not pass it made no progress.
    let mut best = fs::metadata(part)
        .map(|m| m.len())
        .unwrap_or(0)
        .min(expected);
    let mut stalled = 0;
    loop {
        let have = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        let have = if have >= expected { 0 } else { have };
        let mut req = agent.get(url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let ended: std::result::Result<u64, String> = (|| {
            let resp = req.call().map_err(|e| e.to_string())?;
            let resumed = resp.status().as_u16() == 206;
            let mut out = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(resumed)
                .truncate(!resumed)
                .open(part)
                .map_err(|e| format!("{}: {e}", part.display()))?;
            let mut got: u64 = if resumed { have } else { 0 };
            let mut body = resp.into_body();
            let mut reader = body.as_reader();
            let mut buf = vec![0u8; 1 << 16];
            let read = loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => n,
                    Err(e) => break Err(e.to_string()),
                };
                out.write_all(&buf[..n])
                    .map_err(|e| format!("{}: {e}", part.display()))?;
                got += n as u64;
                fetched += n as u64;
                // Progress for the log: a multi-gigabyte model takes minutes.
                if last_report.elapsed() >= Duration::from_secs(5) {
                    last_report = Instant::now();
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    // MB as the setup page counts them (1024 x 1024 bytes): the
                    // installer reads this line back into the page's progress.
                    const MIB: u64 = 1024 * 1024;
                    info!(
                        "downloading {name}: {} / {} MB ({:.0}%), {:.1} MB/s",
                        got / MIB,
                        expected / MIB,
                        100.0 * got as f64 / expected.max(1) as f64,
                        fetched as f64 / MIB as f64 / secs
                    );
                }
            };
            out.sync_all()
                .map_err(|e| format!("{}: {e}", part.display()))?;
            match read {
                Ok(()) if got >= expected => Ok(got),
                Ok(()) => Err(format!("connection closed at {got} of {expected} bytes")),
                Err(e) => Err(format!("{e} at {got} of {expected} bytes")),
            }
        })();
        let on_disk = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        let why = match ended {
            Ok(_) => return Ok(()),
            Err(why) => why,
        };
        if on_disk > best {
            best = on_disk;
            stalled = 0;
        } else {
            stalled += 1;
            if stalled >= STALLED_REQUESTS {
                return Err(err(why));
            }
        }
        warn!("downloading {name}: {why}; continuing from byte {on_disk}");
        std::thread::sleep(Duration::from_secs(u64::from(stalled.min(5))));
    }
}

#[cfg(not(feature = "download"))]
fn download(url: &str, _part: &Path, _expected: u64) -> Result<()> {
    Err(Error::Download {
        url: url.to_string(),
        msg: "this build has no downloader (feature `download`)".into(),
    })
}

/// The three PP-OCR manga files, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PpocrFiles {
    pub detector: PathBuf,
    pub recognizer: PathBuf,
    pub dictionary: PathBuf,
    /// Every file matches the pinned manifest entry: the sidecar may claim the
    /// upstream revision.
    pub pinned: bool,
}

impl ModelStore {
    /// Resolve (and if needed fetch) the PP-OCR manga detector, recognizer and dictionary.
    pub fn ppocr(&self) -> Result<PpocrFiles> {
        let det = self.ensure(PPOCR_DETECTOR)?;
        let rec = self.ensure(PPOCR_RECOGNIZER)?;
        let dict = self.ensure(PPOCR_DICTIONARY)?;
        Ok(PpocrFiles {
            pinned: det.verified && rec.verified && dict.verified,
            detector: det.path,
            recognizer: rec.path,
            dictionary: dict.path,
        })
    }
}

// ---------------------------------------------------------------------------
// libtorch (AOTInductor) packages, docs/rust-port/TORCH-BACKEND.md

/// Torch packages live under `<storage>/models/torch/<engine>/<precision>/<target>/`.
pub const TORCH_DIR: &str = "torch";
/// Dev/test override: a directory laid out like `<storage>/models/torch/`, searched
/// before the store (files there are used as they are).
pub const TORCH_MODELS_DIR_ENV: &str = "MOKURO_TORCH_MODELS_DIR";
/// The graphs of one package, each the `.pt2` zip AOTInductor writes or that zip
/// unpacked into a directory of the same name (loaded in place, nothing extracted).
pub const TORCH_GRAPHS: [&str; 3] = ["vision.pt2", "prefill.pt2", "step.pt2"];

/// The graphs of one engine's package (docs/rust-port/TEXTBOX-GPU.md §8): hayai's and
/// paddle's [`TORCH_GRAPHS`], nar-small's one `model.pt2`, charspot-small's `dense.pt2`
/// and `tail.pt2`, AnimeText's one `detector.pt2`. Any other engine has the three.
pub fn torch_graphs(engine: &str) -> &'static [&'static str] {
    match engine {
        "nar-small" => &["model.pt2"],
        "charspot-small" => &["dense.pt2", "tail.pt2"],
        "animetext-blocks" => &["detector.pt2"],
        _ => &TORCH_GRAPHS,
    }
}

/// `tools/torch_export`'s `torch-models.json` of the release this build uses (the
/// compiled libtorch packages and their shared weights), compiled in like
/// [`crate::models_release`]. Refresh it with each `torch-models-*` release.
const TORCH_MODELS_JSON: &str = include_str!("torch_models.json");

#[derive(Deserialize)]
struct TorchRelease {
    release: String,
    files: Vec<TorchReleaseFile>,
}

#[derive(Deserialize)]
struct TorchReleaseFile {
    engine: String,
    file: String,
    url: String,
    size: u64,
    sha256: String,
    #[serde(default)]
    licence: String,
    #[serde(default)]
    sources: Vec<TorchReleaseSource>,
    #[serde(default)]
    role: String,
    #[serde(default)]
    precision: Option<String>,
    id: String,
    path: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    unpack_to: Option<String>,
    #[serde(default)]
    requires: Vec<String>,
}

#[derive(Deserialize)]
struct TorchReleaseSource {
    repo: String,
    revision: String,
}

fn torch_release() -> Option<TorchRelease> {
    serde_json::from_str(TORCH_MODELS_JSON).ok()
}

/// The torch package release this build fetches from (`torch-models-v1`), for the
/// sidecars' `ocr_engine.weights` provenance.
pub fn torch_release_name() -> String {
    torch_release().map_or_else(|| "unknown".into(), |r| r.release)
}

/// The release of the text-box engines' libtorch packages (weightless graphs that bind
/// the authors' weights, fetched from the authors' repos as host files).
#[cfg(feature = "nc-models")]
pub const TEXTBOX_TORCH_RELEASE: &str = "textbox-torch-v1";

/// `tools/torch_export`'s manifest of [`TEXTBOX_TORCH_RELEASE`], with the
/// `torch_models.json` schema. Its rows carry no `requires`: the weights are the base
/// manifest's host files.
#[cfg(feature = "nc-models")]
const TEXTBOX_TORCH_MODELS_JSON: &str = include_str!("textbox_torch_models.json");

/// The engines whose packages come from [`TEXTBOX_TORCH_RELEASE`].
#[cfg(feature = "nc-models")]
const TEXTBOX_TORCH_ENGINES: [&str; 2] = ["nar-small", "charspot-small"];

/// The release of AnimeText's libtorch packages (`detector.pt2`, weightless graphs that
/// bind the mirrored ONNX file's initializers): AGPL-3.0 compiled Ultralytics code, kept
/// apart from every other release and used only by `gpl-models` builds.
#[cfg(feature = "gpl-models")]
pub const DETECTOR_TORCH_RELEASE: &str = "detector-torch-v1";

/// `tools/torch_export`'s manifest of [`DETECTOR_TORCH_RELEASE`], with the
/// `torch_models.json` schema. Its rows carry no `requires`: the weights are the ONNX
/// file of the CPU route (`animetext/yolo12x`).
#[cfg(feature = "gpl-models")]
const DETECTOR_TORCH_MODELS_JSON: &str = include_str!("detector_torch_models.json");

/// The engines whose packages come from [`DETECTOR_TORCH_RELEASE`].
#[cfg(feature = "gpl-models")]
const DETECTOR_TORCH_ENGINES: [&str; 1] = ["animetext-blocks"];

/// The torch package release `engine`'s packages come from, for provenance: the
/// text-box release for the text-box engines, the detector release for AnimeText,
/// [`torch_release_name`] for the others.
pub fn torch_release_name_for(engine: &str) -> String {
    #[cfg(feature = "nc-models")]
    if TEXTBOX_TORCH_ENGINES.contains(&engine) {
        // The pinned test keeps the compiled-in manifest loading and naming this release.
        return serde_json::from_str::<TorchRelease>(TEXTBOX_TORCH_MODELS_JSON)
            .map_or_else(|_| TEXTBOX_TORCH_RELEASE.into(), |r| r.release);
    }
    #[cfg(feature = "gpl-models")]
    if DETECTOR_TORCH_ENGINES.contains(&engine) {
        return serde_json::from_str::<TorchRelease>(DETECTOR_TORCH_MODELS_JSON)
            .map_or_else(|_| "unknown".into(), |r| r.release);
    }
    // Without the features there are no such packages: every engine is the base release's.
    #[cfg(not(any(feature = "nc-models", feature = "gpl-models")))]
    let _ = engine;
    torch_release_name()
}

/// A mirror of the `models-v1` release (and the PP-OCR files under their release
/// names), tried first: a base URL, or a directory holding the release assets under
/// their flat names (air-gapped hosts, an offline package).
pub const MODELS_MIRROR_ENV: &str = "MOKURO_MODELS_MIRROR";

/// `[<MOKURO_MODELS_MIRROR>/<file>]`, or nothing when the variable is unset.
fn local_mirror(file: &str) -> Vec<String> {
    std::env::var(MODELS_MIRROR_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            let v = v.trim().trim_end_matches('/').to_string();
            let base = if v.contains("://") {
                v
            } else {
                format!("file://{}", expand_home(Path::new(&v)).display())
            };
            vec![format!("{base}/{file}")]
        })
        .unwrap_or_default()
}

/// A mirror of the torch package release, tried before GitHub: a base URL, or a
/// directory holding the release assets under their flat names (air-gapped hosts,
/// a local copy of the release, tests).
pub const TORCH_MIRROR_ENV: &str = "MOKURO_TORCH_MODELS_MIRROR";

/// The compiled packages as manifest entries (id = store path). None when the
/// compiled-in release does not load (a broken build: a test keeps it loading), logged.
fn torch_release_files() -> Vec<ModelFile> {
    torch_release_files_from(TORCH_MODELS_JSON).unwrap_or_else(|e| {
        tracing::error!("the compiled-in torch package release does not load: {e}");
        Vec::new()
    })
}

/// [`torch_release_files`] of one `torch-models.json`. Each `requires` entry names
/// another file of the release by id (as `tools/torch_export` writes it) or by its
/// flat release file name; one that names neither fails the load, so a package
/// never silently loses the weights it binds.
fn torch_release_files_from(json: &str) -> std::result::Result<Vec<ModelFile>, String> {
    release_files_from(json, TORCH_MIRROR_ENV)
}

/// The compiled-in text-box packages as manifest entries, mirrored like the torch
/// release (`MOKURO_TORCH_MODELS_MIRROR`). Empty when it does not load, logged.
#[cfg(feature = "nc-models")]
fn textbox_torch_release_files() -> Vec<ModelFile> {
    release_files_from(TEXTBOX_TORCH_MODELS_JSON, TORCH_MIRROR_ENV).unwrap_or_else(|e| {
        tracing::error!("the compiled-in text-box torch package release does not load: {e}");
        Vec::new()
    })
}

/// The compiled-in detector packages as manifest entries, mirrored like the torch
/// release (`MOKURO_TORCH_MODELS_MIRROR`). Empty when it does not load, logged.
#[cfg(feature = "gpl-models")]
fn detector_torch_release_files() -> Vec<ModelFile> {
    release_files_from(DETECTOR_TORCH_MODELS_JSON, TORCH_MIRROR_ENV).unwrap_or_else(|e| {
        tracing::error!("the compiled-in detector torch package release does not load: {e}");
        Vec::new()
    })
}

/// The files of a `tools/*` release json (`torch-models.json`, `vulkan-models.json`: the
/// same schema), with the mirror named by `mirror_env` tried first.
fn release_files_from(json: &str, mirror_env: &str) -> std::result::Result<Vec<ModelFile>, String> {
    let rel: TorchRelease =
        serde_json::from_str(json).map_err(|e| format!("{mirror_env} release json: {e}"))?;
    let mirror = std::env::var(mirror_env)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            let v = v.trim().trim_end_matches('/').to_string();
            if v.contains("://") {
                v
            } else {
                format!("file://{}", expand_home(Path::new(&v)).display())
            }
        });
    let ids: std::collections::HashSet<&str> = rel.files.iter().map(|f| f.id.as_str()).collect();
    let by_file: std::collections::HashMap<&str, &str> = rel
        .files
        .iter()
        .map(|f| (f.file.as_str(), f.id.as_str()))
        .collect();
    rel.files
        .iter()
        .map(|f| {
            let requires = f
                .requires
                .iter()
                .map(|r| {
                    if ids.contains(r.as_str()) {
                        Ok(r.clone())
                    } else if let Some(id) = by_file.get(r.as_str()) {
                        Ok(id.to_string())
                    } else {
                        Err(format!(
                            "{} requires {r}, which is not a file of the release",
                            f.id
                        ))
                    }
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let src = f.sources.first();
            Ok(ModelFile {
                engine: f.engine.clone(),
                role: f.role.clone(),
                precision: f.precision.clone(),
                part_of: None,
                id: f.id.clone(),
                path: f.path.clone(),
                url: f.url.clone(),
                mirrors: mirror.iter().map(|m| format!("{m}/{}", f.file)).collect(),
                sha256: f.sha256.clone(),
                size: f.size,
                license: if f.licence.is_empty() {
                    "Apache-2.0".into()
                } else {
                    f.licence.clone()
                },
                source: Source {
                    repo: src.map(|s| s.repo.clone()).unwrap_or_default(),
                    revision: src.map(|s| s.revision.clone()).unwrap_or_default(),
                    path: format!("{}/{}", rel.release, f.file),
                },
                target: f.target.clone(),
                unpack_to: f.unpack_to.clone(),
                requires,
            })
        })
        .collect()
}

/// Where the Vulkan pack's runtimes keep their graphs: `vulkan/<engine>/<runtime>/` and
/// the self-test goldens `vulkan/selftest/<engine>.json` (docs/rust-port/VULKAN.md §3).
pub const VULKAN_DIR: &str = "vulkan";
/// Dev/test override laid out like `<storage>/models/vulkan/`, searched before the store.
pub const VULKAN_MODELS_DIR_ENV: &str = "MOKURO_VULKAN_MODELS_DIR";
/// A mirror of the Vulkan model release (base URL or directory of the flat assets).
pub const VULKAN_MIRROR_ENV: &str = "MOKURO_VULKAN_MODELS_MIRROR";
/// `tools/vulkan_models`' release description, compiled in like `torch_models.json`.
const VULKAN_MODELS_JSON: &str = include_str!("vulkan_models.json");

/// The Vulkan model release this build fetches from (`vulkan-models-v1`).
pub fn vulkan_release_name() -> String {
    serde_json::from_str::<TorchRelease>(VULKAN_MODELS_JSON)
        .map_or_else(|_| "unknown".into(), |r| r.release)
}

fn vulkan_release_files() -> Vec<ModelFile> {
    release_files_from(VULKAN_MODELS_JSON, VULKAN_MIRROR_ENV).unwrap_or_else(|e| {
        tracing::error!("the compiled-in Vulkan model release does not load: {e}");
        Vec::new()
    })
}

/// `vulkan/<engine>/<runtime>`.
pub fn vulkan_rel(engine: &str, runtime: &str) -> String {
    format!("{VULKAN_DIR}/{engine}/{runtime}")
}

/// The manifest id of an engine's self-test goldens.
pub fn vulkan_golden_id(engine: &str) -> String {
    format!("{VULKAN_DIR}/selftest/{engine}")
}

fn vulkan_override_dir() -> Option<PathBuf> {
    std::env::var_os(VULKAN_MODELS_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(|v| expand_home(Path::new(&v)))
}

impl ModelStore {
    /// The manifest ids of `engine`'s graphs for a Vulkan runtime (empty when the release
    /// has none).
    pub fn vulkan_ids(&self, engine: &str, runtime: &str) -> Vec<String> {
        let prefix = format!("{}/", vulkan_rel(engine, runtime));
        self.manifest
            .files
            .iter()
            .filter(|f| f.id.starts_with(&prefix))
            .map(|f| f.id.clone())
            .collect()
    }

    /// The runtime's graph directory of `engine` when it is wholly here: the override
    /// directory's (any files), else the store's (every manifest file present).
    pub fn locate_vulkan(&self, engine: &str, runtime: &str) -> Option<PathBuf> {
        let rel = format!("{engine}/{runtime}");
        if let Some(o) = vulkan_override_dir() {
            let d = o.join(&rel);
            if fs::read_dir(&d).is_ok_and(|mut r| r.next().is_some()) {
                return Some(d);
            }
        }
        let ids = self.vulkan_ids(engine, runtime);
        (!ids.is_empty() && ids.iter().all(|id| self.locate(id).is_some()))
            .then(|| self.opts.root.join(vulkan_rel(engine, runtime)))
    }

    /// Whether the runtime's graphs of `engine` are here or downloadable.
    pub fn vulkan_obtainable(&self, engine: &str, runtime: &str) -> bool {
        self.locate_vulkan(engine, runtime).is_some()
            || (self.can_download() && !self.vulkan_ids(engine, runtime).is_empty())
    }

    /// The runtime's graph directory of `engine`, fetched and verified as needed.
    pub fn ensure_vulkan(&self, engine: &str, runtime: &str) -> Result<PathBuf> {
        if let Some(d) = self.locate_vulkan(engine, runtime) {
            return Ok(d);
        }
        let ids = self.vulkan_ids(engine, runtime);
        if ids.is_empty() {
            return Err(Error::Model {
                id: vulkan_rel(engine, runtime),
                msg: format!(
                    "the {} release has no {engine} graphs for {runtime}",
                    vulkan_release_name()
                ),
            });
        }
        for id in &ids {
            self.ensure(id)?;
        }
        Ok(self.opts.root.join(vulkan_rel(engine, runtime)))
    }

    /// The self-test goldens of `engine` when they are here (override directory first).
    pub fn locate_vulkan_golden(&self, engine: &str) -> Option<PathBuf> {
        if let Some(o) = vulkan_override_dir() {
            let p = o.join("selftest").join(format!("{engine}.json"));
            if p.is_file() {
                return Some(p);
            }
        }
        self.locate(&vulkan_golden_id(engine))
    }

    /// The self-test goldens of `engine` (override directory first), fetched as needed.
    pub fn ensure_vulkan_golden(&self, engine: &str) -> Result<PathBuf> {
        if let Some(o) = vulkan_override_dir() {
            let p = o.join("selftest").join(format!("{engine}.json"));
            if p.is_file() {
                return Ok(p);
            }
        }
        self.ensure(&vulkan_golden_id(engine)).map(|r| r.path)
    }
}

/// `torch/<engine>/<precision>/<target>`: a package directory relative to the store.
pub fn torch_package_rel(engine: &str, precision: &str, target: &str) -> String {
    format!("{TORCH_DIR}/{engine}/{precision}/{target}")
}

/// The manifest id (and store path) of one file of a package:
/// `torch/<engine>/<precision>/<target>/<file>`. The shared weights of GPU packages are
/// `torch/<engine>/<precision>/weights-<group>.safetensors`.
pub fn torch_manifest_id(engine: &str, precision: &str, target: &str, file: &str) -> String {
    format!("{}/{file}", torch_package_rel(engine, precision, target))
}

/// CUDA architectures `tools/torch_export` compiles for (SASS + PTX each), newest first.
pub const TORCH_CUDA_ARCHS: [u32; 6] = [120, 90, 89, 86, 80, 75];

/// Whether this machine's CPU runs the backend packs: the compiled packages of the
/// libtorch recognizers (hayai-nova, paddle-manga; [`torch_targets`]), CPU and GPU
/// alike, are built for x86-64-v3 and need AVX2 and FMA, on arm64 nothing more. Where
/// this does not hold no pack is used at all, the Vulkan pack included (by rule). The
/// ONNX Runtime engines (ppocr-manga, charspot-small, nar-small and the detectors) run
/// on any x86-64 CPU.
pub fn cpu_runs_packs() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}

/// In every refusal that comes from [`cpu_runs_packs`] not holding: a row refused so is
/// skipped (not failed) by pack choice, model downloads, the install's check and the
/// update's prefetch, as a precision refusal is.
pub const CPU_REFUSAL: &str = "cannot run on this CPU";

/// Why `engine` (a libtorch recognizer) cannot run on this machine, where
/// [`cpu_runs_packs`] does not hold: no backend pack is used there ([`cpu_pack_refusal`]),
/// whatever the card.
pub fn cpu_torch_refusal(engine: &str) -> String {
    format!(
        "{engine} {CPU_REFUSAL}: it needs AVX2 and FMA (x86-64-v3), which this CPU \
         does not have. ppocr-manga, charspot-small and nar-small run on the CPU; {engine} \
         needs a processor on another computer."
    )
}

/// Why no backend pack (cpu, CUDA, ROCm or Vulkan) is used on this machine, where
/// [`cpu_runs_packs`] does not hold: the libtorch packs' host code is compiled for
/// x86-64-v3 (the GPU packages' wrappers too, `tools/torch_export`), and the Vulkan
/// pack is not used on such a CPU either.
pub fn cpu_pack_refusal() -> String {
    format!(
        "the libtorch backend packs (cpu, CUDA, ROCm) {CPU_REFUSAL}: they need AVX2 and \
         FMA (x86-64-v3), which this CPU does not have, and the Vulkan pack is not used on \
         such a CPU either, so no pack is used, suggested or installed here. ppocr-manga, \
         charspot-small and nar-small run on the CPU without one; hayai-nova and \
         paddle-manga need a processor on another computer."
    )
}

/// The compiled-package targets that run on a device, best first. Names are
/// `tools/torch_export`'s `<os>-<backend>-<arch>` (`os` = `std::env::consts::OS`):
///
/// * CUDA (`kind` `cuda`, `arch` `sm_89`): `<os>-cuda-sm_89`, then every older
///   architecture's package (their PTX is JIT-compiled by the driver for newer cards).
/// * ROCm (`rocm`, `gfx1201`): `linux-rocm-gfx1201` only (gfx code is not portable).
/// * x86-64 CPU: fp32 `<os>-cpu-x86_64-v3` (AVX2+FMA hosts); bf16
///   `<os>-cpu-x86_64-v4bf16` (AVX-512 with AVX512_BF16).
/// * arm64 CPU: `<os>-cpu-arm64`.
pub fn torch_targets(kind: &str, arch: &str, isa: &[String], precision: &str) -> Vec<String> {
    let os = std::env::consts::OS;
    let has = |f: &str| isa.iter().any(|i| i == f);
    match kind {
        "cuda" => {
            let Some(sm) = arch.strip_prefix("sm_").and_then(|n| n.parse::<u32>().ok()) else {
                return Vec::new();
            };
            TORCH_CUDA_ARCHS
                .iter()
                .filter(|&&a| a <= sm)
                .map(|a| format!("{os}-cuda-sm_{a}"))
                .collect()
        }
        "rocm" if !arch.is_empty() => vec![format!("{os}-rocm-{arch}")],
        "cpu" => match arch {
            "x86_64" if precision == "bf16" => {
                let v4 = ["avx512f", "avx512bw", "avx512vl", "avx512dq"];
                if v4.iter().all(|f| has(f)) && has("avx512_bf16") {
                    vec![format!("{os}-cpu-x86_64-v4bf16")]
                } else {
                    Vec::new()
                }
            }
            "x86_64" if has("avx2") && has("fma") => vec![format!("{os}-cpu-x86_64-v3")],
            "aarch64" => vec![format!("{os}-cpu-arm64")],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// A package directory that has every graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorchPackage {
    pub dir: PathBuf,
    pub target: String,
}

fn torch_override_dir() -> Option<PathBuf> {
    std::env::var_os(TORCH_MODELS_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(|v| expand_home(Path::new(&v)))
}

/// A graph of a package directory: `<role>.pt2` (zip or unpacked directory), or the
/// directory the installer unpacked it to (`<role>/`).
pub fn torch_graph_path(dir: &Path, graph: &str) -> Option<PathBuf> {
    let unpacked = dir.join(graph.trim_end_matches(".pt2"));
    let has_data = |d: &Path| {
        d.join("data").is_dir()
            || fs::read_dir(d).is_ok_and(|rd| rd.flatten().any(|e| e.path().join("data").is_dir()))
    };
    if unpacked.join(UNPACKED_STAMP).is_file() || (unpacked.is_dir() && has_data(&unpacked)) {
        return Some(unpacked);
    }
    let p = dir.join(graph);
    p.exists().then_some(p)
}

/// The bytes of every regular file under `dir` (symlinks not followed), as `du
/// --apparent-size` counts them.
pub fn tree_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// Whether `dir` holds every graph of `engine`'s package ([`torch_graphs`]).
fn has_graphs(dir: &Path, engine: &str) -> bool {
    torch_graphs(engine)
        .iter()
        .all(|g| torch_graph_path(dir, g).is_some())
}

impl ModelStore {
    /// The package directory of `target` in the store (whether or not it exists).
    pub fn torch_package_dir(&self, engine: &str, precision: &str, target: &str) -> PathBuf {
        self.opts
            .root
            .join(torch_package_rel(engine, precision, target))
    }

    /// File names of the shared weights the release's package of `target` binds (its
    /// graphs' `requires`; none for CPU packages and packages not in the release).
    fn torch_bound_weights(&self, engine: &str, precision: &str, target: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .torch_manifest_graphs(engine, precision, target)
            .unwrap_or_default()
            .iter()
            .flat_map(|g| g.requires.iter())
            .filter_map(|r| self.manifest.get(r))
            .filter_map(|w| w.path.rsplit('/').next().map(str::to_string))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Whether `dir` holds a whole package: its graphs, and the shared weights
    /// the release binds to it beside it (`<engine>/<precision>/weights-*`, where the
    /// loader looks).
    fn torch_package_complete(
        &self,
        dir: &Path,
        engine: &str,
        precision: &str,
        target: &str,
    ) -> bool {
        has_graphs(dir, engine)
            && dir.parent().is_some_and(|p| {
                self.torch_bound_weights(engine, precision, target)
                    .iter()
                    .all(|w| p.join(w).is_file())
            })
    }

    /// The first of `targets` whose package is wholly on disk, the weights its graphs
    /// bind included (the override directory first, then the store). No hashing, no
    /// downloads.
    pub fn locate_torch_package(
        &self,
        engine: &str,
        precision: &str,
        targets: &[String],
    ) -> Option<TorchPackage> {
        let over = torch_override_dir();
        for t in targets {
            let rel = format!("{engine}/{precision}/{t}");
            if let Some(o) = &over
                && self.torch_package_complete(&o.join(&rel), engine, precision, t)
            {
                return Some(TorchPackage {
                    dir: o.join(&rel),
                    target: t.clone(),
                });
            }
            let dir = self.torch_package_dir(engine, precision, t);
            if self.torch_package_complete(&dir, engine, precision, t) {
                return Some(TorchPackage {
                    dir,
                    target: t.clone(),
                });
            }
        }
        None
    }

    /// The manifest entries of one package's graphs, when the manifest has all of them.
    fn torch_manifest_graphs(
        &self,
        engine: &str,
        precision: &str,
        target: &str,
    ) -> Option<Vec<&ModelFile>> {
        torch_graphs(engine)
            .iter()
            .map(|g| {
                self.manifest
                    .get(&torch_manifest_id(engine, precision, target, g))
            })
            .collect()
    }

    /// The manifest ids of one release package: its graphs and the shared weights
    /// they bind (each once), what [`ensure_torch_package`](Self::ensure_torch_package)
    /// fetches for `target`. None when the release has no such package.
    pub fn torch_package_ids(
        &self,
        engine: &str,
        precision: &str,
        target: &str,
    ) -> Option<Vec<String>> {
        let graphs = self.torch_manifest_graphs(engine, precision, target)?;
        let mut ids: Vec<String> = Vec::new();
        for g in &graphs {
            for id in std::iter::once(&g.id).chain(g.requires.iter()) {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
        Some(ids)
    }

    /// The bytes `id`'s local copy takes: the file's length, or for an unpacked package
    /// entry the sum of the files under its directory. None when it is not here.
    pub fn local_size(&self, id: &str) -> Option<(PathBuf, u64)> {
        let path = self.locate(id)?;
        let size = if path.is_dir() {
            tree_size(&path)
        } else {
            fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        };
        Some((path, size))
    }

    /// Whether a package for one of `targets` is on disk, or listed in the manifest
    /// and downloads are allowed.
    pub fn torch_package_obtainable(
        &self,
        engine: &str,
        precision: &str,
        targets: &[String],
    ) -> bool {
        self.locate_torch_package(engine, precision, targets)
            .is_some()
            || (self.can_download()
                && targets
                    .iter()
                    .any(|t| self.torch_manifest_graphs(engine, precision, t).is_some()))
    }

    /// Whether a package for one of `targets` is on disk or listed in the manifest,
    /// downloads allowed or not: the release builds `engine` for such a device.
    pub fn torch_package_known(&self, engine: &str, precision: &str, targets: &[String]) -> bool {
        self.locate_torch_package(engine, precision, targets)
            .is_some()
            || targets
                .iter()
                .any(|t| self.torch_manifest_graphs(engine, precision, t).is_some())
    }

    /// Whether the package for one of `targets` is fully here, its shared weights
    /// included (no download needed): `doctor`.
    pub fn torch_package_present(
        &self,
        engine: &str,
        precision: &str,
        targets: &[String],
    ) -> Option<TorchPackage> {
        for t in targets {
            if let Some(graphs) = self.torch_manifest_graphs(engine, precision, t) {
                let all_here = graphs.iter().all(|g| {
                    self.locate(&g.id).is_some()
                        && g.requires.iter().all(|r| self.locate(r).is_some())
                });
                if all_here {
                    return Some(TorchPackage {
                        dir: self.torch_package_dir(engine, precision, t),
                        target: t.clone(),
                    });
                }
            }
        }
        self.locate_torch_package(engine, precision, targets)
    }

    /// The package for the first of `targets` in the override directory, the manifest
    /// (fetched, verified and unpacked as needed, with exactly the shared weights its
    /// graphs bind: none for CPU packages) or the store.
    pub fn ensure_torch_package(
        &self,
        engine: &str,
        precision: &str,
        targets: &[String],
    ) -> Result<TorchPackage> {
        if let Some(o) = torch_override_dir() {
            for t in targets {
                let dir = o.join(format!("{engine}/{precision}/{t}"));
                if self.torch_package_complete(&dir, engine, precision, t) {
                    return Ok(TorchPackage {
                        dir,
                        target: t.clone(),
                    });
                }
            }
        }
        // A release package already on disk for any of the targets (what
        // `torch_package_present` reports) before downloading the first one.
        let here = |t: &String| {
            self.torch_package_ids(engine, precision, t)
                .is_some_and(|ids| ids.iter().all(|id| self.locate(id).is_some()))
        };
        let order = targets
            .iter()
            .filter(|t| here(t))
            .chain(targets.iter().filter(|t| !here(t)));
        for t in order {
            let Some(graphs) = self.torch_manifest_graphs(engine, precision, t) else {
                continue;
            };
            let mut ids: Vec<&str> = Vec::new();
            for g in &graphs {
                ids.push(&g.id);
                ids.extend(g.requires.iter().map(String::as_str));
            }
            ids.dedup();
            for id in ids {
                self.ensure(id)?;
            }
            return Ok(TorchPackage {
                dir: self.torch_package_dir(engine, precision, t),
                target: t.clone(),
            });
        }
        if let Some(p) = self.locate_torch_package(engine, precision, targets) {
            return Ok(p);
        }
        Err(Error::Model {
            id: format!("{TORCH_DIR}/{engine}/{precision}"),
            msg: format!(
                "no compiled {engine} {precision} package for this device (looked for {}) in {} or the {} release",
                targets.join(", "),
                self.opts.root.join(TORCH_DIR).display(),
                torch_release_name_for(engine)
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    /// Round 3, item 4: the pack refusal (what a hand-picked variant gets on a CPU
    /// without AVX2 and FMA) says where hayai-nova and paddle-manga can run, and names
    /// no GPU.
    #[test]
    fn the_pack_refusal_says_where_the_libtorch_engines_run() {
        let s = super::cpu_pack_refusal();
        assert!(s.contains(super::CPU_REFUSAL), "{s}");
        assert!(
            s.contains("hayai-nova and paddle-manga need a processor on another computer"),
            "{s}"
        );
        assert!(!s.contains("GPU"), "{s}");
    }

    use super::*;

    fn tiny_manifest(src: &Path) -> Manifest {
        let bytes = fs::read(src).unwrap();
        let sha = hex::encode(Sha256::digest(&bytes));
        Manifest {
            files: vec![ModelFile {
                engine: "t".into(),
                role: "test".into(),
                precision: None,
                part_of: None,
                id: "t/one".into(),
                path: "t/one.bin".into(),
                url: format!("file://{}", src.display()),
                mirrors: vec!["file:///nonexistent/mirror.bin".into()],
                sha256: sha,
                size: bytes.len() as u64,
                license: "MIT".into(),
                source: Source {
                    repo: "x/y".into(),
                    revision: "r".into(),
                    path: "dir/one.bin".into(),
                },
                target: None,
                unpack_to: None,
                requires: Vec::new(),
            }],
        }
    }

    #[test]
    fn packages_unpack_once_and_keep_no_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("vision.pt2");
        {
            let f = File::create(&src).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let o = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            z.add_directory("vision/", o).unwrap();
            z.start_file("vision/data/aotinductor/model/m.so", o)
                .unwrap();
            z.write_all(b"so").unwrap();
            z.finish().unwrap();
        }
        let bytes = fs::read(&src).unwrap();
        let mut m = tiny_manifest(&src);
        m.files[0].id = "torch/e/fp32/linux-cpu-x86_64-v3/vision.pt2".into();
        m.files[0].path = m.files[0].id.clone();
        m.files[0].unpack_to = Some("torch/e/fp32/linux-cpu-x86_64-v3/vision/".into());
        m.files[0].mirrors.clear();
        assert_eq!(m.files[0].size, bytes.len() as u64);
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: None,
                download: true,
            },
            m,
        );
        let id = "torch/e/fp32/linux-cpu-x86_64-v3/vision.pt2";
        assert!(store.locate(id).is_none());
        let r = store.ensure(id).unwrap();
        let dir = tmp
            .path()
            .join("models/torch/e/fp32/linux-cpu-x86_64-v3/vision");
        assert_eq!(r.path, dir);
        // the archive's top `vision/` is stripped: `data/` sits right in `unpack_to`
        assert!(dir.join("data/aotinductor/model/m.so").is_file());
        assert!(!dir.join("vision").exists());
        assert!(
            !store.store_path(&store.manifest().files[0]).exists(),
            "zip removed"
        );
        assert_eq!(store.locate(id), Some(dir.clone()));
        // `models verify` counts the unpacked package (no archive is left to hash)
        assert_eq!(store.verify(id).unwrap(), Some((dir.clone(), true)));
        let pkg = dir.parent().unwrap();
        assert_eq!(torch_graph_path(pkg, "vision.pt2"), Some(dir.clone()));
        // the source is gone: a second ensure must not need it
        fs::remove_file(&src).unwrap();
        assert!(store.ensure(id).is_ok());

        // An unpack of the old layout (`vision/vision/data`, stamp without a layout line)
        // still counts, and is moved to the new layout in place.
        let sha = store.manifest().files[0].sha256.clone();
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join("vision/data/aotinductor/model")).unwrap();
        fs::write(dir.join("vision/data/aotinductor/model/m.so"), b"so").unwrap();
        fs::write(dir.join(UNPACKED_STAMP), &sha).unwrap();
        assert_eq!(store.locate(id), Some(dir.clone()));
        assert!(dir.join("data/aotinductor/model/m.so").is_file());
        assert!(!dir.join("vision").exists());
        assert_eq!(
            fs::read_to_string(dir.join(UNPACKED_STAMP)).unwrap(),
            stamp_text(&sha)
        );
    }

    /// nar-small is the r16 model: our weightless graph from our release, the author's
    /// weights and vocabulary from the author's repo at the pinned commit.
    #[cfg(feature = "nc-models")]
    #[test]
    fn nar_small_is_r16_as_a_graph_over_the_authors_weights() {
        let m = Manifest::builtin();
        let r16 = "8cc14c152ccb21da3aa88fa51a92766537c12da2";
        assert_eq!(NAR_SOURCE, ("muscgab/manga-ocr-nar-small", r16));
        let graph = m.get(NAR_MODEL).unwrap();
        let weights = m.get(NAR_WEIGHTS).unwrap();
        let vocab = m.get(NAR_VOCABULARY).unwrap();
        // The graph: our release, small (it holds no weights), bound to the weights.
        assert_eq!(
            graph.url,
            format!(
                "https://github.com/Gnathonic/mokuro-bunko/releases/download/{TEXTBOX_RELEASE}/nar-small_r16_graph.onnx"
            )
        );
        assert!(graph.size < 2_000_000, "{}", graph.size);
        assert_eq!(graph.license, "Apache-2.0");
        assert_eq!(graph.requires, [NAR_WEIGHTS]);
        assert_eq!(graph.source.revision, r16);
        // The weights and the vocabulary: the author's repo at the pin, never rehosted.
        for f in [weights, vocab] {
            assert!(
                f.url.starts_with(&format!(
                    "https://huggingface.co/muscgab/manga-ocr-nar-small/resolve/{r16}/"
                )),
                "{}",
                f.url
            );
            assert_eq!(f.license, "CC-BY-NC-SA-4.0");
            assert_eq!(f.source.revision, r16);
        }
        assert!(weights.url.ends_with("/model.safetensors"));
        assert_eq!(weights.size, 217_035_140);
        assert_eq!(
            weights.sha256,
            "bc7418e27d476f86bb5984b45974d69cf9f7623eff6b9b57012df2c8fc9920a3"
        );
        assert_eq!(weights.part_of.as_deref(), Some(NAR_MODEL));
        // The first release's 213 MB graph is no file of this build: a prune removes it.
        assert!(
            m.files
                .iter()
                .all(|f| f.path != "nar-small/mangaocr_nar_small_fp32.onnx")
        );
        // The host files under nar-small/; the GPU packages of textbox-torch-v1 (once its
        // rows are compiled in) under the torch package layout.
        for f in m.engine_files("nar-small") {
            let dir = if f.unpack_to.is_some() {
                "torch/nar-small/"
            } else {
                "nar-small/"
            };
            assert!(f.path.starts_with(dir), "{}", f.path);
            assert_eq!(f.sha256.len(), 64);
        }
        // Ids, store paths and mirror names are each unique across the manifest.
        let mut ids: Vec<&str> = m.files.iter().map(|f| f.id.as_str()).collect();
        let mut paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!((ids.len(), paths.len()), (n, n));
        let flats: Vec<&str> = TEXTBOX_FILES.iter().map(|f| f.flat).collect();
        let mut unique = flats.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), flats.len());
    }

    /// charspot-small's GPU route binds the authors' own `model.safetensors`, fetched
    /// from their repo at the pin like the ONNX file, never rehosted.
    #[cfg(feature = "nc-models")]
    #[test]
    fn charspot_weights_come_from_the_authors() {
        let m = Manifest::builtin();
        let w = m.get(CHARSPOT_WEIGHTS).unwrap();
        assert_eq!(
            (w.size, w.sha256.as_str()),
            (
                43_860_012,
                "3dec28460e10353b8a12d0e6d252bff9b892ec2d12ffb7a3d81ae02532963286"
            )
        );
        assert!(w.url.starts_with(
            "https://huggingface.co/muscgab/manga-ocr-charspot-small/resolve/72ca29202673880ca9c67b1c02c107535be4472b/"
        ));
        assert!(w.url.ends_with("/model.safetensors"), "{}", w.url);
        assert_eq!(w.path, "charspot-small/model.safetensors");
        assert_eq!(w.role, "weights");
        assert_eq!(w.license, "CC-BY-NC-SA-4.0");
        assert!(w.part_of.is_none() && w.requires.is_empty());
    }

    #[cfg(feature = "nc-models")]
    #[test]
    fn prune_removes_the_first_nar_small_graph() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = ModelStore::new(
            StoreOptions {
                root: root.clone(),
                override_dir: None,
                download: false,
            },
            Manifest::builtin(),
        );
        let touch = |rel: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
            p
        };
        let old = [
            touch("nar-small/mangaocr_nar_small_fp32.onnx"),
            stamp(&root, "nar-small/mangaocr_nar_small_fp32.onnx"),
        ];
        let kept = [
            touch("nar-small/nar_vocabulary_6817.json"),
            touch("nar-small/nar-small_r16_graph.onnx"),
            touch("nar-small/r16_model.safetensors"),
        ];
        store.prune();
        for p in &old {
            assert!(!p.exists(), "removed {}", p.display());
        }
        for p in &kept {
            assert!(p.exists(), "kept {}", p.display());
        }
    }

    /// The stamp the store writes for the file `rel` it fetched.
    fn stamp(root: &Path, rel: &str) -> PathBuf {
        let p = stamp_of(&root.join(rel));
        let m = fs::metadata(root.join(rel)).unwrap();
        let text = format!("{} {} {}", "ab".repeat(32), m.len(), mtime_nanos(&m));
        fs::write(&p, text).unwrap();
        p
    }

    /// A store at `root` with the built-in manifest, and `touch(<relative path>)`.
    fn builtin_store(root: &Path) -> (ModelStore, impl Fn(&str) -> PathBuf) {
        let store = ModelStore::new(
            StoreOptions {
                root: root.to_path_buf(),
                override_dir: None,
                download: false,
            },
            Manifest::builtin(),
        );
        let root = root.to_path_buf();
        let touch = move |rel: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
            p
        };
        (store, touch)
    }

    #[test]
    fn prune_keeps_what_the_manifest_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("models");
        let (store, touch) = builtin_store(&root);
        let m = Manifest::builtin();
        let mut keep = vec![
            touch(".lock"),
            touch("torch/.unpacked/vision-00ff/data/a.so"),
        ];
        // Every model this release names, whatever is configured.
        for f in &m.files {
            match &f.unpack_to {
                Some(u) => {
                    keep.push(touch(&format!("{u}/data/a.so")));
                    let stamp = root.join(u).join(UNPACKED_STAMP);
                    fs::write(&stamp, stamp_text(&f.sha256)).unwrap();
                    keep.push(stamp);
                }
                None => {
                    keep.push(touch(&f.path));
                    keep.push(stamp(&root, &f.path));
                }
            }
        }
        for round in 0..3 {
            let gone = [
                touch("hayai-nova_tokenizer-r0.json"),
                stamp(&root, "hayai-nova_tokenizer-r0.json"),
                touch("oldengine/m.onnx"),
                stamp(&root, "oldengine/m.onnx"),
                touch("torch/hayai-nova/fp32/linux-cpu-x86_64-v0/vision/x.so"),
            ];
            let pkg = root.join("torch/hayai-nova/fp32/linux-cpu-x86_64-v0/vision");
            fs::write(pkg.join(UNPACKED_STAMP), stamp_text(&"cd".repeat(32))).unwrap();
            assert!(store.unreferenced().size() > 5, "round {round}");
            assert_eq!(store.prune().len(), 5, "round {round}");
            for p in &gone {
                assert!(!p.exists(), "removed {}", p.display());
            }
            // the folders that leaves empty go with them
            assert!(!root.join("oldengine").exists());
            assert!(!pkg.parent().unwrap().exists());
            assert_eq!(store.unreferenced(), Unreferenced::default());
        }
        for p in &keep {
            assert!(p.exists(), "kept {}", p.display());
        }
    }

    /// What the store cannot show to be its own is named, never deleted.
    #[test]
    fn prune_leaves_what_the_store_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("models");
        let (store, touch) = builtin_store(&root);
        let theirs = [
            touch("mine/finetune.onnx"),
            touch("notes.txt"),
            touch("torch/hayai-nova/fp32/my-build/vision/data/a.so"),
        ];
        // Replaced by the owner since the store fetched it: another size.
        let swapped = touch("ppocr-old.onnx");
        let swapped_stamp = stamp(&root, "ppocr-old.onnx");
        fs::write(&swapped, b"another model").unwrap();
        // The same size, another time.
        let retimed = touch("ppocr-older.onnx");
        let retimed_stamp = stamp(&root, "ppocr-older.onnx");
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(&retimed)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("old.onnx"), b"x").unwrap();
            stamp(&outside, "old.onnx");
            std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        }
        assert_eq!(store.prune(), Vec::<PathBuf>::new());
        let mut unknown: Vec<PathBuf> = theirs.to_vec();
        unknown.extend([swapped, swapped_stamp, retimed, retimed_stamp]);
        unknown.sort();
        assert_eq!(store.unreferenced().unknown, unknown);
        for p in &unknown {
            assert!(p.exists(), "kept {}", p.display());
        }
        #[cfg(unix)]
        assert!(dir.path().join("outside/old.onnx").exists());

        // Stamped files in an override directory are the owner's too.
        let old = touch("dev/old.onnx");
        stamp(&root, "dev/old.onnx");
        let with = |d: &Path| {
            let mut opts = store.options().clone();
            opts.override_dir = Some(d.to_path_buf());
            ModelStore::new(opts, Manifest::builtin()).prune()
        };
        assert_eq!(with(&root.join("dev")), Vec::<PathBuf>::new());
        assert_eq!(with(&root), Vec::<PathBuf>::new());
        assert_eq!(with(dir.path()), Vec::<PathBuf>::new());
        assert!(old.exists());
        assert_eq!(with(&dir.path().join("elsewhere")).len(), 2);
    }

    /// Partial downloads and unpacks go by age: a day when nothing goes on from them, two
    /// weeks for a file this release still names.
    #[test]
    fn partial_downloads_and_unpacks_are_swept_by_age() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("models");
        let (store, touch) = builtin_store(&root);
        let day = Duration::from_secs(24 * 3600);
        let (now, hour) = (SystemTime::now(), Duration::from_secs(3600));
        let m = Manifest::builtin();
        let f = m.files.iter().find(|f| f.unpack_to.is_none()).unwrap();
        let current = touch(&format!("{}.part", f.path));
        assert_eq!(current, part_of(&store.store_path(f)));
        let theirs = [
            touch("movie.mkv.part"),
            touch("torch/.unpacked/a.part-1/x"),
            touch(".mine.part-two/x"),
            // the store's kinds of names, in folders it does not write to
            touch("mine/tune.onnx.part"),
            touch("mine/.vision.part-12/x.so"),
        ];
        // a folder of an earlier release: its stamped file says so
        touch("oldengine/m.onnx");
        stamp(&root, "oldengine/m.onnx");
        for _ in 0..3 {
            let gone = touch("gone-model.onnx.part");
            let unpack = touch("torch/hayai-nova/fp32/t/.vision.part-999999/x.so");
            let unpack = unpack.parent().unwrap().to_path_buf();
            let pkg = touch("torch/hayai-nova/fp32/t/step/x.so");
            let pkg = pkg.parent().unwrap().join(UNPACKED_STAMP);
            fs::write(pkg, stamp_text(&"cd".repeat(32))).unwrap();
            let retired = touch("oldengine/n.onnx.part");
            assert_eq!(store.sweep_partials(now + hour), Vec::<PathBuf>::new());
            assert_eq!(
                store.sweep_partials(now + day + hour),
                [gone.clone(), retired, unpack.clone()]
            );
            assert!(!gone.exists() && !unpack.exists());
        }
        assert!(current.exists());
        assert_eq!(store.sweep_partials(now + 14 * day + hour), [current]);
        for p in &theirs {
            assert!(p.exists(), "kept {}", p.display());
        }
    }

    #[test]
    fn common_top_strips_only_a_single_role_folder() {
        let p = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        let top = |v: &[PathBuf]| common_top(v.iter().map(PathBuf::as_path));
        assert_eq!(
            top(&p(&["vision/data/a", "vision/data/b"])),
            Some("vision".into())
        );
        assert_eq!(top(&p(&["data/a", "data/b"])), None);
        assert_eq!(top(&p(&["vision/a", "step/b"])), None);
        assert_eq!(top(&p(&["a.so"])), None);
    }

    #[test]
    fn the_torch_release_is_compiled_in() {
        let m = Manifest::builtin();
        let graphs: Vec<&ModelFile> = m.files.iter().filter(|f| f.unpack_to.is_some()).collect();
        assert!(!graphs.is_empty());
        for g in &graphs {
            assert!(g.id.starts_with("torch/") && g.id == g.path, "{}", g.id);
            assert!(g.target.is_some(), "{}", g.id);
            for r in &g.requires {
                assert!(m.get(r).is_some(), "{} requires {r}", g.id);
            }
            // The packages of textbox-torch-v1 and detector-torch-v1 bind their authors'
            // weights, host files of this manifest, and require nothing of the release.
            if torch_release_name_for(&g.engine) != torch_release_name() {
                assert!(g.requires.is_empty(), "{} requires {:?}", g.id, g.requires);
                continue;
            }
            // every package of the torch release, CPU ones too, binds the shared weights files
            assert!(!g.requires.is_empty(), "{} binds no weights", g.id);
        }
        assert!(torch_release_name().starts_with("torch-models"));
    }

    /// paddle-manga runs on the CPU as in 0.5.2: the release has its fp32 CPU packages
    /// for Linux, Windows and macOS, and they bind the same fp32 weights files as its
    /// GPU packages (no CPU-only copy of the weights).
    #[test]
    fn paddle_manga_cpu_packages_share_the_gpu_weights() {
        let files = torch_release_files_from(TORCH_MODELS_JSON).expect("compiled-in release loads");
        for target in [
            "linux-cpu-x86_64-v3",
            "windows-cpu-x86_64-v3",
            "macos-cpu-arm64",
        ] {
            for role in ["vision", "prefill", "step"] {
                let id = format!("torch/paddle-manga/fp32/{target}/{role}.pt2");
                let f = files
                    .iter()
                    .find(|f| f.id == id)
                    .unwrap_or_else(|| panic!("{id} is in the release"));
                let group = if role == "vision" {
                    "vision"
                } else {
                    "decoder"
                };
                assert_eq!(
                    f.requires,
                    vec![format!(
                        "torch/paddle-manga/fp32/weights-{group}.safetensors"
                    )],
                    "{id}"
                );
            }
        }
        // the shared fp32 weights are listed once, for every target
        let weights = files
            .iter()
            .filter(|f| f.id.starts_with("torch/paddle-manga/fp32/weights-"))
            .count();
        assert_eq!(weights, 2);
    }

    #[test]
    fn every_package_resolves_its_weights() {
        let files = torch_release_files_from(TORCH_MODELS_JSON).expect("compiled-in release loads");
        let m = Manifest::builtin();
        // Every package, GPU and CPU (Linux, Windows, macOS), is weightless: it binds the
        // shared weights files of its engine x precision.
        let packages: Vec<&ModelFile> = files.iter().filter(|f| f.unpack_to.is_some()).collect();
        let has = |os_backend: &str| {
            packages.iter().any(|g| {
                g.target
                    .as_deref()
                    .is_some_and(|t| t.starts_with(os_backend))
            })
        };
        for t in [
            "linux-cuda-",
            "linux-rocm-",
            "windows-cuda-",
            "linux-cpu-",
            "windows-cpu-",
            "macos-cpu-",
        ] {
            assert!(has(t), "{t}* packages are in the release");
        }
        for g in packages {
            assert!(!g.requires.is_empty(), "{} binds no weights", g.id);
            for r in &g.requires {
                let w = m.get(r).unwrap_or_else(|| panic!("{} requires {r}", g.id));
                assert!(w.path.ends_with(".safetensors"), "{r}");
            }
        }
    }

    #[test]
    fn a_release_requires_entry_resolves_by_id_or_file_name_or_fails() {
        let rel = |requires: &str| {
            format!(
                r#"{{"release":"torch-models-test","files":[
                {{"engine":"hayai-nova","file":"w.safetensors","id":"torch/hayai-nova/bf16/weights-vision.safetensors",
                  "path":"torch/hayai-nova/bf16/weights-vision.safetensors","url":"u","sha256":"00","size":1}},
                {{"engine":"hayai-nova","file":"g.pt2","id":"torch/hayai-nova/bf16/linux-cuda-sm_80/vision.pt2",
                  "path":"torch/hayai-nova/bf16/linux-cuda-sm_80/vision.pt2","url":"u","sha256":"00","size":1,
                  "target":"linux-cuda-sm_80","unpack_to":"vision.pt2","requires":["{requires}"]}}]}}"#
            )
        };
        let want = "torch/hayai-nova/bf16/weights-vision.safetensors";
        for by in [want, "w.safetensors"] {
            let files = torch_release_files_from(&rel(by)).unwrap();
            assert_eq!(files[1].requires, vec![want.to_string()], "by {by}");
        }
        let err = torch_release_files_from(&rel("torch/hayai-nova/bf16/weights-nope.safetensors"))
            .unwrap_err();
        assert!(err.contains("weights-nope"), "{err}");
    }

    #[test]
    fn torch_targets_per_device() {
        let os = std::env::consts::OS;
        let isa = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let t = |v: &[&str]| v.iter().map(|s| format!("{os}-{s}")).collect::<Vec<_>>();
        assert_eq!(
            torch_targets("cuda", "sm_89", &[], "bf16"),
            t(&["cuda-sm_89", "cuda-sm_86", "cuda-sm_80", "cuda-sm_75"])
        );
        assert_eq!(
            torch_targets("cuda", "sm_75", &[], "fp16"),
            t(&["cuda-sm_75"])
        );
        assert!(torch_targets("cuda", "sm_61", &[], "fp32").is_empty());
        assert_eq!(
            torch_targets("rocm", "gfx1201", &[], "fp32"),
            t(&["rocm-gfx1201"])
        );
        assert!(torch_targets("rocm", "", &[], "fp32").is_empty());
        let v3 = isa(&["avx2", "fma"]);
        let zen4 = isa(&[
            "avx2",
            "fma",
            "avx512f",
            "avx512bw",
            "avx512vl",
            "avx512dq",
            "avx512_bf16",
        ]);
        assert_eq!(
            torch_targets("cpu", "x86_64", &v3, "fp32"),
            t(&["cpu-x86_64-v3"])
        );
        assert!(torch_targets("cpu", "x86_64", &v3, "bf16").is_empty());
        assert_eq!(
            torch_targets("cpu", "x86_64", &zen4, "bf16"),
            t(&["cpu-x86_64-v4bf16"])
        );
        assert_eq!(
            torch_targets("cpu", "x86_64", &zen4, "fp32"),
            t(&["cpu-x86_64-v3"])
        );
        assert!(torch_targets("cpu", "x86_64", &isa(&["sse4.2"]), "fp32").is_empty());
        assert_eq!(
            torch_targets("cpu", "aarch64", &[], "fp32"),
            t(&["cpu-arm64"])
        );
    }

    #[test]
    fn torch_packages_on_disk_and_in_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("g.pt2");
        fs::write(&src, b"graph").unwrap();
        let sha = hex::encode(Sha256::digest(b"graph"));
        let mut manifest = Manifest { files: Vec::new() };
        for g in TORCH_GRAPHS {
            let id = torch_manifest_id("hayai-nova", "bf16", "rocm-gfx1201", g);
            manifest.files.push(ModelFile {
                engine: "hayai-nova".into(),
                role: "graph".into(),
                precision: Some("bf16".into()),
                part_of: None,
                path: id.clone(),
                id,
                url: format!("file://{}", src.display()),
                mirrors: Vec::new(),
                sha256: sha.clone(),
                size: 5,
                license: "Apache-2.0".into(),
                source: Source {
                    repo: "x/y".into(),
                    revision: "r".into(),
                    path: g.into(),
                },
                target: Some("rocm-gfx1201".into()),
                unpack_to: None,
                requires: vec!["torch/hayai-nova/bf16/weights-decoder.safetensors".into()],
            });
        }
        let weights = "torch/hayai-nova/bf16/weights-decoder.safetensors".to_string();
        let mut w = manifest.files[0].clone();
        w.id = weights.clone();
        w.path = weights.clone();
        w.requires = Vec::new();
        manifest.files.push(w);
        // a weights file nothing requires is never fetched
        let mut unused = manifest.files[3].clone();
        unused.id = "torch/hayai-nova/bf16/weights-vision.safetensors".into();
        unused.path = unused.id.clone();
        manifest.files.push(unused);
        let opts = |download| StoreOptions {
            root: tmp.path().join("models"),
            override_dir: None,
            download,
        };
        let targets = vec!["rocm-gfx1100".to_string(), "rocm-gfx1201".to_string()];
        let offline = ModelStore::new(opts(false), manifest.clone());
        assert!(
            offline
                .locate_torch_package("hayai-nova", "bf16", &targets)
                .is_none()
        );
        assert!(!offline.torch_package_obtainable("hayai-nova", "bf16", &targets));
        assert!(
            offline
                .ensure_torch_package("hayai-nova", "bf16", &targets)
                .is_err()
        );
        let online = ModelStore::new(opts(true), manifest);
        assert!(online.torch_package_obtainable("hayai-nova", "bf16", &targets));
        assert!(!online.torch_package_obtainable("hayai-nova", "fp16", &targets));
        let p = online
            .ensure_torch_package("hayai-nova", "bf16", &targets)
            .unwrap();
        assert_eq!(p.target, "rocm-gfx1201");
        assert!(
            tmp.path().join("models").join(&weights).is_file(),
            "shared weights fetched"
        );
        assert!(
            !tmp.path()
                .join("models/torch/hayai-nova/bf16/weights-vision.safetensors")
                .exists(),
            "weights no graph requires are not fetched"
        );
        assert_eq!(
            p.dir,
            tmp.path().join("models/torch/hayai-nova/bf16/rocm-gfx1201")
        );
        // now on disk: found without the manifest, by an offline store too
        let found = offline
            .locate_torch_package("hayai-nova", "bf16", &targets)
            .unwrap();
        assert_eq!(found, p);
        // graphs without the weights they bind are not a package
        let w_path = tmp.path().join("models").join(&weights);
        let w_bytes = fs::read(&w_path).unwrap();
        fs::remove_file(&w_path).unwrap();
        assert!(
            offline
                .locate_torch_package("hayai-nova", "bf16", &targets)
                .is_none()
        );
        assert!(
            offline
                .torch_package_present("hayai-nova", "bf16", &targets)
                .is_none()
        );
        fs::write(&w_path, w_bytes).unwrap();
        // an unpacked graph directory counts as a graph
        let dir = tmp
            .path()
            .join("models/torch/paddle-manga/fp32/cpu-x86_64-v3");
        for g in TORCH_GRAPHS {
            fs::create_dir_all(dir.join(g)).unwrap();
        }
        let cpu = vec!["cpu-x86_64-v3".to_string()];
        assert_eq!(
            offline
                .locate_torch_package("paddle-manga", "fp32", &cpu)
                .unwrap()
                .dir,
            dir
        );
    }

    #[test]
    fn graphs_per_engine() {
        assert_eq!(torch_graphs("hayai-nova"), TORCH_GRAPHS.as_slice());
        assert_eq!(torch_graphs("paddle-manga"), TORCH_GRAPHS.as_slice());
        assert_eq!(torch_graphs("nar-small"), ["model.pt2"].as_slice());
        assert_eq!(
            torch_graphs("charspot-small"),
            ["dense.pt2", "tail.pt2"].as_slice()
        );
        assert_eq!(
            torch_graphs("animetext-blocks"),
            ["detector.pt2"].as_slice()
        );
        assert_eq!(torch_graphs("some-engine"), TORCH_GRAPHS.as_slice());
    }

    #[cfg(feature = "nc-models")]
    #[test]
    fn a_single_graph_package_on_disk_is_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: None,
                download: false,
            },
            Manifest { files: Vec::new() },
        );
        let d = store.torch_package_dir("nar-small", "fp32", "linux-rocm-gfx1201");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("model.pt2"), b"pk").unwrap();
        let t = vec!["linux-rocm-gfx1201".to_string()];
        assert_eq!(
            store
                .locate_torch_package("nar-small", "fp32", &t)
                .unwrap()
                .dir,
            d
        );
        assert_eq!(
            store
                .torch_package_present("nar-small", "fp32", &t)
                .unwrap()
                .dir,
            d
        );
        // one graph is not hayai's three
        let h = store.torch_package_dir("hayai-nova", "fp32", "linux-rocm-gfx1201");
        fs::create_dir_all(&h).unwrap();
        fs::write(h.join("model.pt2"), b"pk").unwrap();
        assert!(
            store
                .locate_torch_package("hayai-nova", "fp32", &t)
                .is_none()
        );
        // charspot needs both of its graphs
        let c = store.torch_package_dir("charspot-small", "fp32", "linux-rocm-gfx1201");
        fs::create_dir_all(&c).unwrap();
        fs::write(c.join("dense.pt2"), b"pk").unwrap();
        assert!(
            store
                .locate_torch_package("charspot-small", "fp32", &t)
                .is_none()
        );
        fs::write(c.join("tail.pt2"), b"pk").unwrap();
        assert!(
            store
                .locate_torch_package("charspot-small", "fp32", &t)
                .is_some()
        );
    }

    #[cfg(feature = "nc-models")]
    #[test]
    fn text_box_rows_load_without_requires() {
        let json = r#"{"release":"textbox-torch-v1","files":[{"engine":"nar-small","file":"nar-small_fp32_linux-rocm-gfx1201_model.pt2",
          "url":"https://example.com/x","size":2,"sha256":"00","role":"model","precision":"fp32",
          "id":"torch/nar-small/fp32/linux-rocm-gfx1201/model.pt2","path":"torch/nar-small/fp32/linux-rocm-gfx1201/model.pt2",
          "target":"linux-rocm-gfx1201","unpack_to":"torch/nar-small/fp32/linux-rocm-gfx1201/model/"}]}"#;
        let files = release_files_from(json, TORCH_MIRROR_ENV).unwrap();
        assert!(files[0].requires.is_empty());
        assert_eq!(torch_release_name_for("nar-small"), "textbox-torch-v1");
        assert_eq!(torch_release_name_for("charspot-small"), "textbox-torch-v1");
        assert_eq!(torch_release_name_for("hayai-nova"), torch_release_name());
    }

    /// The compiled-in text-box torch release loads, is the one the constant names, and
    /// its rows (none until `textbox-torch-v1` is published) are packages of the text-box
    /// engines' graphs that bind nothing of the release.
    #[cfg(feature = "nc-models")]
    #[test]
    fn the_text_box_torch_release_is_pinned() {
        let files = release_files_from(TEXTBOX_TORCH_MODELS_JSON, TORCH_MIRROR_ENV).unwrap();
        assert_eq!(
            serde_json::from_str::<TorchRelease>(TEXTBOX_TORCH_MODELS_JSON)
                .unwrap()
                .release,
            TEXTBOX_TORCH_RELEASE
        );
        let m = Manifest::builtin();
        for f in &files {
            assert!(
                TEXTBOX_TORCH_ENGINES.contains(&f.engine.as_str()),
                "{}",
                f.id
            );
            assert!(f.requires.is_empty(), "{} requires {:?}", f.id, f.requires);
            let file = f.id.rsplit('/').next().unwrap();
            assert!(torch_graphs(&f.engine).contains(&file), "{}", f.id);
            assert!(
                m.get(&f.id).is_some(),
                "{} is in the builtin manifest",
                f.id
            );
        }
    }

    #[cfg(feature = "gpl-models")]
    #[test]
    fn the_detector_has_its_own_release() {
        assert_eq!(
            torch_release_name_for("animetext-blocks"),
            "detector-torch-v1"
        );
        assert_eq!(
            torch_graphs("animetext-blocks"),
            ["detector.pt2"].as_slice()
        );
    }

    /// The compiled-in detector torch release loads, is the one the constant names, and
    /// its rows (none until `detector-torch-v1` is published) are AnimeText's
    /// `detector.pt2` packages, which bind nothing of the release (their weights are the
    /// CPU route's ONNX file).
    #[cfg(feature = "gpl-models")]
    #[test]
    fn the_detector_torch_release_is_pinned() {
        let files = release_files_from(DETECTOR_TORCH_MODELS_JSON, TORCH_MIRROR_ENV).unwrap();
        assert_eq!(
            serde_json::from_str::<TorchRelease>(DETECTOR_TORCH_MODELS_JSON)
                .unwrap()
                .release,
            DETECTOR_TORCH_RELEASE
        );
        let m = Manifest::builtin();
        for f in &files {
            assert!(
                DETECTOR_TORCH_ENGINES.contains(&f.engine.as_str()),
                "{}",
                f.id
            );
            assert!(f.requires.is_empty(), "{} requires {:?}", f.id, f.requires);
            let file = f.id.rsplit('/').next().unwrap();
            assert!(torch_graphs(&f.engine).contains(&file), "{}", f.id);
            assert_eq!(f.precision.as_deref(), Some("fp32"), "{}", f.id);
            assert!(
                m.get(&f.id).is_some(),
                "{} is in the builtin manifest",
                f.id
            );
        }
    }

    /// A detector row of the release's shape becomes a package the store can fetch for
    /// its target.
    #[cfg(feature = "gpl-models")]
    #[test]
    fn detector_rows_load_without_requires() {
        let json = r#"{"release":"detector-torch-v1","files":[{"engine":"animetext-blocks","file":"animetext-blocks_fp32_linux-rocm-gfx1201_detector.pt2",
          "url":"https://example.com/x","size":2,"sha256":"00","role":"detector","precision":"fp32","licence":"AGPL-3.0",
          "id":"torch/animetext-blocks/fp32/linux-rocm-gfx1201/detector.pt2","path":"torch/animetext-blocks/fp32/linux-rocm-gfx1201/detector.pt2",
          "target":"linux-rocm-gfx1201","unpack_to":"torch/animetext-blocks/fp32/linux-rocm-gfx1201/detector/"}]}"#;
        let files = release_files_from(json, TORCH_MIRROR_ENV).unwrap();
        assert!(files[0].requires.is_empty());
        assert_eq!(files[0].license, "AGPL-3.0");
        assert_eq!(
            files[0].id,
            torch_manifest_id(
                "animetext-blocks",
                "fp32",
                "linux-rocm-gfx1201",
                "detector.pt2"
            )
        );
    }

    #[test]
    fn fetch_verify_and_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.bin");
        fs::write(&src, b"hello model").unwrap();
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: None,
                download: true,
            },
            tiny_manifest(&src),
        );
        let r = store.ensure("t/one").unwrap();
        assert!(r.verified);
        assert_eq!(fs::read(&r.path).unwrap(), b"hello model");
        assert!(stamp_of(&r.path).is_file());
        // Corrupt it: verification fails and the file is fetched again.
        fs::write(&r.path, b"hello modeX").unwrap();
        assert!(store.ensure("t/one").unwrap().verified);
        assert_eq!(fs::read(&r.path).unwrap(), b"hello model");
    }

    #[test]
    fn override_dir_and_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.bin");
        fs::write(&src, b"abc").unwrap();
        let dev = tmp.path().join("dev");
        fs::create_dir_all(dev.join("dir")).unwrap();
        fs::write(dev.join("dir/one.bin"), b"not it").unwrap();
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: Some(dev),
                download: false,
            },
            tiny_manifest(&src),
        );
        let r = store.ensure("t/one").unwrap();
        assert!(!r.verified);
        let offline = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models2"),
                override_dir: None,
                download: false,
            },
            tiny_manifest(&src),
        );
        assert!(offline.ensure("t/one").is_err());
    }

    /// Real HTTPS download (with a resumed partial file) of the PP-OCR dictionary.
    #[test]
    #[ignore = "network"]
    fn downloads_and_resumes_from_hugging_face() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: None,
                download: true,
            },
            Manifest::builtin(),
        );
        let file = store.manifest().get(PPOCR_DICTIONARY).unwrap().clone();
        let path = store.store_path(&file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A previous attempt left the first 1000 bytes behind.
        let full = {
            let other = ModelStore::new(
                StoreOptions {
                    root: tmp.path().join("ref"),
                    override_dir: None,
                    download: true,
                },
                Manifest::builtin(),
            );
            fs::read(other.ensure(PPOCR_DICTIONARY).unwrap().path).unwrap()
        };
        let part = path.with_extension("txt.part");
        fs::write(&part, &full[..1000]).unwrap();
        let r = store.ensure(PPOCR_DICTIONARY).unwrap();
        assert!(r.verified);
        assert_eq!(fs::read(&r.path).unwrap(), full);
        assert!(!part.exists());
    }

    /// A one-file HTTP server for the download tests. `per_request` caps the body bytes
    /// one response sends (then the connection drops); `chunk_delay` paces the chunks;
    /// `ranges` says whether `Range` is honoured. Returns the URL.
    #[cfg(feature = "download")]
    fn serve_file(
        data: Vec<u8>,
        per_request: usize,
        chunk_delay: std::time::Duration,
        ranges: bool,
    ) -> String {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut from = 0usize;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        from = v.trim().trim_end_matches('-').parse().unwrap_or(0);
                    }
                }
                let from = if ranges { from } else { 0 };
                let head = if from > 0 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{}\r\nConnection: close\r\n\r\n",
                        data.len() - from,
                        data.len() - 1,
                        data.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    )
                };
                let _ = stream.write_all(head.as_bytes());
                let end = data.len().min(from.saturating_add(per_request));
                for c in data[from..end].chunks(1024) {
                    if stream.write_all(c).is_err() {
                        break;
                    }
                    std::thread::sleep(chunk_delay);
                }
            }
        });
        format!("http://{addr}/model.bin")
    }

    #[cfg(feature = "download")]
    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    /// A link too slow to finish inside one request's body time, and one that drops
    /// the connection part-way: both finish by resuming within the same download.
    #[cfg(feature = "download")]
    #[test]
    fn a_slow_or_dropping_download_resumes_until_done() {
        use std::time::Duration;
        let data = pattern(64 * 1024);
        let tmp = tempfile::tempdir().unwrap();

        let slow = serve_file(data.clone(), usize::MAX, Duration::from_millis(40), true);
        let part = tmp.path().join("slow.part");
        download_in_slices(&slow, &part, data.len() as u64, Duration::from_millis(500)).unwrap();
        assert_eq!(fs::read(&part).unwrap(), data);

        let dropping = serve_file(data.clone(), 10 * 1024, Duration::ZERO, true);
        let part = tmp.path().join("dropping.part");
        download_in_slices(&dropping, &part, data.len() as u64, Duration::from_secs(30)).unwrap();
        assert_eq!(fs::read(&part).unwrap(), data);
    }

    /// A server that ignores `Range` and keeps dropping makes no progress past the
    /// first request: the download gives up instead of looping forever.
    #[cfg(feature = "download")]
    #[test]
    fn a_download_that_stops_making_progress_fails() {
        use std::time::Duration;
        let data = pattern(64 * 1024);
        let tmp = tempfile::tempdir().unwrap();
        let url = serve_file(data.clone(), 10 * 1024, Duration::ZERO, false);
        let part = tmp.path().join("norange.part");
        let e = download_in_slices(&url, &part, data.len() as u64, Duration::from_secs(30))
            .unwrap_err()
            .to_string();
        assert!(e.contains("of 65536 bytes"), "{e}");
    }

    #[test]
    fn builtin_manifest_is_pinned() {
        let m = Manifest::builtin();
        let ppocr = m.engine_files("ppocr-manga");
        assert_eq!(ppocr.len(), 3);
        for f in &ppocr {
            assert!(f.url.contains(PPOCR_REVISION));
            assert_eq!(f.sha256.len(), 64);
            // v0.3 comes from the pinned repo: no release carries it, and the store
            // keeps it apart from the v0.2 files of an older build.
            assert!(
                f.mirrors.iter().all(|m| !m.contains("/models-v1/")),
                "{:?}",
                f.mirrors
            );
            assert!(f.path.contains("v0.3"), "{}", f.path);
            assert!(flat_name(&f.id).is_some_and(|n| n.contains("v0.3")));
        }
        let models_v1 = |e: &str| -> Vec<&ModelFile> {
            m.engine_files(e)
                .into_iter()
                .filter(|f| !f.id.starts_with("torch/") && !f.id.starts_with("vulkan/"))
                .collect()
        };
        // The Vulkan release: every runtime's graphs and the goldens, store paths = ids.
        let vulkan: Vec<&ModelFile> = m
            .files
            .iter()
            .filter(|f| f.id.starts_with("vulkan/"))
            .collect();
        assert!(
            vulkan
                .iter()
                .any(|f| f.id == vulkan_golden_id("hayai-nova"))
        );
        for f in &vulkan {
            assert!(f.url.contains(&vulkan_release_name()), "{}", f.url);
            assert_eq!(f.sha256.len(), 64);
        }
        let hayai = models_v1("hayai-nova");
        assert_eq!(hayai.len(), 8);
        let paddle = models_v1("paddle-manga");
        assert_eq!(paddle.len(), 12);
        let data = m.get("paddle-manga/decoder-data-fp16").unwrap();
        assert_eq!(data.part_of.as_deref(), Some("paddle-manga/decoder-fp16"));
        assert_eq!(data.path, "paddle-manga_decoder_fp16.onnx.data");
        for f in hayai.iter().chain(&paddle) {
            assert!(f.url.starts_with(crate::models_release::RELEASE_BASE_URL));
            assert_eq!(f.sha256.len(), 64);
            assert!(!f.source.revision.is_empty());
        }
        let mut ids: Vec<&str> = m.files.iter().map(|f| f.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), m.files.len(), "ids are unique");
    }

    #[test]
    fn override_dir_finds_release_names() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("ppocr-manga_dict_v0.3.txt"), b"x").unwrap();
        let store = ModelStore::new(
            StoreOptions {
                root: tmp.path().join("models"),
                override_dir: Some(tmp.path().to_path_buf()),
                download: false,
            },
            Manifest::builtin(),
        );
        let found = store.locate(PPOCR_DICTIONARY).unwrap();
        assert_eq!(found, tmp.path().join("ppocr-manga_dict_v0.3.txt"));
        assert!(!store.ensure(PPOCR_DICTIONARY).unwrap().verified);
        assert!(store.locate(PPOCR_DETECTOR).is_none());
        assert_eq!(store.verify(PPOCR_DETECTOR).unwrap(), None);
        assert_eq!(
            store.verify(PPOCR_DICTIONARY).unwrap(),
            Some((found, false))
        );
    }
}
