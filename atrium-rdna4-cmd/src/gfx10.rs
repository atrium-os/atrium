//! Compute dispatches for RDNA2 (GFX10.3, gfx1036).
//!
//! The SH registers a compute dispatch writes sit at the same offsets on
//! GC 10.3 as on GC 12 (`COMPUTE_PGM_LO` is `SET_SH` 0x20c on both, GC
//! segment 0 at 0x1260 on both), and `ACQUIRE_MEM`, `EVENT_WRITE` and
//! `DISPATCH_DIRECT` have the same layout, so [`crate::Blob`] serves both.
//! What differs is in the fields:
//!
//! * `COMPUTE_PGM_RSRC1`: bits 21 and 23 are `DX10_CLAMP` and `IEEE_MODE`
//!   (GFX12 reuses them). Both stay 0: without IEEE mode `v_min/max_f32`
//!   return the number when one operand is a NaN, as GFX12's `_NUM` ops do.
//! * `COMPUTE_PGM_RSRC2`: the workgroup id goes to the three SGPRs after the
//!   user SGPRs (`TGID_X/Y/Z_EN`), and `TIDIG_COMP_CNT` = 2 puts the local
//!   id in `v0`-`v2` (the compiler's prologue packs it, see
//!   `atrium_rdna4_compiler::emit10`).
//! * `COMPUTE_PGM_RSRC3` has no instruction prefetch size; there is no
//!   `COMPUTE_DISPATCH_INTERLEAVE`.
//! * Scratch is set up by the shader on GFX10 (`FLAT_SCRATCH`), which the
//!   compiler does not do yet: a dispatch with scratch is refused.

use crate::regs;
use crate::{op, Blob, Dispatch, IndirectDispatch, LDS_SIZE_UNIT, VA_LIMIT};

/// `COMPUTE_PGM_RSRC1.FLOAT_MODE`: round to nearest even, f32 and f16/f64
/// denormals kept (as for GFX12).
const FLOAT_MODE: u32 = 0xf0;

/// Why a GFX10.3 dispatch was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub &'static str);

fn emit_compute_state(
    b: &mut Blob,
    shader_va: u64,
    vgprs: u32,
    user_sgprs: &[u32],
    threads: [u32; 3],
    start: [u32; 3],
    wave32: bool,
    wgp_mode: bool,
    lds_bytes: u32,
    has_scratch: bool,
) -> Result<(), Refused> {
    use regs::*;
    if shader_va == 0
        || shader_va & 0xff != 0
        || shader_va.checked_add(256).is_none_or(|e| e > VA_LIMIT)
    {
        return Err(Refused("shader VA must be 256-byte aligned and in range"));
    }
    if user_sgprs.len() > 16 {
        return Err(Refused("more than 16 user SGPRs"));
    }
    if lds_bytes > 64 * 1024 {
        return Err(Refused("LDS is 64 KiB per workgroup"));
    }
    if has_scratch {
        return Err(Refused("scratch on GFX10.3"));
    }
    if !wave32 {
        return Err(Refused("wave64 on GFX10.3"));
    }
    if !(1..=256).contains(&vgprs) || threads.contains(&0) {
        return Err(Refused("VGPR or thread count out of range"));
    }
    // Wave32: VGPRs in granules of 8.
    let vgpr_field = vgprs.max(3).div_ceil(8) - 1;
    let rsrc1 = (vgpr_field << compute_pgm_rsrc1::VGPRS_SHIFT)
        | (FLOAT_MODE << compute_pgm_rsrc1::FLOAT_MODE_SHIFT)
        | (u32::from(wgp_mode) << compute_pgm_rsrc1::WGP_MODE_SHIFT)
        | (1 << compute_pgm_rsrc1::MEM_ORDERED_SHIFT)
        | (1 << compute_pgm_rsrc1::FWD_PROGRESS_SHIFT);
    let rsrc2 = ((user_sgprs.len() as u32) << compute_pgm_rsrc2::USER_SGPR_SHIFT)
        | compute_pgm_rsrc2::TGID_X_EN_MASK
        | compute_pgm_rsrc2::TGID_Y_EN_MASK
        | compute_pgm_rsrc2::TGID_Z_EN_MASK
        | (2 << compute_pgm_rsrc2::TIDIG_COMP_CNT_SHIFT)
        | (lds_bytes.div_ceil(LDS_SIZE_UNIT) << compute_pgm_rsrc2::LDS_SIZE_SHIFT);
    b.set_sh(COMPUTE_PGM_LO, &[(shader_va >> 8) as u32, (shader_va >> 40) as u32]);
    b.set_sh(COMPUTE_PGM_RSRC1, &[rsrc1, rsrc2]);
    b.set_sh(COMPUTE_PGM_RSRC3, &[0]);
    b.set_sh(COMPUTE_RESOURCE_LIMITS, &[0]);
    b.set_sh(COMPUTE_TMPRING_SIZE, &[0]);
    for se in [
        COMPUTE_STATIC_THREAD_MGMT_SE0,
        COMPUTE_STATIC_THREAD_MGMT_SE1,
        COMPUTE_STATIC_THREAD_MGMT_SE2,
        COMPUTE_STATIC_THREAD_MGMT_SE3,
    ] {
        b.set_sh(se, &[0xffff_ffff]);
    }
    b.set_sh(COMPUTE_START_X, &start);
    b.set_sh(COMPUTE_NUM_THREAD_X, &threads);
    if !user_sgprs.is_empty() {
        b.set_sh(COMPUTE_USER_DATA_0, user_sgprs);
    }
    Ok(())
}

