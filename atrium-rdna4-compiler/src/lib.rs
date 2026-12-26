//! atrium-rdna4-compiler — the RDNA4 (GFX12) machine layer of the shader
//! compiler: GIR → RDNA4 machine code (docs/spec/atrium-gpu-ir.md §7).
//!
//! Pipeline: [`isel`] (GIR → machine IR on virtual registers, EXEC-masked
//! control flow) → [`regalloc`] (live intervals with loop extension,
//! first-fit) → [`emit`] (waits, hazards, encoding, branch fixups).
//!
//! G3 scope: compute kernels using storage buffers; all data in VGPRs, lane
//! masks and buffer addresses in SGPRs. Uniform values on the scalar unit,
//! workgroup memory, push constants and subgroup ops come next.

#![warn(missing_docs)]

pub mod asm;
pub mod coalesce;
pub mod emit;
pub mod emit10;
pub mod isel;
pub mod mir;
pub mod regalloc;
pub mod rt;
pub mod spill;
pub mod vertex_fetch;

pub use rt::{
    compile_rt_uber_kernel, compile_rt_uber_kernel_with_bounds,
    compile_rt_uber_kernel_with_local_size, link_rt_uber_gir, link_rt_uber_gir_with_bounds,
    link_rt_uber_gir_with_local_size, RtHitGroup, RtPipelineDesc, RtSbtConfig,
};

use atrium_gir::Function;

/// Compilation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not handled by this backend yet.
    Unsupported(String),
    /// A bug in the compiler.
    Internal(String),
}

/// How resources reach the shader (the interim ABI).
///
/// User SGPRs, in order: for a vertex shader with varyings, the attribute
/// ring's buffer descriptor (4 SGPRs, stride 16 × [`Binary::vs_params`]);
/// for every vertex shader, the draw's first vertex and first instance
/// (`gl_BaseVertex`, `gl_BaseInstance`); then the 64-bit
/// address of each of `buffers`; then, if the shader has push constants,
/// the address of the push-constant block (read with uniform loads).
///
/// * Compute: user SGPRs start at `s0`; the workgroup id is architected
///   (X in `ttmp9`, Y/Z in `ttmp7` halves); `v0` holds the packed local
///   invocation id.
/// * Vertex (an NGG primitive shader, GFX12): `s2` is `gs_tg_info`, `s3`
///   `merged_wave_info`, `s5` the attribute ring offset (512-byte units),
///   user SGPRs start at `s8`; `v0` is the packed
///   primitive, `v3` the vertex id and `v4` the instance id, both counted
///   from zero.
/// * Fragment: user SGPRs start at `s0`, the primitive mask follows them;
///   input VGPRs as [`Binary::ps_input_ena`] says (perspective centre
///   barycentrics in `v0`–`v1` always, then the enabled position
///   components and front face).
#[derive(Debug, Clone)]
pub struct Abi {
    /// Shader stage.
    pub stage: Stage,
    /// Storage buffers in user-SGPR order, as (set, binding).
    pub buffers: Vec<(u32, u32)>,
    /// Images (sampled and storage) in descriptor-table order, as (set, binding).
    pub images: Vec<(u32, u32)>,
    /// Samplers in descriptor-table order, as (set, binding).
    pub samplers: Vec<(u32, u32)>,
    /// Acceleration structures in descriptor-table order, as (set, binding).
    pub accel_structs: Vec<(u32, u32)>,
    /// Descriptor array declarations in deterministic `(set, binding, kind)` order.
    pub descriptor_arrays: Vec<atrium_gir::DescriptorArrayDecl>,
    /// The kernel reads push constants.
    pub push: bool,
    /// When `> 0`, push constants (`1..=8` dwords) are passed inline directly in
    /// user SGPRs starting at `push_sgpr()` instead of a 64-bit `push_va` pointer.
    pub inline_push_dwords: u8,
    /// Compute shader: reads `NumWorkgroups` (three user SGPRs after `push`).
    pub num_workgroups: bool,
    /// Vertex shader: reads `Builtin::DrawIndex` (`base_vertex_sgpr() + 2`).
    pub draw_index: bool,
    /// Vertex/Fragment shader: reads `Builtin::ViewIndex` (`view_index_sgpr()`).
    pub view_index: bool,
    /// True when buffer VAs wouldn't fit inline in 16 user SGPRs or when the shader
    /// uses images, samplers, acceleration structures, or descriptor arrays:
    /// resources are loaded from the 64-bit descriptor table pointer (`desc_table_sgpr`).
    pub descriptor_table: bool,
    /// True when the shader queries SSBO sizes via `OpArrayLength`, appending one `u32` byte
    /// size per buffer after the descriptor-array headers in the descriptor table.
    pub buffer_sizes: bool,
    /// Vertex shader: true when each vertex-binding table entry carries `{ va: u64, size: u64 }`
    /// (`size` clamped to `u32::MAX` in the low 32 bits) for robust OOB vertex-fetch clamping.
    pub vertex_buffer_sizes: bool,
    /// Vertex shader: number of varyings written to the attribute ring.
    pub vs_params: u8,
    /// Vertex shader: export `gs_prim_id` (`v1`) as a per-primitive attribute
    /// to the attribute ring (`PRIM_EXPORT_COUNT = 1`) for a paired fragment
    /// shader that reads `BuiltIn::PrimitiveId`.
    pub gs_prim_export: bool,
    /// GFX10.3 (gfx1036): varyings leave by `EXP PARAMn`, so a vertex
    /// shader has no attribute-ring SGPRs.
    pub gfx10: bool,
    vertex_attributes: Vec<vertex_fetch::VertexAttribute>,
}

