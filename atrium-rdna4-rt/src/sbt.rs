//! Shader Binding Table (`SbtLayout`) and `vkCmdTraceRaysKHR` dispatch
//! planner (`RtDispatchPlan`) for RDNA4 / GFX12 hardware ray tracing.

use crate::error::RtError;

/// Maximum ray launch dimension per axis in a single dispatch.
pub const MAX_TRACE_DIM: u32 = 65_535;

/// Hardware / Vulkan ray-tracing pipeline SBT alignment & handle properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbtProperties {
    /// Size of an opaque shader group handle in bytes (`32` bytes on RDNA4).
    pub shader_group_handle_size: u32,
    /// Required alignment for every SBT record stride (`32` bytes).
    pub shader_group_handle_alignment: u32,
    /// Required base address alignment for each SBT region (`64` bytes).
    pub shader_group_base_alignment: u32,
    /// Maximum allowed stride for any SBT region (`4096` bytes).
    pub max_shader_group_stride: u32,
}

impl Default for SbtProperties {
    fn default() -> Self {
        Self {
            shader_group_handle_size: 32,
            shader_group_handle_alignment: 32,
            shader_group_base_alignment: 64,
            max_shader_group_stride: 4096,
        }
    }
}

/// One `VkStridedDeviceAddressRegionKHR` entry describing an SBT table slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SbtRegion {
    /// Base GPU virtual address of the region (0 when empty).
    pub device_address: u64,
    /// Byte stride between records (equal to `size` for RayGen).
    pub stride: u64,
    /// Total region size in bytes.
    pub size: u64,
}

impl SbtRegion {
    /// Compute the GPU virtual address of record `index` inside this region.
    pub fn record_va(&self, index: u32) -> Result<u64, RtError> {
        if self.size == 0 || self.stride == 0 {
            return Err(RtError::InvalidSbt {
                reason: "cannot index into an empty SBT region",
            });
        }
        let off = u64::from(index)
            .checked_mul(self.stride)
            .ok_or(RtError::InvalidSbt {
                reason: "SBT record offset overflow",
            })?;
        let end = off.checked_add(self.stride).ok_or(RtError::InvalidSbt {
            reason: "SBT record end overflow",
        })?;
        if end > self.size {
            return Err(RtError::OutOfBounds {
                what: "SBT record index",
                value: u64::from(index),
                max: (self.size / self.stride).saturating_sub(1),
            });
        }
        self.device_address
            .checked_add(off)
            .ok_or(RtError::InvalidSbt {
                reason: "SBT record VA overflow",
            })
    }
}

/// One shader group entry (handle + optional inline shader record payload)
/// placed into an SBT region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbtRecord {
    /// Opaque shader group handle bytes (must match `props.shader_group_handle_size`).
    pub handle: Vec<u8>,
    /// Optional inline shader record data appended immediately after `handle`.
    pub inline_data: Vec<u8>,
}

impl SbtRecord {
    /// Create a record with no inline data.
    pub fn new(handle: Vec<u8>) -> Self {
        Self {
            handle,
            inline_data: Vec::new(),
        }
    }

    /// Create a record with inline shader record bytes.
    pub fn with_data(handle: Vec<u8>, inline_data: Vec<u8>) -> Self {
        Self {
            handle,
            inline_data,
        }
    }
}

/// Planned and packed Shader Binding Table buffer covering RayGen, Miss,
/// HitGroup, and Callable regions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbtLayout {
    /// Assigned GPU virtual address of the packed SBT buffer (`base_alignment` aligned).
    pub base_va: u64,
    /// Properties used to compute alignments and strides.
    pub props: SbtProperties,
    /// Packed device-ready SBT buffer bytes.
    pub bytes: Vec<u8>,
    /// Byte offset of each RayGen record within `bytes` (stride equals aligned record size).
    pub raygen_offset: u64,
    /// Aligned byte size of one RayGen record.
    pub raygen_stride: u64,
    /// Number of RayGen records.
    pub raygen_count: u32,
    /// Miss table region.
    pub miss: SbtRegion,
    /// HitGroup table region.
    pub hit: SbtRegion,
    /// Callable table region.
    pub callable: SbtRegion,
}

