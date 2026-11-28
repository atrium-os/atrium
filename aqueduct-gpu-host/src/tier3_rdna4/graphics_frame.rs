//! Resolve the checked offscreen draw and copy into this F6 connection's slots.
use super::graphics_shader::FragmentColor;
use aqueduct_gpu::{
    frame::{BindVertexBufCmd, DrawCmd, FrameDecoder, SetViewportCmd},
    ids::ResourceId,
    opcodes::FrameOp,
    Tier2PipelineStateBlob, Tier2PrimitiveTopology, VertexFormat,
};
use fresco_split::gpu::GraphicsDraw;

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub slot: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Pipeline {
    pub slot: u32,
    pub color: FragmentColor,
}

pub(super) fn pipeline_state(
    s: &Tier2PipelineStateBlob,
    color: FragmentColor,
) -> Result<(), String> {
    let [binding] = s.vertex_input.bindings.as_slice() else {
        return Err("one vertex binding required".into());
    };
    let varying = color == FragmentColor::Interpolated;
    let attrs = &s.vertex_input.attributes;
    let has_attribute = |location, offset, format| {
        attrs.iter().any(|a| {
            a.binding == 0 && a.location == location && a.offset == offset && a.format == format
        })
    };
    if binding.binding != 0
        || binding.per_instance
        || binding.stride != color.vertex_stride()
        || attrs.len() != 1 + usize::from(varying)
        || !has_attribute(0, 0, VertexFormat::R32g32b32Sfloat)
        || (varying && !has_attribute(1, 12, VertexFormat::R32g32b32a32Sfloat))
        || s.topology != Tier2PrimitiveTopology::TriangleList
        || s.primitive_restart_enable
        || s.depth.is_some()
        || s.stencil.is_some()
        || s.raster.as_ref().is_some_and(|r| {
            r.cull_mode != aqueduct_gpu::Tier2CullMode::None
                || r.rasterizer_discard
                || r.depth_bias_enable
        })
        || s.blend
            .as_ref()
            .is_some_and(|b| b.enable || b.write_mask_rgba != [true; 4])
        || !s.blend_extra.is_empty()
        || s.vs_varying_bytes != if varying { 16 } else { 0 }
        || s.fs_uses_implicit_lod
        || s.fs_uses_derivatives
        || s.fs_writes_depth
        || s.sample_count != 1
    {
        return Err("unsupported native fixed-function graphics state".into());
    }
    Ok(())
}

fn op<'a>(decoder: &mut FrameDecoder<'a>, expected: FrameOp) -> Result<&'a [u8], String> {
    match decoder.next().map_err(|e| e.to_string())? {
        Some((actual, bytes)) if actual == expected => Ok(bytes),
        _ => Err(format!("native graphics expected {expected:?}")),
    }
}

fn words<const N: usize>(bytes: &[u8]) -> Result<[u32; N], String> {
    let (words, tail) = bytes.as_chunks::<4>();
    let words: &[[u8; 4]; N] = words
        .try_into()
        .map_err(|_| "invalid graphics command length")?;
    if !tail.is_empty() {
        return Err("unaligned graphics command".into());
    }
    Ok(words.map(u32::from_le_bytes))
}