impl Abi {
    /// The ABI for `f`: its buffers, images, samplers, and acceleration structures in `(set, binding)` order.
    pub fn for_function(f: &Function) -> Abi {
        let vs_params = if f.stage == Stage::Vertex {
            u8::try_from(
                f.outputs
                    .iter()
                    .filter(|o| matches!(o.kind, atrium_gir::OutputKind::Location(_)))
                    .count(),
            )
            .unwrap_or(u8::MAX)
        } else {
            0
        };
        let num_workgroups = matches!(f.stage, Stage::Compute | Stage::RayGeneration)
            && (region_uses_builtin(&f.body, atrium_gir::Builtin::NumWorkgroups)
                || region_uses_builtin(&f.body, atrium_gir::Builtin::LaunchSize));
        let draw_index = f.stage == Stage::Vertex
            && region_uses_builtin(&f.body, atrium_gir::Builtin::DrawIndex);
        let view_index = matches!(f.stage, Stage::Vertex | Stage::Fragment)
            && region_uses_builtin(&f.body, atrium_gir::Builtin::ViewIndex);
        let mut descriptor_arrays = f.descriptor_arrays.clone();
        descriptor_arrays.sort();
        descriptor_arrays.dedup();
        let mut buffers = f.buffers.clone();
        let buffer_sizes = collect_array_length_buffers(&f.body, &mut buffers);
        buffers.sort();
        buffers.dedup();
        let mut abi = Abi {
            stage: f.stage,
            buffers,
            images: f.images(),
            samplers: f.samplers(),
            accel_structs: f.accel_structs(),
            descriptor_arrays,
            push: f.push_bytes > 0,
            inline_push_dwords: 0,
            num_workgroups,
            draw_index,
            view_index,
            descriptor_table: false,
            buffer_sizes,
            vertex_buffer_sizes: false,
            vs_params,
            gs_prim_export: false,
            gfx10: false,
            vertex_attributes: vec![],
        };
        abi.promote_descriptor_table_if_needed();
        abi
    }
    /// Switch to descriptor-table mode whenever inline buffer VAs wouldn't fit in 16 user SGPRs
    /// or the shader uses images, samplers, acceleration structures, descriptor arrays, or `OpArrayLength`.
    pub fn promote_descriptor_table_if_needed(&mut self) {
        if !self.images.is_empty()
            || !self.samplers.is_empty()
            || !self.accel_structs.is_empty()
            || !self.descriptor_arrays.is_empty()
            || self.buffer_sizes
        {
            self.descriptor_table = true;
        } else if !self.buffers.is_empty() && self.user_sgprs_usize() > 16 {
            self.descriptor_table = true;
        }
    }
    /// Enable descriptor-table `u32` buffer byte sizes when reconstructing a cached ABI.
    pub fn with_buffer_sizes(mut self, enabled: bool) -> Self {
        self.buffer_sizes = enabled;
        self.promote_descriptor_table_if_needed();
        self
    }
    /// Enable 16-byte `{ va: u64, size: u64 }` vertex-binding table entries when reconstructing a cached ABI.
    pub fn with_vertex_buffer_sizes(mut self, enabled: bool) -> Self {
        self.vertex_buffer_sizes = enabled;
        self
    }
    /// Configured vertex attributes.
    pub fn vertex_attributes(&self) -> &[vertex_fetch::VertexAttribute] {
        &self.vertex_attributes
    }
    /// Attach vertex attributes when reconstructing a cached ABI.
    pub fn with_vertex_attributes(mut self, attrs: Vec<vertex_fetch::VertexAttribute>) -> Self {
        self.vertex_attributes = attrs;
        self
    }
    /// Use inline user-SGPR push constants (`1..=8` dwords) when `push` is enabled.
    pub fn with_inline_push_dwords(mut self, dwords: u8) -> Self {
        self.inline_push_dwords = dwords;
        if dwords > 0 {
            self.push = true;
        }
        self
    }
    /// Number of user SGPRs consumed by push constants (inline dwords or 64-bit pointer).
    pub fn push_user_sgprs_usize(&self) -> usize {
        if self.inline_push_dwords > 0 {
            usize::from(self.inline_push_dwords)
        } else {
            2 * usize::from(self.push)
        }
    }
    /// Construct an [`Abi`] from all fields (used by deserializing pipeline caches).
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        stage: Stage,
        buffers: Vec<(u32, u32)>,
        images: Vec<(u32, u32)>,
        samplers: Vec<(u32, u32)>,
        accel_structs: Vec<(u32, u32)>,
        descriptor_arrays: Vec<atrium_gir::DescriptorArrayDecl>,
        push: bool,
        num_workgroups: bool,
        draw_index: bool,
        view_index: bool,
        descriptor_table: bool,
        vs_params: u8,
        gs_prim_export: bool,
        vertex_attributes: Vec<vertex_fetch::VertexAttribute>,
    ) -> Self {
        Self {
            stage,
            buffers,
            images,
            samplers,
            accel_structs,
            descriptor_arrays,
            push,
            inline_push_dwords: 0,
            num_workgroups,
            draw_index,
            view_index,
            descriptor_table,
            buffer_sizes: false,
            vertex_buffer_sizes: false,
            vs_params,
            gs_prim_export,
            gfx10: false,
            vertex_attributes,
        }
    }
    /// Sorted unique vertex buffer binding indices (0..=3) referenced by `vertex_attributes`.
    pub fn vertex_bindings(&self) -> Vec<u32> {
        let mut b: Vec<u32> = self.vertex_attributes.iter().map(|a| a.binding).collect();
        b.sort();
        b.dedup();
        b
    }
    /// Number of user SGPRs consumed by buffer/resource addresses (inline buffer pairs, or 1 descriptor-table pointer), in `usize`.
    pub fn buf_user_sgprs_usize(&self) -> usize {
        if self.descriptor_table {
            2
        } else {
            self.buffers.len().saturating_mul(2)
        }
    }
    /// Number of user SGPRs consumed by buffer/resource addresses (inline buffer pairs, or 1 descriptor-table pointer).
    pub fn buf_user_sgprs(&self) -> u8 {
        u8::try_from(self.buf_user_sgprs_usize()).unwrap_or(u8::MAX)
    }
    /// First user SGPR of the descriptor table when `descriptor_table` is true.
    pub fn desc_table_sgpr(&self) -> Option<u8> {
        self.descriptor_table.then(|| self.user_base() + self.fixed_user())
    }
    /// Byte offset of `buffers[index]` (8-byte `u64` VA) inside the descriptor table.
    pub fn desc_buffer_offset(&self, index: usize) -> u32 {
        (index * 8) as u32
    }
    /// Byte offset of the first 32-byte `SQ_IMG_RSRC` image entry (32-byte aligned).
    pub fn desc_images_base(&self) -> u32 {
        ((self.buffers.len() * 8) as u32).next_multiple_of(32)
    }
    /// Byte offset of `images[index]` (32-byte `SQ_IMG_RSRC`) inside the descriptor table.
    pub fn desc_image_offset(&self, index: usize) -> u32 {
        self.desc_images_base() + (index * 32) as u32
    }
    /// Byte offset of the first 16-byte `SQ_IMG_SAMP` sampler entry (16-byte aligned).
    pub fn desc_samplers_base(&self) -> u32 {
        (self.desc_images_base() + (self.images.len() * 32) as u32).next_multiple_of(16)
    }
    /// Byte offset of `samplers[index]` (16-byte `SQ_IMG_SAMP`) inside the descriptor table.
    pub fn desc_sampler_offset(&self, index: usize) -> u32 {
        self.desc_samplers_base() + (index * 16) as u32
    }
    /// Byte offset of the first 16-byte GFX12 BVH8 `SQ_IMG_RSRC` entry (16-byte aligned).
    pub fn desc_accels_base(&self) -> u32 {
        (self.desc_samplers_base() + (self.samplers.len() * 16) as u32).next_multiple_of(16)
    }
    /// Byte offset of `accel_structs[index]` (16-byte BVH8 `SQ_IMG_RSRC`) inside the descriptor table.
    pub fn desc_accel_offset(&self, index: usize) -> u32 {
        self.desc_accels_base() + (index * 16) as u32
    }
    /// Byte offset of the first 16-byte descriptor array header `{ base_va: u64, count: u32, stride: u32 }`.
    pub fn desc_arrays_base(&self) -> u32 {
        (self.desc_accels_base() + (self.accel_structs.len() * 16) as u32).next_multiple_of(16)
    }
    /// Byte offset of `descriptor_arrays[index]` (16-byte header) inside the descriptor table.
    pub fn desc_array_offset(&self, index: usize) -> u32 {
        self.desc_arrays_base() + (index * 16) as u32
    }
    /// Byte offset of the first `u32` buffer byte size (when `buffer_sizes` is true).
    pub fn desc_buffer_sizes_base(&self) -> u32 {
        (self.desc_arrays_base() + (self.descriptor_arrays.len() * 16) as u32).next_multiple_of(4)
    }
    /// Byte offset of `buffers[index]`'s `u32` bound byte size inside the descriptor table.
    pub fn desc_buffer_size_offset(&self, index: usize) -> u32 {
        self.desc_buffer_sizes_base() + (index * 4) as u32
    }
    /// Total byte size of the descriptor table.
    pub fn desc_table_bytes(&self) -> u32 {
        let base = self.desc_buffer_sizes_base();
        if self.buffer_sizes {
            base + (self.buffers.len() * 4) as u32
        } else {
            base
        }
    }
    /// First user SGPR.
    pub fn user_base(&self) -> u8 {
        if self.stage == Stage::Vertex { 8 } else { 0 }
    }
    /// User SGPRs before the buffer addresses (vertex: attribute ring + BaseVertex + BaseInstance [+ DrawIndex] [+ ViewIndex]; fragment: [+ ViewIndex]).
    pub fn fixed_user(&self) -> u8 {
        match self.stage {
            Stage::Vertex => {
                2 + u8::from(self.draw_index) + u8::from(self.view_index) + self.attr_ring_sgprs()
            }
            Stage::Fragment => u8::from(self.view_index),
            _ => 0,
        }
    }
    /// Enable or disable per-primitive `PrimitiveId` attribute export (`gs_prim_export`),
    /// promoting descriptor-table mode if user SGPRs exceed 16.
    pub fn set_gs_prim_export(&mut self, enabled: bool) {
        self.gs_prim_export = self.stage == Stage::Vertex && enabled;
        self.promote_descriptor_table_if_needed();
    }
    /// SGPRs of the attribute ring descriptor (4 when the vertex shader
    /// has varyings or exports `gs_prim_id`, at the first user SGPR).
    pub fn attr_ring_sgprs(&self) -> u8 {
        if !self.gfx10 && (self.vs_params > 0 || self.gs_prim_export) { 4 } else { 0 }
    }
    /// SGPR of `gl_BaseVertex` (vertex shaders; `gl_BaseInstance` follows at `+1`).
    pub fn base_vertex_sgpr(&self) -> u8 {
        self.user_base() + self.attr_ring_sgprs()
    }
    /// SGPR of `gl_DrawIndex` when `self.draw_index` is true (`base_vertex_sgpr() + 2`).
    pub fn draw_index_sgpr(&self) -> Option<u8> {
        (self.stage == Stage::Vertex && self.draw_index).then(|| self.base_vertex_sgpr() + 2)
    }
    /// SGPR of `gl_ViewIndex` when `self.view_index` is true
    /// (Vertex: `base_vertex_sgpr() + 2 + u8::from(self.draw_index)`;
    /// Fragment: `user_base()`).
    pub fn view_index_sgpr(&self) -> Option<u8> {
        if !self.view_index {
            return None;
        }
        match self.stage {
            Stage::Vertex => Some(self.base_vertex_sgpr() + 2 + u8::from(self.draw_index)),
            Stage::Fragment => Some(self.user_base()),
            _ => None,
        }
    }
    /// First SGPR of the single vertex buffer VA when exactly 1 vertex binding is used
    /// and `vertex_buffer_sizes` is false. The pair follows all other user SGPRs.
    pub fn vertex_buffer_sgpr(&self) -> Option<u8> {
        (!self.vertex_buffer_sizes && self.vertex_bindings().len() == 1).then(|| {
            u8::try_from(
                usize::from(self.user_base())
                    + usize::from(self.fixed_user())
                    + self.buf_user_sgprs_usize()
                    + self.push_user_sgprs_usize(),
            )
            .unwrap_or(u8::MAX)
        })
    }
    /// First SGPR of the vertex buffer table when `vertex_buffer_sizes` is true
    /// (`[ { va: u64, size: u64 }; N ]`, 16B per binding) or when more than 1 vertex
    /// binding is used (`[u64; N]`, 8B per binding in sorted binding order).
    pub fn vertex_table_sgpr(&self) -> Option<u8> {
        let bindings_len = self.vertex_bindings().len();
        ((self.vertex_buffer_sizes && bindings_len > 0) || bindings_len > 1).then(|| {
            u8::try_from(
                usize::from(self.user_base())
                    + usize::from(self.fixed_user())
                    + self.buf_user_sgprs_usize()
                    + self.push_user_sgprs_usize(),
            )
            .unwrap_or(u8::MAX)
        })
    }
    /// Number of user SGPRs as `usize` (never wraps `u8`).
    pub fn user_sgprs_usize(&self) -> usize {
        usize::from(self.fixed_user())
            + self.buf_user_sgprs_usize()
            + self.push_user_sgprs_usize()
            + 3 * usize::from(self.num_workgroups)
            + 2 * usize::from(!self.vertex_attributes.is_empty())
    }
    /// Number of user SGPRs.
    pub fn user_sgprs(&self) -> u8 {
        u8::try_from(self.user_sgprs_usize()).unwrap_or(u8::MAX)
    }
    /// SGPR holding the address of `buffers[i]` (first of a pair; only meaningful when `!self.descriptor_table`).
    pub fn buffer_sgpr(&self, i: usize) -> u8 {
        let sgpr = usize::from(self.user_base())
            .saturating_add(usize::from(self.fixed_user()))
            .saturating_add(i.saturating_mul(2));
        u8::try_from(sgpr).unwrap_or(u8::MAX)
    }
    /// First user SGPR of the push-constant block address.
    pub fn push_sgpr(&self) -> Option<u8> {
        self.push.then(|| {
            u8::try_from(
                usize::from(self.user_base())
                    + usize::from(self.fixed_user())
                    + self.buf_user_sgprs_usize(),
            )
            .unwrap_or(u8::MAX)
        })
    }
    /// First user SGPR of the 3-dword `(num_workgroups.x, .y, .z)` grid
    /// dimensions, when the compute shader reads `Builtin::NumWorkgroups`.
    pub fn num_workgroups_sgpr(&self) -> Option<u8> {
        self.num_workgroups.then(|| {
            u8::try_from(
                usize::from(self.user_base())
                    + usize::from(self.fixed_user())
                    + self.buf_user_sgprs_usize()
                    + self.push_user_sgprs_usize(),
            )
            .unwrap_or(u8::MAX)
        })
    }
    /// SGPRs the hardware fills before the shader starts (system and user
    /// SGPRs, and the fragment primitive mask); allocation starts after.
    pub fn input_sgprs(&self) -> u8 {
        u8::try_from(
            usize::from(self.user_base())
                + self.user_sgprs_usize()
                + usize::from(self.stage == Stage::Fragment),
        )
        .unwrap_or(u8::MAX)
    }
}

