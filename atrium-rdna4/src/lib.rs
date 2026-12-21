//! atrium-rdna4: SPIR-V compute kernels on RDNA4 (and, with
//! [`Options::target`] [`Target::Gfx1036`], the RDNA2 iGPU) without a
//! Vulkan driver.
//!
//! Compile once with [`Kernel::from_spirv`], upload [`Kernel::code`] to a
//! 256-byte-aligned GPU address, then [`Kernel::record`] a dispatch into a
//! PM4 [`Blob`] for each launch. Submission (and buffer allocation) is the
//! caller's: frescod uses atrium-gpu-rs, the oracle uses amdgpu on Linux.
//!
//! Resource binding is by address. The compute ABI (see
//! [`atrium_rdna4_compiler::Abi`]) passes each storage buffer's 64-bit GPU
//! address and, if the kernel has push constants, the address of a buffer
//! holding the push-constant block. Workgroup memory comes from LDS.
//!
//! ```ignore
//! let k = Kernel::from_spirv(&spv, &Options::default())?;
//! upload(code_va, &k.code());
//! let mut ib = Blob::compute();
//! ib.acquire_all(); // once per IB: invalidate shader caches after uploads
//! k.record(&mut ib, code_va, &[((0, 0), scene_va), ((0, 1), tiles_va)], Some(push_va), [n, 1, 1])?;
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub use atrium_rdna4_cmd::{Blob, Dispatch, Scratch};
pub use atrium_rdna4_compiler::{Abi, Binary, Target};

/// Why a kernel could not be built or recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The SPIR-V frontend rejected the module.
    Frontend(String),
    /// Building or verifying GIR failed.
    Gir(String),
    /// The RDNA4 backend rejected the kernel.
    Compile(String),
    /// A dispatch was recorded without a buffer or push block the kernel uses.
    Binding(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

/// Build options.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Entry point index in the module.
    pub entry: usize,
    /// Spec-constant overrides (SpecId → value bits).
    pub spec_overrides: std::collections::HashMap<u32, u32>,
    /// VGPR budget (default 256); values beyond it spill to scratch.
    pub max_vgprs: Option<u32>,
    /// SGPR budget (default 106); values beyond it spill into VGPR lanes.
    pub max_sgprs: Option<u32>,
    /// The machine to compile for (default RDNA4).
    pub target: Target,
}

/// A compiled compute kernel.
#[derive(Debug, Clone)]
pub struct Kernel {
    /// Entry-point name.
    pub name: String,
    /// The machine code and its ABI.
    pub bin: Binary,
    /// The machine it was compiled for.
    pub target: Target,
}

/// Required alignment of the code's GPU address.
pub const CODE_ALIGN: u64 = 256;

impl Kernel {
    /// Compile entry point `opts.entry` of a SPIR-V module.
    pub fn from_spirv(spirv: &[u8], opts: &Options) -> Result<Kernel, Error> {
        let fo = atrium_spv_frontend::Options { spec_overrides: opts.spec_overrides.clone(), native_subgroups: true, builtin_blocks: true };
        let m = atrium_spv_frontend::translate_with_options(spirv, &fo).map_err(|e| Error::Frontend(format!("{e:?}")))?;
        let mut g = atrium_gir::build::build(&m, opts.entry).map_err(|e| Error::Gir(format!("{e:?}")))?;
        if g.stage != atrium_gir::Stage::Compute {
            return Err(Error::Gir(format!("{:?} entry point is not a compute kernel", g.stage)));
        }
        atrium_gir::passes::optimize(&mut g);
        atrium_gir::verify::verify(&g).map_err(|e| Error::Gir(format!("{e:?}")))?;
        let co = atrium_rdna4_compiler::Options {
            max_vgprs: opts.max_vgprs.unwrap_or(256),
            max_sgprs: opts.max_sgprs.unwrap_or(106),
            target: opts.target,
            ..Default::default()
        };
        let bin = atrium_rdna4_compiler::compile_with(&g, &co).map_err(|e| Error::Compile(format!("{e:?}")))?;
        Ok(Kernel { name: g.name.clone(), bin, target: opts.target })
    }

    /// The code as bytes, to upload at a [`CODE_ALIGN`]-aligned address.
    pub fn code(&self) -> Vec<u8> {
        self.bin.code.iter().flat_map(|d| d.to_le_bytes()).collect()
    }

    /// Storage buffers the kernel reads or writes, as (set, binding).
    pub fn buffers(&self) -> &[(u32, u32)] {
        &self.bin.abi.buffers
    }

    /// True if the kernel reads push constants (pass `push_va` to
    /// [`Kernel::record`]).
    pub fn uses_push_constants(&self) -> bool {
        self.bin.abi.push
    }

    /// True if the compute kernel reads `gl_NumWorkGroups`.
    pub fn uses_num_workgroups(&self) -> bool {
        self.bin.abi.num_workgroups
    }

