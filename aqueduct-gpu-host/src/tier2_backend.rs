//! Tier-2 software-execution Backend.
//!
//! Implements the [`Backend`] trait by composition: an
//! internal Tier-2 shader registry plus a per-image
//! framebuffer map keyed by `ResourceId`. The interesting
//! method is [`Tier2Backend::run_fragment_shader_into`],
//! which routes a registered Tier-2 fragment shader's
//! output into a previously-created image.
//!
//! # Phase status
//!
//! **Phase 2 v5d step 2.** This is the scaffolding tier:
//! the Backend trait surface is implemented but
//! `submit_frame` is a stub. Real wire-protocol routing —
//! where a guest's draw call against a Tier-2-bound
//! pipeline kicks off `run_fragment_shader_into`
//! automatically — lands in v5e once the wire ops for
//! "bind a Tier-2 pipeline" are finalised.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::backends::{BackendId, GpuVendor};

use crate::backend::Backend;
use crate::tier2_registry::{
    build_blend_lut, merge_rect_setups, merge_textured_rects,
    BlendFactor, BlendFactorPair, BlendOp,
    BlendState, ColorWriteMask, CompareOp, CullMode, DrawTriangle, FrontFace, FsTableUse,
    Scissor, StencilFaceState, StencilOp, StencilState, Tier2ExecError,
    Tier2Registry, Tier2ShaderId, TriangleSetup, Viewport,
};

/// P1b.2 — owned snapshot of one draw's *fragment-side* shared
/// state, retained across a whole render pass so every triangle in
/// the pass can be rasterized in a single dispatch.
///
/// `uniforms` holds raw pointers into `_tex_descs` /
/// `_sampler_descs` / `_mip_desc_arrays`; those Vecs are kept alive
/// here so the heap they reference stays valid until the pass flush.
/// The pointer *values* (bytes inside `uniforms`) and the `TexDesc`
/// heaps stay put across the moves into this struct and into the
/// accumulator `Vec` (a `Vec` move relocates only the owning handle,
/// never the heap), so the self-referential pointers remain valid.
///
/// Only the fields `rasterize_stripe` reads off a `DrawTriangle` are
/// snapshotted; everything else (depth/stencil/viewport/cull/
/// front-facing/primitive-id) is already baked into each
/// `TriangleSetup` at build time.
struct OwnedDraw {
    uniforms: Vec<u8>,
    push_constants: Vec<u8>,
    blend_state: BlendState,
    blend_extra: Vec<BlendState>,
    compute_implicit_lod: bool,
    uses_derivatives: bool,
    sample_count: u32,
    /// Primary colour attachment is BGRA-order: store the FS's RGBA
    /// output with R/B swapped (matches the clear path + sampler).
    swap_rb: bool,
    color_slots: u8,
    /// Primary colour attachment is an sRGB format: blend in linear RGB
    /// and sRGB-encode RGB bytes on write.
    srgb_target: bool,
    fs_main: atrium_spv_loader::FsMain,
    /// P2.3: batched span fragment entry, when the backend emitted
    /// one for this shader (`None` keeps the per-pixel path).
    fs_span: Option<atrium_spv_loader::FsSpanMain>,
    /// Const-fill fast path: `Some(rgba)` when the FS is pixel-invariant —
    /// its single output, pre-computed once for this draw (not per pixel).
    fs_const_color: Option<[f32; 4]>,
    /// Const-fill blend LUT (per-channel dst-byte→out-byte), built once per
    /// draw when `fs_const_color` is set and the blend is affine in dst. The
    /// rasterizer borrows it via `DrawTriangle::fs_blend_lut`.
    fs_blend_lut: Option<Box<[[u8; 256]; 4]>>,
    /// Textured rect fast path: `Some(binding)` when the FS is a pure
    /// texture blit + a single texture is bound (see DrawTriangle).
    fs_texblit: Option<u32>,
    /// The FS can `discard` (`Tier2Registry::fs_discards`).
    fs_discards: bool,
    _tex_descs: Vec<atrium_spv_runtime::TexDesc>,
    _sampler_descs: Vec<atrium_spv_runtime::SamplerDesc>,
    _mip_desc_arrays: Vec<Vec<atrium_spv_runtime::TexDesc>>,
}

impl OwnedDraw {
    /// Rebuild the `DrawTriangle` view `rasterize_pass` hands to
    /// `rasterize_stripe`.  Vertex/varying slices are empty (the VS
    /// already ran at build time); only the fragment-side fields are
    /// populated, the rest defaulted.
    fn as_draw_triangle(&self) -> DrawTriangle<'_> {
        let empty: &[u8] = &[];
        DrawTriangle {
            vertex_attrs: [empty, empty, empty],
            uniforms: &self.uniforms,
            push_constants: &self.push_constants,
            blend_state: self.blend_state,
            blend_extra: &self.blend_extra,
            compute_implicit_lod: self.compute_implicit_lod,
            uses_derivatives: self.uses_derivatives,
            sample_count: self.sample_count,
            swap_rb: self.swap_rb,
            color_slots: self.color_slots,
            srgb_target: self.srgb_target,
            fs_const_color: self.fs_const_color,
            fs_blend_lut: self.fs_blend_lut.as_deref(),
            fs_texblit: self.fs_texblit,
            fs_discards: self.fs_discards,
            ..Default::default()
        }
    }
}

/// Evaluate a **pixel-invariant** FS once for a draw (no varyings / FragCoord
/// / derivatives, so its output depends only on uniforms/push). Returns the
/// single RGBA the rasterizer reuses for every covered pixel — the same value
/// `fs_main` would produce per pixel, so the result stays bit-identical.
fn eval_const_fs(
    fs: atrium_spv_loader::FsMain, uniforms: &[u8], push: &[u8],
) -> [f32; 4] {
    let uni = if uniforms.is_empty() { std::ptr::null() } else { uniforms.as_ptr() };
    let pc = if push.is_empty() { std::ptr::null() } else { push.as_ptr() };
    // The shader may write every colour slot, not only the first.
    let mut out = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
    let mut depth = 0.0f32;
    // SAFETY: `fs` was validated at dlopen time; `in_varyings` is unused by a
    // pixel-invariant FS (verified by classifier), `uni`/`pc` are non-null when
    // non-empty, and `out`/`depth` are stack-allocated outputs for this call.
    unsafe {
        fs(std::ptr::null(), uni, pc, 0.0, 0.0, 0.0, 1.0, 0,
           out.as_mut_ptr(), &mut depth, 0, 0);
    }
    [out[0], out[1], out[2], out[3]]
}

use aqueduct_gpu::frame::{
    BindDepthAttachmentCmd, BindIndexBufCmd, BindVertexBufCmd, DispatchCmd,
    DrawCmd, DrawIndexedCmd, FrameDecoder, IndexType, SetScissorCmd,
    SetViewportCmd,
};
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::{
    Tier2BlendFactor as WireBlendFactor,
    Tier2BlendOp as WireBlendOp,
    Tier2BlendState as WireBlendState,
    Tier2ComputeStateBlob, Tier2DepthState, VertexInputState,
};

/// Backend that routes draws through Tier-2 compiled
/// fragment shaders. Image storage lives in this backend
/// (one RGBA8 buffer per registered image) so calls to
/// [`Tier2Backend::run_fragment_shader_into`] can write
/// pixels without going through `image_write_pixels`.
pub struct Tier2Backend {
    registry: Arc<Tier2Registry>,
    images:   Mutex<HashMap<u64, ImageStorage>>,
    /// Depth-format image storage. Distinct map from `images`
    /// (RGBA8 colour) because depth lives as `Vec<f32>` and
    /// fill_image_triangle's depth_buffer parameter expects
    /// `&mut [f32]`. Populated by `image_created_depth`;
    /// referenced via `BindDepthAttachment` in the wire.
    depth_images: Mutex<HashMap<u32, DepthImageStorage>>,
    /// Per-sampler runtime descriptor.  Populated from
    /// `Backend::sampler_created`'s `VkSamplerCreateInfo`-shaped
    /// arguments at sampler-create time.  Keyed by
    /// `ResourceId::raw()`.  Read at dispatch_draw time to
    /// fill the COMBINED_IMAGE_SAMPLER descriptor slots in the
    /// uniforms buffer the runtime's `atrium_tex_sample_*`
    /// helpers consume.
    samplers: Mutex<HashMap<u32, atrium_spv_runtime::SamplerDesc>>,
    /// Per-(image_id) flag: has this depth image been
    /// cleared yet in the current render pass?  The walker
    /// resets it on EndRenderPass; a fresh BindDepthAttachment
    /// inside a pass triggers a one-shot fill_with(clear_value).
    /// Avoids re-clearing on every BindDepthAttachment when an
    /// app re-issues it mid-pass.
    depth_clear_cleared: Mutex<HashMap<u32, bool>>,
    /// Per-buffer byte storage keyed by `ResourceId.raw()`.
    /// Populated on `buffer_created`; filled by
    /// `buffer_write_bytes`. The draw-walker (D.3+) reads
    /// vertex / index data out of here.
    buffers:  Mutex<HashMap<u32, BufferStorage>>,
    /// Pipeline ResourceId.raw() → bound Tier-2 fragment
    /// shader. Populated by [`Tier2Backend::bind_pipeline`]
    /// (called by the Session when it processes
    /// `OP_GPU_PIPELINE_CREATE` for a Tier-2 pipeline).
    /// `submit_frame` consults this map to know which
    /// shader to fire for each `FrameOp::BindPipeline`
    /// record it walks.
    pipeline_shaders: Mutex<HashMap<u32, Tier2ShaderId>>,
    /// Per-pipeline Tier-2 vertex shader (mirror of
    /// `pipeline_shaders` for VS). Populated by
    /// [`Tier2Backend::bind_pipeline_vs`] when the session
    /// processes a Tier-2 graphics pipeline create.
    pipeline_vs_shaders: Mutex<HashMap<u32, Tier2ShaderId>>,
    /// Vertex-input layout keyed by pipeline ResourceId.raw().
    /// Populated by [`Tier2Backend::bind_pipeline_layout`] when
    /// the session decodes a `Tier2PipelineStateBlob`. The
    /// frame-walker consults this map at Draw time to slice
    /// bound vertex buffers into per-vertex attribute bytes.
    pipeline_layouts: Mutex<HashMap<u32, VertexInputState>>,
    /// Per-pipeline raster state (depth + blend). Populated by
    /// [`Tier2Backend::bind_raster_state`] when the session
    /// decodes a `Tier2PipelineStateBlob`.
    pipeline_raster: Mutex<HashMap<u32, PipelineRasterState>>,
    /// Per-graphics-pipeline per-attachment blend for MRT
    /// attachments 1..N (attachment 0's blend lives in
    /// `PipelineRasterState::blend`).  Kept out of
    /// `PipelineRasterState` so that struct stays `Copy`.
    pipeline_blend_extra: Mutex<HashMap<u32, Vec<BlendState>>>,
    /// Per-graphics-pipeline: bytes the VS writes through
    /// Location-decorated Output variables.  Populated when
    /// the session decodes a `Tier2PipelineStateBlob`.  Used
    /// at Draw time to allocate per-vertex varying capture
    /// buffers + tell `fill_image_triangle` how many varyings
    /// to interpolate.  Missing or 0 means "no varyings; FS
    /// gets null in_varyings_ptr" (the legacy single-attribute
    /// graphics_roundtrip path).
    pipeline_vs_varying_bytes: Mutex<HashMap<u32, u32>>,
    /// Per-graphics-pipeline: whether the FS samples with
    /// implicit LOD.  Gates the rasterizer's per-pixel mip
    /// selection so explicit-LOD shaders keep their shared
    /// descriptor intact.
    pipeline_fs_implicit_lod: Mutex<HashMap<u32, bool>>,
    /// Per-graphics-pipeline MSAA sample count (1 = none).
    pipeline_sample_count: Mutex<HashMap<u32, u32>>,
    /// Per-graphics-pipeline flag: FS uses screen-space
    /// derivatives (`dFdx`/`dFdy`/`fwidth`).  Gates the
    /// rasterizer's 2x2-quad lockstep shading path.
    pipeline_fs_derivatives: Mutex<HashMap<u32, bool>>,
    /// Per-graphics-pipeline flag: FS writes gl_FragDepth.  Gates
    /// the rasterizer's late-depth path.
    pipeline_fs_writes_depth: Mutex<HashMap<u32, bool>>,
    /// Per-pipeline compute-shader binding: Tier-2 shader id
    /// + workgroup local-size. Populated when the session
    /// processes a Compute-kind pipeline create.
    pipeline_compute: Mutex<HashMap<u32, (Tier2ShaderId, Tier2ComputeStateBlob)>>,
    /// Cumulative count of `cs_main` invocations the walker
    /// has driven. Observable for tests + diagnostics.
    cs_invocations: AtomicU64,
    /// Last-dispatch SSBO snapshot (the bytes the shader
    /// wrote into the `out_buffer` parameter through its
    /// `StorageBuffer` storage-class variable).
    last_compute_output: Mutex<Option<Vec<u8>>>,
    /// Last-dispatch per-binding SSBO snapshots.  Index =
    /// binding number.  Populated when the bound compute
    /// pipeline declares >= 2 SSBO bindings (multi-binding
    /// arc).  For the single-binding legacy path, this stays
    /// empty and callers read `last_compute_output` instead.
    last_compute_outputs_by_binding: Mutex<Vec<Vec<u8>>>,
    /// Optional pre-fill bytes per binding, used by the
    /// next dispatch.  The dispatcher copies these into the
    /// freshly-allocated buffer for the matching binding
    /// before invoking cs_main; missing entries (or shorter
    /// ones than the buffer) leave the rest zeroed.  Used
    /// by tests that need to verify the shader's read path
    /// (RMW, parallel reductions, etc.).
    compute_input_by_binding: Mutex<HashMap<u32, Vec<u8>>>,
    /// Storage-image bindings for the next compute dispatch:
    /// descriptor binding -> image_id.raw().  The dispatcher
    /// builds an `ImageDesc` table from these (looking each
    /// image up in `images`) and passes its base in the X0
    /// (`uniforms`) cs_main slot.  Populated by
    /// `bind_compute_storage_image`; consumed (drained) per
    /// dispatch.
    compute_image_by_binding: Mutex<HashMap<u32, u64>>,
    /// `(binding -> buffer_id)` map populated by
    /// `FrameOp::BindDescriptors` for SSBO writes.  Consumed
    /// (drained) per dispatch: pre-fill `compute_input_by_
    /// binding` from each bound buffer's current bytes, then
    /// after the shader runs copy `per_binding[b]` back into
    /// the buffer so the next `OP_GPU_BUFFER_READ` sees the
    /// shader's writes.  Mirror of `compute_image_by_binding`.
    compute_buffer_by_binding: Mutex<HashMap<u32, u64>>,
    /// Per-dispatch SSBO size in bytes.  Default 4 KiB.
    compute_output_capacity: std::sync::atomic::AtomicUsize,
    submissions: AtomicU64,
    presents:    AtomicU64,
    /// Total Draw / DrawIndexed records the frame-walker has
    /// dispatched against a Tier-2-bound pipeline. The D.3
    /// dispatch path is a stub — D.4 turns each dispatch into
    /// per-primitive `fill_image_triangle` calls — but the
    /// counter is observable now so the wire walker has unit
    /// tests of its own.
    draws_executed: AtomicU64,
    /// Draws / DrawIndexeds the walker decoded but skipped
    /// because no Tier-2 pipeline was bound at that point
    /// (e.g. a guest that submits geometry against a non-Tier-2
    /// pipeline). Observable for diagnostics.
    draws_skipped: AtomicU64,
    /// Per-vertex packed attribute bytes assembled by the most
    /// recent `dispatch_draw`. Exposed for D.4 testing; D.5
    /// turns this into the input of `fill_image_triangle`.
    last_assembled_vertices: Mutex<Option<AssembledVertices>>,
    /// Per-surface "most recently presented" frame: snapshot
    /// of the source image's pixels at the time the present
    /// envelope arrived, keyed by surface_id. The WSI bring-
    /// up shape -- a real Fresco hook-up forwards these bytes
    /// onto the compositor; tests read them back to verify
    /// the present wire worked.
    presented_frames: Mutex<HashMap<u64, PresentedFrame>>,
    /// Optional callback invoked on every successful
    /// `present`. The Tier2Backend's own snapshot still
    /// updates `presented_frames`; the callback is the push
    /// hook a downstream consumer (atrium-compositor's
    /// Fresco bridge, a screen-recorder, a test tap) plugs
    /// into to forward frames anywhere.
    present_callback: Mutex<Option<PresentCallback>>,
}

/// Boxed callback fired by `Tier2Backend::present`. Arguments
/// are `(surface_id, &PresentedFrame)`. Mutex-guarded; held
/// only across the per-frame dispatch, so taking the lock
/// inside the callback (e.g. to forward through another
/// Mutex-protected resource) is fine.
pub type PresentCallback =
    Box<dyn Fn(u64, &PresentedFrame) + Send + Sync + 'static>;

/// One presented frame's snapshot (width, height, RGBA8 pixels)
/// plus the frame_id from `vkQueuePresentKHR`.
#[derive(Debug, Clone)]
pub struct PresentedFrame {
    /// Source image width in pixels.
    pub width: u32,
    /// Source image height in pixels.
    pub height: u32,
    /// Tightly-packed RGBA8 pixels (length = width * height * 4).
    pub pixels: Vec<u8>,
    /// Frame id from the present envelope (Vulkan
    /// `pImageIndices` value).
    pub frame_id: u64,
    /// PT: optional damage rectangle `(x, y, w, h)` in surface pixels.
    /// `Some` means only this sub-region changed since the last
    /// present, so a downstream consumer (the Fresco bridge) can ship a
    /// region update + damaged present instead of the whole surface.
    /// `None` = whole-surface present (the default until a damage
    /// source — e.g. `VK_KHR_incremental_present` — populates it). A
    /// plain tuple keeps this crate free of the Fresco protocol dep.
    pub damage: Option<[u32; 4]>,
}

/// Repacks vertices assembled in attribute order (`locations[i]` at
/// `offsets[i]..offsets[i + 1]` of each `offsets.last()`-byte record) to
/// the vertex shader's own input layout `vs`. An input with no attribute
/// is zeros; of an attribute wider than its input, the input's bytes; of
/// one narrower, its bytes and zeros after them. Attributes the shader
/// does not read are dropped. One zeroed record follows the last vertex,
/// so a read one record too far finds zeros, not the daemon's heap.
fn fit_to_vertex_shader(
    locations: &[u32],
    offsets: &[u32],
    bytes: &[u8],
    vertex_count: u32,
    vs: &[crate::tier2_registry::VsInput],
) -> AssembledVertices {
    let in_stride = offsets.last().copied().unwrap_or(0) as usize;
    let stride = vs.iter().map(|i| i.offset + i.bytes).max().unwrap_or(0);
    let mut out = vec![0u8; (vertex_count as usize + 1) * stride as usize];
    for v in 0..vertex_count as usize {
        let (src, dst) = (v * in_stride, v * stride as usize);
        for input in vs {
            let Some(ai) = locations.iter().position(|&l| l == input.location) else { continue };
            let width = ((offsets[ai + 1] - offsets[ai]).min(input.bytes)) as usize;
            let from = src + offsets[ai] as usize;
            let to = dst + input.offset as usize;
            out[to..to + width].copy_from_slice(&bytes[from..from + width]);
        }
    }
    let mut attribute_offsets: Vec<u32> = vs.iter().map(|i| i.offset).collect();
    attribute_offsets.push(stride);
    AssembledVertices { vertex_count, stride, attribute_offsets, bytes: out }
}

/// Output of [`Tier2Backend::assemble_vertices`]: per-vertex
/// attribute bytes laid out by (location, format). Lengths:
/// `attribute_offsets.len() == layout.attributes.len() + 1`,
/// `bytes.len() == vertex_count * stride_per_vertex` where the
/// total stride is `attribute_offsets.last()`; packed to a vertex
/// shader's inputs (`fit_to_vertex_shader`), one zeroed record more.
#[derive(Debug, Clone)]
pub struct AssembledVertices {
    /// Number of vertices packed.
    pub vertex_count: u32,
    /// Per-vertex stride in bytes (sum of all attribute sizes,
    /// densely packed in shader-`location` order).
    pub stride: u32,
    /// Byte offset of each attribute within one vertex; final
    /// entry equals `stride` (so `[i..i+1]` gives the i-th
    /// attribute's range).
    pub attribute_offsets: Vec<u32>,
    /// Packed bytes: `vertex_count` records of `stride` bytes.
    pub bytes: Vec<u8>,
}

/// Per-render-pass bound state assembled by the frame walker.
///
/// One instance per `BeginRenderPass ... EndRenderPass` span.
/// Mutated as the walker visits each frame op; consumed by
/// `Draw` / `DrawIndexed` dispatch.
#[derive(Debug, Default)]
struct PassState {
    /// Currently-bound pipeline ResourceId.raw(), if any.
    pipeline_raw: Option<u32>,
    /// Tier-2 fragment shader bound to the current pipeline,
    /// looked up via `pipeline_shaders` at BindPipeline time.
    tier2_shader: Option<Tier2ShaderId>,
    /// Tier-2 vertex shader bound to the current pipeline.
    tier2_vs_shader: Option<Tier2ShaderId>,
    /// Pipeline raster state (depth + blend), resolved at
    /// BindPipeline. `None` = no pipeline bound yet.
    raster: Option<PipelineRasterState>,
    /// Tier-2 compute binding (shader + workgroup size) for
    /// the currently-bound pipeline. `None` if the bound
    /// pipeline is graphics (or nothing's bound).
    tier2_compute: Option<(Tier2ShaderId, Tier2ComputeStateBlob)>,
    /// Depth attachment image_id for the current render
    /// pass (set by FrameOp::BindDepthAttachment). `None`
    /// means draws fall back to the per-pass scratch depth
    /// buffer.
    depth_attachment: Option<u32>,
    /// The pass keeps what its depth attachment holds (loadOp LOAD or
    /// NONE), so binding the attachment does not clear it.
    preserve_depth: bool,
    /// MRT secondary colour attachment image IDs (colour
    /// attachments 1..N; attachment 0 is the pass's primary
    /// target).  Set by `FrameOp::BindColorAttachments`.
    /// Empty for single-attachment passes.
    extra_color_targets: Vec<u32>,
    /// Per-attachment blend for MRT attachments 1..N,
    /// snapshotted from the bound pipeline at BindPipeline
    /// time (attachment 0's blend rides in the resolved
    /// `PipelineRasterState`).  Empty for single-attachment.
    blend_extra: Vec<BlendState>,
    /// BeginRenderPass colour clear value (RGBA8).  `None`
    /// when the pass set `BEGIN_RP_FLAG_NO_CLEAR` (partial-
    /// redraw).  Used to clear secondary colour attachments
    /// (the primary is cleared in the BeginRenderPass arm).
    clear_color: Option<[u8; 4]>,
    /// The same clear as raw `VkClearValue` words, for 32-bit targets
    /// (the extended body's words, or the 8-bit colour as floats).
    clear_words: Option<[u32; 4]>,
    /// Vertex-buffer bindings keyed by slot number.
    vertex_buffers: HashMap<u32, BoundVertexBuffer>,
    /// Currently-bound index buffer.
    index_buffer: Option<BoundIndexBuffer>,
    /// Current viewport (may be unset for a malformed frame; the
    /// walker tolerates it but a real draw would error in D.4+).
    viewport: Option<SetViewportCmd>,
    /// Current scissor rect.  None ⇒ full-framebuffer scissor
    /// (legacy behaviour).
    scissor: Option<SetScissorCmd>,
    /// Dynamic cull mode override (`vkCmdSetCullMode`).  When
    /// `Some`, takes precedence over the pipeline's static
    /// `Tier2RasterState::cull_mode` for subsequent draws.
    cull_mode_override: Option<CullMode>,
    /// Dynamic front-face override (`vkCmdSetFrontFace`).
    /// Same precedence rule as cull_mode_override.
    front_face_override: Option<FrontFace>,
    /// Dynamic depth-test toggle (`vkCmdSetDepthTestEnable`).
    /// `Some(true)` forces the depth test on for subsequent
    /// draws (overriding the pipeline's static
    /// `Tier2DepthState::test_enable`); `Some(false)` forces
    /// it off; `None` defers to the pipeline.
    depth_test_enable_override: Option<bool>,
    /// Dynamic depth-write toggle (`vkCmdSetDepthWriteEnable`).
    /// Mirrors `depth_test_enable_override`'s precedence
    /// rule; honoured only when the depth test itself is
    /// active (matches Vulkan's interaction between the two).
    depth_write_enable_override: Option<bool>,
    /// Dynamic depth compare op (`vkCmdSetDepthCompareOp`).
    /// Takes precedence over `Tier2DepthState::compare_op`
    /// from the bound pipeline.
    depth_compare_op_override: Option<CompareOp>,
    /// Dynamic primitive topology
    /// (`vkCmdSetPrimitiveTopology`).  Takes precedence over
    /// the pipeline's static topology when set.
    topology_override: Option<PrimitiveTopology>,
    /// Dynamic rasterizer-discard toggle
    /// (`vkCmdSetRasterizerDiscardEnable`).  When `Some(true)`,
    /// subsequent draws short-circuit before vertex assembly
    /// (the daemon doesn't model transform-feedback side
    /// effects, so dropping the entire dispatch is sound).
    /// `Some(false)` forces the rasterizer back on regardless
    /// of the pipeline's static state.
    rasterizer_discard_override: Option<bool>,
    /// Dynamic depth-bounds-test toggle
    /// (`vkCmdSetDepthBoundsTestEnable`).
    bounds_test_enable_override: Option<bool>,
    /// Dynamic depth-bounds range (`vkCmdSetDepthBounds`):
    /// `(min, max)`.  Takes precedence over the pipeline-
    /// static `min_depth_bounds` / `max_depth_bounds`.
    bounds_range_override: Option<(f32, f32)>,
    /// Dynamic stencil-test toggle
    /// (`vkCmdSetStencilTestEnable`).
    stencil_test_enable_override: Option<bool>,
    /// Dynamic per-face stencil overrides applied on top of
    /// the pipeline-static `Tier2StencilState`.  Each field
    /// is `None` ⇒ defer to the pipeline; `Some` ⇒ takes
    /// precedence.  Front and back are tracked independently
    /// per Vulkan's `VkStencilFaceFlags` semantics.
    stencil_front_override: StencilFaceOverride,
    stencil_back_override:  StencilFaceOverride,
    /// Dynamic depth-bias toggle (`vkCmdSetDepthBiasEnable`).
    depth_bias_enable_override: Option<bool>,
    /// Dynamic depth-bias factors
    /// (`vkCmdSetDepthBias`): (constant, clamp, slope).
    depth_bias_override: Option<(f32, f32, f32)>,
    /// Dynamic primitive-restart toggle
    /// (`vkCmdSetPrimitiveRestartEnable`).
    primitive_restart_enable_override: Option<bool>,
    /// Latest push-constants block; tier-2 shaders consume it
    /// as their uniform area.
    push_constants: Vec<u8>,
    /// Combined-image-sampler descriptor bindings recorded by
    /// `FrameOp::BindDescriptors` for the current pass, by
    /// `(set, binding)`; binding a set replaces that set's.  Value is
    /// `(image_id, sampler_id)`.  Each fragment shader's table slots
    /// are filled from these by [`Tier2Registry::fs_image_slots`].  Consumed at dispatch_draw
    /// to build the uniforms-buffer descriptor table the
    /// runtime's `atrium_tex_sample_*` helpers read.
    bound_textures: HashMap<(u32, u32), (u32, u32)>,
    /// UNIFORM_BUFFER descriptors bound for the current pass, by
    /// `(set, binding)`: the buffer's daemon-side id and the descriptor's
    /// offset and range. Each stage gets the blocks its own code reads
    /// ([`Tier2Registry::uniform_blocks`]), one `UNIFORM_BLOCK_RANGE` apart.
    bound_uniforms: HashMap<(u32, u32), UniformDescriptor>,
    /// STORAGE_BUFFER descriptor bindings recorded by
    /// `FrameOp::BindDescriptors` for the current pass.  Keyed
    /// by binding slot; value is the buffer's daemon-side
    /// ResourceId raw.  Read at draw time to build the vertex
    /// shader's `storage_table` (an instanced VS reads
    /// `instances[gl_InstanceIndex]` from the SSBO the compute
    /// stage populated).  Pass-local — distinct from the
    /// compute-side `compute_buffer_by_binding`, which is
    /// drained per dispatch.
    bound_storage_buffers: HashMap<u32, u32>,
    /// Number of Draw / DrawIndexed records issued in this pass.
    /// Used to gate the legacy "BindPipeline alone implies a
    /// fullscreen FS fill" fallback at EndRenderPass.
    draws_in_pass: u32,
}

/// Per-pipeline raster state assembled at pipeline-create
/// time and consulted at Draw time. Defaults match the
/// implicit pre-D.6 behaviour: no depth attachment +
/// source-replace blend.
#[derive(Debug, Clone, Copy, Default)]
struct PipelineRasterState {
    depth: Option<Tier2DepthState>,
    blend: BlendState,
    cull_mode: CullMode,
    front_face: FrontFace,
    topology: PrimitiveTopology,
    /// Mirror of `Tier2RasterState::rasterizer_discard`.
    /// When true, the draw short-circuits before vertex
    /// assembly unless the cmdbuf re-enabled the rasterizer
    /// dynamically.
    rasterizer_discard: bool,
    /// Pipeline-static stencil per-face state, already
    /// converted to the daemon's `StencilState` shape.
    /// `None` ⇒ the pipeline omitted the depth-stencil
    /// block entirely; a dynamic `vkCmdSetStencilTestEnable`
    /// can't conjure ops out of nothing, so the test stays
    /// off.  Stored independently of `stencil_test_enable`
    /// because apps commonly bake the ops + masks into the
    /// pipeline and toggle the enable dynamically.
    stencil: Option<StencilState>,
    /// Pipeline-static `stencilTestEnable`.  The dynamic
    /// `vkCmdSetStencilTestEnable` overrides this.
    stencil_test_enable: bool,
    /// Pipeline-static depth-bias.
    depth_bias_enable: bool,
    depth_bias_constant_factor: f32,
    depth_bias_clamp: f32,
    depth_bias_slope_factor: f32,
    /// Pipeline-static `primitiveRestartEnable` from
    /// `VkPipelineInputAssemblyStateCreateInfo`.  Honoured
    /// only with TriangleStrip topology in v1.
    primitive_restart_enable: bool,
}

