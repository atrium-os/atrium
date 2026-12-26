//! The GPU generation this worker compiles and emits for.
//!
//! One worker drives one GPU. The direct backend sets the target once,
//! from `QUERY_CAPS.isa_family`, before it compiles a shader or builds a
//! command stream; until then (and in host tests) it is GFX12. GFX10.3
//! (`Target::Gfx1036`, the Ryzen iGPU) takes compute now; work it cannot
//! do yet is refused by name, never emitted as GFX12.

use aqueduct_gpu::HandshakeResponse;
use atrium_rdna4_compiler::Target;
use std::sync::OnceLock;

static TARGET: OnceLock<Target> = OnceLock::new();

/// `CAP_ISA` families (`include/atrium/gpu_abi_v2.h`).
const ISA_AMD_RDNA4: u32 = 1;
const ISA_AMD_RDNA2: u32 = 4;

/// The target for a device's `CAP_ISA` family.
pub(crate) fn for_isa(isa_family: u32) -> Result<Target, String> {
    match isa_family {
        ISA_AMD_RDNA4 => Ok(Target::Gfx12),
        ISA_AMD_RDNA2 => Ok(Target::Gfx1036),
        other => Err(format!("ISA family {other} is not an RDNA2 or RDNA4 GPU")),
    }
}

/// Fix the target for this process. A second call with a different target
/// fails: compiled shaders and cache keys from the first would be wrong.
pub(crate) fn set(t: Target) -> Result<(), String> {
    let got = *TARGET.get_or_init(|| t);
    if got != t {
        return Err(format!("this worker already drives {got:?}, not {t:?}"));
    }
    Ok(())
}

pub(crate) fn get() -> Target {
    TARGET.get().copied().unwrap_or(Target::Gfx12)
}

pub(crate) fn is_gfx10() -> bool {
    get() == Target::Gfx1036
}

/// A gfx1036 diagnostic, off by default: `ATRIUM_RDNA2_NO_MSG=1` sets
/// `PRIMGEN_PASSTHRU_NO_MSG` and compiles vertex shaders without
/// GS_ALLOC_REQ, as radv does on this chip.
pub(crate) fn rdna2_no_msg() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_gfx10()
        && *ON.get_or_init(|| {
            let on = std::env::var("ATRIUM_RDNA2_NO_MSG").is_ok_and(|v| v == "1");
            if on {
                log::warn!("geometry engine: PRIMGEN_PASSTHRU_NO_MSG, no GS_ALLOC_REQ (a diagnostic)");
            }
            on
        })
}

/// Refuse work GFX10.3 does not have yet.
pub(crate) fn require_gfx12(what: &str) -> Result<(), String> {
    if is_gfx10() {
        return Err(format!("{what} is not implemented for RDNA2 (gfx1036) yet"));
    }
    Ok(())
}

/// The backend identity a client sees: gfx1036 is its own generation,
/// so a client never takes the iGPU for the R9700.
pub(crate) fn backend_id() -> aqueduct_gpu::backends::BackendId {
    if is_gfx10() {
        super::BACKEND_ID_GFX1036
    } else {
        super::BACKEND_ID
    }
}

/// Capabilities GFX10.3 refuses by name today (ray tracing, 4x MSAA, BC
/// formats, 16-bit and 8-bit shader arithmetic, multiview), so they are
/// not offered on gfx1036.
pub(crate) const GFX10_WITHHELD_CAPS: u64 = HandshakeResponse::CAPS_RAY_QUERY
    | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE
    | HandshakeResponse::CAPS_MSAA_4X
    | HandshakeResponse::CAPS_BC_FORMATS
    | HandshakeResponse::CAPS_SHADER_I64_F16
    | HandshakeResponse::CAPS_SHADER_I8_I16_DOT
    | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS;

/// `caps` as this worker's target can honour them.
pub(crate) fn offered_caps(caps: u64, t: Target) -> u64 {
    if t == Target::Gfx1036 {
        caps & !GFX10_WITHHELD_CAPS
    } else {
        caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gfx1036_withholds_what_it_refuses() {
        let all = u64::MAX;
        let g10 = offered_caps(all, Target::Gfx1036);
        for c in [
            HandshakeResponse::CAPS_RAY_QUERY,
            HandshakeResponse::CAPS_RAY_TRACING_PIPELINE,
            HandshakeResponse::CAPS_MSAA_4X,
            HandshakeResponse::CAPS_BC_FORMATS,
            HandshakeResponse::CAPS_SHADER_I64_F16,
            HandshakeResponse::CAPS_SHADER_I8_I16_DOT,
            HandshakeResponse::CAPS_MULTIVIEW_SUBPASS,
        ] {
            assert_eq!(g10 & c, 0, "gfx1036 offers {c:#x}");
        }
        assert_ne!(g10 & HandshakeResponse::CAPS_FULL_GRAPHICS, 0);
        assert_eq!(offered_caps(all, Target::Gfx12), all);
    }

    #[test]
    fn isa_families_map_to_targets() {
        assert_eq!(for_isa(1), Ok(Target::Gfx12));
        assert_eq!(for_isa(4), Ok(Target::Gfx1036));
        assert!(for_isa(2).is_err());
        assert!(for_isa(0).is_err());
    }
}
