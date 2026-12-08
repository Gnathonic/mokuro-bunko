//! Static registry of OCR engines and detectors (no model code; safe for the lite build).
//!
//! The default engines and detector are Apache-2.0. Models under other licences are
//! listed here too, each with its [`LicenseClass`]: a processor offers one only when it
//! was built with that class's Cargo feature (`bunko-engines`), so a build made without
//! the feature neither downloads nor runs it. This registry is the same in every build:
//! a lite server must accept the rows its processors can run.
//!
//! mokuro (manga-ocr), AnimeText and rtdetr were removed in 0.7; configs that still name
//! them are migrated at load (see [`crate::generations`]).

/// What a model's weights are licensed as, as far as shipping them goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LicenseClass {
    /// Apache-2.0 and the like: in every build with OCR.
    Permissive,
    /// GPL: only in builds with the `gpl-models` feature.
    Gpl,
    /// Non-commercial terms (CC BY-NC-SA): only in builds with the `nc-models` feature.
    NonCommercial,
}

impl LicenseClass {
    pub fn as_str(self) -> &'static str {
        match self {
            LicenseClass::Permissive => "permissive",
            LicenseClass::Gpl => "gpl",
            LicenseClass::NonCommercial => "non-commercial",
        }
    }

    /// The Cargo feature of `bunko-engines` (and `mokuro-bunko`) a build needs to offer
    /// models of this class.
    pub fn feature(self) -> Option<&'static str> {
        match self {
            LicenseClass::Permissive => None,
            LicenseClass::Gpl => Some("gpl-models"),
            LicenseClass::NonCommercial => Some("nc-models"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineSpec {
    pub id: &'static str,
    pub label: &'static str,
    /// The short display name a sidecar's `ocr_engine.parts` carries for readers.
    pub name: &'static str,
    /// The model's version for display (`2.5`); empty when it has none.
    pub version: &'static str,
    /// Hugging Face id of the source model the ONNX export was made from.
    pub recognizer: &'static str,
    /// SPDX id of the weights' licence.
    pub license: &'static str,
    pub class: LicenseClass,
    /// The engine's own detector, when it was trained as a pair with one.
    pub detector: Option<&'static str>,
    pub patch_budget: bool,
    /// Non-empty when the recognizer may not be put on a GPU.
    pub cpu_only_reason: &'static str,
    /// Non-empty when the recognizer runs on the CPU but another engine is the better
    /// CPU choice: shown wherever the CPU is picked for it (setup, settings, the admin
    /// pools table).
    pub cpu_note: &'static str,
    /// Precision modes apply (`auto-accuracy`, `fp16`, ...).
    pub precision: bool,
    /// The formats a row may force (`fp32`, `bf16`, `fp16`); empty when precision
    /// modes do not apply. The auto modes resolve among these too.
    pub precision_formats: &'static [&'static str],
    /// The recognizer reads whole text blocks: it may be paired with a block detector
    /// (it then finds the lines itself), as well as with a line detector.
    pub blocks: bool,
}

impl EngineSpec {
    pub fn cpu_only(&self) -> bool {
        !self.cpu_only_reason.is_empty()
    }
    /// The road through the pipeline: `line` (detector + CTC only) or `reconciled`.
    pub fn road(&self) -> Road {
        if self.detector.is_some() {
            Road::Line
        } else {
            Road::Reconciled
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Road {
    /// ppocr-manga alone: `detect` (det + CTC read), then `layout`.
    Line,
    /// An engine reading the ppocr-manga detector's lines: `detect`, `engine`, `post`.
    Reconciled,
}

pub const STAGE_DETECT: &str = "detect";
pub const STAGE_ENGINE: &str = "engine";
pub const STAGE_POST: &str = "post";
pub const STAGE_LAYOUT: &str = "layout";

impl Road {
    pub fn stage_keys(self) -> &'static [&'static str] {
        match self {
            Road::Line => &[STAGE_DETECT, STAGE_LAYOUT],
            Road::Reconciled => &[STAGE_DETECT, STAGE_ENGINE, STAGE_POST],
        }
    }
    /// Stages that hold a model and therefore take a device.
    pub fn device_stage_keys(self) -> &'static [&'static str] {
        match self {
            Road::Line => &[STAGE_DETECT],
            Road::Reconciled => &[STAGE_DETECT, STAGE_ENGINE],
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Road::Line => "line",
            Road::Reconciled => "reconciled",
        }
    }
}

/// paddle-manga on the CPU (it runs there, as in 0.5.2): what to know before picking it.
/// web/app/app.js carries the same text for the setup and settings pages.
pub const PADDLE_CPU_NOTE: &str = "paddle-manga on the CPU is slow (about 40 s a page on 16 threads) and downloads 3.6 GB of weights; hayai-nova is the CPU engine of choice.";

pub const ENGINES: &[EngineSpec] = &[
    EngineSpec {
        id: "hayai-nova",
        label: "hayai-ocr v2.5 Nova",
        name: "Hayai Nova",
        version: "2.5",
        recognizer: "JustANormalTinkerer/hayai-ocr-v2.5-nova",
        license: "Apache-2.0",
        class: LicenseClass::Permissive,
        detector: None,
        patch_budget: true,
        cpu_only_reason: "",
        cpu_note: "",
        precision: true,
        precision_formats: &["fp32", "bf16", "fp16"],
        blocks: false,
    },
    EngineSpec {
        id: "paddle-manga",
        label: "PaddleOCR-VL 1.6 manga LoRA",
        name: "Paddle Manga",
        version: "3",
        recognizer: "sorryhyun/paddleocr-vl-1.6-manga-lora",
        license: "Apache-2.0",
        class: LicenseClass::Permissive,
        detector: None,
        patch_budget: false,
        cpu_only_reason: "",
        cpu_note: PADDLE_CPU_NOTE,
        precision: true,
        precision_formats: &["fp32", "bf16", "fp16"],
        blocks: false,
    },
    EngineSpec {
        id: "ppocr-manga",
        label: "PP-OCRv6 manga (CTC)",
        name: "PP-OCR Manga",
        version: "0.3",
        recognizer: "Kellenok/PP-OCRv6_manga",
        license: "Apache-2.0",
        class: LicenseClass::Permissive,
        detector: Some("ppocr-manga"),
        patch_budget: false,
        cpu_only_reason: "PP-OCRv6's CTC recognizer runs on the CPU",
        cpu_note: "",
        precision: false,
        precision_formats: &[],
        blocks: false,
    },
    // The text-box recognizers (muscgab): small networks without a decoder loop. On the
    // CPU they run on ONNX Runtime; both also run on a GPU through the libtorch backend
    // pack (the authors' weights bound to weightless graphs of ours), with the CPU as
    // their fallback; there nar-small reads at fp32 or fp16 (the authors' fp32 weights
    // cast at load), charspot-small at fp32, never bf16. Code Apache-2.0, weights
    // CC BY-NC-SA 4.0.
    EngineSpec {
        id: "charspot-small",
        label: "manga-ocr-charspot-small (muscgab)",
        name: "Charspot Small",
        version: "",
        recognizer: "muscgab/manga-ocr-charspot-small",
        license: "CC-BY-NC-SA-4.0",
        class: LicenseClass::NonCommercial,
        detector: None,
        patch_budget: false,
        cpu_only_reason: "",
        cpu_note: "",
        precision: false,
        precision_formats: &[],
        blocks: true,
    },
    EngineSpec {
        id: "nar-small",
        label: "manga-ocr-nar-small r16 (muscgab)",
        name: "NAR Small",
        version: "r16",
        recognizer: "muscgab/manga-ocr-nar-small",
        license: "CC-BY-NC-SA-4.0",
        class: LicenseClass::NonCommercial,
        detector: None,
        patch_budget: false,
        cpu_only_reason: "",
        cpu_note: "",
        precision: true,
        precision_formats: &["fp32", "fp16"],
        blocks: true,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectorSpec {
    pub id: &'static str,
    pub label: &'static str,
    /// The short display name a sidecar's `ocr_engine.parts` carries for readers.
    pub name: &'static str,
    /// The model's version for display (`0.3`); empty when it has none.
    pub version: &'static str,
    /// SPDX id of the weights' licence.
    pub license: &'static str,
    pub class: LicenseClass,
    pub line_level: bool,
    pub cpu_only_reason: &'static str,
}

pub const DETECTORS: &[DetectorSpec] = &[
    DetectorSpec {
        id: "ppocr-manga",
        label: "PP-OCRv6 manga line detector (Kellenok)",
        name: "PP-OCR Manga",
        version: "0.3",
        license: "Apache-2.0",
        class: LicenseClass::Permissive,
        line_level: true,
        cpu_only_reason: "the PP-OCRv6 detector runs on the CPU",
    },
    // comic-text-detector's line map only: the lines are read, laid out and ordered
    // like ppocr-manga's. Not the 0.5.x `ctd` (which used the model's own blocks): that
    // id stays removed, so a config written for it never starts fetching GPL weights.
    DetectorSpec {
        id: "ctd-lines",
        label: "comic-text-detector line detector (dmMaze)",
        name: "Comic Text Detector",
        version: "",
        license: "GPL-3.0",
        class: LicenseClass::Gpl,
        line_level: true,
        cpu_only_reason: "comic-text-detector runs on the CPU",
    },
    // A block detector: it boxes whole pieces of text, and the engine finds the lines
    // in each. Only for the engines that read blocks ([`EngineSpec::blocks`]). Not the
    // 0.5.x `animetext` (one line per block, whatever the engine): that id stays removed.
    // On the CPU it runs on ONNX Runtime; on an NVIDIA or AMD GPU it also runs through
    // the libtorch backend pack (a compiled graph of ours bound to the same ONNX file's
    // weights, `detector-torch-v1`), with the CPU as its fallback.
    DetectorSpec {
        id: "animetext-blocks",
        label: "AnimeText YOLO12-x block detector (deepghs)",
        name: "AnimeText",
        version: "12x",
        license: "GPL-3.0",
        class: LicenseClass::Gpl,
        line_level: false,
        cpu_only_reason: "",
    },
];

pub const DEFAULT_ENGINE: &str = "hayai-nova";
pub const DEFAULT_DETECTOR: &str = "ppocr-manga";

/// Engines that existed in 0.5.x and were removed in 0.7, with the reason shown to admins.
pub const REMOVED_ENGINES: &[(&str, &str)] = &[
    (
        "mokuro",
        "mokuro (manga-ocr + comic-text-detector) was removed in 0.7: GPL-licensed detector and weaker reading than hayai-nova/paddle-manga",
    ),
    (
        "mokuro-fp16",
        "mokuro was removed in 0.7: GPL-licensed detector and weaker reading than hayai-nova/paddle-manga",
    ),
];

/// Detectors that existed in 0.5.x and were removed in 0.7. A row naming one reads with
/// the default detector; picking a detector that came back under a new id is a choice
/// the admin makes again.
pub const REMOVED_DETECTORS: &[(&str, &str)] = &[
    (
        "ctd",
        "the ctd detector of 0.5 (GPL-3.0) was removed in 0.7; comic-text-detector's lines are available again as the ctd-lines detector",
    ),
    (
        "animetext",
        "the animetext detector of 0.5 (GPL-3.0) was removed in 0.7; AnimeText is available again as the animetext-blocks detector, for the engines that read blocks",
    ),
    (
        "rtdetr",
        "rtdetr was removed in 0.7 (poor detection quality)",
    ),
];

// --- footprint: downloads and memory -----------------------------------------

/// What a model costs a machine: the files it downloads the first time a row uses it,
/// and the memory it needs to run. The one place these figures live; the admin panel's
/// preset preview, its memory warnings and the docs' tables say the same.
///
/// Sources: downloads, docs/configuration.md ("OCR engines", "Detectors") and
/// docs/deployment.md; memory, the admin panel's reference table
/// (web/admin/index.html "Minimum hardware") and docs/troubleshooting.md. A figure the
/// project has not measured is None, and nothing is said about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footprint {
    /// An engine or a detector id.
    pub id: &'static str,
    /// Model files at fp32 (what the CPU and `auto-accuracy` fetch), in MB. Every figure
    /// here is in MiB, a "GB" of the docs being 1024 of them.
    pub download_mb: u32,
    /// Model files in bf16/fp16 (a card that runs them), in MB; None: the same files.
    pub download_half_mb: Option<u32>,
    /// Memory it needs while it reads on the CPU, in MB.
    pub ram_mb: Option<u32>,
    /// Card memory it needs at fp32, in MB.
    pub card_fp32_mb: Option<u32>,
    /// Card memory it needs in bf16/fp16, in MB.
    pub card_half_mb: Option<u32>,
}

pub const FOOTPRINTS: &[Footprint] = &[
    Footprint {
        id: "hayai-nova",
        download_mb: 614,
        download_half_mb: Some(307),
        ram_mb: Some(2048),
        card_fp32_mb: None,
        card_half_mb: Some(922),
    },
    Footprint {
        id: "paddle-manga",
        download_mb: 3686,
        download_half_mb: Some(1843),
        ram_mb: Some(6144),
        card_fp32_mb: Some(4198),
        card_half_mb: Some(2253),
    },
    Footprint {
        id: "ppocr-manga",
        download_mb: 23,
        download_half_mb: None,
        ram_mb: Some(1024),
        card_fp32_mb: None,
        card_half_mb: None,
    },
    // The text-box readers and AnimeText adapt to a small card (fewer blocks at a time,
    // or the CPU): no requirement to fall short of.
    Footprint {
        id: "charspot-small",
        download_mb: 44,
        download_half_mb: None,
        ram_mb: None,
        card_fp32_mb: None,
        card_half_mb: None,
    },
    Footprint {
        id: "nar-small",
        download_mb: 218,
        download_half_mb: None,
        ram_mb: None,
        card_fp32_mb: None,
        card_half_mb: None,
    },
    Footprint {
        id: "ctd-lines",
        download_mb: 95,
        download_half_mb: None,
        ram_mb: None,
        card_fp32_mb: None,
        card_half_mb: None,
    },
    Footprint {
        id: "animetext-blocks",
        download_mb: 237,
        download_half_mb: None,
        ram_mb: None,
        card_fp32_mb: None,
        card_half_mb: None,
    },
];

pub fn footprint(id: &str) -> Option<&'static Footprint> {
    FOOTPRINTS.iter().find(|f| f.id == id)
}

/// What a machine reports of its memory, in MB (None: not reported).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MachineMemory {
    pub ram_mb: Option<u64>,
    /// The card `auto` puts a model on; None when it has none or did not say.
    pub card_mb: Option<u64>,
    /// It has a card that runs models (its memory may still be unknown).
    pub has_card: bool,
}

/// Why `engine` will not fit on a machine, in one plain line, or None when it fits or
/// nothing is known. On a machine with a card (and an engine that may use one) the
/// card's memory is compared with the least the engine needs there (bf16/fp16 when it
/// has that figure); otherwise the machine's memory with what it needs on the CPU.
/// Speed is never a reason: a slow engine fits.
pub fn memory_shortfall(engine_id: &str, machine: &MachineMemory, who: &str) -> Option<String> {
    let need = footprint(engine_id)?;
    let on_card = machine.has_card && engine(engine_id).is_some_and(|e| !e.cpu_only());
    if on_card {
        let least = need.card_half_mb.or(need.card_fp32_mb)?;
        let have = machine.card_mb?;
        return (have < u64::from(least)).then(|| {
            format!(
                "needs about {} of card memory; {who}'s card has {}",
                gigabytes(u64::from(least)),
                gigabytes(have)
            )
        });
    }
    let least = need.ram_mb?;
    let have = machine.ram_mb?;
    (have < u64::from(least)).then(|| {
        format!(
            "needs about {} of memory; {who} has {}",
            gigabytes(u64::from(least)),
            gigabytes(have)
        )
    })
}

/// `6 GB`, `0.9 GB`, `512 MB`.
pub fn gigabytes(mb: u64) -> String {
    if mb < 900 {
        return format!("{mb} MB");
    }
    let gb = mb as f64 / 1024.0;
    if gb >= 9.95 || (gb - gb.round()).abs() < 0.05 {
        format!("{} GB", gb.round() as u64)
    } else {
        format!("{gb:.1} GB")
    }
}

/// This computer's memory in MB (Linux: `/proc/meminfo`; elsewhere None, and nothing is
/// compared with it).
pub fn system_memory_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        return meminfo_total_mb(&text);
    }
    #[allow(unreachable_code)]
    None
}

