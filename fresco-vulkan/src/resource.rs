//! Host-side GPU resource table.
//!
//! Per `docs/spec/fresco-rendering-stack.md` §3.7's CAS story: when
//! a client `OP_SLOT_SET`s a hash to a slot, the host shim allocates
//! a vkImage / vkBuffer of the appropriate shape, stages the bytes
//! from atrium-rpc's CAS into it, and registers the resource in a
//! per-slot table. Scene ops then reference the resource by slot ID
//! (4 bytes) instead of carrying the bytes inline.
//!
//! Threading: requests are queued from the dispatcher thread into a
//! `Vec<UploadRequest>` in SceneState. The renderer drains them at
//! the start of each render() on the main thread (where it owns the
//! Vulkan device + command queue). One frame of latency between
//! "client said upload" and "GPU has bytes" — fine for the POC.
//!
//! Step 6 scope: vkImage allocation, staging-buffer upload,
//! pipeline barriers, registration. SLOT_CLEAR frees by reverse
//! sequence (waitidle, destroy view, destroy image, free memory).
//! No refcounting yet — last-write-wins on slot reuse, like the
//! per-connection table semantics already imply.

use anyhow::{anyhow, Result};
use ash::vk;

/// One uploaded GPU resource. Currently only Texture; mesh / buffer
/// variants land when those scene ops do.
pub enum Resource {
    Texture(Texture),
}

pub struct Texture {
    pub image:        vk::Image,
    pub view:         vk::ImageView,
    pub memory:       vk::DeviceMemory,
    pub width:        u32,
    pub height:       u32,
    pub format:       vk::Format,
}

