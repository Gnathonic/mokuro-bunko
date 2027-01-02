//! Which GPUs the libtorch GPU packs cover: one rule for the installer (which pack a
//! machine fetches) and for the OCR runtime (whether the Vulkan pack reads at all).

/// CUDA 13.0 needs this NVIDIA driver (Linux 580.65.06, Windows 580.88).
pub const MIN_NVIDIA_DRIVER: (u32, u32) = (580, 65);

/// ROCm architectures the rocm7.1 pack carries kernels for (packaging spec), and the
/// RDNA2 parts that run gfx1030 kernels with `HSA_OVERRIDE_GFX_VERSION=10.3.0` (which
/// the backend sets itself when the variable is unset: `bunko_torch::abi::prepare_rocm_env`).
pub const ROCM_ARCHS: &[&str] = &[
    "gfx1030", "gfx1100", "gfx1101", "gfx1102", "gfx1200", "gfx1201",
];
pub const ROCM_OVERRIDE_1030: &[&str] = &["gfx1031", "gfx1032", "gfx1034"];

/// Whether NVIDIA driver version `v` (`580.65.06`) is new enough for the cu130 pack.
pub fn driver_ok(v: &str) -> bool {
    let mut it = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let major = it.next().unwrap_or(0);
    let minor = it.next().unwrap_or(0);
    (major, minor) >= MIN_NVIDIA_DRIVER || (cfg!(windows) && major >= 580)
}

/// Whether the rocm7.1 pack runs AMD architecture `gfx` (natively or as gfx1030).
pub fn rocm_covers(gfx: &str) -> bool {
    ROCM_ARCHS.contains(&gfx) || ROCM_OVERRIDE_1030.contains(&gfx)
}

/// Whether a libtorch GPU pack covers any GPU of the machine. Then `ocr.backend: auto`
/// leaves the Vulkan pack alone on that machine: not fetched, not listed, not benchmarked,
/// also for its other GPUs and when the libtorch pack does not start. Decided from the
/// hardware, never from what a pack lists:
///
/// * `nvidia_driver`: NVIDIA's own driver when one is present, its version, or empty when
///   present but its version is unread (covered, as the installer takes it). An old
///   version is not covered; no NVIDIA driver (NVK, nouveau) is `None`.
/// * `amd_gfx`: the AMD GPUs' architectures as the ROCm kernel driver lists them.
pub fn machine_covered<S: AsRef<str>>(nvidia_driver: Option<&str>, amd_gfx: &[S]) -> bool {
    nvidia_driver.is_some_and(|d| d.is_empty() || driver_ok(d))
        || amd_gfx.iter().any(|g| rocm_covers(g.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_and_architectures_the_packs_cover() {
        assert!(driver_ok("580.65.06") && driver_ok("595.58.03") && !driver_ok("575.64"));
        assert!(rocm_covers("gfx1201") && rocm_covers("gfx1032"));
        assert!(!rocm_covers("gfx1010") && !rocm_covers("gfx803"));
    }

    /// Review round 2: one covered GPU makes the machine covered, whatever else it has.
    #[test]
    fn a_machine_is_covered_by_any_gpu_a_pack_covers() {
        let none: &[&str] = &[];
        // Covered + an integrated GPU, covered + an older AMD card.
        assert!(machine_covered(None, &["gfx1100", "gfx1036"]));
        assert!(machine_covered(None, &["gfx1010", "gfx1201"]));
        assert!(machine_covered(Some("580.95.05"), &["gfx1036"]));
        // An NVIDIA driver whose version was not read counts as covered.
        assert!(machine_covered(Some(""), none));
        // An old NVIDIA driver alone, an uncovered AMD card alone, nothing: not covered.
        assert!(!machine_covered(Some("550.54.14"), none));
        assert!(!machine_covered(None, &["gfx1010"]));
        assert!(!machine_covered(None, none));
        // An old NVIDIA driver beside a covered AMD card: covered.
        assert!(machine_covered(Some("550.54.14"), &["gfx1030"]));
    }
}
