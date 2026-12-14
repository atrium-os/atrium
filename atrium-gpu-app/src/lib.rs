//! atrium-gpu-app — the broker side of the app GPU path (F6).
//!
//! An app that brings its own shaders compiles them in its own jail and hands
//! the broker two things through sealed memory slots (docs/spec/gpu-app-path-f6.md):
//!
//! - **code**: a 64-byte [`CodeHeader`] followed by RDNA4 machine code;
//! - **work**: a list of fixed-size [`OP_RECORD`] records from a closed set
//!   (bind code, set user SGPRs, dispatch, barrier).
//!
//! The machine code is untrusted. It runs under the app's own VMID, in a VM
//! holding only the app's buffers, so the GPU MMU is what confines it. This
//! crate makes sure nothing else the app sends can do more:
//!
//! - every field of the header is checked against hardware limits before it
//!   reaches a register;
//! - the app never writes a PM4 packet. [`build`] writes all of them from
//!   checked values, so app bytes reach the CP only as register values the
//!   broker chose to program (SH state for one compute dispatch);
//! - malformed input is refused with a [`Refusal`]; nothing here panics on
//!   app input, because a panic in the broker is a desktop-wide outage.
//!
//! The broker appends its own end-of-pipe fence after the blob and submits it
//! into the app's VM; the driver's hang watchdog bounds how long it can run.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use atrium_rdna4_cmd::{emit_dispatch_at, Blob, Dispatch, Scratch};

/// "AGPC": atrium GPU program code.
pub const CODE_MAGIC: [u8; 4] = *b"AGPC";
/// The only header version so far.
pub const CODE_VERSION: u32 = 1;
/// Architecture ids, as the GPU channel's `HELLO` reports the broker's GPU
/// and each code header names the GPU it was built for. They are the
/// driver's CAP_ISA families (`ATRIUM_GPU_ISA_*` in gpu_abi_v2.h). The record set and
/// the channel are the same for every architecture; the code header layout
/// and the packet builder are per architecture (see [`session::Arch`]).
pub const ARCH_RDNA4: u32 = 1;
/// Size of [`CodeHeader`] on the wire.
pub const CODE_HEADER_SIZE: usize = 64;
/// Size of one work record on the wire.
pub const OP_RECORD: usize = 80;

/// One app's GPU context, broker side (F6 G2).
pub mod session;

/// Hardware and policy limits the broker enforces.
pub mod limits {
    /// Largest code body accepted (bytes).
    pub const MAX_CODE_BYTES: u32 = 1 << 20;
    /// VGPRs per lane a wave may ask for (RDNA4 wave32 VGPR file).
    pub const MAX_VGPRS: u32 = 256;
    /// User SGPRs the dispatch can preload (COMPUTE_USER_DATA_0..15).
    pub const MAX_USER_SGPRS: u32 = 16;
    /// LDS per workgroup (bytes).
    pub const MAX_LDS_BYTES: u32 = 64 * 1024;
    /// Threads per workgroup.
    pub const MAX_THREADS: u32 = 1024;
    /// Per-dimension thread count limit (the local id packs 10 bits per axis).
    pub const MAX_THREADS_PER_AXIS: u32 = 1024;
    /// Scratch dwords per lane.
    pub const MAX_SCRATCH_DWORDS: u32 = 4096;
    /// Workgroups in one dispatch (product of the three counts).
    pub const MAX_GROUPS: u64 = 1 << 24;
    /// Records in one submission.
    pub const MAX_RECORDS: usize = 256;
    /// Dispatches in one submission.
    pub const MAX_DISPATCHES: usize = 64;
}