impl Texture {
    /// Destroy the image view, image, and backing memory.
    ///
    /// # Safety
    /// Caller must ensure `device` is idle and owns these Vulkan handles.
    pub unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: caller guarantees `device` is idle and owns these handles.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// What the dispatcher hands the renderer per SLOT_SET.
pub enum UploadRequest {
    /// Allocate (or re-allocate) the slot's image and fill it with the
    /// supplied bytes. Used for client-managed textures and for the
    /// first upload of a server-managed atlas.
    Texture {
        slot_id: u32,
        bytes:   Vec<u8>,
        width:   u32,
        height:  u32,
        format:  vk::Format,
    },
    /// Patch a subregion of an existing slot's image. Image must
    /// already be allocated (via a prior `Texture` upload). Bytes
    /// length must equal `width * height * bytes_per_pixel(format)`
    /// for the slot's bound format. Used by the server-side text
    /// engine to ship only the freshly-rasterized glyphs instead of
    /// re-uploading the whole atlas.
    TextureRegion {
        slot_id: u32,
        bytes:   Vec<u8>,
        dst_x:   u32,
        dst_y:   u32,
        width:   u32,
        height:  u32,
    },
}

/// Allocate + upload a single texture. Synchronous — submits a
/// one-off command buffer and waits on a fence. The cost is one
/// queue submit per upload, which is fine for the POC's expected
/// upload volume (a handful of textures per scene). Real production
/// would batch multiple uploads into one command buffer.
pub fn upload_texture(
    device:          &ash::Device,
    queue:           vk::Queue,
    cmd_pool:        vk::CommandPool,
    physical_device: vk::PhysicalDevice,
    instance:        &ash::Instance,
    bytes:           &[u8],
    width:           u32,
    height:          u32,
    format:          vk::Format,
) -> Result<Texture> {
    // SAFETY: `instance` owns `physical_device`.
    let device_mem_props = unsafe {
        instance.get_physical_device_memory_properties(physical_device)
    };

    /* 1. Staging buffer (host-visible) — we'll memcpy bytes here,
     *    then vkCmdCopyBufferToImage from it into the device-local
     *    image. */
    let staging_size = checked_texture_staging_size(width, height, bytes.len())
        .ok_or_else(|| anyhow!("invalid empty or oversized texture upload: {width}x{height}, {} bytes", bytes.len()))?;
    let (staging_buf, staging_mem) = create_buffer(
        device, &device_mem_props, staging_size,
        vk::BufferUsageFlags::TRANSFER_SRC,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;
    // SAFETY: `staging_mem` is host-visible and at least `staging_size` bytes; unmapped before submit.
    unsafe {
        let p = device.map_memory(staging_mem, 0, staging_size,
            vk::MemoryMapFlags::empty())?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        device.unmap_memory(staging_mem);
    }

    /* 2. Image (device-local) — TRANSFER_DST | SAMPLED. */
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: `device` is valid and `image_info` is a self-contained create info.
    let image = unsafe { device.create_image(&image_info, None) }?;

    // SAFETY: `image` was created on `device`.
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(
        &device_mem_props, req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size).memory_type_index(mem_type);
    // SAFETY: `device` is valid and `alloc` satisfies `req`.
    let memory = unsafe { device.allocate_memory(&alloc, None) }?;
    // SAFETY: `image` and `memory` belong to `device` and satisfy alignment/size.
    unsafe { device.bind_image_memory(image, memory, 0) }?;

    /* 3. Record + submit transfer + transition. */
    let cb_alloc = vk::CommandBufferAllocateInfo::default()
        .command_pool(cmd_pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    // SAFETY: `cmd_pool` belongs to `device`.
    let cb = unsafe { device.allocate_command_buffers(&cb_alloc) }?[0];
    // SAFETY: `cb`, `staging_buf`, and `image` belong to `device`; we wait for `queue` idle before freeing staging resources.
    unsafe {
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        device.begin_command_buffer(cb, &begin)?;

        /* UNDEFINED → TRANSFER_DST_OPTIMAL */
        let to_dst = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(image_subresource());
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[], &[], &[to_dst]);

        /* Copy staging → image */
        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(0).buffer_image_height(0)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0, base_array_layer: 0, layer_count: 1,
            })
            .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .image_extent(vk::Extent3D { width, height, depth: 1 });
        device.cmd_copy_buffer_to_image(
            cb, staging_buf, image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);

        /* TRANSFER_DST_OPTIMAL → SHADER_READ_ONLY_OPTIMAL */
        let to_shader = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(image_subresource());
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[], &[], &[to_shader]);

        device.end_command_buffer(cb)?;

        /* Submit + wait inline. A more elaborate uploader would use
         * its own transfer queue + a fence pool; for the POC the
         * simplicity is worth the latency hit. */
        let cb_arr = [cb];
        let submit = vk::SubmitInfo::default().command_buffers(&cb_arr);
        device.queue_submit(queue, &[submit], vk::Fence::null())?;
        device.queue_wait_idle(queue)?;

        device.free_command_buffers(cmd_pool, &[cb]);
        device.destroy_buffer(staging_buf, None);
        device.free_memory(staging_mem, None);
    }

    /* 4. Image view, for sampling. */
    let view_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(image_subresource());
    // SAFETY: `image` is a live 2D image on `device` with matching `format`.
    let view = unsafe { device.create_image_view(&view_info, None) }?;

    Ok(Texture { image, view, memory, width, height, format })
}