/// `SPI_PS_INPUT_ENA` bits.
pub mod ps_input {
    /// Perspective barycentrics at the pixel centre (2 VGPRs).
    pub const PERSP_CENTER: u32 = 1 << 1;
    /// Window x of the pixel centre (1 VGPR each, x..w in order).
    pub const POS_X_FLOAT: u32 = 1 << 8;
    /// Window y.
    pub const POS_Y_FLOAT: u32 = 1 << 9;
    /// Depth.
    pub const POS_Z_FLOAT: u32 = 1 << 10;
    /// W (`1/gl_FragCoord.w`).
    pub const POS_W_FLOAT: u32 = 1 << 11;
    /// Front face (sign: front when > 0).
    pub const FRONT_FACE: u32 = 1 << 12;
    /// Linear (no-perspective) barycentrics at the pixel centre (2 VGPRs).
    pub const LINEAR_CENTER: u32 = 1 << 5;
}

/// A compiled kernel.
#[derive(Debug, Clone)]
pub struct Binary {
    /// Machine code.
    pub code: Vec<u32>,
    /// VGPRs per lane.
    pub vgprs: u32,
    /// SGPRs used.
    pub sgprs: u32,
    /// The ABI the code expects.
    pub abi: Abi,
    /// Workgroup size.
    pub local_size: [u32; 3],
    /// Workgroup-shared memory (LDS) in bytes.
    pub lds_bytes: u32,
    /// Scratch (spill) space per lane, in dwords; 0 = the dispatch needs
    /// no scratch.
    pub scratch_dwords: u32,
    /// True when the shader contains a workgroup execution/memory barrier (`MI::Barrier`).
    pub uses_barrier: bool,
    /// True when the shader has a clean divergence-free Wave64-safe machine stream
    /// (`Stage::Compute` with `local_size[0] >= 64`, `wg_threads % 64 == 0`, or straight-line
    /// pure `Stage::Fragment` compiled with `Options::ps_wave64`, with no barriers/LDS/scratch or Wave32-only EXEC/VCC ops).
    pub wave64_safe: bool,
    /// Fragment shaders: `SPI_PS_INPUT_ENA` (and `_ADDR`) for the input
    /// VGPRs the code reads; 0 otherwise.
    pub ps_input_ena: u32,
    /// Graphics: the exports at the end of the shader, as (target, enabled
    /// component mask); position 0 is target 12, primitive 20, MRT n is n,
    /// depth (MRTZ) 8.
    pub exports: Vec<(u8, u8)>,
    /// Vertex shaders: the location of each attribute-ring parameter, in
    /// parameter order (parameter `i` is at byte 16 × `i` of a vertex).
    pub vs_params: Vec<u32>,
    /// Fragment shaders: each `ds_param_load` attribute index's location
    /// and interpolation; `SPI_PS_INPUT_CNTL_i` must point attribute `i`
    /// at the vertex shader's parameter for that location (and set
    /// `FLAT_SHADE` for flat ones).
    pub ps_inputs: Vec<(u32, atrium_gir::Interp)>,
    /// Fragment shaders: true when the shader reads `BuiltIn::PrimitiveId`
    /// via per-primitive attribute slot `ps_inputs.len()`.
    pub ps_primitive_id: bool,
    /// Vertex shaders: true when the shader exports `gs_prim_id` (`v1`)
    /// to the attribute ring at `vs_params.len()`.
    pub gs_prim_export: bool,
}

