//! Vulkan input accepted by the first checked RDNA4 graphics profile.
use ash::vk;
use std::ffi::CStr;

pub(super) fn image(info: &vk::ImageCreateInfo) -> bool {
    info.p_next.is_null()
        && info.flags.is_empty()
        && info.image_type == vk::ImageType::TYPE_2D
        && info.format == vk::Format::R8G8B8A8_UNORM
        && (1..=64).contains(&info.extent.width)
        && (1..=64).contains(&info.extent.height)
        && info.extent.depth == 1
        && info.mip_levels == 1
        && info.array_layers == 1
        && info.samples == vk::SampleCountFlags::TYPE_1
        && info.tiling == vk::ImageTiling::OPTIMAL
        && info.usage == (vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::COLOR_ATTACHMENT)
        && info.sharing_mode == vk::SharingMode::EXCLUSIVE
        && info.initial_layout == vk::ImageLayout::UNDEFINED
}

pub(super) fn view(info: &vk::ImageViewCreateInfo) -> bool {
    let r = &info.subresource_range;
    let c = &info.components;
    info.p_next.is_null()
        && info.flags.is_empty()
        && info.view_type == vk::ImageViewType::TYPE_2D
        && info.format == vk::Format::R8G8B8A8_UNORM
        && r.aspect_mask == vk::ImageAspectFlags::COLOR
        && [
            r.base_mip_level,
            r.level_count,
            r.base_array_layer,
            r.layer_count,
        ] == [0, 1, 0, 1]
        && [c.r, c.g, c.b, c.a] == [vk::ComponentSwizzle::IDENTITY; 4]
}

pub(super) unsafe fn pass(info: &vk::RenderPassCreateInfo) -> bool {
    if info.s_type != vk::StructureType::RENDER_PASS_CREATE_INFO
        || !info.p_next.is_null()
        || !info.flags.is_empty()
        || info.attachment_count != 1
        || info.subpass_count != 1
        || info.dependency_count > 1
    {
        return false;
    }
    // SAFETY: the Vulkan call supplies readable attachment/subpass records for the checked counts.
    let (Some(a), Some(s)) = (unsafe { info.p_attachments.as_ref() }, unsafe {
        info.p_subpasses.as_ref()
    }) else {
        return false;
    };
    if !a.flags.is_empty()
        || a.format != vk::Format::R8G8B8A8_UNORM
        || a.samples != vk::SampleCountFlags::TYPE_1
        || a.load_op != vk::AttachmentLoadOp::CLEAR
        || a.store_op != vk::AttachmentStoreOp::STORE
        || a.initial_layout != vk::ImageLayout::UNDEFINED
        || a.final_layout != vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        || !s.flags.is_empty()
        || s.pipeline_bind_point != vk::PipelineBindPoint::GRAPHICS
        || s.input_attachment_count != 0
        || s.color_attachment_count != 1
        || !s.p_resolve_attachments.is_null()
        || !s.p_depth_stencil_attachment.is_null()
        || s.preserve_attachment_count != 0
    {
        return false;
    }
    // SAFETY: checked the color count above and Vulkan owns the input for this call.
    let Some(color) = (unsafe { s.p_color_attachments.as_ref() }) else {
        return false;
    };
    if color.attachment != 0 || color.layout != vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL {
        return false;
    }
    if info.dependency_count == 0 {
        return true;
    }
    // SAFETY: a single declared dependency is read during the caller's Vulkan command.
    let Some(dep) = (unsafe { info.p_dependencies.as_ref() }) else {
        return false;
    };
    dep.src_subpass == 0
        && dep.dst_subpass == vk::SUBPASS_EXTERNAL
        && dep.dependency_flags.is_empty()
        && dep.src_stage_mask == vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
        && dep.dst_stage_mask == vk::PipelineStageFlags::TRANSFER
        && dep.src_access_mask == vk::AccessFlags::COLOR_ATTACHMENT_WRITE
        && dep.dst_access_mask == vk::AccessFlags::TRANSFER_READ
}