/// Patch a subregion of an existing image. Image layout must be
/// SHADER_READ_ONLY_OPTIMAL (the resting state after `upload_texture`)
/// — we transition through TRANSFER_DST_OPTIMAL, copy from staging,
/// and transition back. One queue submit + wait per call, same shape
/// as `upload_texture`.
pub fn upload_texture_region(
    device:          &ash::Device,
    queue:           vk::Queue,
    cmd_pool:        vk::CommandPool,
    physical_device: vk::PhysicalDevice,
    instance:        &ash::Instance,
    image:           vk::Image,
    bytes:           &[u8],
    dst_x:           u32,
    dst_y:           u32,
    width:           u32,
    height:          u32,
) -> Result<()> {
    // SAFETY: `instance` owns `physical_device`.
    let device_mem_props = unsafe {
        instance.get_physical_device_memory_properties(physical_device)
    };
    let staging_size = checked_texture_staging_size(width, height, bytes.len())
        .ok_or_else(|| anyhow!("invalid empty or oversized texture upload: {width}x{height}, {} bytes", bytes.len()))?;
    let (off_x, off_y) = checked_region_offset(dst_x, dst_y)
        .ok_or_else(|| anyhow!("texture region offset ({dst_x}, {dst_y}) overflows i32"))?;
    let (staging_buf, staging_mem) = create_buffer(
        device, &device_mem_props, staging_size,
        vk::BufferUsageFlags::TRANSFER_SRC,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;
    // SAFETY: `staging_mem` is host-visible and at least `staging_size` bytes; unmapped before submit.
    unsafe {
        let p = device.map_memory(staging_mem, 0, staging_size,
            vk::MemoryMapFlags::empty())?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        device.unmap_memory(staging_mem);
    }

    let cb_alloc = vk::CommandBufferAllocateInfo::default()
        .command_pool(cmd_pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    // SAFETY: `cmd_pool` belongs to `device`.
    let cb = unsafe { device.allocate_command_buffers(&cb_alloc) }?[0];
    // SAFETY: `cb`, `staging_buf`, and `image` belong to `device`; we wait for `queue` idle before freeing staging resources.
    unsafe {
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        device.begin_command_buffer(cb, &begin)?;

        let to_dst = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(image_subresource());
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[], &[], &[to_dst]);

        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(0).buffer_image_height(0)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0, base_array_layer: 0, layer_count: 1,
            })
            .image_offset(vk::Offset3D { x: off_x, y: off_y, z: 0 })
            .image_extent(vk::Extent3D { width, height, depth: 1 });
        device.cmd_copy_buffer_to_image(
            cb, staging_buf, image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);

        let to_shader = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(image_subresource());
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[], &[], &[to_shader]);

        device.end_command_buffer(cb)?;
        let cb_arr = [cb];
        let submit = vk::SubmitInfo::default().command_buffers(&cb_arr);
        device.queue_submit(queue, &[submit], vk::Fence::null())?;
        device.queue_wait_idle(queue)?;

        device.free_command_buffers(cmd_pool, &[cb]);
        device.destroy_buffer(staging_buf, None);
        device.free_memory(staging_mem, None);
    }
    Ok(())
}

// ── helpers ─────────────────────────────────────────────────────────

fn image_subresource() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0, level_count: 1,
        base_array_layer: 0, layer_count: 1,
    }
}

fn create_buffer(
    device:          &ash::Device,
    mem_props:       &vk::PhysicalDeviceMemoryProperties,
    size:            vk::DeviceSize,
    usage:           vk::BufferUsageFlags,
    props:           vk::MemoryPropertyFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory)> {
    let info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: `device` is valid and `info` is self-contained.
    let buf = unsafe { device.create_buffer(&info, None) }?;
    // SAFETY: `buf` was created on `device`.
    let req = unsafe { device.get_buffer_memory_requirements(buf) };
    let mem_type = find_memory_type(mem_props, req.memory_type_bits, props)?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size).memory_type_index(mem_type);
    // SAFETY: `device` is valid and `alloc` satisfies `req`.
    let mem = unsafe { device.allocate_memory(&alloc, None) }?;
    // SAFETY: `buf` and `mem` belong to `device` and satisfy alignment/size.
    unsafe { device.bind_buffer_memory(buf, mem, 0) }?;
    Ok((buf, mem))
}

pub(crate) fn checked_texture_staging_size(
    width: u32,
    height: u32,
    byte_len: usize,
) -> Option<vk::DeviceSize> {
    if width == 0 || height == 0 || byte_len == 0 {
        return None;
    }
    u64::try_from(byte_len).ok()
}