/// `MemTotal` of a `/proc/meminfo` text, in MB.
pub fn meminfo_total_mb(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line
        .trim_start_matches("MemTotal:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb / 1024)
}

pub const PATCH_BUDGETS: &[u32] = &[256, 384, 512];
pub const DEFAULT_PATCH_BUDGET: u32 = 512;

/// One part of a generation's OCR as a reader names it: `role` is `recognizer` or
/// `detector`, `version` is empty when the model has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub role: &'static str,
    pub name: &'static str,
    pub version: &'static str,
}

/// What a sidecar's `ocr_engine.parts` lists for `engine` on `detector`, in display
/// order: the recognizer, then the detector, unless the engine is its own detector
/// (PP-OCR read alone). Unknown ids are left out.
///
/// The versions are the shipped models': `ppocr-manga`'s follows
/// `bunko_ocr::models::PPOCR_REVISION`, `hayai-nova`'s the recognizer repo.
pub fn parts(engine_id: &str, detector_id: &str) -> Vec<Part> {
    let mut out = Vec::new();
    let spec = engine(engine_id);
    if let Some(e) = spec {
        out.push(Part {
            role: "recognizer",
            name: e.name,
            version: e.version,
        });
    }
    if spec.is_some_and(|e| e.detector == Some(detector_id)) {
        return out;
    }
    if let Some(d) = detector(detector_id) {
        out.push(Part {
            role: "detector",
            name: d.name,
            version: d.version,
        });
    }
    out
}