pub(super) unsafe fn pipeline(info: &vk::GraphicsPipelineCreateInfo, vertex_color: bool) -> bool {
    if !info.p_next.is_null()
        || !info.flags.is_empty()
        || info.stage_count != 2
        || info.p_stages.is_null()
        || !info.p_tessellation_state.is_null()
        || !info.p_depth_stencil_state.is_null()
        || info.subpass != 0
    {
        return false;
    }
    // SAFETY: these are the two Vulkan shader-stage records readable during the call.
    let stages = unsafe { std::slice::from_raw_parts(info.p_stages, 2) };
    let mut found = vk::ShaderStageFlags::empty();
    for s in stages {
        if !s.p_next.is_null()
            || !s.flags.is_empty()
            || !s.p_specialization_info.is_null()
            || s.p_name.is_null()
            || !matches!(
                s.stage,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT
            )
        {
            return false;
        }
        // SAFETY: p_name is a Vulkan entry-point C string with the stage's lifetime.
        if unsafe { CStr::from_ptr(s.p_name) } != c"main" {
            return false;
        }
        found |= s.stage;
    }
    if found != (vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT) {
        return false;
    }
    // SAFETY: the Vulkan pipeline call supplies its fixed-function state for its duration.
    let (Some(v), Some(ia), Some(rs), Some(ms), Some(cb), Some(vp), Some(dyns)) = (unsafe {
        (
            info.p_vertex_input_state.as_ref(),
            info.p_input_assembly_state.as_ref(),
            info.p_rasterization_state.as_ref(),
            info.p_multisample_state.as_ref(),
            info.p_color_blend_state.as_ref(),
            info.p_viewport_state.as_ref(),
            info.p_dynamic_state.as_ref(),
        )
    }) else {
        return false;
    };
    if !v.p_next.is_null()
        || !v.flags.is_empty()
        || v.vertex_binding_description_count != 1
        || v.p_vertex_attribute_descriptions.is_null()
        || !(1..=1 + u32::from(vertex_color)).contains(&v.vertex_attribute_description_count)
        || !ia.p_next.is_null()
        || !ia.flags.is_empty()
        || ia.topology != vk::PrimitiveTopology::TRIANGLE_LIST
        || ia.primitive_restart_enable != 0
        || !rs.p_next.is_null()
        || !rs.flags.is_empty()
        || rs.depth_clamp_enable != 0
        || rs.rasterizer_discard_enable != 0
        || rs.polygon_mode != vk::PolygonMode::FILL
        || rs.cull_mode != vk::CullModeFlags::NONE
        || rs.depth_bias_enable != 0
        || rs.line_width != 1.0
        || !ms.p_next.is_null()
        || !ms.flags.is_empty()
        || ms.rasterization_samples != vk::SampleCountFlags::TYPE_1
        || ms.sample_shading_enable != 0
        || ms.alpha_to_coverage_enable != 0
        || ms.alpha_to_one_enable != 0
        || !cb.p_next.is_null()
        || !cb.flags.is_empty()
        || cb.logic_op_enable != 0
        || cb.attachment_count != 1
        || !vp.p_next.is_null()
        || !vp.flags.is_empty()
        || vp.viewport_count != 1
        || vp.scissor_count != 1
        || !dyns.p_next.is_null()
        || !dyns.flags.is_empty()
        || dyns.dynamic_state_count != 2
        || dyns.p_dynamic_states.is_null()
    {
        return false;
    }
    // SAFETY: each array has its exact expected count; null required pointers are rejected by as_ref.
    let (Some(binding), attrs, Some(blend), states, mask) = (unsafe {
        (
            v.p_vertex_binding_descriptions.as_ref(),
            std::slice::from_raw_parts(
                v.p_vertex_attribute_descriptions,
                v.vertex_attribute_description_count as usize,
            ),
            cb.p_attachments.as_ref(),
            std::slice::from_raw_parts(dyns.p_dynamic_states, 2),
            ms.p_sample_mask.as_ref(),
        )
    }) else {
        return false;
    };
    let has_attribute = |location, offset, format| {
        attrs.iter().any(|a| {
            a.binding == 0 && a.location == location && a.offset == offset && a.format == format
        })
    };
    let layout = match attrs.len() {
        1 => binding.stride == 12,
        2 => binding.stride == 28 && has_attribute(1, 12, vk::Format::R32G32B32A32_SFLOAT),
        _ => false,
    };
    layout
        && binding.binding == 0
        && binding.input_rate == vk::VertexInputRate::VERTEX
        && has_attribute(0, 0, vk::Format::R32G32B32_SFLOAT)
        && blend.blend_enable == 0
        && blend.color_write_mask == vk::ColorComponentFlags::RGBA
        && mask.is_none_or(|m| m & 1 == 1)
        && states.contains(&vk::DynamicState::VIEWPORT)
        && states.contains(&vk::DynamicState::SCISSOR)
}
