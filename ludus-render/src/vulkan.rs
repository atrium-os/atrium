//! The Vulkan backend of the device interface. Headless: it renders into its
//! own images and copies them out. Vulkan 1.0 core and no extensions, so it
//! runs on the Atrium ICD, a vendor driver or a software rasteriser alike.

use std::collections::HashMap;

use ash::vk;

use crate::device::{
    Blend, BufferId, BufferUse, Device, Draw, Error, GpuParts, GpuTimestampInfo, Pass, PipelineDesc,
    PipelineId, Readback, Result, TargetId, TextureId, JOINT_BYTES, MAX_DRAW_CONSTANTS,
    MAX_FRAME_CONSTANTS, MAX_JOINTS, MAX_LIGHT_TABLE, MAX_SPOT_SHADOWS, OWN_BYTES, ROW_BYTES,
};

const COLOUR: vk::Format = vk::Format::R32G32B32A32_SFLOAT;
const VISIBILITY: vk::Format = vk::Format::R32G32_UINT;
const DEPTH: vk::Format = vk::Format::D32_SFLOAT;
const TEXTURE: vk::Format = vk::Format::R8G8B8A8_SRGB;
/// A frame as it is shown: the colour, clamped and sRGB-encoded by the
/// scene's fragment shader, which writes it to a third target of this
/// format. The encoding is the shader's so that it does not depend on how
/// a driver stores to an sRGB target.
const SHOWN: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// One channel as the fragment shader encodes it for `SHOWN`.
/// Timed passes kept for a measurement.
const PARTS_KEPT: usize = 1 << 16;
/// Hardware timestamp query pool slots:
/// `[0, 1]` = shadow pass, `[2, 3]` = depth pre-pass,
/// `[4, 5]` = scene colour pass, `[6, 7]` = show pass.
const GPU_TS_SLOTS: u32 = 8;
const TS_SHADOW_START: u32 = 0;
const TS_SHADOW_END: u32 = 1;
const TS_PREPASS_START: u32 = 2;
const TS_PREPASS_END: u32 = 3;
const TS_SCENE_START: u32 = 4;
const TS_SCENE_END: u32 = 5;
const TS_SHOW_START: u32 = 6;
const TS_SHOW_END: u32 = 7;
/// Host wait interval between the two positive-control calibration passes.
const CALIBRATION_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Validate raw queue-family `timestamp_valid_bits` and device `timestamp_period`
/// (`ns/tick`). Returns `None` when hardware timestamps are absent or unusable.
fn usable_timestamp_caps(valid_bits: u32, period_ns: f32) -> Option<(u32, f32)> {
    if (1..=64).contains(&valid_bits) && period_ns.is_finite() && period_ns > 0.0 {
        Some((valid_bits, period_ns))
    } else {
        None
    }
}

/// Convert two raw GPU timestamp counter samples into elapsed nanoseconds,
/// masking undefined upper bits above `valid_bits` and handling wrap-around.
fn timestamp_delta_ns(start: u64, end: u64, valid_bits: u32, period_ns: f32) -> Option<f64> {
    let (valid_bits, period_ns) = usable_timestamp_caps(valid_bits, period_ns)?;
    let mask = if valid_bits == 64 { u64::MAX } else { (1u64 << valid_bits) - 1 };
    let delta_ticks = (end & mask).wrapping_sub(start & mask) & mask;
    let ns = (delta_ticks as f64) * f64::from(period_ns);
    ns.is_finite().then_some(ns)
}

/// Convert two raw GPU timestamp counter samples into rounded microseconds,
/// saturating at `u64::MAX` without overflow.
fn timestamp_delta_us(start: u64, end: u64, valid_bits: u32, period_ns: f32) -> Option<u64> {
    let ns = timestamp_delta_ns(start, end, valid_bits, period_ns)?;
    let us = (ns / 1_000.0).round();
    if !us.is_finite() || us < 0.0 {
        return None;
    }
    Some(if us >= u64::MAX as f64 { u64::MAX } else { us as u64 })
}

fn summarize_parts(samples: &[u64]) -> (usize, [u64; 3]) {
    let mut t = samples.to_vec();
    t.sort_unstable();
    (t.len(), [1, 5, 9].map(|tenths| t.get(t.len() * tenths / 10).copied().unwrap_or(0)))
}

fn shown_channel(linear: f32) -> f32 {
    let c = if linear.is_finite() { linear.clamp(0.0, 1.0) } else { 0.0 };
    if c <= 0.003_130_8 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}
/// The longest side of a texture, matching the scene contract.
const MAX_TEXTURE_SIDE: u32 = 4096;
// `levelled` in `shaders/scene.frag` names no level past the twelfth,
// the last of an image this long: a longer side needs that bound raised.
const _: () = assert!(MAX_TEXTURE_SIDE == 1 << 12 && fresco_3d::MAX_TEXTURE_SIDE <= MAX_TEXTURE_SIDE);
/// How many textures may exist at once.
const MAX_TEXTURES: u32 = 1024;
/// The most bytes of texels a device holds, every level of every texture
/// counted: a texture that would pass it is refused.
const MAX_TEXTURE_BYTES: u64 = 1 << 30;
/// Joints buffers alive at once.
const MAX_POSES: u32 = 256;
/// Own-number buffers at once: a few materials a stage, a few stages.
const MAX_OWNS: u32 = 1024;
/// Groups of textures one device may hold.
const MAX_GROUPS: u32 = 1024;
/// A texture of plain numbers: the bytes as they are, over 255.
const TEXTURE_PLAIN: vk::Format = vk::Format::R8G8B8A8_UNORM;
/// What the vertex stage's block of joints spans: every joints buffer is
/// this long on the device, zero past its joints.
const JOINTS_BLOCK: u64 = (MAX_JOINTS * JOINT_BYTES) as u64;
/// The largest target side, matching the reference renderer.
const MAX_EXTENT: u32 = 4096;
/// How long one pass may take before the device is treated as hung.
const PASS_TIMEOUT_NS: u64 = 30_000_000_000;

fn failed(what: &'static str) -> impl Fn(vk::Result) -> Error {
    move |code| Error::Device(format!("{what}: {code}"))
}

#[derive(Clone, Copy, Default)]
struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

#[derive(Clone, Copy, Default)]
struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    bytes: u64,
}

struct Pipeline {
    /// One for each [`Kept`] a pass can ask of it, made when a pass first
    /// draws with it so or [`Device::make_ready`] names it.
    made: [Option<vk::Pipeline>; 3],
    /// What they are made of.
    made_of: MadeOf,
    layout: vk::PipelineLayout,
    constants: u32,
    /// Depth only, into a shadow target.
    shadow: bool,
    /// Depth only, into the scene depth target (reverse-Z pre-pass).
    depth_only: bool,
    /// Its fragment stage samples a draw's texture.
    textured: bool,
    /// Its vertex stage reads an instance's row.
    rows: bool,
    /// Its vertex stage reads a draw's joints.
    skin: bool,
    /// Drawn after a scene pass, into the shown colour alone.
    show: bool,
    /// Its fragment stage reads a draw's own numbers.
    own: bool,
}

/// Which of a scene pass's three colour targets it keeps. The others are
/// neither cleared nor written: on a GPU that shares the host's memory
/// their twenty bytes a pixel, twice, are a good part of a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// All of them, for a check.
    All,
    /// The colour alone: what the show pass after it samples.
    Colour,
    /// The colour as shown, alone.
    Shown,
}

impl Kept {
    /// Its place among a pipeline's and the device's lean ones.
    fn lean(self) -> Option<usize> {
        match self {
            Kept::All => None,
            Kept::Colour => Some(0),
            Kept::Shown => Some(1),
        }
    }

    /// Whether it keeps the colour, the shown colour and the visibility.
    fn targets(self) -> [bool; 3] {
        match self {
            Kept::All => [true; 3],
            Kept::Colour => [true, false, false],
            Kept::Shown => [false, true, false],
        }
    }
}

impl Pipeline {
    /// Which of its pipelines draws in a pass that keeps `kept`: only a
    /// scene pipeline that does not blend writes what is asked, the others
    /// one thing whatever a pass keeps.
    fn drawn_as(&self, kept: Kept) -> Kept {
        match self.shadow || self.depth_only || self.show || self.made_of.rest.blend.is_some() {
            true => Kept::All,
            false => kept,
        }
    }

    /// The one that writes what a pass keeps, if `make` made it.
    fn keeping(&self, kept: Kept) -> Option<vk::Pipeline> {
        self.made[self.drawn_as(kept) as usize]
    }
}

/// A pipeline's description, its stages held apart.
struct MadeOf {
    vertex: vk::ShaderModule,
    fragment: Option<vk::ShaderModule>,
    /// All but the stages, which are not here.
    rest: PipelineDesc<'static>,
}

impl MadeOf {
    /// What it draws, for whoever reads that a device would not make it.
    fn draws(&self) -> &'static str {
        match self.rest {
            PipelineDesc { show: true, .. } => "the frame as shown",
            PipelineDesc { depth_only: true, cut: true, .. } => "a cut-out's depth pre-pass",
            PipelineDesc { depth_only: true, .. } => "a depth pre-pass",
            PipelineDesc { cut: true, .. } => "a cut-out's shadow",
            _ if self.fragment.is_none() => "a shadow",
            PipelineDesc { finish: true, .. } => "a finish",
            PipelineDesc { own: true, .. } => "a game's surface stage",
            PipelineDesc { blend: Some(_), .. } => "particles",
            PipelineDesc { rows: true, .. } => "a batch",
            PipelineDesc { skin: Some(_), .. } => "a skinned mesh",
            _ => "a mesh",
        }
    }
}

#[derive(Clone, Copy)]
struct Texture {
    image: Image,
    /// Set 1 for a draw that samples it: itself, then white four times.
    set: vk::DescriptorSet,
    /// Read as plain numbers and not as colour.
    plain: bool,
    /// The bytes of its texels, every level counted.
    bytes: u64,
}

/// How many textures a draw's set names: the base colour and a finish's
/// four more.
const GROUP: usize = 5;

struct ShadowTarget {
    image: Image,
    framebuffer: vk::Framebuffer,
    side: u32,
    /// Whether a pass has drawn into it, so that it can be sampled.
    drawn: bool,
}

pub struct Vulkan {
    /// For the probe test of `tests/reference.rs` only, and set by nothing
    /// else: a batch is drawn as one draw an instance, each with its own
    /// first instance, and not as one draw of them all. The picture is
    /// the same and the cost is not, so no game or worker may set it.
    #[doc(hidden)]
    pub one_instance_a_draw: bool,
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    physical: vk::PhysicalDevice,
    memory: vk::PhysicalDeviceMemoryProperties,
    name: String,
    extent: vk::Extent2D,
    colour: Image,
    visibility: Image,
    depth: Image,
    render_pass: vk::RenderPass,
    /// The same pass keeping fewer of its targets, by [`Kept`]: their
    /// framebuffer and pipelines are the first one's, for passes that
    /// differ in what they load and store alone are compatible.
    lean_passes: [vk::RenderPass; 2],
    /// Scene passes matching `Kept::{All, Colour, Shown}` that load the depth
    /// populated by `depth_prepass_pass` instead of clearing it.
    load_depth_passes: [vk::RenderPass; 3],
    /// Depth-only scene pre-pass (clears depth to 0.0, stores it) and its
    /// single-attachment framebuffer.
    depth_prepass_pass: vk::RenderPass,
    depth_prepass_framebuffer: vk::Framebuffer,
    framebuffer: vk::Framebuffer,
    shadow_pass: vk::RenderPass,
    /// One uniform block and one sampled depth image, shared by every pass.
    set_layout: vk::DescriptorSetLayout,
    descriptors: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    frame_constants: Buffer,
    /// The uniform block of a scene pass's lights.
    light_table: Buffer,
    targets: HashMap<u32, ShadowTarget>,
    /// One uniform block of joints, for each joints buffer's own set, and
    /// those sets by their buffer's id, each with the bytes of joints its
    /// buffer was made with.
    joints_layout: vk::DescriptorSetLayout,
    joints_sets: vk::DescriptorPool,
    joints: HashMap<u32, (vk::DescriptorSet, u64)>,
    /// The same for a surface stage's own numbers: one uniform block the
    /// fragment stage reads, a set for each own buffer by its id.
    own_layout: vk::DescriptorSetLayout,
    own_sets: vk::DescriptorPool,
    owns: HashMap<u32, vk::DescriptorSet>,
    /// One sampled colour image, for each texture's own set.
    texture_layout: vk::DescriptorSetLayout,
    texture_sets: vk::DescriptorPool,
    texture_sampler: vk::Sampler,
    textures: HashMap<u32, Texture>,
    /// The bytes of texels the textures may hold between them.
    texture_budget: u64,
    /// Each group's set, and the five textures it names.
    groups: HashMap<u32, (vk::DescriptorSet, [u32; GROUP])>,
    /// What a draw without a texture samples. Its id is never handed out.
    white: u32,
    colour_out: Buffer,
    visibility_out: Buffer,
    /// What a pass leaves for the host to read.
    readback: Readback,
    /// The scene pass's third target, and its copy for the host.
    /// Pipelines made so far.
    made: u64,
    shown: Image,
    /// Whether the device writes some of a pass's targets and not others
    /// (Vulkan's `independentBlend`).
    masks_apart: bool,
    shown_out: Buffer,
    /// The pass a show pipeline draws in, into the shown colour alone, and
    /// the set through which it samples the finished colour. Null on a
    /// device that cannot sample its colour target.
    show_pass: vk::RenderPass,
    show_framebuffer: vk::Framebuffer,
    show_sampler: vk::Sampler,
    show_set: vk::DescriptorSet,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    buffers: HashMap<u32, (Buffer, BufferUse)>,
    pipelines: HashMap<u32, Pipeline>,
    next_id: u32,
    /// Whether a pass has completed, so that there is something to read.
    rendered: bool,
    /// What the last completed scene pass left to read.
    read_as: Option<Readback>,
    /// For a measurement: microseconds of each shadow pass, each scene pass,
    /// each scene pass's copies as a submission of their own, and each read
    /// of the shown bytes. The latest `PARTS_KEPT` of each.
    parts: Option<[Vec<u64>; 4]>,
    /// The last scene pass timed, in microseconds.
    last_scene: Option<u64>,
    /// Hardware timestamp query pool (`GPU_TS_SLOTS` slots); null when the
    /// queue family lacks timestamps (`timestamp_valid_bits == 0`).
    query_pool: vk::QueryPool,
    /// Hardware timestamp counter metadata when `query_pool` is live.
    timestamp_info: Option<GpuTimestampInfo>,
    /// For a measurement: hardware GPU pass durations in microseconds for
    /// `[0: shadow, 1: depth_prepass, 2: scene_colour, 3: show]`.
    gpu_parts: Option<[Vec<u64>; 4]>,
    /// True only on Mesa CPU `llvmpipe`, where a 0-colour-attachment depth-only
    /// pass followed by a 3-colour-attachment pass in the same submission leaks
    /// `color_write_mask` onto blended draws' masked attachments. Hardware GPUs
    /// and Atrium ICD keep both passes in one command buffer and submission.
    split_prepass: bool,
}