pub fn engine(id: &str) -> Option<&'static EngineSpec> {
    ENGINES.iter().find(|e| e.id == id)
}

pub fn detector(id: &str) -> Option<&'static DetectorSpec> {
    DETECTORS.iter().find(|d| d.id == id)
}

/// Why `engine` cannot read with `detector`, when it cannot: a block detector finds no
/// lines, so only an engine that reads blocks goes with it.
pub fn mismatch(engine: &EngineSpec, detector: &DetectorSpec) -> Option<String> {
    if detector.line_level || engine.blocks {
        return None;
    }
    let readers: Vec<&str> = ENGINES.iter().filter(|e| e.blocks).map(|e| e.id).collect();
    Some(format!(
        "the {} detector finds text blocks, and {} reads lines (the engines that read blocks: {})",
        detector.id,
        engine.id,
        readers.join(", ")
    ))
}

pub fn removed_engine(id: &str) -> Option<&'static str> {
    REMOVED_ENGINES
        .iter()
        .find(|(e, _)| *e == id)
        .map(|(_, why)| *why)
}

pub fn removed_detector(id: &str) -> Option<&'static str> {
    REMOVED_DETECTORS
        .iter()
        .find(|(d, _)| *d == id)
        .map(|(_, why)| *why)
}

// --- precision ---------------------------------------------------------------