/// Why the broker refused something an app sent. The index, where present, is
/// the record number in the submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)] // fields: `index` is the record number, the rest as named
pub enum Refusal {
    /// The slot is shorter than what it claims to hold.
    Truncated,
    /// Wrong magic.
    BadMagic,
    /// Unknown header version.
    BadVersion(u32),
    /// Code built for another GPU architecture than the broker's.
    WrongArch(u32),
    /// A reserved field or flag bit is not zero.
    Reserved,
    /// Code size is zero, not a multiple of 4, or over the limit.
    CodeSize(u32),
    /// VGPR count out of range.
    Vgprs(u32),
    /// User SGPR count out of range.
    UserSgprs(u32),
    /// LDS size over the limit.
    Lds(u32),
    /// Thread counts zero or over the limit.
    Threads([u32; 3]),
    /// Scratch request over the limit.
    Scratch(u32),
    /// The record list is empty, too long, or not a whole number of records.
    RecordCount(usize),
    /// Unknown opcode.
    UnknownOp { index: usize, op: u32 },
    /// A record's unused bytes are not zero.
    RecordPadding { index: usize },
    /// The code id is not one of this app's.
    UnknownCode { index: usize, code: u32 },
    /// A dispatch with no code bound.
    NoCode { index: usize },
    /// USER_SGPRS count out of range.
    SgprCount { index: usize, count: u32 },
    /// The user SGPRs set do not match what the bound code declares.
    SgprMismatch { index: usize, set: u32, declared: u32 },
    /// Workgroup counts zero, overflowing, or over the limit.
    Groups { index: usize },
    /// Too many dispatches in one submission.
    TooManyDispatches,
}

/// What an app declares about one piece of code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeHeader {
    /// Bytes of machine code after the header.
    pub code_bytes: u32,
    /// VGPRs per lane.
    pub vgprs: u32,
    /// User SGPRs the code expects preloaded (s0..).
    pub user_sgprs: u32,
    /// LDS per workgroup, bytes.
    pub lds_bytes: u32,
    /// Scratch dwords per lane (0 = none).
    pub scratch_dwords: u32,
    /// Threads per workgroup.
    pub threads: [u32; 3],
    /// Wave32 (else wave64).
    pub wave32: bool,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl CodeHeader {
    /// Wire layout, little-endian:
    ///
    /// | off | field |
    /// |---|---|
    /// | 0 | magic `AGPC` |
    /// | 4 | version (1) |
    /// | 8 | code_bytes |
    /// | 12 | vgprs |
    /// | 16 | user_sgprs |
    /// | 20 | lds_bytes |
    /// | 24 | scratch_dwords |
    /// | 28 | threads x, y, z |
    /// | 40 | flags: bit 0 wave32, the rest zero |
    /// | 44 | architecture ([`ARCH_RDNA4`]) |
    /// | 48..64 | reserved, zero |
    ///
    /// Parses and checks a code slot, returning the header and the code.
    pub fn parse(slot: &[u8]) -> Result<(CodeHeader, &[u8]), Refusal> {
        use limits::*;
        if slot.len() < CODE_HEADER_SIZE {
            return Err(Refusal::Truncated);
        }
        if slot[0..4] != CODE_MAGIC {
            return Err(Refusal::BadMagic);
        }
        let version = le32(slot, 4);
        if version != CODE_VERSION {
            return Err(Refusal::BadVersion(version));
        }
        let flags = le32(slot, 40);
        if le32(slot, 44) != ARCH_RDNA4 {
            return Err(Refusal::WrongArch(le32(slot, 44)));
        }
        if flags & !1 != 0 || slot[48..64].iter().any(|&b| b != 0) {
            return Err(Refusal::Reserved);
        }
        let h = CodeHeader {
            code_bytes: le32(slot, 8),
            vgprs: le32(slot, 12),
            user_sgprs: le32(slot, 16),
            lds_bytes: le32(slot, 20),
            scratch_dwords: le32(slot, 24),
            threads: [le32(slot, 28), le32(slot, 32), le32(slot, 36)],
            wave32: flags & 1 != 0,
        };
        if h.code_bytes == 0 || h.code_bytes % 4 != 0 || h.code_bytes > MAX_CODE_BYTES {
            return Err(Refusal::CodeSize(h.code_bytes));
        }
        if slot.len() - CODE_HEADER_SIZE < h.code_bytes as usize {
            return Err(Refusal::Truncated);
        }
        if h.vgprs == 0 || h.vgprs > MAX_VGPRS {
            return Err(Refusal::Vgprs(h.vgprs));
        }
        if h.user_sgprs > MAX_USER_SGPRS {
            return Err(Refusal::UserSgprs(h.user_sgprs));
        }
        if h.lds_bytes > MAX_LDS_BYTES {
            return Err(Refusal::Lds(h.lds_bytes));
        }
        let [x, y, z] = h.threads;
        if x == 0 || y == 0 || z == 0
            || x > MAX_THREADS_PER_AXIS || y > MAX_THREADS_PER_AXIS || z > MAX_THREADS_PER_AXIS
            || (x as u64) * (y as u64) * (z as u64) > MAX_THREADS as u64
        {
            return Err(Refusal::Threads(h.threads));
        }
        if h.scratch_dwords > MAX_SCRATCH_DWORDS {
            return Err(Refusal::Scratch(h.scratch_dwords));
        }
        let code = &slot[CODE_HEADER_SIZE..CODE_HEADER_SIZE + h.code_bytes as usize];
        Ok((h, code))
    }

    /// Encode (for apps and tests).
    pub fn encode(&self, code: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(CODE_HEADER_SIZE + code.len());
        v.extend_from_slice(&[0u8; CODE_HEADER_SIZE]);
        v[0..4].copy_from_slice(&CODE_MAGIC);
        let put = |v: &mut Vec<u8>, at: usize, x: u32| v[at..at + 4].copy_from_slice(&x.to_le_bytes());
        put(&mut v, 4, CODE_VERSION);
        put(&mut v, 8, self.code_bytes);
        put(&mut v, 12, self.vgprs);
        put(&mut v, 16, self.user_sgprs);
        put(&mut v, 20, self.lds_bytes);
        put(&mut v, 24, self.scratch_dwords);
        put(&mut v, 28, self.threads[0]);
        put(&mut v, 32, self.threads[1]);
        put(&mut v, 36, self.threads[2]);
        put(&mut v, 40, self.wave32 as u32);
        put(&mut v, 44, ARCH_RDNA4);
        v.extend_from_slice(code);
        v
    }

    /// Lanes per wave.
    pub fn lanes(&self) -> u32 {
        if self.wave32 { 32 } else { 64 }
    }
}