use atrium_gir::Stage;

fn region_uses_builtin(r: &atrium_gir::Region, builtin: atrium_gir::Builtin) -> bool {
    r.iter().any(|node| match node {
        atrium_gir::Node::Inst(i) => matches!(i.op, atrium_gir::Op::Builtin(b) if b == builtin),
        atrium_gir::Node::If { then, els, .. } => region_uses_builtin(then, builtin) || region_uses_builtin(els, builtin),
        atrium_gir::Node::Loop { body, .. } => region_uses_builtin(body, builtin),
    })
}

fn collect_array_length_buffers(r: &atrium_gir::Region, buffers: &mut Vec<(u32, u32)>) -> bool {
    let mut found = false;
    for node in r {
        match node {
            atrium_gir::Node::Inst(i) => {
                if let atrium_gir::Op::ArrayLength { set, binding, .. } = i.op {
                    found = true;
                    if !buffers.contains(&(set, binding)) {
                        buffers.push((set, binding));
                    }
                }
            }
            atrium_gir::Node::If { then, els, .. } => {
                found |= collect_array_length_buffers(then, buffers);
                found |= collect_array_length_buffers(els, buffers);
            }
            atrium_gir::Node::Loop { body, .. } => {
                found |= collect_array_length_buffers(body, buffers);
            }
        }
    }
    found
}