/// Partial per-face stencil override.  Each field comes from
/// a different dynamic-state setter (`vkCmdSetStencilOp` /
/// `vkCmdSetStencilCompareMask` / `vkCmdSetStencilWriteMask`
/// / `vkCmdSetStencilReference`) and can be set independently;
/// any `None` falls back to the pipeline-static value.
#[derive(Debug, Clone, Copy, Default)]
struct StencilFaceOverride {
    /// `vkCmdSetStencilOp`: (fail, pass, depth_fail, compare).
    ops: Option<(StencilOp, StencilOp, StencilOp, CompareOp)>,
    /// `vkCmdSetStencilCompareMask`.
    compare_mask: Option<u8>,
    /// `vkCmdSetStencilWriteMask`.
    write_mask: Option<u8>,
    /// `vkCmdSetStencilReference`.
    reference: Option<u8>,
}

impl StencilFaceOverride {
    /// Merge this partial override on top of a pipeline-static
    /// face state, producing the effective per-draw face state.
    fn apply(&self, base: StencilFaceState) -> StencilFaceState {
        let (fail_op, pass_op, depth_fail_op, compare_op) =
            self.ops.unwrap_or((
                base.fail_op, base.pass_op, base.depth_fail_op, base.compare_op,
            ));
        StencilFaceState {
            fail_op, pass_op, depth_fail_op, compare_op,
            compare_mask: self.compare_mask.unwrap_or(base.compare_mask),
            write_mask:   self.write_mask.unwrap_or(base.write_mask),
            reference:    self.reference.unwrap_or(base.reference),
        }
    }
}

/// Daemon-local primitive topology.  Only the two triangle
/// modes are wired today; `Other` is accepted on the wire
/// (so the daemon doesn't reject a pipeline that declares,
/// say, LineList) and falls back to TriangleList rasterization
/// without explicit failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PrimitiveTopology {
    /// Independent triangles (default).
    #[default]
    TriangleList,
    /// Triangle strip; consecutive triangles share an edge.
    TriangleStrip,
    /// Point list: one 1x1 fragment per vertex.
    PointList,
    /// Line list: 1px DDA segment per vertex pair.
    LineList,
    /// Line strip: connected polyline (segment i = vert i,i+1).
    LineStrip,
    /// Triangle fan: triangle i = (0, i+1, i+2).
    TriangleFan,
    /// Reserved / unimplemented; rasterizes as TriangleList.
    Other,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // fields consumed by D.4+ vertex layout path
struct BoundVertexBuffer {
    buffer_raw: u32,
    offset: u64,
}

#[derive(Debug, Clone, Copy)]
struct BoundIndexBuffer {
    buffer_raw: u32,
    offset: u64,
    index_type: IndexType,
}

/// Per-image RGBA8 storage owned by the backend.
/// Map a Vulkan colour `VkFormat` (numeric) to the runtime
/// sampling [`atrium_spv_runtime::TexFormat`].
///
/// The daemon stores every colour texel as 4 bytes, so only
/// the 4-byte formats are interpreted faithfully today: RGBA8
/// (the storage order), BGRA8 (R/B swapped at sample), and the
/// sRGB variants of both (EOTF applied at sample).  Narrow
/// formats (R8/RG8) would need 1-/2-byte storage + matching
/// stride, which is a separate arc -- they (and anything
/// unrecognised) fall back to `Rgba8Unorm`.
fn vk_format_to_tex_format(vk_format: u32) -> atrium_spv_runtime::TexFormat {
    use atrium_spv_runtime::TexFormat as T;
    match vk_format {
        9  => T::R8Unorm,    // VK_FORMAT_R8_UNORM
        16 => T::Rg8Unorm,   // VK_FORMAT_R8G8_UNORM
        37 => T::Rgba8Unorm, // VK_FORMAT_R8G8B8A8_UNORM
        43 => T::Rgba8Srgb,  // VK_FORMAT_R8G8B8A8_SRGB
        44 => T::Bgra8Unorm, // VK_FORMAT_B8G8R8A8_UNORM
        50 => T::Bgra8Srgb,  // VK_FORMAT_B8G8R8A8_SRGB
        100 => T::R32Float,     // VK_FORMAT_R32_SFLOAT
        109 => T::Rgba32Float,  // VK_FORMAT_R32G32B32A32_SFLOAT
        _  => T::Rgba8Unorm,
    }
}

/// True when a stored `tex_format` (the `TexFormat as u32` an image
/// carries) is a BGRA-order family member, so a colour attachment of
/// this format needs the FS's RGBA output R/B-swapped on store.
fn is_bgra_tex_format(tex_format: u32) -> bool {
    use atrium_spv_runtime::TexFormat as T;
    tex_format == T::Bgra8Unorm as u32 || tex_format == T::Bgra8Srgb as u32
}

/// Convert a clear colour byte quadruple from RGBA wire order to the
/// target attachment's storage byte order (swapping R/B for BGRA targets).
fn clear_bytes_for_format(tex_format: u32, rgba: [u8; 4]) -> [u8; 4] {
    if is_bgra_tex_format(tex_format) {
        [rgba[2], rgba[1], rgba[0], rgba[3]]
    } else {
        rgba
    }
}

/// True when a stored `tex_format` is an sRGB colour format
/// (`VK_FORMAT_R8G8B8A8_SRGB` / `VK_FORMAT_B8G8R8A8_SRGB`), so linear shader
/// outputs are sRGB-encoded on store and blended in linear RGB.
fn is_srgb_tex_format(tex_format: u32) -> bool {
    use atrium_spv_runtime::TexFormat as T;
    tex_format == T::Rgba8Srgb as u32 || tex_format == T::Bgra8Srgb as u32
}

/// Bytes per texel for a colour `VkFormat`'s native storage:
/// 1 for R8, 2 for RG8, 4 for the RGBA/BGRA family.  Narrow
/// formats are stored natively (not expanded), so the image's
/// `pixels` buffer + every `TexDesc::stride_bytes` derived from
/// it scale by this.
fn vk_format_bytes_per_texel(vk_format: u32) -> usize {
    match vk_format {
        9  => 1, // R8
        16 => 2, // RG8
        101 => 8,  // RG32_UINT
        109 => 16, // RGBA32_SFLOAT
        _  => 4, // RGBA8 / BGRA8 / sRGB / R32_UINT / R32_SFLOAT
    }
}

/// How a colour attachment stores what the fragment shader writes.
/// `Unorm8`, `Srgb8`, `Bgra8` and `Bgra8Srgb` are the 4-byte RGBA/BGRA
/// family the rasterizer was built around (quantised and blended; the
/// sRGB ones encoded on store and decoded to blend, the BGRA ones with
/// red and blue swapped), for any attachment slot; the 32-bit kinds keep the
/// shader's words exactly (`CAPS_WIDE_COLOR_TARGETS`): floats are stored
/// as written and blended in f32, integers are the output's bits and are
/// never blended. `None` is a pass with no colour attachment (depth only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TargetKind {
    #[default]
    Unorm8,
    Srgb8,
    Bgra8,
    Bgra8Srgb,
    F32x1,
    F32x4,
    U32x1,
    U32x2,
    None,
}

impl TargetKind {
    pub(crate) fn of_vk_format(vk_format: u32) -> Self {
        match vk_format {
            98 | 99 => TargetKind::U32x1, // R32_UINT / R32_SINT
            100 => TargetKind::F32x1,
            101 | 102 => TargetKind::U32x2, // RG32_UINT / RG32_SINT
            109 => TargetKind::F32x4,
            _ => {
                let tex = vk_format_to_tex_format(vk_format) as u32;
                match (is_srgb_tex_format(tex), is_bgra_tex_format(tex)) {
                    (false, false) => TargetKind::Unorm8,
                    (true, false) => TargetKind::Srgb8,
                    (false, true) => TargetKind::Bgra8,
                    (true, true) => TargetKind::Bgra8Srgb,
                }
            }
        }
    }

    /// One of the 4-byte, 8-bit-per-channel kinds.
    pub(crate) fn is_8bit(self) -> bool {
        matches!(self, TargetKind::Unorm8 | TargetKind::Srgb8
            | TargetKind::Bgra8 | TargetKind::Bgra8Srgb)
    }

    /// Stored sRGB-encoded (decoded to blend).
    pub(crate) fn srgb(self) -> bool {
        matches!(self, TargetKind::Srgb8 | TargetKind::Bgra8Srgb)
    }

    /// Stored with red and blue swapped.
    pub(crate) fn bgra(self) -> bool {
        matches!(self, TargetKind::Bgra8 | TargetKind::Bgra8Srgb)
    }

    /// Bytes one texel of this kind occupies.
    pub(crate) fn bytes(self) -> usize {
        match self {
            TargetKind::Unorm8 | TargetKind::Srgb8 | TargetKind::Bgra8
            | TargetKind::Bgra8Srgb | TargetKind::F32x1 | TargetKind::U32x1 => 4,
            TargetKind::U32x2 => 8,
            TargetKind::F32x4 => 16,
            TargetKind::None => 0,
        }
    }

    /// One of the 32-bit-per-channel kinds the fast paths don't handle.
    pub(crate) fn is_wide(self) -> bool {
        !self.is_8bit()
    }

    /// A texel of this kind holding the raw `VkClearValue` words, or
    /// `None` for `Unorm8` (whose clear is encoded from floats).
    fn clear_texel(self, words: [u32; 4]) -> Option<Vec<u8>> {
        let n = match self {
            TargetKind::F32x1 | TargetKind::U32x1 => 1,
            TargetKind::U32x2 => 2,
            TargetKind::F32x4 => 4,
            TargetKind::Unorm8 | TargetKind::Srgb8 | TargetKind::Bgra8
            | TargetKind::Bgra8Srgb | TargetKind::None => return None,
        };
        Some(words[..n].iter().flat_map(|w| w.to_le_bytes()).collect())
    }
}

struct ImageStorage {
    width: u32,
    height: u32,
    /// Base-level (mip 0) pixels.  For layered images
    /// (`array_layers > 1`, e.g. cubemaps + 2D arrays) the
    /// layers are stored contiguously layer-major:
    /// `pixels[layer * width * height * 4 ..]`.  `slice_bytes`
    /// (= width * height * 4) is the per-layer stride.
    pixels: Vec<u8>,
    /// Array layer count (1 = plain 2D, 6 = cubemap, N = 2D
    /// array).  `pixels.len() == width * height * 4 *
    /// array_layers`.
    array_layers: u32,
    /// Mip levels 1..N (level 0 lives in `pixels` directly).
    /// Allocated lazily on the first `CopyBufToImg` that
    /// targets `mipLevel > 0`.  Each entry stores its own
    /// (width, height) since mip dimensions are
    /// `max(1, base >> level)`.  v1 only carries mips for
    /// the base array layer.
    mip_levels: Vec<MipLevel>,
    /// Runtime sampling format (`atrium_spv_runtime::TexFormat`
    /// as u32), mapped from the image's VkFormat at creation.
    /// For 4-byte formats this only changes how the runtime
    /// sampler *interprets* the texels (e.g. BGRA swaps R/B vs
    /// RGBA, sRGB applies the EOTF).  For narrow formats (R8/RG8)
    /// the storage itself is narrower -- see `bytes_per_texel`.
    /// Defaults to `Rgba8Unorm` until `set_image_format`.
    tex_format: u32,
    /// Bytes per texel of this image's native storage (1 for R8,
    /// 2 for RG8, 4 otherwise).  `pixels.len() == width * height
    /// * bytes_per_texel * array_layers`, and every `TexDesc`
    /// stride derived from it is `width * bytes_per_texel`.
    bytes_per_texel: usize,
    /// How the rasterizer writes this image as a colour attachment.
    kind: TargetKind,
}

/// One stored mip level beyond the base.  Level index =
/// position in `ImageStorage::mip_levels` + 1.
struct MipLevel {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Per-image depth (`D32_SFLOAT`-equivalent) storage.  One
/// `f32` per pixel.  Persists across draws and across
/// render passes -- the only reset point is an explicit
/// `BindDepthAttachment` whose `clear_value` re-fills the
/// buffer, and only the first time per pass.
#[allow(dead_code)] // width / height are debug-only for now
struct DepthImageStorage {
    width: u32,
    height: u32,
    pixels: Vec<f32>,
}

/// Per-buffer byte storage owned by the backend. `size` is the
/// declared capacity from `OP_GPU_BUFFER_CREATE`; `bytes` is
/// pre-zeroed to that size so partial writes via
/// `OP_GPU_BUFFER_WRITE` land at the right offsets without
/// needing growth.
struct BufferStorage {
    size: u64,
    bytes: Vec<u8>,
}

/// `VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER`.  Bound by
/// `vkCmdBindDescriptorSets` when a shader declares a
/// `sampler2D` / `texture2D + sampler` binding.  At dispatch
/// time the daemon resolves these to runtime `TexDesc` +
/// `SamplerDesc` pairs and writes them into the uniforms
/// buffer at the offsets `atrium_tex_sample_2d` (and its
/// siblings) expect.
const DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
/// `VK_DESCRIPTOR_TYPE_STORAGE_IMAGE`.
const DESCRIPTOR_TYPE_STORAGE_IMAGE: u32 = 3;
/// `VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER`.  Bound by
/// `vkCmdBindDescriptorSets` when a shader declares a
/// `layout(set=N, binding=M) uniform Block { ... }`.  At
/// dispatch time the daemon copies the buffer's bytes into
/// the uniforms scratch at offset 0; the backend resolves
/// `StorageClass::Uniform` to `params[1]` and OpAccessChain
/// adds member offsets within the Block.  v1 only honours
/// the first UBO binding (no co-existence with texture
/// descriptors yet -- both want the prefix of the same
/// uniforms buffer).
const DESCRIPTOR_TYPE_UNIFORM_BUFFER: u32 = 6;
/// `VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC`: a uniform buffer whose
/// offset the ICD has already moved by the bind's dynamic offset.
const DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC: u32 = 8;
/// `VK_DESCRIPTOR_TYPE_STORAGE_BUFFER`.  The SSBO descriptor
/// type a compute shader's `layout(binding=N) buffer { ... }`
/// resolves to.
const DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;

/// Bytes per descriptor write in a `FrameOp::BindDescriptors`
/// body.  The ICD's `vkCmdBindDescriptorSets` emits, per
/// write, `{ binding u32, type u32, buffer_id u32,
/// image_id u32, sampler_id u32, offset u64, range u64 }` =
/// 5×4 + 2×8 = 36 bytes.  (The ICD's own comment says "32 B"
/// -- that is stale; the real layout is 36.)
const BIND_DESCRIPTORS_WRITE_BYTES: usize = 36;
// The parsers read up to the range field at bytes 28..36 of a write, and
// the frame's own decoder checks a body against this size.
const _: () = assert!(BIND_DESCRIPTORS_WRITE_BYTES >= 36
    && BIND_DESCRIPTORS_WRITE_BYTES == aqueduct_gpu::frame::DescriptorWrite::SIZE);

const MAX_TIER2_COMPUTE_INVOCATIONS: u64 = 1 << 24;

/// Compute total compute invocations with overflow checking against `MAX_TIER2_COMPUTE_INVOCATIONS`.
fn checked_compute_invocations(
    gx: u32,
    gy: u32,
    gz: u32,
    lx: u32,
    ly: u32,
    lz: u32,
) -> Result<u64, &'static str> {
    if lx == 0 || ly == 0 || lz == 0 {
        return Err("zero local workgroup dimension");
    }
    let workgroups = (gx as u64)
        .checked_mul(gy as u64)
        .and_then(|v| v.checked_mul(gz as u64))
        .ok_or("workgroup count overflow")?;
    let local_lanes = (lx as u64)
        .checked_mul(ly as u64)
        .and_then(|v| v.checked_mul(lz as u64))
        .ok_or("local lane count overflow")?;
    let total = workgroups
        .checked_mul(local_lanes)
        .ok_or("invocation count overflow")?;
    if total > MAX_TIER2_COMPUTE_INVOCATIONS {
        return Err("invocation count exceeds bring-up cap");
    }
    Ok(total)
}

/// Maximum descriptor binding slot accepted by Tier-2 dispatchers so a
/// hostile guest cannot force huge descriptor-table allocations.
const MAX_TIER2_DESCRIPTOR_BINDINGS: u32 = 1024;

/// Fallback 1x1 zeroed RGBA8 texel storage used when a descriptor references
/// an unknown or empty image so `TexDesc.data` is never null.
static ZERO_TEXEL_RGBA8: [u8; 16] = [0; 16];

/// Parse a `FrameOp::BindDescriptors` body and return the
/// `(binding, image_id)` pairs whose descriptor type is
/// `STORAGE_IMAGE`.  Body layout: an 8-byte header
/// `{ set_index u32, write_count u32 }` followed by
/// `write_count` 36-byte writes (see
/// `BIND_DESCRIPTORS_WRITE_BYTES`).  Non-storage-image
/// writes (SSBOs, samplers, UBOs), writes with a zero
/// image id, and out-of-range bindings are skipped.
fn parse_bind_descriptors_storage_images(body: &[u8]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    if body.len() < 8 { return out; }
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes(body[o..o + 4].try_into().unwrap())
    };
    let write_count = u32_at(4) as usize;
    for w in 0..write_count {
        let off = 8 + w * BIND_DESCRIPTORS_WRITE_BYTES;
        if off + BIND_DESCRIPTORS_WRITE_BYTES > body.len() { break; }
        let binding  = u32_at(off);
        let dtype    = u32_at(off + 4);
        let image_id = u32_at(off + 12);
        if dtype == DESCRIPTOR_TYPE_STORAGE_IMAGE
            && image_id != 0
            && binding < MAX_TIER2_DESCRIPTOR_BINDINGS
        {
            out.push((binding, image_id));
        }
    }
    out
}

/// Parse a `FrameOp::BindDescriptors` body and return
/// `(binding, image_id, sampler_id)` triples whose
/// descriptor type is `COMBINED_IMAGE_SAMPLER`.  Same body
/// layout as `parse_bind_descriptors_storage_images`; both
/// `image_id` (at off+12) and `sampler_id` (at off+16) get
/// read out.  Triples with either id zero or out-of-range bindings
/// are skipped.
fn parse_bind_descriptors_combined_image_samplers(
    body: &[u8],
) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    if body.len() < 8 { return out; }
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes(body[o..o + 4].try_into().unwrap())
    };
    let write_count = u32_at(4) as usize;
    for w in 0..write_count {
        let off = 8 + w * BIND_DESCRIPTORS_WRITE_BYTES;
        if off + BIND_DESCRIPTORS_WRITE_BYTES > body.len() { break; }
        let binding    = u32_at(off);
        let dtype      = u32_at(off + 4);
        let image_id   = u32_at(off + 12);
        let sampler_id = u32_at(off + 16);
        if dtype == DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER
            && image_id != 0 && sampler_id != 0
            && binding < MAX_TIER2_DESCRIPTOR_BINDINGS
        {
            out.push((binding, image_id, sampler_id));
        }
    }
    out
}

/// Parse a `FrameOp::BindDescriptors` body and return the
/// `(binding, buffer_id)` pairs whose descriptor type is
/// `UNIFORM_BUFFER`.  Same body layout as the other
/// `parse_bind_descriptors_*` helpers; we just filter on the
/// UBO type code (6) instead.
fn parse_bind_descriptors_uniform_buffers(body: &[u8]) -> Vec<(u32, UniformDescriptor)> {
    let mut out = Vec::new();
    if body.len() < 8 { return out; }
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes(body[o..o + 4].try_into().unwrap())
    };
    let u64_at = |o: usize| -> u64 {
        u64::from_le_bytes(body[o..o + 8].try_into().unwrap())
    };
    let write_count = u32_at(4) as usize;
    for w in 0..write_count {
        let off = 8 + w * BIND_DESCRIPTORS_WRITE_BYTES;
        if off + BIND_DESCRIPTORS_WRITE_BYTES > body.len() { break; }
        let binding   = u32_at(off);
        let dtype     = u32_at(off + 4);
        let buffer_id = u32_at(off + 8);
        if matches!(dtype, DESCRIPTOR_TYPE_UNIFORM_BUFFER | DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC)
            && buffer_id != 0
        {
            out.push((binding, UniformDescriptor {
                buffer_id, offset: u64_at(off + 20), range: u64_at(off + 28),
            }));
        }
    }
    out
}

/// A bound UNIFORM_BUFFER descriptor: `range` bytes of buffer `buffer_id`
/// from `offset` (`VK_WHOLE_SIZE` = to its end), with any dynamic offset
/// already added by the ICD.
#[derive(Clone, Copy, Debug)]
struct UniformDescriptor {
    buffer_id: u32,
    offset: u64,
    range: u64,
}

/// Parse a `FrameOp::BindDescriptors` body and return the
/// `(binding, buffer_id)` pairs whose descriptor type is
/// `STORAGE_BUFFER`.  Same body layout as
/// `parse_bind_descriptors_storage_images`; the only
/// difference is which descriptor-type code we filter on +
/// which u32 in the write record we read out.
fn parse_bind_descriptors_storage_buffers(body: &[u8]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    if body.len() < 8 { return out; }
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes(body[o..o + 4].try_into().unwrap())
    };
    let write_count = u32_at(4) as usize;
    for w in 0..write_count {
        let off = 8 + w * BIND_DESCRIPTORS_WRITE_BYTES;
        if off + BIND_DESCRIPTORS_WRITE_BYTES > body.len() { break; }
        let binding   = u32_at(off);
        let dtype     = u32_at(off + 4);
        let buffer_id = u32_at(off + 8);
        if dtype == DESCRIPTOR_TYPE_STORAGE_BUFFER && buffer_id != 0 {
            out.push((binding, buffer_id));
        }
    }
    out
}

impl Tier2Backend {
    /// Construct a fresh Tier2Backend backed by the given
    /// registry. The registry can be shared across
    /// backends; image storage is per-backend.
    pub fn new(registry: Arc<Tier2Registry>) -> Self {
        Self {
            registry,
            images: Mutex::new(HashMap::new()),
            depth_images: Mutex::new(HashMap::new()),
            samplers: Mutex::new(HashMap::new()),
            depth_clear_cleared: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipeline_shaders: Mutex::new(HashMap::new()),
            pipeline_vs_shaders: Mutex::new(HashMap::new()),
            pipeline_layouts: Mutex::new(HashMap::new()),
            pipeline_raster: Mutex::new(HashMap::new()),
            pipeline_blend_extra: Mutex::new(HashMap::new()),
            pipeline_vs_varying_bytes: Mutex::new(HashMap::new()),
            pipeline_fs_implicit_lod: Mutex::new(HashMap::new()),
            pipeline_sample_count: Mutex::new(HashMap::new()),
            pipeline_fs_derivatives: Mutex::new(HashMap::new()),
            pipeline_fs_writes_depth: Mutex::new(HashMap::new()),
            pipeline_compute: Mutex::new(HashMap::new()),
            cs_invocations: AtomicU64::new(0),
            last_compute_output: Mutex::new(None),
            last_compute_outputs_by_binding: Mutex::new(Vec::new()),
            compute_input_by_binding: Mutex::new(HashMap::new()),
            compute_image_by_binding: Mutex::new(HashMap::new()),
            compute_buffer_by_binding: Mutex::new(HashMap::new()),
            compute_output_capacity: std::sync::atomic::AtomicUsize::new(4096),
            last_assembled_vertices: Mutex::new(None),
            presented_frames: Mutex::new(HashMap::new()),
            present_callback: Mutex::new(None),
            submissions: AtomicU64::new(0),
            presents:    AtomicU64::new(0),
            draws_executed: AtomicU64::new(0),
            draws_skipped:  AtomicU64::new(0),
        }
    }

    /// Cumulative count of Draw / DrawIndexed records executed
    /// against a Tier-2-bound pipeline by the frame walker.
    pub fn draw_count(&self) -> u64 {
        self.draws_executed.load(Ordering::Relaxed)
    }

    /// Cumulative count of Draw / DrawIndexed records the
    /// walker decoded but skipped because no Tier-2 pipeline
    /// was bound.
    pub fn draws_skipped(&self) -> u64 {
        self.draws_skipped.load(Ordering::Relaxed)
    }

    /// Read back a buffer's bytes (clone). Returns `None` if
    /// the buffer isn't registered. Used by tests + by the
    /// D.3 draw-walker to source vertex / index data.
    pub fn read_buffer_bytes(&self, buffer_id: ResourceId) -> Option<Vec<u8>> {
        let buffers = self.buffers.lock().unwrap();
        buffers.get(&buffer_id.raw()).map(|b| b.bytes.clone())
    }

    /// Snapshot of every registered buffer's (id, bytes).
    /// Convenience for integration tests that don't know the
    /// guest's pre-allocated ResourceId up front (the ICD
    /// path allocates buffer IDs on the daemon side).
    pub fn all_buffer_bytes(&self) -> Vec<(ResourceId, Vec<u8>)> {
        self.buffers.lock().unwrap().iter()
            .map(|(raw, b)| (ResourceId(*raw), b.bytes.clone()))
            .collect()
    }

    /// Associate a pipeline ResourceId with a Tier-2
    /// fragment shader. When `submit_frame` later sees a
    /// `BindPipeline` of this id followed by a draw, it
    /// fires `run_fragment_shader_into` for the active
    /// renderpass's target image.
    pub fn bind_pipeline(
        &self,
        pipeline_id: ResourceId,
        shader_id: Tier2ShaderId,
    ) {
        self.pipeline_shaders.lock().unwrap()
            .insert(pipeline_id.raw(), shader_id);
    }

    /// Whether `pipeline_id` currently has a bound Tier-2 fragment shader.
    pub fn has_pipeline_shader(&self, pipeline_id: ResourceId) -> bool {
        self.pipeline_shaders.lock().unwrap()
            .contains_key(&pipeline_id.raw())
    }

    /// Associate a pipeline ResourceId with its Tier-2 vertex
    /// shader. The frame-walker uses both the VS + FS bindings
    /// when dispatching a `Draw` against `fill_image_triangle`.
    pub fn bind_pipeline_vs(
        &self,
        pipeline_id: ResourceId,
        shader_id: Tier2ShaderId,
    ) {
        self.pipeline_vs_shaders.lock().unwrap()
            .insert(pipeline_id.raw(), shader_id);
        // Derive the per-vertex varying stride from the compiled VS itself
        // (authoritative) rather than trusting a client-supplied count.
        // Sizing `in_varyings` from the shader is what keeps an FS that reads
        // a varying off the null-`in_varyings` path (a guest that drew with a
        // varying VS but no/!wrong state blob used to fault the daemon here).
        if let Some(bytes) = self.registry.vs_varying_bytes(shader_id) {
            self.pipeline_vs_varying_bytes.lock().unwrap()
                .insert(pipeline_id.raw(), bytes);
        }
    }

    /// How many `submit_frame` calls have arrived. Useful
    /// for tests + diagnostics.
    pub fn submission_count(&self) -> u64 {
        self.submissions.load(Ordering::Relaxed)
    }

    /// How many `present` calls have arrived.
    pub fn present_count(&self) -> u64 {
        self.presents.load(Ordering::Relaxed)
    }

    /// Run a compiled fragment shader once per pixel of
    /// `image_id`, writing the result into the backend's
    /// image storage. The shader id and image must both
    /// have been registered (via `Tier2Registry::register`
    /// and `Backend::image_created` respectively).
    pub fn run_fragment_shader_into(
        &self,
        image_id: ResourceId,
        shader_id: Tier2ShaderId,
        push_constants: &[u8],
        uniforms: &[u8],
    ) -> Result<(), Tier2ExecError> {
        let mut images = self.images.lock().unwrap();
        let img = images.get_mut(&(image_id.raw() as u64))
            .ok_or(Tier2ExecError::UnknownShader(shader_id))?;
        self.registry.fill_image_fragment(
            shader_id,
            push_constants, uniforms,
            img.width, img.height,
            &mut img.pixels,
        )
    }

    /// Associate a pipeline ResourceId with a vertex-input
    /// layout (mirrors `bind_pipeline` but for geometry state).
    pub fn bind_layout(&self, pipeline_id: ResourceId, layout: VertexInputState) {
        self.pipeline_layouts.lock().unwrap()
            .insert(pipeline_id.raw(), layout);
    }