impl Vulkan {
    /// Open the first adapter with a graphics queue, or the first whose name
    /// contains `LUDUS_VK_DEVICE` if that is set, with a target of this size.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
            return Err(Error::Invalid("target extent"));
        }
        // SAFETY: loading the system Vulkan loader runs its initialisers and
        // nothing else; no Vulkan object exists yet.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| Error::Device(format!("Vulkan loader: {e}")))?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_0);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: `info` and what it points to live across the call.
        let instance =
            unsafe { entry.create_instance(&info, None) }.map_err(failed("create instance"))?;

        let chosen = Self::choose(&instance);
        let (physical, family, name, timestamp_info, split_prepass) = match chosen {
            Ok(found) => found,
            Err(e) => {
                // SAFETY: nothing was created from the instance.
                unsafe { instance.destroy_instance(None) };
                return Err(e);
            }
        };
        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        // SAFETY: `physical` came from this instance.
        let offered = unsafe { instance.get_physical_device_features(physical) };
        // Targets masked one by one are targets blended unlike each other.
        let features = vk::PhysicalDeviceFeatures::default()
            .independent_blend(offered.independent_blend == vk::TRUE);
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_features(&features);
        // SAFETY: `physical` came from this instance and `family` is one of
        // its queue families with at least one queue.
        let device = match unsafe { instance.create_device(physical, &info, None) } {
            Ok(device) => device,
            Err(code) => {
                // SAFETY: nothing was created from the instance.
                unsafe { instance.destroy_instance(None) };
                return Err(failed("create device")(code));
            }
        };
        // SAFETY: the device was created with one queue in `family`.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: `physical` belongs to `instance`.
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };

        // From here every handle lives in `this`, whose drop releases
        // whatever was created before a failure; null handles are skipped.
        let mut this = Self {
            one_instance_a_draw: false,
            _entry: entry,
            instance,
            device,
            queue,
            physical,
            memory,
            name,
            extent: vk::Extent2D { width, height },
            colour: Image::default(),
            visibility: Image::default(),
            depth: Image::default(),
            render_pass: vk::RenderPass::null(),
            lean_passes: [vk::RenderPass::null(); 2],
            load_depth_passes: [vk::RenderPass::null(); 3],
            depth_prepass_pass: vk::RenderPass::null(),
            depth_prepass_framebuffer: vk::Framebuffer::null(),
            framebuffer: vk::Framebuffer::null(),
            shadow_pass: vk::RenderPass::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            descriptors: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            sampler: vk::Sampler::null(),
            frame_constants: Buffer::default(),
            light_table: Buffer::default(),
            targets: HashMap::new(),
            joints_layout: vk::DescriptorSetLayout::null(),
            joints_sets: vk::DescriptorPool::null(),
            joints: HashMap::new(),
            own_layout: vk::DescriptorSetLayout::null(),
            own_sets: vk::DescriptorPool::null(),
            owns: HashMap::new(),
            texture_layout: vk::DescriptorSetLayout::null(),
            texture_sets: vk::DescriptorPool::null(),
            texture_sampler: vk::Sampler::null(),
            textures: HashMap::new(),
            texture_budget: MAX_TEXTURE_BYTES,
            groups: HashMap::new(),
            white: 0,
            colour_out: Buffer::default(),
            visibility_out: Buffer::default(),
            readback: Readback::Check,
            shown: Image::default(),
            made: 0,
            masks_apart: features.independent_blend == vk::TRUE,
            shown_out: Buffer::default(),
            show_pass: vk::RenderPass::null(),
            show_framebuffer: vk::Framebuffer::null(),
            show_sampler: vk::Sampler::null(),
            show_set: vk::DescriptorSet::null(),
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            buffers: HashMap::new(),
            pipelines: HashMap::new(),
            next_id: 1,
            rendered: false,
            read_as: None,
            parts: None,
            last_scene: None,
            query_pool: vk::QueryPool::null(),
            timestamp_info,
            gpu_parts: None,
            split_prepass,
        };
        this.build_target(family)?;
        Ok(this)
    }

    /// Open a Vulkan device with hardware timestamp queries disabled, for
    /// testing the `timestamp_valid_bits == 0` degradation path on hosts
    /// whose Vulkan adapter advertises timestamps.
    #[doc(hidden)]
    pub fn without_gpu_timestamps(width: u32, height: u32) -> Result<Self> {
        let mut this = Self::new(width, height)?;
        if this.query_pool != vk::QueryPool::null() {
            // SAFETY: `this.query_pool` belongs to `this.device`, is idle (no
            // work has been submitted yet), and is nulled immediately so `Drop`
            // will not double-destroy it.
            unsafe { this.device.destroy_query_pool(this.query_pool, None) };
            this.query_pool = vk::QueryPool::null();
        }
        this.timestamp_info = None;
        this.gpu_parts = None;
        Ok(this)
    }

    fn choose(
        instance: &ash::Instance,
    ) -> Result<(vk::PhysicalDevice, u32, String, Option<GpuTimestampInfo>, bool)> {
        let wanted = std::env::var("LUDUS_VK_DEVICE").ok();
        // SAFETY: the instance is live.
        let devices = unsafe { instance.enumerate_physical_devices() }
            .map_err(failed("enumerate adapters"))?;
        for physical in devices {
            // SAFETY: `physical` came from this instance.
            let properties = unsafe { instance.get_physical_device_properties(physical) };
            let name = properties
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if wanted.as_ref().is_some_and(|w| !name.contains(w.as_str())) {
                continue;
            }
            // SAFETY: as above.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let family = (0u32..)
                .zip(&families)
                .find(|(_, f)| f.queue_count > 0 && f.queue_flags.contains(vk::QueueFlags::GRAPHICS));
            let Some((family, family_props)) = family else { continue };
            for (format, feature, what) in [
                (COLOUR, vk::FormatFeatureFlags::COLOR_ATTACHMENT, "32-bit float colour target"),
                (VISIBILITY, vk::FormatFeatureFlags::COLOR_ATTACHMENT, "32-bit integer target"),
                (SHOWN, vk::FormatFeatureFlags::COLOR_ATTACHMENT, "8-bit colour target"),
                (DEPTH, vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT, "32-bit float depth"),
                (DEPTH, vk::FormatFeatureFlags::SAMPLED_IMAGE, "sampled 32-bit float depth"),
                (
                    TEXTURE,
                    vk::FormatFeatureFlags::SAMPLED_IMAGE
                        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
                    "filtered sRGB textures",
                ),
            ] {
                // SAFETY: as above.
                let props =
                    unsafe { instance.get_physical_device_format_properties(physical, format) };
                if !props.optimal_tiling_features.contains(feature) {
                    return Err(Error::Unsupported(what));
                }
            }
            let timestamp_info = usable_timestamp_caps(
                family_props.timestamp_valid_bits,
                properties.limits.timestamp_period,
            )
            .map(|(valid_bits, period_ns)| GpuTimestampInfo {
                valid_bits,
                period_ns,
                calibration_ratio: None,
            });
            let split_prepass = properties.device_type == vk::PhysicalDeviceType::CPU
                && name.to_ascii_lowercase().contains("llvmpipe");
            return Ok((physical, family, name, timestamp_info, split_prepass));
        }
        Err(Error::Unsupported("no Vulkan adapter with a graphics queue"))
    }

    fn memory_type(&self, allowed: u32, wanted: vk::MemoryPropertyFlags) -> Result<u32> {
        (0u32..)
            .zip(self.memory.memory_types.iter())
            .take(self.memory.memory_type_count as usize)
            .find(|(i, t)| allowed & (1 << i) != 0 && t.property_flags.contains(wanted))
            .map(|(i, _)| i)
            .ok_or(Error::Unsupported("memory type"))
    }

    fn image(
        &self,
        extent: vk::Extent2D,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
        out: &mut Image,
    ) -> Result<()> {
        self.image_of(extent, 1, format, usage, aspect, out)
    }

    /// An image of `levels` levels, each half the one before, and a view
    /// of them all.
    fn image_of(
        &self,
        extent: vk::Extent2D,
        levels: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
        out: &mut Image,
    ) -> Result<()> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })
            .mip_levels(levels)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: the device is live and `info` is complete. Each handle is
        // stored in `out` as soon as it exists, so drop releases it.
        unsafe {
            out.image = self.device.create_image(&info, None).map_err(failed("create image"))?;
            let needs = self.device.get_image_memory_requirements(out.image);
            let kind =
                self.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            out.memory =
                self.device.allocate_memory(&info, None).map_err(failed("image memory"))?;
            self.device
                .bind_image_memory(out.image, out.memory, 0)
                .map_err(failed("bind image"))?;
            let info = vk::ImageViewCreateInfo::default()
                .image(out.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: aspect,
                    base_mip_level: 0,
                    level_count: levels,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            out.view = self.device.create_image_view(&info, None).map_err(failed("image view"))?;
        }
        Ok(())
    }

    /// A buffer in memory the host can map.
    fn host_buffer(&self, bytes: u64, usage: vk::BufferUsageFlags, out: &mut Buffer) -> Result<()> {
        let info = vk::BufferCreateInfo::default()
            .size(bytes)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: the device is live and `info` is complete. Each handle is
        // stored in `out` as soon as it exists, so the caller can release it.
        unsafe {
            out.buffer = self.device.create_buffer(&info, None).map_err(failed("create buffer"))?;
            let needs = self.device.get_buffer_memory_requirements(out.buffer);
            // Cached memory where there is any: frames are read back from
            // these buffers, and a read of uncached memory is many times
            // slower than the copy it stands for.
            let coherent = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let kind = self
                .memory_type(needs.memory_type_bits, coherent | vk::MemoryPropertyFlags::HOST_CACHED)
                .or_else(|_| self.memory_type(needs.memory_type_bits, coherent))?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            out.memory =
                self.device.allocate_memory(&info, None).map_err(failed("buffer memory"))?;
            self.device
                .bind_buffer_memory(out.buffer, out.memory, 0)
                .map_err(failed("bind buffer"))?;
        }
        out.bytes = bytes;
        Ok(())
    }

    fn release(&self, buffer: Buffer) {
        // SAFETY: the handles are null or were created from this device, and
        // nothing submitted still uses them: every pass is waited for.
        unsafe {
            self.device.destroy_buffer(buffer.buffer, None);
            self.device.free_memory(buffer.memory, None);
        }
    }

    fn build_target(&mut self, family: u32) -> Result<()> {
        let attachment = vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC;
        // SAFETY: the instance and the adapter are live.
        let colour_as = unsafe {
            self.instance.get_physical_device_format_properties(self.physical, COLOUR)
        };
        // A show pass samples the finished colour, where the device can.
        let sampled = colour_as.optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE);
        let colour_usage =
            if sampled { attachment | vk::ImageUsageFlags::SAMPLED } else { attachment };
        let mut image = Image::default();
        let made =
            self.image(self.extent, COLOUR, colour_usage, vk::ImageAspectFlags::COLOR, &mut image);
        self.colour = image;
        made?;
        let mut image = Image::default();
        let made = self.image(
            self.extent,
            VISIBILITY,
            attachment,
            vk::ImageAspectFlags::COLOR,
            &mut image,
        );
        self.visibility = image;
        made?;
        let mut image = Image::default();
        let made =
            self.image(self.extent, SHOWN, attachment, vk::ImageAspectFlags::COLOR, &mut image);
        self.shown = image;
        made?;
        let mut image = Image::default();
        let made = self.image(
            self.extent,
            DEPTH,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            vk::ImageAspectFlags::DEPTH,
            &mut image,
        );
        self.depth = image;
        made?;

        let colour = |format| {
            vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        };
        let attachments = [
            colour(COLOUR),
            colour(SHOWN),
            colour(VISIBILITY),
            vk::AttachmentDescription::default()
                .format(DEPTH)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
        ];
        let colours = [
            vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            },
            vk::AttachmentReference {
                attachment: 1,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            },
            vk::AttachmentReference {
                attachment: 2,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            },
        ];
        let depth = vk::AttachmentReference {
            attachment: 3,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colours)
            .depth_stencil_attachment(&depth)];
        // What the pass wrote to its colour targets is there for the copies
        // that follow it in the same command buffer.
        let after = [vk::SubpassDependency::default()
            .src_subpass(0)
            .dst_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
        for kept in [Kept::All, Kept::Colour, Kept::Shown] {
            let mut attachments = attachments;
            for (target, kept) in attachments.iter_mut().zip(kept.targets()) {
                if !kept {
                    *target = target.load_op(vk::AttachmentLoadOp::DONT_CARE).store_op(vk::AttachmentStoreOp::DONT_CARE);
                }
            }
            let info = vk::RenderPassCreateInfo::default()
                .attachments(&attachments)
                .subpasses(&subpasses)
                .dependencies(&after);
            // SAFETY: the device is live; `info` and its arrays outlive the call.
            let made = unsafe { self.device.create_render_pass(&info, None) }
                .map_err(failed("create render pass"))?;
            match kept.lean() {
                None => self.render_pass = made,
                Some(at) => self.lean_passes[at] = made,
            }
            attachments[3] = attachments[3]
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
            let load_info = vk::RenderPassCreateInfo::default()
                .attachments(&attachments)
                .subpasses(&subpasses)
                .dependencies(&after);
            // SAFETY: the device is live; `load_info` and its arrays outlive the call.
            self.load_depth_passes[kept as usize] =
                unsafe { self.device.create_render_pass(&load_info, None) }
                    .map_err(failed("create depth-preserving render pass"))?;
        }

        let views = [self.colour.view, self.shown.view, self.visibility.view, self.depth.view];
        let info = vk::FramebufferCreateInfo::default()
            .render_pass(self.render_pass)
            .attachments(&views)
            .width(self.extent.width)
            .height(self.extent.height)
            .layers(1);
        // SAFETY: the views match the render pass's attachments and extent.
        self.framebuffer = unsafe { self.device.create_framebuffer(&info, None) }
            .map_err(failed("create framebuffer"))?;

        let depth_only_attachments = [vk::AttachmentDescription::default()
            .format(DEPTH)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)];
        let depth_only_ref = vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let depth_only_subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .depth_stencil_attachment(&depth_only_ref)];
        let depth_only_info = vk::RenderPassCreateInfo::default()
            .attachments(&depth_only_attachments)
            .subpasses(&depth_only_subpasses);
        // SAFETY: the device is live; `depth_only_info` and its arrays outlive the call.
        self.depth_prepass_pass =
            unsafe { self.device.create_render_pass(&depth_only_info, None) }
                .map_err(failed("create depth pre-pass render pass"))?;
        let depth_views = [self.depth.view];
        let depth_fb_info = vk::FramebufferCreateInfo::default()
            .render_pass(self.depth_prepass_pass)
            .attachments(&depth_views)
            .width(self.extent.width)
            .height(self.extent.height)
            .layers(1);
        // SAFETY: `self.depth.view` matches `self.depth_prepass_pass`'s single attachment and extent.
        self.depth_prepass_framebuffer =
            unsafe { self.device.create_framebuffer(&depth_fb_info, None) }
                .map_err(failed("create depth pre-pass framebuffer"))?;
        if sampled {
            let attachments = [vk::AttachmentDescription::default()
                .format(SHOWN)
                .samples(vk::SampleCountFlags::TYPE_1)
                // Every pixel is drawn.
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
            let subpasses = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&colours[..1])];
            let info = vk::RenderPassCreateInfo::default()
                .attachments(&attachments)
                .subpasses(&subpasses)
                .dependencies(&after);
            // SAFETY: the device is live; `info` and its arrays outlive the call.
            self.show_pass = unsafe { self.device.create_render_pass(&info, None) }
                .map_err(failed("create show pass"))?;
            let views = [self.shown.view];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(self.show_pass)
                .attachments(&views)
                .width(self.extent.width)
                .height(self.extent.height)
                .layers(1);
            // SAFETY: the view matches the show pass's attachment and extent.
            self.show_framebuffer = unsafe { self.device.create_framebuffer(&info, None) }
                .map_err(failed("create show framebuffer"))?;
        }

        let pixels = u64::from(self.extent.width) * u64::from(self.extent.height);
        let mut buffer = Buffer::default();
        let made = self.host_buffer(pixels * 16, vk::BufferUsageFlags::TRANSFER_DST, &mut buffer);
        self.colour_out = buffer;
        made?;
        let mut buffer = Buffer::default();
        let made = self.host_buffer(pixels * 8, vk::BufferUsageFlags::TRANSFER_DST, &mut buffer);
        self.visibility_out = buffer;
        made?;
        let mut buffer = Buffer::default();
        let made = self.host_buffer(pixels * 4, vk::BufferUsageFlags::TRANSFER_DST, &mut buffer);
        self.shown_out = buffer;
        made?;

        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(family);
        // SAFETY: the device is live and `family` is the queue's family.
        self.pool = unsafe { self.device.create_command_pool(&info, None) }
            .map_err(failed("create command pool"))?;
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is live; one buffer is asked for.
        let commands = unsafe { self.device.allocate_command_buffers(&info) }
            .map_err(failed("allocate commands"))?;
        self.commands = commands.first().copied().ok_or(Error::Device("no command buffer".into()))?;
        // SAFETY: the device is live.
        self.fence = unsafe { self.device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(failed("create fence"))?;
        if self.timestamp_info.is_some() {
            let info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(GPU_TS_SLOTS);
            // SAFETY: `self.device` is live, `info` is complete, and `self.query_pool`
            // is stored immediately so `Drop` destroys it if later setup fails.
            match unsafe { self.device.create_query_pool(&info, None) } {
                Ok(pool) => self.query_pool = pool,
                Err(_) => {
                    self.query_pool = vk::QueryPool::null();
                    self.timestamp_info = None;
                }
            }
        }
        self.build_shared()
    }

    /// What every pass shares: the shadow render pass, and the descriptor
    /// set with the frame constants and the sampler for a shadow target.
    fn build_shared(&mut self) -> Result<()> {
        let attachments = [vk::AttachmentDescription::default()
            .format(DEPTH)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::DEPTH_STENCIL_READ_ONLY_OPTIMAL)];
        let depth = vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .depth_stencil_attachment(&depth)];
        let info =
            vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses);
        // SAFETY: the device is live; `info` and its arrays outlive the call.
        self.shadow_pass = unsafe { self.device.create_render_pass(&info, None) }
            .map_err(failed("create shadow render pass"))?;

        let spot_map = |binding: u32| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        };
        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            // The scene's lights and the cells they are sorted into.
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(3)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            // The maps of the spots that cast shadows.
            spot_map(4),
            spot_map(5),
            spot_map(6),
            spot_map(7),
            // The sun's further maps.
            spot_map(8),
            spot_map(9),
        ];
        let sizes = [
            vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 2 },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 4 + MAX_SPOT_SHADOWS as u32,
            },
        ];
        // SAFETY: the device is live, each create-info and the arrays it
        // borrows outlive its call, and each handle is stored in `self` as
        // soon as it exists.
        unsafe {
            self.set_layout = self
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(failed("create set layout"))?;
            self.descriptors = self
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes),
                    None,
                )
                .map_err(failed("create descriptor pool"))?;
            let layouts = [self.set_layout];
            let sets = self
                .device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(self.descriptors)
                        .set_layouts(&layouts),
                )
                .map_err(failed("allocate descriptor set"))?;
            self.set = sets.first().copied().ok_or(Error::Device("no descriptor set".into()))?;
            // Texels are compared in the shader, so they are read unfiltered.
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            self.sampler =
                self.device.create_sampler(&info, None).map_err(failed("create sampler"))?;
        }
        let mut buffer = Buffer::default();
        let made = self.host_buffer(
            MAX_FRAME_CONSTANTS as u64,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            &mut buffer,
        );
        self.frame_constants = buffer;
        made?;
        let mut buffer = Buffer::default();
        let made = self.host_buffer(MAX_LIGHT_TABLE as u64, vk::BufferUsageFlags::UNIFORM_BUFFER, &mut buffer);
        self.light_table = buffer;
        made?;
        let buffers = [vk::DescriptorBufferInfo {
            buffer: self.frame_constants.buffer,
            offset: 0,
            range: MAX_FRAME_CONSTANTS as u64,
        }];
        let tables =
            [vk::DescriptorBufferInfo { buffer: self.light_table.buffer, offset: 0, range: MAX_LIGHT_TABLE as u64 }];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(&buffers),
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(&tables),
        ];
        // SAFETY: the set and the buffers are live and the writes match
        // the layout's bindings 0 and 2.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let bindings: [_; GROUP] = std::array::from_fn(|binding| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        });
        // Two more sets than textures and groups: the white texture and
        // the show pass's set. Each names five images.
        let sets = MAX_TEXTURES + MAX_GROUPS + 2;
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: sets * GROUP as u32,
        }];
        // SAFETY: the device is live, each create-info and the arrays it
        // borrows outlive its call, and each handle is stored in `self` as
        // soon as it exists.
        unsafe {
            self.texture_layout = self
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(failed("create texture set layout"))?;
            self.texture_sets = self
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                        .max_sets(sets)
                        .pool_sizes(&sizes),
                    None,
                )
                .map_err(failed("create texture pool"))?;
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                // Between two levels a reading is blended by the level's
                // part, and every level an image has may be read. A
                // shader names the level it reads.
                .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                .max_lod(vk::LOD_CLAMP_NONE)
                .address_mode_u(vk::SamplerAddressMode::REPEAT)
                .address_mode_v(vk::SamplerAddressMode::REPEAT)
                .address_mode_w(vk::SamplerAddressMode::REPEAT);
            self.texture_sampler =
                self.device.create_sampler(&info, None).map_err(failed("create sampler"))?;
        }
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX)];
        let sizes =
            [vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: MAX_POSES }];
        // SAFETY: the device is live, each create-info and the arrays it
        // borrows outlive its call, and each handle is stored in `self` as
        // soon as it exists.
        unsafe {
            self.joints_layout = self
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(failed("create joints set layout"))?;
            self.joints_sets = self
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                        .max_sets(MAX_POSES)
                        .pool_sizes(&sizes),
                    None,
                )
                .map_err(failed("create joints pool"))?;
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: MAX_OWNS }];
            self.own_layout = self
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(failed("create own set layout"))?;
            self.own_sets = self
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                        .max_sets(MAX_OWNS)
                        .pool_sizes(&sizes),
                    None,
                )
                .map_err(failed("create own pool"))?;
        }
        self.white = self.texture(1, 1, &[255; 4], false)?;
        if self.show_pass != vk::RenderPass::null() {
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            let layouts = [self.texture_layout];
            // SAFETY: the device, the pool, the layout and the colour
            // target's view are live; each handle is stored in `self` as
            // soon as it exists, and nothing uses the set yet.
            unsafe {
                self.show_sampler =
                    self.device.create_sampler(&info, None).map_err(failed("create show sampler"))?;
                self.show_set = self
                    .device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(self.texture_sets)
                            .set_layouts(&layouts),
                    )
                    .map_err(failed("allocate show set"))?
                    .first()
                    .copied()
                    .ok_or(Error::Device("no show set".into()))?;
                let images = [vk::DescriptorImageInfo {
                    sampler: self.show_sampler,
                    image_view: self.colour.view,
                    image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                }];
                // The show stage reads the first place alone; the other
                // four name the white texture, so that no place of a set
                // a draw binds is ever unwritten.
                let white = self.textures.get(&self.white).ok_or(Error::Device("no white texture".into()))?;
                let rest = [vk::DescriptorImageInfo {
                    sampler: self.texture_sampler,
                    image_view: white.image.view,
                    image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                }];
                // A frame only shown stores nothing but the colour before
                // its show pass: what else that pass read would be stale
                // on one device and garbage on another.
                let views = [self.colour.view, self.shown.view, self.visibility.view];
                let lost = |view| views.iter().zip(Kept::Colour.targets()).any(|(&of, kept)| of == view && !kept);
                if images.iter().chain(&rest).any(|image| lost(image.image_view)) {
                    return Err(Error::Invalid("a show pass over a target that is not kept"));
                }
                let writes: [_; GROUP] = std::array::from_fn(|binding| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.show_set)
                        .dst_binding(binding as u32)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(if binding == 0 { &images } else { &rest })
                });
                self.device.update_descriptor_sets(&writes, &[]);
            }
        }
        Ok(())
    }

    /// Lower the bytes of texels this device will hold (never raise
    /// them): what a host with less to give, or a check, asks for.
    pub fn limit_texture_bytes(&mut self, bytes: u64) {
        self.texture_budget = self.texture_budget.min(bytes);
    }

    /// Create a texture and its set, and fill it, waiting for the copy.
    fn texture(&mut self, width: u32, height: u32, rgba: &[u8], plain: bool) -> Result<u32> {
        self.texture_of(&[(width, height, rgba)], plain)
    }

    /// Create a texture of these levels, which the caller checked: at
    /// least one, each of its width times its height times four bytes,
    /// each half the one before.
    fn texture_of(&mut self, levels: &[(u32, u32, &[u8])], plain: bool) -> Result<u32> {
        let Some(&(width, height, _)) = levels.first() else { return Err(Error::Invalid("texture levels")) };
        let count = u32::try_from(levels.len()).map_err(|_| Error::Invalid("texture levels"))?;
        let id = self.id()?;
        let size = levels.iter().map(|(_, _, texels)| texels.len() as u64).sum::<u64>();
        let held = self.textures.values().map(|texture| texture.bytes).sum::<u64>();
        if held.saturating_add(size) > self.texture_budget {
            return Err(Error::Invalid("too many bytes of textures"));
        }
        let mut image = Image::default();
        let mut staging = Buffer::default();
        let mut set = vk::DescriptorSet::null();
        let extent = vk::Extent2D { width, height };
        let filled = (|| {
            self.image_of(
                extent,
                count,
                if plain { TEXTURE_PLAIN } else { TEXTURE },
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                vk::ImageAspectFlags::COLOR,
                &mut image,
            )?;
            self.host_buffer(size, vk::BufferUsageFlags::TRANSFER_SRC, &mut staging)?;
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: count,
                base_array_layer: 0,
                layer_count: 1,
            };
            let to_fill = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image.image)
                .subresource_range(range)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
            let to_read = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image.image)
                .subresource_range(range)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ);
            // Each level's texels one after another in the staging
            // buffer, in the order of the levels.
            let mut copies = Vec::with_capacity(levels.len());
            let mut offset = 0u64;
            for (level, (width, height, texels)) in (0u32..).zip(levels) {
                copies.push(
                    vk::BufferImageCopy::default()
                        .buffer_offset(offset)
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: level,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_extent(vk::Extent3D { width: *width, height: *height, depth: 1 }),
                );
                offset += texels.len() as u64;
            }
            let (device, commands) = (&self.device, self.commands);
            // SAFETY: the staging memory is host-visible, `size` long and
            // mapped nowhere else, and the levels' lengths add up to
            // `size`, which bounds the copies into it; the caller checked
            // that each level is exactly its extent's size and that the
            // extents are the image's levels', which bounds the device's
            // copies. The image and buffer are live until the fence
            // signals, and the command buffer is idle because every earlier
            // submission was waited for.
            unsafe {
                let mapped = device
                    .map_memory(staging.memory, 0, size, vk::MemoryMapFlags::empty())
                    .map_err(failed("map texture staging"))?;
                let mut at = 0usize;
                for (_, _, texels) in levels {
                    std::ptr::copy_nonoverlapping(texels.as_ptr(), mapped.cast::<u8>().add(at), texels.len());
                    at += texels.len();
                }
                device.unmap_memory(staging.memory);
                device
                    .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                    .map_err(failed("reset commands"))?;
                device
                    .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                    .map_err(failed("begin commands"))?;
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_fill],
                );
                device.cmd_copy_buffer_to_image(
                    commands,
                    staging.buffer,
                    image.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &copies,
                );
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_read],
                );
                device.end_command_buffer(commands).map_err(failed("end commands"))?;
                let buffers = [commands];
                let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
                device.reset_fences(&[self.fence]).map_err(failed("reset fence"))?;
                device.queue_submit(self.queue, &submit, self.fence).map_err(failed("submit"))?;
                device
                    .wait_for_fences(&[self.fence], true, PASS_TIMEOUT_NS)
                    .map_err(failed("wait for the texture"))?;
                let layouts = [self.texture_layout];
                let sets = device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(self.texture_sets)
                            .set_layouts(&layouts),
                    )
                    .map_err(failed("allocate texture set"))?;
                set = sets.first().copied().ok_or(Error::Device("no texture set".into()))?;
            }
            // Itself first; the white texture, or itself while it is
            // becoming the white texture, in the other four places.
            let white = self.textures.get(&self.white).map_or(image.view, |white| white.image.view);
            self.name_group(set, [image.view, white, white, white, white]);
            Ok(())
        })();
        self.release(staging);
        match filled {
            Ok(()) => {
                self.textures.insert(id, Texture { image, set, plain, bytes: size });
                Ok(id)
            }
            Err(e) => {
                self.release_texture(Texture { image, set, plain, bytes: size });
                Err(e)
            }
        }
    }

    /// A pipeline as described, on that layout, which `create_pipeline`
    /// made for the same description after checking it.
    fn graphics_pipeline(&self, made_of: &MadeOf, layout: vk::PipelineLayout, kept: Kept) -> Result<vk::Pipeline> {
        let desc = &made_of.rest;
        let shadow = !desc.depth_only && (made_of.fragment.is_none() || desc.cut);
        let device = &self.device;
        // SAFETY: the device is live, each create-info and the arrays it
        // borrows outlive its call, and the shader modules live as long as
        // what is `made_of` them.
        unsafe {
                    let stages = [
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::VERTEX)
                            .module(made_of.vertex)
                            .name(c"main"),
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::FRAGMENT)
                            // Without a fragment stage never used: only the first
                            // stage is handed to the pipeline.
                            .module(made_of.fragment.unwrap_or(made_of.vertex))
                            .name(c"main"),
                    ];
                    let stages = if made_of.fragment.is_none() { &stages[..1] } else { &stages[..] };
                    let bindings = [
                        vk::VertexInputBindingDescription::default()
                            .binding(0)
                            .stride(desc.vertex_stride)
                            .input_rate(vk::VertexInputRate::VERTEX),
                        vk::VertexInputBindingDescription::default()
                            .binding(1)
                            .stride(ROW_BYTES)
                            .input_rate(vk::VertexInputRate::INSTANCE),
                    ];
                    let bindings = if desc.rows { &bindings[..] } else { &bindings[..1] };
                    let row = |location: u32, format, offset| {
                        vk::VertexInputAttributeDescription::default()
                            .location(location)
                            .binding(1)
                            .format(format)
                            .offset(offset)
                    };
                    let mut attributes = vec![
                        vk::VertexInputAttributeDescription::default()
                            .location(0)
                            .binding(0)
                            .format(vk::Format::R32G32B32_SFLOAT)
                            .offset(0),
                        vk::VertexInputAttributeDescription::default()
                            .location(1)
                            .binding(0)
                            .format(vk::Format::R32G32_SFLOAT)
                            .offset(desc.uv_offset.unwrap_or(0)),
                    ];
                    if desc.uv_offset.is_none() {
                        attributes.truncate(1);
                    }
                    if let Some(at) = desc.normal_offset {
                        attributes.push(
                            vk::VertexInputAttributeDescription::default()
                                .location(8)
                                .binding(0)
                                .format(vk::Format::R32G32B32_SFLOAT)
                                .offset(at),
                        );
                    }
                    if desc.rows {
                        attributes.extend([
                            row(2, vk::Format::R32G32B32A32_SFLOAT, 0),
                            row(3, vk::Format::R32G32B32A32_SFLOAT, 16),
                            row(4, vk::Format::R32G32B32A32_SFLOAT, 32),
                            row(5, vk::Format::R8G8B8A8_UNORM, 48),
                        ]);
                    }
                    if let Some(at) = desc.skin {
                        let skin = |location: u32, format, offset| {
                            vk::VertexInputAttributeDescription::default()
                                .location(location)
                                .binding(0)
                                .format(format)
                                .offset(offset)
                        };
                        attributes.extend([
                            skin(6, vk::Format::R8G8B8A8_UINT, at),
                            skin(7, vk::Format::R8G8B8A8_UNORM, at + 4),
                        ]);
                    }
                    let input = vk::PipelineVertexInputStateCreateInfo::default()
                        .vertex_binding_descriptions(bindings)
                        .vertex_attribute_descriptions(&attributes);
                    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
                    // Set when a pass is recorded: targets differ in size.
                    let viewport = vk::PipelineViewportStateCreateInfo::default()
                        .viewport_count(1)
                        .scissor_count(1);
                    let dynamic_states =
                        [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
                    let dynamic = vk::PipelineDynamicStateCreateInfo::default()
                        .dynamic_states(&dynamic_states);
                    let raster = vk::PipelineRasterizationStateCreateInfo::default()
                        .polygon_mode(vk::PolygonMode::FILL)
                        .cull_mode(vk::CullModeFlags::NONE)
                        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                        .line_width(1.0);
                    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
                    let depth = vk::PipelineDepthStencilStateCreateInfo::default()
                        .depth_test_enable(!desc.show)
                        .depth_write_enable(!desc.show && desc.blend.is_none() && !desc.depth_equal)
                        .depth_compare_op(if shadow {
                            vk::CompareOp::LESS
                        } else if desc.depth_equal {
                            vk::CompareOp::EQUAL
                        } else {
                            vk::CompareOp::GREATER
                        });
                    let unwritten = vk::PipelineColorBlendAttachmentState::default()
                        .color_write_mask(vk::ColorComponentFlags::empty());
                    let blended = |other| {
                        vk::PipelineColorBlendAttachmentState::default()
                            .color_write_mask(vk::ColorComponentFlags::RGBA)
                            .blend_enable(true)
                            .color_blend_op(vk::BlendOp::ADD)
                            .src_color_blend_factor(vk::BlendFactor::ONE)
                            .dst_color_blend_factor(other)
                            .alpha_blend_op(vk::BlendOp::ADD)
                            .src_alpha_blend_factor(vk::BlendFactor::ZERO)
                            .dst_alpha_blend_factor(vk::BlendFactor::ONE)
                    };
                    // A blending pipeline changes the colour alone.
                    let targets = match desc.blend {
                        None => kept.targets().map(|kept| if kept { unwritten.color_write_mask(vk::ColorComponentFlags::RGBA) } else { unwritten }),
                        Some(Blend::Add) => [blended(vk::BlendFactor::ONE), unwritten, unwritten],
                        Some(Blend::Over) => [blended(vk::BlendFactor::ONE_MINUS_SRC_ALPHA), unwritten, unwritten],
                    };
                    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(
                        if shadow || desc.depth_only {
                            &targets[..0]
                        } else if desc.show {
                            &targets[..1]
                        } else {
                            &targets[..]
                        },
                    );
                    let mut info = vk::GraphicsPipelineCreateInfo::default()
                        .stages(stages)
                        .vertex_input_state(&input)
                        .input_assembly_state(&assembly)
                        .viewport_state(&viewport)
                        .rasterization_state(&raster)
                        .multisample_state(&multisample)
                        .depth_stencil_state(&depth)
                        .dynamic_state(&dynamic)
                        .layout(layout)
                        .render_pass(if shadow {
                            self.shadow_pass
                        } else if desc.depth_only {
                            self.depth_prepass_pass
                        } else if desc.show {
                            self.show_pass
                        } else {
                            self.render_pass
                        })
                        .subpass(0);
                    if !shadow && !desc.depth_only {
                        info = info.color_blend_state(&blend);
                    }
                    device
                        .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                        .map_err(|(_, code)| failed("create pipeline")(code))
                        .and_then(|made| {
                            made.first().copied().ok_or(Error::Device("no pipeline".into()))
                        })
        }
    }

    /// What a scene pass keeps: all of it for a check, else what the
    /// frame is shown from.
    fn kept(&self, showing: bool) -> Kept {
        match (self.readback, showing) {
            // A device that masks all targets alike or none keeps them.
            _ if !self.masks_apart => Kept::All,
            (Readback::Check, _) => Kept::All,
            (Readback::Shown | Readback::None, true) => Kept::Colour,
            (Readback::Shown | Readback::None, false) => Kept::Shown,
        }
    }

    /// Makes what a pass that keeps `kept` draws with, for each of
    /// `pipelines` that no such pass drew with before.
    fn make(&mut self, pipelines: impl Iterator<Item = PipelineId>, kept: Kept) -> Result<()> {
        for id in pipelines {
            let Some(pipeline) = self.pipelines.get(&id.0) else { continue };
            if pipeline.keeping(kept).is_some() {
                continue;
            }
            let kept = pipeline.drawn_as(kept);
            let made = self.graphics_pipeline(&pipeline.made_of, pipeline.layout, kept).map_err(|e| match e {
                Error::Device(why) => Error::Device(format!("{why}, for {}", pipeline.made_of.draws())),
                other => other,
            })?;
            self.made += 1;
            if let Some(pipeline) = self.pipelines.get_mut(&id.0) {
                pipeline.made[kept as usize] = Some(made);
            }
        }
        Ok(())
    }

    /// Write the five images a texture set names.
    fn name_group(&self, set: vk::DescriptorSet, views: [vk::ImageView; GROUP]) {
        let images = views.map(|image_view| {
            [vk::DescriptorImageInfo {
                sampler: self.texture_sampler,
                image_view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }]
        });
        let writes: [_; GROUP] = std::array::from_fn(|binding| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&images[binding])
        });
        // SAFETY: the set is live and of the texture layout, whose five
        // bindings these writes match; each view is a live texture's, in
        // the layout named, and nothing submitted still reads the set.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    fn release_texture(&self, texture: Texture) {
        // SAFETY: the handles are null or were created from this device, and
        // nothing submitted still uses them: every pass is waited for. The
        // pool allows single sets to be freed.
        unsafe {
            if texture.set != vk::DescriptorSet::null() {
                let _ = self.device.free_descriptor_sets(self.texture_sets, &[texture.set]);
            }
            self.device.destroy_image_view(texture.image.view, None);
            self.device.destroy_image(texture.image.image, None);
            self.device.free_memory(texture.image.memory, None);
        }
    }

    fn id(&mut self) -> Result<u32> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(Error::Invalid("ids exhausted"))?;
        Ok(id)
    }

    /// Record and submit the pass, and wait for it.
    fn submit(&mut self, pass: &Pass<'_>, pipeline: &Pipeline) -> Result<()> {
        let kept = if pipeline.shadow { Kept::All } else { self.kept(pass.show.is_some()) };
        let target = self.targets.get(&pass.shadow.0).ok_or(Error::Invalid("shadow target"))?;
        let extent = if pipeline.shadow {
            vk::Extent2D { width: target.side, height: target.side }
        } else {
            self.extent
        };
        let area = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent };
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let scene_clears = [
            vk::ClearValue { color: vk::ClearColorValue { float32: pass.clear } },
            // The environment as the shader would have encoded it.
            vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [
                        shown_channel(pass.clear[0]),
                        shown_channel(pass.clear[1]),
                        shown_channel(pass.clear[2]),
                        1.0,
                    ],
                },
            },
            vk::ClearValue { color: vk::ClearColorValue { uint32: [0; 4] } },
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
        ];
        let shadow_clears =
            [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }];
        let begin = if pipeline.shadow {
            if !pass.frame_constants.is_empty() {
                return Err(Error::Invalid("frame constants in a shadow pass"));
            }
            vk::RenderPassBeginInfo::default()
                .render_pass(self.shadow_pass)
                .framebuffer(target.framebuffer)
                .render_area(area)
                .clear_values(&shadow_clears)
        } else {
            if !target.drawn {
                return Err(Error::Invalid("shadow target never drawn"));
            }
            if pass.frame_constants.len() > MAX_FRAME_CONSTANTS {
                return Err(Error::Invalid("frame constants size"));
            }
            let images = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: target.image.view,
                image_layout: vk::ImageLayout::DEPTH_STENCIL_READ_ONLY_OPTIMAL,
            }];
            // The cells of the pass's lights, or the white texture for a
            // pass whose stages read none.
            let table = pass.lights.map_or(&[][..], |lights| lights.table);
            if table.len() > MAX_LIGHT_TABLE {
                return Err(Error::Invalid("light table size"));
            }
            let cells = match pass.lights {
                Some(lights) => match self.textures.get(&lights.cells.0) {
                    Some(texture) if texture.plain => texture.image.view,
                    _ => return Err(Error::Invalid("a pass's cells texture")),
                },
                None => self.textures.get(&self.white).ok_or(Error::Device("no white texture".into()))?.image.view,
            };
            let cells = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: cells,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            // The spots' maps, each drawn into before it is read; a place
            // without one reads the pass's own map.
            let mut maps = [images; MAX_SPOT_SHADOWS];
            for (map, named) in maps.iter_mut().zip(pass.lights.map_or([None; MAX_SPOT_SHADOWS], |lights| lights.shadows)) {
                if let Some(named) = named {
                    let spot = self.targets.get(&named.0).ok_or(Error::Invalid("a spot's shadow target"))?;
                    if !spot.drawn {
                        return Err(Error::Invalid("a spot's shadow target never drawn"));
                    }
                    map[0].image_view = spot.image.view;
                }
            }
            let mut far = [images; 2];
            for (map, named) in far.iter_mut().zip(pass.far_shadows) {
                if let Some(named) = named {
                    let further = self.targets.get(&named.0).ok_or(Error::Invalid("a further shadow target"))?;
                    if !further.drawn {
                        return Err(Error::Invalid("a further shadow target never drawn"));
                    }
                    map[0].image_view = further.image.view;
                }
            }
            let set = self.set;
            fn sampled<'a>(set: vk::DescriptorSet, binding: u32, info: &'a [vk::DescriptorImageInfo; 1]) -> vk::WriteDescriptorSet<'a> {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(info)
            }
            let writes = [
                sampled(set, 1, &images),
                sampled(set, 3, &cells),
                sampled(set, 4, &maps[0]),
                sampled(set, 5, &maps[1]),
                sampled(set, 6, &maps[2]),
                sampled(set, 7, &maps[3]),
                sampled(set, 8, &far[0]),
                sampled(set, 9, &far[1]),
            ];
            // SAFETY: no pass is outstanding, so the set is not in use; the
            // view and sampler are live and the image was left in the
            // read-only layout by the shadow pass that drew it. The uniform
            // memory is host-visible, mapped nowhere else, and at least
            // `MAX_FRAME_CONSTANTS` long, which bounds the copy.
            unsafe {
                self.device.update_descriptor_sets(&writes, &[]);
                let mapped = self
                    .device
                    .map_memory(
                        self.frame_constants.memory,
                        0,
                        self.frame_constants.bytes,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(failed("map frame constants"))?;
                std::ptr::copy_nonoverlapping(
                    pass.frame_constants.as_ptr(),
                    mapped.cast::<u8>(),
                    pass.frame_constants.len(),
                );
                // What the pass did not give reads as zeros: a stage is
                // told of no lights by a block that ends before them.
                std::ptr::write_bytes(
                    mapped.cast::<u8>().add(pass.frame_constants.len()),
                    0,
                    MAX_FRAME_CONSTANTS - pass.frame_constants.len(),
                );
                self.device.unmap_memory(self.frame_constants.memory);
                // The same of the lights' table, `MAX_LIGHT_TABLE` long,
                // which the check above holds `table` within.
                if !table.is_empty() {
                    let mapped = self
                        .device
                        .map_memory(self.light_table.memory, 0, self.light_table.bytes, vk::MemoryMapFlags::empty())
                        .map_err(failed("map light table"))?;
                    std::ptr::copy_nonoverlapping(table.as_ptr(), mapped.cast::<u8>(), table.len());
                    // Zeros past its end here too: a table without spots
                    // that cast shadows ends before theirs, and the last
                    // frame's must not be read for it.
                    std::ptr::write_bytes(mapped.cast::<u8>().add(table.len()), 0, MAX_LIGHT_TABLE - table.len());
                    self.device.unmap_memory(self.light_table.memory);
                }
            }
            let scene_rp = if !pass.depth_prepass.is_empty() {
                self.load_depth_passes[kept as usize]
            } else {
                kept.lean().map_or(self.render_pass, |at| self.lean_passes[at])
            };
            vk::RenderPassBeginInfo::default()
                .render_pass(scene_rp)
                .framebuffer(self.framebuffer)
                .render_area(area)
                .clear_values(&scene_clears)
        };
        let has_prepass = !pipeline.shadow && !pass.depth_prepass.is_empty();
        let prepass_clears =
            [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } }];
        let prepass_begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.depth_prepass_pass)
            .framebuffer(self.depth_prepass_framebuffer)
            .render_area(area)
            .clear_values(&prepass_clears);
        let record_gpu_ts = self.gpu_parts.is_some() && self.query_pool != vk::QueryPool::null();
        let whole = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: self.extent.width,
                height: self.extent.height,
                depth: 1,
            });
        let (device, commands) = (&self.device, self.commands);
        let has_copies = !pipeline.shadow && self.readback != Readback::None;
        // A measurement submits a scene pass's copies by themselves, so
        // that the pass and the copies are each waited for and timed.
        let split = self.parts.is_some() && has_copies;
        let mut took: [Option<std::time::Duration>; 4] = [None; 4];
        let mut began = std::time::Instant::now();
        let (queue, fence) = (self.queue, self.fence);
        let mut has_show = false;
        let run = || -> Result<()> {
            // SAFETY: the command buffer is recorded and belongs to this
            // device, and the fence is not in use.
            unsafe {
                device.end_command_buffer(commands).map_err(failed("end commands"))?;
                let buffers = [commands];
                let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
                device.reset_fences(&[fence]).map_err(failed("reset fence"))?;
                device.queue_submit(queue, &submit, fence).map_err(failed("submit"))?;
                device.wait_for_fences(&[fence], true, PASS_TIMEOUT_NS).map_err(failed("wait for the pass"))
            }
        };
        // SAFETY: every handle recorded belongs to this device and stays
        // alive until the fence below signals: the caller checked each draw's
        // buffers, index count and constants against what was created, and
        // nothing is destroyed while a pass is outstanding. The command
        // buffer is idle because the previous pass was waited for. When
        // `record_gpu_ts` is true, `self.query_pool` is live with `GPU_TS_SLOTS`
        // slots, reset outside any active render pass, and all written slot
        // indices are `< GPU_TS_SLOTS`.
        unsafe {
            device
                .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                .map_err(failed("reset commands"))?;
            device
                .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                .map_err(failed("begin commands"))?;
            if record_gpu_ts {
                if pipeline.shadow {
                    device.cmd_reset_query_pool(commands, self.query_pool, TS_SHADOW_START, 2);
                } else {
                    device.cmd_reset_query_pool(commands, self.query_pool, TS_PREPASS_START, 6);
                }
            }
            if has_prepass {
                device.cmd_begin_render_pass(commands, &prepass_begin, vk::SubpassContents::INLINE);
                if record_gpu_ts {
                    device.cmd_write_timestamp(
                        commands,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        self.query_pool,
                        TS_PREPASS_START,
                    );
                }
                device.cmd_set_viewport(commands, 0, &[viewport]);
                device.cmd_set_scissor(commands, 0, &[area]);
                let mut prepass_bound = None;
                for draw in pass.depth_prepass {
                    let (Some((vertices, _)), Some((indices, _))) =
                        (self.buffers.get(&draw.vertices.0), self.buffers.get(&draw.indices.0))
                    else {
                        continue;
                    };
                    let Some(own_id) = draw.pipeline else { continue };
                    let Some(p) = self.pipelines.get(&own_id.0) else { continue };
                    if prepass_bound != Some(own_id) {
                        let Some(made) = p.keeping(Kept::All) else { continue };
                        prepass_bound = Some(own_id);
                        device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, made);
                    }
                    let mut instances = (0, 1);
                    if let Some(rows) = draw.rows {
                        let Some((buffer, _)) = self.buffers.get(&rows.buffer.0) else { continue };
                        device.cmd_bind_vertex_buffers(commands, 1, &[buffer.buffer], &[0]);
                        instances = (rows.first, rows.count);
                    }
                    if p.textured {
                        let named = draw.texture.map_or(self.white, |t| t.0);
                        let set = match (self.textures.get(&named), self.groups.get(&named)) {
                            (Some(texture), _) => texture.set,
                            (None, Some((set, _))) => *set,
                            (None, None) => continue,
                        };
                        device.cmd_bind_descriptor_sets(
                            commands,
                            vk::PipelineBindPoint::GRAPHICS,
                            p.layout,
                            1,
                            &[set],
                            &[],
                        );
                    }
                    if p.skin {
                        let Some((set, _)) = draw.joints.and_then(|j| self.joints.get(&j.0)) else { continue };
                        device.cmd_bind_descriptor_sets(
                            commands,
                            vk::PipelineBindPoint::GRAPHICS,
                            p.layout,
                            2,
                            &[*set],
                            &[],
                        );
                    }
                    if p.own {
                        let Some(set) = draw.own.and_then(|own| self.owns.get(&own.0)) else { continue };
                        device.cmd_bind_descriptor_sets(
                            commands,
                            vk::PipelineBindPoint::GRAPHICS,
                            p.layout,
                            3,
                            &[*set],
                            &[],
                        );
                    }
                    device.cmd_bind_vertex_buffers(commands, 0, &[vertices.buffer], &[0]);
                    device.cmd_bind_index_buffer(commands, indices.buffer, 0, vk::IndexType::UINT32);
                    device.cmd_push_constants(
                        commands,
                        p.layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        &draw.constants,
                    );
                    if self.one_instance_a_draw && instances.1 > 1 {
                        for instance in instances.0..instances.0.saturating_add(instances.1) {
                            device.cmd_draw_indexed(commands, draw.index_count, 1, 0, 0, instance);
                        }
                    } else {
                        device.cmd_draw_indexed(commands, draw.index_count, instances.1, 0, 0, instances.0);
                    }
                }
                device.cmd_end_render_pass(commands);
                if record_gpu_ts {
                    device.cmd_write_timestamp(
                        commands,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        self.query_pool,
                        TS_PREPASS_END,
                    );
                }
                let depth_barrier = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
                    .dst_access_mask(
                        vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                            | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                    )
                    .old_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.depth.image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    });
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                    vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[depth_barrier],
                );
                if self.split_prepass {
                    run()?;
                    device
                        .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                        .map_err(failed("reset commands"))?;
                    device
                        .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                        .map_err(failed("begin commands"))?;
                }
            }
            device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
            if record_gpu_ts {
                device.cmd_write_timestamp(
                    commands,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    self.query_pool,
                    if pipeline.shadow { TS_SHADOW_START } else { TS_SCENE_START },
                );
            }
            // Not made where every draw names one of its own.
            if let Some(made) = pipeline.keeping(kept) {
                device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, made);
            }
            device.cmd_set_viewport(commands, 0, &[viewport]);
            device.cmd_set_scissor(commands, 0, &[area]);
            if !pipeline.shadow {
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipeline.layout,
                    0,
                    &[self.set],
                    &[],
                );
            }
            let pass_pipeline = pipeline;
            let mut bound = None;
            for draw in pass.draws {
                let (Some((vertices, _)), Some((indices, _))) =
                    (self.buffers.get(&draw.vertices.0), self.buffers.get(&draw.indices.0))
                else {
                    continue;
                };
                let pipeline = match draw.pipeline {
                    None => pass_pipeline,
                    Some(own) => match self.pipelines.get(&own.0) {
                        Some(own) => own,
                        None => continue,
                    },
                };
                if bound != draw.pipeline {
                    let Some(made) = pipeline.keeping(kept) else { continue };
                    bound = draw.pipeline;
                    device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, made);
                    // A layout with other constants keeps no set bound.
                    if !pipeline.shadow {
                        device.cmd_bind_descriptor_sets(
                            commands,
                            vk::PipelineBindPoint::GRAPHICS,
                            pipeline.layout,
                            0,
                            &[self.set],
                            &[],
                        );
                    }
                }
                let mut instances = (0, 1);
                if let Some(rows) = draw.rows {
                    let Some((buffer, _)) = self.buffers.get(&rows.buffer.0) else { continue };
                    device.cmd_bind_vertex_buffers(commands, 1, &[buffer.buffer], &[0]);
                    instances = (rows.first, rows.count);
                }
                if pipeline.textured {
                    let named = draw.texture.map_or(self.white, |t| t.0);
                    let set = match (self.textures.get(&named), self.groups.get(&named)) {
                        (Some(texture), _) => texture.set,
                        (None, Some((set, _))) => *set,
                        (None, None) => continue,
                    };
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline.layout,
                        1,
                        &[set],
                        &[],
                    );
                }
                if pipeline.skin {
                    let Some((set, _)) = draw.joints.and_then(|j| self.joints.get(&j.0)) else { continue };
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline.layout,
                        2,
                        &[*set],
                        &[],
                    );
                }
                if pipeline.own {
                    let Some(set) = draw.own.and_then(|own| self.owns.get(&own.0)) else { continue };
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline.layout,
                        3,
                        &[*set],
                        &[],
                    );
                }
                device.cmd_bind_vertex_buffers(commands, 0, &[vertices.buffer], &[0]);
                device.cmd_bind_index_buffer(commands, indices.buffer, 0, vk::IndexType::UINT32);
                device.cmd_push_constants(
                    commands,
                    pipeline.layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &draw.constants,
                );
                if self.one_instance_a_draw && instances.1 > 1 {
                    for instance in instances.0..instances.0.saturating_add(instances.1) {
                        device.cmd_draw_indexed(commands, draw.index_count, 1, 0, 0, instance);
                    }
                } else {
                    device.cmd_draw_indexed(commands, draw.index_count, instances.1, 0, 0, instances.0);
                }
            }
            device.cmd_end_render_pass(commands);
            if record_gpu_ts {
                device.cmd_write_timestamp(
                    commands,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    self.query_pool,
                    if pipeline.shadow { TS_SHADOW_END } else { TS_SCENE_END },
                );
            }
            let shown_by = pass.show.and_then(|draw| {
                let pipeline = self.pipelines.get(&draw.pipeline?.0)?;
                let (vertices, _) = self.buffers.get(&draw.vertices.0)?;
                let (indices, _) = self.buffers.get(&draw.indices.0)?;
                Some((draw, pipeline, pipeline.keeping(kept)?, vertices.buffer, indices.buffer))
            });
            if let Some((draw, pipeline, made, vertices, indices)) = shown_by {
                has_show = true;
                let colour = vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                };
                // The finished colour is sampled, then left as the copies
                // expect it.
                let to_sampled = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.colour.image)
                    .subresource_range(colour);
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_sampled],
                );
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.show_pass)
                    .framebuffer(self.show_framebuffer)
                    .render_area(area);
                device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
                if record_gpu_ts {
                    device.cmd_write_timestamp(
                        commands,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        self.query_pool,
                        TS_SHOW_START,
                    );
                }
                device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, made);
                device.cmd_set_viewport(commands, 0, &[viewport]);
                device.cmd_set_scissor(commands, 0, &[area]);
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    pipeline.layout,
                    1,
                    &[self.show_set],
                    &[],
                );
                device.cmd_bind_vertex_buffers(commands, 0, &[vertices], &[0]);
                device.cmd_bind_index_buffer(commands, indices, 0, vk::IndexType::UINT32);
                if !draw.constants.is_empty() {
                    device.cmd_push_constants(
                        commands,
                        pipeline.layout,
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        &draw.constants,
                    );
                }
                device.cmd_draw_indexed(commands, draw.index_count, 1, 0, 0, 0);
                device.cmd_end_render_pass(commands);
                if record_gpu_ts {
                    device.cmd_write_timestamp(
                        commands,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        self.query_pool,
                        TS_SHOW_END,
                    );
                }
                let to_copied = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.colour.image)
                    .subresource_range(colour);
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_copied],
                );
            }
            if split {
                run()?;
                took[1] = Some(began.elapsed());
                began = std::time::Instant::now();
                device
                    .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                    .map_err(failed("reset commands"))?;
                device
                    .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                    .map_err(failed("begin commands"))?;
            }
            if has_copies {
                // A frame for a check is read as drawn, with its
                // visibility; one only shown, as its 8-bit target alone.
                let kept: &[(vk::Image, vk::Buffer)] = match self.readback {
                    Readback::Check => &[
                        (self.colour.image, self.colour_out.buffer),
                        (self.visibility.image, self.visibility_out.buffer),
                    ],
                    Readback::Shown => &[(self.shown.image, self.shown_out.buffer)],
                    Readback::None => &[],
                };
                for &(image, out) in kept {
                    device.cmd_copy_image_to_buffer(
                        commands,
                        image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        out,
                        &[whole],
                    );
                }
                // The copies are there for the host's read after the fence.
                let to_host = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ);
                device.cmd_pipeline_barrier(
                    commands,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[to_host],
                    &[],
                    &[],
                );
            }
            run()?;
            took[if split { 2 } else { usize::from(!pipeline.shadow) }] = Some(began.elapsed());
        }
        if record_gpu_ts {
            if let Some(info) = self.timestamp_info {
                let mut push_pair = |slot_idx: usize, first: u32| -> Result<()> {
                    let [start, end] = self.read_timestamp_pair(first)?;
                    if let Some(us) = timestamp_delta_us(start, end, info.valid_bits, info.period_ns) {
                        if let Some(kept) = self.gpu_parts.as_mut().map(|g| &mut g[slot_idx]) {
                            if kept.len() < PARTS_KEPT {
                                kept.push(us);
                            }
                        }
                    }
                    Ok(())
                };
                if pipeline.shadow {
                    push_pair(0, TS_SHADOW_START)?;
                } else {
                    if has_prepass {
                        push_pair(1, TS_PREPASS_START)?;
                    }
                    push_pair(2, TS_SCENE_START)?;
                    if has_show {
                        push_pair(3, TS_SHOW_START)?;
                    }
                }
            }
        }
        if let (Some(_), Some(scene)) = (self.parts.as_ref(), took[1]) {
            self.last_scene = Some(u64::try_from(scene.as_micros()).unwrap_or(u64::MAX));
        }
        if let Some(parts) = self.parts.as_mut() {
            for (kept, took) in parts.iter_mut().zip(took) {
                if let (Some(took), true) = (took, kept.len() < PARTS_KEPT) {
                    kept.push(u64::try_from(took.as_micros()).unwrap_or(u64::MAX));
                }
            }
        }
        Ok(())
    }

    /// Read two consecutive 64-bit hardware timestamps (`first` and `first + 1`)
    /// written by a completed submission.
    fn read_timestamp_pair(&self, first: u32) -> Result<[u64; 2]> {
        debug_assert!(self.query_pool != vk::QueryPool::null());
        debug_assert!(first + 2 <= GPU_TS_SLOTS);
        let mut raw = [0u64; 2];
        // SAFETY: `self.query_pool` belongs to `self.device` with `GPU_TS_SLOTS`
        // slots, `first + 2 <= GPU_TS_SLOTS`, both slots were written by the
        // completed submission waited on via `self.fence`, and `raw` has stride
        // 8 bytes matching `TYPE_64 | WAIT`.
        unsafe {
            self.device
                .get_query_pool_results(
                    self.query_pool,
                    first,
                    &mut raw,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                )
                .map_err(failed("read timestamp queries"))?;
        }
        Ok(raw)
    }

    /// Submit a minimal 0-draw render pass to sample the hardware GPU clock
    /// (`BOTTOM_OF_PIPE`) bracketed by host `Instant`, without touching
    /// `self.parts`, `self.gpu_parts`, `self.rendered`, or `self.read_as`.
    fn sample_gpu_clock(&self) -> Result<(u64, std::time::Instant, std::time::Instant)> {
        let area = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: self.extent };
        let clears = [
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.0; 4] } },
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.0; 4] } },
            vk::ClearValue { color: vk::ClearColorValue { uint32: [0; 4] } },
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
        ];
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.framebuffer)
            .render_area(area)
            .clear_values(&clears);
        let (device, commands, queue, fence) = (&self.device, self.commands, self.queue, self.fence);
        let before;
        let after;
        // SAFETY: all handles belong to `self.device`, the command buffer and
        // fence are idle because every prior submission was waited for,
        // `self.query_pool` is live with `GPU_TS_SLOTS` slots and reset outside
        // the active render pass, and `self.render_pass`/`self.framebuffer`/
        // `clears` match `self.extent`.
        unsafe {
            device
                .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                .map_err(failed("reset calibration commands"))?;
            device
                .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                .map_err(failed("begin calibration commands"))?;
            device.cmd_reset_query_pool(commands, self.query_pool, TS_SHADOW_START, 2);
            device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
            device.cmd_write_timestamp(
                commands,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                self.query_pool,
                TS_SHADOW_START,
            );
            device.cmd_end_render_pass(commands);
            device.cmd_write_timestamp(
                commands,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                self.query_pool,
                TS_SHADOW_END,
            );
            device.end_command_buffer(commands).map_err(failed("end calibration commands"))?;
            let buffers = [commands];
            let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
            before = std::time::Instant::now();
            device.reset_fences(&[fence]).map_err(failed("reset calibration fence"))?;
            device.queue_submit(queue, &submit, fence).map_err(failed("submit calibration"))?;
            device
                .wait_for_fences(&[fence], true, PASS_TIMEOUT_NS)
                .map_err(failed("wait for calibration"))?;
            after = std::time::Instant::now();
        }
        let [_start, end] = self.read_timestamp_pair(TS_SHADOW_START)?;
        Ok((end, before, after))
    }

    /// Copy a readback buffer out as it is: bytes in the image's order.
    fn read_bytes(&self, from: Buffer, out: &mut Vec<u8>) -> Result<()> {
        if !self.rendered {
            return Err(Error::Invalid("nothing rendered"));
        }
        let bytes = usize::try_from(from.bytes).map_err(|_| Error::Invalid("readback size"))?;
        out.clear();
        out.resize(bytes, 0);
        // SAFETY: the memory is host-visible, `from.bytes` long and not
        // mapped elsewhere; the pass that wrote it has completed. The copy
        // stays inside both the mapping and `out`.
        unsafe {
            let mapped = self
                .device
                .map_memory(from.memory, 0, from.bytes, vk::MemoryMapFlags::empty())
                .map_err(failed("map readback"))?;
            std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), out.as_mut_ptr(), bytes);
            self.device.unmap_memory(from.memory);
        }
        Ok(())
    }

    /// Copy a readback buffer out as little-endian 32-bit words.
    fn read(&self, from: Buffer) -> Result<Vec<u32>> {
        if !self.rendered {
            return Err(Error::Invalid("nothing rendered"));
        }
        let bytes = usize::try_from(from.bytes).map_err(|_| Error::Invalid("readback size"))?;
        let mut words = vec![0u32; bytes / 4];
        // SAFETY: the memory is host-visible, `from.bytes` long and not
        // mapped elsewhere; the pass that wrote it has completed. The copy
        // stays inside both the mapping and `words`.
        unsafe {
            let mapped = self
                .device
                .map_memory(from.memory, 0, from.bytes, vk::MemoryMapFlags::empty())
                .map_err(failed("map readback"))?;
            std::ptr::copy_nonoverlapping(
                mapped.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                words.len() * 4,
            );
            self.device.unmap_memory(from.memory);
        }
        Ok(words.into_iter().map(u32::from_le).collect())
    }
}