/// Append the state and launch of `d` to `b`, workgroup ids from `start`
/// (see [`crate::emit_dispatch_at`]). User SGPRs at most 16
/// (`COMPUTE_USER_DATA_0..15`); the three workgroup-id SGPRs are system
/// SGPRs the SPI loads after them, outside that limit.
pub fn emit_dispatch_at(b: &mut Blob, d: &Dispatch, start: [u32; 3]) -> Result<(), Refused> {
    use regs::compute_dispatch_initiator;
    let end: [u32; 3] = {
        let mut e = [0; 3];
        for i in 0..3 {
            e[i] = start[i].checked_add(d.groups[i]).ok_or(Refused("workgroup end id overflows"))?;
        }
        e
    };
    emit_compute_state(
        b,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        start,
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch.is_some(),
    )?;
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | if start == [0; 3] { 1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT } else { 0 }
        | (1 << compute_dispatch_initiator::CS_W32_EN_SHIFT);
    b.packet(op::DISPATCH_DIRECT, &[end[0], end[1], end[2], initiator]);
    Ok(())
}

/// Append GFX10.3 state and an indirect compute dispatch (`DISPATCH_INDIRECT`) to `b`.
///
/// On a compute ring (`b.is_compute()`), emits the 3-dword MEC `DISPATCH_INDIRECT`
/// carrying `[va_lo, va_hi, initiator]`. On a graphics ring (`!b.is_compute()`),
/// emits `SET_BASE(1, indirect_va)` followed by the 2-dword `DISPATCH_INDIRECT(0, initiator)`.
pub fn dispatch_indirect(b: &mut Blob, d: &IndirectDispatch) -> Result<(), Refused> {
    if !b.is_compute() {
        return emit_dispatch_indirect_gfx(b, d);
    }
    use regs::compute_dispatch_initiator;
    if d.indirect_va == 0
        || d.indirect_va & 3 != 0
        || d.indirect_va.checked_add(12).is_none_or(|e| e > VA_LIMIT)
    {
        return Err(Refused("invalid indirect dispatch buffer VA"));
    }
    emit_compute_state(
        b,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        [0; 3],
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch.is_some(),
    )?;
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | (1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT)
        | (1 << compute_dispatch_initiator::CS_W32_EN_SHIFT);
    b.packet(
        op::DISPATCH_INDIRECT,
        &[d.indirect_va as u32, (d.indirect_va >> 32) as u32, initiator],
    );
    Ok(())
}