/// Where the broker placed a piece of the app's code, in the app's own VM.
#[derive(Debug, Clone, Copy)]
pub struct CodeBinding {
    /// The checked header.
    pub header: CodeHeader,
    /// GPU VA of the code; the broker allocates it 256-byte aligned.
    pub va: u64,
    /// The scratch ring the broker allocated for it in the app's VM, if the
    /// header asked for scratch.
    pub scratch: Option<Scratch>,
}

/// Record opcodes (the closed set).
pub mod op {
    /// `[op, code_id]`: later dispatches run this code.
    pub const BIND_CODE: u32 = 1;
    /// `[op, count, values[16]]`: user data words for later dispatches
    /// (on RDNA4, preloaded into s0.. as user SGPRs).
    pub const USER_SGPRS: u32 = 2;
    /// The architecture-neutral name for [`USER_SGPRS`].
    pub const USER_DATA: u32 = USER_SGPRS;
    /// `[op, groups x y z, start x y z]`.
    pub const DISPATCH: u32 = 3;
    /// `[op]`: wait for earlier dispatches and make their writes visible.
    pub const BARRIER: u32 = 4;
}

/// Encode a record (for apps and tests).
pub fn record(op: u32, words: &[u32]) -> [u8; OP_RECORD] {
    let mut r = [0u8; OP_RECORD];
    r[0..4].copy_from_slice(&op.to_le_bytes());
    for (i, w) in words.iter().enumerate().take(OP_RECORD / 4 - 1) {
        r[4 + i * 4..8 + i * 4].copy_from_slice(&w.to_le_bytes());
    }
    r
}

fn padding_clear(r: &[u8], used_words: usize) -> bool {
    let mut i = 4 + used_words * 4;
    while i + 4 <= r.len() {
        if le32(r, i) != 0 {
            return false;
        }
        i += 4;
    }
    i == r.len()
}

#[derive(Default)]
struct ValidateState {
    bound: Option<CodeBinding>,
    sgpr_len: Option<u32>,
    dispatches: usize,
}