impl Device for Vulkan {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn extent(&self) -> (u32, u32) {
        (self.extent.width, self.extent.height)
    }

    fn create_buffer(&mut self, usage: BufferUse, bytes: &[u8]) -> Result<BufferId> {
        if bytes.is_empty() {
            return Err(Error::Invalid("empty buffer"));
        }
        let size = u64::try_from(bytes.len()).map_err(|_| Error::Invalid("buffer size"))?;
        let flags = match usage {
            BufferUse::Vertex => vk::BufferUsageFlags::VERTEX_BUFFER,
            BufferUse::Index => vk::BufferUsageFlags::INDEX_BUFFER,
            BufferUse::Rows => vk::BufferUsageFlags::VERTEX_BUFFER,
            BufferUse::Joints | BufferUse::Own => vk::BufferUsageFlags::UNIFORM_BUFFER,
        };
        let owns = usage == BufferUse::Own;
        if owns && size != u64::from(OWN_BYTES) {
            return Err(Error::Invalid("own buffer size"));
        }
        if owns && self.owns.len() >= MAX_OWNS as usize {
            return Err(Error::Invalid("too many own buffers"));
        }
        if usage == BufferUse::Rows && bytes.len() % ROW_BYTES as usize != 0 {
            return Err(Error::Invalid("rows buffer size"));
        }
        let skins = usage == BufferUse::Joints;
        if skins && (bytes.len() % JOINT_BYTES as usize != 0 || size > JOINTS_BLOCK) {
            return Err(Error::Invalid("joints buffer size"));
        }
        if skins && self.joints.len() >= MAX_POSES as usize {
            return Err(Error::Invalid("too many joints buffers"));
        }
        let id = self.id()?;
        // The block a skinning stage declares is read whole, so a joints
        // buffer is as long as the block whatever it holds.
        let allocated = if skins { JOINTS_BLOCK } else { size };
        let mut buffer = Buffer::default();
        let mut set = vk::DescriptorSet::null();
        let filled = self.host_buffer(allocated, flags, &mut buffer).and_then(|()| {
            // SAFETY: the memory was just allocated host-visible with at
            // least `allocated` bytes and is mapped nowhere else; the copy
            // is `bytes.len()` long on both sides, and what is zeroed first
            // is the mapped range. The set is allocated from this device's
            // pool with its layout, and written to match that layout while
            // the buffer is live.
            unsafe {
                let mapped = self
                    .device
                    .map_memory(buffer.memory, 0, allocated, vk::MemoryMapFlags::empty())
                    .map_err(failed("map buffer"))?;
                if skins {
                    std::ptr::write_bytes(mapped.cast::<u8>(), 0, JOINTS_BLOCK as usize);
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
                self.device.unmap_memory(buffer.memory);
                if skins || owns {
                    let (layout, pool, range) = if skins {
                        (self.joints_layout, self.joints_sets, JOINTS_BLOCK)
                    } else {
                        (self.own_layout, self.own_sets, u64::from(OWN_BYTES))
                    };
                    let layouts = [layout];
                    let sets = self
                        .device
                        .allocate_descriptor_sets(
                            &vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts),
                        )
                        .map_err(failed("allocate a block's set"))?;
                    set = sets.first().copied().ok_or(Error::Device("no set for a block".into()))?;
                    let buffers = [vk::DescriptorBufferInfo { buffer: buffer.buffer, offset: 0, range }];
                    let writes = [vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(&buffers)];
                    self.device.update_descriptor_sets(&writes, &[]);
                }
            }
            Ok(())
        });
        if let Err(e) = filled {
            self.release(buffer);
            return Err(e);
        }
        if skins {
            self.joints.insert(id, (set, size));
        }
        if owns {
            self.owns.insert(id, set);
        }
        self.buffers.insert(id, (buffer, usage));
        Ok(BufferId(id))
    }

