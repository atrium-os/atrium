// Bounded 8-byte-aligned TLV capability stream builder shared by
// `QUERY_CAPS` ('A', 15) and `QUERY_CAPS_V3` ('A', 100).
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §4.2.
// Invariants:
//   - Every TLV record starts on an 8-byte boundary and its payload is
//     zero-padded to an 8-byte multiple (`(cap_size + 7) & !7`).
//   - Total encoded size never exceeds `ATRIUM_GPU_CAPS_MAX_BYTES` (64 KiB).
//   - Retired `cap_id = 11` (`CAP_VULKAN_EXTENSIONS`) is NEVER emitted.

use alloc::vec::Vec;

use super::abi::{
    AtriumGpuCapRecord, Errno, ATRIUM_GPU_ABI_MAJOR, ATRIUM_GPU_ABI_MINOR,
    ATRIUM_GPU_CAPS_MAX_BYTES, ATRIUM_GPU_CAP_ABI_VERSION, ATRIUM_GPU_CAP_ADDRESS_SPACE,
    ATRIUM_GPU_CAP_BIND_FEATURES, ATRIUM_GPU_CAP_CLOCK, ATRIUM_GPU_CAP_FEATURES_V1,
    ATRIUM_GPU_CAP_HEAPS, ATRIUM_GPU_CAP_HW_COMPUTE, ATRIUM_GPU_CAP_ISA, ATRIUM_GPU_CAP_LIMITS,
    ATRIUM_GPU_CAP_LOST_GENERATION, ATRIUM_GPU_CAP_PREEMPTION, ATRIUM_GPU_CAP_QUEUE_FAMILIES,
    ATRIUM_GPU_CAP_SECURITY_FLOOR, ATRIUM_GPU_CAP_SUBMIT_FEATURES, ATRIUM_GPU_CAP_TELEMETRY,
    ATRIUM_GPU_CAP_VCN_CODECS, ATRIUM_GPU_CAP_VENDOR,
};
use super::backend::DeviceDesc;

pub const RETIRED_CAP_VULKAN_EXTENSIONS: u32 = 11;

pub struct CapsBuilder {
    buf: Vec<u8>,
}