pub const PRECISION_FP32: &str = "fp32";
pub const PRECISION_FP16: &str = "fp16";
pub const PRECISION_BF16: &str = "bf16";
pub const PRECISIONS: &[&str] = &[PRECISION_BF16, PRECISION_FP16, PRECISION_FP32];

pub const MODE_ACCURACY: &str = "auto-accuracy";
pub const MODE_BALANCED: &str = "auto-balanced";
pub const MODE_SPEED: &str = "auto-speed";
pub const PRECISION_MODES: &[&str] = &[
    MODE_ACCURACY,
    MODE_BALANCED,
    MODE_SPEED,
    PRECISION_FP32,
    PRECISION_BF16,
    PRECISION_FP16,
];
pub const DEFAULT_PRECISION_MODE: &str = MODE_ACCURACY;

/// The modes a row of engine `id` may ask for, in [`PRECISION_MODES`] order: the auto
/// modes and the formats it runs at (nar-small has no bf16). Empty for an engine whose
/// precision is fixed, or an unknown one.
pub fn engine_modes(id: &str) -> Vec<&'static str> {
    let Some(spec) = engine(id).filter(|e| e.precision) else {
        return Vec::new();
    };
    PRECISION_MODES
        .iter()
        .copied()
        .filter(|m| !is_forced_precision(m) || spec.precision_formats.contains(m))
        .collect()
}