impl SbtLayout {
    /// Plan and pack an SBT buffer at `base_va` from RayGen, Miss, HitGroup,
    /// and Callable records.
    pub fn plan(
        base_va: u64,
        props: SbtProperties,
        raygen: &[SbtRecord],
        miss: &[SbtRecord],
        hit: &[SbtRecord],
        callable: &[SbtRecord],
    ) -> Result<Self, RtError> {
        validate_props(&props)?;
        let base_align = u64::from(props.shader_group_base_alignment);
        if (base_va & (base_align - 1)) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "SBT base_va",
                va: base_va,
                required_align: base_align,
            });
        }
        if raygen.is_empty() {
            return Err(RtError::InvalidSbt {
                reason: "at least one RayGen SBT record is required",
            });
        }

        let mut bytes = Vec::new();

        // RayGen region (per Vulkan spec, region.stride == region.size == single record stride,
        // and when multiple RayGen records are packed, each starts at base_alignment).
        let rg_stride = compute_stride(&props, raygen)?;
        let rg_slot_stride = align_up(rg_stride, base_align);
        let raygen_offset = 0u64;
        for rec in raygen {
            let start = bytes.len();
            bytes.resize(start + rg_slot_stride as usize, 0);
            write_record(&mut bytes[start..], rec);
        }

        let miss_region = pack_region(base_va, &mut bytes, &props, miss)?;
        let hit_region = pack_region(base_va, &mut bytes, &props, hit)?;
        let callable_region = pack_region(base_va, &mut bytes, &props, callable)?;

        Ok(Self {
            base_va,
            props,
            bytes,
            raygen_offset,
            raygen_stride: rg_slot_stride,
            raygen_count: raygen.len() as u32,
            miss: miss_region,
            hit: hit_region,
            callable: callable_region,
        })
    }

    /// Return the [`SbtRegion`] selecting RayGen shader `index` (`stride == size`).
    pub fn raygen_region(&self, index: u32) -> Result<SbtRegion, RtError> {
        if index >= self.raygen_count {
            return Err(RtError::OutOfBounds {
                what: "RayGen SBT record index",
                value: u64::from(index),
                max: u64::from(self.raygen_count.saturating_sub(1)),
            });
        }
        let addr = self
            .base_va
            .checked_add(self.raygen_offset)
            .and_then(|v| {
                u64::from(index)
                    .checked_mul(self.raygen_stride)
                    .and_then(|off| v.checked_add(off))
            })
            .ok_or(RtError::InvalidSbt {
                reason: "RayGen SBT VA overflow",
            })?;
        Ok(SbtRegion {
            device_address: addr,
            stride: self.raygen_stride,
            size: self.raygen_stride,
        })
    }

    /// Create an [`RtDispatchPlan`] targeting RayGen record `raygen_index` over `(width, height, depth)`.
    pub fn dispatch_plan(
        &self,
        raygen_index: u32,
        width: u32,
        height: u32,
        depth: u32,
    ) -> Result<RtDispatchPlan, RtError> {
        let raygen = self.raygen_region(raygen_index)?;
        RtDispatchPlan::new(raygen, self.miss, self.hit, self.callable, width, height, depth)
    }
}

/// Validated `vkCmdTraceRaysKHR` dispatch plan combining all four SBT regions
/// and launch grid dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtDispatchPlan {
    /// RayGen SBT region (`stride == size`).
    pub raygen: SbtRegion,
    /// Miss SBT region.
    pub miss: SbtRegion,
    /// HitGroup SBT region.
    pub hit: SbtRegion,
    /// Callable SBT region.
    pub callable: SbtRegion,
    /// Launch width.
    pub width: u32,
    /// Launch height.
    pub height: u32,
    /// Launch depth.
    pub depth: u32,
}

impl RtDispatchPlan {
    /// Construct and validate an [`RtDispatchPlan`] for `vkCmdTraceRaysKHR`.
    pub fn new(
        raygen: SbtRegion,
        miss: SbtRegion,
        hit: SbtRegion,
        callable: SbtRegion,
        width: u32,
        height: u32,
        depth: u32,
    ) -> Result<Self, RtError> {
        if raygen.device_address == 0 || raygen.size == 0 || raygen.stride != raygen.size {
            return Err(RtError::InvalidSbt {
                reason: "RayGen region must have non-zero VA and stride == size",
            });
        }
        for (name, reg) in [("Miss", miss), ("HitGroup", hit), ("Callable", callable)] {
            if reg.size > 0 || reg.stride > 0 || reg.device_address != 0 {
                if reg.device_address == 0 || reg.stride == 0 || reg.size < reg.stride {
                    return Err(RtError::InvalidSbt {
                        reason: match name {
                            "Miss" => "non-empty Miss SBT region must have non-zero VA, non-zero stride, and size >= stride",
                            "HitGroup" => "non-empty HitGroup SBT region must have non-zero VA, non-zero stride, and size >= stride",
                            _ => "non-empty Callable SBT region must have non-zero VA, non-zero stride, and size >= stride",
                        },
                    });
                }
                if (reg.device_address & 63) != 0 || (reg.stride & 31) != 0 {
                    return Err(RtError::InvalidSbt {
                        reason: "SBT region VA must be 64-byte aligned and stride 32-byte aligned",
                    });
                }
            }
        }
        if width == 0 || height == 0 || depth == 0 {
            return Err(RtError::InvalidSbt {
                reason: "TraceRays launch dimensions must be non-zero",
            });
        }
        if width > MAX_TRACE_DIM || height > MAX_TRACE_DIM || depth > MAX_TRACE_DIM {
            return Err(RtError::OutOfBounds {
                what: "TraceRays launch dimension",
                value: u64::from(width.max(height).max(depth)),
                max: u64::from(MAX_TRACE_DIM),
            });
        }
        Ok(Self {
            raygen,
            miss,
            hit,
            callable,
            width,
            height,
            depth,
        })
    }