fn validate_record(
    state: &mut ValidateState,
    index: usize,
    r: &[u8],
    code: &dyn Fn(u32) -> Option<CodeBinding>,
) -> Result<(), Refusal> {
    use limits::*;
    let w = |i: usize| le32(r, 4 + i * 4);
    match le32(r, 0) {
        op::BIND_CODE => {
            if !padding_clear(r, 1) {
                return Err(Refusal::RecordPadding { index });
            }
            let id = w(0);
            state.bound = Some(code(id).ok_or(Refusal::UnknownCode { index, code: id })?);
        }
        op::USER_SGPRS => {
            if !padding_clear(r, 17) {
                return Err(Refusal::RecordPadding { index });
            }
            let count = w(0);
            if count > MAX_USER_SGPRS {
                return Err(Refusal::SgprCount { index, count });
            }
            let mut i = count as usize;
            while i < 16 {
                if w(1 + i) != 0 {
                    return Err(Refusal::RecordPadding { index });
                }
                i += 1;
            }
            state.sgpr_len = Some(count);
        }
        op::DISPATCH => {
            if !padding_clear(r, 6) {
                return Err(Refusal::RecordPadding { index });
            }
            let b = state.bound.ok_or(Refusal::NoCode { index })?;
            let set = state.sgpr_len.unwrap_or(0);
            if set != b.header.user_sgprs {
                return Err(Refusal::SgprMismatch {
                    index, set, declared: b.header.user_sgprs,
                });
            }
            let groups = [w(0), w(1), w(2)];
            let start = [w(3), w(4), w(5)];
            let total = if groups.iter().any(|&g| (g as u64) > MAX_GROUPS) {
                None
            } else {
                (groups[0] as u64)
                    .checked_mul(groups[1] as u64)
                    .and_then(|p| p.checked_mul(groups[2] as u64))
            };
            if groups.contains(&0)
                || total.map_or(true, |t| t > MAX_GROUPS)
                || start[0].checked_add(groups[0]).is_none()
                || start[1].checked_add(groups[1]).is_none()
                || start[2].checked_add(groups[2]).is_none()
            {
                return Err(Refusal::Groups { index });
            }
            state.dispatches += 1;
            if state.dispatches > MAX_DISPATCHES {
                return Err(Refusal::TooManyDispatches);
            }
        }
        op::BARRIER => {
            if !padding_clear(r, 0) {
                return Err(Refusal::RecordPadding { index });
            }
        }
        other => return Err(Refusal::UnknownOp { index, op: other }),
    }
    Ok(())
}

/// Validate a submission's record sequence without emitting any PM4 packets.
fn validate_records(
    records: &[u8],
    code: &dyn Fn(u32) -> Option<CodeBinding>,
) -> Result<(), Refusal> {
    use limits::*;
    if records.is_empty() || records.len() % OP_RECORD != 0
        || records.len() / OP_RECORD > MAX_RECORDS
    {
        return Err(Refusal::RecordCount(records.len()));
    }
    let mut state = ValidateState::default();
    for (index, r) in records.chunks_exact(OP_RECORD).enumerate() {
        validate_record(&mut state, index, r, code)?;
    }
    Ok(())
}

