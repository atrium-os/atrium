//! Backend identification — what code the AOT compiler emits.
//!
//! Every shader binary in Tessera is keyed by
//! `(spirv_hash, backend_id, compiler_version)`. The `backend_id`
//! identifies *which native ISA / compiler target* a particular
//! compiled artifact corresponds to. atrium-pkg's install-time
//! shader-precompile hook detects the system's installed GPU
//! backends via `IOC_GPU_LIST_BACKENDS` (in the atrium-gpu kmod)
//! and compiles each app's SPIR-V once per detected backend.
//!
//! At runtime the ICD asks the host endpoint (or kmod) "what
//! backend are you executing on?" via `OP_GPU_HANDSHAKE` and uses
//! the answer when constructing `OP_GPU_SHADER_RESOLVE` requests.
//! See `aqueduct-gpu.md` §4.1 and §4.2.

use serde::{Deserialize, Serialize};

/// GPU vendor lineage — the family the backend targets.
///
/// Not the same as "GPU model": one vendor may have multiple
/// distinct backends (e.g., AMD GCN vs RDNA generations). The pair
/// `(vendor, generation)` resolves to a single backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum GpuVendor {
    /// AMD GPUs (radv / amdgpu-llvm backend).
    Amd      = 1,
    /// Intel GPUs (anv backend).
    Intel    = 2,
    /// NVIDIA GPUs via the open NVK driver — proprietary NVIDIA
    /// drivers are excluded by Atrium licensing policy.
    Nvidia   = 3,
    /// Apple GPUs via MoltenVK during bring-up. Goes away in D5+
    /// when the host endpoint disappears.
    Apple    = 4,
    /// Atrium-gpu — our own native ISA. Used on D5+ HW; the kmod
    /// is the only backend on that path.
    AtriumGpu = 5,
    /// Software renderer.
    ///
    /// Atrium ships two distinct SW paths under this same vendor
    /// identifier:
    ///
    /// - **Tier-1 (`SoftwareBackend` in `aqueduct-gpu-host`):**
    ///   tiny-skia-based rasterisation of Atrium-native bundle
    ///   operations (atrium-core, atrium-text). Does *not* execute
    ///   SPIR-V/NIR; uses hand-coded CPU equivalents per known
    ///   bundle op. Fast, low-overhead, and power-policy-friendly:
    ///   keeps the discrete GPU asleep during static / idle desktop
    ///   UI. The default backend when no GPU is available or when
    ///   the system is on battery in low-power mode.
    ///
    /// - **Tier-2 (deferred, see `docs/spec/aqueduct-gpu.md` §6.5):**
    ///   general-purpose SW Vulkan (llvmpipe / lavapipe class). Not
    ///   shipped in Phase 1. Vendoring it at runtime would break
    ///   the "Mesa only at build time" stance; revisit if concrete
    ///   demand surfaces.
    ///
    /// Clients distinguish tier-1 vs tier-2 capability via the
    /// handshake response's `caps` bitset
    /// (`CAPS_TIER1_RECT`, `CAPS_TIER1_TEXT`, ...).
    Software = 6,
}

impl GpuVendor {
    /// Render to wire u8.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Wire u8 → typed vendor; `None` for unrecognised values.
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => GpuVendor::Amd,
            2 => GpuVendor::Intel,
            3 => GpuVendor::Nvidia,
            4 => GpuVendor::Apple,
            5 => GpuVendor::AtriumGpu,
            6 => GpuVendor::Software,
            _ => return None,
        })
    }

    /// Human-readable name for logs / error messages.
    pub const fn name(self) -> &'static str {
        match self {
            GpuVendor::Amd       => "amd",
            GpuVendor::Intel     => "intel",
            GpuVendor::Nvidia    => "nvidia-nvk",
            GpuVendor::Apple     => "apple-moltenvk",
            GpuVendor::AtriumGpu => "atrium-gpu",
            GpuVendor::Software  => "software",
        }
    }
}