/// Compile options.
#[derive(Debug, Clone)]
pub struct Options {
    /// gfx1036 vertex shader: send no GS_ALLOC_REQ, for a pipeline with
    /// `VGT_SHADER_STAGES_EN.PRIMGEN_PASSTHRU_NO_MSG` set (radv's way on
    /// Navi23 and later). A diagnostic, off by default.
    pub ngg_no_msg: bool,
    /// VGPR budget per lane (at most 256). Values that do not fit are
    /// spilled to scratch.
    pub max_vgprs: u32,
    /// SGPR budget (at most 106). Values that do not fit spill into
    /// VGPR lanes.
    pub max_sgprs: u32,
    /// When `true` and compiling a clean straight-line `Stage::Fragment` shader,
    /// target Wave64 PS (`S_WQM_B64`); automatically falls back to Wave32 if
    /// the generated machine stream is not Wave64-safe.
    pub ps_wave64: bool,
    /// When `true` alongside FP16 MRT exports, fuse smooth varying interpolation +
    /// F16 packing directly into `V_FMA_MIXLO_F16` / `V_FMA_MIXHI_F16` with DPP16 `P20`.
    pub ps_fma_mix: bool,
    /// When `true`, emit the low-VGPR, coalesced-push, scalar-budget hardware BVH8
    /// `ray_query_proceed` traversal loop (`ATRIUM_RDNA4_RT_FAST_TRAVERSAL`).
    pub rt_fast_traversal: bool,
    /// When `true` alongside `rt_fast_traversal`, enable Wave 23 SoA LDS BVH stack,
    /// dead `RayQuery` VGPR pruning, and box-only skips (`ATRIUM_RDNA4_WAVE23_RT_OPT`).
    pub rt_wave23_opt: bool,
    /// When `true` alongside `rt_wave23_opt`, enable Wave 24 2x-occupancy LDS depth (16),
    /// fast `is_bvh` dispatch, and batched `V_CMP_NE_U32` box pushes (`ATRIUM_RDNA4_WAVE24_RT_OPT`).
    pub rt_wave24_opt: bool,
    /// When `true`, emit GFX12 non-temporal cache hints (`TH_NT = 1`) for straight-line
    /// disjoint streaming compute SSBO loads/stores (`ATRIUM_RDNA4_WAVE25_STREAM_OPT`).
    pub stream_nt_opt: bool,
    /// When `true` alongside `rt_wave24_opt`, alias non-overlapping nested/sequential
    /// `RayQuery` / `TraceRayKHR` LDS traversal stacks to halve multi-bounce LDS usage
    /// (`ATRIUM_RDNA4_WAVE27_RT_MULTIBOUNCE_OPT`).
    pub rt_wave27_opt: bool,
    /// When `true` alongside `rt_fast_traversal`, overflow deep BVH node pushes past the
    /// compact LDS stack into per-lane scratch (`ATRIUM_RDNA4_WAVE31_BVH_SPILL`).
    pub rt_wave31_bvh_spill: bool,
    /// When `true`, pass eligible small push-constant blocks (`<= 32` bytes, 32-bit aligned
    /// scalar/vector `f32`/`i32` loads) inline in user SGPRs instead of a 64-bit `push_va` pointer.
    pub inline_push_constants: bool,
    /// Fragment MRT output remapping: `mrt_remap[logical_loc]` gives the physical
    /// `EXPORT MRTk` slot (`0..3`), or `0xff` to drop exports to an unused attachment.
    /// Defaults to identity `[0, 1, 2, 3]`.
    pub mrt_remap: [u8; 4],
    /// When `true`, bounds-check buffer loads/stores against descriptor byte sizes
    /// (`VK_EXT_pipeline_robustness` / `robustBufferAccess`), returning 0 on OOB loads
    /// and suppressing OOB stores.
    pub robust_buffer_access: bool,
    /// The machine the code is for (default RDNA4).
    pub target: Target,
}

/// The GPU generation a kernel is compiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// RDNA4, GFX12 (gfx1201).
    #[default]
    Gfx12,
    /// RDNA2, GFX10.3 (gfx1036, the Ryzen 7000/9000 iGPU), through
    /// [`emit10`]. Compute: the workgroup id comes in the three SGPRs
    /// after the user SGPRs (`TGID_X/Y/Z_EN`), the local id in `v0`-`v2`
    /// (`TIDIG_COMP_CNT` = 2), and the code needs at least 3 VGPRs.
    /// Vertex shaders are NGG (user SGPRs from s8, vertex id in v5,
    /// varyings by `EXP PARAMn`); pixel shaders interpolate with VINTRP.
    Gfx1036,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_vgprs: 256,
            max_sgprs: 106,
            ps_wave64: false,
            ps_fma_mix: false,
            rt_fast_traversal: true,
            rt_wave23_opt: true,
            rt_wave24_opt: true,
            stream_nt_opt: true,
            rt_wave27_opt: true,
            rt_wave31_bvh_spill: true,
            inline_push_constants: false,
            mrt_remap: [0, 1, 2, 3],
            robust_buffer_access: false,
            target: Target::Gfx12,
            ngg_no_msg: false,
        }
    }
}

/// Compile an optimised GIR kernel.
pub fn compile(f: &Function) -> Result<Binary, Error> {
    compile_with(f, &Options::default())
}

/// [`compile`] with options.
pub fn compile_with(f: &Function, o: &Options) -> Result<Binary, Error> {
    compile_with_abi(f, o, Abi::for_function(f))
}

/// Compile with options and a fragment FP16 export mask (`bit n`: pack `Location(n)` as 2×f16).
pub fn compile_with_fp16(f: &Function, o: &Options, fp16_export_mask: u8) -> Result<Binary, Error> {
    compile_with_abi_fp16(f, o, Abi::for_function(f), fp16_export_mask)
}

/// Maximum descriptor counts accepted in [`compile_with_abi`].
pub const MAX_DESC_BUFFERS: usize = 512;
/// Maximum image descriptors in the descriptor table.
pub const MAX_DESC_IMAGES: usize = 1024;
/// Maximum sampler descriptors in the descriptor table.
pub const MAX_DESC_SAMPLERS: usize = 256;
/// Maximum acceleration-structure descriptors in the descriptor table.
pub const MAX_DESC_ACCEL_STRUCTS: usize = 64;
/// Maximum descriptor array headers in the descriptor table.
pub const MAX_DESC_ARRAYS: usize = 512;

/// Compile `f` using an explicit [`Abi`] (used by [`vertex_fetch`] and custom pipelines).
pub fn compile_with_abi(f: &Function, o: &Options, abi: Abi) -> Result<Binary, Error> {
    compile_with_abi_fp16(f, o, abi, 0)
}