    /// Associate a pipeline with its depth + blend raster
    /// state. Either field is `None` to keep the default
    /// (no depth attachment / source-replace blending).
    pub fn bind_raster_state(
        &self,
        pipeline_id: ResourceId,
        depth: Option<Tier2DepthState>,
        blend: Option<WireBlendState>,
        blend_extra: &[WireBlendState],
        raster: Option<aqueduct_gpu::Tier2RasterState>,
        topology: aqueduct_gpu::Tier2PrimitiveTopology,
        stencil: Option<aqueduct_gpu::Tier2StencilState>,
        primitive_restart_enable: bool,
    ) {
        let blend = blend.map(convert_blend_state).unwrap_or_default();
        // Per-attachment blend for MRT attachments 1..N.
        if !blend_extra.is_empty() {
            let converted: Vec<BlendState> = blend_extra.iter()
                .map(|b| convert_blend_state(*b)).collect();
            self.pipeline_blend_extra.lock().unwrap()
                .insert(pipeline_id.raw(), converted);
        }
        let (cull_mode, front_face, rasterizer_discard,
             depth_bias_enable, depth_bias_constant_factor,
             depth_bias_clamp, depth_bias_slope_factor) = match raster {
            Some(r) => (
                match r.cull_mode {
                    aqueduct_gpu::Tier2CullMode::None         => CullMode::None,
                    aqueduct_gpu::Tier2CullMode::Front        => CullMode::Front,
                    aqueduct_gpu::Tier2CullMode::Back         => CullMode::Back,
                    aqueduct_gpu::Tier2CullMode::FrontAndBack => CullMode::FrontAndBack,
                },
                match r.front_face {
                    aqueduct_gpu::Tier2FrontFace::CounterClockwise => FrontFace::CounterClockwise,
                    aqueduct_gpu::Tier2FrontFace::Clockwise        => FrontFace::Clockwise,
                },
                r.rasterizer_discard,
                r.depth_bias_enable,
                r.depth_bias_constant_factor,
                r.depth_bias_clamp,
                r.depth_bias_slope_factor,
            ),
            None => (CullMode::None, FrontFace::CounterClockwise, false,
                     false, 0.0, 0.0, 0.0),
        };
        let topology = match topology {
            aqueduct_gpu::Tier2PrimitiveTopology::TriangleList  => PrimitiveTopology::TriangleList,
            aqueduct_gpu::Tier2PrimitiveTopology::TriangleStrip => PrimitiveTopology::TriangleStrip,
            aqueduct_gpu::Tier2PrimitiveTopology::PointList     => PrimitiveTopology::PointList,
            aqueduct_gpu::Tier2PrimitiveTopology::LineList      => PrimitiveTopology::LineList,
            aqueduct_gpu::Tier2PrimitiveTopology::LineStrip     => PrimitiveTopology::LineStrip,
            aqueduct_gpu::Tier2PrimitiveTopology::TriangleFan   => PrimitiveTopology::TriangleFan,
            aqueduct_gpu::Tier2PrimitiveTopology::Other         => PrimitiveTopology::Other,
        };
        // Stencil conversion from wire to daemon-local types.
        // We always store the front/back state when the
        // pipeline supplied them, even if test_enable=false
        // -- a dynamic `vkCmdSetStencilTestEnable(true)` then
        // turns the test on without re-binding a pipeline.
        let (stencil_state, stencil_test_enable) = match stencil {
            Some(s) => (
                Some(StencilState {
                    front: convert_stencil_face(s.front),
                    back:  convert_stencil_face(s.back),
                }),
                s.test_enable,
            ),
            None => (None, false),
        };
        self.pipeline_raster.lock().unwrap().insert(
            pipeline_id.raw(),
            PipelineRasterState {
                depth, blend, cull_mode, front_face, topology, rasterizer_discard,
                stencil: stencil_state,
                stencil_test_enable,
                depth_bias_enable, depth_bias_constant_factor,
                depth_bias_clamp,  depth_bias_slope_factor,
                primitive_restart_enable,
            },
        );
    }

    /// Snapshot of the per-vertex bytes the most recent Draw
    /// assembled. `None` if no Draw has dispatched yet (or the
    /// last Draw was rejected before assembly).
    pub fn last_assembled_vertices(&self) -> Option<AssembledVertices> {
        self.last_assembled_vertices.lock().unwrap().clone()
    }

    /// Tier-2 vertex shader currently bound to `pipeline_id`,
    /// or `None` if no VS has been bound.
    pub fn pipeline_vs_shader(&self, pipeline_id: ResourceId) -> Option<Tier2ShaderId> {
        self.pipeline_vs_shaders.lock().unwrap()
            .get(&pipeline_id.raw()).copied()
    }

    /// Tier-2 fragment shader currently bound to `pipeline_id`.
    pub fn pipeline_fs_shader(&self, pipeline_id: ResourceId) -> Option<Tier2ShaderId> {
        self.pipeline_shaders.lock().unwrap()
            .get(&pipeline_id.raw()).copied()
    }

    /// True if a vertex-input layout has been registered for
    /// the given pipeline.
    pub fn pipeline_has_layout(&self, pipeline_id: ResourceId) -> bool {
        self.pipeline_layouts.lock().unwrap()
            .contains_key(&pipeline_id.raw())
    }

    /// Vertex-input layout currently bound to `pipeline_id`,
    /// cloned for inspection. `None` if no layout has been
    /// bound to this pipeline.
    pub fn pipeline_layout(&self, pipeline_id: ResourceId) -> Option<VertexInputState> {
        self.pipeline_layouts.lock().unwrap()
            .get(&pipeline_id.raw()).cloned()
    }

    /// Associate a pipeline with its Tier-2 compute shader +
    /// workgroup local-size state.
    pub fn bind_compute_pipeline(
        &self,
        pipeline_id: ResourceId,
        shader_id: Tier2ShaderId,
        compute_state: Tier2ComputeStateBlob,
    ) {
        self.pipeline_compute.lock().unwrap()
            .insert(pipeline_id.raw(), (shader_id, compute_state));
    }

    /// Look up a pipeline's compute binding, if any.
    pub fn pipeline_compute(&self, pipeline_id: ResourceId)
        -> Option<(Tier2ShaderId, Tier2ComputeStateBlob)>
    {
        self.pipeline_compute.lock().unwrap()
            .get(&pipeline_id.raw()).cloned()
    }

    /// Cumulative count of `cs_main` invocations driven by
    /// the frame-walker's Dispatch handler.  Sums to
    /// groupCount[xyz] * local_size[xyz] across the dispatch's
    /// lifetime.
    pub fn cs_invocation_count(&self) -> u64 {
        self.cs_invocations.load(Ordering::Relaxed)
    }

    /// Snapshot of the per-dispatch output buffer the most
    /// recent `dispatch_compute` filled (cloned).  Shaders
    /// write into this buffer via SSBOs (the `StorageBuffer`
    /// SPIR-V storage class); the backend dispatcher zeroes
    /// it before each dispatch.  Default capacity 4096 bytes;
    /// override via [`Tier2Backend::set_compute_output_capacity`].
    pub fn compute_output_bytes(&self) -> Option<Vec<u8>> {
        self.last_compute_output.lock().unwrap().clone()
    }

    /// Snapshot of the per-binding output buffer for binding
    /// `b` from the most recent multi-binding dispatch.
    /// Returns `None` if the last dispatch was single-binding
    /// (use [`Tier2Backend::compute_output_bytes`] for that)
    /// or if `b` is out of range.
    pub fn compute_output_bytes_for_binding(&self, b: u32) -> Option<Vec<u8>> {
        let g = self.last_compute_outputs_by_binding.lock().unwrap();
        g.get(b as usize).cloned()
    }

    /// Stash bytes the next dispatch should pre-fill into
    /// binding `b`'s output buffer before invoking
    /// `cs_main`.  Multiple calls accumulate (one per
    /// binding); the stash is *consumed* by the next
    /// dispatch (cleared so a follow-up dispatch starts
    /// from zero again).
    ///
    /// `bytes.len()` may be less than the dispatch capacity;
    /// the remainder stays zero.  Bytes past the dispatch
    /// capacity are silently truncated.
    pub fn set_compute_input_for_binding(&self, b: u32, bytes: Vec<u8>) {
        self.compute_input_by_binding.lock().unwrap().insert(b, bytes);
    }

    /// Bind a storage image (a previously `image_created`
    /// resource) to compute descriptor binding `b` for the
    /// next dispatch.  The dispatcher builds an `ImageDesc`
    /// table from these bindings and passes its base in the
    /// X0 cs_main slot, so `OpImageRead` / `OpImageWrite` in
    /// the shader reach the image's pixel storage.  Consumed
    /// (drained) per dispatch.
    pub fn bind_compute_storage_image(&self, b: u32, image_id: ResourceId) {
        if b >= MAX_TIER2_DESCRIPTOR_BINDINGS {
            log::warn!("bind_compute_storage_image: binding {b} exceeds cap {MAX_TIER2_DESCRIPTOR_BINDINGS}; ignoring");
            return;
        }
        self.compute_image_by_binding.lock().unwrap()
            .insert(b, image_id.raw() as u64);
    }

    /// Set the per-dispatch output-buffer capacity (bytes).
    /// Applied to subsequent dispatches; in-flight ones keep
    /// the prior size.
    pub fn set_compute_output_capacity(&self, capacity: usize) {
        self.compute_output_capacity.store(capacity, Ordering::Relaxed);
    }

    /// Most recent presented frame for a given Fresco
    /// surface_id (typically a window-id). `None` if nothing
    /// has been presented to that surface in this session.
    pub fn last_presented_frame(&self, surface_id: u64) -> Option<PresentedFrame> {
        self.presented_frames.lock().unwrap()
            .get(&surface_id).cloned()
    }

    /// Install (or replace) the per-frame present callback.
    /// The callback fires synchronously inside `present`
    /// after the per-surface snapshot is updated; consumers
    /// that need to keep up with display refresh should
    /// dispatch the actual blit through a channel from
    /// within the callback rather than blocking here.
    pub fn set_present_callback(&self, cb: PresentCallback) {
        *self.present_callback.lock().unwrap() = Some(cb);
    }

    /// Remove a previously-installed present callback.
    pub fn clear_present_callback(&self) {
        *self.present_callback.lock().unwrap() = None;
    }

    /// Read back a registered image's RGBA8 pixels.
    /// `None` if the image isn't registered.
    pub fn read_image_pixels(&self, image_id: ResourceId) -> Option<Vec<u8>> {
        let images = self.images.lock().unwrap();
        images.get(&(image_id.raw() as u64)).map(|img| img.pixels.clone())
    }

    /// Register a depth-format image. Called by the session
    /// when `OP_GPU_IMAGE_CREATE` arrives with a depth-aspect
    /// format (the existing `image_created` hook is RGBA8-
    /// only; depth needs `Vec<f32>` storage).
    pub fn register_depth_image(
        &self, image_id: ResourceId, width: u32, height: u32,
    ) {
        if width == 0 || height == 0 { return; }
        const MAX_DIM: u32 = 16 * 1024;
        if width > MAX_DIM || height > MAX_DIM { return; }
        let pixels = vec![f32::INFINITY;
            (width as usize) * (height as usize)];
        self.depth_images.lock().unwrap().insert(image_id.raw(),
            DepthImageStorage { width, height, pixels });
    }

    /// Drop a depth image's storage.
    pub fn unregister_depth_image(&self, image_id: ResourceId) {
        self.depth_images.lock().unwrap().remove(&image_id.raw());
        self.depth_clear_cleared.lock().unwrap().remove(&image_id.raw());
    }

    /// Snapshot of a depth image's f32 pixels.  Used by tests
    /// to verify depth was actually written / cleared.
    pub fn read_depth_image_pixels(&self, image_id: ResourceId)
        -> Option<Vec<f32>>
    {
        self.depth_images.lock().unwrap()
            .get(&image_id.raw()).map(|d| d.pixels.clone())
    }