/// Backend identification — vendor × generation. The host endpoint
/// reports its current `BackendId` in `OP_GPU_HANDSHAKE`; clients
/// use it to construct `OP_GPU_SHADER_RESOLVE` lookups.
///
/// `generation` is vendor-specific and opaque to the wire — it's
/// the discriminant within the vendor's family of ISAs. Conventions:
///
/// - AMD: GCN1=1, GCN2=2, ..., RDNA1=10, RDNA2=11, RDNA3=12, RDNA4=13
/// - Intel: Gen8=8, Gen9=9, Gen11=11, Gen12=12 (Tigerlake/Alderlake),
///   Gen12HP=120 (Xe-HPC ARC)
/// - NVIDIA: Pascal=60, Turing=75, Ampere=86, Lovelace=89, Blackwell=120
/// - Apple: M1=1, M2=2, M3=3, M4=4
/// - atrium-gpu: 1 for v1 ISA; bump on each ISA revision
/// - Software: 0 (no generation distinction)
///
/// These conventions match the values atrium-pkg's compile worker
/// passes to the corresponding Mesa backend toolchains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BackendId {
    /// GPU vendor lineage.
    pub vendor:     GpuVendor,
    /// Vendor-specific generation identifier.
    pub generation: u16,
}

impl BackendId {
    /// Construct a backend identifier.
    pub const fn new(vendor: GpuVendor, generation: u16) -> Self {
        Self { vendor, generation }
    }

    /// Compact-string form for use in Tessera cache keys, e.g.
    /// `"amd:12"` for RDNA3 or `"apple:4"` for M4. Used by the
    /// shader-precompile hook to construct the
    /// `(spirv_hash, backend_id, compiler_version)` Tessera key.
    pub fn cache_key(self) -> String {
        format!("{}:{}", self.vendor.name(), self.generation)
    }
}

impl std::fmt::Display for BackendId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.cache_key())
    }
}

/// Depth format support bit: `VK_FORMAT_D16_UNORM`.
pub const DEPTH_FMT_D16_UNORM: u32 = 1 << 0;
/// Depth format support bit: `VK_FORMAT_D32_SFLOAT`.
pub const DEPTH_FMT_D32_SFLOAT: u32 = 1 << 1;
/// Depth format support bit: `VK_FORMAT_D32_SFLOAT_S8_UINT`.
pub const DEPTH_FMT_D32_SFLOAT_S8_UINT: u32 = 1 << 2;
/// Depth format support bit: `VK_FORMAT_D24_UNORM_S8_UINT`.
pub const DEPTH_FMT_D24_UNORM_S8_UINT: u32 = 1 << 3;
/// Maximum byte length of [`BackendProfile::arch_name`] after sanitization.
pub const MAX_PROFILE_ARCH_NAME_BYTES: usize = 64;
/// Maximum byte length of [`BackendProfile::ir_summary`] after sanitization.
pub const MAX_PROFILE_IR_SUMMARY_BYTES: usize = 256;

fn sanitize_bounded_ascii_text(raw: &str, max_bytes: usize, fallback: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| c != '\0').collect();
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_string()
}

/// Target hardware profile reported by the GPU backend during `OP_GPU_HANDSHAKE`
/// so [`atrium_vk_icd`] can advertise subgroup width, depth formats, VA range,
/// and pipeline executable metadata without vendor-specific hardcoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendProfile {
    /// Hardware subgroup / wavefront width (`1..=128`).
    pub subgroup_size: u32,
    /// Maximum hardware vector registers per invocation (`0` if software/unspecified).
    pub max_vgprs: u32,
    /// Bitmask of supported depth/stencil formats (`DEPTH_FMT_*`).
    pub depth_formats: u32,
    /// Virtual address width in bits (`32..=64`).
    pub va_bits: u8,
    /// Short architecture label (e.g. `"RDNA4 (GFX1201)"` or `"Intel (gen 12)"`).
    pub arch_name: String,
    /// Human-readable shader IR/ISA summary string for `VK_KHR_pipeline_executable_properties`.
    pub ir_summary: String,
}

