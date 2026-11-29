//! Bounded diffuse path integration for a window-sized offscreen target.
//! The compute shader and host share a std430 storage buffer. A dispatch
//! writes one linear RGBA32F pixel per invocation.

use anyhow::{ensure, Context, Result};
use ash::{vk, Device};

/// A two-sided diffuse triangle in world-space metres.
#[derive(Clone, Copy, Debug)]
pub struct TraceTriangle {
    pub vertices: [[f32; 3]; 3],
    pub albedo: [f32; 3],
}

/// World-space pinhole camera and uniform incident linear RGB radiance.
#[derive(Clone, Copy, Debug)]
pub struct TraceView {
    pub origin: [f32; 3],
    pub lower_left: [f32; 3],
    pub horizontal: [f32; 3],
    pub vertical: [f32; 3],
    pub environment: [f32; 3],
}

const MAX_TRIANGLES: usize = 128;
const HEADER_ROWS: usize = 6;
const PIXEL_OFFSET: usize = (HEADER_ROWS + 4 * MAX_TRIANGLES) * 16;
const SPV_V11: &[u8] = include_bytes!("../shaders/physical.v11.comp.spv");
const SPV_V10: &[u8] = include_bytes!("../shaders/physical.comp.spv");

#[derive(Debug)]
pub struct TraceWorkLimit;
impl std::fmt::Display for TraceWorkLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("trace exceeds intersection work limit")
    }
}
impl std::error::Error for TraceWorkLimit {}

/// A candidate rejected before device submission may be retried on its connection.
#[derive(Debug)]
pub enum EffectError {
    Capacity,
    Invalid,
    Device(anyhow::Error),
}

pub(crate) fn validate(
    size: vk::Extent2D,
    triangles: &[TraceTriangle],
    view: &TraceView,
    samples: u32,
    max_bounces: u32,
) -> Result<()> {
    ensure!(
        size.width > 0 && size.height > 0 && size.width <= 1024 && size.height <= 1024,
        "trace extent outside 1..=1024"
    );
    ensure!(
        triangles.len() <= MAX_TRIANGLES && (1..=64).contains(&samples) && max_bounces <= 2,
        "trace exceeds triangle, sample or interaction limit"
    );
    let work = u64::from(size.width)
        * u64::from(size.height)
        * triangles.len().max(1) as u64
        * u64::from(samples)
        * u64::from(max_bounces + 1);
    if work > 64_000_000 {
        return Err(TraceWorkLimit.into());
    }
    let coordinate = |v: &[f32; 3]| v.iter().all(|x| x.abs() <= 1e6);
    ensure!(
        [
            &view.origin,
            &view.lower_left,
            &view.horizontal,
            &view.vertical
        ]
        .into_iter()
        .all(coordinate)
            && view.environment.iter().all(|e| (0.0..=1e6).contains(e)),
        "invalid camera or environment"
    );
    ensure!(
        triangles.iter().all(|t| t.vertices.iter().all(coordinate)
            && t.albedo.iter().all(|x| (0.0..=1.0).contains(x))),
        "invalid trace triangle"
    );
    let h = view.horizontal.map(f64::from);
    let v = view.vertical.map(f64::from);
    let normal = [
        h[1] * v[2] - h[2] * v[1],
        h[2] * v[0] - h[0] * v[2],
        h[0] * v[1] - h[1] * v[0],
    ];
    let offset = (0..3)
        .map(|i| normal[i] * (f64::from(view.lower_left[i]) - f64::from(view.origin[i])))
        .sum::<f64>();
    ensure!(offset.abs() > 1e-12, "degenerate camera image plane");
    Ok(())
}

pub(crate) struct TraceKernel {
    device: Device,
    size: vk::Extent2D,
    bytes: u64,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pipelines: Vec<vk::Pipeline>,
    pub(crate) storage_bytes: u64,
    commands: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    pending: bool,
    triangles: Vec<TraceTriangle>,
    pub(crate) triangle_upload_bytes: u64,
}

