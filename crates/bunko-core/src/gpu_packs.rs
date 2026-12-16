//! Which GPUs the libtorch GPU packs cover: one rule for the installer (which pack a
//! machine fetches) and for the OCR runtime (where the Vulkan pack may read instead).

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_and_architectures_the_packs_cover() {
        assert!(driver_ok("580.65.06") && driver_ok("595.58.03") && !driver_ok("575.64"));
        assert!(rocm_covers("gfx1201") && rocm_covers("gfx1032"));
        assert!(!rocm_covers("gfx1010") && !rocm_covers("gfx803"));
    }
}