    fn write_buffer(&mut self, buffer: BufferId, offset: u64, bytes: &[u8]) -> Result<()> {
        let id = buffer.0;
        let Some((buffer, BufferUse::Rows | BufferUse::Joints | BufferUse::Own)) = self.buffers.get(&buffer.0) else {
            return Err(Error::Invalid("not a buffer that is rewritten"));
        };
        let size = u64::try_from(bytes.len()).map_err(|_| Error::Invalid("write size"))?;
        // A joints buffer is as long on the device as the block that reads
        // it; what may be written is the joints it was made with.
        let within = self.joints.get(&id).map_or(buffer.bytes, |(_, joints)| *joints);
        if size == 0 || offset.checked_add(size).map_or(true, |end| end > within) {
            return Err(Error::Invalid("write range"));
        }
        // SAFETY: the memory is host-visible, mapped nowhere else, and the
        // range was checked to lie inside it; every pass is waited for
        // before `render` returns, so nothing on the device reads it now.
        unsafe {
            let mapped = self
                .device
                .map_memory(buffer.memory, offset, size, vk::MemoryMapFlags::empty())
                .map_err(failed("map buffer"))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
            self.device.unmap_memory(buffer.memory);
        }
        Ok(())
    }

    fn destroy_buffer(&mut self, buffer: BufferId) {
        if let Some((set, _)) = self.joints.remove(&buffer.0) {
            // SAFETY: the set came from this pool, which frees single sets,
            // and no pass is outstanding to read it.
            let _ = unsafe { self.device.free_descriptor_sets(self.joints_sets, &[set]) };
        }
        if let Some(set) = self.owns.remove(&buffer.0) {
            // SAFETY: as for a joints set, from the pool of own sets.
            let _ = unsafe { self.device.free_descriptor_sets(self.own_sets, &[set]) };
        }
        if let Some((buffer, _)) = self.buffers.remove(&buffer.0) {
            self.release(buffer);
        }
    }