pub fn is_forced_precision(mode: &str) -> bool {
    PRECISIONS.contains(&mode)
}

/// `auto` (the old spelling) means the default mode.
pub fn normalize_precision_mode(value: Option<&str>) -> Result<&'static str, String> {
    let v = value.map(str::trim).unwrap_or("");
    if v.is_empty() || v == "auto" {
        return Ok(DEFAULT_PRECISION_MODE);
    }
    PRECISION_MODES
        .iter()
        .find(|m| **m == v)
        .copied()
        .ok_or_else(|| {
            format!(
                "precision is '{v}'; it must be one of {}",
                PRECISION_MODES.join(", ")
            )
        })
}

#[cfg(test)]
mod tests {

    /// What a reader labels a generation's OCR by: recognizer then detector, each
    /// with its version; one part when the engine is its own detector.
    #[test]
    fn a_generation_names_its_parts_with_versions() {
        let shown = |e: &str, d: &str| -> Vec<String> {
            parts(e, d)
                .iter()
                .map(|p| format!("{}:{}:{}", p.role, p.name, p.version))
                .collect()
        };
        assert_eq!(
            shown("hayai-nova", "ppocr-manga"),
            ["recognizer:Hayai Nova:2.5", "detector:PP-OCR Manga:0.3"]
        );
        assert_eq!(
            shown("ppocr-manga", "ppocr-manga"),
            ["recognizer:PP-OCR Manga:0.3"]
        );
        assert_eq!(
            shown("charspot-small", "animetext-blocks"),
            ["recognizer:Charspot Small:", "detector:AnimeText:12x"]
        );
        assert!(shown("gone", "gone").is_empty());
        for e in ENGINES {
            assert!(!e.name.is_empty(), "{}", e.id);
        }
        for d in DETECTORS {
            assert!(!d.name.is_empty(), "{}", d.id);
        }
    }

