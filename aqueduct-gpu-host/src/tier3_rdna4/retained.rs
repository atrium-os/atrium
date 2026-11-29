//! Admission for the reviewed integrator → exposure → final colour command buffer.
use super::frame::{descriptor, op, words, Access, Address, Pipeline, Window, MAX_FRAME};
use super::RetainedStage;
use aqueduct_gpu::{frame::FrameDecoder, ids::ResourceId, opcodes::FrameOp};
use atrium_gpu_app::{op as f6, record};
use std::collections::HashMap;

pub(super) const HEADER: usize = 96;
const PIXEL_OFFSET: u64 = HEADER as u64 + 128 * 4 * 16;
const COMPUTE: u32 = 0x800;
const HOST: u32 = 0x4000;
const SHADER_READ_WRITE: u32 = 0x60;
const BETWEEN: [u32; 5] = [COMPUTE, COMPUTE, 1, SHADER_READ_WRITE, SHADER_READ_WRITE];
const PUBLISH: [u32; 5] = [COMPUTE, HOST, 1, 0x40, 0x2000];

pub(super) struct Frame {
    pub window: Window,
    groups: [u32; 3],
    slots: [u32; 3],
}

pub(super) fn decode(
    commands: &[u8],
    pipelines: &HashMap<ResourceId, Pipeline>,
    buffer: impl Fn(ResourceId) -> Option<Address>,
) -> Result<Option<Frame>, String> {
    if commands.len() > MAX_FRAME as usize {
        return Err("native frame too large".into());
    }
    let mut d = FrameDecoder::new(commands);
    let Some((FrameOp::BindDescriptors, binding)) = d.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let Some((FrameOp::BindPipeline, first)) = d.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let pipeline = |body: &[u8]| -> Result<Pipeline, String> {
        let [id] = words(body)?;
        pipelines
            .get(&ResourceId(id))
            .copied()
            .ok_or_else(|| "unknown native pipeline".into())
    };
    let first = pipeline(first)?;
    if first.access != Access::Retained(RetainedStage::Integrate) {
        return Ok(None);
    }
    let window = descriptor(binding, buffer)?;
    if window.va % 16 != 0 || window.range < PIXEL_OFFSET + 32 {
        return Err("invalid retained scene window".into());
    }
    let groups = words(op(&mut d, FrameOp::Dispatch)?)?;
    let mut slots = [first.code, 0, 0];
    for (slot, stage) in slots[1..]
        .iter_mut()
        .zip([RetainedStage::Expose, RetainedStage::PublishColour])
    {
        if words(op(&mut d, FrameOp::PipelineBarrier)?)? != BETWEEN {
            return Err("missing retained compute visibility".into());
        }
        let next = pipeline(op(&mut d, FrameOp::BindPipeline)?)?;
        if next.access != Access::Retained(stage)
            || words(op(&mut d, FrameOp::Dispatch)?)? != groups
        {
            return Err("invalid retained pass order or extent".into());
        }
        *slot = next.code;
    }
    if words(op(&mut d, FrameOp::PipelineBarrier)?)? != PUBLISH || d.remaining() != 0 {
        return Err("expected final retained host publication".into());
    }
    Ok(Some(Frame {
        window,
        groups,
        slots,
    }))
}

impl Frame {
    /// The device read and submit run under one context lock. All three reviewed
    /// kernels write only pixels, so the header remains valid through the fence.
    pub fn records(&self, header: &[u8; HEADER]) -> Result<Vec<u8>, String> {
        let fields: [u32; 24] = words(header)?;
        let [width, height, triangles, samples, ..] = fields;
        let bounces = match f32::from_bits(fields[7]) {
            0.0 => 0u64,
            1.0 => 1,
            2.0 => 2,
            _ => return Err("invalid retained bounce limit".into()),
        };
        if !(1..=1024).contains(&width)
            || !(1..=1024).contains(&height)
            || triangles > 128
            || !(1..=64).contains(&samples)
            || self.groups != [width.div_ceil(8), height.div_ceil(8), 1]
        {
            return Err("invalid retained scene counts or dispatch".into());
        }
        let pixels = u64::from(width) * u64::from(height);
        let work = pixels * u64::from(triangles.max(1)) * u64::from(samples) * (bounces + 1);
        if work > 64_000_000 || PIXEL_OFFSET + 32 * pixels > self.window.range {
            return Err("retained work or storage exceeds grant".into());
        }
        let mut records = Vec::new();
        let [x, y, z] = self.groups;
        let va = self.window.va.to_le_bytes();
        let [lo, hi] = words(&va)?;
        for slot in self.slots {
            records.extend(record(f6::BIND_CODE, &[slot]));
            records.extend(record(f6::USER_DATA, &[2, lo, hi]));
            records.extend(record(f6::DISPATCH, &[x, y, z, 0, 0, 0]));
            records.extend(record(f6::BARRIER, &[]));
        }
        Ok(records)
    }
}

#[cfg(test)]
pub(super) mod tests;

#[cfg(test)]
mod loader_test;
