//! The GPU generation this worker compiles and emits for.
//!
//! One worker drives one GPU. The direct backend sets the target once,
//! from `QUERY_CAPS.isa_family`, before it compiles a shader or builds a
//! command stream; until then (and in host tests) it is GFX12. GFX10.3
//! (`Target::Gfx1036`, the Ryzen iGPU) takes compute now; work it cannot
//! do yet is refused by name, never emitted as GFX12.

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

/// Refuse work GFX10.3 does not have yet.
pub(crate) fn require_gfx12(what: &str) -> Result<(), String> {
    if is_gfx10() {
        return Err(format!("{what} is not implemented for RDNA2 (gfx1036) yet"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isa_families_map_to_targets() {
        assert_eq!(for_isa(1), Ok(Target::Gfx12));
        assert_eq!(for_isa(4), Ok(Target::Gfx1036));
        assert!(for_isa(2).is_err());
        assert!(for_isa(0).is_err());
    }
}