impl TraceKernel {
    pub(crate) fn new(
        device: &Device,
        props: &vk::PhysicalDeviceMemoryProperties,
        family: u32,
        api_version: u32,
        size: vk::Extent2D,
        bundle: Option<&fresco_bundle::physical::PhysicalBundle>,
        storage_limit: u64,
    ) -> Result<Self> {
        let planes = if bundle.is_some() { 2 } else { 1 };
        let bytes =
            PIXEL_OFFSET as u64 + u64::from(size.width) * u64::from(size.height) * 16 * planes;
        let (buffer, memory, storage_bytes) = super::headless::create_bounded_buffer(
            device,
            props,
            bytes,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            storage_limit,
        )?;
        let mut k = Self {
            device: device.clone(),
            size,
            bytes,
            buffer,
            memory,
            set_layout: vk::DescriptorSetLayout::null(),
            pool: vk::DescriptorPool::null(),
            layout: vk::PipelineLayout::null(),
            pipelines: Vec::new(),
            storage_bytes,
            commands: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            pending: false,
            triangles: Vec::new(),
            triangle_upload_bytes: 0,
        };
        let integrator = if api_version >= vk::API_VERSION_1_1 { SPV_V11 } else { SPV_V10 };
        let code = ash::util::read_spv(&mut std::io::Cursor::new(integrator))?;
        // SAFETY: all objects belong to this device. Temporary descriptor and
        // pipeline info slices remain live for the calls that consume them.
        // The command references only handles owned by this kernel.
        unsafe {
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)];
            k.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 1,
            }];
            k.pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .pool_sizes(&sizes)
                    .max_sets(1),
                None,
            )?;
            let layouts = [k.set_layout];
            let set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(k.pool)
                    .set_layouts(&layouts),
            )?[0];
            let data = [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .range(bytes)];
            device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&data)],
                &[],
            );
            k.layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts),
                None,
            )?;
            let extra = bundle
                .into_iter()
                .flat_map(|b| b.stages().iter().map(Vec::as_slice));
            for words in std::iter::once(code.as_slice()).chain(extra) {
                let shader = device.create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(words),
                    None,
                )?;
                let stage = vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(shader)
                    .name(c"main");
                let info = vk::ComputePipelineCreateInfo::default()
                    .stage(stage)
                    .layout(k.layout);
                let result =
                    device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
                device.destroy_shader_module(shader, None);
                match result {
                    Ok(pipelines) => k.pipelines.extend(pipelines),
                    Err((partial, e)) => {
                        for p in partial {
                            device.destroy_pipeline(p, None);
                        }
                        return Err(e.into());
                    }
                }
            }
            k.commands = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )?;
            k.cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(k.commands)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            k.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            device.begin_command_buffer(k.cmd, &vk::CommandBufferBeginInfo::default())?;
            device.cmd_bind_descriptor_sets(
                k.cmd,
                vk::PipelineBindPoint::COMPUTE,
                k.layout,
                0,
                &[set],
                &[],
            );
            for (i, &pipeline) in k.pipelines.iter().enumerate() {
                if i != 0 {
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(
                            vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::SHADER_READ,
                        )
                        .dst_access_mask(
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        );
                    device.cmd_pipeline_barrier(
                        k.cmd,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[barrier],
                        &[],
                        &[],
                    );
                }
                device.cmd_bind_pipeline(k.cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
                device.cmd_dispatch(k.cmd, size.width.div_ceil(8), size.height.div_ceil(8), 1);
            }
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            device.cmd_pipeline_barrier(
                k.cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
            device.end_command_buffer(k.cmd)?;
        }
        Ok(k)
    }

    pub(crate) fn has_effect(&self) -> bool {
        self.pipelines.len() == 3
    }

    pub(crate) fn wait(&mut self) -> Result<()> {
        if self.pending {
            // SAFETY: the last submit used this fence. A timeout preserves
            // both pending state and all resources referenced by that submit.
            unsafe {
                self.device
                    .wait_for_fences(&[self.fence], true, 5_000_000_000)
            }
            .context("trace completion within five seconds")?;
            self.pending = false;
        }
        Ok(())
    }

    pub(crate) fn submit_with_gain(
        &mut self,
        queue: vk::Queue,
        triangles: &[TraceTriangle],
        view: &TraceView,
        gain: f32,
    ) -> Result<(), EffectError> {
        if !self.has_effect() || !(0.0..=4.0).contains(&gain) {
            return Err(EffectError::Invalid);
        }
        validate(self.size, triangles, view, 64, 2).map_err(|e| {
            if e.is::<TraceWorkLimit>() {
                EffectError::Capacity
            } else {
                EffectError::Invalid
            }
        })?;
        self.submit(queue, triangles, view, 64, 2, gain)
            .map_err(EffectError::Device)
    }

    pub(crate) fn draw_with_gain(
        &mut self,
        queue: vk::Queue,
        triangles: &[TraceTriangle],
        view: &TraceView,
        gain: f32,
    ) -> Result<Vec<[f32; 4]>, EffectError> {
        self.submit_with_gain(queue, triangles, view, gain)?;
        self.readback().map_err(EffectError::Device)
    }

    pub(crate) fn draw(
        &mut self,
        queue: vk::Queue,
        triangles: &[TraceTriangle],
        view: &TraceView,
        samples: u32,
        max_bounces: u32,
        gain: f32,
    ) -> Result<Vec<[f32; 4]>> {
        self.submit(queue, triangles, view, samples, max_bounces, gain)?;
        self.readback()
    }

    fn submit(
        &mut self,
        queue: vk::Queue,
        triangles: &[TraceTriangle],
        view: &TraceView,
        samples: u32,
        max_bounces: u32,
        gain: f32,
    ) -> Result<()> {
        self.wait()?;
        let row = |v: [f32; 3], w: f32| [v[0], v[1], v[2], w].map(f32::to_bits);
        let header = [
            [
                self.size.width,
                self.size.height,
                triangles.len() as u32,
                samples,
            ],
            row(view.origin, max_bounces as f32),
            row(view.lower_left, 0.0),
            row(view.horizontal, 0.0),
            row(view.vertical, 0.0),
            row(view.environment, gain),
        ];
        // SAFETY: coherent memory is idle and large enough for the validated
        // input. Vulkan submission makes preceding host writes visible.
        unsafe {
            let p =
                self.device
                    .map_memory(self.memory, 0, self.bytes, vk::MemoryMapFlags::empty())?;
            let rows = p.cast::<[u32; 4]>();
            std::ptr::copy_nonoverlapping(header.as_ptr(), rows, header.len());
            for (i, triangle) in triangles.iter().enumerate() {
                let base = rows.add(HEADER_ROWS + i * 4);
                let old = self.triangles.get(i);
                if old.is_none_or(|t| t.vertices != triangle.vertices) {
                    let vertices = triangle.vertices.map(|v| row(v, 0.0));
                    std::ptr::copy_nonoverlapping(vertices.as_ptr(), base, 3);
                    self.triangle_upload_bytes += 48;
                }
                if old.is_none_or(|t| t.albedo != triangle.albedo) {
                    base.add(3).write(row(triangle.albedo, 0.0));
                    self.triangle_upload_bytes += 16;
                }
            }
            self.device.unmap_memory(self.memory);
            self.triangles.clear();
            self.triangles.extend_from_slice(triangles);
            self.device.reset_fences(&[self.fence])?;
            let cmds = [self.cmd];
            self.device.queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )?;
        }
        self.pending = true;
        Ok(())
    }

    pub(crate) fn is_complete(&self) -> Result<bool> {
        // SAFETY: the kernel owns this live fence through completion and readback.
        Ok(unsafe { self.device.get_fence_status(self.fence) }?)
    }

    pub(crate) fn readback(&mut self) -> Result<Vec<[f32; 4]>> {
        self.wait()?;
        let n = self.size.width as usize * self.size.height as usize;
        let mut pixels = vec![[0.0f32; 4]; n];
        // SAFETY: shader writes precede the host barrier and signalled fence.
        // The mapped range contains exactly n aligned vec4s after the header.
        unsafe {
            let p =
                self.device
                    .map_memory(self.memory, 0, self.bytes, vk::MemoryMapFlags::empty())?;
            let output = p.cast::<u8>().add(PIXEL_OFFSET).cast::<[f32; 4]>();
            std::ptr::copy_nonoverlapping(output, pixels.as_mut_ptr(), n);
            self.device.unmap_memory(self.memory);
        }
        Ok(pixels)
    }
}