impl BackendProfile {
    /// Default target profile for a given [`BackendId`] and graphics capability level.
    pub fn for_backend(id: BackendId, full_graphics: bool) -> Self {
        match id.vendor {
            GpuVendor::Amd => {
                let arch_name = if id.generation == 0x1201 || id.generation == 0x4609 {
                    "RDNA4 (GFX1201)".to_string()
                } else if id.generation == 0x1036 {
                    "RDNA2 (GFX1036)".to_string()
                } else {
                    format!("AMD (gen 0x{:x})", id.generation)
                };
                // gfx1036 has no stencil attachments yet: depth-only formats.
                let depth_formats = if id.generation == 0x1036 {
                    DEPTH_FMT_D16_UNORM | DEPTH_FMT_D32_SFLOAT
                } else if full_graphics {
                    DEPTH_FMT_D16_UNORM | DEPTH_FMT_D32_SFLOAT | DEPTH_FMT_D32_SFLOAT_S8_UINT
                } else {
                    DEPTH_FMT_D16_UNORM
                        | DEPTH_FMT_D32_SFLOAT
                        | DEPTH_FMT_D32_SFLOAT_S8_UINT
                        | DEPTH_FMT_D24_UNORM_S8_UINT
                };
                let ir_summary = format!("; Atrium {arch_name} wave32 GIR/ISA executable");
                Self {
                    subgroup_size: 32,
                    max_vgprs: 256,
                    depth_formats,
                    va_bits: 48,
                    arch_name,
                    ir_summary,
                }
            }
            GpuVendor::Intel => {
                let arch_name = format!("Intel (gen {})", id.generation);
                Self {
                    subgroup_size: 16,
                    max_vgprs: 128,
                    depth_formats: DEPTH_FMT_D16_UNORM
                        | DEPTH_FMT_D32_SFLOAT
                        | DEPTH_FMT_D32_SFLOAT_S8_UINT
                        | DEPTH_FMT_D24_UNORM_S8_UINT,
                    va_bits: 48,
                    ir_summary: format!("; Atrium {arch_name} subgroup16 GIR/ISA executable"),
                    arch_name,
                }
            }
            GpuVendor::Nvidia => {
                let arch_name = format!("NVIDIA (SM{})", id.generation);
                Self {
                    subgroup_size: 32,
                    max_vgprs: 255,
                    depth_formats: DEPTH_FMT_D16_UNORM
                        | DEPTH_FMT_D32_SFLOAT
                        | DEPTH_FMT_D32_SFLOAT_S8_UINT
                        | DEPTH_FMT_D24_UNORM_S8_UINT,
                    va_bits: 48,
                    ir_summary: format!("; Atrium {arch_name} warp32 GIR/ISA executable"),
                    arch_name,
                }
            }
            GpuVendor::Apple => {
                let arch_name = format!("Apple (M{})", id.generation);
                Self {
                    subgroup_size: 32,
                    max_vgprs: 128,
                    depth_formats: DEPTH_FMT_D16_UNORM
                        | DEPTH_FMT_D32_SFLOAT
                        | DEPTH_FMT_D32_SFLOAT_S8_UINT,
                    va_bits: 48,
                    ir_summary: format!("; Atrium {arch_name} simd32 executable"),
                    arch_name,
                }
            }
            GpuVendor::AtriumGpu | GpuVendor::Software => {
                let arch_name = id.vendor.name().to_string();
                Self {
                    subgroup_size: 1,
                    max_vgprs: 0,
                    depth_formats: DEPTH_FMT_D16_UNORM
                        | DEPTH_FMT_D32_SFLOAT
                        | DEPTH_FMT_D32_SFLOAT_S8_UINT
                        | DEPTH_FMT_D24_UNORM_S8_UINT,
                    va_bits: 48,
                    ir_summary: format!("; Atrium {arch_name} executable"),
                    arch_name,
                }
            }
        }
    }