    use super::*;

    /// paddle-manga runs on the CPU (0.5.2 parity) with a note; the setup and settings
    /// pages carry the same text as the admin panel's catalog.
    #[test]
    fn paddle_manga_runs_on_the_cpu_with_a_note() {
        let paddle = engine("paddle-manga").unwrap();
        assert!(!paddle.cpu_only() && paddle.precision);
        assert_eq!(paddle.cpu_note, PADDLE_CPU_NOTE);
        assert!(engine("hayai-nova").unwrap().cpu_note.is_empty());
        let app_js = include_str!("../../../web/app/app.js");
        assert!(
            app_js.contains(&format!("const PADDLE_CPU_NOTE = '{PADDLE_CPU_NOTE}';")),
            "web/app/app.js carries another PADDLE_CPU_NOTE"
        );
    }

    /// A precision engine runs at fp32 at least (the always-supported fallback); an
    /// engine with a fixed precision lists no format and offers no mode.
    #[test]
    fn precision_formats_follow_the_precision_flag() {
        for e in ENGINES {
            assert_eq!(e.precision, !e.precision_formats.is_empty(), "{}", e.id);
            assert!(
                !e.precision || e.precision_formats.contains(&PRECISION_FP32),
                "{}",
                e.id
            );
            assert!(
                e.precision_formats.iter().all(|f| PRECISIONS.contains(f)),
                "{}",
                e.id
            );
        }
        assert_eq!(engine_modes("hayai-nova"), PRECISION_MODES);
        assert_eq!(
            engine_modes("nar-small"),
            [MODE_ACCURACY, MODE_BALANCED, MODE_SPEED, "fp32", "fp16"]
        );
        assert!(engine_modes("ppocr-manga").is_empty());
        assert!(engine_modes("no-such-engine").is_empty());
    }