/// Append a GFX10.3 indirect compute dispatch onto a **graphics-ring** `Blob`,
/// tagging `COMPUTE_*` `SET_SH_REG`, `SET_BASE(1, indirect_va)`, and
/// `DISPATCH_INDIRECT` packets with `shader_type = 1` (compute) so the CP
/// updates the compute indirect base register rather than the graphics one.
pub fn emit_dispatch_indirect_gfx(b: &mut Blob, d: &IndirectDispatch) -> Result<(), Refused> {
    use regs::compute_dispatch_initiator;
    if d.indirect_va == 0
        || d.indirect_va & 3 != 0
        || d.indirect_va.checked_add(12).is_none_or(|e| e > VA_LIMIT)
    {
        return Err(Refused("invalid indirect dispatch buffer VA"));
    }
    let mut sh = Blob::compute();
    emit_compute_state(
        &mut sh,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        [0; 3],
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch.is_some(),
    )?;
    b.dw.extend_from_slice(&sh.dw);
    // SET_BASE(base_index=1, indirect_va) with shader_type=1 sets the compute
    // indirect dispatch base on the GFX ring (shader_type=0 only sets draw-indirect).
    let mut base = Blob::compute();
    base.packet(
        op::SET_BASE,
        &[1, d.indirect_va as u32, (d.indirect_va >> 32) as u32],
    );
    b.dw.extend_from_slice(&base.dw);
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | (1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT)
        | (1 << compute_dispatch_initiator::CS_W32_EN_SHIFT);
    let mut launch = Blob::compute();
    launch.packet(op::DISPATCH_INDIRECT, &[0, initiator]);
    b.dw.extend_from_slice(&launch.dw);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d() -> Dispatch {
        Dispatch {
            shader_va: 0x1_0000_0000,
            vgprs: 4,
            user_sgprs: vec![0x2000, 1],
            threads: [64, 1, 1],
            groups: [1, 1, 1],
            wave32: true,
            wgp_mode: false,
            lds_bytes: 0,
            scratch: None,
        }
    }

    fn ind() -> IndirectDispatch {
        IndirectDispatch {
            shader_va: 0x1_0000_0000,
            vgprs: 16,
            user_sgprs: vec![0x2000, 1],
            threads: [8, 8, 1],
            indirect_va: 0x2_0000_1000,
            wave32: true,
            wgp_mode: false,
            lds_bytes: 256,
            scratch: None,
        }
    }

    /// The registers stage 4's hand-built gfx1036 dispatch used
    /// (`atrium-gpu-amd/tests/si_w42_gfx1036.h`), which ran on the iGPU.
    #[test]
    fn matches_the_hand_built_dispatch() {
        let mut b = Blob::compute();
        emit_dispatch_at(&mut b, &d(), [0; 3]).unwrap();
        let dw = &b.dw;
        let find = |off: u32| dw.windows(2).position(|w| w[0] >> 8 & 0xff == op::SET_SH_REG && w[1] == off).map(|i| dw[i + 2]);
        assert_eq!(find(0x20c), Some(0x0100_0000));
        let rsrc2 = dw[dw.windows(2).position(|w| w[1] == 0x212).unwrap() + 3];
        assert_eq!(rsrc2 & 0x3e, 2 << 1, "two user SGPRs");
        assert_eq!(rsrc2 >> 7 & 7, 7, "TGID X/Y/Z");
        assert_eq!(rsrc2 >> 11 & 3, 2, "TIDIG_COMP_CNT");
        assert_eq!(find(0x240), Some(0x2000));
        assert_eq!(&dw[dw.len() - 4..], &[1, 1, 1, 0x8005]);
    }

    #[test]
    fn refuses_what_gfx10_cannot_run() {
        let mut b = Blob::compute();
        let mut x = d();
        x.user_sgprs = vec![0; 17];
        assert!(emit_dispatch_at(&mut b, &x, [0; 3]).is_err());
        let mut x = d();
        x.scratch = Some(crate::Scratch { va: 0x1000, wave_bytes: 256, waves: 1 });
        assert!(emit_dispatch_at(&mut b, &x, [0; 3]).is_err());
        assert!(b.dw.is_empty(), "nothing emitted for a refused dispatch");
    }

    #[test]
    fn gfx10_dispatch_indirect_emits_mec_gfx_and_refuses_bad_args() {
        let x = ind();

        // MEC compute ring: 3-dword DISPATCH_INDIRECT carrying va_lo, va_hi, initiator.
        let mut bc = Blob::compute();
        dispatch_indirect(&mut bc, &x).unwrap();
        let n = bc.dw.len();
        assert_eq!(bc.dw[n - 4], bc.header(op::DISPATCH_INDIRECT, 3));
        assert_eq!(bc.dw[n - 3], 0x0000_1000);
        assert_eq!(bc.dw[n - 2], 0x2);
        assert_eq!(bc.dw[n - 1], 0x8005);

        // GFX ring embedded form: compute SET_SH_REG, compute SET_BASE, compute DISPATCH_INDIRECT.
        let mut bg = Blob::default();
        emit_dispatch_indirect_gfx(&mut bg, &x).unwrap();
        let ng = bg.dw.len();
        assert_ne!(bg.dw[0] & (1 << 1), 0, "SET_SH_REG must have shader_type=1 on GFX ring");
        assert_eq!(bg.dw[ng - 7], Blob::compute().header(op::SET_BASE, 3));
        assert_eq!(bg.dw[ng - 6], 1);
        assert_eq!(bg.dw[ng - 5], 0x0000_1000);
        assert_eq!(bg.dw[ng - 4], 0x2);
        assert_eq!(bg.dw[ng - 3], Blob::compute().header(op::DISPATCH_INDIRECT, 2));
        assert_eq!(bg.dw[ng - 2], 0);
        assert_eq!(bg.dw[ng - 1], 0x8005);

        // dispatch_indirect on a GFX-ring Blob must emit the exact same shader_type=1 stream.
        let mut bg_direct = Blob::default();
        dispatch_indirect(&mut bg_direct, &x).unwrap();
        assert_eq!(bg_direct.dw, bg.dw);

        // Fail-closed on unaligned indirect_va, wave64, and scratch.
        let mut bad = Blob::compute();
        assert!(dispatch_indirect(&mut bad, &IndirectDispatch { indirect_va: 0x1002, ..x.clone() }).is_err());
        assert!(dispatch_indirect(&mut bad, &IndirectDispatch { wave32: false, ..x.clone() }).is_err());
        assert!(dispatch_indirect(
            &mut bad,
            &IndirectDispatch {
                scratch: Some(crate::Scratch { va: 0x1000, wave_bytes: 256, waves: 1 }),
                ..x
            }
        )
        .is_err());
        assert!(bad.dw.is_empty());
    }
}