impl Drop for TraceKernel {
    fn drop(&mut self) {
        // SAFETY: construction failures precede any submit. Otherwise the
        // owning renderer waits for the device before releasing the kernel.
        // Null handles cover the partially initialized case.
        unsafe {
            let d = &self.device;
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.commands, None);
            for pipeline in self.pipelines.drain(..) {
                d.destroy_pipeline(pipeline, None);
            }
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a Vulkan compute device"]
    fn camera_preserves_sub_ulp_image_plane_offsets_at_large_world_coordinates() {
        let mut renderer = crate::HeadlessRenderer::new(1, 1).unwrap();
        let x = 995_000.0;
        // At this x an f32 ULP is 1/16. The two contributions of 1/64
        // disappear if added independently to the world-space coordinate.
        let view = TraceView {
            origin: [x, 0., 0.],
            lower_left: [x, -0.5, -0.5],
            horizontal: [0.03125, 1., 0.],
            vertical: [0.03125, 0., 1.],
            environment: [1.; 3],
        };
        let triangle = TraceTriangle {
            vertices: [[x + 1., -1., -1.], [x + 1., 1., -1.], [x + 1., 0., 1.]],
            albedo: [0.5, 0.25, 0.75],
        };
        assert_eq!(
            renderer.trace_physical(&[triangle], &view, 1, 1).unwrap(),
            [[0.5, 0.25, 0.75, 1.]]
        );
    }

    #[test]
    fn bound_trace_work_and_numeric_inputs_before_allocating() {
        let size = vk::Extent2D {
            width: 80,
            height: 60,
        };
        let mut view = TraceView {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
            environment: [1.; 3],
        };
        let mut triangle = TraceTriangle {
            vertices: [[0.; 3], [1., 0., 0.], [0., 1., 0.]],
            albedo: [0.5; 3],
        };
        assert!(validate(size, &[triangle], &view, 64, 2).is_ok());
        assert!(validate(size, &[triangle; MAX_TRIANGLES], &view, 64, 2).is_err());
        assert!(validate(size, &[triangle], &view, 0, 2).is_err());
        assert!(validate(size, &[triangle], &view, 65, 2).is_err());
        assert!(validate(size, &[triangle], &view, 64, 3).is_err());
        triangle.albedo[1] = f32::NAN;
        assert!(validate(size, &[triangle], &view, 1, 0).is_err());
        view.environment[1] = f32::INFINITY;
        assert!(validate(size, &[], &view, 1, 0).is_err());
        view.environment[1] = 0.;
        view.origin = view.lower_left;
        assert!(validate(size, &[], &view, 1, 0).is_err());
    }
}