    fn pipelines_made(&self) -> u64 {
        self.made
    }

    fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId> {
        let constants = usize::try_from(desc.draw_constants).unwrap_or(usize::MAX);
        if (constants == 0 && !desc.show) || constants > MAX_DRAW_CONSTANTS || constants % 4 != 0 {
            return Err(Error::Invalid("draw constants size"));
        }
        if desc.vertex_stride < 12 || desc.vertex_stride > 2048 {
            return Err(Error::Invalid("vertex stride"));
        }
        let id = self.id()?;
        let stages_used = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        let ranges = [vk::PushConstantRange::default()
            .stage_flags(stages_used)
            .offset(0)
            .size(desc.draw_constants)];
        if desc.uv_offset.is_some_and(|at| at.checked_add(8).map_or(true, |end| end > desc.vertex_stride)) {
            return Err(Error::Invalid("uv offset"));
        }
        if desc.skin.is_some_and(|at| at.checked_add(8).map_or(true, |end| end > desc.vertex_stride)) {
            return Err(Error::Invalid("skin offset"));
        }
        if desc.normal_offset.is_some_and(|at| at.checked_add(12).map_or(true, |end| end > desc.vertex_stride)) {
            return Err(Error::Invalid("normal offset"));
        }
        if desc.skin.is_some() && desc.rows {
            return Err(Error::Invalid("a pipeline that skins takes no rows"));
        }
        let shadow = !desc.depth_only && (desc.fragment.is_none() || desc.cut);
        if desc.depth_only && (desc.depth_equal || desc.show || desc.blend.is_some() || desc.own) {
            return Err(Error::Invalid(
                "a depth-only pipeline cannot blend, show, depth-equal or use a surface stage",
            ));
        }
        if desc.depth_only && desc.fragment.is_some() && !desc.cut {
            return Err(Error::Invalid("a depth-only pipeline takes a fragment stage only for cut-outs"));
        }
        if desc.depth_only && desc.finish && !desc.cut {
            return Err(Error::Invalid("a depth-only pipeline takes a finish only for cut-outs"));
        }
        if desc.depth_equal && (desc.depth_only || shadow || desc.show || desc.blend.is_some()) {
            return Err(Error::Invalid("a depth-equal pipeline is an opaque scene pipeline"));
        }
        if shadow && (desc.blend.is_some() || desc.show || desc.own || desc.finish) {
            return Err(Error::Invalid("a shadow pipeline neither blends nor shows"));
        }
        if desc.cut && (desc.fragment.is_none() || desc.uv_offset.is_none()) {
            return Err(Error::Invalid("a cut-out's shadow pipeline has a fragment stage and texture coordinates"));
        }
        if desc.show && (desc.rows || desc.skin.is_some() || desc.blend.is_some()) {
            return Err(Error::Invalid("a show pipeline takes no rows, skin or blend"));
        }
        if desc.own && (desc.fragment.is_none() || desc.rows || desc.skin.is_some() || desc.blend.is_some() || desc.show) {
            return Err(Error::Invalid("a surface stage's pipeline is a plain scene pipeline"));
        }
        if desc.finish && (desc.fragment.is_none() || desc.own || desc.show) {
            return Err(Error::Invalid("a finish's pipeline is a scene pipeline that shows nothing"));
        }
        if desc.show && self.show_pass == vk::RenderPass::null() {
            return Err(Error::Unsupported("sampling the colour target"));
        }
        let module = |words: &[u32]| {
            // SAFETY: the device is live, and `words` outlives the call.
            unsafe { self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None) }
                .map_err(|_| Error::Invalid("shader module"))
        };
        let vertex = module(desc.vertex)?;
        let fragment = match desc.fragment.map(module).transpose() {
            Ok(fragment) => fragment,
            Err(e) => {
                // SAFETY: made above, and nothing uses it.
                unsafe { self.device.destroy_shader_module(vertex, None) };
                return Err(e);
            }
        };
        let set_layouts = [self.set_layout, self.texture_layout, self.joints_layout, self.own_layout];
        // SAFETY: the device is live, and the create-info and the arrays it
        // borrows outlive the call.
        let layout = unsafe {
            self.device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    // A show pipeline may read none.
                    .push_constant_ranges(if constants == 0 { &ranges[..0] } else { &ranges[..] }),
                None,
            )
        }
        .map_err(failed("create pipeline layout"));
        let layout = match layout {
            Ok(layout) => layout,
            Err(e) => {
                for module in std::iter::once(vertex).chain(fragment) {
                    // SAFETY: made above, and nothing uses it.
                    unsafe { self.device.destroy_shader_module(module, None) };
                }
                return Err(e);
            }
        };
        self.pipelines.insert(
            id,
            Pipeline {
                made: [None; 3],
                made_of: MadeOf {
                    vertex,
                    fragment,
                    rest: PipelineDesc { vertex: &[], fragment: None, ..*desc },
                },
                layout,
                constants: desc.draw_constants,
                shadow,
                depth_only: desc.depth_only,
                textured: (!shadow && !desc.depth_only) || desc.cut,
                rows: desc.rows,
                skin: desc.skin.is_some(),
                own: desc.own || desc.finish,
                show: desc.show,
            },
        );
        Ok(PipelineId(id))
    }

    fn make_ready(&mut self, pipelines: &[PipelineId], showing: bool) -> Result<()> {
        self.make(pipelines.iter().copied(), self.kept(showing))
    }

    fn create_texture(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<TextureId> {
        if !(1..=MAX_TEXTURE_SIDE).contains(&width) || !(1..=MAX_TEXTURE_SIDE).contains(&height) {
            return Err(Error::Invalid("texture extent"));
        }
        if u64::try_from(rgba.len()) != Ok(u64::from(width) * u64::from(height) * 4) {
            return Err(Error::Invalid("texture bytes"));
        }
        // The white texture is one more than this count.
        if self.textures.len() > MAX_TEXTURES as usize {
            return Err(Error::Invalid("too many textures"));
        }
        self.texture(width, height, rgba, false).map(TextureId)
    }

    fn create_texture_plain(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<TextureId> {
        if !(1..=MAX_TEXTURE_SIDE).contains(&width) || !(1..=MAX_TEXTURE_SIDE).contains(&height) {
            return Err(Error::Invalid("texture extent"));
        }
        if u64::try_from(rgba.len()) != Ok(u64::from(width) * u64::from(height) * 4) {
            return Err(Error::Invalid("texture bytes"));
        }
        if self.textures.len() > MAX_TEXTURES as usize {
            return Err(Error::Invalid("too many textures"));
        }
        self.texture(width, height, rgba, true).map(TextureId)
    }

    fn create_texture_levels(&mut self, plain: bool, levels: &[(u32, u32, &[u8])]) -> Result<TextureId> {
        let Some(&(mut width, mut height, _)) = levels.first() else {
            return Err(Error::Invalid("texture levels"));
        };
        if !(1..=MAX_TEXTURE_SIDE).contains(&width) || !(1..=MAX_TEXTURE_SIDE).contains(&height) {
            return Err(Error::Invalid("texture extent"));
        }
        // No more levels than halve the longer side to one texel.
        if levels.len() > (32 - width.max(height).leading_zeros()) as usize {
            return Err(Error::Invalid("texture levels"));
        }
        for (w, h, texels) in levels {
            if (*w, *h) != (width, height) {
                return Err(Error::Invalid("texture level extent"));
            }
            if u64::try_from(texels.len()) != Ok(u64::from(width) * u64::from(height) * 4) {
                return Err(Error::Invalid("texture bytes"));
            }
            (width, height) = ((width / 2).max(1), (height / 2).max(1));
        }
        if self.textures.len() > MAX_TEXTURES as usize {
            return Err(Error::Invalid("too many textures"));
        }
        self.texture_of(levels, plain).map(TextureId)
    }

    fn create_texture_group(&mut self, members: [Option<TextureId>; 5]) -> Result<TextureId> {
        if self.groups.len() >= MAX_GROUPS as usize {
            return Err(Error::Invalid("too many groups of textures"));
        }
        let mut views = [vk::ImageView::null(); GROUP];
        let mut ids = [self.white; GROUP];
        for (place, member) in members.iter().enumerate() {
            let id = member.map_or(self.white, |t| t.0);
            let texture = self.textures.get(&id).ok_or(Error::Invalid("a group's texture"))?;
            // Colour where colour is read and plain numbers where they
            // are; white is one in either reading.
            if member.is_some() && texture.plain != (1..=3).contains(&place) {
                return Err(Error::Invalid("a group's texture is of the other kind"));
            }
            views[place] = texture.image.view;
            ids[place] = id;
        }
        let id = self.id()?;
        let layouts = [self.texture_layout];
        // SAFETY: the device, the pool and the layout are live, and the
        // pool has a set for every group it may hold.
        let set = unsafe {
            self.device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(self.texture_sets)
                        .set_layouts(&layouts),
                )
                .map_err(failed("allocate group set"))?
                .first()
                .copied()
                .ok_or(Error::Device("no group set".into()))?
        };
        self.name_group(set, views);
        self.groups.insert(id, (set, ids));
        Ok(TextureId(id))
    }

    fn destroy_texture(&mut self, texture: TextureId) {
        if texture.0 == self.white {
            return;
        }
        // A group, or a texture and with it every group that names it.
        let ended: Vec<u32> = self
            .groups
            .iter()
            .filter(|(id, (_, members))| **id == texture.0 || members.contains(&texture.0))
            .map(|(id, _)| *id)
            .collect();
        for id in ended {
            if let Some((set, _)) = self.groups.remove(&id) {
                // SAFETY: the set came from this pool, which allows single
                // sets to be freed, and every pass was waited for.
                let _ = unsafe { self.device.free_descriptor_sets(self.texture_sets, &[set]) };
            }
        }
        if let Some(texture) = self.textures.remove(&texture.0) {
            self.release_texture(texture);
        }
    }

    fn create_shadow_target(&mut self, side: u32) -> Result<TargetId> {
        if !(1..=8192).contains(&side) {
            return Err(Error::Invalid("shadow target size"));
        }
        let id = self.id()?;
        let mut image = Image::default();
        let made = self.image(
            vk::Extent2D { width: side, height: side },
            DEPTH,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
            vk::ImageAspectFlags::DEPTH,
            &mut image,
        );
        let framebuffer = made.and_then(|()| {
            let views = [image.view];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(self.shadow_pass)
                .attachments(&views)
                .width(side)
                .height(side)
                .layers(1);
            // SAFETY: the view matches the shadow pass's one attachment and
            // the extent given.
            unsafe { self.device.create_framebuffer(&info, None) }
                .map_err(failed("create shadow framebuffer"))
        });
        match framebuffer {
            Ok(framebuffer) => {
                self.targets.insert(id, ShadowTarget { image, framebuffer, side, drawn: false });
                Ok(TargetId(id))
            }
            Err(e) => {
                // SAFETY: the handles are null or were just created from
                // this device and nothing else refers to them.
                unsafe {
                    self.device.destroy_image_view(image.view, None);
                    self.device.destroy_image(image.image, None);
                    self.device.free_memory(image.memory, None);
                }
                Err(e)
            }
        }
    }

    fn render(&mut self, pass: &Pass<'_>) -> Result<()> {
        let drawn = std::iter::once(pass.pipeline).filter(|_| pass.draws.iter().any(|draw| draw.pipeline.is_none()));
        let own = pass.draws.iter().chain(pass.depth_prepass).chain(pass.show).filter_map(|draw| draw.pipeline);
        self.make(drawn.chain(own), self.kept(pass.show.is_some()))?;
        let pipeline =
            self.pipelines.remove(&pass.pipeline.0).ok_or(Error::Invalid("unknown pipeline"))?;
        let checked = (|| -> Result<()> {
            if pipeline.depth_only || pipeline.show {
                return Err(Error::Invalid("a pass's pipeline"));
            }
            if pipeline.shadow && !pass.depth_prepass.is_empty() {
                return Err(Error::Invalid("depth pre-pass in a shadow pass"));
            }
            pass.depth_prepass.iter().try_for_each(|draw| self.check_prepass(draw))?;
            pass.draws.iter().try_for_each(|draw| self.check(draw, &pipeline))?;
            let Some(show) = pass.show else { return Ok(()) };
            let shows = show.pipeline.and_then(|own| self.pipelines.get(&own.0)).is_some_and(|own| own.show);
            if pipeline.shadow || !shows || show.rows.is_some() || show.joints.is_some() {
                return Err(Error::Invalid("a pass's show draw"));
            }
            self.check_buffers(show, show.pipeline.and_then(|own| self.pipelines.get(&own.0)).map_or(0, |own| own.constants))
        })();
        let result = checked.and_then(|()| self.submit(pass, &pipeline));
        if pipeline.shadow {
            if let Some(target) = self.targets.get_mut(&pass.shadow.0) {
                target.drawn = result.is_ok();
            }
        } else {
            self.rendered = result.is_ok();
            self.read_as = result.is_ok().then_some(self.readback);
        }
        self.pipelines.insert(pass.pipeline.0, pipeline);
        result
    }

    fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
        match self.read_as {
            None => return Err(Error::Invalid("the last pass left nothing to read")),
            Some(Readback::Shown) => {
                return Err(Error::Invalid("the last pass kept its colour as shown bytes only"));
            }
            Some(Readback::None) => {
                return Err(Error::Invalid("the last pass skipped host readback (Readback::None)"));
            }
            Some(Readback::Check) => {}
        }
        let words = self.read(self.colour_out)?;
        Ok(words
            .chunks_exact(4)
            .map(|px| [px[0], px[1], px[2], px[3]].map(f32::from_bits))
            .collect())
    }

    fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
        if self.read_as != Some(Readback::Check) {
            return Err(Error::Invalid("the last pass kept no visibility"));
        }
        let words = self.read(self.visibility_out)?;
        Ok(words.chunks_exact(2).map(|px| [px[0], px[1]]).collect())
    }

    fn set_readback(&mut self, readback: Readback) {
        self.readback = readback;
    }

    fn time_parts(&mut self) {
        self.parts = Some(Default::default());
        self.gpu_parts = self.timestamp_info.map(|_| Default::default());
    }

    fn last_scene(&self) -> Option<u64> {
        self.last_scene
    }

    fn parts(&self) -> Option<[(usize, [u64; 3]); 4]> {
        let parts = self.parts.as_ref()?;
        Some([0, 1, 2, 3].map(|i| summarize_parts(&parts[i])))
    }

    fn gpu_parts(&self) -> Option<GpuParts> {
        let g = self.gpu_parts.as_ref()?;
        Some(GpuParts {
            shadow: summarize_parts(&g[0]),
            depth_prepass: summarize_parts(&g[1]),
            scene_colour: summarize_parts(&g[2]),
            show: summarize_parts(&g[3]),
        })
    }

    fn gpu_timestamp_info(&self) -> Option<GpuTimestampInfo> {
        self.timestamp_info
    }

    fn calibrate_gpu_timestamps(&mut self) -> Result<Option<GpuTimestampInfo>> {
        let Some(mut info) = self.timestamp_info else {
            return Ok(None);
        };
        if self.query_pool == vk::QueryPool::null() {
            return Ok(None);
        }
        let (ts_a, a_before, a_after) = self.sample_gpu_clock()?;
        std::thread::sleep(CALIBRATION_DELAY);
        let (ts_b, b_before, b_after) = self.sample_gpu_clock()?;
        let cpu_delta_ns = 0.5
            * (b_before.saturating_duration_since(a_before).as_nanos() as f64
                + b_after.saturating_duration_since(a_after).as_nanos() as f64);
        let gpu_delta_ns = timestamp_delta_ns(ts_a, ts_b, info.valid_bits, info.period_ns).unwrap_or(0.0);
        info.calibration_ratio =
            (cpu_delta_ns > 0.0 && gpu_delta_ns.is_finite()).then_some(gpu_delta_ns / cpu_delta_ns);
        self.timestamp_info = Some(info);
        Ok(Some(info))
    }

    fn read_shown(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.read_as == Some(Readback::None) {
            return Err(Error::Invalid("the last pass skipped host readback (Readback::None)"));
        }
        if self.read_as == Some(Readback::Shown) {
            let began = std::time::Instant::now();
            self.read_bytes(self.shown_out, out)?;
            if let Some(kept) = self.parts.as_mut().map(|p| &mut p[3]).filter(|k| k.len() < PARTS_KEPT) {
                kept.push(u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX));
            }
            return Ok(());
        }
        let colour = self.read_colour()?;
        crate::display::encode(&colour, out).map_err(|_| Error::Invalid("a sample that is not a number"))
    }
}