fn eligible_inline_push_dwords(f: &Function, base_abi: &Abi) -> u8 {
    use atrium_gir::{Node, Op, Scalar, Space};
    if !matches!(f.stage, Stage::Vertex | Stage::Fragment | Stage::Compute)
        || !base_abi.push
        || f.push_bytes == 0
        || f.push_bytes > 64
        || (f.push_bytes % 4) != 0
    {
        return 0;
    }
    let push_dwords = f.push_bytes / 4;
    let mut consts: std::collections::HashMap<atrium_gir::ValueId, u32> =
        std::collections::HashMap::new();
    fn collect_consts(
        region: &atrium_gir::Region,
        consts: &mut std::collections::HashMap<atrium_gir::ValueId, u32>,
    ) {
        for n in region {
            match n {
                Node::Inst(inst) => {
                    if let (Some(res), Op::Const(v)) = (inst.result, &inst.op) {
                        consts.insert(res, *v);
                    }
                }
                Node::If { then, els, .. } => {
                    collect_consts(then, consts);
                    collect_consts(els, consts);
                }
                Node::Loop { body, .. } => {
                    collect_consts(body, consts);
                }
            }
        }
    }
    fn check_push_loads(
        f: &Function,
        region: &atrium_gir::Region,
        consts: &std::collections::HashMap<atrium_gir::ValueId, u32>,
        push_dwords: u32,
    ) -> bool {
        for n in region {
            match n {
                Node::Inst(inst) => {
                    if let Op::Load(Space::Push, off) = inst.op {
                        let Some(&byte_off) = consts.get(&off) else {
                            return false;
                        };
                        let Some(res) = inst.result else {
                            return false;
                        };
                        let ty = f.ty(res);
                        if (byte_off % 4) != 0
                            || !matches!(ty.scalar(), Scalar::F32 | Scalar::I32)
                        {
                            return false;
                        }
                        let word_off = byte_off / 4;
                        let Ok(comps) = u32::try_from(ty.comps()) else {
                            return false;
                        };
                        if word_off
                            .checked_add(comps)
                            .is_none_or(|end| end > push_dwords)
                        {
                            return false;
                        }
                    }
                }
                Node::If { then, els, .. } => {
                    if !check_push_loads(f, then, consts, push_dwords)
                        || !check_push_loads(f, els, consts, push_dwords)
                    {
                        return false;
                    }
                }
                Node::Loop { body, .. } => {
                    if !check_push_loads(f, body, consts, push_dwords) {
                        return false;
                    }
                }
            }
        }
        true
    }
    collect_consts(&f.body, &mut consts);
    if !check_push_loads(f, &f.body, &consts, push_dwords) {
        return 0;
    }
    let d = push_dwords as u8;
    let candidate = base_abi.clone().with_inline_push_dwords(d);
    if candidate.user_sgprs_usize() <= 16 {
        d
    } else {
        0
    }
}