/// Check a submission and build its command blob. `code` resolves the app's
/// code ids (its own table only). The blob starts by making earlier writes
/// visible and ends with a CS partial flush; the caller appends its fence.
pub fn build(
    records: &[u8],
    code: &dyn Fn(u32) -> Option<CodeBinding>,
) -> Result<Blob, Refusal> {
    validate_records(records, code)?;
    let mut blob = Blob::compute();
    blob.dw.reserve(128);
    blob.acquire_all();
    let mut bound: Option<CodeBinding> = None;
    let mut sgprs = [0u32; limits::MAX_USER_SGPRS as usize];
    let mut sgpr_len: Option<usize> = None;

    for r in records.chunks_exact(OP_RECORD) {
        let w = |i: usize| le32(r, 4 + i * 4);
        match le32(r, 0) {
            op::BIND_CODE => {
                bound = code(w(0));
            }
            op::USER_SGPRS => {
                let n = w(0) as usize;
                for i in 0..n {
                    sgprs[i] = w(1 + i);
                }
                sgpr_len = Some(n);
            }
            op::DISPATCH => {
                let b = bound.expect("validated");
                let groups = [w(0), w(1), w(2)];
                let start = [w(3), w(4), w(5)];
                let d = Dispatch {
                    shader_va: b.va,
                    vgprs: b.header.vgprs,
                    user_sgprs: sgpr_len.map_or_else(Vec::new, |n| sgprs[..n].to_vec()),
                    threads: b.header.threads,
                    groups,
                    wave32: b.header.wave32,
                    wgp_mode: false,
                    lds_bytes: b.header.lds_bytes,
                    scratch: b.scratch,
                };
                emit_dispatch_at(&mut blob, &d, start);
            }
            op::BARRIER => {
                blob.cs_partial_flush();
                blob.acquire_all();
            }
            _ => unreachable!("validated"),
        }
    }
    blob.cs_partial_flush();
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr() -> CodeHeader {
        CodeHeader {
            code_bytes: 8, vgprs: 16, user_sgprs: 2, lds_bytes: 0,
            scratch_dwords: 0, threads: [64, 1, 1], wave32: true,
        }
    }

    fn binding(h: CodeHeader) -> CodeBinding {
        CodeBinding { header: h, va: 0x1_0000_0000, scratch: None }
    }

    #[test]
    fn header_round_trips() {
        let code = [0u8; 8];
        let slot = hdr().encode(&code);
        let (h, c) = CodeHeader::parse(&slot).unwrap();
        assert_eq!(h, hdr());
        assert_eq!(c, &code);
    }

    #[test]
    fn header_refusals() {
        let ok = hdr().encode(&[0u8; 8]);
        let mut bad = ok.clone();
        bad[0] = b'X';
        assert_eq!(CodeHeader::parse(&bad), Err(Refusal::BadMagic));
        let mut bad = ok.clone();
        bad[60] = 1;
        assert_eq!(CodeHeader::parse(&bad), Err(Refusal::Reserved));
        let mut bad = ok.clone();
        bad[40] = 2;
        assert_eq!(CodeHeader::parse(&bad), Err(Refusal::Reserved));
        assert_eq!(CodeHeader::parse(&ok[..ok.len() - 1]), Err(Refusal::Truncated));
        let cases: [(fn(&mut CodeHeader), Refusal); 6] = [
            (|h| h.code_bytes = 6, Refusal::CodeSize(6)),
            (|h| h.vgprs = 0, Refusal::Vgprs(0)),
            (|h| h.user_sgprs = 17, Refusal::UserSgprs(17)),
            (|h| h.lds_bytes = 65 * 1024, Refusal::Lds(65 * 1024)),
            (|h| h.threads = [32, 32, 2], Refusal::Threads([32, 32, 2])),
            (|h| h.scratch_dwords = 5000, Refusal::Scratch(5000)),
        ];
        for (f, want) in cases {
            let mut h = hdr();
            f(&mut h);
            let slot = h.encode(&[0u8; 8]);
            assert_eq!(CodeHeader::parse(&slot).map(|_| ()), Err(want));
        }
    }

    #[test]
    fn builds_the_same_packets_as_a_direct_dispatch() {
        let recs = [
            record(op::BIND_CODE, &[7]),
            record(op::USER_SGPRS, &[2, 0xdead, 0xbeef]),
            record(op::DISPATCH, &[4, 2, 1, 0, 0, 0]),
        ]
        .concat();
        let blob = build(&recs, &|id| (id == 7).then(|| binding(hdr()))).unwrap();
        let mut want = Blob::compute();
        want.acquire_all();
        emit_dispatch_at(&mut want, &Dispatch {
            shader_va: 0x1_0000_0000, vgprs: 16, user_sgprs: vec![0xdead, 0xbeef],
            threads: [64, 1, 1], groups: [4, 2, 1], wave32: true, wgp_mode: false, lds_bytes: 0,
            scratch: None,
        }, [0; 3]);
        want.cs_partial_flush();
        assert_eq!(blob.dw, want.dw);
    }

    #[test]
    fn record_refusals() {
        let code = |id: u32| (id == 1).then(|| binding(hdr()));
        let sg = record(op::USER_SGPRS, &[2, 1, 2]);
        let bind = record(op::BIND_CODE, &[1]);
        let disp = |g: [u32; 3], s: [u32; 3]| record(op::DISPATCH, &[g[0], g[1], g[2], s[0], s[1], s[2]]);
        let go = |rs: &[[u8; OP_RECORD]]| build(&rs.concat(), &code).map(|_| ());
        assert_eq!(go(&[]), Err(Refusal::RecordCount(0)));
        assert_eq!(go(&[record(9, &[])]), Err(Refusal::UnknownOp { index: 0, op: 9 }));
        assert_eq!(go(&[record(op::BIND_CODE, &[2])]),
            Err(Refusal::UnknownCode { index: 0, code: 2 }));
        assert_eq!(go(&[disp([1, 1, 1], [0; 3])]), Err(Refusal::NoCode { index: 0 }));
        assert_eq!(go(&[bind, disp([1, 1, 1], [0; 3])]),
            Err(Refusal::SgprMismatch { index: 1, set: 0, declared: 2 }));
        assert_eq!(go(&[bind, sg, disp([0, 1, 1], [0; 3])]), Err(Refusal::Groups { index: 2 }));
        assert_eq!(go(&[bind, sg, disp([1 << 13, 1 << 12, 1], [0; 3])]),
            Err(Refusal::Groups { index: 2 }));
        assert_eq!(go(&[bind, sg, disp([2, 1, 1], [u32::MAX, 0, 0])]),
            Err(Refusal::Groups { index: 2 }));
        assert_eq!(go(&[record(op::USER_SGPRS, &[17])]),
            Err(Refusal::SgprCount { index: 0, count: 17 }));
        assert_eq!(go(&[record(op::USER_SGPRS, &[1, 5, 6])]),
            Err(Refusal::RecordPadding { index: 0 }));
        assert_eq!(go(&[record(op::BARRIER, &[1])]), Err(Refusal::RecordPadding { index: 0 }));
        let many: Vec<_> = std::iter::once(bind).chain(std::iter::once(sg))
            .chain(std::iter::repeat(disp([1, 1, 1], [0; 3])).take(65)).collect();
        assert_eq!(go(&many), Err(Refusal::TooManyDispatches));
        let mut ragged = [bind, sg].concat();
        ragged.push(0);
        assert!(matches!(build(&ragged, &code), Err(Refusal::RecordCount(_))));
    }

    /// Random and mutated input never panics (a panic in the broker is a
    /// desktop-wide outage).
    #[test]
    fn hostile_bytes_never_panic() {
        let mut s: u64 = std::env::var("APP_FUZZ_SEED").ok()
            .and_then(|v| v.parse().ok()).unwrap_or(0x9e37_79b9_7f4a_7c15);
        let iters: usize = std::env::var("APP_FUZZ_ITERS").ok()
            .and_then(|v| v.parse().ok()).unwrap_or(20_000);
        let mut next = move || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
        let good_slot = hdr().encode(&[0u8; 8]);
        let good_recs = [
            record(op::BIND_CODE, &[1]),
            record(op::USER_SGPRS, &[2, 1, 2]),
            record(op::DISPATCH, &[4, 2, 1, 0, 0, 0]),
            record(op::BARRIER, &[]),
        ].concat();
        let code = |id: u32| (id < 4).then(|| binding(hdr()));
        let (mut ok_h, mut ok_b) = (0, 0);
        for _ in 0..iters {
            let mut slot = good_slot.clone();
            let mut recs = good_recs.clone();
            for _ in 0..(next() % 4 + 1) {
                let i = (next() as usize) % slot.len();
                slot[i] = next() as u8;
                let i = (next() as usize) % recs.len();
                recs[i] = next() as u8;
            }
            if next() % 8 == 0 {
                recs.truncate((next() as usize) % (recs.len() + 1));
            }
            ok_h += CodeHeader::parse(&slot).is_ok() as u32;
            ok_b += build(&recs, &code).is_ok() as u32;
        }
        // Mutation leaves some inputs valid, so both accept paths are reached.
        assert!(ok_h > 0 && ok_b > 0, "accept paths not reached: {ok_h} {ok_b}");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use atrium_rdna4_cmd::op as pm4_op;

    fn check_pm4_stream(dw: &[u32]) {
        let mut pos = 0usize;
        while pos < dw.len() {
            let hdr = dw[pos];
            // PM4 type-3 packet: bits 31:30 == 3
            assert_eq!(hdr >> 30, 3);
            // Compute queue shader type bit: bit 1 == 1
            assert_ne!(hdr & (1 << 1), 0);
            let body_dwords = (((hdr >> 16) & 0x3fff) as usize) + 1;
            let opcode = (hdr >> 8) & 0xff;
            assert!(matches!(
                opcode,
                pm4_op::ACQUIRE_MEM
                    | pm4_op::SET_SH_REG
                    | pm4_op::DISPATCH_DIRECT
                    | pm4_op::EVENT_WRITE
            ));
            let next = pos.checked_add(1 + body_dwords).unwrap();
            assert!(next <= dw.len());
            pos = next;
        }
        assert_eq!(pos, dw.len());
    }

    fn any_valid_code_header_fast() -> CodeHeader {
        let code_bytes: u32 = if kani::any() { 4 } else { 8 };
        let vgprs: u32 = kani::any();
        kani::assume(vgprs >= 1 && vgprs <= limits::MAX_VGPRS);
        let user_sgprs: u32 = kani::any();
        kani::assume(user_sgprs <= limits::MAX_USER_SGPRS);
        let lds_bytes: u32 = kani::any();
        kani::assume(lds_bytes <= limits::MAX_LDS_BYTES);
        let scratch_dwords: u32 = if kani::any() { 0 } else { 4 };
        let tx: u32 = kani::any();
        kani::assume(tx >= 1 && tx <= limits::MAX_THREADS_PER_AXIS);
        CodeHeader {
            code_bytes,
            vgprs,
            user_sgprs,
            lds_bytes,
            scratch_dwords,
            threads: [tx, 1, 1],
            wave32: kani::any(),
        }
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn prove_code_header_parse_no_panic_and_bounds() {
        let buf: [u8; 80] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());

        if let Ok((h, code)) = CodeHeader::parse(&buf[..len]) {
            assert!(len >= CODE_HEADER_SIZE);
            assert!(h.code_bytes >= 1 && h.code_bytes <= limits::MAX_CODE_BYTES);
            assert_eq!(h.code_bytes % 4, 0);
            assert_eq!(code.len(), h.code_bytes as usize);
            assert!(len - CODE_HEADER_SIZE >= h.code_bytes as usize);
            assert!(h.vgprs >= 1 && h.vgprs <= limits::MAX_VGPRS);
            assert!(h.user_sgprs <= limits::MAX_USER_SGPRS);
            assert!(h.lds_bytes <= limits::MAX_LDS_BYTES);
            assert!(h.threads[0] >= 1 && h.threads[0] <= limits::MAX_THREADS_PER_AXIS);
            assert!(h.threads[1] >= 1 && h.threads[1] <= limits::MAX_THREADS_PER_AXIS);
            assert!(h.threads[2] >= 1 && h.threads[2] <= limits::MAX_THREADS_PER_AXIS);
            assert!(
                (h.threads[0] as u64) * (h.threads[1] as u64) * (h.threads[2] as u64)
                    <= limits::MAX_THREADS as u64
            );
            assert!(h.scratch_dwords <= limits::MAX_SCRATCH_DWORDS);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_code_header_roundtrip() {
        let mut h = any_valid_code_header_fast();
        h.code_bytes = 4;
        let code: [u8; 4] = kani::any();
        let slot = h.encode(&code);
        let (parsed, parsed_code) = CodeHeader::parse(&slot).expect("valid encoded header");
        assert_eq!(parsed, h);
        assert_eq!(parsed_code, &code);
    }

    #[kani::proof]
    #[kani::unwind(21)]
    fn prove_validate_arbitrary_record_no_panic() {
        let buf: [u8; OP_RECORD] = kani::any();
        let h = CodeHeader {
            code_bytes: 4,
            vgprs: 16,
            user_sgprs: if kani::any() { 0 } else { 2 },
            lds_bytes: 0,
            scratch_dwords: 0,
            threads: [64, 1, 1],
            wave32: true,
        };
        let b = CodeBinding { header: h, va: 0x1000, scratch: None };
        let mut state = ValidateState {
            bound: if kani::any() { Some(b) } else { None },
            sgpr_len: if kani::any() { Some(kani::any()) } else { None },
            dispatches: if kani::any() { 0 } else { limits::MAX_DISPATCHES },
        };
        let _ = validate_record(&mut state, kani::any(), &buf, &|id| (id == 0).then_some(b));
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_validate_records_length_bounds() {
        let buf: [u8; OP_RECORD + 1] = kani::any();
        let bad_len: usize = kani::any();
        kani::assume(bad_len <= buf.len() && bad_len != OP_RECORD);
        assert!(matches!(
            validate_records(&buf[..bad_len], &|_| None),
            Err(Refusal::RecordCount(n)) if n == bad_len
        ));
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_validate_sgpr_binding() {
        let h = CodeHeader {
            code_bytes: 4,
            vgprs: 16,
            user_sgprs: if kani::any() { 0 } else { 2 },
            lds_bytes: 0,
            scratch_dwords: 0,
            threads: [64, 1, 1],
            wave32: true,
        };
        let b = CodeBinding { header: h, va: 0x1000, scratch: None };
        let sgpr_count: u32 = kani::any();

        let r1 = record(op::USER_SGPRS, &[sgpr_count, kani::any(), kani::any()]);
        let r2 = record(op::DISPATCH, &[1, 1, 1, 0, 0, 0]);

        let mut state = ValidateState { bound: Some(b), sgpr_len: None, dispatches: 0 };
        let lookup = |_: u32| None;
        let ok = validate_record(&mut state, 0, &r1, &lookup).is_ok()
            && validate_record(&mut state, 1, &r2, &lookup).is_ok();

        if ok {
            assert_eq!(sgpr_count, h.user_sgprs);
        }
    }

    #[kani::proof]
    #[kani::unwind(21)]
    fn prove_validate_dispatch_groups_bounds() {
        let h = CodeHeader {
            code_bytes: 4,
            vgprs: 16,
            user_sgprs: 0,
            lds_bytes: 0,
            scratch_dwords: 0,
            threads: [64, 1, 1],
            wave32: true,
        };
        let b = CodeBinding { header: h, va: 0x1000, scratch: None };
        let g0: u32 = kani::any();
        let g1: u32 = kani::any();
        let g2: u32 = if kani::any() { 1 } else { 2 };
        let start: [u32; 3] = kani::any();

        let r0 = record(op::BIND_CODE, &[0]);
        let r1 = record(op::DISPATCH, &[g0, g1, g2, start[0], start[1], start[2]]);
        let mut state = ValidateState::default();
        let lookup = |id: u32| (id == 0).then_some(b);
        if validate_record(&mut state, 0, &r0, &lookup).is_ok()
            && validate_record(&mut state, 1, &r1, &lookup).is_ok()
        {
            assert!(g0 >= 1 && g1 >= 1);
            assert!((g0 as u64) * (g1 as u64) * (g2 as u64) <= limits::MAX_GROUPS);
            assert!(start[0].checked_add(g0).is_some());
            assert!(start[1].checked_add(g1).is_some());
            assert!(start[2].checked_add(g2).is_some());
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_validate_refuses_sgpr_count() {
        let h = CodeHeader {
            code_bytes: 4,
            vgprs: 16,
            user_sgprs: 2,
            lds_bytes: 0,
            scratch_dwords: 0,
            threads: [64, 1, 1],
            wave32: true,
        };
        let b = CodeBinding { header: h, va: 0x1000, scratch: None };
        let bad_count: u32 = kani::any();
        kani::assume(bad_count > limits::MAX_USER_SGPRS);
        let r_bad_sgpr = record(op::USER_SGPRS, &[bad_count]);
        assert!(matches!(
            validate_records(&r_bad_sgpr, &|_| Some(b)),
            Err(Refusal::SgprCount { index: 0, .. })
        ));
    }

    #[kani::proof]
    #[kani::unwind(15)]
    fn prove_validate_refuses_no_code() {
        let r_disp = record(op::DISPATCH, &[1, 1, 1, 0, 0, 0]);
        assert!(matches!(
            validate_records(&r_disp, &|_| None),
            Err(Refusal::NoCode { index: 0 })
        ));
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn prove_validate_refuses_sgpr_mismatch() {
        let h = CodeHeader {
            code_bytes: 4,
            vgprs: 16,
            user_sgprs: 2,
            lds_bytes: 0,
            scratch_dwords: 0,
            threads: [64, 1, 1],
            wave32: true,
        };
        let b = CodeBinding { header: h, va: 0x1000, scratch: None };
        let mut r_pair = [0u8; OP_RECORD * 2];
        r_pair[..OP_RECORD].copy_from_slice(&record(op::BIND_CODE, &[0]));
        r_pair[OP_RECORD..].copy_from_slice(&record(op::DISPATCH, &[1, 1, 1, 0, 0, 0]));
        assert!(matches!(
            validate_records(&r_pair, &|_| Some(b)),
            Err(Refusal::SgprMismatch { index: 1, set: 0, declared: 2 })
        ));
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_pm4_acquire_and_flush_invariants() {
        let mut blob = Blob::compute();
        blob.dw.reserve(16);
        blob.acquire_all();
        blob.cs_partial_flush();
        check_pm4_stream(&blob.dw);
    }

    #[kani::proof]
    #[kani::unwind(15)]
    fn prove_pm4_dispatch_invariants() {
        let va: u64 = kani::any();
        kani::assume((va & 0xff) == 0);
        let start: [u32; 3] = [kani::any(), 0, 0];
        let groups = [4, 2, 1];
        kani::assume(start[0].checked_add(groups[0]).is_some());

        let mut blob = Blob::compute();
        blob.dw.reserve(64);
        emit_dispatch_at(
            &mut blob,
            &Dispatch {
                shader_va: va,
                vgprs: 16,
                user_sgprs: Vec::new(),
                threads: [64, 1, 1],
                groups,
                wave32: kani::any(),
                wgp_mode: false,
                lds_bytes: 0,
                scratch: None,
            },
            start,
        );
        check_pm4_stream(&blob.dw);
    }
}