    /// First user SGPR carrying `(num_workgroups.x, .y, .z)` when the kernel
    /// reads `gl_NumWorkGroups`, matching [`atrium_rdna4_compiler::Abi::num_workgroups_sgpr`].
    pub fn num_workgroups_sgpr(&self) -> Option<u8> {
        self.bin.abi.num_workgroups_sgpr()
    }

    /// Workgroup size.
    pub fn local_size(&self) -> [u32; 3] {
        self.bin.local_size
    }

    /// Scratch bytes per wave the kernel needs (0: none). A ring of
    /// `waves` such slots is passed to [`Kernel::dispatch_with`].
    pub fn scratch_wave_bytes(&self) -> u32 {
        if self.bin.scratch_dwords == 0 { 0 } else { Scratch::wave_bytes(self.bin.scratch_dwords, 32) }
    }

    /// The dispatch for `groups` workgroups, with `buffers` mapping each
    /// (set, binding) the kernel uses to its GPU address and `push_va` the
    /// address of the push-constant block. Extra buffers are ignored.
    /// Kernels that spill need [`Kernel::dispatch_with`].
    pub fn dispatch(&self, code_va: u64, buffers: &[((u32, u32), u64)], push_va: Option<u64>, groups: [u32; 3]) -> Result<Dispatch, Error> {
        self.dispatch_with(code_va, buffers, push_va, groups, None)
    }

    /// [`Kernel::dispatch`] with a scratch ring of `waves` slots at
    /// `scratch_va` (256-byte aligned, [`Kernel::scratch_wave_bytes`] ×
    /// `waves` bytes), required when the kernel spills.
    pub fn dispatch_with(&self, code_va: u64, buffers: &[((u32, u32), u64)], push_va: Option<u64>, groups: [u32; 3], scratch: Option<(u64, u32)>) -> Result<Dispatch, Error> {
        let wave_bytes = self.scratch_wave_bytes();
        let scratch = validate_scratch_ring(wave_bytes, scratch, self.bin.scratch_dwords)?;
        validate_code_span(code_va, self.bin.code.len())?;
        let mut user = vec![];
        for b in &self.bin.abi.buffers {
            let va = buffers.iter().find(|(k, _)| k == b).map(|(_, va)| *va).ok_or_else(|| Error::Binding(format!("no address for buffer (set {}, binding {})", b.0, b.1)))?;
            user.extend([va as u32, (va >> 32) as u32]);
        }
        if self.bin.abi.push {
            let va = push_va.ok_or_else(|| Error::Binding("kernel reads push constants but no push block address was given".into()))?;
            user.extend([va as u32, (va >> 32) as u32]);
        }
        if self.bin.abi.num_workgroups {
            user.extend(groups);
        }
        debug_assert_eq!(user.len(), usize::from(self.bin.abi.user_sgprs()));
        Ok(Dispatch {
            shader_va: code_va,
            vgprs: self.bin.vgprs,
            user_sgprs: user,
            threads: self.bin.local_size,
            groups,
            wave32: true,
            wgp_mode: false,
            lds_bytes: self.bin.lds_bytes,
            scratch,
        })
    }

    /// Append the state and launch for a dispatch (see [`Kernel::dispatch`])
    /// to `ib`.
    pub fn record(&self, ib: &mut Blob, code_va: u64, buffers: &[((u32, u32), u64)], push_va: Option<u64>, groups: [u32; 3]) -> Result<(), Error> {
        self.record_at(ib, code_va, buffers, push_va, [0; 3], groups)
    }

    /// Like [`Kernel::record`], for workgroup ids `start .. start + groups`
    /// of a larger grid (COMPUTE_START_X/Y/Z).
    pub fn record_at(&self, ib: &mut Blob, code_va: u64, buffers: &[((u32, u32), u64)], push_va: Option<u64>, start: [u32; 3], groups: [u32; 3]) -> Result<(), Error> {
        validate_grid_range(start, groups)?;
        let d = self.dispatch(code_va, buffers, push_va, groups)?;
        match self.target {
            Target::Gfx12 => atrium_rdna4_cmd::emit_dispatch_at(ib, &d, start),
            Target::Gfx1036 => atrium_rdna4_cmd::gfx10::emit_dispatch_at(ib, &d, start).map_err(|e| Error::Binding(format!("gfx1036 dispatch: {}", e.0)))?,
        }
        Ok(())
    }
}

/// Pure check that a compiled shader binary fits in the GPU VA space at a
/// [`CODE_ALIGN`]-aligned `code_va` without `u64` wraparound.
#[inline]
pub(crate) fn code_span_ok(code_va: u64, code_dwords: usize) -> bool {
    if code_va % CODE_ALIGN != 0 {
        return false;
    }
    let Some(code_bytes) = u64::try_from(code_dwords).ok().and_then(|n| n.checked_mul(4)) else {
        return false;
    };
    code_va.checked_add(code_bytes).is_some()
}