    /// Return a bounds-checked copy of this profile (clamped numeric fields, NULs stripped,
    /// and strings bounded to [`MAX_PROFILE_ARCH_NAME_BYTES`] / [`MAX_PROFILE_IR_SUMMARY_BYTES`]).
    pub fn sanitized(&self) -> Self {
        Self {
            subgroup_size: self.subgroup_size.clamp(1, 128),
            max_vgprs: self.max_vgprs,
            depth_formats: self.depth_formats,
            va_bits: self.va_bits.clamp(32, 64),
            arch_name: sanitize_bounded_ascii_text(
                &self.arch_name,
                MAX_PROFILE_ARCH_NAME_BYTES,
                "Atrium GPU",
            ),
            ir_summary: sanitize_bounded_ascii_text(
                &self.ir_summary,
                MAX_PROFILE_IR_SUMMARY_BYTES,
                "; Atrium GPU executable",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_wire_roundtrip() {
        for v in [GpuVendor::Amd, GpuVendor::Intel, GpuVendor::Nvidia,
                  GpuVendor::Apple, GpuVendor::AtriumGpu, GpuVendor::Software] {
            assert_eq!(GpuVendor::from_u8(v.as_u8()), Some(v));
        }
        assert_eq!(GpuVendor::from_u8(0), None);
        assert_eq!(GpuVendor::from_u8(99), None);
    }

    #[test]
    fn cache_key_shape() {
        assert_eq!(BackendId::new(GpuVendor::Amd, 12).cache_key(), "amd:12");
        assert_eq!(BackendId::new(GpuVendor::Apple, 4).cache_key(),
                   "apple-moltenvk:4");
        assert_eq!(BackendId::new(GpuVendor::AtriumGpu, 1).cache_key(),
                   "atrium-gpu:1");
    }

    #[test]
    fn backend_profile_defaults_and_sanitize() {
        let amd = BackendProfile::for_backend(BackendId::new(GpuVendor::Amd, 0x1201), true);
        assert_eq!(amd.subgroup_size, 32);
        assert_eq!(amd.max_vgprs, 256);
        assert_eq!(amd.depth_formats & DEPTH_FMT_D24_UNORM_S8_UINT, 0);
        assert_ne!(amd.depth_formats & DEPTH_FMT_D32_SFLOAT_S8_UINT, 0);
        assert_eq!(amd.arch_name, "RDNA4 (GFX1201)");

        let igpu = BackendProfile::for_backend(BackendId::new(GpuVendor::Amd, 0x1036), true);
        assert_eq!(igpu.arch_name, "RDNA2 (GFX1036)");
        assert_eq!(igpu.depth_formats, DEPTH_FMT_D16_UNORM | DEPTH_FMT_D32_SFLOAT);

        let intel = BackendProfile::for_backend(BackendId::new(GpuVendor::Intel, 12), true);
        assert_eq!(intel.subgroup_size, 16);
        assert_ne!(intel.depth_formats & DEPTH_FMT_D24_UNORM_S8_UINT, 0);

        let dirty = BackendProfile {
            subgroup_size: 0,
            max_vgprs: 512,
            depth_formats: DEPTH_FMT_D32_SFLOAT,
            va_bits: 120,
            arch_name: format!("abc\0def{}", "x".repeat(200)),
            ir_summary: format!("\0\0{}", "y".repeat(400)),
        }
        .sanitized();
        assert_eq!(dirty.subgroup_size, 1);
        assert_eq!(dirty.va_bits, 64);
        assert!(!dirty.arch_name.contains('\0'));
        assert!(dirty.arch_name.len() <= MAX_PROFILE_ARCH_NAME_BYTES);
        assert!(!dirty.ir_summary.contains('\0'));
        assert!(dirty.ir_summary.len() <= MAX_PROFILE_IR_SUMMARY_BYTES);
    }
}