/// Compile `f` using an explicit [`Abi`] and a fragment FP16 export mask (`bit n`
/// packs `OutputKind::Location(n)` as 2×f16 for `SPI_SHADER_FP16_ABGR`).
pub fn compile_with_abi_fp16(
    f: &Function,
    o: &Options,
    mut abi: Abi,
    fp16_export_mask: u8,
) -> Result<Binary, Error> {
    atrium_gir::verify::verify(f).map_err(|e| Error::Internal(format!("invalid GIR: {e:?}")))?;
    let gfx10 = o.target == Target::Gfx1036;
    if gfx10 && !matches!(f.stage, Stage::Compute | Stage::Vertex | Stage::Fragment) {
        return Err(Error::Unsupported(format!("{:?} shaders on gfx1036", f.stage)));
    }
    if gfx10 && o.ps_fma_mix && fp16_export_mask != 0 {
        return Err(Error::Unsupported("V_FMA_MIX with DPP interpolation on gfx1036".into()));
    }
    if gfx10 && abi.gs_prim_export {
        return Err(Error::Unsupported("PrimitiveId export on gfx1036".into()));
    }
    abi.gfx10 = gfx10;
    if o.robust_buffer_access && !abi.buffers.is_empty() {
        abi.buffer_sizes = true;
        abi.promote_descriptor_table_if_needed();
    }
    if o.robust_buffer_access && !abi.vertex_attributes.is_empty() {
        abi.vertex_buffer_sizes = true;
    }
    if o.inline_push_constants && abi.inline_push_dwords == 0 {
        let d = eligible_inline_push_dwords(f, &abi);
        if d > 0 {
            abi.inline_push_dwords = d;
        }
    }
    if f.workgroup_bytes > 64 * 1024 {
        return Err(Error::Unsupported("more than 64 KiB of workgroup memory".into()));
    }
    if !matches!(f.stage, Stage::Vertex | Stage::Fragment) {
        let lx = f.local_size[0].max(1);
        let ly = f.local_size[1].max(1);
        let lz = f.local_size[2].max(1);
        let wg_threads = lx
            .checked_mul(ly)
            .and_then(|t| t.checked_mul(lz))
            .ok_or_else(|| Error::Unsupported("local_size thread count overflow".into()))?;
        if wg_threads.checked_mul(4).is_none() {
            return Err(Error::Unsupported("local_size stride overflow".into()));
        }
    }
    if abi.buffers.len() > MAX_DESC_BUFFERS
        || abi.images.len() > MAX_DESC_IMAGES
        || abi.samplers.len() > MAX_DESC_SAMPLERS
        || abi.accel_structs.len() > MAX_DESC_ACCEL_STRUCTS
        || abi.descriptor_arrays.len() > MAX_DESC_ARRAYS
        || abi.desc_table_bytes() >= (1 << 23)
        || abi.user_sgprs_usize() > 16
        || (!abi.descriptor_table && abi.buffers.len() > 8)
    {
        return Err(Error::Unsupported(
            "descriptor counts, descriptor table size (>= 8 MiB), or > 16 user SGPRs exceed limit".into(),
        ));
    }
    let vs_location_outputs = if f.stage == Stage::Vertex {
        f.outputs
            .iter()
            .filter(|o| matches!(o.kind, atrium_gir::OutputKind::Location(_)))
            .count()
    } else {
        0
    };
    if abi.vs_params > 16 || vs_location_outputs > 16 || (f.stage == Stage::Fragment && f.inputs.len() > 16) {
        return Err(Error::Unsupported("more than 16 stage varyings".into()));
    }
    let u = atrium_gir::passes::uniformity::analyse(f);
    let ps_wave64 = f.stage == Stage::Fragment && o.ps_wave64 && isel::fragment_is_straight_line_pure(f);
    let mut is = isel::Isel::new_with_options_and_mrt(
        f,
        &u,
        &abi,
        fp16_export_mask,
        ps_wave64,
        o.ps_fma_mix,
        o.mrt_remap,
    );
    is.rt_fast_traversal = o.rt_fast_traversal && f.ray_query_arrays.is_empty();
    is.rt_wave23_opt = o.rt_wave23_opt && is.rt_fast_traversal;
    is.rt_wave24_opt = o.rt_wave24_opt && is.rt_wave23_opt;
    is.rt_wave27_opt = o.rt_wave27_opt && is.rt_wave24_opt;
    is.rt_wave31_bvh_spill = o.rt_wave31_bvh_spill && is.rt_fast_traversal;
    is.robust_buffer_access = o.robust_buffer_access;
    is.gfx10 = gfx10;
    is.ngg_no_msg = gfx10 && o.ngg_no_msg;
    if o.stream_nt_opt && !gfx10 {
        is.enable_stream_nt_buffers();
    }
    is.run()?;
    let total_lds = is.lds_bytes.max(f.workgroup_bytes);
    if total_lds > 64 * 1024 {
        return Err(Error::Unsupported("more than 64 KiB of workgroup memory".into()));
    }
    coalesce::run(&mut is.mi, &is.vregs);
    coalesce::merge(&mut is.mi, &is.vregs);
    if std::env::var_os("ATRIUM_RDNA4_PRESSURE").is_some() {
        let (start, end) = regalloc::intervals(&is.mi, is.vregs.len());
        let (peak, at) = regalloc::pressure(&is.vregs, &start, &end);
        eprintln!("rdna4 {}: peak VGPR pressure {peak} at instruction {at} of {}", f.name, is.mi.len());
        if std::env::var_os("ATRIUM_RDNA4_PRESSURE_LIVE").is_some() {
            let loops: Vec<usize> = is.mi.iter().enumerate().filter(|(_, m)| matches!(m, mir::MI::LoopBegin | mir::MI::LoopEnd)).map(|(i, _)| i).collect();
            eprintln!("  loop markers {loops:?}");
            for r in 0..is.vregs.len() {
                if start[r] != usize::MAX && is.vregs[r].class == mir::Class::V && start[r] <= at && end[r] >= at {
                    let def = is.mi.iter().position(|m| m.regs().1.contains(&(r as u32)));
                    let name = def.map(|d| format!("{:?}", is.mi[d]).chars().take(90).collect::<String>()).unwrap_or_default();
                    eprintln!("  v{r} x{} [{}..{}] def@{def:?} {name}", is.vregs[r].size, start[r], end[r]);
                }
            }
        }
    }
    let hw_input_vgprs = is.input_vgprs();
    let mut reads_pv = false;
    for m in &mut is.mi {
        for (o, _, _) in m.operands_mut() {
            if matches!(o, mir::O::PV(_)) {
                reads_pv = true;
            }
        }
    }
    let v_first = if f.stage == Stage::Fragment && !reads_pv { 0 } else { hw_input_vgprs };
    let base_scratch = is.extra_scratch_dwords;
    // GFX10.3: the workgroup id's three SGPRs follow the user SGPRs.
    let input_sgprs = abi.input_sgprs() + if gfx10 && f.stage == Stage::Compute { 3 } else { 0 };
    let (asg, scratch_dwords) = spill::allocate(&mut is.mi, &mut is.vregs, v_first, input_sgprs, o.max_vgprs.min(256), o.max_sgprs.min(106), base_scratch)?;
    if gfx10 && scratch_dwords != 0 {
        return Err(Error::Unsupported("scratch (spills) on gfx1036".into()));
    }
    fn operands_clean_for_wave64(ops: &[mir::O]) -> bool {
        !ops.iter().any(|o| matches!(o, mir::O::Exec | mir::O::Vcc))
    }

    fn is_wave64_safe(
        f: &Function,
        ps_wave64: bool,
        mi: &[mir::MI],
        vregs: &[mir::VRegInfo],
        uses_barrier: bool,
        lds_bytes: u32,
        scratch_dwords: u32,
    ) -> bool {
        if uses_barrier || lds_bytes != 0 || scratch_dwords != 0 {
            return false;
        }
        let is_fragment = match f.stage {
            Stage::Compute => {
                let wg_threads = f.local_size[0]
                    .saturating_mul(f.local_size[1].max(1))
                    .saturating_mul(f.local_size[2].max(1));
                if f.local_size[0] < 64 || wg_threads % 64 != 0 {
                    return false;
                }
                false
            }
            Stage::Fragment => {
                if !ps_wave64 || !isel::fragment_is_straight_line_pure(f) {
                    return false;
                }
                true
            }
            _ => return false,
        };
        mi.iter().all(|inst| match inst {
            mir::MI::Label(_) | mir::MI::LoopBegin | mir::MI::LoopEnd | mir::MI::Endpgm => true,
            mir::MI::Smem { .. } => true,
            mir::MI::Global { name, .. } => {
                !is_fragment || (!name.contains("STORE") && !name.contains("ATOMIC"))
            }
            mir::MI::ParamLoad { .. }
            | mir::MI::Interp { .. }
            | mir::MI::MovDpp { .. }
            | mir::MI::FmaMixF16Dpp { .. }
            | mir::MI::FmaMixF16 { .. }
            | mir::MI::Export { .. }
            | mir::MI::Vintrp { .. }
            | mir::MI::Sopp { .. }
            | mir::MI::Sample { .. } if is_fragment => true,
            mir::MI::Image { name, .. } if is_fragment => {
                !name.contains("STORE") && !name.contains("ATOMIC")
            }
            mir::MI::Salu { name, dst, src } => {
                if is_fragment && *name == "S_WQM_B64" && *dst == mir::O::Exec && src.as_slice() == [mir::O::Exec] {
                    return true;
                }
                !matches!(dst, mir::O::Exec | mir::O::Vcc)
                    && !name.contains("EXEC")
                    && !name.contains("WQM")
                    && operands_clean_for_wave64(src)
            }
            mir::MI::Sopc { src, .. } => operands_clean_for_wave64(src),
            mir::MI::Branch { name, .. } => {
                matches!(*name, "S_BRANCH" | "S_CBRANCH_SCC0" | "S_CBRANCH_SCC1")
            }
            mir::MI::Valu { name, dst, sdst, src, .. } => {
                if sdst.is_some() || !operands_clean_for_wave64(src) {
                    return false;
                }
                if *name == "V_READFIRSTLANE_B32" {
                    return true;
                }
                if name.starts_with("V_CNDMASK")
                    || name.starts_with("V_MBCNT")
                    || name.contains("PERMLANE")
                    || name.contains("READLANE")
                    || name.contains("WRITELANE")
                    || name.contains("SWIZZLE")
                    || name.contains("_CO_")
                {
                    return false;
                }
                matches!(dst, mir::O::R(r, _) if vregs[*r as usize].class == mir::Class::V)
            }
            _ => false,
        })
    }

    let uses_barrier = is.mi.iter().any(|m| matches!(m, mir::MI::Barrier));
    // gfx1036 runs wave64 pixel shaders only (radv's default there); its
    // compute and vertex shaders stay wave32.
    let wave64_safe = (!gfx10 || f.stage == Stage::Fragment) && is_wave64_safe(f, ps_wave64, &is.mi, &is.vregs, uses_barrier, total_lds, scratch_dwords);
    if f.stage == Stage::Fragment && ps_wave64 && !wave64_safe {
        let mut fallback = o.clone();
        fallback.ps_wave64 = false;
        return compile_with_abi_fp16(f, &fallback, abi, fp16_export_mask);
    }
    let code = if gfx10 { emit10::emit(&is.mi, &is.vregs, &asg, !matches!(f.stage, Stage::Vertex | Stage::Fragment))? } else { emit::emit(&is.mi, &is.vregs, &asg)? };
    let (ps_input_ena, ps_primitive_id, exports) = (is.ps_input_ena, is.ps_primitive_id, is.exports.clone());
    let gs_prim_export = f.stage == Stage::Vertex && abi.gs_prim_export;
    let mut vs_params: Vec<u32> = f.outputs.iter().filter_map(|o| match o.kind {
        atrium_gir::OutputKind::Location(l) if f.stage == Stage::Vertex => Some(l),
        _ => None,
    }).collect();
    vs_params.sort();
    let ps_inputs = if f.stage == Stage::Fragment { f.inputs.iter().map(|i| (i.location, i.interp)).collect() } else { vec![] };
    Ok(Binary {
        code,
        vgprs: asg.vgprs.max(if gfx10 && f.stage == Stage::Compute { 3 } else { hw_input_vgprs as u32 }),
        sgprs: asg.sgprs.max(input_sgprs as u32),
        abi,
        local_size: f.local_size,
        lds_bytes: total_lds,
        scratch_dwords,
        uses_barrier,
        wave64_safe,
        ps_input_ena,
        exports,
        vs_params,
        ps_inputs,
        ps_primitive_id,
        gs_prim_export,
    })
}