impl Vulkan {
    /// A draw may name only live buffers of the right kind, an index count
    /// its index buffer holds, and constants of the pipeline's size.
    fn check(&self, draw: &Draw, pass: &Pipeline) -> Result<()> {
        let pipeline = match draw.pipeline {
            None => pass,
            Some(own) => {
                let own = self.pipelines.get(&own.0).ok_or(Error::Invalid("a draw's pipeline"))?;
                if own.shadow != pass.shadow || own.show || own.depth_only {
                    return Err(Error::Invalid("a draw's pipeline is not of its pass's kind"));
                }
                own
            }
        };
        self.check_draw_inputs(draw, pipeline)
    }

    fn check_prepass(&self, draw: &Draw) -> Result<()> {
        let own_id = draw.pipeline.ok_or(Error::Invalid("a depth pre-pass draw names a depth-only pipeline"))?;
        let pipeline = self.pipelines.get(&own_id.0).ok_or(Error::Invalid("a draw's pipeline"))?;
        if !pipeline.depth_only {
            return Err(Error::Invalid("a depth pre-pass draw names a depth-only pipeline"));
        }
        self.check_draw_inputs(draw, pipeline)
    }

    fn check_draw_inputs(&self, draw: &Draw, pipeline: &Pipeline) -> Result<()> {
        match (pipeline.rows, draw.rows) {
            (false, None) => {}
            (true, Some(rows)) => {
                let Some((buffer, BufferUse::Rows)) = self.buffers.get(&rows.buffer.0) else {
                    return Err(Error::Invalid("rows buffer"));
                };
                let end = u64::from(rows.first) + u64::from(rows.count);
                if rows.count == 0 || end > buffer.bytes / u64::from(ROW_BYTES) {
                    return Err(Error::Invalid("rows range"));
                }
            }
            _ => return Err(Error::Invalid("rows for a pipeline that takes none, or none for one that does")),
        }
        match (pipeline.skin, draw.joints) {
            (false, None) => {}
            (true, Some(joints)) if self.joints.contains_key(&joints.0) => {}
            _ => return Err(Error::Invalid("joints for a pipeline that skins none, or none for one that does")),
        }
        match (pipeline.own, draw.own) {
            (false, None) => {}
            (true, Some(own)) if self.owns.contains_key(&own.0) => {}
            _ => return Err(Error::Invalid("own numbers for a pipeline that reads none, or none for one that does")),
        }
        self.check_buffers(draw, pipeline.constants)
    }