    /// Run the per-pass state machine over `pass_bytes`. Walks
    /// every FrameOp record between BeginRenderPass and
    /// EndRenderPass, maintains bound state, and dispatches
    /// Draw / DrawIndexed against the bound Tier-2 shader.
    ///
    /// Legacy compat: if a Tier-2 pipeline is bound but no
    /// Draw is issued in this pass, fall back to a fullscreen
    /// FS fill at EndRenderPass (preserves the pre-D.3
    /// "BindPipeline implies fullscreen" shape used by
    /// existing integration tests; D.5+ migrates them to real
    /// Draw records).
    fn execute_pass(&self, target_id: ResourceId, pass_bytes: &[u8]) {
        let pipeline_shaders    = self.pipeline_shaders.lock().unwrap().clone();
        let pipeline_vs_shaders = self.pipeline_vs_shaders.lock().unwrap().clone();
        let pipeline_raster     = self.pipeline_raster.lock().unwrap().clone();
        let pipeline_blend_extra = self.pipeline_blend_extra.lock().unwrap().clone();
        let pipeline_compute    = self.pipeline_compute.lock().unwrap().clone();
        let mut state = PassState::default();
        pad_push_constants(&mut state.push_constants);
        // D.6: depth buffer is per-pass, allocated lazily on
        // first draw with depth-test enabled. Cleared to +inf
        // so any in-range fragment wins the first LESS test.
        let mut depth_buffer: Option<Vec<f32>> = None;
        // Stencil buffer: same lifetime as depth_buffer.
        // Allocated lazily on first draw with stencil
        // enabled, cleared to 0 (Vulkan's default
        // `ClearDepthStencilValue::stencil`).
        let mut stencil_buffer: Option<Vec<u8>> = None;
        // P1b.2 — pass-level triangle batch.  Every triangle Draw /
        // DrawIndexed in this pass appends its setups + a shared
        // `OwnedDraw` here; the batch is rasterized in ONE dispatch
        // at EndRenderPass (or before any non-triangle / compute op,
        // to preserve submission order).
        let mut batch_setups: Vec<TriangleSetup> = Vec::new();
        let mut batch_draws: Vec<OwnedDraw> = Vec::new();
        let mut decoder = FrameDecoder::new(pass_bytes);

        loop {
            let rec = match decoder.next() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => {
                    log::warn!("Tier2Backend::execute_pass: \
                                decoder error on target {target_id}: {e}");
                    break;
                }
            };
            let (op, body) = rec;
            match op {
                FrameOp::BeginRenderPass => {
                    // Body: target_image_id u32, clear_rgba8
                    // [u8;4], flags u32 (12 B; flags optional).
                    // Apply the colour clear to the primary
                    // attachment unless BEGIN_RP_FLAG_NO_CLEAR
                    // (0x1) is set.  Secondary attachments are
                    // cleared when BindColorAttachments arrives
                    // (the clear colour is stashed here).
                    if body.len() >= 8 {
                        let flags = if body.len() >= 12 {
                            u32::from_le_bytes(body[8..12].try_into().unwrap())
                        } else { 0 };
                        const BEGIN_RP_FLAG_NO_CLEAR: u32 = 0x1;
                        const BEGIN_RP_FLAG_KEEP_DEPTH: u32 = 0x2;
                        state.preserve_depth = flags & BEGIN_RP_FLAG_KEEP_DEPTH != 0;
                        if flags & BEGIN_RP_FLAG_NO_CLEAR == 0 {
                            let rgba = [body[4], body[5], body[6], body[7]];
                            let words = begin_rp_clear_words(body, rgba);
                            state.clear_color = Some(rgba);
                            state.clear_words = Some(words);
                            // Clear the primary colour target.
                            if let Some(img) = self.images.lock().unwrap()
                                .get_mut(&(target_id.raw() as u64))
                            {
                                clear_image(img, rgba, words);
                            }
                        } else {
                            state.clear_color = None;
                            state.clear_words = None;
                        }
                    }
                }
                FrameOp::BindPipeline => {
                    if body.len() >= 4 {
                        let raw = u32::from_le_bytes([
                            body[0], body[1], body[2], body[3]
                        ]);
                        state.pipeline_raw    = Some(raw);
                        state.tier2_shader    = pipeline_shaders.get(&raw).copied();
                        state.tier2_vs_shader = pipeline_vs_shaders.get(&raw).copied();
                        state.raster          = pipeline_raster.get(&raw).copied();
                        state.blend_extra     = pipeline_blend_extra.get(&raw)
                            .cloned().unwrap_or_default();
                        state.tier2_compute   = pipeline_compute.get(&raw).cloned();
                    } else {
                        log::warn!("BindPipeline body too short ({} bytes)", body.len());
                    }
                }
                FrameOp::BindVertexBuf => match BindVertexBufCmd::from_bytes(body) {
                    Ok(cmd) => {
                        state.vertex_buffers.insert(cmd.binding, BoundVertexBuffer {
                            buffer_raw: cmd.buffer_id,
                            offset: cmd.offset,
                        });
                    }
                    Err(e) => log::warn!("malformed BindVertexBuf: {e}"),
                },
                FrameOp::BindIndexBuf => match BindIndexBufCmd::from_bytes(body) {
                    Ok(cmd) => {
                        state.index_buffer = Some(BoundIndexBuffer {
                            buffer_raw: cmd.buffer_id,
                            offset: cmd.offset,
                            index_type: cmd.index_type,
                        });
                    }
                    Err(e) => log::warn!("malformed BindIndexBuf: {e}"),
                },
                FrameOp::BindDescriptors
                    if aqueduct_gpu::frame::BindDescriptorsCmd::from_bytes(body).is_err() =>
                {
                    log::warn!("malformed BindDescriptors of {} bytes; ignored", body.len());
                }
                FrameOp::BindDescriptors => {
                    // Replace set-0 bindings when descriptor set 0 is bound so
                    // an earlier draw's sampler/UBO/SSBO bindings never leak
                    // into a subsequent draw (e.g. texture -> path).
                    let set_index = if body.len() >= 4 {
                        u32::from_le_bytes(body[0..4].try_into().unwrap())
                    } else { 0 };
                    if set_index == 0 {
                        state.bound_storage_buffers.clear();
                    }
                    // Binding a set replaces that set's images and uniform
                    // blocks.
                    state.bound_textures.retain(|&(set, _), _| set != set_index);
                    state.bound_uniforms.retain(|&(set, _), _| set != set_index);
                    // Graphics-side: stash COMBINED_IMAGE_SAMPLER
                    // and UNIFORM_BUFFER bindings.  dispatch_draw
                    // consults each to build the uniforms-buffer
                    // contents.  STORAGE_BUFFER descriptors feed
                    // the vertex shader's `storage_table` so an
                    // instanced VS can read `instances[
                    // gl_InstanceIndex]` from the SSBO the compute
                    // stage populated.
                    for (binding, image_id, sampler_id)
                        in parse_bind_descriptors_combined_image_samplers(body)
                    {
                        state.bound_textures
                            .insert((set_index, binding), (image_id, sampler_id));
                    }
                    for (binding, desc)
                        in parse_bind_descriptors_uniform_buffers(body)
                    {
                        state.bound_uniforms.insert((set_index, binding), desc);
                    }
                    for (binding, buffer_id)
                        in parse_bind_descriptors_storage_buffers(body)
                    {
                        state.bound_storage_buffers.insert(binding, buffer_id);
                    }
                }
                FrameOp::SetViewport => match SetViewportCmd::from_bytes(body) {
                    Ok(cmd) => state.viewport = Some(cmd),
                    Err(e) => log::warn!("malformed SetViewport: {e}"),
                },
                FrameOp::SetScissor => match SetScissorCmd::from_bytes(body) {
                    Ok(cmd) => state.scissor = Some(cmd),
                    Err(e) => log::warn!("malformed SetScissor: {e}"),
                },
                FrameOp::SetCullMode => {
                    if body.len() == 4 {
                        let flags = u32::from_le_bytes(body.try_into().unwrap());
                        // Match VkCullModeFlags: NONE=0, FRONT=1,
                        // BACK=2, FRONT_AND_BACK=3.
                        let cm = match flags {
                            0 => CullMode::None,
                            1 => CullMode::Front,
                            2 => CullMode::Back,
                            3 => CullMode::FrontAndBack,
                            _ => CullMode::None,
                        };
                        state.cull_mode_override = Some(cm);
                    } else {
                        log::warn!("malformed SetCullMode body length: {}", body.len());
                    }
                }
                FrameOp::SetFrontFace => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        // VkFrontFace: COUNTER_CLOCKWISE=0,
                        // CLOCKWISE=1.
                        let ff = match v {
                            0 => FrontFace::CounterClockwise,
                            1 => FrontFace::Clockwise,
                            _ => FrontFace::CounterClockwise,
                        };
                        state.front_face_override = Some(ff);
                    } else {
                        log::warn!("malformed SetFrontFace body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthTestEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.depth_test_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetDepthTestEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthWriteEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.depth_write_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetDepthWriteEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetRasterizerDiscardEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.rasterizer_discard_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetRasterizerDiscardEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthBoundsTestEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.bounds_test_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetDepthBoundsTestEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthBounds => {
                    if body.len() == 8 {
                        let min_b = f32::from_le_bytes(body[0..4].try_into().unwrap());
                        let max_b = f32::from_le_bytes(body[4..8].try_into().unwrap());
                        state.bounds_range_override = Some((min_b, max_b));
                    } else {
                        log::warn!("malformed SetDepthBounds body length: {}", body.len());
                    }
                }
                FrameOp::SetStencilTestEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.stencil_test_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetStencilTestEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetStencilOp => {
                    if body.len() == 20 {
                        let face_mask = u32::from_le_bytes(body[ 0.. 4].try_into().unwrap());
                        let fail_op   = decode_stencil_op(
                            u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()));
                        let pass_op   = decode_stencil_op(
                            u32::from_le_bytes(body[ 8..12].try_into().unwrap()));
                        let depth_fail_op = decode_stencil_op(
                            u32::from_le_bytes(body[12..16].try_into().unwrap()));
                        let compare_op = decode_compare_op(
                            u32::from_le_bytes(body[16..20].try_into().unwrap()));
                        let payload = (fail_op, pass_op, depth_fail_op, compare_op);
                        if face_mask & 0x1 != 0 { state.stencil_front_override.ops = Some(payload); }
                        if face_mask & 0x2 != 0 { state.stencil_back_override.ops  = Some(payload); }
                    } else {
                        log::warn!("malformed SetStencilOp body length: {}", body.len());
                    }
                }
                FrameOp::SetStencilCompareMask => {
                    if body.len() == 8 {
                        let face_mask = u32::from_le_bytes(body[0..4].try_into().unwrap());
                        let value     = u32::from_le_bytes(body[4..8].try_into().unwrap()) as u8;
                        if face_mask & 0x1 != 0 { state.stencil_front_override.compare_mask = Some(value); }
                        if face_mask & 0x2 != 0 { state.stencil_back_override.compare_mask  = Some(value); }
                    } else {
                        log::warn!("malformed SetStencilCompareMask body length: {}", body.len());
                    }
                }
                FrameOp::SetStencilWriteMask => {
                    if body.len() == 8 {
                        let face_mask = u32::from_le_bytes(body[0..4].try_into().unwrap());
                        let value     = u32::from_le_bytes(body[4..8].try_into().unwrap()) as u8;
                        if face_mask & 0x1 != 0 { state.stencil_front_override.write_mask = Some(value); }
                        if face_mask & 0x2 != 0 { state.stencil_back_override.write_mask  = Some(value); }
                    } else {
                        log::warn!("malformed SetStencilWriteMask body length: {}", body.len());
                    }
                }
                FrameOp::SetStencilReference => {
                    if body.len() == 8 {
                        let face_mask = u32::from_le_bytes(body[0..4].try_into().unwrap());
                        let value     = u32::from_le_bytes(body[4..8].try_into().unwrap()) as u8;
                        if face_mask & 0x1 != 0 { state.stencil_front_override.reference = Some(value); }
                        if face_mask & 0x2 != 0 { state.stencil_back_override.reference  = Some(value); }
                    } else {
                        log::warn!("malformed SetStencilReference body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthBiasEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.depth_bias_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetDepthBiasEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthBias => {
                    if body.len() == 12 {
                        let c = f32::from_le_bytes(body[0..4].try_into().unwrap());
                        let cl = f32::from_le_bytes(body[4..8].try_into().unwrap());
                        let s = f32::from_le_bytes(body[8..12].try_into().unwrap());
                        state.depth_bias_override = Some((c, cl, s));
                    } else {
                        log::warn!("malformed SetDepthBias body length: {}", body.len());
                    }
                }
                FrameOp::SetPrimitiveRestartEnable => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        state.primitive_restart_enable_override = Some(v != 0);
                    } else {
                        log::warn!("malformed SetPrimitiveRestartEnable body length: {}", body.len());
                    }
                }
                FrameOp::SetPrimitiveTopology => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        // VkPrimitiveTopology: 3 = TRIANGLE_LIST,
                        // 4 = TRIANGLE_STRIP (per spec).  Anything
                        // else falls back to TriangleList.
                        let t = match v {
                            3 => PrimitiveTopology::TriangleList,
                            4 => PrimitiveTopology::TriangleStrip,
                            _ => PrimitiveTopology::Other,
                        };
                        state.topology_override = Some(t);
                    } else {
                        log::warn!("malformed SetPrimitiveTopology body length: {}", body.len());
                    }
                }
                FrameOp::SetDepthCompareOp => {
                    if body.len() == 4 {
                        let v = u32::from_le_bytes(body.try_into().unwrap());
                        // VkCompareOp encoding (spec):
                        //  0=NEVER, 1=LESS, 2=EQUAL, 3=LEQUAL,
                        //  4=GREATER, 5=NOT_EQUAL, 6=GEQUAL, 7=ALWAYS.
                        let op = match v {
                            0 => CompareOp::Never,
                            1 => CompareOp::Less,
                            2 => CompareOp::Equal,
                            3 => CompareOp::LessOrEqual,
                            4 => CompareOp::Greater,
                            5 => CompareOp::NotEqual,
                            6 => CompareOp::GreaterOrEqual,
                            7 => CompareOp::Always,
                            _ => CompareOp::Less,
                        };
                        state.depth_compare_op_override = Some(op);
                    } else {
                        log::warn!("malformed SetDepthCompareOp body length: {}", body.len());
                    }
                }
                FrameOp::BindDepthAttachment => {
                    match BindDepthAttachmentCmd::from_bytes(body) {
                        Ok(cmd) => {
                            // Clear the depth image's pixels on the
                            // first bind of this render pass; later
                            // re-binds of the same image inside the
                            // pass leave existing depth alone (lets
                            // apps re-issue the bind without
                            // wiping work-in-progress). A pass that
                            // loads its depth never clears it.
                            let already_cleared = self.depth_clear_cleared
                                .lock().unwrap()
                                .get(&cmd.image_id).copied().unwrap_or(false);
                            if !already_cleared && !state.preserve_depth {
                                if let Some(d) = self.depth_images
                                    .lock().unwrap()
                                    .get_mut(&cmd.image_id)
                                {
                                    d.pixels.fill(cmd.clear_value);
                                }
                                self.depth_clear_cleared.lock().unwrap()
                                    .insert(cmd.image_id, true);
                            }
                            state.depth_attachment = Some(cmd.image_id);
                        }
                        Err(e) => log::warn!("malformed BindDepthAttachment: {e}"),
                    }
                }
                FrameOp::BindColorAttachments => {
                    // Body: count u32, then count × image_id u32.
                    if body.len() >= 4 {
                        let count = u32::from_le_bytes(
                            body[0..4].try_into().unwrap()) as usize;
                        let mut ids = Vec::with_capacity(
                            count.min((body.len() - 4) / 4));
                        for i in 0..count {
                            let off = 4 + i * 4;
                            if off + 4 > body.len() { break; }
                            ids.push(u32::from_le_bytes(
                                body[off..off+4].try_into().unwrap()));
                        }
                        // Clear each secondary attachment to
                        // the pass clear colour (mirrors the
                        // primary clear in the BeginRenderPass
                        // arm).  Vulkan clears every attachment
                        // with loadOp=CLEAR; without this MRT
                        // attachments 1..N kept stale / zeroed
                        // contents.
                        if let (Some(rgba), Some(words)) = (state.clear_color, state.clear_words) {
                            let mut images = self.images.lock().unwrap();
                            for &eid in &ids {
                                if let Some(img) = images.get_mut(&(eid as u64)) {
                                    clear_image(img, rgba, words);
                                }
                            }
                        }
                        state.extra_color_targets = ids;
                    } else {
                        log::warn!("malformed BindColorAttachments body length: {}", body.len());
                    }
                }
                FrameOp::ClearAttachments => {
                    match aqueduct_gpu::ClearAttachmentsCmd::from_bytes(body) {
                        Ok(cmd) => {
                            // Clears land between draws: rasterize what
                            // came before first.
                            self.flush_triangle_batch(target_id, &mut batch_setups,
                                &mut batch_draws, &mut depth_buffer,
                                &mut stencil_buffer, &state);
                            self.clear_attachments(target_id, &state, &cmd);
                        }
                        Err(e) => log::warn!("malformed ClearAttachments: {e}"),
                    }
                }
                FrameOp::PushConstants => {
                    // Body shape: 4-byte header (stage_mask u8 +
                    // offset u8 + reserved u16) followed by the
                    // payload bytes. Tier-2 ignores stage_mask
                    // and offset for now (the bound shader's
                    // SPIR-V dictates layout already) -- strip
                    // the header so the FS / CS reads its data
                    // from offset 0.
                    if body.len() < 4 {
                        log::warn!("PushConstants body too short \
                                    ({} bytes; need >=4 for header)",
                                   body.len());
                    } else {
                        state.push_constants.clear();
                        state.push_constants.extend_from_slice(&body[4..]);
                        pad_push_constants(&mut state.push_constants);
                    }
                }
                FrameOp::Draw => match DrawCmd::from_bytes(body) {
                    Ok(cmd) => {
                        state.draws_in_pass = state.draws_in_pass.saturating_add(1);
                        self.dispatch_draw(target_id, &state, cmd,
                            &mut depth_buffer, &mut stencil_buffer,
                            &mut batch_setups, &mut batch_draws);
                    }
                    Err(e) => log::warn!("malformed Draw: {e}"),
                },
                FrameOp::DrawIndexed => match DrawIndexedCmd::from_bytes(body) {
                    Ok(cmd) => {
                        state.draws_in_pass = state.draws_in_pass.saturating_add(1);
                        self.dispatch_draw_indexed(
                            target_id, &state, cmd,
                            &mut depth_buffer, &mut stencil_buffer,
                            &mut batch_setups, &mut batch_draws);
                    }
                    Err(e) => log::warn!("malformed DrawIndexed: {e}"),
                },
                FrameOp::Dispatch => match DispatchCmd::from_bytes(body) {
                    Ok(cmd) => {
                        // Vulkan allows Dispatch outside a render
                        // pass; the walker tolerates that -- the
                        // outer partition_renderpasses iteration
                        // visits each pass body individually, so
                        // a compute-only command buffer arrives
                        // here through partition's "no Begin/End"
                        // pass slice.
                        // P1b.2: flush pending triangles first so any
                        // compute side effects observe their writes.
                        self.flush_triangle_batch(target_id, &mut batch_setups,
                            &mut batch_draws, &mut depth_buffer,
                            &mut stencil_buffer, &state);
                        state.draws_in_pass = state.draws_in_pass.saturating_add(1);
                        self.dispatch_compute(&state, cmd);
                    }
                    Err(e) => log::warn!("malformed Dispatch: {e}"),
                },
                FrameOp::EndRenderPass => {
                    // P1b.2: rasterize the whole pass's triangle
                    // batch in one dispatch before tearing down.
                    self.flush_triangle_batch(target_id, &mut batch_setups,
                        &mut batch_draws, &mut depth_buffer,
                        &mut stencil_buffer, &state);
                    // Mark this pass's depth attachment as
                    // "needs clear next pass": the next pass that
                    // binds the same depth image and does not load
                    // it expects fresh `clear_value` pixels.
                    if let Some(id) = state.depth_attachment {
                        self.depth_clear_cleared.lock().unwrap().remove(&id);
                    }
                    break;
                }
                // Ops we don't yet act on:
                // BindDescriptors (compute-only; handled by
                // execute_compute_ops), CopyBufToImg,
                // CopyImgToBuf (handled by execute_compute_ops's
                // outside-pass walker), Blit, PipelineBarrier,
                // Dispatch{,Indirect}, DrawIndirect,
                // BeginRenderPass (handled by the outer
                // partition step). These will grow handlers in
                // later phases as needed.
                _ => {}
            }
        }

        // P1b.2: flush any triangles still batched when the pass
        // body ends without an explicit EndRenderPass in this slice
        // (partition_renderpasses may hand us a trailing pass).
        self.flush_triangle_batch(target_id, &mut batch_setups,
            &mut batch_draws, &mut depth_buffer, &mut stencil_buffer, &state);

        // Legacy fallback: pre-D.3 tests bind a Tier-2 pipeline
        // and expect a fullscreen FS fill with no Draw. Preserve
        // that until D.5+ migrates them to real Draw records.
        // Only 8-bit colour targets take it: a pass that draws nothing
        // into a 32-bit target or into depth alone (an empty scene, a
        // shadow pass with nothing to cast) stays as it was cleared.
        let legacy_target = self.images.lock().unwrap()
            .get(&(target_id.raw() as u64))
            .is_some_and(|img| !img.kind.is_wide());
        // The fill has no descriptors, so a shader that reads a table is
        // left out, and its uniform block reads as zeros.
        if state.draws_in_pass == 0 && legacy_target {
            if let Some(shader_id) = state.tier2_shader
                .filter(|&id| self.registry.fs_table_use(id).is_none())
            {
                let zero_block = vec![0u8; FS_UNIFORM_BLOCK_RANGE];
                if let Err(e) = self.run_fragment_shader_into(
                    target_id, shader_id, &state.push_constants, &zero_block)
                {
                    log::warn!("Tier2Backend: legacy fullscreen FS fill \
                                into {target_id} failed: {e}");
                }
            }
        }
    }

    /// A stage's uniform blocks as its code reads them: block `k` of
    /// `blocks` (its `(set, binding)` list) at `k * UNIFORM_BLOCK_RANGE`,
    /// each the bound descriptor's bytes and zero past them, or zero
    /// throughout when nothing is bound there. Empty when the stage reads
    /// no block. Shaders read a whole block's range without a bounds check,
    /// so every block is the full range.
    fn uniform_block_bytes(&self, state: &PassState, blocks: &[(u32, u32)],
                           target_id: ResourceId) -> Vec<u8> {
        let mut out = vec![0u8; blocks.len() * FS_UNIFORM_BLOCK_RANGE];
        let buffers = self.buffers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, key) in blocks.iter().enumerate() {
            let Some(desc) = state.bound_uniforms.get(key) else {
                log::warn!("Draw target={target_id}: no uniform buffer bound at set {} \
                            binding {}; it reads as zeros", key.0, key.1);
                continue;
            };
            let Some(buf) = buffers.get(&desc.buffer_id) else {
                log::warn!("Draw target={target_id}: uniform buffer {} not registered; \
                            set {} binding {} reads as zeros", desc.buffer_id, key.0, key.1);
                continue;
            };
            let len = buf.bytes.len() as u64;
            let start = desc.offset.min(len);
            let n = desc.range.min(len - start).min(FS_UNIFORM_BLOCK_RANGE as u64);
            // Both bounded by the buffer's length, which is a usize.
            let (start, n) = (start as usize, n as usize);
            let at = k * FS_UNIFORM_BLOCK_RANGE;
            out[at..at + n].copy_from_slice(&buf.bytes[start..start + n]);
        }
        out
    }

    /// The fragment-side bindings of a draw: the bound uniform block's
    /// bytes (what the vertex stage reads at its `uniforms`), and the
    /// fragment stage's `uniforms` argument -- the descriptor table
    /// (helper pointers, then one texture slot per binding, then the
    /// uniform block at `FS_UNIFORMS_UBO_BASE`) when textures are bound or
    /// the shader takes derivatives, else the uniform block alone -- with
    /// the descriptor storage the table points into.  A bound depth image
    /// samples as one f32 per texel.
    #[allow(clippy::too_many_arguments)]
    fn fragment_bindings(
        &self,
        target_id: ResourceId,
        state: &PassState,
        vs_shader_id: Tier2ShaderId,
        fs_shader_id: Tier2ShaderId,
        fs_derivatives: bool,
        table: Option<FsTableUse>,
    ) -> Option<FragmentBindings> {
        // Pre-snapshot bound-texture image data BEFORE the
        // images-lock acquisition below.  We just need stable
        // raw pointers (TexDesc.data) for the sampled textures
        // -- Vec<u8> heap addresses survive HashMap reshapes,
        // so the raw pointers remain valid for the duration
        // of fill_image_triangle even after we release this
        // read lock.  Keeping this OUTSIDE the mut-lock below
        // avoids reacquiring `self.images` recursively (a
        // deadlock on the same thread).
        // Snapshot includes base level pointer + dimensions
        // and per-mip pointers + dimensions for levels >= 1.
        // Vec<u8> heap addresses survive HashMap reshapes,
        // so the raw pointers stay valid through the
        // per-triangle loop.
        // (binding, base_ptr, w, h, array_layers, mips)
        type TextureSnap = (u32, *const u8, u32, u32, u32, Vec<(*const u8, u32, u32)>, u32, u32);
        // The bound image and sampler for each slot of this shader's
        // table: by binding within its one set, or by the `(set, binding)`
        // each slot names.
        let Some(image_slots) = self.registry.fs_image_slots(fs_shader_id) else {
            log::warn!("Draw target={target_id}: fragment shader images have no table \
                        layout; draw skipped");
            return None;
        };
        let slot_textures: std::collections::BTreeMap<u32, (u32, u32)> = match &*image_slots {
            atrium_spv_ir::ImageSlots::OneSet(set) => state.bound_textures.iter()
                .filter(|((s, _), _)| s == set)
                .map(|(&(_, b), &v)| (b, v))
                .collect(),
            atrium_spv_ir::ImageSlots::Remapped(slots) => slots.iter()
                .filter_map(|s| state.bound_textures.get(&(s.set, s.binding)).map(|&v| (s.slot, v)))
                .collect(),
        };
        let texture_snapshots: Vec<TextureSnap> = {
            let images = self.images.lock().unwrap();
            let depths = self.depth_images.lock().unwrap();
            slot_textures.iter()
                .map(|(b, (iid, _))| {
                    let (data, w, h, layers, mips, fmt, bpp) = images.get(&(*iid as u64))
                        .filter(|img| img.width > 0 && img.height > 0 && !img.pixels.is_empty())
                        .map(|img| (
                            img.pixels.as_ptr(),
                            img.width, img.height,
                            img.array_layers,
                            img.mip_levels.iter()
                                .map(|m| (m.pixels.as_ptr(), m.width, m.height))
                                .collect::<Vec<_>>(),
                            img.tex_format,
                            img.bytes_per_texel as u32,
                        ))
                        // A depth image samples as one f32 per texel.
                        .or_else(|| depths.get(iid)
                            .filter(|d| d.width > 0 && d.height > 0 && !d.pixels.is_empty())
                            .map(|d| (
                                d.pixels.as_ptr().cast::<u8>(),
                                d.width, d.height, 1, Vec::new(),
                                atrium_spv_runtime::TexFormat::R32Float as u32, 4,
                            )))
                        .unwrap_or((ZERO_TEXEL_RGBA8.as_ptr(), 1, 1, 1, Vec::new(),
                                    atrium_spv_runtime::TexFormat::Rgba8Unorm as u32, 4));
                    (*b, data, w, h, layers, mips, fmt, bpp)
                })
                .collect()
        };
        // Build the uniforms buffer if any COMBINED_IMAGE_SAMPLER
        // bindings are live.  Layout (atrium-spv-runtime
        // UNIFORMS_HELPERS_BASE / UNIFORMS_DESC_BASE):
        //   bytes  0..64 : helper fn ptr table (atrium_tex_
        //                  sample_2d, _fetch_2d, _sample_2d_lod,
        //                  _sample_2d_array, _sample_cube,
        //                  _gather_2d, _sample_2d_array_lod,
        //                  _sample_cube_lod)
        //   bytes 64+B*16: (TexDesc*, SamplerDesc*) for binding B
        //
        // `tex_descs` + `sampler_descs` own the raw `TexDesc` /
        // `SamplerDesc` structs the table pointers reference;
        // they're held in named bindings (NOT `let _ = ...`)
        // through the per-triangle loop so the heap stays
        // alive while `fill_image_triangle` deref's the
        // pointers.  Same shape as the storage-image
        // dispatcher's image-table lifetime fix (commit
        // e0dce68).
        let tex_descs: Vec<atrium_spv_runtime::TexDesc>;
        let sampler_descs: Vec<atrium_spv_runtime::SamplerDesc>;
        // Per-binding per-mip TexDesc arrays.  Owned heap
        // here so `mip_descs` raw pointers survive the
        // per-triangle loop.  Index = position in `td`.
        let mip_desc_arrays: Vec<Vec<atrium_spv_runtime::TexDesc>>;
        // Each stage reads the blocks its own code names, laid out in the
        // order its code expects them.
        let vs_uniforms_buf = self.uniform_block_bytes(state,
            &self.registry.uniform_blocks(vs_shader_id, atrium_spv_ir::ShaderStage::Vertex),
            target_id);
        let fs_uniform_blocks = self.uniform_block_bytes(state,
            &self.registry.uniform_blocks(fs_shader_id, atrium_spv_ir::ShaderStage::Fragment),
            target_id);
        let uniforms_buf: Vec<u8>;
        let table_slots = table.map_or(0, |u| u.slots);
        // Registration refuses more; a shader that got past it is refused
        // here before any per-slot work.
        if table_slots > crate::tier2_registry::FS_TABLE_MAX_SLOTS
            || (table_slots > atrium_spv_ir::FS_TABLE_MAX_SLOTS_WITH_UBO
                && !fs_uniform_blocks.is_empty())
        {
            log::warn!("Draw target={target_id}: {table_slots} descriptor slots do not \
                        fit the fragment table; draw skipped");
            return None;
        }
        if table.is_some() && (!slot_textures.is_empty() || table_slots > 0) {
            // Sort the snapshot by binding so per-binding
            // slot indices line up with the FS's `Binding`
            // decorations.
            let mut snaps = texture_snapshots.clone();
            // Every slot the shader reads holds a valid descriptor: one
            // it reads with nothing bound gets a 1×1 zero texel.
            for b in 0..table_slots {
                if !snaps.iter().any(|s| s.0 == b) {
                    snaps.push((b, ZERO_TEXEL_RGBA8.as_ptr(), 1, 1, 1, Vec::new(),
                                atrium_spv_runtime::TexFormat::Rgba8Unorm as u32, 4));
                }
            }
            snaps.sort_by_key(|(b, _, _, _, _, _, _, _)| *b);
            let max_binding = snaps.iter()
                .map(|(b, _, _, _, _, _, _, _)| *b as usize).max().unwrap_or(0);
            let slot_count = max_binding + 1;
            if slot_count > atrium_spv_ir::FS_TABLE_MAX_SLOTS_WITH_UBO as usize
                && !fs_uniform_blocks.is_empty()
            {
                log::warn!("Draw target={target_id}: {slot_count} descriptor slots and a \
                            uniform block do not fit one fragment table; draw skipped");
                return None;
            }
            let samplers_guard = self.samplers.lock().unwrap();
            let mut td: Vec<atrium_spv_runtime::TexDesc> =
                Vec::with_capacity(snaps.len());
            let mut sd: Vec<atrium_spv_runtime::SamplerDesc> =
                Vec::with_capacity(snaps.len());
            let mut mip_arrays: Vec<Vec<atrium_spv_runtime::TexDesc>> =
                Vec::with_capacity(snaps.len());
            let placeholder_samp = atrium_spv_runtime::SamplerDesc {
                mip_linear: 0,
                mag_filter: 0, min_filter: 0, wrap_s: 0, wrap_t: 0,
                compare_enable: 0, compare_op: 0,
                min_lod: 0.0, max_lod: 1000.0,
            };
            for (b, data, w, h, layers, mips, fmt, bpp) in &snaps {
                let (_, sampler_id) = *slot_textures.get(b)
                    .unwrap_or(&(0, 0));
                let bpp = *bpp;
                // depth = array-layer / cube-face count;
                // slice_bytes = per-layer stride.  The runtime
                // array / cube helpers (`atrium_tex_sample_2d_
                // array`, `_sample_cube`) read these to address
                // `data + layer * slice_bytes`.
                let depth = (*layers).max(1);
                let slice_bytes = if depth > 1 { *w * *h * bpp } else { 0 };
                // Build the per-mip TexDesc array.  Level 0 is
                // duplicated at slot 0 to keep
                // `pick_tex_mip(lod=0)` consistent (it falls
                // back to the base when lod=0); levels 1..N
                // come from the snapshot's mip pointers.
                let mut mips_v: Vec<atrium_spv_runtime::TexDesc> =
                    Vec::with_capacity(1 + mips.len());
                mips_v.push(atrium_spv_runtime::TexDesc {
                    implicit_lod: 0.0,
                    data: *data,
                    width: *w, height: *h,
                    stride_bytes: *w * bpp,
                    format: *fmt,
                    mip_count: 0, mip_descs: std::ptr::null(),
                    depth, slice_bytes,
                });
                for (mptr, mw, mh) in mips {
                    mips_v.push(atrium_spv_runtime::TexDesc {
                        implicit_lod: 0.0,
                        data: *mptr,
                        width: *mw, height: *mh,
                        stride_bytes: *mw * bpp,
                        format: *fmt,
                        mip_count: 0, mip_descs: std::ptr::null(),
                        depth, slice_bytes: if depth > 1 { *mw * *mh * bpp } else { 0 },
                    });
                }
                let mip_count = mips_v.len() as u32;
                let mips_ptr = if mip_count > 1 { mips_v.as_ptr() }
                               else { std::ptr::null() };
                td.push(atrium_spv_runtime::TexDesc {
                    implicit_lod: 0.0,
                    data: *data,
                    width: *w, height: *h,
                    stride_bytes: *w * bpp,
                    format: *fmt,
                    mip_count, mip_descs: mips_ptr,
                    depth, slice_bytes,
                });
                mip_arrays.push(mips_v);
                sd.push(samplers_guard.get(&sampler_id).copied()
                    .unwrap_or(placeholder_samp));
            }
            tex_descs = td;
            sampler_descs = sd;
            mip_desc_arrays = mip_arrays;
            // Allocate + populate.
            let mut buf = atrium_spv_runtime::descriptor_table_buffer(slot_count);
            // SAFETY: helper fn pointers are static extern "C" symbols in
            // atrium-spv-runtime; `tex_descs` and `sampler_descs` are moved into
            // `OwnedDraw` (alongside `uniforms_buf`) so they outlive the pass flush.
            unsafe {
                atrium_spv_runtime::write_helper_pointers(
                    &mut buf,
                    atrium_spv_runtime::atrium_tex_sample_2d,
                    atrium_spv_runtime::atrium_tex_fetch_2d,
                    atrium_spv_runtime::atrium_tex_sample_2d_lod,
                    atrium_spv_runtime::atrium_tex_sample_2d_array,
                    atrium_spv_runtime::atrium_tex_sample_cube,
                    atrium_spv_runtime::atrium_tex_gather_2d,
                    atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
                    atrium_spv_runtime::atrium_tex_sample_cube_lod,
                    atrium_spv_runtime::atrium_tex_sample_2d_dref,
                    atrium_spv_runtime::atrium_deriv,
                );
                for (i, (binding, _, _, _, _, _, _, _)) in snaps.iter().enumerate() {
                    atrium_spv_runtime::write_descriptor_slot(
                        &mut buf, *binding as usize,
                        &tex_descs[i] as *const _,
                        &sampler_descs[i] as *const _,
                    );
                }
            }
            if !place_fs_uniform_block(&mut buf, &fs_uniform_blocks, target_id) {
                return None;
            }
            uniforms_buf = buf;
        } else if fs_derivatives || table.is_some() {
            // No textures, and the FS calls `atrium_deriv` (loaded
            // from uniforms + offset 72).  Even when a UBO is bound
            // for the VS (`vs_uniforms_buf` already holds those bytes),
            // the FS requires the 80-byte helper table at `uniforms`.
            tex_descs = Vec::new();
            sampler_descs = Vec::new();
            mip_desc_arrays = Vec::new();
            let mut buf = atrium_spv_runtime::descriptor_table_buffer(0);
            // SAFETY: helper fn pointers are static extern "C" symbols in
            // atrium-spv-runtime and outlive the pass flush.
            unsafe {
                atrium_spv_runtime::write_helper_pointers(
                    &mut buf,
                    atrium_spv_runtime::atrium_tex_sample_2d,
                    atrium_spv_runtime::atrium_tex_fetch_2d,
                    atrium_spv_runtime::atrium_tex_sample_2d_lod,
                    atrium_spv_runtime::atrium_tex_sample_2d_array,
                    atrium_spv_runtime::atrium_tex_sample_cube,
                    atrium_spv_runtime::atrium_tex_gather_2d,
                    atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
                    atrium_spv_runtime::atrium_tex_sample_cube_lod,
                    atrium_spv_runtime::atrium_tex_sample_2d_dref,
                    atrium_spv_runtime::atrium_deriv,
                );
            }
            if !place_fs_uniform_block(&mut buf, &fs_uniform_blocks, target_id) {
                return None;
            }
            uniforms_buf = buf;
        } else if !fs_uniform_blocks.is_empty() {
            // UBO-only path: the FS's blocks from offset 0.
            tex_descs = Vec::new();
            sampler_descs = Vec::new();
            uniforms_buf = fs_uniform_blocks;
            mip_desc_arrays = Vec::new();
        } else {
            tex_descs = Vec::new();
            sampler_descs = Vec::new();
            mip_desc_arrays = Vec::new();
            uniforms_buf = Vec::new();
        }
        Some(FragmentBindings { vs_uniforms_buf, uniforms_buf, tex_descs, sampler_descs, mip_desc_arrays })
    }

    /// A stand-in colour target for a pass with none (a depth-only pass
    /// such as a shadow map): no colour bytes, the bound depth image's
    /// size. `None` when `target_id` names an image or no depth image is
    /// bound.
    fn depth_only_target(&self, target_id: ResourceId, state: &PassState) -> Option<ImageStorage> {
        if target_id.raw() != 0 {
            return None;
        }
        let depths = self.depth_images.lock().unwrap();
        let d = depths.get(&state.depth_attachment?)?;
        Some(ImageStorage {
            width: d.width,
            height: d.height,
            pixels: Vec::new(),
            array_layers: 1,
            mip_levels: Vec::new(),
            tex_format: atrium_spv_runtime::TexFormat::Rgba8Unorm as u32,
            bytes_per_texel: 0,
            kind: TargetKind::None,
        })
    }

    /// `vkCmdClearAttachments` inside a pass: colour slot 0 is the pass's
    /// target and slot k its k-th extra attachment; the depth aspect clears
    /// the bound depth image. Each attachment takes its raw clear words in
    /// its own format, inside each rect.
    fn clear_attachments(
        &self,
        target_id: ResourceId,
        state: &PassState,
        cmd: &aqueduct_gpu::ClearAttachmentsCmd,
    ) {
        const COLOR: u32 = 0x1;
        const DEPTH: u32 = 0x2;
        for att in &cmd.attachments {
            let cv = &att.clear_value;
            let words: [u32; 4] = std::array::from_fn(|i| {
                u32::from_le_bytes([cv[i * 4], cv[i * 4 + 1], cv[i * 4 + 2], cv[i * 4 + 3]])
            });
            if att.aspect_mask & COLOR != 0 {
                let slot = att.color_attachment as usize;
                let id = if slot == 0 {
                    Some(target_id.raw())
                } else {
                    state.extra_color_targets.get(slot - 1).copied()
                };
                let mut images = self.images.lock().unwrap();
                let Some(img) = id.and_then(|id| images.get_mut(&(id as u64))) else {
                    log::warn!("ClearAttachments: colour slot {slot} has no image");
                    continue;
                };
                let texel = img.kind.clear_texel(words)
                    .unwrap_or_else(|| unorm8_clear_texel(img.tex_format, words).to_vec());
                for r in &cmd.rects {
                    fill_rect(&mut img.pixels, img.width, img.height, r, &texel);
                }
            }
            if att.aspect_mask & DEPTH != 0 {
                let Some(id) = state.depth_attachment else {
                    log::warn!("ClearAttachments: depth aspect with no depth attachment");
                    continue;
                };
                let mut depths = self.depth_images.lock().unwrap();
                if let Some(d) = depths.get_mut(&id) {
                    let texel = words[0].to_le_bytes();
                    // SAFETY: an f32 slice viewed as bytes: same memory, u8
                    // has no alignment, and every byte pattern is a valid f32.
                    let bytes = unsafe {
                        std::slice::from_raw_parts_mut(
                            d.pixels.as_mut_ptr().cast::<u8>(), d.pixels.len() * 4)
                    };
                    for r in &cmd.rects {
                        fill_rect(bytes, d.width, d.height, r, &texel);
                    }
                }
            }
        }
    }

    /// P1b.2 — rasterize the whole accumulated render-pass triangle
    /// batch in a single dispatch, then clear the accumulators.
    /// Locks the target (+ MRT secondaries) once, resolves the pass
    /// depth/stencil buffers (same source priority as
    /// `dispatch_draw`), builds the per-draw `DrawTriangle` views,
    /// and calls `rasterize_pass`.  No-op (just clears) on an empty
    /// batch.  Called at `EndRenderPass`, at end-of-pass, and before
    /// any non-triangle draw / compute dispatch so submission order
    /// is preserved.
    fn flush_triangle_batch(
        &self,
        target_id: ResourceId,
        setups: &mut Vec<TriangleSetup>,
        draws: &mut Vec<OwnedDraw>,
        depth_buffer: &mut Option<Vec<f32>>,
        stencil_buffer: &mut Option<Vec<u8>>,
        state: &PassState,
    ) {
        if setups.is_empty() {
            draws.clear();
            return;
        }
        let mut images = self.images.lock().unwrap();
        let mut primary = match images.remove(&(target_id.raw() as u64)) {
            Some(i) => i,
            // A depth-only pass: no colour image, the depth image's size.
            None => match self.depth_only_target(target_id, state) {
                Some(i) => i,
                None => {
                    log::warn!("flush_triangle_batch target={target_id}: \
                                target image not registered");
                    setups.clear();
                    draws.clear();
                    return;
                }
            },
        };
        let mut extra_storages: Vec<(u32, ImageStorage)> =
            state.extra_color_targets.iter()
                .filter(|&&e| e as u64 != target_id.raw() as u64)
                .filter_map(|&e| images.remove(&(e as u64)).map(|s| (e, s)))
                .collect();
        let width = primary.width;
        let height = primary.height;
        let kinds: Vec<TargetKind> = std::iter::once(primary.kind)
            .chain(extra_storages.iter().map(|(_, s)| s.kind))
            .collect();
        {
            let pixels = &mut primary.pixels[..];
            let mut extra_slices: Vec<&mut [u8]> = extra_storages
                .iter_mut().map(|(_, s)| &mut s.pixels[..]).collect();

            // Depth source priority mirrors dispatch_draw:
            //   1) persisted depth attachment (BindDepthAttachment)
            //   2) per-pass scratch buffer
            //   3) none
            let mut depth_guard = state.depth_attachment
                .and_then(|id| self.depth_images.lock().ok().map(|g| (id, g)));
            let db_ref: Option<&mut [f32]> =
                if let Some((id, ref mut guard)) = depth_guard {
                    guard.get_mut(&id).map(|d| &mut d.pixels[..])
                } else {
                    depth_buffer.as_deref_mut()
                };
            let sb_ref: Option<&mut [u8]> = stencil_buffer.as_deref_mut();

            let dts: Vec<DrawTriangle> =
                draws.iter().map(|d| d.as_draw_triangle()).collect();
            let fs_mains: Vec<atrium_spv_loader::FsMain> =
                draws.iter().map(|d| d.fs_main).collect();
            let fs_spans: Vec<Option<atrium_spv_loader::FsSpanMain>> =
                draws.iter().map(|d| d.fs_span).collect();
            self.registry.rasterize_pass(
                setups, &dts, &fs_mains, &fs_spans, width, height, &kinds,
                pixels, db_ref, sb_ref, &mut extra_slices,
            );
        }
        if primary.kind != TargetKind::None {
            images.insert(target_id.raw() as u64, primary);
        }
        for (eid, st) in extra_storages {
            images.insert(eid as u64, st);
        }
        setups.clear();
        draws.clear();
    }

    /// Dispatch a `Draw` against the current pass state. D.4:
    /// looks up the bound pipeline's vertex-input layout, gathers
    /// per-vertex attribute bytes from each bound vertex buffer
    /// per the layout, packs them densely (location-order) into
    /// `last_assembled_vertices`. D.5 turns the packed bytes into
    /// `fill_image_triangle` calls.
    fn dispatch_draw(
        &self,
        target_id: ResourceId,
        state: &PassState,
        cmd: DrawCmd,
        depth_buffer: &mut Option<Vec<f32>>,
        stencil_buffer: &mut Option<Vec<u8>>,
        batch_setups: &mut Vec<TriangleSetup>,
        batch_draws: &mut Vec<OwnedDraw>,
    ) {
        if state.tier2_shader.is_none() {
            self.draws_skipped.fetch_add(1, Ordering::Relaxed);
            log::debug!("Draw on target {target_id} skipped: no Tier-2 pipeline bound");
            return;
        }
        if cmd.vertex_count == 0 {
            log::debug!("Draw on target {target_id} skipped: vertex_count=0");
            return;
        }
        // Primary colour attachment R/B order: a BGRA target needs
        // the FS's RGBA output swapped on store (matches the clear
        // path + sampler).  Looked up once per draw.
        let (swap_rb, srgb_target) = self.images.lock().ok()
            .and_then(|m| m.get(&(target_id.raw() as u64))
                .map(|i| (is_bgra_tex_format(i.tex_format), is_srgb_tex_format(i.tex_format))))
            .unwrap_or((false, false));
        // Rasterizer-discard short-circuit.  Pipeline static
        // wins by default; the cmdbuf can override via
        // `vkCmdSetRasterizerDiscardEnable`.  When discard is
        // active, the daemon has no transform-feedback side
        // effects to model, so dropping the entire dispatch is
        // sound.  (VS still nominally runs in real Vulkan; for
        // tier-2 it's a pure function so skipping is observable
        // only via "nothing painted".)
        let pipeline_discard = state.raster
            .map(|r| r.rasterizer_discard).unwrap_or(false);
        if state.rasterizer_discard_override.unwrap_or(pipeline_discard) {
            self.draws_skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let pipeline_raw = match state.pipeline_raw {
            Some(p) => p,
            None => {
                log::warn!("Draw on target {target_id}: tier2 shader bound but \
                            no pipeline id recorded (impossible state)");
                return;
            }
        };
        // A pipeline with no recorded vertex-input layout is the
        // vertex-less draw case: the VS sources every attribute
        // from built-ins (e.g. a full-screen triangle deriving its
        // positions from `gl_VertexIndex`, drawn with
        // `vkCmdDraw(3, 1, 0, 0)` and no bound vertex buffer). Use
        // an empty `VertexInputState` so `assemble_vertices`
        // produces `vertex_count` zero-stride vertices and the VS
        // runs once per vertex with the right `gl_VertexIndex` —
        // rather than skipping the draw entirely.
        let layout = self.pipeline_layouts.lock().unwrap()
            .get(&pipeline_raw).cloned()
            .unwrap_or_default();

        // Whether any vertex binding is per-instance
        // (VK_VERTEX_INPUT_RATE_INSTANCE).  When so, the
        // assembled bytes differ per instance and must be
        // rebuilt inside the instance loop; otherwise a single
        // assembly is shared across all instances (the hot path).
        let any_per_instance = layout.bindings.iter().any(|b| b.per_instance);

        // Vertices are packed to the bound vertex shader's own input
        // layout (zeros for an input with no attribute); a vertex shader
        // whose layout can't be read draws nothing.
        let vs_inputs = match state.tier2_vs_shader.map(|id| self.registry.vs_inputs(id)) {
            None => None,
            Some(Some(l)) => Some(l),
            Some(None) => {
                log::warn!("Draw on target {target_id}: vertex shader inputs refused; draw skipped");
                return;
            }
        };
        let assembled = match self.assemble_vertices(
            &layout, &state.vertex_buffers, cmd.first_vertex, cmd.vertex_count,
            cmd.first_instance, vs_inputs.as_deref(),
        ) {
            Ok(a) => a,
            Err(e) => {
                log::warn!("Draw on target {target_id}: vertex assembly failed: {e}");
                return;
            }
        };

        *self.last_assembled_vertices.lock().unwrap() = Some(assembled.clone());
        self.draws_executed.fetch_add(1, Ordering::Relaxed);

        // D.5: if a Tier-2 VS is bound, treat the assembled
        // bytes as a triangle list and call fill_image_triangle
        // for each triangle. With no VS bound (i.e. only an FS
        // -- the legacy "fullscreen FS fill" pattern), the
        // post-loop fallback in execute_pass handles it.
        let Some(vs_shader_id) = state.tier2_vs_shader else { return };
        let Some(fs_shader_id) = state.tier2_shader else { return };

        let stride = assembled.stride as usize;
        // Primitive topology: dynamic override wins, then
        // pipeline-static, default TriangleList.
        let pipeline_topology = state.raster
            .map(|r| r.topology).unwrap_or_default();
        let topology = state.topology_override.unwrap_or(pipeline_topology);
        let n_verts = assembled.vertex_count as usize;
        let tri_count = match topology {
            PrimitiveTopology::TriangleStrip
            | PrimitiveTopology::TriangleFan => n_verts.saturating_sub(2),
            // Other / TriangleList: floor(n / 3) independent triangles.
            _                                 => n_verts / 3,
        };
        // TriangleList requires vertex_count % 3 == 0 (extras
        // are silently dropped by the floor division above).
        // TriangleStrip needs vertex_count >= 3 (already handled
        // by the saturating_sub).  Both produce 0 triangles
        // safely for malformed input.
        if matches!(topology, PrimitiveTopology::TriangleList) && n_verts % 3 != 0 {
            log::warn!("Draw target={target_id}: vertex_count {} is not a \
                        multiple of 3 under TriangleList; dropping {} trailing \
                        vertices",
                       assembled.vertex_count, n_verts - tri_count * 3);
        }

        // P1b.2 — points / lines take the immediate (non-batched)
        // fill path below; flush any pending triangle batch first so
        // their pixels land in submission order relative to the
        // accumulated triangles.  (Done before the image lock so the
        // flush's own lock doesn't deadlock.)
        if matches!(topology,
            PrimitiveTopology::PointList
            | PrimitiveTopology::LineList
            | PrimitiveTopology::LineStrip)
        {
            self.flush_triangle_batch(target_id, batch_setups, batch_draws,
                depth_buffer, stencil_buffer, state);
        }

        // Fragment-side bindings (textures, uniform block, helper
        // table), gathered before the images lock below: they lock
        // the images themselves.
        // The shader's own SPIR-V decides its table; the client's
        // derivative flag can only add quad re-execution.
        let table_use = self.registry.fs_table_use(fs_shader_id);
        let fs_color_slots = self.registry.fs_color_slots(fs_shader_id);
        let fs_derivatives = self.pipeline_fs_derivatives.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false)
            || table_use.is_some_and(|u| u.derivatives);
        let Some(FragmentBindings {
            vs_uniforms_buf, uniforms_buf, tex_descs, sampler_descs, mip_desc_arrays,
        }) = self.fragment_bindings(target_id, state, vs_shader_id, fs_shader_id, fs_derivatives, table_use) else {
            return;
        };

        // Lock the image storage for the duration of all
        // triangles in this Draw.  For MRT we remove the
        // primary + every secondary colour attachment from
        // the map into owned storages so we can hold N
        // disjoint `&mut` borrows (HashMap can't hand out
        // more than one get_mut at a time); they're
        // re-inserted after the render block.  The lock is
        // held throughout so no other thread reshapes the
        // map or re-creates a removed id mid-draw.
        let depth_only = self.depth_only_target(target_id, state);
        let mut images = self.images.lock().unwrap();
        let mut primary = match images.remove(&(target_id.raw() as u64)).or(depth_only) {
            Some(i) => i,
            None => {
                log::warn!("Draw target={target_id}: target image not registered");
                return;
            }
        };
        let extra_storages: Vec<(u32, ImageStorage)> =
            state.extra_color_targets.iter()
                .filter(|&&e| e as u64 != target_id.raw() as u64)
                .filter_map(|&e| images.remove(&(e as u64)).map(|s| (e, s)))
                .collect();
        let width = primary.width;
        let height = primary.height;
        // Render block: scopes the `&mut` borrows of primary
        // + extra_storages so they end before re-insertion.
        let render_ok = {
        // `pixels` feeds the immediate points/lines fill paths
        // below; triangle draws accumulate into the pass batch and
        // rasterize at flush time, so MRT secondary slices are
        // rebuilt there (not here).
        let pixels = &mut primary.pixels[..];

        // D.6: raster state -> per-draw blend + depth.
        let raster = state.raster.unwrap_or_default();
        // Pipeline-static depth state.
        let static_test  = raster.depth.map(|d| d.test_enable).unwrap_or(false);
        let static_write = raster.depth.map(|d| d.write_enable).unwrap_or(false);
        let static_cmp   = raster.depth
            .map(|d| convert_compare_op(d.compare_op))
            .unwrap_or(CompareOp::Less);
        // Dynamic overrides (`vkCmdSetDepthTestEnable` /
        // `vkCmdSetDepthWriteEnable` /
        // `vkCmdSetDepthCompareOp`) take precedence.  Depth
        // writes additionally gate on the depth test being
        // active (Vulkan spec: write_enable has no effect
        // when the test is off).
        let depth_enabled = state.depth_test_enable_override.unwrap_or(static_test);
        let depth_write   = depth_enabled
            && state.depth_write_enable_override.unwrap_or(static_write);
        let depth_cmp     = state.depth_compare_op_override.unwrap_or(static_cmp);
        // P1b.2 — effective compare op baked into each triangle's
        // setup.  When the depth test is DISABLED, force `Always`
        // (with `depth_write` already false): a single pass-level
        // depth buffer can then be shared across a batch that mixes
        // depth-enabled and depth-disabled draws — the disabled
        // ones read-test-Always (pass) and never write, exactly
        // matching the old "no depth buffer bound" behaviour.
        let eff_depth_cmp = if depth_enabled { depth_cmp } else { CompareOp::Always };
        // Depth bounds test: dynamic + static merge.  An app
        // can toggle the enable flag and adjust the range
        // separately, so the effective `(min, max)` comes
        // from whichever source was most recently set.
        let static_bounds_enable = raster.depth
            .map(|d| d.bounds_test_enable).unwrap_or(false);
        let static_bounds_range  = raster.depth
            .map(|d| (d.min_depth_bounds, d.max_depth_bounds))
            .unwrap_or((0.0, 1.0));
        let bounds_enable = state.bounds_test_enable_override
            .unwrap_or(static_bounds_enable);
        let depth_bounds = if bounds_enable {
            Some(state.bounds_range_override.unwrap_or(static_bounds_range))
        } else { None };
        // Depth bias: enable + factors merge from static +
        // dynamic.  An app can flip enable independently of
        // setting factors and vice versa, so each is its own
        // override.
        let bias_enable = state.depth_bias_enable_override
            .unwrap_or(raster.depth_bias_enable);
        let depth_bias = if bias_enable {
            Some(state.depth_bias_override.unwrap_or((
                raster.depth_bias_constant_factor,
                raster.depth_bias_clamp,
                raster.depth_bias_slope_factor,
            )))
        } else { None };

        // Depth source priority:
        //   1) Persisted depth attachment (BindDepthAttachment)
        //      -> hold depth_images lock for the loop, use the
        //         image's f32 pixels directly.
        //   2) Per-pass scratch buffer (depth-test enabled but
        //      no attachment bound) -- preserves the pre-
        //      attachment behaviour for tests that don't wire
        //      a depth image.
        //   3) None (depth-test disabled).
        let mut depth_lock = if depth_enabled {
            state.depth_attachment.and_then(|id|
                self.depth_images.lock().ok().map(|g| (id, g)))
        } else { None };

        if depth_enabled && depth_lock.is_none() && depth_buffer.is_none() {
            *depth_buffer = Some(vec![
                f32::INFINITY;
                (width as usize) * (height as usize)
            ]);
        }

        // Effective stencil state for this draw.  Merges:
        //   - pipeline-static front/back face data
        //   - pipeline-static `stencil_test_enable`
        //   - dynamic `vkCmdSetStencilTestEnable` override
        //   - dynamic per-field per-face overrides
        //     (`vkCmdSetStencilOp` /
        //     `vkCmdSetStencilCompareMask` /
        //     `vkCmdSetStencilWriteMask` /
        //     `vkCmdSetStencilReference`)
        //
        // No persistent stencil attachment in v1; the per-
        // pass scratch is lazy-allocated to zeros on the
        // first stencil-using draw and reused across draws.
        let stencil_state = compute_effective_stencil(state);
        if stencil_state.is_some() && stencil_buffer.is_none() {
            *stencil_buffer = Some(vec![
                0u8;
                (width as usize) * (height as usize)
            ]);
        }

        // Per-pipeline VS varying-byte count (sum of byte
        // sizes of Location-decorated VS outputs).  Tells
        // fill_image_triangle how many bytes to capture from
        // its vary_scratch + how many f32 lanes to
        // interpolate.  0 = the VS only emits BuiltIn outputs
        // (gl_Position-only); rasterizer takes the null-
        // varyings fast path.
        // At least what the FS reads (lanes past the VS's outputs are
        // zero) and never past the per-vertex capture.
        let varying_f32_count = (self.pipeline_vs_varying_bytes.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(0)
            .max(self.registry.fs_input_bytes(fs_shader_id))
            .min(crate::tier2_registry::MAX_VARYING_BYTES) as usize).div_ceil(4);
        let fs_implicit_lod = self.pipeline_fs_implicit_lod.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false);
        let sample_count = self.pipeline_sample_count.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(1);
        let fs_writes_depth = self.pipeline_fs_writes_depth.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false);
        let fs_discards = self.registry.fs_discards(fs_shader_id);

        // P1b.2: tex_descs / sampler_descs / mip_desc_arrays (the
        // heaps the raw pointers in uniforms_buf reference) are now
        // MOVED into the batch's `OwnedDraw`, which keeps them alive
        // until the pass flush -- so no separate keep-alive binding
        // is needed here (and one would block the move).

        // Convert the captured `SetViewportCmd` (if any) into
        // the rasterizer's `Viewport` shape.  `None` falls
        // back to a fullscreen viewport in `fill_image_triangle`.
        let dt_viewport = state.viewport.map(|v| Viewport {
            x: v.x, y: v.y, width: v.width, height: v.height,
            min_depth: v.min_depth, max_depth: v.max_depth,
        });
        let dt_scissor = state.scissor.map(|s| Scissor {
            x: s.x, y: s.y, width: s.width, height: s.height,
        });
        // ── VS StorageBuffer descriptor table.  An instanced VS
        // reads `instances[gl_InstanceIndex]` from the SSBO the
        // compute stage populated; the vertex shader ABI's
        // trailing `storage_table` param points at a packed array
        // of u64 buffer base pointers indexed by binding.  Build
        // it once per draw from the currently-bound storage
        // buffers (same `BindDescriptors` map compute uses).  We
        // snapshot each bound buffer's bytes into `vs_ssbo_store`
        // — its heap allocations stay put across the move into the
        // tuple, so the raw pointers in `vs_ssbo_table` remain
        // valid for every `build_triangle_setups` call below (the
        // VS runs serially there, before tile rasterization).
        let (vs_ssbo_store, vs_ssbo_table): (Vec<Vec<u8>>, Option<atrium_spv_runtime::SsboTable>) = {
            let bindings = &state.bound_storage_buffers;
            if bindings.is_empty() {
                (Vec::new(), None)
            } else {
                let max_binding = *bindings.keys().max().unwrap() as usize;
                let bufs = self.buffers.lock().unwrap();
                // ABI v5 table: `{ base, size }` per binding (an
                // unbound binding is empty, size 0); the shader sends
                // out-of-bounds accesses to the table's sink.
                let mut store: Vec<Vec<u8>> = vec![Vec::new(); max_binding + 1];
                for (&binding, &buffer_raw) in bindings.iter() {
                    store[binding as usize] = bufs.get(&buffer_raw)
                        .map(|b| b.bytes.clone())
                        .unwrap_or_default();
                }
                let descs: Vec<atrium_spv_runtime::SsboDesc> =
                    store.iter().map(|b| atrium_spv_runtime::SsboDesc::of(b)).collect();
                (store, Some(atrium_spv_runtime::SsboTable::new(&descs)))
            }
        };
        let _ = &vs_ssbo_store; // keep-alive: backs vs_ssbo_table's pointers
        // Instanced draw: replay the whole triangle list once per
        // instance, handing each the index `firstInstance + inst`
        // as gl_InstanceIndex (VS params[5]).  All instances read
        // the same assembled vertex bytes; per-instance geometry
        // comes from the shader reading the index.  instanceCount
        // == 0 is a no-op draw (the `.max(1)` only guards the
        // legacy callers that left the field unset).
        let instance_count = cmd.instance_count.max(1);
        // P1b.2 — accumulate every instance's triangle setups into
        // one batch shared across instances (all share the
        // fragment-side state in `uniforms_buf` / blend / etc.;
        // per-instance geometry is baked into the setups at build).
        let mut all_setups: Vec<TriangleSetup> = Vec::new();
        let mut fs_main_opt = None;
        'instances: for inst in 0..instance_count {
            let instance_index = cmd.first_instance + inst;
            // Per-instance bindings: rebuild the assembled bytes
            // for this instance.  `inst == 0` already matches the
            // `assembled` built above (first_instance), so reuse
            // it; later instances re-gather.  Pure per-vertex
            // draws skip this entirely and share `assembled`.
            let inst_assembled;
            let assembled: &AssembledVertices =
                if any_per_instance && inst > 0 {
                    inst_assembled = match self.assemble_vertices(
                        &layout, &state.vertex_buffers,
                        cmd.first_vertex, cmd.vertex_count, instance_index,
                        vs_inputs.as_deref(),
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            log::warn!("Draw target={target_id}: instance \
                                        {inst} vertex assembly failed: {e}");
                            break 'instances;
                        }
                    };
                    &inst_assembled
                } else {
                    &assembled
                };
        // PointList: rasterize one 1x1 fragment per vertex via
        // the dedicated point path (no triangle assembly).
        if matches!(topology, PrimitiveTopology::PointList) {
            let dp = crate::tier2_registry::DrawPoints {
                vertices: &assembled.bytes,
                stride,
                push_constants: &state.push_constants,
                uniforms: &uniforms_buf,
                varying_f32_count,
                blend_state: raster.blend,
                viewport: dt_viewport,
                depth_write,
                depth_compare_op: eff_depth_cmp,
                instance_index,
                srgb_target,
            };
            let db_ref: Option<&mut [f32]> = if !depth_enabled {
                None
            } else if let Some((id, ref mut guard)) = depth_lock {
                guard.get_mut(&id).map(|d| &mut d.pixels[..])
            } else {
                depth_buffer.as_deref_mut()
            };
            if let Err(e) = self.registry.fill_image_points(
                vs_shader_id, fs_shader_id, &dp, width, height, pixels, db_ref,
            ) {
                log::warn!("Draw target={target_id}: instance {inst} \
                            fill_image_points failed: {e}");
                break 'instances;
            }
            continue 'instances;
        }
        // LineList / LineStrip: one DDA segment per vertex pair
        // (list) or per consecutive vertex pair (strip).
        if matches!(topology,
            PrimitiveTopology::LineList | PrimitiveTopology::LineStrip)
        {
            let strip = matches!(topology, PrimitiveTopology::LineStrip);
            let dp = crate::tier2_registry::DrawPoints {
                vertices: &assembled.bytes,
                stride,
                push_constants: &state.push_constants,
                uniforms: &uniforms_buf,
                varying_f32_count,
                blend_state: raster.blend,
                viewport: dt_viewport,
                depth_write,
                depth_compare_op: eff_depth_cmp,
                instance_index,
                srgb_target,
            };
            let db_ref: Option<&mut [f32]> = if !depth_enabled {
                None
            } else if let Some((id, ref mut guard)) = depth_lock {
                guard.get_mut(&id).map(|d| &mut d.pixels[..])
            } else {
                depth_buffer.as_deref_mut()
            };
            if let Err(e) = self.registry.fill_image_lines(
                vs_shader_id, fs_shader_id, &dp, width, height, pixels, db_ref,
                strip,
            ) {
                log::warn!("Draw target={target_id}: instance {inst} \
                            fill_image_lines failed: {e}");
                break 'instances;
            }
            continue 'instances;
        }
        // P1b.2: build every triangle's setup and accumulate into
        // the pass-level batch; the whole render pass rasterizes in
        // ONE dispatch at flush time.  Per-triangle dt feeds build
        // (carrying its vertex_attrs + primitive_id); per-triangle
        // primitive_id / front_facing / depth+stencil / fs_writes_
        // depth ride inside each setup, while the shared fragment-
        // side state (blend / uniforms / derivatives / sample_count)
        // is snapshotted once into the batch's `OwnedDraw`.
        for t in 0..tri_count {
            // `pv` is the provoking vertex's place in the triple: strip
            // triangle t's is vertex t, fan triangle t's is vertex t + 1.
            let (i0, i1, i2, pv) = match topology {
                PrimitiveTopology::TriangleStrip => if t & 1 == 0 {
                    (t, t + 1, t + 2, 0)
                } else {
                    (t + 1, t, t + 2, 1)
                },
                // Fan: every triangle shares vertex 0.
                PrimitiveTopology::TriangleFan => (0, t + 1, t + 2, 1),
                _ => (3*t, 3*t + 1, 3*t + 2, 0),
            };
            let v0 = &assembled.bytes[i0*stride .. (i0+1)*stride];
            let v1 = &assembled.bytes[i1*stride .. (i1+1)*stride];
            let v2 = &assembled.bytes[i2*stride .. (i2+1)*stride];
            let dt = DrawTriangle {
                vertex_attrs: [v0, v1, v2],
                // Non-indexed: gl_VertexIndex = firstVertex + the
                // vertex's position in draw order (== its slot in
                // the assembled array). Drives vertex-less draws.
                vertex_index: Some([
                    cmd.first_vertex + i0 as u32,
                    cmd.first_vertex + i1 as u32,
                    cmd.first_vertex + i2 as u32,
                ]),
                push_constants: &state.push_constants,
                blend_state: raster.blend,
                blend_extra: &state.blend_extra,
                varying_f32_count,
                uniforms: &uniforms_buf,
                vs_uniforms: &vs_uniforms_buf,
                viewport: dt_viewport,
                scissor: dt_scissor,
                cull_mode: state.cull_mode_override.unwrap_or(raster.cull_mode),
                front_face: state.front_face_override.unwrap_or(raster.front_face),
                depth_write,
                depth_compare_op: eff_depth_cmp,
                depth_bounds,
                stencil: stencil_state,
                depth_bias,
                compute_implicit_lod: fs_implicit_lod
                    && !state.bound_textures.is_empty()
                    && varying_f32_count >= 2,
                sample_count,
                uses_derivatives: fs_derivatives,
                instance_index,
                primitive_id: t as u32,
                fs_writes_depth,
                fs_discards,
                swap_rb,
                color_slots: fs_color_slots,
                provoking_vertex: pv,
                srgb_target,
                vs_storage_table: vs_ssbo_table.as_ref()
                    .map_or(0, |t| t.as_ptr() as usize),
                ..Default::default()
            };
            match self.registry.build_triangle_setups(
                vs_shader_id, fs_shader_id, &dt, width, height,
            ) {
                Ok((mut s, fsm)) => { all_setups.append(&mut s); fs_main_opt = Some(fsm); }
                Err(e) => {
                    log::warn!("Draw target={target_id}: instance {inst} \
                                triangle {t}/{tri_count} build failed: {e}");
                    break 'instances;
                }
            }
        }
        }
        // P1b.2 — snapshot this draw's shared fragment-side state
        // into the pass batch; all its (instanced) triangle setups
        // reference it via `draw_idx`.  The whole pass rasterizes in
        // one dispatch at flush time (`flush_triangle_batch`),
        // amortizing the stripe-split + rayon fan-out across the
        // frame instead of paying it per draw.
        if let Some(fs_main) = fs_main_opt {
            let draw_idx = batch_draws.len() as u32;
            for s in &mut all_setups { s.draw_idx = draw_idx; }
            // Const-fill fast path: evaluate a pixel-invariant FS once now.
            let fs_const_color = if !fs_discards && self.registry.fs_pixel_invariant(fs_shader_id) {
                Some(eval_const_fs(fs_main, &uniforms_buf, &state.push_constants))
            } else { None };
            // Build the per-channel blend LUT once for this draw (const FS +
            // affine-in-dst blend) so the rasterizer blends by table lookup.
            let fs_blend_lut = fs_const_color.filter(|_| raster.blend.enable)
                .and_then(|cc| {
                    let src = if swap_rb { [cc[2], cc[1], cc[0], cc[3]] } else { cc };
                    build_blend_lut(&raster.blend, src, srgb_target)
                });
            // Merge const-fill axis-aligned quads into single rect setups
            // (single coverage, no per-triangle dispatch).  Gated to const +
            // single-sample + non-MRT so the rasterizer always has a CFast
            // to fill the surviving rect with (the twin triangle is dropped).
            if fs_const_color.is_some() && sample_count == 1
                && state.extra_color_targets.is_empty()
            {
                merge_rect_setups(&mut all_setups);
            }
            // Textured rect fast path: a pure texture-blit FS (glyph/sprite)
            // with a single bound texture + single-sample + no MRT.  Merge
            // axis-aligned textured quads into rect setups carrying UV bounds;
            // the rasterizer inlines the sample (no per-pixel fs_main FFI).
            let fs_texblit = if fs_const_color.is_none()
                && !fs_discards
                && sample_count == 1
                && state.extra_color_targets.is_empty()
                && state.bound_textures.len() == 1
                && self.registry.fs_texblit(fs_shader_id)
                && state.bound_textures.keys().next().is_some_and(|&(set, _)|
                    self.registry.fs_image_slots(fs_shader_id).as_deref()
                        == Some(&atrium_spv_ir::ImageSlots::OneSet(set)))
            {
                let binding = state.bound_textures.keys().next().map_or(0, |&(_, b)| b);
                merge_textured_rects(&mut all_setups);
                Some(binding)
            } else { None };
            batch_draws.push(OwnedDraw {
                fs_discards,
                uniforms: uniforms_buf,
                push_constants: state.push_constants.clone(),
                blend_state: raster.blend,
                blend_extra: state.blend_extra.clone(),
                compute_implicit_lod: fs_implicit_lod
                    && !state.bound_textures.is_empty()
                    && varying_f32_count >= 2,
                uses_derivatives: fs_derivatives,
                sample_count,
                swap_rb,
                color_slots: fs_color_slots,
                srgb_target,
                fs_main,
                fs_const_color,
                fs_blend_lut,
                fs_texblit,
                fs_span: self.registry.get(fs_shader_id)
                    .and_then(|s| s.entry_points.fs_span_main),
                _tex_descs: tex_descs,
                _sampler_descs: sampler_descs,
                _mip_desc_arrays: mip_desc_arrays,
            });
            batch_setups.append(&mut all_setups);
        }
        true
        }; // end render block -- pixels / extra_slices borrows end here
        let _ = render_ok;
        // Re-insert the owned attachment storages.
        if primary.kind != TargetKind::None {
            images.insert(target_id.raw() as u64, primary);
        }
        for (eid, st) in extra_storages {
            images.insert(eid as u64, st);
        }
    }

    /// Gather per-vertex attribute bytes for `vertex_count`
    /// vertices starting at `first_vertex`, sourcing each
    /// attribute from the bound buffer at `attr.binding`,
    /// offset `vertex_buffers[binding].offset + first_vertex *
    /// binding_stride + attr.offset`. The output packs attributes
    /// in shader-location order with no padding between them.
    fn assemble_vertices(
        &self,
        layout: &VertexInputState,
        vertex_buffers: &HashMap<u32, BoundVertexBuffer>,
        first_vertex: u32,
        vertex_count: u32,
        instance: u32,
        vs: Option<&[crate::tier2_registry::VsInput]>,
    ) -> Result<AssembledVertices, String> {
        let indices: Vec<u32> = (0..vertex_count)
            .map(|v| first_vertex + v).collect();
        self.assemble_vertices_by_index(layout, vertex_buffers, &indices, instance, vs)
    }

    /// Same as `assemble_vertices` but gathers vertices by an
    /// explicit per-output-slot vertex-index list. `Draw` uses
    /// a contiguous range; `DrawIndexed` builds the list by
    /// walking the bound index buffer + applying `vertex_offset`.
    fn assemble_vertices_by_index(
        &self,
        layout: &VertexInputState,
        vertex_buffers: &HashMap<u32, BoundVertexBuffer>,
        indices: &[u32],
        instance: u32,
        vs: Option<&[crate::tier2_registry::VsInput]>,
    ) -> Result<AssembledVertices, String> {
        // Order attributes by shader location so the packed
        // record is shader-input-order (varying-friendly).
        let mut attrs: Vec<_> = layout.attributes.iter().collect();
        attrs.sort_by_key(|a| a.location);

        let mut out_offsets = Vec::with_capacity(attrs.len() + 1);
        let mut out_stride: u32 = 0;
        for a in &attrs {
            out_offsets.push(out_stride);
            out_stride += a.format.byte_size() as u32;
        }
        out_offsets.push(out_stride);

        let vertex_count = indices.len() as u32;
        let buffers = self.buffers.lock().unwrap();
        let mut bytes = vec![0u8; (vertex_count as usize) * (out_stride as usize)];

        for (v, &global_v) in indices.iter().enumerate() {
            let out_base = v * (out_stride as usize);
            for (ai, a) in attrs.iter().enumerate() {
                let bind = layout.bindings.iter().find(|b| b.binding == a.binding)
                    .ok_or_else(|| format!(
                        "no binding desc for slot {}", a.binding))?;
                let slot = vertex_buffers.get(&a.binding)
                    .ok_or_else(|| format!(
                        "vertex buffer not bound at slot {}", a.binding))?;
                let src = buffers.get(&slot.buffer_raw).ok_or_else(|| format!(
                    "vertex buffer {:#x} not in backend storage", slot.buffer_raw))?;
                // Per-instance bindings (VK_VERTEX_INPUT_RATE_
                // INSTANCE) source every output vertex of this
                // instance from the SAME record -- indexed by the
                // instance number, not the vertex index.  Per-
                // vertex bindings index by the gathered vertex
                // index as before.
                let src_index = if bind.per_instance {
                    instance
                } else {
                    global_v
                };
                let src_off = (slot.offset as usize)
                    + (src_index as usize) * (bind.stride as usize)
                    + (a.offset as usize);
                let src_size = a.format.source_byte_size();
                let packed_size = a.format.byte_size();
                let src_end = src_off + src_size;
                if src_end > src.bytes.len() {
                    return Err(format!(
                        "attribute @location {} (vertex {}) reads bytes \
                         {}..{} past buffer end {}",
                        a.location, global_v, src_off, src_end,
                        src.bytes.len()));
                }
                let out_off = out_base + (out_offsets[ai] as usize);
                let src_bytes = &src.bytes[src_off..src_end];
                let dst_bytes = &mut bytes[out_off..out_off + packed_size];
                // Format-specific decode into the f32 packed
                // stream the VS reads.  SFLOAT formats are
                // already f32; just memcpy.  UNORM formats
                // expand each lane to f32 via `byte / 255.0`.
                match a.format {
                    aqueduct_gpu::VertexFormat::R32Sfloat
                    | aqueduct_gpu::VertexFormat::R32g32Sfloat
                    | aqueduct_gpu::VertexFormat::R32g32b32Sfloat
                    | aqueduct_gpu::VertexFormat::R32g32b32a32Sfloat
                    | aqueduct_gpu::VertexFormat::R32Sint
                    | aqueduct_gpu::VertexFormat::R32Uint
                    | aqueduct_gpu::VertexFormat::R32g32Sint
                    | aqueduct_gpu::VertexFormat::R32g32Uint
                    | aqueduct_gpu::VertexFormat::R32g32b32Sint
                    | aqueduct_gpu::VertexFormat::R32g32b32Uint
                    | aqueduct_gpu::VertexFormat::R32g32b32a32Sint
                    | aqueduct_gpu::VertexFormat::R32g32b32a32Uint => {
                        dst_bytes.copy_from_slice(src_bytes);
                    }
                    aqueduct_gpu::VertexFormat::R8g8b8a8Unorm => {
                        // 4 u8 -> 4 f32, each lane / 255.0.
                        for lane in 0..4 {
                            let v = src_bytes[lane] as f32 / 255.0;
                            let b = v.to_le_bytes();
                            dst_bytes[lane * 4..lane * 4 + 4]
                                .copy_from_slice(&b);
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16g16Sfloat
                    | aqueduct_gpu::VertexFormat::R16g16b16a16Sfloat => {
                        // N f16 -> N f32 (N = packed_size / 4).
                        let lanes = packed_size / 4;
                        for lane in 0..lanes {
                            let h = u16::from_le_bytes(
                                src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            let v = half_to_f32(h);
                            dst_bytes[lane * 4..lane * 4 + 4]
                                .copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::A2b10g10r10Unorm => {
                        // 32-bit packed: R[0..10] G[10..20] B[20..30]
                        // A[30..32].  Normalise R/G/B by 1023, A by 3.
                        let w = u32::from_le_bytes(
                            src_bytes[0..4].try_into().unwrap());
                        let r = (w & 0x3ff) as f32 / 1023.0;
                        let g = ((w >> 10) & 0x3ff) as f32 / 1023.0;
                        let b = ((w >> 20) & 0x3ff) as f32 / 1023.0;
                        let a = ((w >> 30) & 0x3) as f32 / 3.0;
                        for (lane, v) in [r, g, b, a].iter().enumerate() {
                            dst_bytes[lane * 4..lane * 4 + 4]
                                .copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R8Unorm
                    | aqueduct_gpu::VertexFormat::R8g8Unorm => {
                        for (lane, &b) in src_bytes.iter().enumerate() {
                            let v = b as f32 / 255.0;
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R8Snorm
                    | aqueduct_gpu::VertexFormat::R8g8Snorm
                    | aqueduct_gpu::VertexFormat::R8g8b8a8Snorm => {
                        for (lane, &b) in src_bytes.iter().enumerate() {
                            let v = ((b as i8) as f32 / 127.0).max(-1.0);
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R8Uint
                    | aqueduct_gpu::VertexFormat::R8g8Uint
                    | aqueduct_gpu::VertexFormat::R8g8b8a8Uint => {
                        for (lane, &b) in src_bytes.iter().enumerate() {
                            dst_bytes[lane * 4..lane * 4 + 4]
                                .copy_from_slice(&(b as u32).to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R8Sint
                    | aqueduct_gpu::VertexFormat::R8g8Sint
                    | aqueduct_gpu::VertexFormat::R8g8b8a8Sint => {
                        for (lane, &b) in src_bytes.iter().enumerate() {
                            dst_bytes[lane * 4..lane * 4 + 4]
                                .copy_from_slice(&(b as i8 as i32).to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::B8g8r8a8Unorm => {
                        for (lane, &idx) in [2usize, 1, 0, 3].iter().enumerate() {
                            let v = src_bytes[idx] as f32 / 255.0;
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16Unorm
                    | aqueduct_gpu::VertexFormat::R16g16Unorm
                    | aqueduct_gpu::VertexFormat::R16g16b16Unorm
                    | aqueduct_gpu::VertexFormat::R16g16b16a16Unorm => {
                        for lane in 0..(packed_size / 4) {
                            let u = u16::from_le_bytes(src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            let v = u as f32 / 65535.0;
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16Snorm
                    | aqueduct_gpu::VertexFormat::R16g16Snorm
                    | aqueduct_gpu::VertexFormat::R16g16b16Snorm
                    | aqueduct_gpu::VertexFormat::R16g16b16a16Snorm => {
                        for lane in 0..(packed_size / 4) {
                            let s = i16::from_le_bytes(src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            let v = (s as f32 / 32767.0).max(-1.0);
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16Uint
                    | aqueduct_gpu::VertexFormat::R16g16Uint
                    | aqueduct_gpu::VertexFormat::R16g16b16Uint
                    | aqueduct_gpu::VertexFormat::R16g16b16a16Uint => {
                        for lane in 0..(packed_size / 4) {
                            let u = u16::from_le_bytes(src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&(u as u32).to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16Sint
                    | aqueduct_gpu::VertexFormat::R16g16Sint
                    | aqueduct_gpu::VertexFormat::R16g16b16Sint
                    | aqueduct_gpu::VertexFormat::R16g16b16a16Sint => {
                        for lane in 0..(packed_size / 4) {
                            let s = i16::from_le_bytes(src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&(s as i32).to_le_bytes());
                        }
                    }
                    aqueduct_gpu::VertexFormat::R16Sfloat
                    | aqueduct_gpu::VertexFormat::R16g16b16Sfloat => {
                        for lane in 0..(packed_size / 4) {
                            let h = u16::from_le_bytes(src_bytes[lane * 2..lane * 2 + 2].try_into().unwrap());
                            let v = half_to_f32(h);
                            dst_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
        }

        // With no vertex shader bound nothing reads the vertices (the
        // draw stops before shading); they stay in attribute order for
        // `last_assembled_vertices`.
        let Some(vs) = vs else {
            return Ok(AssembledVertices {
                vertex_count, stride: out_stride,
                attribute_offsets: out_offsets, bytes,
            });
        };
        Ok(fit_to_vertex_shader(&attrs.iter().map(|a| a.location).collect::<Vec<_>>(),
            &out_offsets, &bytes, vertex_count, vs))
    }

    /// Read `count` indices from the bound index buffer at
    /// (offset + first_index * index_size), apply
    /// `vertex_offset` (signed add, saturating clamped), and
    /// return the resolved per-output-slot vertex indices.
    /// Read indices out of the bound index buffer + apply
    /// `vertex_offset`.  When `restart_enable` is true, the
    /// type-max sentinel (`0xFFFF` for u16, `0xFFFFFFFF`
    /// for u32) is preserved as `u32::MAX` -- without the
    /// vertex_offset addition -- so the caller can split
    /// the resulting strip into segments.  Pre-condition:
    /// apps that enable primitive restart must not use
    /// the type-max as a "real" vertex index (matches
    /// Vulkan's spec).
    fn gather_indices(
        &self,
        bound: &BoundIndexBuffer,
        first_index: u32,
        count: u32,
        vertex_offset: i32,
        restart_enable: bool,
    ) -> Result<Vec<u32>, String> {
        let buffers = self.buffers.lock().unwrap();
        let src = buffers.get(&bound.buffer_raw)
            .ok_or_else(|| format!(
                "index buffer {:#x} not in backend storage",
                bound.buffer_raw))?;
        let elem_size: usize = match bound.index_type {
            IndexType::Uint8 => 1,
            IndexType::Uint16 => 2,
            IndexType::Uint32 => 4,
        };
        let base = (bound.offset as usize)
            + (first_index as usize) * elem_size;
        let end = base + (count as usize) * elem_size;
        if end > src.bytes.len() {
            return Err(format!(
                "index buffer read {base}..{end} exceeds buffer size {}",
                src.bytes.len()));
        }
        // Per-type restart sentinel value in the buffer.
        let restart_sentinel: u32 = match bound.index_type {
            IndexType::Uint8 => 0xFF,
            IndexType::Uint16 => 0xFFFF,
            IndexType::Uint32 => 0xFFFF_FFFF,
        };
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let off = base + i * elem_size;
            let idx_raw: u32 = match bound.index_type {
                IndexType::Uint8 => u32::from(src.bytes[off]),
                IndexType::Uint16 => u16::from_le_bytes(
                    src.bytes[off..off+2].try_into().unwrap()) as u32,
                IndexType::Uint32 => u32::from_le_bytes(
                    src.bytes[off..off+4].try_into().unwrap()),
            };
            // Primitive-restart: the type-max sentinel
            // bypasses vertex_offset and is preserved as
            // u32::MAX so the dispatcher can split strips.
            if restart_enable && idx_raw == restart_sentinel {
                out.push(u32::MAX);
                continue;
            }
            // Signed add (saturating): vkCmdDrawIndexed treats
            // the result as a u32 vertex index.
            let signed = idx_raw as i64 + vertex_offset as i64;
            if signed < 0 {
                return Err(format!(
                    "index {idx_raw} + vertex_offset {vertex_offset} \
                     wraps below 0"));
            }
            if signed > u32::MAX as i64 {
                return Err(format!(
                    "index {idx_raw} + vertex_offset {vertex_offset} \
                     exceeds u32::MAX"));
            }
            out.push(signed as u32);
        }
        Ok(out)
    }

    /// Dispatch a `vkCmdDispatch` against the bound compute
    /// pipeline. Drives `cs_main` once per (workgroup_id,
    /// local_id) pair, i.e. groupCount[xyz] * local_size[xyz]
    /// total invocations.  Pipeline must be Tier-2-compute-bound
    /// (graphics pipeline bound + Dispatch is a guest bug; we
    /// log and skip).
    fn dispatch_compute(&self, state: &PassState, cmd: DispatchCmd) {
        let Some((shader_id, cs_state)) = state.tier2_compute.clone() else {
            self.draws_skipped.fetch_add(1, Ordering::Relaxed);
            log::debug!("Dispatch skipped: no Tier-2 compute pipeline bound");
            return;
        };
        if cmd.group_count_x == 0 || cmd.group_count_y == 0 || cmd.group_count_z == 0 {
            return;
        }
        let loaded = match self.registry.get(shader_id) {
            Some(l) => l,
            None => {
                log::warn!("Dispatch: shader {shader_id:?} not in registry");
                return;
            }
        };
        let cs_main = match loaded.entry_points.cs_main {
            Some(f) => f,
            None => {
                log::warn!("Dispatch: bound shader {shader_id:?} has no cs_main");
                return;
            }
        };

        let pc_ptr = if state.push_constants.is_empty() {
            std::ptr::null()
        } else { state.push_constants.as_ptr() };

        // Storage-image descriptor table.  When the next
        // dispatch has images bound (via
        // `bind_compute_storage_image`), build an
        // `ImageDesc` table and pass its base in the X0
        // (`uniforms`) cs_main slot.  The `images` lock is
        // held for the whole dispatch so the pixel buffers
        // the ImageDescs point into stay put; `image_descs`
        // must not reallocate after the table references it,
        // so it is filled fully before the table is built.
        let img_bindings: Vec<(u32, u64)> = {
            let mut m = self.compute_image_by_binding.lock().unwrap();
            m.drain().collect()
        };
        // Always allocate the image-table buffer (Arc 150
        // commit 3) -- the bespoke backend's Op::Barrier
        // lowering loads `atrium_barrier` from
        // [X19, #IMG_TABLE_BARRIER_OFFSET], which requires
        // X0 (the image-table base) to be non-null even for
        // shaders that don't use storage images.  Pre-150
        // we passed NULL when no image bindings existed;
        // now we still allocate at least the header so the
        // barrier slot is reachable.
        let images_guard;
        let image_descs: Vec<atrium_spv_runtime::ImageDesc>;
        let mut image_table: Vec<u8>;
        let slot_count = img_bindings.iter()
            .filter(|(b, _)| *b < MAX_TIER2_DESCRIPTOR_BINDINGS)
            .map(|(b, _)| *b as usize + 1)
            .max()
            .unwrap_or(0);
        image_table = atrium_spv_runtime::image_table_buffer(slot_count);

        if !img_bindings.is_empty() && slot_count > 0 {
            images_guard = Some(self.images.lock().unwrap());
            let mut descs: Vec<atrium_spv_runtime::ImageDesc> =
                Vec::with_capacity(slot_count);
            let mut slot_of: Vec<Option<usize>> = vec![None; slot_count];
            for &(binding, image_raw) in &img_bindings {
                if binding >= MAX_TIER2_DESCRIPTOR_BINDINGS { continue; }
                if let Some(img) = images_guard.as_ref().unwrap().get(&image_raw) {
                    let idx = descs.len();
                    descs.push(atrium_spv_runtime::ImageDesc {
                        data: img.pixels.as_ptr() as *mut u8,
                        width: img.width,
                        height: img.height,
                        stride_bytes: img.width * 4,
                        format: atrium_spv_runtime::StorageFormat::Rgba8Unorm
                            as u32,
                        depth: 1,
                        slice_bytes: img.width * img.height * 4,
                        mip_count: 0,
                        mip_descs: std::ptr::null(),
                    });
                    slot_of[binding as usize] = Some(idx);
                }
            }
            // SAFETY: helper fn pointers are static-lifetime
            // statics in atrium-spv-runtime; descs outlive the
            // dispatch (held by `image_descs` below).
            unsafe {
                atrium_spv_runtime::write_image_helper_pointers(
                    &mut image_table,
                    atrium_spv_runtime::atrium_img_read_2d,
                    atrium_spv_runtime::atrium_img_write_2d,
                    atrium_spv_runtime::atrium_img_read_3d,
                    atrium_spv_runtime::atrium_img_write_3d,
                    atrium_spv_runtime::atrium_img_read_2d_lod,
                    atrium_spv_runtime::atrium_img_write_2d_lod,
                    atrium_spv_runtime::atrium_img_read_3d_lod,
                    atrium_spv_runtime::atrium_img_write_3d_lod);
                for (binding, maybe_idx) in slot_of.iter().enumerate() {
                    if let Some(idx) = maybe_idx {
                        atrium_spv_runtime::write_image_descriptor_slot(
                            &mut image_table, binding,
                            &descs[*idx] as *const _);
                    }
                }
            }
            image_descs = descs;
        } else {
            images_guard = None;
            image_descs = Vec::new();
        }

        // Populate the IMG_TABLE_BARRIER_OFFSET slot with the
        // atrium_barrier fn ptr.  The bespoke backend's
        // Op::Barrier lowering emits `ldr x9, [X19, #64]; blr
        // x9` against this slot.  When no barrier is in flight
        // (single-invocation case) atrium_barrier returns
        // immediately, so populating unconditionally is safe
        // for every compute dispatch.  Arc 150.
        // SAFETY: atrium_barrier is a static-lifetime extern
        // "C" function in atrium-spv-runtime.
        unsafe {
            atrium_spv_runtime::write_barrier_helper_ptr(
                &mut image_table,
                atrium_spv_runtime::atrium_barrier,
            );
        }
        let uni_ptr: *const u8 = image_table.as_ptr();
        // CRITICAL: must be a NAMED binding to keep these
        // alive until end of scope.  `let _ = (...)` would
        // drop both immediately -- freeing the `image_descs`
        // Vec's heap while `image_table` still holds raw
        // pointers into it, so cs_main would deref garbage.
        let _retain_image_state = (images_guard, &image_descs);

        let total_invocations = match checked_compute_invocations(
            cmd.group_count_x,
            cmd.group_count_y,
            cmd.group_count_z,
            cs_state.local_size_x,
            cs_state.local_size_y,
            cs_state.local_size_z,
        ) {
            Ok(total) => total,
            Err(reason) => {
                log::warn!("Dispatch rejected ({reason})");
                return;
            }
        };

        // SSBO output buffer(s) for this dispatch.  Zeroed
        // at the start, mutated by `cs_main` invocations
        // through the `StorageBuffer` storage class.
        //
        // Single-binding (legacy):
        //   X2 = pointer to a single output buffer.
        // Multi-binding (ssbo_binding_count >= 2):
        //   X2 = pointer to a descriptor table -- an array
        //   of u64 pointers, one per binding.  Each binding's
        //   buffer is allocated separately so per-binding
        //   readback works.
        let cap = self.compute_output_capacity.load(Ordering::Relaxed);
        let n_bindings = cs_state.ssbo_binding_count;
        let mut per_binding: Vec<Vec<u8>>;
        // descriptor_table must outlive the dispatch loop --
        // out_ptr borrows from it for the multi-binding case.
        let n_buffers_to_alloc = n_bindings.max(1) as usize;
        per_binding = (0..n_buffers_to_alloc).map(|_| vec![0u8; cap]).collect();
        // Apply pre-fill stash: copy bytes for each binding
        // that has a registered input, then clear the stash
        // so the next dispatch starts clean.
        {
            let mut stash = self.compute_input_by_binding.lock().unwrap();
            for (binding, bytes) in stash.drain() {
                let i = binding as usize;
                if let Some(buf) = per_binding.get_mut(i) {
                    if bytes.len() > buf.len() {
                        buf.resize(bytes.len(), 0);
                    }
                    buf[..bytes.len()].copy_from_slice(&bytes);
                }
            }
        }
        // ABI v5: always a table of `{ base, size }` per binding;
        // the shader bounds-checks every access against `size`.
        // `SsboTable::new` populates `{ sink, atrium_num_workgroups }` at
        // offsets -16 and -8 from `as_ptr()`.
        let descs: Vec<atrium_spv_runtime::SsboDesc> = per_binding.iter_mut()
            .map(|buf| atrium_spv_runtime::SsboDesc::of(buf))
            .collect();
        let ssbo_table = atrium_spv_runtime::SsboTable::new(&descs);
        let out_ptr: *mut u8 = ssbo_table.as_ptr();
        let _retain_ssbo_table = &ssbo_table;

        // Workgroup-parallel dispatch.  Workgroups are
        // independent by Vulkan semantics (no cross-workgroup
        // synchronisation), so we partition the gz/gy/gx grid
        // across worker threads.  Within a workgroup the
        // lz/ly/lx loop stays serial so shared-memory and
        // ControlBarrier semantics are preserved per workgroup.
        //
        // Atomics lower to ARMv8.1 LSE instructions and are
        // race-safe across workgroups.  Each workgroup gets
        // its own zeroed slice of the per-thread workgroup
        // scratch buffer; since invocations within a workgroup
        // run serially on one thread, ControlBarrier is a
        // no-op (the causal order is already total).
        let total_workgroups = (cmd.group_count_x as u64)
            * (cmd.group_count_y as u64)
            * (cmd.group_count_z as u64);
        let n_threads = crate::share::threads().min(total_workgroups as usize).max(1);
        let out_addr = out_ptr as usize;
        let uni_addr = uni_ptr as *const u8 as usize;
        let pc_addr  = pc_ptr  as *const u8 as usize;
        let gx_n = cmd.group_count_x;
        let gy_n = cmd.group_count_y;
        let gz_n = cmd.group_count_z;
        let lx_n = cs_state.local_size_x;
        let ly_n = cs_state.local_size_y;
        let lz_n = cs_state.local_size_z;
        // Arc 150 parallel-lane mode is gated on the shader
        // declaring at least one OpControlBarrier.  Without
        // a barrier the lanes are free-running and any order
        // is spec-legal -- the cheaper serial loop is the
        // right pick AND it gives a deterministic "last-
        // writer wins" ordering for shaders that race on a
        // single SSBO slot (e.g. early bring-up tests that
        // pre-date Arc 150).
        let uses_barrier = cs_state.uses_barrier;
        // Per-workgroup shared-memory scratch size.  Each
        // worker thread owns one buffer of this size, zeroed
        // before every workgroup it runs.
        let wg_bytes = cs_state.workgroup_size as usize;
        let chunk = total_workgroups.div_ceil(n_threads as u64);
        std::thread::scope(|s| {
            for t in 0..n_threads {
                let lo = (t as u64) * chunk;
                let hi = ((t as u64 + 1) * chunk).min(total_workgroups);
                if lo >= hi { continue; }
                s.spawn(move || {
                    let out_ptr = out_addr as *mut u8;
                    let uni_ptr = uni_addr as *const u8;
                    let pc_ptr  = pc_addr  as *const u8;
                    atrium_spv_runtime::set_thread_num_workgroups([gx_n, gy_n, gz_n]);
                    // This thread's private workgroup scratch.
                    let mut wg_buf: Vec<u8> = vec![0u8; wg_bytes];
                    for widx in lo..hi {
                        // Delinearise widx into (gx, gy, gz).
                        let gx = (widx % gx_n as u64) as u32;
                        let gy = ((widx / gx_n as u64) % gy_n as u64) as u32;
                        let gz = (widx / (gx_n as u64 * gy_n as u64)) as u32;
                        let _ = gz_n;
                        // Fresh shared memory per workgroup.
                        for b in wg_buf.iter_mut() { *b = 0; }
                        let wg_ptr = if wg_bytes == 0 {
                            std::ptr::null_mut()
                        } else {
                            wg_buf.as_mut_ptr()
                        };
                        // Lanes within a workgroup execute in
                        // one of two modes:
                        //
                        // (a) Serial -- when lx*ly*lz == 1.  No
                        //     possible cross-lane synchronisation;
                        //     just call cs_main once.  Skips the
                        //     OS-thread spawn overhead for the
                        //     common single-invocation case
                        //     (every Arc 6-149 rung).
                        //
                        // (b) Parallel -- when lx*ly*lz > 1.  One
                        //     std::thread per invocation, sharing
                        //     an Arc<std::sync::Barrier> via the
                        //     atrium-spv-runtime's THREAD_BARRIER
                        //     TLS slot.  atrium_barrier (called
                        //     from compiled cs_main on Op::Barrier)
                        //     reads the TLS and waits, so
                        //     cross-lane shared-memory writes
                        //     before the barrier are visible to
                        //     reads after.  Arc 150 commit 3.
                        let n_lanes = (lx_n * ly_n * lz_n) as usize;
                        if n_lanes == 1 || !uses_barrier {
                            // Serial-within-workgroup path.  Walks
                            // (lz, ly, lx) inside one cs_main call
                            // chain so a shader that races on a
                            // single output gets a stable
                            // "last-writer wins" ordering.
                            for lz in 0..lz_n {
                                for ly in 0..ly_n {
                                    for lx in 0..lx_n {
                                        // SAFETY: cs_main is a dlopened C-ABI function whose signature
                                        // matches CsMain (checked at open time); output buffer +
                                        // descriptor table outlive this scope; `wg_buf` outlives the call.
                                        unsafe {
                                            cs_main(
                                                uni_ptr, pc_ptr, out_ptr,
                                                gx, gy, gz,
                                                lx, ly, lz,
                                                wg_ptr,
                                            );
                                        }
                                    }
                                }
                            }
                        } else {
                            let barrier = std::sync::Arc::new(
                                std::sync::Barrier::new(n_lanes));
                            let uni_a = uni_ptr as usize;
                            let pc_a  = pc_ptr  as usize;
                            let out_a = out_ptr as usize;
                            let wg_a  = wg_ptr  as usize;
                            std::thread::scope(|ws| {
                                for lz in 0..lz_n {
                                    for ly in 0..ly_n {
                                        for lx in 0..lx_n {
                                            let barrier = barrier.clone();
                                            ws.spawn(move || {
                                                atrium_spv_runtime::set_thread_barrier(barrier);
                                                atrium_spv_runtime::set_thread_num_workgroups(
                                                    [gx_n, gy_n, gz_n]);
                                                // SAFETY: same as the
                                                // serial arm above;
                                                // additionally, the
                                                // ImageDesc table base
                                                // (in uni_a) is
                                                // shared-read-only,
                                                // and the per-binding
                                                // output buffers were
                                                // sized at workgroup-
                                                // count granularity
                                                // so cross-lane
                                                // writes within the
                                                // same workgroup are
                                                // a use-pattern the
                                                // shader's atomics +
                                                // barriers manage.
                                                unsafe {
                                                    cs_main(
                                                        uni_a as *const u8,
                                                        pc_a  as *const u8,
                                                        out_a as *mut u8,
                                                        gx, gy, gz,
                                                        lx, ly, lz,
                                                        wg_a as *mut u8,
                                                    );
                                                }
                                                atrium_spv_runtime::clear_thread_num_workgroups();
                                                atrium_spv_runtime::clear_thread_barrier();
                                            });
                                        }
                                    }
                                }
                            });
                        }
                    }
                    atrium_spv_runtime::clear_thread_num_workgroups();
                });
            }
        });
        // Write-back to bound SSBOs.  For every (binding ->
        // buffer_id) the BindDescriptors handler stashed, copy
        // per_binding[b] into buffers[buffer_id].bytes (clamped
        // to the buffer's declared size).  After this point,
        // OP_GPU_BUFFER_READ from the client will see the
        // shader's writes.  Drained: the next dispatch starts
        // with no SSBO bindings until the next
        // vkCmdBindDescriptorSets fires.
        let bound_buffers: Vec<(u32, u64)> = {
            let mut m = self.compute_buffer_by_binding.lock().unwrap();
            m.drain().collect()
        };
        if !bound_buffers.is_empty() {
            let mut buffers = self.buffers.lock().unwrap();
            for (binding, buffer_raw) in bound_buffers {
                let Some(src) = per_binding.get(binding as usize) else {
                    continue;
                };
                let Some(buf) = buffers.get_mut(&(buffer_raw as u32)) else {
                    continue;
                };
                let n = src.len().min(buf.bytes.len());
                buf.bytes[..n].copy_from_slice(&src[..n]);
            }
        }

        if n_bindings >= 2 {
            *self.last_compute_output.lock().unwrap() = None;
            *self.last_compute_outputs_by_binding.lock().unwrap() = per_binding;
        } else {
            *self.last_compute_output.lock().unwrap() = Some(per_binding.remove(0));
            self.last_compute_outputs_by_binding.lock().unwrap().clear();
        }
        self.cs_invocations.fetch_add(total_invocations, Ordering::Relaxed);
        self.draws_executed.fetch_add(1, Ordering::Relaxed);
    }

    /// Walk the full frame buffer, but only act on ops that
    /// arrive OUTSIDE any render pass: BindPipeline (resolves
    /// to a compute pipeline -> stored), PushConstants
    /// (forwarded into compute uniforms), Dispatch (drives
    /// `dispatch_compute`).  Graphics ops are handled by the
    /// per-pass walker in `execute_pass`.
    fn execute_compute_ops(&self, frame_buf: &[u8], readback_only: bool) {
        let pipeline_compute = self.pipeline_compute.lock().unwrap().clone();
        let mut state = PassState::default();
        pad_push_constants(&mut state.push_constants);
        let mut rp_depth: u32 = 0;
        let mut decoder = FrameDecoder::new(frame_buf);
        while let Ok(Some((op, body))) = decoder.next() {
            match op {
                FrameOp::BeginRenderPass => rp_depth += 1,
                FrameOp::EndRenderPass => {
                    rp_depth = rp_depth.saturating_sub(1);
                    // A render pass ends -- any previous
                    // compute-pipeline bind is conventionally
                    // still valid until the next BindPipeline.
                    // No state reset.
                }
                _ if rp_depth > 0 => {
                    // Inside a render pass -- handled by
                    // execute_pass.
                }
                // Two phases over the same frame: the compute
                // DISPATCH sweep runs BEFORE the render passes
                // (so a compute stage that fills an SSBO the
                // vertex shader then reads — the compositor's
                // op-rectangle pattern — produces its data in
                // time), and the readback sweep
                // (`CopyImgToBuf`) runs AFTER, once the passes
                // have drawn.  `readback_only` selects the phase.
                FrameOp::CopyImgToBuf if readback_only =>
                    self.execute_copy_image_to_buffer(body),
                _ if readback_only => {
                    // Readback phase: ignore everything but the
                    // image-to-buffer copies handled above.
                }
                FrameOp::BindPipeline => {
                    if body.len() >= 4 {
                        let raw = u32::from_le_bytes([
                            body[0], body[1], body[2], body[3],
                        ]);
                        state.pipeline_raw = Some(raw);
                        state.tier2_compute = pipeline_compute.get(&raw).cloned();
                    }
                }
                FrameOp::PushConstants => {
                    // Body shape: 4-byte header (stage_mask u8 +
                    // offset u8 + reserved u16) followed by the
                    // payload bytes. Tier-2 ignores stage_mask
                    // and offset for now (the bound shader's
                    // SPIR-V dictates layout already) -- strip
                    // the header so the FS / CS reads its data
                    // from offset 0.
                    if body.len() < 4 {
                        log::warn!("PushConstants body too short \
                                    ({} bytes; need >=4 for header)",
                                   body.len());
                    } else {
                        state.push_constants.clear();
                        state.push_constants.extend_from_slice(&body[4..]);
                        pad_push_constants(&mut state.push_constants);
                    }
                }
                FrameOp::BindDescriptors
                    if aqueduct_gpu::frame::BindDescriptorsCmd::from_bytes(body).is_err() =>
                {
                    log::warn!("malformed BindDescriptors of {} bytes; ignored", body.len());
                }
                FrameOp::BindDescriptors => {
                    // Storage-image descriptor writes feed the
                    // compute image table.  vkCmdBindDescriptorSets
                    // arrives before the Dispatch it applies to.
                    for (binding, image_raw)
                        in parse_bind_descriptors_storage_images(body)
                    {
                        self.bind_compute_storage_image(
                            binding, ResourceId(image_raw));
                    }
                    // Storage-buffer descriptor writes.  Pre-fill
                    // the shader's input slot for this binding
                    // from the buffer's current bytes (so shaders
                    // that read-modify-write see what the client
                    // wrote via OP_GPU_BUFFER_WRITE), and remember
                    // binding -> buffer_id so the post-dispatch
                    // pass can copy the shader's output back into
                    // the buffer.
                    for (binding, buffer_raw)
                        in parse_bind_descriptors_storage_buffers(body)
                    {
                        let bytes = self.buffers.lock().unwrap()
                            .get(&buffer_raw)
                            .map(|b| b.bytes.clone())
                            .unwrap_or_default();
                        self.set_compute_input_for_binding(binding, bytes);
                        self.compute_buffer_by_binding.lock().unwrap()
                            .insert(binding, buffer_raw as u64);
                    }
                }
                FrameOp::Dispatch => match DispatchCmd::from_bytes(body) {
                    Ok(cmd) => self.dispatch_compute(&state, cmd),
                    Err(e) => log::warn!("malformed Dispatch: {e}"),
                },
                // CopyImgToBuf (readback) runs only in the
                // readback phase, handled by the guarded arm above.
                FrameOp::CopyImgToBuf => {}
                FrameOp::FillBuffer => self.execute_fill_buffer(body),
                // CopyBufToImg is handled by the pre-pass
                // walker (see `execute_upload_ops`) so texture
                // uploads land BEFORE the render passes that
                // sample them; we deliberately don't run it
                // again here.
                _ => {}
            }
        }
    }

    /// `FrameOp::CopyImgToBuf` -- image readback into a buffer.
    /// Body shape (from the ICD's `vkCmdCopyImageToBuffer`):
    /// `src_image_id u32 + dst_buffer_id u32 + src_layout u32 +
    /// region_count u32 + per-region 56 B (VkBufferImageCopy)`.
    ///
    /// VkBufferImageCopy layout:
    ///   0   bufferOffset:u64
    ///   8   bufferRowLength:u32     (0 = tight pack at extent.w)
    ///  12   bufferImageHeight:u32   (0 = tight pack at extent.h)
    ///  16   imageSubresource:16 B   (aspectMask/mipLevel/baseArrayLayer/layerCount)
    ///  32   imageOffset:VkOffset3D  (x:i32, y:i32, z:i32)
    ///  44   imageExtent:VkExtent3D  (w:u32, h:u32, d:u32)
    ///
    /// Copies the base level of a 2D image at its own texel size
    /// (`ImageStorage::bytes_per_texel`).  Mip / array / 3D land
    /// when those format paths land too.
    fn execute_copy_image_to_buffer(&self, body: &[u8]) {
        if body.len() < 16 {
            log::warn!("CopyImgToBuf: body too short ({} bytes)", body.len());
            return;
        }
        let src_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let dst_id = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let _src_layout = u32::from_le_bytes(body[8..12].try_into().unwrap());
        let region_count = u32::from_le_bytes(body[12..16].try_into().unwrap());
        if region_count == 0 { return; }

        // Snapshot src pixels under the images lock; drop the
        // lock before touching `buffers` so the two never
        // collide on later concurrent paths.
        let src_snap: Option<(u32, u32, Vec<u8>, usize)> = {
            let images = self.images.lock().unwrap();
            images.get(&(src_id as u64)).map(|img|
                (img.width, img.height, img.pixels.clone(), img.bytes_per_texel))
        };
        let Some((src_w, src_h, src_pixels, bpp)) = src_snap else {
            log::warn!("CopyImgToBuf: src image {src_id} not registered");
            return;
        };
        let src_stride = src_w as usize * bpp;

        let mut buffers = self.buffers.lock().unwrap();
        let Some(dst_buf) = buffers.get_mut(&dst_id) else {
            log::warn!("CopyImgToBuf: dst buffer {dst_id} not registered");
            return;
        };

        for r in 0..region_count as usize {
            let off = 16 + r * 56;
            if off + 56 > body.len() {
                log::warn!("CopyImgToBuf: region {r} truncated");
                break;
            }
            let region = &body[off..off + 56];
            let buf_offset = u64::from_le_bytes(region[0..8].try_into().unwrap()) as usize;
            let buf_row_length = u32::from_le_bytes(region[8..12].try_into().unwrap());
            let img_x = i32::from_le_bytes(region[32..36].try_into().unwrap()).max(0) as u32;
            let img_y = i32::from_le_bytes(region[36..40].try_into().unwrap()).max(0) as u32;
            let ext_w = u32::from_le_bytes(region[44..48].try_into().unwrap());
            let ext_h = u32::from_le_bytes(region[48..52].try_into().unwrap());
            let copy_w = ext_w.min(src_w.saturating_sub(img_x));
            let copy_h = ext_h.min(src_h.saturating_sub(img_y));
            let row_bytes = copy_w as usize * bpp;
            let dst_row_pitch = if buf_row_length == 0 {
                row_bytes
            } else {
                buf_row_length as usize * bpp
            };
            for y in 0..copy_h as usize {
                let src_off = (img_y as usize + y) * src_stride
                    + img_x as usize * bpp;
                let dst_off = buf_offset + y * dst_row_pitch;
                if src_off + row_bytes > src_pixels.len() { break; }
                if dst_off + row_bytes > dst_buf.bytes.len() { break; }
                dst_buf.bytes[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&src_pixels[src_off..src_off + row_bytes]);
            }
        }
    }

    /// `FrameOp::FillBuffer` -- fill a buffer range with a repeated
    /// u32 (`vkCmdFillBuffer`).  Body (28 B): buffer_id u32 @0,
    /// offset u64 @8, size u64 @16 (`u64::MAX` = whole buffer from
    /// offset), data u32 @24.  Vulkan requires `offset` + `size`
    /// 4-aligned, so the fill is a whole number of u32 words.
    fn execute_fill_buffer(&self, body: &[u8]) {
        if body.len() < 28 {
            log::warn!("FillBuffer: body too short ({} bytes)", body.len());
            return;
        }
        let buffer_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let offset = u64::from_le_bytes(body[8..16].try_into().unwrap()) as usize;
        let size   = u64::from_le_bytes(body[16..24].try_into().unwrap());
        let data   = u32::from_le_bytes(body[24..28].try_into().unwrap());
        let mut buffers = self.buffers.lock().unwrap();
        let Some(buf) = buffers.get_mut(&buffer_id) else {
            log::warn!("FillBuffer: buffer {buffer_id} not registered");
            return;
        };
        let len = buf.bytes.len();
        if offset > len { return; }
        let end = if size == u64::MAX {
            len
        } else {
            (offset + size as usize).min(len)
        };
        let word = data.to_le_bytes();
        let mut i = offset;
        while i + 4 <= end {
            buf.bytes[i..i + 4].copy_from_slice(&word);
            i += 4;
        }
    }

    /// Pre-pass walker: process outside-renderpass upload
    /// ops (today: `FrameOp::CopyBufToImg`).  Runs before
    /// `execute_pass` so a frame that uploads texture data
    /// then draws-while-sampling sees the texture content the
    /// app populated.  Single-purpose by design: don't touch
    /// state-tracking ops here (BindPipeline / PushConstants /
    /// BindDescriptors); those are pass-local and live in
    /// `execute_pass` / `execute_compute_ops`.
    fn execute_upload_ops(&self, frame_buf: &[u8]) {
        let mut decoder = FrameDecoder::new(frame_buf);
        let mut rp_depth: u32 = 0;
        while let Ok(Some((op, body))) = decoder.next() {
            match op {
                FrameOp::BeginRenderPass => rp_depth += 1,
                FrameOp::EndRenderPass => {
                    rp_depth = rp_depth.saturating_sub(1);
                }
                _ if rp_depth > 0 => {} // inside RP -- skip
                FrameOp::CopyBufToImg =>
                    self.execute_copy_buffer_to_image(body),
                _ => {}
            }
        }
    }

    /// `FrameOp::CopyBufToImg` -- buffer-to-image copy, the
    /// standard Vulkan path for uploading texture content from
    /// a HOST_VISIBLE staging buffer to a DEVICE_LOCAL image.
    /// Mirror of `execute_copy_image_to_buffer`; same 16-byte
    /// header + 56-byte VkBufferImageCopy regions.  RGBA8 only
    /// (matches `ImageStorage`'s hardcoded 4-bytes-per-pixel
    /// layout); deeper format support lands with the
    /// storage-image format-aware ABI arc.
    fn execute_copy_buffer_to_image(&self, body: &[u8]) {
        if body.len() < 16 {
            log::warn!("CopyBufToImg: body too short ({} bytes)", body.len());
            return;
        }
        let src_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let dst_id = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let _dst_layout = u32::from_le_bytes(body[8..12].try_into().unwrap());
        let region_count = u32::from_le_bytes(body[12..16].try_into().unwrap());
        if region_count == 0 { return; }

        // Snapshot src bytes under the buffers lock; drop the
        // lock before grabbing `images` so they never collide.
        let src_snap: Option<Vec<u8>> = {
            let buffers = self.buffers.lock().unwrap();
            buffers.get(&src_id).map(|b| b.bytes.clone())
        };
        let Some(src_bytes) = src_snap else {
            log::warn!("CopyBufToImg: src buffer {src_id} not registered");
            return;
        };

        let mut images = self.images.lock().unwrap();
        let Some(dst_img) = images.get_mut(&(dst_id as u64)) else {
            log::warn!("CopyBufToImg: dst image {dst_id} not registered");
            return;
        };
        let bpp: usize = dst_img.bytes_per_texel; // 1=R8, 2=RG8, 4=RGBA/BGRA.
        let base_w = dst_img.width;
        let base_h = dst_img.height;

        for r in 0..region_count as usize {
            let off = 16 + r * 56;
            if off + 56 > body.len() {
                log::warn!("CopyBufToImg: region {r} truncated");
                break;
            }
            let region = &body[off..off + 56];
            let buf_offset = u64::from_le_bytes(region[0..8].try_into().unwrap()) as usize;
            let buf_row_length = u32::from_le_bytes(region[8..12].try_into().unwrap());
            // image_subresource (16 B): aspect_mask + mip_level
            // + base_array_layer + layer_count.
            let mip_level = u32::from_le_bytes(region[20..24].try_into().unwrap());
            // A 16K image has 15 levels; anything past the image's own
            // chain would make the lazy mip allocation below push
            // billions of levels.
            if mip_level > 31 - base_w.max(base_h).max(1).leading_zeros() {
                log::warn!("CopyBufToImg: region {r} mip level {mip_level} \
                            past the image's mip chain");
                continue;
            }
            let base_array_layer = u32::from_le_bytes(region[24..28].try_into().unwrap());
            let img_x = i32::from_le_bytes(region[32..36].try_into().unwrap()).max(0) as u32;
            let img_y = i32::from_le_bytes(region[36..40].try_into().unwrap()).max(0) as u32;
            let ext_w = u32::from_le_bytes(region[44..48].try_into().unwrap());
            let ext_h = u32::from_le_bytes(region[48..52].try_into().unwrap());

            // Per-layer byte offset into the base pixel buffer
            // (layer-major).  Only meaningful for mip 0; v1
            // doesn't carry array layers per mip level.
            let layer = base_array_layer.min(dst_img.array_layers.saturating_sub(1));
            let layer_slice_bytes =
                (base_w as usize) * (base_h as usize) * bpp;
            let layer_base_off = (layer as usize) * layer_slice_bytes;

            // Resolve mip target: level 0 writes the base
            // pixels (at the chosen array-layer slice); level
            // >0 lazily allocates a MipLevel entry sized
            // `max(1, base >> level)`.
            let (dst_w, dst_h, layer_off, dst_pixels): (u32, u32, usize, &mut Vec<u8>) = if mip_level == 0 {
                (base_w, base_h, layer_base_off, &mut dst_img.pixels)
            } else {
                let idx = (mip_level - 1) as usize;
                while dst_img.mip_levels.len() <= idx {
                    let next_level = dst_img.mip_levels.len() as u32 + 1;
                    let mw = (base_w >> next_level).max(1);
                    let mh = (base_h >> next_level).max(1);
                    dst_img.mip_levels.push(MipLevel {
                        width: mw, height: mh,
                        pixels: vec![0u8; (mw as usize) * (mh as usize) * bpp],
                    });
                }
                let m = &mut dst_img.mip_levels[idx];
                (m.width, m.height, 0usize, &mut m.pixels)
            };

            let dst_stride = dst_w as usize * bpp;
            let copy_w = ext_w.min(dst_w.saturating_sub(img_x));
            let copy_h = ext_h.min(dst_h.saturating_sub(img_y));
            let row_bytes = copy_w as usize * bpp;
            let src_row_pitch = if buf_row_length == 0 {
                row_bytes
            } else {
                buf_row_length as usize * bpp
            };
            for y in 0..copy_h as usize {
                let dst_off = layer_off
                    + (img_y as usize + y) * dst_stride
                    + img_x as usize * bpp;
                let src_off = buf_offset + y * src_row_pitch;
                if src_off + row_bytes > src_bytes.len() { break; }
                if dst_off + row_bytes > dst_pixels.len() { break; }
                dst_pixels[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&src_bytes[src_off..src_off + row_bytes]);
            }
        }
    }

    /// Dispatch a `DrawIndexed` against the current pass state.
    /// D.3 stub; same shape as `dispatch_draw`. D.8 wires the
    /// index buffer slice.
    fn dispatch_draw_indexed(
        &self,
        target_id: ResourceId,
        state: &PassState,
        cmd: DrawIndexedCmd,
        depth_buffer: &mut Option<Vec<f32>>,
        stencil_buffer: &mut Option<Vec<u8>>,
        batch_setups: &mut Vec<TriangleSetup>,
        batch_draws: &mut Vec<OwnedDraw>,
    ) {
        if state.tier2_shader.is_none() {
            self.draws_skipped.fetch_add(1, Ordering::Relaxed);
            log::debug!("DrawIndexed on target {target_id} skipped: no Tier-2 pipeline bound");
            return;
        }
        if cmd.index_count == 0 { return; }
        // Primary colour attachment R/B order (see dispatch_draw).
        let (swap_rb, srgb_target) = self.images.lock().ok()
            .and_then(|m| m.get(&(target_id.raw() as u64))
                .map(|i| (is_bgra_tex_format(i.tex_format), is_srgb_tex_format(i.tex_format))))
            .unwrap_or((false, false));
        // Rasterizer-discard short-circuit (same shape as
        // dispatch_draw -- see comment there).
        let pipeline_discard = state.raster
            .map(|r| r.rasterizer_discard).unwrap_or(false);
        if state.rasterizer_discard_override.unwrap_or(pipeline_discard) {
            self.draws_skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let bound_idx = match state.index_buffer {
            Some(b) => b,
            None => {
                log::warn!("DrawIndexed on target {target_id}: no index buffer bound");
                return;
            }
        };

        let pipeline_raw = match state.pipeline_raw {
            Some(p) => p,
            None => return,
        };
        // No recorded layout ⇒ vertex-less draw: the VS sources
        // attributes from built-ins. An empty `VertexInputState`
        // assembles zero-stride vertices; the index buffer still
        // supplies the per-vertex `gl_VertexIndex`. (Mirrors the
        // non-indexed `draw` path above.)
        let layout = self.pipeline_layouts.lock().unwrap()
            .get(&pipeline_raw).cloned()
            .unwrap_or_default();

        // Effective primitive-restart enable (dynamic
        // override + pipeline static).  Only meaningful in
        // combination with TriangleStrip topology.
        let pipeline_restart = state.raster
            .map(|r| r.primitive_restart_enable).unwrap_or(false);
        let restart_enable = state.primitive_restart_enable_override
            .unwrap_or(pipeline_restart);

        // Read indices from the bound index buffer, applying
        // vertex_offset (and preserving sentinels when
        // restart is on).
        let raw_indices = match self.gather_indices(
            &bound_idx, cmd.first_index, cmd.index_count, cmd.vertex_offset,
            restart_enable,
        ) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("DrawIndexed target={target_id}: index gather: {e}");
                return;
            }
        };
        // For vertex assembly we need a sentinel-free copy
        // (u32::MAX would be an invalid index into the
        // vertex buffer).  Replace with 0 -- those bytes
        // are placeholder filler; the strip-walk below
        // never reads them because it skips sentinel
        // positions when forming triangles.
        let indices: Vec<u32> = raw_indices.iter()
            .map(|&i| if i == u32::MAX { 0 } else { i })
            .collect();

        let any_per_instance = layout.bindings.iter().any(|b| b.per_instance);

        // Vertices are packed to the bound vertex shader's own input
        // layout (zeros for an input with no attribute); a vertex shader
        // whose layout can't be read draws nothing.
        let vs_inputs = match state.tier2_vs_shader.map(|id| self.registry.vs_inputs(id)) {
            None => None,
            Some(Some(l)) => Some(l),
            Some(None) => {
                log::warn!("DrawIndexed target={target_id}: vertex shader inputs refused; draw skipped");
                return;
            }
        };
        let assembled = match self.assemble_vertices_by_index(
            &layout, &state.vertex_buffers, &indices, cmd.first_instance,
            vs_inputs.as_deref(),
        ) {
            Ok(a) => a,
            Err(e) => {
                log::warn!("DrawIndexed target={target_id}: vertex assembly: {e}");
                return;
            }
        };

        *self.last_assembled_vertices.lock().unwrap() = Some(assembled.clone());
        self.draws_executed.fetch_add(1, Ordering::Relaxed);

        let Some(vs_shader_id) = state.tier2_vs_shader else { return };
        let Some(fs_shader_id) = state.tier2_shader else { return };

        let stride = assembled.stride as usize;
        let pipeline_topology = state.raster
            .map(|r| r.topology).unwrap_or_default();
        let topology = state.topology_override.unwrap_or(pipeline_topology);
        let n_verts = assembled.vertex_count as usize;
        let tri_count = match topology {
            PrimitiveTopology::TriangleStrip
            | PrimitiveTopology::TriangleFan => n_verts.saturating_sub(2),
            _                                 => n_verts / 3,
        };
        if matches!(topology, PrimitiveTopology::TriangleList) && n_verts % 3 != 0 {
            log::warn!("DrawIndexed target={target_id}: index_count {} \
                        is not a multiple of 3 under TriangleList; dropping {} \
                        trailing indices",
                       assembled.vertex_count, n_verts - tri_count * 3);
        }

        // Fragment-side bindings, before the images lock (see
        // dispatch_draw).
        // The shader's own SPIR-V decides its table; the client's
        // derivative flag can only add quad re-execution.
        let table_use = self.registry.fs_table_use(fs_shader_id);
        let fs_color_slots = self.registry.fs_color_slots(fs_shader_id);
        let fs_derivatives = self.pipeline_fs_derivatives.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false)
            || table_use.is_some_and(|u| u.derivatives);
        let Some(FragmentBindings {
            vs_uniforms_buf, uniforms_buf, tex_descs, sampler_descs, mip_desc_arrays,
        }) = self.fragment_bindings(target_id, state, vs_shader_id, fs_shader_id, fs_derivatives, table_use) else {
            return;
        };

        // MRT: same owned-removal pattern as dispatch_draw --
        // see the comment there.
        let depth_only = self.depth_only_target(target_id, state);
        let mut images = self.images.lock().unwrap();
        let primary = match images.remove(&(target_id.raw() as u64)).or(depth_only) {
            Some(i) => i,
            None => {
                log::warn!("DrawIndexed target={target_id}: target image not registered");
                return;
            }
        };
        let extra_storages: Vec<(u32, ImageStorage)> =
            state.extra_color_targets.iter()
                .filter(|&&e| e as u64 != target_id.raw() as u64)
                .filter_map(|&e| images.remove(&(e as u64)).map(|s| (e, s)))
                .collect();
        let width = primary.width;
        let height = primary.height;
        let render_ok = {
        // Indexed draws are triangles-only and accumulate into the
        // pass batch; no pixel/MRT slices are touched here (the
        // flush rebuilds them).  `primary` is still removed +
        // reinserted to read width/height under the images lock.

        let raster = state.raster.unwrap_or_default();
        // Pipeline-static depth state.
        let static_test  = raster.depth.map(|d| d.test_enable).unwrap_or(false);
        let static_write = raster.depth.map(|d| d.write_enable).unwrap_or(false);
        let static_cmp   = raster.depth
            .map(|d| convert_compare_op(d.compare_op))
            .unwrap_or(CompareOp::Less);
        // Dynamic overrides (`vkCmdSetDepthTestEnable` /
        // `vkCmdSetDepthWriteEnable` /
        // `vkCmdSetDepthCompareOp`) take precedence.  Depth
        // writes additionally gate on the depth test being
        // active (Vulkan spec: write_enable has no effect
        // when the test is off).
        let depth_enabled = state.depth_test_enable_override.unwrap_or(static_test);
        let depth_write   = depth_enabled
            && state.depth_write_enable_override.unwrap_or(static_write);
        let depth_cmp     = state.depth_compare_op_override.unwrap_or(static_cmp);
        // P1b.2 — effective compare op baked into each triangle's
        // setup.  When the depth test is DISABLED, force `Always`
        // (with `depth_write` already false): a single pass-level
        // depth buffer can then be shared across a batch that mixes
        // depth-enabled and depth-disabled draws — the disabled
        // ones read-test-Always (pass) and never write, exactly
        // matching the old "no depth buffer bound" behaviour.
        let eff_depth_cmp = if depth_enabled { depth_cmp } else { CompareOp::Always };
        // Depth bounds test: dynamic + static merge.  An app
        // can toggle the enable flag and adjust the range
        // separately, so the effective `(min, max)` comes
        // from whichever source was most recently set.
        let static_bounds_enable = raster.depth
            .map(|d| d.bounds_test_enable).unwrap_or(false);
        let static_bounds_range  = raster.depth
            .map(|d| (d.min_depth_bounds, d.max_depth_bounds))
            .unwrap_or((0.0, 1.0));
        let bounds_enable = state.bounds_test_enable_override
            .unwrap_or(static_bounds_enable);
        let depth_bounds = if bounds_enable {
            Some(state.bounds_range_override.unwrap_or(static_bounds_range))
        } else { None };
        // Depth bias: enable + factors merge from static +
        // dynamic.  An app can flip enable independently of
        // setting factors and vice versa, so each is its own
        // override.
        let bias_enable = state.depth_bias_enable_override
            .unwrap_or(raster.depth_bias_enable);
        let depth_bias = if bias_enable {
            Some(state.depth_bias_override.unwrap_or((
                raster.depth_bias_constant_factor,
                raster.depth_bias_clamp,
                raster.depth_bias_slope_factor,
            )))
        } else { None };
        if depth_enabled && depth_buffer.is_none() {
            *depth_buffer = Some(vec![
                f32::INFINITY;
                (width as usize) * (height as usize)
            ]);
        }
        // Stencil scratch (lazy alloc, mirror of
        // dispatch_draw's setup): the pipeline's face state only
        // when its test (or the dynamic override) is on.
        let stencil_state = compute_effective_stencil(state);
        if stencil_state.is_some() && stencil_buffer.is_none() {
            *stencil_buffer = Some(vec![
                0u8;
                (width as usize) * (height as usize)
            ]);
        }

        // Same varying-bytes plumbing as dispatch_draw -- without
        // this an indexed draw with a VS that emits Location-
        // decorated varyings would crash the FS via null
        // in_varyings_ptr (see Rung H's commit for the long
        // version).
        // At least what the FS reads (lanes past the VS's outputs are
        // zero) and never past the per-vertex capture.
        let varying_f32_count = (self.pipeline_vs_varying_bytes.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(0)
            .max(self.registry.fs_input_bytes(fs_shader_id))
            .min(crate::tier2_registry::MAX_VARYING_BYTES) as usize).div_ceil(4);
        let fs_implicit_lod = self.pipeline_fs_implicit_lod.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false);
        let sample_count = self.pipeline_sample_count.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(1);
        let fs_writes_depth = self.pipeline_fs_writes_depth.lock().unwrap()
            .get(&pipeline_raw).copied().unwrap_or(false);
        let fs_discards = self.registry.fs_discards(fs_shader_id);

        let dt_viewport = state.viewport.map(|v| Viewport {
            x: v.x, y: v.y, width: v.width, height: v.height,
            min_depth: v.min_depth, max_depth: v.max_depth,
        });
        let dt_scissor = state.scissor.map(|s| Scissor {
            x: s.x, y: s.y, width: s.width, height: s.height,
        });

        // Build the list of (i0, i1, i2) triples honouring
        // topology + primitive restart.  Triangle list uses
        // the legacy `(3t, 3t+1, 3t+2)` walk; triangle strip
        // slides a 3-wide window with parity-driven swap,
        // breaking the window on restart sentinels in
        // `raw_indices` (`u32::MAX`).
        // (i0, i1, i2, place of the provoking vertex in the triple).
        let mut triples: Vec<(usize, usize, usize, u8)> =
            Vec::with_capacity(tri_count);
        match topology {
            PrimitiveTopology::TriangleStrip => {
                let mut win: [usize; 3] = [0; 3];
                let mut win_len: usize = 0;
                let mut parity = false;
                for (pos, &raw) in raw_indices.iter().enumerate() {
                    if restart_enable && raw == u32::MAX {
                        win_len = 0; parity = false;
                        continue;
                    }
                    if win_len < 3 {
                        win[win_len] = pos;
                        win_len += 1;
                    } else {
                        win[0] = win[1]; win[1] = win[2]; win[2] = pos;
                    }
                    if win_len == 3 {
                        let (a, b, c) = (win[0], win[1], win[2]);
                        triples.push(if parity { (b, a, c, 1) } else { (a, b, c, 0) });
                        parity = !parity;
                    }
                }
            }
            PrimitiveTopology::TriangleFan => {
                // Every triangle shares index-slot 0; restart
                // sentinels reset the fan origin.
                let mut origin: Option<usize> = None;
                let mut prev: Option<usize> = None;
                for (pos, &raw) in raw_indices.iter().enumerate() {
                    if restart_enable && raw == u32::MAX {
                        origin = None; prev = None;
                        continue;
                    }
                    match (origin, prev) {
                        (None, _) => origin = Some(pos),
                        (Some(_), None) => prev = Some(pos),
                        (Some(o), Some(p)) => {
                            triples.push((o, p, pos, 1));
                            prev = Some(pos);
                        }
                    }
                }
            }
            _ => {
                for t in 0..tri_count {
                    triples.push((3*t, 3*t + 1, 3*t + 2, 0));
                }
            }
        }

        // Instanced indexed draw: replay the index list once per
        // instance, handing each `firstInstance + inst` as
        // gl_InstanceIndex.  Mirrors the non-indexed path.
        let instance_count = cmd.instance_count.max(1);
        // P1b.2 — accumulate every instance's triangle setups into
        // one batch shared across instances; flushed pass-wide.
        let mut all_setups: Vec<TriangleSetup> = Vec::new();
        let mut fs_main_opt = None;
        'instances: for inst in 0..instance_count {
            let instance_index = cmd.first_instance + inst;
            // Per-instance bindings: re-gather for this instance
            // (see dispatch_draw for the rationale).
            let inst_assembled;
            let assembled: &AssembledVertices =
                if any_per_instance && inst > 0 {
                    inst_assembled = match self.assemble_vertices_by_index(
                        &layout, &state.vertex_buffers, &indices, instance_index,
                        vs_inputs.as_deref(),
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            log::warn!("DrawIndexed target={target_id}: \
                                        instance {inst} vertex assembly: {e}");
                            break 'instances;
                        }
                    };
                    &inst_assembled
                } else {
                    &assembled
                };
        // P1b.2: batch the index list's triangles into the pass-
        // level accumulator; the whole pass rasterizes in one
        // dispatch at flush time.
        for (prim_idx, &(i0, i1, i2, pv)) in triples.iter().enumerate() {
            let v0 = &assembled.bytes[i0*stride .. (i0+1)*stride];
            let v1 = &assembled.bytes[i1*stride .. (i1+1)*stride];
            let v2 = &assembled.bytes[i2*stride .. (i2+1)*stride];
            let dt = DrawTriangle {
                vertex_attrs: [v0, v1, v2],
                // Indexed: gl_VertexIndex = the index-buffer value
                // for this vertex (vertexOffset already folded in by
                // gather_indices). `indices[iN]` is that value since
                // the assembled array is packed in `indices` order.
                vertex_index: Some([
                    indices[i0], indices[i1], indices[i2],
                ]),
                push_constants: &state.push_constants,
                blend_state: raster.blend,
                blend_extra: &state.blend_extra,
                varying_f32_count,
                uniforms: &uniforms_buf,
                vs_uniforms: &vs_uniforms_buf,
                uses_derivatives: fs_derivatives,
                viewport: dt_viewport,
                scissor: dt_scissor,
                cull_mode: state.cull_mode_override.unwrap_or(raster.cull_mode),
                front_face: state.front_face_override.unwrap_or(raster.front_face),
                depth_write,
                depth_compare_op: eff_depth_cmp,
                depth_bounds,
                stencil: stencil_state,
                depth_bias,
                compute_implicit_lod: fs_implicit_lod
                    && !state.bound_textures.is_empty()
                    && varying_f32_count >= 2,
                sample_count,
                instance_index,
                primitive_id: prim_idx as u32,
                fs_writes_depth,
                fs_discards,
                swap_rb,
                color_slots: fs_color_slots,
                provoking_vertex: pv,
                srgb_target,
                ..Default::default()
            };
            match self.registry.build_triangle_setups(
                vs_shader_id, fs_shader_id, &dt, width, height,
            ) {
                Ok((mut s, fsm)) => { all_setups.append(&mut s); fs_main_opt = Some(fsm); }
                Err(e) => {
                    log::warn!("DrawIndexed target={target_id}: instance {inst} \
                                triangle build failed: {e}");
                    break 'instances;
                }
            }
        }
        }
        // P1b.2 — snapshot this indexed draw's shared fragment-side
        // state into the pass batch; it owns the descriptor storage
        // `uniforms_buf` points into.
        if let Some(fs_main) = fs_main_opt {
            let draw_idx = batch_draws.len() as u32;
            for s in &mut all_setups { s.draw_idx = draw_idx; }
            let fs_const_color = if !fs_discards && self.registry.fs_pixel_invariant(fs_shader_id) {
                Some(eval_const_fs(fs_main, &uniforms_buf, &state.push_constants))
            } else { None };
            let fs_blend_lut = fs_const_color.filter(|_| raster.blend.enable)
                .and_then(|cc| {
                    let src = if swap_rb { [cc[2], cc[1], cc[0], cc[3]] } else { cc };
                    build_blend_lut(&raster.blend, src, srgb_target)
                });
            if fs_const_color.is_some() && sample_count == 1
                && state.extra_color_targets.is_empty()
            {
                merge_rect_setups(&mut all_setups);
            }
            batch_draws.push(OwnedDraw {
                fs_discards,
                uniforms: uniforms_buf,
                push_constants: state.push_constants.clone(),
                blend_state: raster.blend,
                blend_extra: state.blend_extra.clone(),
                compute_implicit_lod: fs_implicit_lod
                    && !state.bound_textures.is_empty()
                    && varying_f32_count >= 2,
                uses_derivatives: fs_derivatives,
                sample_count,
                swap_rb,
                color_slots: fs_color_slots,
                srgb_target,
                fs_main,
                fs_const_color,
                fs_blend_lut,
                fs_texblit: None,
                fs_span: self.registry.get(fs_shader_id)
                    .and_then(|s| s.entry_points.fs_span_main),
                _tex_descs: tex_descs,
                _sampler_descs: sampler_descs,
                _mip_desc_arrays: mip_desc_arrays,
            });
            batch_setups.append(&mut all_setups);
        }
        true
        }; // end render block
        let _ = render_ok;
        if primary.kind != TargetKind::None {
            images.insert(target_id.raw() as u64, primary);
        }
        for (eid, st) in extra_storages {
            images.insert(eid as u64, st);
        }
    }
}

impl Backend for Tier2Backend {
    fn identity(&self) -> BackendId {
        BackendId::new(GpuVendor::Software, 2)
    }
    fn executes_tier2_shaders(&self) -> bool {
        true
    }
    fn caps(&self) -> u64 {
        aqueduct_gpu::HandshakeResponse::CAPS_WIDE_COLOR_TARGETS
    }
    fn max_frame_bytes(&self) -> u32 { 1 << 20 }
    fn max_fences_inflight(&self) -> u32 { 16 }

    fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
        let n = self.submissions.load(Ordering::Relaxed);
        let mut tok = [0u8; 32];
        tok[..8].copy_from_slice(&n.to_le_bytes());
        tok[31] = 0xC2;
        tok
    }

    fn image_created(&self, image_id: ResourceId, width: u32, height: u32) {
        self.image_created_layered(image_id, width, height, 1);
    }

    /// Inline RGBA8 pixel upload into an existing image's storage —
    /// the path the session uses to populate a sampled texture (atlas,
    /// glyph cache) before it's bound as a COMBINED_IMAGE_SAMPLER.
    /// `row_pitch` is the source stride in bytes (0 ⇒ tightly packed
    /// `width*4`); rows are copied into the image's tight `width*4`
    /// layout.  Previously defaulted to "unsupported", so textures
    /// could be bound but never carried real texels through this
    /// backend — fixed here.
    fn image_write_pixels(
        &self, image_id: ResourceId, row_pitch: u32, pixels: &[u8],
    ) -> Result<(), String> {
        let mut images = self.images.lock().unwrap();
        let img = images.get_mut(&(image_id.raw() as u64))
            .ok_or_else(|| format!("image_write_pixels: unknown image {image_id}"))?;
        let dst_pitch = img.width as usize * 4;
        let src_pitch = if row_pitch == 0 { dst_pitch } else { row_pitch as usize };
        let rows = img.height as usize;
        for y in 0..rows {
            let (s0, d0) = (y * src_pitch, y * dst_pitch);
            if s0 + dst_pitch > pixels.len() || d0 + dst_pitch > img.pixels.len() {
                break;
            }
            img.pixels[d0..d0 + dst_pitch]
                .copy_from_slice(&pixels[s0..s0 + dst_pitch]);
        }
        Ok(())
    }

    fn image_created_layered(
        &self, image_id: ResourceId, width: u32, height: u32, array_layers: u32,
    ) {
        if width == 0 || height == 0 { return; }
        const MAX_DIM: u32 = 16 * 1024;
        // Vulkan's typical maxImageArrayLayers, and a 1 GiB ceiling on
        // one image (16-byte texels included) so a client can't make
        // the host allocate without bound.
        const MAX_LAYERS: u32 = 2048;
        const MAX_IMAGE_BYTES: u64 = 1 << 30;
        let layers = array_layers.max(1);
        if width > MAX_DIM || height > MAX_DIM || layers > MAX_LAYERS
            || width as u64 * height as u64 * 16 * layers as u64 > MAX_IMAGE_BYTES
        {
            log::warn!("Tier2Backend: image {image_id} {width}x{height}x{layers} \
                        exceeds the size caps");
            return;
        }
        let pixels = vec![0u8;
            (width as usize) * (height as usize) * 4 * (layers as usize)];
        self.images.lock().unwrap().insert(image_id.raw() as u64, ImageStorage {
            width, height, pixels,
            array_layers: layers,
            mip_levels: Vec::new(),
            tex_format: atrium_spv_runtime::TexFormat::Rgba8Unorm as u32,
            bytes_per_texel: 4,
            kind: TargetKind::Unorm8,
        });
    }

    fn set_image_format(&self, image_id: ResourceId, vk_format: u32) {
        let tex = vk_format_to_tex_format(vk_format);
        let bpp = vk_format_bytes_per_texel(vk_format);
        if let Some(img) = self.images.lock().unwrap()
            .get_mut(&(image_id.raw() as u64))
        {
            img.tex_format = tex as u32;
            img.kind = TargetKind::of_vk_format(vk_format);
            // Narrow formats store fewer bytes per texel than the
            // 4-byte default `image_created_layered` allocated.
            // The buffer is freshly zeroed at creation, so resize
            // it to the native footprint before any upload.
            if bpp != img.bytes_per_texel {
                img.bytes_per_texel = bpp;
                let need = (img.width as usize) * (img.height as usize)
                    * bpp * (img.array_layers as usize);
                img.pixels = vec![0u8; need];
            }
        }
    }

    fn image_destroyed(&self, image_id: ResourceId) {
        self.images.lock().unwrap().remove(&(image_id.raw() as u64));
    }

    fn depth_image_created(&self, image_id: ResourceId, width: u32, height: u32) {
        self.register_depth_image(image_id, width, height);
    }

    fn depth_image_destroyed(&self, image_id: ResourceId) {
        self.unregister_depth_image(image_id);
    }

    fn buffer_created(&self, buffer_id: ResourceId, size: u64) {
        // Cap at 256 MiB to bound a misbehaving guest. Real
        // limits are negotiated via OP_GPU_HANDSHAKE in a
        // later phase; this is a safety floor for bring-up.
        const MAX_BYTES: u64 = 256 * 1024 * 1024;
        if size == 0 || size > MAX_BYTES {
            log::warn!("Tier2Backend::buffer_created: buffer {buffer_id} \
                        size {size} out of range (max {MAX_BYTES})");
            return;
        }
        self.buffers.lock().unwrap().insert(buffer_id.raw(), BufferStorage {
            size, bytes: vec![0u8; size as usize],
        });
    }

    fn buffer_destroyed(&self, buffer_id: ResourceId) {
        self.buffers.lock().unwrap().remove(&buffer_id.raw());
    }

    fn sampler_created(
        &self,
        sampler_id:    ResourceId,
        min_filter:    u8,
        mag_filter:    u8,
        mip_filter:    u8,
        address_modes: [u8; 3],
        _max_anisotropy: f32,
        min_lod:       f32,
        max_lod:       f32,
        compare_enable: u8,
        compare_op:    u32,
    ) {
        // The session refuses a NaN or empty LOD range before this; the
        // check stays so the runtime's clamp never sees one. Infinite
        // bounds clamp to [0, 1000].
        if !crate::session::sampler_lod_range_ok(min_lod, max_lod) {
            log::error!("Tier2Backend::sampler_created: sampler {sampler_id} \
                         LOD range [{min_lod}, {max_lod}] refused");
            return;
        }
        let (min_lod, max_lod) =
            (crate::session::clamp_sampler_lod(min_lod), crate::session::clamp_sampler_lod(max_lod));
        // VkFilter -> runtime FilterMode.  Same wire form
        // (0=Nearest, 1=Linear) so the cast is direct.
        let to_filter = |f: u8| -> u32 { f as u32 };
        // VkSamplerAddressMode -> runtime WrapMode.  Mapping:
        //   VK_REPEAT(0)               -> Repeat(1)
        //   VK_MIRRORED_REPEAT(1)      -> Mirror(2)
        //   VK_CLAMP_TO_EDGE(2)        -> ClampToEdge(0)
        //   VK_CLAMP_TO_BORDER(3)      -> ClampToEdge (no border yet)
        //   VK_MIRROR_CLAMP_TO_EDGE(4) -> ClampToEdge
        let to_wrap = |a: u8| -> u32 {
            match a {
                0 => 1, // Repeat
                1 => 2, // Mirror
                _ => 0, // ClampToEdge
            }
        };
        let desc = atrium_spv_runtime::SamplerDesc {
            mag_filter: to_filter(mag_filter),
            min_filter: to_filter(min_filter),
            wrap_s: to_wrap(address_modes[0]),
            wrap_t: to_wrap(address_modes[1]),
            compare_enable: compare_enable as u32,
            compare_op,
            min_lod, max_lod,
            // VkSamplerMipmapMode: 0 NEAREST, 1 LINEAR.
            mip_linear: u32::from(mip_filter == 1),
        };
        self.samplers.lock().unwrap()
            .insert(sampler_id.raw(), desc);
    }

    fn sampler_destroyed(&self, sampler_id: ResourceId) {
        self.samplers.lock().unwrap()
            .remove(&sampler_id.raw());
    }

    fn buffer_write_bytes(
        &self,
        buffer_id: ResourceId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), String> {
        let mut buffers = self.buffers.lock().unwrap();
        let buf = buffers.get_mut(&buffer_id.raw())
            .ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        let end = offset.checked_add(bytes.len() as u64)
            .ok_or_else(|| "buffer write offset+len overflows u64".to_string())?;
        if end > buf.size {
            return Err(format!(
                "buffer write end {end} exceeds size {}", buf.size,
            ));
        }
        let off = offset as usize;
        buf.bytes[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn buffer_read_bytes(
        &self,
        buffer_id: ResourceId,
        offset: u64,
        size: u64,
    ) -> Result<Vec<u8>, String> {
        let buffers = self.buffers.lock().unwrap();
        let buf = buffers.get(&buffer_id.raw())
            .ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        let end = offset.checked_add(size)
            .ok_or_else(|| "buffer read offset+size overflows u64".to_string())?;
        if end > buf.size {
            return Err(format!(
                "buffer read end {end} exceeds size {}", buf.size,
            ));
        }
        let off = offset as usize;
        let sz  = size   as usize;
        Ok(buf.bytes[off..off + sz].to_vec())
    }

    fn submit_frame(
        &self,
        _fence_id: ResourceId,
        _timeline: u64,
        frame_buf: &[u8],
    ) -> bool {
        self.submissions.fetch_add(1, Ordering::Relaxed);

        // Partition into renderpasses (reuses the shared
        // helper used by SoftwareBackend).
        let passes = match crate::backend::partition_renderpasses(frame_buf) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("Tier2Backend::submit_frame: partition error: {e}");
                return true;
            }
        };

        // Pre-pass: upload ops that should land BEFORE the
        // render passes that consume them (e.g.
        // vkCmdCopyBufferToImage uploading texture data before
        // a draw that samples that texture).  Walk the whole
        // frame and execute only CopyBufToImg outside any
        // render pass; the post-pass execute_compute_ops sweep
        // handles everything else, INCLUDING the CopyImgToBuf
        // readback ops that depend on render output.
        //
        // Without this split, an app that does the standard
        // "upload texture, then draw with it" sequence in
        // ONE command buffer would see the texture remain
        // unmodified during the draw -- the post-pass walker
        // would apply the upload AFTER the FS had already run
        // against the cleared texel storage.
        self.execute_upload_ops(frame_buf);

        // Compute DISPATCH sweep — runs BEFORE the render passes.
        // Compute ops live OUTSIDE render passes (partition doesn't
        // slice them), and a compute stage may populate an SSBO the
        // render pass's vertex shader then reads (the compositor's
        // op-rectangle: compute builds the instance buffer, the
        // instanced draw consumes it).  Dispatching before the
        // passes makes that data available in time.
        self.execute_compute_ops(frame_buf, /* readback_only */ false);

        for pass in &passes {
            let pass_bytes = &frame_buf[pass.byte_range.clone()];
            self.execute_pass(pass.target_id, pass_bytes);
        }

        // Readback sweep — runs AFTER the passes: CopyImgToBuf reads
        // the just-rendered colour target into a host buffer.
        self.execute_compute_ops(frame_buf, /* readback_only */ true);
        true
    }

    fn present(
        &self,
        image_id: ResourceId,
        surface_id: u64,
        frame_id: u64,
    ) {
        self.presents.fetch_add(1, Ordering::Relaxed);

        // Snapshot the source image's pixels into the per-
        // surface presented-frames map. In a wired-up
        // deployment this is where the tier-2 backend would
        // forward the pixels onto the Fresco compositor; here
        // it's the test-friendly bring-up shape.
        let snap = {
            let images = self.images.lock().unwrap();
            images.get(&(image_id.raw() as u64)).map(|img| PresentedFrame {
                width: img.width, height: img.height,
                pixels: img.pixels.clone(),
                frame_id,
                // No damage source wired yet (whole-surface present);
                // VK_KHR_incremental_present would populate this (PT.5).
                damage: None,
            })
        };
        if let Some(frame) = snap {
            self.presented_frames.lock().unwrap()
                .insert(surface_id, frame.clone());
            // Fire the registered callback (if any).  The
            // callback runs synchronously; downstream consumers
            // that can't keep up should hand work off through a
            // channel.
            let cb = self.present_callback.lock().unwrap();
            if let Some(f) = cb.as_ref() {
                f(surface_id, &frame);
            }
        } else {
            log::warn!("Tier2Backend::present: image {image_id} not in storage; \
                        skipping snapshot for surface {surface_id}");
        }
    }

    fn bind_pipeline_tier2(
        &self,
        pipeline_id: ResourceId,
        tier2_shader_id: Tier2ShaderId,
    ) {
        self.bind_pipeline(pipeline_id, tier2_shader_id);
    }

    fn bind_pipeline_tier2_vs(
        &self,
        pipeline_id: ResourceId,
        tier2_shader_id: Tier2ShaderId,
    ) {
        self.bind_pipeline_vs(pipeline_id, tier2_shader_id);
    }

    fn bind_pipeline_layout(
        &self,
        pipeline_id: ResourceId,
        layout: VertexInputState,
    ) {
        self.bind_layout(pipeline_id, layout);
    }

    fn bind_pipeline_raster_state(
        &self,
        pipeline_id: ResourceId,
        depth: Option<Tier2DepthState>,
        blend: Option<WireBlendState>,
        blend_extra: &[WireBlendState],
        raster: Option<aqueduct_gpu::Tier2RasterState>,
        topology: aqueduct_gpu::Tier2PrimitiveTopology,
        stencil: Option<aqueduct_gpu::Tier2StencilState>,
        primitive_restart_enable: bool,
    ) {
        self.bind_raster_state(pipeline_id, depth, blend, blend_extra, raster,
                               topology, stencil, primitive_restart_enable);
    }

    fn bind_pipeline_vs_varying_bytes(
        &self,
        pipeline_id: ResourceId,
        bytes: u32,
    ) {
        self.pipeline_vs_varying_bytes.lock().unwrap()
            .insert(pipeline_id.raw(), bytes);
    }

    fn bind_pipeline_fs_implicit_lod(
        &self,
        pipeline_id: ResourceId,
        uses_implicit_lod: bool,
    ) {
        self.pipeline_fs_implicit_lod.lock().unwrap()
            .insert(pipeline_id.raw(), uses_implicit_lod);
    }

    fn bind_pipeline_sample_count(
        &self,
        pipeline_id: ResourceId,
        sample_count: u32,
    ) {
        self.pipeline_sample_count.lock().unwrap()
            .insert(pipeline_id.raw(), sample_count.max(1));
    }

    fn bind_pipeline_fs_derivatives(
        &self,
        pipeline_id: ResourceId,
        uses_derivatives: bool,
    ) {
        self.pipeline_fs_derivatives.lock().unwrap()
            .insert(pipeline_id.raw(), uses_derivatives);
    }

    fn bind_pipeline_fs_writes_depth(
        &self,
        pipeline_id: ResourceId,
        writes_depth: bool,
    ) {
        self.pipeline_fs_writes_depth.lock().unwrap()
            .insert(pipeline_id.raw(), writes_depth);
    }

    fn bind_pipeline_tier2_compute(
        &self,
        pipeline_id: ResourceId,
        tier2_shader_id: Tier2ShaderId,
        compute_state: Tier2ComputeStateBlob,
    ) {
        self.bind_compute_pipeline(pipeline_id, tier2_shader_id, compute_state);
    }
}

/// Merge the pipeline-static stencil state with the per-
/// cmdbuf dynamic overrides (test enable + per-face ops /
/// masks / reference) and return the effective per-draw
/// stencil state.  `None` ⇒ no stencil test runs at all
/// (either the pipeline omitted the depth-stencil block AND
/// the cmdbuf didn't ask for stencil, or the dynamic
/// override explicitly disabled the test).
fn compute_effective_stencil(state: &PassState) -> Option<StencilState> {
    let raster   = state.raster?;
    let test_on  = state.stencil_test_enable_override
        .unwrap_or(raster.stencil_test_enable);
    if !test_on { return None; }
    // Default face state when the pipeline didn't supply
    // one but the dynamic override turned the test on.
    let base = raster.stencil.unwrap_or(StencilState {
        front: StencilFaceState {
            fail_op: StencilOp::Keep,
            pass_op: StencilOp::Keep,
            depth_fail_op: StencilOp::Keep,
            compare_op: CompareOp::Always,
            compare_mask: 0xff,
            write_mask:   0xff,
            reference:    0,
        },
        back: StencilFaceState {
            fail_op: StencilOp::Keep,
            pass_op: StencilOp::Keep,
            depth_fail_op: StencilOp::Keep,
            compare_op: CompareOp::Always,
            compare_mask: 0xff,
            write_mask:   0xff,
            reference:    0,
        },
    });
    Some(StencilState {
        front: state.stencil_front_override.apply(base.front),
        back:  state.stencil_back_override.apply(base.back),
    })
}

/// VkStencilOp wire value -> daemon-local StencilOp.
fn decode_stencil_op(v: u32) -> StencilOp {
    match v {
        0 => StencilOp::Keep,
        1 => StencilOp::Zero,
        2 => StencilOp::Replace,
        3 => StencilOp::IncrementAndClamp,
        4 => StencilOp::DecrementAndClamp,
        5 => StencilOp::Invert,
        6 => StencilOp::IncrementAndWrap,
        7 => StencilOp::DecrementAndWrap,
        _ => StencilOp::Keep,
    }
}

/// VkCompareOp wire value -> daemon-local CompareOp.
fn decode_compare_op(v: u32) -> CompareOp {
    match v {
        0 => CompareOp::Never,
        1 => CompareOp::Less,
        2 => CompareOp::Equal,
        3 => CompareOp::LessOrEqual,
        4 => CompareOp::Greater,
        5 => CompareOp::NotEqual,
        6 => CompareOp::GreaterOrEqual,
        7 => CompareOp::Always,
        _ => CompareOp::Less,
    }
}

/// Decode an IEEE-754 half-precision (binary16) value to
/// f32.  Handles subnormals, infinities, and NaN.  Used by
/// the vertex assembler for `R16G16(B16A16)_SFLOAT`.
pub(crate) fn half_to_f32(h: u16) -> f32 {
    let sign = (h >> 15) & 0x1;
    let exp  = (h >> 10) & 0x1f;
    let mant = h & 0x3ff;
    let sign_f = if sign == 1 { -1.0f32 } else { 1.0f32 };
    match exp {
        0 => {
            // Zero or subnormal: value = mant * 2^-24.
            sign_f * (mant as f32) * (1.0 / 16_777_216.0)
        }
        0x1f => {
            // Inf / NaN.
            if mant == 0 { sign_f * f32::INFINITY } else { f32::NAN }
        }
        _ => {
            // Normal: (1 + mant/1024) * 2^(exp-15).
            let m = 1.0 + (mant as f32) / 1024.0;
            sign_f * m * 2.0f32.powi(exp as i32 - 15)
        }
    }
}

/// Fill an RGBA8 pixel buffer with a single colour (used for
/// BeginRenderPass colour clears).
fn fill_rgba8(pixels: &mut [u8], rgba: [u8; 4]) {
    for px in pixels.chunks_exact_mut(4) {
        px.copy_from_slice(&rgba);
    }
}

/// What [`Tier2Backend::fragment_bindings`] gathers for one draw; the
/// descriptor vectors back raw pointers inside `uniforms_buf`.
struct FragmentBindings {
    vs_uniforms_buf: Vec<u8>,
    uniforms_buf: Vec<u8>,
    tex_descs: Vec<atrium_spv_runtime::TexDesc>,
    sampler_descs: Vec<atrium_spv_runtime::SamplerDesc>,
    mip_desc_arrays: Vec<Vec<atrium_spv_runtime::TexDesc>>,
}

/// Push constants padded with zeros to the whole range a shader may read
/// without a bounds check (`PUSH_CONSTANT_RANGE`), so a pass that set none,
/// or fewer, reads zeros.
fn pad_push_constants(push: &mut Vec<u8>) {
    let range = atrium_spv_ir::PUSH_CONSTANT_RANGE as usize;
    if push.len() < range {
        push.resize(range, 0);
    }
}

/// The uniform block range the ICD advertises
/// (`maxUniformBufferRange`): the frontend refuses any uniform access
/// that can reach past it, dynamic indices at their clamped maximum.
const FS_UNIFORM_BLOCK_RANGE: usize = atrium_spv_ir::UNIFORM_BLOCK_RANGE as usize;

/// Put a fragment shader's uniform block after its descriptor table, at
/// `FS_UNIFORMS_UBO_BASE`, where a shader that samples or takes
/// derivatives reads it.  The table always extends a whole block range
/// past that base (zeros beyond the bound bytes), because uniform loads
/// are not bounded against the buffer: an unbound or short block reads
/// zeros, never past the allocation.  A table with more slots than fit
/// below the base, beside blocks the shader reads, refuses the draw
/// (false).
#[must_use]
fn place_fs_uniform_block(table: &mut Vec<u8>, ubo: &[u8], target_id: ResourceId) -> bool {
    let base = atrium_spv_ir::FS_UNIFORMS_UBO_BASE as usize;
    if table.len() > base && !ubo.is_empty() {
        log::warn!("Draw target={target_id}: descriptor table of {} bytes leaves no \
                    room for the uniform blocks at {base}; draw skipped", table.len());
        return false;
    }
    let end = base + ubo.len().max(FS_UNIFORM_BLOCK_RANGE);
    if table.len() < end {
        table.resize(end, 0);
    }
    table[base..base + ubo.len()].copy_from_slice(ubo);
    true
}

/// The clear words of a `BeginRenderPass` body: the extended body's raw
/// `VkClearValue` words at 12..28 when present, else the 8-bit clear as
/// unorm floats.
fn begin_rp_clear_words(body: &[u8], rgba: [u8; 4]) -> [u32; 4] {
    match body.get(12..28) {
        Some(w) => std::array::from_fn(|i| {
            u32::from_le_bytes([w[i * 4], w[i * 4 + 1], w[i * 4 + 2], w[i * 4 + 3]])
        }),
        None => rgba.map(|c| (f32::from(c) / 255.0).to_bits()),
    }
}

/// Clear every texel of a colour image: 8-bit images take `rgba` (in their
/// own channel order), 32-bit ones the raw clear words.
fn clear_image(img: &mut ImageStorage, rgba: [u8; 4], words: [u32; 4]) {
    match img.kind.clear_texel(words) {
        Some(texel) => {
            for px in img.pixels.chunks_exact_mut(texel.len()) {
                px.copy_from_slice(&texel);
            }
        }
        None => fill_rgba8(&mut img.pixels, clear_bytes_for_format(img.tex_format, rgba)),
    }
}

/// An 8-bit texel for clear words read as floats, sRGB-encoded for an sRGB
/// image and in the image's channel order.
fn unorm8_clear_texel(tex_format: u32, words: [u32; 4]) -> [u8; 4] {
    let srgb = is_srgb_tex_format(tex_format);
    let rgba: [u8; 4] = std::array::from_fn(|i| {
        let v = f32::from_bits(words[i]);
        let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
        let v = if srgb && i < 3 {
            if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
        } else {
            v
        };
        (v * 255.0 + 0.5) as u8
    });
    clear_bytes_for_format(tex_format, rgba)
}

/// The texels of `rect` (clipped to `width` x `height`, layer 0) in an
/// image whose texels are `texel.len()` bytes, set to `texel`.
fn fill_rect(pixels: &mut [u8], width: u32, height: u32, rect: &aqueduct_gpu::ClearRect, texel: &[u8]) {
    let bpt = texel.len();
    if rect.base_array_layer != 0 || rect.layer_count > 1 {
        // Colour and depth images here hold one layer.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            log::warn!("ClearAttachments: layers {}+{} of a one-layer image; \
                        only layer 0 is cleared", rect.base_array_layer, rect.layer_count);
        }
        if rect.base_array_layer != 0 {
            return;
        }
    }
    if bpt == 0 {
        return;
    }
    let x0 = rect.x.max(0) as u32;
    let y0 = rect.y.max(0) as u32;
    let x1 = (i64::from(rect.x) + i64::from(rect.width)).clamp(0, i64::from(width)) as u32;
    let y1 = (i64::from(rect.y) + i64::from(rect.height)).clamp(0, i64::from(height)) as u32;
    for y in y0..y1 {
        let row = y as usize * width as usize * bpt;
        for x in x0..x1 {
            let at = row + x as usize * bpt;
            if let Some(dst) = pixels.get_mut(at..at + bpt) {
                dst.copy_from_slice(texel);
            }
        }
    }
}

fn convert_stencil_op(o: aqueduct_gpu::Tier2StencilOp) -> StencilOp {
    use aqueduct_gpu::Tier2StencilOp as W;
    match o {
        W::Keep              => StencilOp::Keep,
        W::Zero              => StencilOp::Zero,
        W::Replace           => StencilOp::Replace,
        W::IncrementAndClamp => StencilOp::IncrementAndClamp,
        W::DecrementAndClamp => StencilOp::DecrementAndClamp,
        W::Invert            => StencilOp::Invert,
        W::IncrementAndWrap  => StencilOp::IncrementAndWrap,
        W::DecrementAndWrap  => StencilOp::DecrementAndWrap,
    }
}

fn convert_stencil_face(s: aqueduct_gpu::Tier2StencilOpState) -> StencilFaceState {
    StencilFaceState {
        fail_op:       convert_stencil_op(s.fail_op),
        pass_op:       convert_stencil_op(s.pass_op),
        depth_fail_op: convert_stencil_op(s.depth_fail_op),
        compare_op:    convert_compare_op(s.compare_op),
        // Vulkan stencil masks / reference are u32 on the
        // wire but tier-2 stencil is u8 per pixel; truncate.
        compare_mask:  s.compare_mask as u8,
        write_mask:    s.write_mask   as u8,
        reference:     s.reference    as u8,
    }
}

fn convert_compare_op(o: aqueduct_gpu::Tier2CompareOp) -> CompareOp {
    use aqueduct_gpu::Tier2CompareOp as W;
    match o {
        W::Never          => CompareOp::Never,
        W::Less           => CompareOp::Less,
        W::Equal          => CompareOp::Equal,
        W::LessOrEqual    => CompareOp::LessOrEqual,
        W::Greater        => CompareOp::Greater,
        W::NotEqual       => CompareOp::NotEqual,
        W::GreaterOrEqual => CompareOp::GreaterOrEqual,
        W::Always         => CompareOp::Always,
    }
}

fn convert_blend_factor(f: WireBlendFactor) -> BlendFactor {
    match f {
        WireBlendFactor::Zero             => BlendFactor::Zero,
        WireBlendFactor::One              => BlendFactor::One,
        WireBlendFactor::SrcColor         => BlendFactor::SrcColor,
        WireBlendFactor::OneMinusSrcColor => BlendFactor::OneMinusSrcColor,
        WireBlendFactor::DstColor         => BlendFactor::DstColor,
        WireBlendFactor::OneMinusDstColor => BlendFactor::OneMinusDstColor,
        WireBlendFactor::SrcAlpha         => BlendFactor::SrcAlpha,
        WireBlendFactor::OneMinusSrcAlpha => BlendFactor::OneMinusSrcAlpha,
        WireBlendFactor::DstAlpha         => BlendFactor::DstAlpha,
        WireBlendFactor::OneMinusDstAlpha => BlendFactor::OneMinusDstAlpha,
        // Tier-2 CPU rasterizer does not yet evaluate constant blend colors.
        WireBlendFactor::ConstantColor
        | WireBlendFactor::OneMinusConstantColor
        | WireBlendFactor::ConstantAlpha
        | WireBlendFactor::OneMinusConstantAlpha => BlendFactor::Zero,
    }
}

fn convert_blend_op(o: WireBlendOp) -> BlendOp {
    match o {
        WireBlendOp::Add => BlendOp::Add,
    }
}

fn convert_blend_state(s: WireBlendState) -> BlendState {
    BlendState {
        enable: s.enable,
        color: BlendFactorPair {
            src: convert_blend_factor(s.color_src),
            dst: convert_blend_factor(s.color_dst),
        },
        alpha: BlendFactorPair {
            src: convert_blend_factor(s.alpha_src),
            dst: convert_blend_factor(s.alpha_dst),
        },
        color_op: convert_blend_op(s.color_op),
        alpha_op: convert_blend_op(s.alpha_op),
        write_mask: ColorWriteMask {
            r: s.write_mask_rgba[0], g: s.write_mask_rgba[1],
            b: s.write_mask_rgba[2], a: s.write_mask_rgba[3],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::parse_bind_descriptors_storage_images;

    /// Build a BindDescriptors body: 8-byte header + 32-byte
    /// writes `{binding, type, buffer_id, image_id,
    /// sampler_id, offset u64, range u64}`.
    fn body(writes: &[(u32, u32, u32)]) -> Vec<u8> {
        // each write tuple = (binding, descriptor_type, image_id)
        let mut v = Vec::new();
        v.extend_from_slice(&0u32.to_le_bytes());                 // set_index
        v.extend_from_slice(&(writes.len() as u32).to_le_bytes()); // write_count
        for &(binding, dtype, image_id) in writes {
            v.extend_from_slice(&binding.to_le_bytes());
            v.extend_from_slice(&dtype.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());   // buffer_id
            v.extend_from_slice(&image_id.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());   // sampler_id
            v.extend_from_slice(&0u64.to_le_bytes());   // offset
            v.extend_from_slice(&0u64.to_le_bytes());   // range
        }
        v
    }

    #[test]
    fn bind_descriptors_picks_only_storage_images() {
        // type 3 = STORAGE_IMAGE, 7 = STORAGE_BUFFER, 1 = sampler.
        let b = body(&[
            (0, 7, 100),   // SSBO -- ignored
            (1, 3, 200),   // storage image -- kept
            (2, 1, 300),   // sampler -- ignored
            (5, 3, 400),   // storage image -- kept
        ]);
        let got = parse_bind_descriptors_storage_images(&b);
        assert_eq!(got, vec![(1, 200), (5, 400)]);
    }

    #[test]
    fn bind_descriptors_skips_zero_image_id() {
        let b = body(&[(0, 3, 0)]);
        assert!(parse_bind_descriptors_storage_images(&b).is_empty());
    }

    #[test]
    fn bind_descriptors_tolerates_short_and_empty_bodies() {
        assert!(parse_bind_descriptors_storage_images(&[]).is_empty());
        assert!(parse_bind_descriptors_storage_images(&[0u8; 3]).is_empty());
        // Header claims 2 writes but only one is present.
        let mut b = body(&[(1, 3, 200)]);
        b[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse_bind_descriptors_storage_images(&b), vec![(1, 200)]);
    }

    #[test]
    fn bind_descriptors_rejects_excessive_binding_index() {
        let b = body(&[(u32::MAX, 3, 200), (7, 3, 201)]);
        assert_eq!(parse_bind_descriptors_storage_images(&b), vec![(7, 201)]);
    }

    #[test]
    fn checked_compute_invocations_rejects_wraparound_and_zero_local_size() {
        // 65536^4 wraps u64 to 0 under unchecked multiplication, which used to bypass the 2^24 cap.
        assert!(super::checked_compute_invocations(65_536, 65_536, 65_536, 65_536, 1, 1).is_err());
        assert!(super::checked_compute_invocations(1, 1, 1, 0, 1, 1).is_err());
        assert_eq!(super::checked_compute_invocations(4, 4, 1, 8, 8, 1), Ok(1024));
    }
}