pub(crate) fn checked_region_offset(dst_x: u32, dst_y: u32) -> Option<(i32, i32)> {
    let x = i32::try_from(dst_x).ok()?;
    let y = i32::try_from(dst_y).ok()?;
    Some((x, y))
}

pub(crate) fn select_memory_type_from_flags(
    memory_type_count: u32,
    memory_flags: &[u32; 32],
    type_bits: u32,
    needed_bits: u32,
) -> Option<u32> {
    let count = memory_type_count.min(32);
    for i in 0..count {
        let bit = 1u32 << i;
        if (type_bits & bit) != 0 && (memory_flags[i as usize] & needed_bits) == needed_bits {
            return Some(i);
        }
    }
    None
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    needed:  vk::MemoryPropertyFlags,
) -> Result<u32> {
    let mut flags = [0u32; 32];
    let count = props.memory_type_count.min(props.memory_types.len() as u32);
    for i in 0..count as usize {
        flags[i] = props.memory_types[i].property_flags.as_raw();
    }
    select_memory_type_from_flags(count, &flags, type_bits, needed.as_raw())
        .ok_or_else(|| anyhow!("no memory type matches bits={type_bits:#x} props={needed:?}"))
}

#[cfg(test)]
mod w19_tests {
    use super::*;
    use crate::frame::{checked_glyph_slot_sizes, checked_op_buffer_sizes};

    #[test]
    fn buffer_size_helpers_reject_zero_and_overflow() {
        assert_eq!(checked_op_buffer_sizes(0, 48, 32), None);
        assert_eq!(checked_op_buffer_sizes(4, 0, 32), None);
        assert_eq!(checked_op_buffer_sizes(4, u64::MAX, 32), None);
        assert_eq!(checked_op_buffer_sizes(2, 48, 32), Some((16 + 96, 64)));
        assert_eq!(checked_glyph_slot_sizes(0), None);
        assert!(checked_glyph_slot_sizes(10).is_some());
    }

    #[test]
    fn texture_upload_and_memory_type_selection_enforce_bounds() {
        assert_eq!(checked_texture_staging_size(0, 4, 16), None);
        assert_eq!(checked_texture_staging_size(4, 0, 16), None);
        assert_eq!(checked_texture_staging_size(4, 4, 0), None);
        assert_eq!(checked_texture_staging_size(4, 4, 64), Some(64));

        assert_eq!(checked_region_offset(u32::MAX, 0), None);
        assert_eq!(checked_region_offset(12, 34), Some((12, 34)));

        let flags = [0u32; 32];
        assert_eq!(select_memory_type_from_flags(u32::MAX, &flags, u32::MAX, 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::frame::checked_op_buffer_sizes;

    #[kani::proof]
    fn verify_op_buffer_sizes_soundness() {
        let max_inst: u32 = kani::any();
        let node_bytes: u64 = kani::any();
        let inst_bytes: u64 = kani::any();
        if let Some((scene_sz, inst_sz)) = checked_op_buffer_sizes(max_inst, node_bytes, inst_bytes) {
            assert!(max_inst > 0);
            assert!(scene_sz > 16);
            assert!(inst_sz > 0);
        }
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn verify_select_memory_type_bounded() {
        let count: u32 = kani::any();
        let type_bits: u32 = kani::any();
        let needed: u32 = kani::any();
        let flags = [needed; 32];
        if let Some(idx) = select_memory_type_from_flags(count, &flags, type_bits, needed) {
            assert!(idx < 32);
            assert!(idx < count);
            assert!((type_bits & (1u32 << idx)) != 0);
        }
    }

    #[kani::proof]
    fn verify_region_offset_non_negative() {
        let x: u32 = kani::any();
        let y: u32 = kani::any();
        if let Some((ix, iy)) = checked_region_offset(x, y) {
            assert!(ix >= 0 && iy >= 0);
        }
    }
}