    /// Total ray count (`width * height * depth`).
    pub fn total_rays(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * u64::from(self.depth)
    }

    /// Compute the effective HitGroup SBT record VA for a ray-hit lookup:
    /// `hit.record_va(ray_sbt_offset + ray_sbt_stride * geom_id + instance_sbt_offset)`.
    pub fn hit_record_va(
        &self,
        ray_sbt_offset: u32,
        ray_sbt_stride: u32,
        geom_id: u32,
        instance_sbt_offset: u32,
    ) -> Result<u64, RtError> {
        let idx = ray_sbt_stride
            .checked_mul(geom_id)
            .and_then(|v| v.checked_add(ray_sbt_offset))
            .and_then(|v| v.checked_add(instance_sbt_offset))
            .ok_or(RtError::InvalidSbt {
                reason: "HitGroup SBT index overflow",
            })?;
        self.hit.record_va(idx)
    }
}

fn validate_props(props: &SbtProperties) -> Result<(), RtError> {
    if props.shader_group_handle_size == 0
        || !props.shader_group_handle_alignment.is_power_of_two()
        || !props.shader_group_base_alignment.is_power_of_two()
        || props.max_shader_group_stride < props.shader_group_handle_size
    {
        return Err(RtError::InvalidSbt {
            reason: "invalid SBT alignment or handle size properties",
        });
    }
    Ok(())
}

fn compute_stride(props: &SbtProperties, records: &[SbtRecord]) -> Result<u64, RtError> {
    let handle_sz = props.shader_group_handle_size as usize;
    let align = u64::from(props.shader_group_handle_alignment);
    let mut max_raw = handle_sz;
    for r in records {
        if r.handle.len() != handle_sz {
            return Err(RtError::InvalidLength {
                what: "SbtRecord.handle",
                expected: handle_sz,
                got: r.handle.len(),
            });
        }
        max_raw = max_raw.max(handle_sz + r.inline_data.len());
    }
    let stride = align_up(max_raw as u64, align);
    if stride > u64::from(props.max_shader_group_stride) {
        return Err(RtError::OutOfBounds {
            what: "SBT record stride",
            value: stride,
            max: u64::from(props.max_shader_group_stride),
        });
    }
    Ok(stride)
}

fn pack_region(
    base_va: u64,
    bytes: &mut Vec<u8>,
    props: &SbtProperties,
    records: &[SbtRecord],
) -> Result<SbtRegion, RtError> {
    if records.is_empty() {
        return Ok(SbtRegion::default());
    }
    let base_align = usize::try_from(props.shader_group_base_alignment).unwrap_or(64);
    let padded_off = align_up(bytes.len() as u64, base_align as u64) as usize;
    bytes.resize(padded_off, 0);

    let stride = compute_stride(props, records)?;
    let region_size = stride
        .checked_mul(records.len() as u64)
        .ok_or(RtError::InvalidSbt {
            reason: "SBT region size overflow",
        })?;
    let region_va = base_va
        .checked_add(padded_off as u64)
        .ok_or(RtError::InvalidSbt {
            reason: "SBT region VA overflow",
        })?;

    for rec in records {
        let start = bytes.len();
        bytes.resize(start + stride as usize, 0);
        write_record(&mut bytes[start..], rec);
    }

    Ok(SbtRegion {
        device_address: region_va,
        stride,
        size: region_size,
    })
}

fn write_record(dst: &mut [u8], rec: &SbtRecord) {
    let h = rec.handle.len();
    dst[..h].copy_from_slice(&rec.handle);
    if !rec.inline_data.is_empty() {
        dst[h..h + rec.inline_data.len()].copy_from_slice(&rec.inline_data);
    }
}

#[inline]
pub(crate) const fn checked_align_up(val: u64, align: u64) -> Option<u64> {
    if !align.is_power_of_two() {
        return None;
    }
    match val.checked_add(align - 1) {
        Some(v) => Some(v & !(align - 1)),
        None => None,
    }
}

const fn align_up(val: u64, align: u64) -> u64 {
    match checked_align_up(val, align) {
        Some(v) => v,
        None => val,
    }
}
