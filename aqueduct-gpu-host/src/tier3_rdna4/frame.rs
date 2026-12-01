use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::{frame::FrameDecoder, opcodes::FrameOp};
use atrium_gpu_app::{limits, op, record, OP_RECORD};
use std::collections::HashMap;
pub(super) const MAX_FRAME: u32 = 64 << 10;

#[derive(Clone, Copy)]
pub(super) struct Pipeline {
    pub code: u32,
    pub access: Access,
    pub num_workgroups: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Store(u64),
    Retained(super::RetainedStage),
}

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub buffer: ResourceId,
    pub offset: u32,
    pub va: u64,
    pub range: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Address {
    pub va: u64,
    pub size: u32,
}

pub(super) fn descriptor(
    body: &[u8],
    lookup: impl Fn(ResourceId) -> Option<Address>,
) -> Result<Window, String> {
    let data: &[u8; 44] = body
        .try_into()
        .map_err(|_| "expected exactly one storage descriptor")?;
    let [set, count, binding, kind, id, image, sampler, off_lo, off_hi, len_lo, len_hi] =
        std::array::from_fn(|i| {
            u32::from_le_bytes([
                data[4 * i],
                data[4 * i + 1],
                data[4 * i + 2],
                data[4 * i + 3],
            ])
        });
    if [set, count, binding, kind, image, sampler] != [0, 1, 0, 7, 0, 0] {
        return Err("requires set 0 binding 0 STORAGE_BUFFER".into());
    }
    let buffer = lookup(ResourceId(id)).ok_or("unknown native descriptor buffer")?;
    let offset = u64::from(off_hi) << 32 | u64::from(off_lo);
    let range = u64::from(len_hi) << 32 | u64::from(len_lo);
    let remaining = u64::from(buffer.size)
        .checked_sub(offset)
        .ok_or("native descriptor offset outside buffer")?;
    // Vulkan's VK_WHOLE_SIZE is the only implicit descriptor extent.
    let range = if range == u64::MAX { remaining } else { range };
    if offset % 4 != 0 || range == 0 || range > remaining {
        return Err("invalid native descriptor window".into());
    }
    Ok(Window {
        buffer: ResourceId(id),
        offset: u32::try_from(offset).map_err(|_| "native descriptor offset")?,
        va: buffer
            .va
            .checked_add(offset)
            .ok_or("native descriptor address overflow")?,
        range,
    })
}

pub(super) fn plan(
    commands: &[u8],
    pipelines: &HashMap<ResourceId, Pipeline>,
    buffer: impl Fn(ResourceId) -> Option<Address>,
) -> Result<Vec<u8>, String> {
    if commands.len() > MAX_FRAME as usize {
        return Err("native frame too large".into());
    }
    let mut decoder = FrameDecoder::new(commands);
    let mut pipeline = None;
    let mut target = None;
    let mut records = Vec::new();
    while let Some((cmd, data)) = decoder.next().map_err(|e| e.to_string())? {
        match cmd {
            FrameOp::BindPipeline => {
                let id = ResourceId(u32::from_le_bytes(
                    data.try_into()
                        .map_err(|_| "invalid native pipeline binding")?,
                ));
                pipeline = Some(*pipelines.get(&id).ok_or("unknown native pipeline")?);
            }
            FrameOp::BindDescriptors => target = Some(descriptor(data, &buffer)?),
            FrameOp::Dispatch => {
                let [gx, gy, gz] = words(data)?;
                if gx == 0 || gy == 0 || gz == 0 {
                    return Err("native dispatch workgroup count must be non-zero".into());
                }
                let p = pipeline.ok_or("missing native compute pipeline")?;
                if !p.num_workgroups && [gx, gy, gz] != [1, 1, 1] {
                    return Err("native dispatch requires one workgroup".into());
                }
                let window = target.ok_or("missing native storage descriptor")?;
                let Access::Store(end_byte) = p.access else {
                    return Err("expected complete retained frame".into());
                };
                let va = window.va;
                if end_byte > window.range {
                    return Err("native shader store exceeds descriptor range".into());
                }
                if records.len() >= limits::MAX_DISPATCHES * 3 * OP_RECORD {
                    return Err("too many native dispatches".into());
                }
                let va_lo = va as u32;
                let va_hi = (va >> 32) as u32;
                records.extend(record(op::BIND_CODE, &[p.code]));
                if p.num_workgroups {
                    records.extend(record(op::USER_SGPRS, &[5, va_lo, va_hi, gx, gy, gz]));
                } else {
                    records.extend(record(op::USER_SGPRS, &[2, va_lo, va_hi]));
                }
                records.extend(record(op::DISPATCH, &[gx, gy, gz, 0, 0, 0]));
            }
            _ => return Err(format!("unsupported native frame operation {cmd:?}")),
        }
    }
    if records.is_empty() {
        return Err("native frame contains no dispatch".into());
    }
    Ok(records)
}

pub(super) fn op<'a>(
    decoder: &mut FrameDecoder<'a>,
    expected: FrameOp,
) -> Result<&'a [u8], String> {
    match decoder.next().map_err(|e| e.to_string())? {
        Some((actual, bytes)) if actual == expected => Ok(bytes),
        _ => Err(format!("native frame expected {expected:?}")),
    }
}

pub(super) fn words<const N: usize>(bytes: &[u8]) -> Result<[u32; N], String> {
    let (words, tail) = bytes.as_chunks::<4>();
    let words: &[[u8; 4]; N] = words
        .try_into()
        .map_err(|_| "invalid native command length")?;
    if !tail.is_empty() {
        return Err("unaligned native command".into());
    }
    Ok(words.map(u32::from_le_bytes))
}