impl CapsBuilder {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(1024),
        }
    }

    /// Push one TLV record with payload `data` zero-padded to an 8-byte stride.
    pub fn push_raw(&mut self, cap_id: u32, data: &[u8]) -> Result<(), Errno> {
        if cap_id == RETIRED_CAP_VULKAN_EXTENSIONS {
            return Err(Errno::Einval);
        }
        let cap_size = u32::try_from(data.len()).map_err(|_| Errno::Einval)?;
        let padded = (data.len().checked_add(7).ok_or(Errno::Einval)?) & !7;
        let rec_len = 8usize.checked_add(padded).ok_or(Errno::Einval)?;
        let new_len = self.buf.len().checked_add(rec_len).ok_or(Errno::Enospc)?;
        if new_len > ATRIUM_GPU_CAPS_MAX_BYTES {
            return Err(Errno::Enospc);
        }

        let hdr = AtriumGpuCapRecord { cap_id, cap_size };
        self.buf.extend_from_slice(&hdr.cap_id.to_le_bytes());
        self.buf.extend_from_slice(&hdr.cap_size.to_le_bytes());
        self.buf.extend_from_slice(data);
        let pad_bytes = padded - data.len();
        for _ in 0..pad_bytes {
            self.buf.push(0);
        }
        Ok(())
    }

    pub fn push_u32_padded8(&mut self, cap_id: u32, v: u32) -> Result<(), Errno> {
        let mut bytes = [0u8; 8];
        bytes[0..4].copy_from_slice(&v.to_le_bytes());
        self.push_raw(cap_id, &bytes)
    }

    pub fn push_u64(&mut self, cap_id: u32, v: u64) -> Result<(), Errno> {
        self.push_raw(cap_id, &v.to_le_bytes())
    }

    /// Encode a NUL-terminated UTF-8 string padded with trailing NULs to an 8-byte
    /// multiple so `cap_size % 8 == 0` (keeps legacy 4-byte-stride `'A', 15`
    /// readers and v3 8-byte-stride `'A', 100` readers in exact lockstep).
    pub fn push_cstr(&mut self, cap_id: u32, s: &str) -> Result<(), Errno> {
        let mut bytes = Vec::with_capacity(s.len().saturating_add(8));
        for &b in s.as_bytes() {
            if b == 0 {
                break;
            }
            bytes.push(b);
        }
        bytes.push(0);
        while bytes.len() % 8 != 0 {
            bytes.push(0);
        }
        self.push_raw(cap_id, &bytes)
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Encode the normative ABI v3 TLV stream for `desc` and `lost_generation`.
pub fn encode_caps_tlv(desc: &DeviceDesc, lost_generation: u64) -> Result<Vec<u8>, Errno> {
    let mut b = CapsBuilder::new();

    // 1. CAP_ABI_VERSION { u32 major, u32 minor } (8 B)
    let mut ver = [0u8; 8];
    ver[0..4].copy_from_slice(&ATRIUM_GPU_ABI_MAJOR.to_le_bytes());
    ver[4..8].copy_from_slice(&ATRIUM_GPU_ABI_MINOR.to_le_bytes());
    b.push_raw(ATRIUM_GPU_CAP_ABI_VERSION, &ver)?;

    // 2. CAP_VENDOR (NUL-terminated UTF-8 string)
    b.push_cstr(ATRIUM_GPU_CAP_VENDOR, desc.vendor)?;

    // 3. CAP_HEAPS (atrium_gpu_heap_info[], 16 B each)
    let mut heaps = Vec::with_capacity(desc.heaps.len().saturating_mul(16));
    for h in &desc.heaps {
        heaps.extend_from_slice(&h.kind.to_le_bytes());
        heaps.extend_from_slice(&h.flags.to_le_bytes());
        heaps.extend_from_slice(&h.size.to_le_bytes());
    }
    b.push_raw(ATRIUM_GPU_CAP_HEAPS, &heaps)?;

    // 4. CAP_QUEUE_FAMILIES (atrium_gpu_queue_family_info[], 16 B each)
    let mut qfams = Vec::with_capacity(desc.queue_families.len().saturating_mul(16));
    for q in &desc.queue_families {
        qfams.extend_from_slice(&q.family_id.to_le_bytes());
        qfams.extend_from_slice(&q.engine.to_le_bytes());
        qfams.extend_from_slice(&q.flags.to_le_bytes());
        qfams.extend_from_slice(&q.priority_levels.to_le_bytes());
    }
    b.push_raw(ATRIUM_GPU_CAP_QUEUE_FAMILIES, &qfams)?;

    // 5. CAP_ADDRESS_SPACE (24 B)
    let mut addr = [0u8; 24];
    addr[0..8].copy_from_slice(&desc.address_space.va_base.to_le_bytes());
    addr[8..16].copy_from_slice(&desc.address_space.va_size.to_le_bytes());
    addr[16..24].copy_from_slice(&desc.address_space.va_align.to_le_bytes());
    b.push_raw(ATRIUM_GPU_CAP_ADDRESS_SPACE, &addr)?;

    // 9. CAP_BIND_FEATURES (u64)
    b.push_u64(ATRIUM_GPU_CAP_BIND_FEATURES, desc.bind_features)?;

    // 10. CAP_SUBMIT_FEATURES (u64)
    b.push_u64(ATRIUM_GPU_CAP_SUBMIT_FEATURES, desc.submit_features)?;

    // 11. Retired — NEVER emitted.

    // 12. CAP_TELEMETRY (u64)
    b.push_u64(ATRIUM_GPU_CAP_TELEMETRY, desc.telemetry_features)?;

    // 13. CAP_LOST_GENERATION (u64)
    b.push_u64(ATRIUM_GPU_CAP_LOST_GENERATION, lost_generation)?;

    // 14. CAP_LIMITS (56 B)
    let mut lim = [0u8; 56];
    lim[0..8].copy_from_slice(&desc.limits.max_blob.to_le_bytes());
    lim[8..12].copy_from_slice(&desc.limits.max_bind_ops.to_le_bytes());
    lim[12..16].copy_from_slice(&desc.limits.max_deps.to_le_bytes());
    lim[16..24].copy_from_slice(&desc.limits.quota.vram_bytes.to_le_bytes());
    lim[24..32].copy_from_slice(&desc.limits.quota.system_bytes.to_le_bytes());
    lim[32..40].copy_from_slice(&desc.limits.quota.va_bytes.to_le_bytes());
    lim[40..44].copy_from_slice(&desc.limits.quota.max_vms.to_le_bytes());
    lim[44..48].copy_from_slice(&desc.limits.quota.max_queues.to_le_bytes());
    lim[48..52].copy_from_slice(&desc.limits.quota.max_syncobjs.to_le_bytes());
    lim[52..56].copy_from_slice(&desc.limits.quota.max_inflight.to_le_bytes());
    b.push_raw(ATRIUM_GPU_CAP_LIMITS, &lim)?;

    // 15. CAP_CLOCK (16 B)
    let mut clk = [0u8; 16];
    clk[0..8].copy_from_slice(&desc.clock.timestamp_hz.to_le_bytes());
    clk[8..12].copy_from_slice(&desc.clock.timestamp_valid_bits.to_le_bytes());
    clk[12..16].copy_from_slice(&0u32.to_le_bytes());
    b.push_raw(ATRIUM_GPU_CAP_CLOCK, &clk)?;

    // 16. CAP_PREEMPTION (16 B each)
    let mut pre = Vec::with_capacity(desc.preemption.len().saturating_mul(16));
    for p in &desc.preemption {
        pre.extend_from_slice(&p.family_id.to_le_bytes());
        pre.extend_from_slice(&p.granularity.to_le_bytes());
        pre.extend_from_slice(&p.worst_case_ns.to_le_bytes());
    }
    b.push_raw(ATRIUM_GPU_CAP_PREEMPTION, &pre)?;

    // 18. CAP_ISA (32 B)
    let mut isa = [0u8; 32];
    isa[0..4].copy_from_slice(&desc.isa.family.to_le_bytes());
    isa[4..8].copy_from_slice(&desc.isa.revision.to_le_bytes());
    isa[8..32].copy_from_slice(&desc.isa.name);
    b.push_raw(ATRIUM_GPU_CAP_ISA, &isa)?;

    // 19. CAP_SECURITY_FLOOR (u64)
    b.push_u64(ATRIUM_GPU_CAP_SECURITY_FLOOR, desc.security_floor)?;

    // 20. CAP_HW_COMPUTE (32 B)
    let mut hwc = [0u8; 32];
    hwc[0..8].copy_from_slice(&desc.hw_compute.feature_flags.to_le_bytes());
    hwc[8..12].copy_from_slice(&desc.hw_compute.cu_count.to_le_bytes());
    hwc[12..16].copy_from_slice(&desc.hw_compute.lds_bytes_per_cu.to_le_bytes());
    hwc[16..20].copy_from_slice(&desc.hw_compute.max_workgroup_size.to_le_bytes());
    hwc[20..24].copy_from_slice(&desc.hw_compute.max_vgprs_per_thread.to_le_bytes());
    hwc[24..28].copy_from_slice(&desc.hw_compute.preferred_wave_size.to_le_bytes());
    hwc[28..32].copy_from_slice(&0u32.to_le_bytes());
    b.push_raw(ATRIUM_GPU_CAP_HW_COMPUTE, &hwc)?;

    // 21. CAP_VCN_CODECS (16 B each, emitted when non-empty)
    if !desc.vcn_codecs.is_empty() {
        let mut codecs = Vec::with_capacity(desc.vcn_codecs.len().saturating_mul(16));
        for c in &desc.vcn_codecs {
            codecs.extend_from_slice(&c.codec.to_le_bytes());
            codecs.extend_from_slice(&c.flags.to_le_bytes());
            codecs.extend_from_slice(&c.max_width.to_le_bytes());
            codecs.extend_from_slice(&c.max_height.to_le_bytes());
        }
        b.push_raw(ATRIUM_GPU_CAP_VCN_CODECS, &codecs)?;
    }

    // 0x100. CAP_FEATURES_V1 (u32 zero-extended to 8 B so cap_size % 8 == 0 for both v2 & v3 readers)
    b.push_u32_padded8(ATRIUM_GPU_CAP_FEATURES_V1, desc.features_v1)?;

    Ok(b.finish())
}