/// Disassembly-style listing (instruction names per decoded word group).
pub fn listing(code: &[u32]) -> String {
    let mut s = String::new();
    let mut i = 0;
    while i < code.len() {
        match atrium_rdna4_isa::decode(&code[i..]) {
            Ok(d) => {
                let mut n = d.words.max(1);
                let has_lit = d.fields.iter().any(|(k, v)| (k.starts_with("SRC") || k.starts_with("SSRC")) && *v == 255);
                // DPP16 (src0 250) and DPP8 (233) forms carry an extension dword (VOP1/VOP2/VOP3/VOP3P).
                let dpp = d.words <= 2 && d.fields.iter().any(|(k, v)| *k == "SRC0" && (*v == 250 || *v == 233));
                let lit = if has_lit && i + n < code.len() {
                    n += 1;
                    format!(" lit=0x{:08x}", code[i + n - 1])
                } else if dpp && i + n < code.len() {
                    n += 1;
                    format!(" dpp=0x{:08x}", code[i + n - 1])
                } else {
                    String::new()
                };
                s.push_str(&format!("{i:4}: {:<24} {:?}{lit}\n", d.inst, d.fields));
                i += n;
            }
            Err(e) => {
                s.push_str(&format!("{i:4}: <{:08x}> {e:?}\n", code[i]));
                i += 1;
            }
        }
    }
    s
}

/// RDNA4 (GFX1201) implementation of [`atrium_gir::target::TargetCompiler`].
#[derive(Debug, Clone, Default)]
pub struct Rdna4TargetCompiler {
    vertex_attributes: Vec<vertex_fetch::VertexAttribute>,
}

impl Rdna4TargetCompiler {
    /// Construct a compiler instance with explicit vertex attribute descriptors.
    pub fn with_vertex_attributes(vertex_attributes: Vec<vertex_fetch::VertexAttribute>) -> Self {
        Self { vertex_attributes }
    }
}

impl atrium_gir::target::TargetCompiler for Rdna4TargetCompiler {
    type Artifact = Binary;
    type Error = Error;

    fn target_name(&self) -> &'static str {
        "amd-rdna4-gfx12"
    }

    fn native_subgroup_size(&self) -> u32 {
        32
    }

    fn compile_gir(
        &self,
        func: &Function,
        config: &atrium_gir::target::TargetLoweringConfig,
    ) -> Result<Self::Artifact, Self::Error> {
        let opts = Options {
            ps_wave64: config.wave64,
            ps_fma_mix: config.prefer_fma_mix,
            stream_nt_opt: config.stream_nt_buffers,
            inline_push_constants: config.inline_push_dwords > 0,
            mrt_remap: config.mrt_remap,
            robust_buffer_access: config.robust_buffer_access || config.robust_vertex_fetch,
            ..Options::default()
        };
        let mut abi = Abi::for_function(func);
        if !self.vertex_attributes.is_empty() {
            abi = abi.with_vertex_attributes(self.vertex_attributes.clone());
        }
        if config.inline_push_dwords > 0 {
            abi = abi.with_inline_push_dwords(config.inline_push_dwords);
        }
        if config.robust_vertex_fetch {
            abi = abi.with_vertex_buffer_sizes(true);
        }
        compile_with_abi_fp16(func, &opts, abi, config.fp16_export_mask)
    }
}

/// RDNA4 (GFX1201) implementation of [`atrium_gir::target::TargetRtLowerer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Rdna4RtLowerer {
    /// Optional validated SBT buffer byte size for runtime bounds checks.
    pub sbt_buffer_bytes: Option<u32>,
}

impl atrium_gir::target::TargetRtLowerer for Rdna4RtLowerer {
    type PipelineDesc<'a> = RtPipelineDesc<'a>;
    type Artifact = Binary;
    type Error = Error;

    fn target_name(&self) -> &'static str {
        "amd-rdna4-gfx12-rt"
    }

    fn lower_rt_pipeline<'a>(
        &self,
        desc: &Self::PipelineDesc<'a>,
        config: &atrium_gir::target::RtLoweringConfig,
    ) -> Result<Self::Artifact, Self::Error> {
        let opts = Options {
            robust_buffer_access: config.robust_buffer_access,
            rt_fast_traversal: config.use_hw_box_intersect,
            ..Options::default()
        };
        compile_rt_uber_kernel_with_local_size(
            desc,
            &opts,
            self.sbt_buffer_bytes,
            Some(config.local_size),
        )
    }
}

#[cfg(test)]
mod target_trait_tests {
    use super::*;
    use atrium_gir::target::{TargetCompiler, TargetLoweringConfig};
    use atrium_gir::{Region, Stage};

    fn compile_via_trait<C: TargetCompiler>(
        compiler: &C,
        func: &Function,
    ) -> Result<C::Artifact, C::Error> {
        compiler.compile_gir(func, &TargetLoweringConfig::default())
    }

    #[test]
    fn rdna4_target_compiler_compiles_gir_via_generic_trait() {
        let mut func = Function {
            name: "main".to_string(),
            stage: Stage::Compute,
            inputs: Vec::new(),
            outputs: Vec::new(),
            local_size: [1, 1, 1],
            types: Vec::new(),
            privates: Vec::new(),
            workgroup_bytes: 0,
            buffers: Vec::new(),
            push_bytes: 0,
            descriptor_arrays: Vec::new(),
            ray_query_arrays: Vec::new(),
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: Region::default(),
        };
        func.body.push(atrium_gir::Node::Inst(atrium_gir::Inst {
            result: None,
            op: atrium_gir::Op::Return,
        }));
        let compiler = Rdna4TargetCompiler::default();
        assert_eq!(compiler.target_name(), "amd-rdna4-gfx12");
        assert_eq!(compiler.native_subgroup_size(), 32);
        let bin = compile_via_trait(&compiler, &func).expect("RDNA4 TargetCompiler must compile");
        assert!(!bin.code.is_empty());
    }
}