    /// A draw's vertices, indices, constants and texture are what was made.
    fn check_buffers(&self, draw: &Draw, constants: u32) -> Result<()> {
        let Some((_, BufferUse::Vertex)) = self.buffers.get(&draw.vertices.0) else {
            return Err(Error::Invalid("vertex buffer"));
        };
        let Some((indices, BufferUse::Index)) = self.buffers.get(&draw.indices.0) else {
            return Err(Error::Invalid("index buffer"));
        };
        if u64::from(draw.index_count) > indices.bytes / 4 {
            return Err(Error::Invalid("index count"));
        }
        if u32::try_from(draw.constants.len()) != Ok(constants) {
            return Err(Error::Invalid("draw constants"));
        }
        if draw.texture.is_some_and(|t| !self.textures.contains_key(&t.0) && !self.groups.contains_key(&t.0)) {
            return Err(Error::Invalid("texture"));
        }
        Ok(())
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: every handle is null or was created from this device, the
        // device is idle after the wait, and each is destroyed once, children
        // before the device and the device before the instance.
        unsafe {
            let _ = self.device.device_wait_idle();
            for (_, pipeline) in self.pipelines.drain() {
                for made in pipeline.made.into_iter().flatten() {
                    self.device.destroy_pipeline(made, None);
                }
                for module in std::iter::once(pipeline.made_of.vertex).chain(pipeline.made_of.fragment) {
                    self.device.destroy_shader_module(module, None);
                }
                self.device.destroy_pipeline_layout(pipeline.layout, None);
            }
            for (_, (buffer, _)) in self.buffers.drain() {
                self.device.destroy_buffer(buffer.buffer, None);
                self.device.free_memory(buffer.memory, None);
            }
            for (_, target) in self.targets.drain() {
                self.device.destroy_framebuffer(target.framebuffer, None);
                self.device.destroy_image_view(target.image.view, None);
                self.device.destroy_image(target.image.image, None);
                self.device.free_memory(target.image.memory, None);
            }
            for (_, texture) in self.textures.drain() {
                self.device.destroy_image_view(texture.image.view, None);
                self.device.destroy_image(texture.image.image, None);
                self.device.free_memory(texture.image.memory, None);
            }
            self.device.destroy_descriptor_pool(self.joints_sets, None);
            self.device.destroy_descriptor_set_layout(self.joints_layout, None);
            self.device.destroy_descriptor_pool(self.own_sets, None);
            self.device.destroy_descriptor_set_layout(self.own_layout, None);
            self.device.destroy_sampler(self.texture_sampler, None);
            self.device.destroy_sampler(self.show_sampler, None);
            self.device.destroy_descriptor_pool(self.texture_sets, None);
            self.device.destroy_descriptor_set_layout(self.texture_layout, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_descriptor_pool(self.descriptors, None);
            self.device.destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_render_pass(self.shadow_pass, None);
            self.device.destroy_buffer(self.frame_constants.buffer, None);
            self.device.free_memory(self.frame_constants.memory, None);
            self.device.destroy_buffer(self.light_table.buffer, None);
            self.device.free_memory(self.light_table.memory, None);
            self.device.destroy_query_pool(self.query_pool, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            for buffer in [self.colour_out, self.visibility_out, self.shown_out] {
                self.device.destroy_buffer(buffer.buffer, None);
                self.device.free_memory(buffer.memory, None);
            }
            self.device.destroy_framebuffer(self.show_framebuffer, None);
            self.device.destroy_render_pass(self.show_pass, None);
            self.device.destroy_framebuffer(self.depth_prepass_framebuffer, None);
            self.device.destroy_render_pass(self.depth_prepass_pass, None);
            self.device.destroy_framebuffer(self.framebuffer, None);
            for pass in [self.render_pass, self.lean_passes[0], self.lean_passes[1]] {
                self.device.destroy_render_pass(pass, None);
            }
            for pass in self.load_depth_passes {
                self.device.destroy_render_pass(pass, None);
            }
            for image in [self.colour, self.visibility, self.depth, self.shown] {
                self.device.destroy_image_view(image.view, None);
                self.device.destroy_image(image.image, None);
                self.device.free_memory(image.memory, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_timestamp_caps_rejects_invalid_and_accepts_valid() {
        assert_eq!(usable_timestamp_caps(0, 1.0), None);
        assert_eq!(usable_timestamp_caps(65, 1.0), None);
        assert_eq!(usable_timestamp_caps(64, 0.0), None);
        assert_eq!(usable_timestamp_caps(64, -1.0), None);
        assert_eq!(usable_timestamp_caps(64, f32::NAN), None);
        assert_eq!(usable_timestamp_caps(64, f32::INFINITY), None);
        assert_eq!(usable_timestamp_caps(64, f32::NEG_INFINITY), None);

        assert_eq!(usable_timestamp_caps(1, 1.0), Some((1, 1.0)));
        assert_eq!(usable_timestamp_caps(36, 40.0), Some((36, 40.0)));
        assert_eq!(usable_timestamp_caps(64, 1.0), Some((64, 1.0)));
        assert_eq!(usable_timestamp_caps(64, 10.0), Some((64, 10.0)));
    }

    #[test]
    fn timestamp_delta_handles_scaling_wrap_around_masking_and_saturation() {
        // Exact 64-bit deltas.
        assert_eq!(timestamp_delta_ns(1_000, 1_500, 64, 1.0), Some(500.0));
        assert_eq!(timestamp_delta_ns(1_000, 1_500, 64, 10.0), Some(5_000.0));
        assert_eq!(timestamp_delta_us(1_000, 1_500, 64, 10.0), Some(5));
        assert_eq!(timestamp_delta_us(42, 42, 64, 1.0), Some(0));

        // 36-bit wrap-around: (2^36 - 10) -> 5 = 15 ticks.
        let start_36 = (1u64 << 36) - 10;
        let end_36 = 5u64;
        assert_eq!(timestamp_delta_ns(start_36, end_36, 36, 40.0), Some(600.0));
        assert_eq!(timestamp_delta_us(start_36, end_36, 36, 40.0), Some(1));

        // Upper undefined bits above 36 bits must be masked off.
        let dirty_start = start_36 | 0xDEAD_0000_0000_0000;
        let dirty_end = end_36 | 0xBEEF_0000_0000_0000;
        assert_eq!(timestamp_delta_ns(dirty_start, dirty_end, 36, 40.0), Some(600.0));

        // 64-bit wrap-around: (u64::MAX - 10) -> 5 = 16 ticks.
        assert_eq!(timestamp_delta_ns(u64::MAX - 10, 5, 64, 1.0), Some(16.0));
        assert_eq!(timestamp_delta_us(u64::MAX - 1_000, 999, 64, 1.0), Some(2));

        // Invalid capabilities return None.
        assert_eq!(timestamp_delta_ns(0, 10, 0, 1.0), None);
        assert_eq!(timestamp_delta_us(0, 10, 65, 1.0), None);
        assert_eq!(timestamp_delta_us(0, 10, 64, 0.0), None);

        // Huge deltas with large period saturate cleanly without panic.
        assert_eq!(timestamp_delta_us(0, u64::MAX, 64, 1.0e12), Some(u64::MAX));
    }
}