/// Validates that a compiled shader binary fits in the GPU virtual address
/// space at a [`CODE_ALIGN`]-aligned `code_va`.
pub(crate) fn validate_code_span(code_va: u64, code_dwords: usize) -> Result<(), Error> {
    if !code_span_ok(code_va, code_dwords) {
        if code_va % CODE_ALIGN != 0 {
            return Err(Error::Binding(format!("code address {code_va:#x} is not {CODE_ALIGN}-byte aligned")));
        }
        return Err(Error::Binding(format!("code range {code_va:#x} + {} dwords overflows GPU address space", code_dwords)));
    }
    Ok(())
}

/// Pure check returning a bounded [`Scratch`] config when `wave_bytes > 0`,
/// or `None` when no scratch is needed or inputs are misaligned/zero/overflowing.
#[inline]
pub(crate) fn checked_scratch_ring(wave_bytes: u32, va: u64, waves: u32) -> Option<Scratch> {
    if wave_bytes == 0 || va % CODE_ALIGN != 0 || waves == 0 {
        return None;
    }
    let total = u64::from(wave_bytes).checked_mul(u64::from(waves))?;
    va.checked_add(total)?;
    Some(Scratch { va, wave_bytes, waves })
}

/// Validates a spill scratch ring `(va, waves)` when `wave_bytes > 0`.
pub(crate) fn validate_scratch_ring(
    wave_bytes: u32,
    scratch: Option<(u64, u32)>,
    scratch_dwords: u32,
) -> Result<Option<Scratch>, Error> {
    if wave_bytes == 0 {
        return Ok(None);
    }
    let Some((va, waves)) = scratch else {
        return Err(Error::Binding(format!(
            "kernel spills ({scratch_dwords} dwords per lane) but no scratch ring was given"
        )));
    };
    checked_scratch_ring(wave_bytes, va, waves)
        .map(Some)
        .ok_or_else(|| {
            Error::Binding(format!(
                "invalid scratch ring (va={va:#x}, wave_bytes={wave_bytes}, waves={waves})"
            ))
        })
}

/// Pure check that `start[i] + groups[i]` does not wrap `u32` on any axis.
#[inline]
pub(crate) fn grid_range_ok(start: [u32; 3], groups: [u32; 3]) -> bool {
    start[0].checked_add(groups[0]).is_some()
        && start[1].checked_add(groups[1]).is_some()
        && start[2].checked_add(groups[2]).is_some()
}

/// Validates that `start[i] + groups[i]` does not wrap `u32` on any axis.
pub(crate) fn validate_grid_range(start: [u32; 3], groups: [u32; 3]) -> Result<(), Error> {
    if !grid_range_ok(start, groups) {
        return Err(Error::Binding(format!(
            "workgroup range start={start:?} + groups={groups:?} overflows u32"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn validates_code_span_alignment_and_va_overflow() {
        assert!(validate_code_span(0x1000, 16).is_ok());
        assert!(validate_code_span(0x1004, 16).is_err());
        assert!(validate_code_span(u64::MAX - 255, 1024).is_err());
    }

    #[test]
    fn validates_scratch_ring_alignment_waves_and_overflow() {
        assert_eq!(validate_scratch_ring(0, None, 0).unwrap(), None);
        assert!(validate_scratch_ring(1024, None, 4).is_err());
        assert!(validate_scratch_ring(1024, Some((0x1004, 4)), 4).is_err());
        assert!(validate_scratch_ring(1024, Some((0x1000, 0)), 4).is_err());
        assert!(validate_scratch_ring(1024 * 1024, Some((u64::MAX - 255, 1024)), 4).is_err());
        assert!(validate_scratch_ring(1024, Some((0x2000, 32)), 4).unwrap().is_some());
    }

    #[test]
    fn validates_grid_range_without_u32_wrap() {
        assert!(validate_grid_range([10, 20, 30], [5, 5, 5]).is_ok());
        assert!(validate_grid_range([u32::MAX, 0, 0], [1, 0, 0]).is_err());
        assert!(validate_grid_range([0, u32::MAX - 2, 0], [0, 3, 0]).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_code_span_soundness() {
        let va: u64 = kani::any();
        let dwords: u32 = kani::any();
        if code_span_ok(va, dwords as usize) {
            assert!(va % CODE_ALIGN == 0);
            assert!(va.checked_add(u64::from(dwords) * 4).is_some());
        }
    }

    #[kani::proof]
    fn verify_scratch_ring_soundness() {
        let wave_bytes: u32 = kani::any();
        let va: u64 = kani::any();
        let waves: u32 = kani::any();
        if let Some(s) = checked_scratch_ring(wave_bytes, va, waves) {
            assert!(s.wave_bytes > 0);
            assert!(s.waves > 0);
            assert!(s.va % CODE_ALIGN == 0);
            let total = u64::from(s.wave_bytes).checked_mul(u64::from(s.waves)).unwrap();
            assert!(s.va.checked_add(total).is_some());
        }
    }

    #[kani::proof]
    fn verify_grid_range_no_overflow() {
        let sx: u32 = kani::any();
        let gx: u32 = kani::any();
        if grid_range_ok([sx, 0, 0], [gx, 0, 0]) {
            assert!(sx.checked_add(gx).is_some());
        }
    }
}