    /// nar-small may leave the CPU (the libtorch GPU route), with no caution when the
    /// CPU is picked for it.
    #[test]
    fn nar_small_may_run_on_a_gpu() {
        let nar = engine("nar-small").unwrap();
        assert!(!nar.cpu_only());
        assert_eq!(nar.cpu_note, "");
    }

    /// Every engine and detector has its footprint; the memory warning says what will
    /// not fit, and nothing when it fits or the machine did not say.
    #[test]
    fn memory_shortfall_fits_falls_short_or_says_nothing() {
        for id in ENGINES
            .iter()
            .map(|e| e.id)
            .chain(DETECTORS.iter().map(|d| d.id))
        {
            assert!(footprint(id).is_some(), "{id}");
        }
        let cpu = |ram: Option<u64>| MachineMemory {
            ram_mb: ram,
            card_mb: None,
            has_card: false,
        };
        // paddle-manga on a 4 GB CPU box: does not fit.
        assert_eq!(
            memory_shortfall("paddle-manga", &cpu(Some(4096)), "this computer").as_deref(),
            Some("needs about 6 GB of memory; this computer has 4 GB")
        );
        // On 16 GB it fits, slow or not.
        assert_eq!(
            memory_shortfall("paddle-manga", &cpu(Some(16384)), "this computer"),
            None
        );
        // Unknown memory: no warning.
        assert_eq!(
            memory_shortfall("paddle-manga", &cpu(None), "this computer"),
            None
        );
        // No figure for the engine: no warning.
        assert_eq!(memory_shortfall("nar-small", &cpu(Some(512)), "x"), None);
        assert_eq!(
            memory_shortfall("no-such-engine", &cpu(Some(512)), "x"),
            None
        );
        // On a card, the least the engine needs there (bf16 for paddle-manga).
        let card = |mb: Option<u64>| MachineMemory {
            ram_mb: Some(2048),
            card_mb: mb,
            has_card: true,
        };
        assert_eq!(
            memory_shortfall("paddle-manga", &card(Some(2048)), "box").as_deref(),
            Some("needs about 2.2 GB of card memory; box's card has 2 GB")
        );
        assert_eq!(
            memory_shortfall("paddle-manga", &card(Some(3072)), "box"),
            None
        );
        assert_eq!(memory_shortfall("paddle-manga", &card(None), "box"), None);
        assert_eq!(
            memory_shortfall("hayai-nova", &card(Some(512)), "box").as_deref(),
            Some("needs about 0.9 GB of card memory; box's card has 512 MB")
        );
        // ppocr-manga runs on the CPU only: the machine's memory decides.
        assert_eq!(
            memory_shortfall("ppocr-manga", &card(Some(512)), "box"),
            None
        );
        let small = MachineMemory {
            ram_mb: Some(512),
            card_mb: Some(8192),
            has_card: true,
        };
        assert_eq!(
            memory_shortfall("ppocr-manga", &small, "box").as_deref(),
            Some("needs about 1 GB of memory; box has 512 MB")
        );
        assert_eq!(
            meminfo_total_mb("MemTotal:       16384000 kB\nMemFree: 1 kB\n"),
            Some(16000)
        );
        assert_eq!(meminfo_total_mb("nothing"), None);
        assert_eq!(gigabytes(3686), "3.6 GB");
        assert_eq!(gigabytes(237), "237 MB");
    }

    /// charspot-small may leave the CPU too (its libtorch GPU route), with no caution
    /// when the CPU is picked for it (Q27).
    #[test]
    fn charspot_small_may_run_on_a_gpu() {
        let c = engine("charspot-small").unwrap();
        assert!(!c.cpu_only());
        assert_eq!(c.cpu_note, "");
    }
}