pub(super) fn plan(
    commands: &[u8],
    target: impl Fn(ResourceId) -> Option<Target>,
    pipeline: impl Fn(ResourceId) -> Option<Pipeline>,
    buffer: impl Fn(ResourceId) -> Option<(u32, u32)>,
) -> Result<(GraphicsDraw, Target), String> {
    use FrameOp::*;
    let mut d = FrameDecoder::new(commands);
    let [image, _, flags, r, g, b, a, x, y, width, height] = words(op(&mut d, BeginRenderPass)?)?;
    let target = target(ResourceId(image)).ok_or("unknown native target")?;
    let clear_rgba = [r, g, b, a];
    if flags != 0
        || x != 0
        || y != 0
        || width != target.width
        || height != target.height
        || !(1..=64).contains(&width)
        || !(1..=64).contains(&height)
        || clear_rgba
            .iter()
            .any(|&n| !(0.0..=1.0).contains(&f32::from_bits(n)))
    {
        return Err("expected full target clear".into());
    }
    let [pipeline_id] = words(op(&mut d, BindPipeline)?)?;
    let pipeline = pipeline(ResourceId(pipeline_id)).ok_or("unknown native graphics pipeline")?;
    let viewport =
        SetViewportCmd::from_bytes(op(&mut d, SetViewport)?).map_err(|e| e.to_string())?;
    let scissor: [u32; 4] = words(op(&mut d, SetScissor)?)?;
    if viewport.x != 0.0
        || viewport.y != 0.0
        || viewport.width != width as f32
        || viewport.height != height as f32
        || viewport.min_depth != 0.0
        || viewport.max_depth != 1.0
        || scissor != [0, 0, width, height]
    {
        return Err("expected full viewport and scissor".into());
    }
    let vb = BindVertexBufCmd::from_bytes(op(&mut d, BindVertexBuf)?).map_err(|e| e.to_string())?;
    let (vertex_buffer, vsz) = buffer(ResourceId(vb.buffer_id)).ok_or("unknown vertex buffer")?;
    let draw = DrawCmd::from_bytes(op(&mut d, Draw)?).map_err(|e| e.to_string())?;
    let vertex_bytes = (u64::from(draw.first_vertex) + u64::from(draw.vertex_count))
        * u64::from(pipeline.color.vertex_stride());
    if vb.binding != 0
        || vb.offset % 4 != 0
        || draw.vertex_count != 3
        || draw.instance_count != 1
        || draw.first_instance != 0
        || vb
            .offset
            .checked_add(vertex_bytes)
            .is_none_or(|end| end > u64::from(vsz))
    {
        return Err("invalid triangle vertex range".into());
    }
    if !op(&mut d, EndRenderPass)?.is_empty() {
        return Err("invalid end render pass".into());
    }
    let [src, dst, layout, count, lo, hi, row, stride, aspect, mip, base, layers, x, y, z, w, h, depth] =
        words(op(&mut d, CopyImgToBuf)?)?;
    let (readback_buffer, size) = buffer(ResourceId(dst)).ok_or("unknown readback buffer")?;
    let readback_offset = u64::from(lo) | (u64::from(hi) << 32);
    if src != image
        || vertex_buffer == readback_buffer
        || [
            layout, count, row, stride, aspect, mip, base, layers, x, y, z, w, h, depth,
        ] != [6, 1, 0, 0, 1, 0, 0, 1, 0, 0, 0, width, height, 1]
        || lo % 4 != 0
        || readback_offset
            .checked_add(u64::from(width) * u64::from(height) * 4)
            .is_none_or(|end| end > u64::from(size))
    {
        return Err("expected full target copy to a bound readback buffer".into());
    }
    // VkPipelineStage TRANSFER -> HOST, VkAccess TRANSFER_WRITE -> HOST_READ.
    let publish: [u32; 5] = words(op(&mut d, PipelineBarrier)?)?;
    if publish != [0x1000, 0x4000, 1, 0x1000, 0x2000] || d.remaining() != 0 {
        return Err("expected final transfer-write to host-read publication".into());
    }
    Ok((
        GraphicsDraw {
            pipeline: pipeline.slot,
            target: target.slot,
            vertex_buffer,
            vertex_offset: vb.offset,
            first_vertex: draw.first_vertex,
            vertex_count: draw.vertex_count,
            readback_buffer,
            readback_offset,
            clear_rgba,
        },
        target,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aqueduct_gpu::frame::FrameBuilder;

    #[test]
    fn pipeline_accepts_packed_xyz_and_rejects_unsupported_fixed_state() {
        use aqueduct_gpu::{VertexAttributeDesc, VertexBindingDesc, VertexInputState};
        let mut state = Tier2PipelineStateBlob {
            vertex_input: VertexInputState {
                bindings: vec![VertexBindingDesc {
                    binding: 0,
                    stride: 12,
                    per_instance: false,
                }],
                attributes: vec![VertexAttributeDesc {
                    location: 0,
                    binding: 0,
                    offset: 0,
                    format: VertexFormat::R32g32b32Sfloat,
                }],
            },
            sample_count: 1,
            ..Default::default()
        };
        assert!(pipeline_state(&state, FragmentColor::Constant([0; 4])).is_ok());
        let mut varying = state.clone();
        varying.vertex_input.bindings[0].stride = 28;
        varying.vs_varying_bytes = 16;
        varying.vertex_input.attributes.insert(
            0,
            VertexAttributeDesc {
                location: 1,
                binding: 0,
                offset: 12,
                format: VertexFormat::R32g32b32a32Sfloat,
            },
        );
        assert!(pipeline_state(&varying, FragmentColor::Interpolated).is_ok());
        assert!(pipeline_state(&varying, FragmentColor::Constant([0; 4])).is_err());
        assert!(pipeline_state(&state, FragmentColor::Interpolated).is_err());
        varying.vertex_input.attributes[0].offset = 16;
        assert!(pipeline_state(&varying, FragmentColor::Interpolated).is_err());
        state.blend = Some(aqueduct_gpu::Tier2BlendState {
            write_mask_rgba: [true, false, true, true],
            ..Default::default()
        });
        assert!(pipeline_state(&state, FragmentColor::Constant([0; 4])).is_err());
        state.blend = None;
        state.vertex_input.bindings[0].stride = 16;
        assert!(pipeline_state(&state, FragmentColor::Constant([0; 4])).is_err());
    }

    fn frame(change: impl Fn(FrameOp, &mut Vec<u32>)) -> FrameBuilder {
        use FrameOp::*;
        let one = 1f32.to_bits();
        let eight = 8f32.to_bits();
        let mut f = FrameBuilder::new(512);
        for (op, mut words) in [
            (BeginRenderPass, vec![10, 0, 0, one, 0, 0, one, 0, 0, 8, 8]),
            (BindPipeline, vec![11]),
            (SetViewport, vec![0, 0, eight, eight, 0, one]),
            (SetScissor, vec![0, 0, 8, 8]),
            (BindVertexBuf, vec![0, 12, 4, 0]),
            (Draw, vec![3, 1, 1, 0]),
            (EndRenderPass, vec![]),
            (
                CopyImgToBuf,
                vec![10, 13, 6, 1, 8, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 8, 8, 1],
            ),
            (PipelineBarrier, vec![0x1000, 0x4000, 1, 0x1000, 0x2000]),
        ] {
            change(op, &mut words);
            let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            f.push(op, &bytes).unwrap();
        }
        f
    }
    fn resolve(frame: &FrameBuilder) -> Result<GraphicsDraw, String> {
        resolve_with(frame, FragmentColor::Constant([0; 4]), 52)
    }

    fn resolve_with(
        frame: &FrameBuilder,
        color: FragmentColor,
        vertex_size: u32,
    ) -> Result<GraphicsDraw, String> {
        plan(
            frame.as_bytes(),
            |id| {
                (id == ResourceId(10)).then_some(Target {
                    slot: 2,
                    width: 8,
                    height: 8,
                })
            },
            |id| (id == ResourceId(11)).then_some(Pipeline { slot: 3, color }),
            |id| match id.raw() {
                12 => Some((5, vertex_size)),
                13 => Some((6, 264)),
                _ => None,
            },
        )
        .map(|(draw, _)| draw)
    }
    #[test]
    fn vertex_color_checks_last_attribute_of_last_vertex() {
        let f = frame(|_, _| {});
        // Byte offset 4 and first vertex 1 consume four 28-byte records.
        assert!(resolve_with(&f, FragmentColor::Interpolated, 116).is_ok());
        assert!(resolve_with(&f, FragmentColor::Interpolated, 115).is_err());
        assert!(resolve_with(&f, FragmentColor::Interpolated, 52).is_err());
    }

    #[test]
    fn triangle_resolves_session_slots_and_preserves_offsets_and_colors() {
        let color = 0.375f32.to_bits();
        let draw = resolve(&frame(|op, w| {
            if op == FrameOp::BeginRenderPass {
                w[4] = color;
            }
        }))
        .unwrap();
        assert_eq!(
            (
                draw.pipeline,
                draw.target,
                draw.vertex_buffer,
                draw.readback_buffer
            ),
            (3, 2, 5, 6)
        );
        assert_eq!(
            (draw.vertex_offset, draw.first_vertex, draw.readback_offset),
            (4, 1, 8)
        );
        assert_eq!(
            draw.clear_rgba,
            [1.0f32.to_bits(), color, 0, 1.0f32.to_bits()]
        );
        assert_eq!(GraphicsDraw::decode(&draw.encode()).unwrap(), draw);
    }
    #[test]
    fn triangle_rejects_invalid_and_out_of_range_work_before_submission() {
        use FrameOp::*;
        for (bad_op, index, bad_word) in [
            (BeginRenderPass, 0, 100),
            (BeginRenderPass, 5, f32::NAN.to_bits()),
            (BeginRenderPass, 9, 9),
            (BindPipeline, 0, 10),
            (SetViewport, 2, 1f32.to_bits()),
            (SetScissor, 0, 1),
            (BindVertexBuf, 3, u32::MAX),
            (Draw, 0, 4),
            (Draw, 2, 2),
            (CopyImgToBuf, 0, 12),
            (CopyImgToBuf, 5, 1),
            (CopyImgToBuf, 8, 2),
            (CopyImgToBuf, 15, 7),
        ] {
            let f = frame(|op, words| {
                if op == bad_op {
                    words[index] = bad_word;
                }
            });
            assert!(resolve(&f).is_err(), "{bad_op:?}, word {index}");
        }
        let mut f = frame(|_, _| {});
        f.push(Draw, &[]).unwrap();
        assert!(resolve(&f).is_err());
    }
}
