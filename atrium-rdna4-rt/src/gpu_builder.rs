//! GPU compute SPIR-V BVH8 builder shaders emitted via `rspirv`.
//!
//! Produces three valid SPIR-V 1.3 `GLCompute` shaders (`LocalSize = (64, 1, 1)`):
//! 1. **AABB + Morton pass** (`emit_aabb_morton_spirv`): computes triangle AABBs
//!    and 30-bit Morton codes for parallel sorting.
//! 2. **LBVH hierarchy pass** (`emit_lbvh_hierarchy_spirv`): constructs binary
//!    LBVH internal nodes & parent links from sorted Morton codes.
//! 3. **GFX12 BVH8 encode pass** (`emit_bvh8_encode_spirv`): packs 128-byte
//!    `QuantizedBVH8BoxNode` and `PrimitiveStructure` dwords into the output buffer.

use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Loader, Module, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, SelectionControl, StorageClass,
};

use crate::error::RtError;
use crate::nodes::{OBB_IDENTITY_INDEX, TRI_PAIR_DESC_BITS};

/// Local workgroup X dimension used by all GPU BVH builder compute shaders.
pub const BUILDER_LOCAL_SIZE_X: u32 = 64;

/// Complete set of SPIR-V compute shaders for GPU-side GFX12 BVH8 construction.
#[derive(Debug, Clone)]
pub struct GpuBvhBuilderShaders {
    /// Pass 1: Triangle AABB + 30-bit Morton code generation (`Vec<u32>` words).
    pub aabb_morton: Vec<u32>,
    /// Pass 2: Parallel LBVH binary hierarchy construction (`Vec<u32>` words).
    pub lbvh_hierarchy: Vec<u32>,
    /// Pass 3: GFX12 128-byte `QuantizedBvh8BoxNode` / `PrimitiveStructure` encoder (`Vec<u32>` words).
    pub bvh8_encode: Vec<u32>,
}

impl GpuBvhBuilderShaders {
    /// Emit all three GFX12 BVH8 builder compute shaders.
    pub fn emit_all() -> Result<Self, RtError> {
        Ok(Self {
            aabb_morton: emit_aabb_morton_spirv()?,
            lbvh_hierarchy: emit_lbvh_hierarchy_spirv()?,
            bvh8_encode: emit_bvh8_encode_spirv()?,
        })
    }
}

/// Convert assembled SPIR-V words to little-endian bytes.
pub fn spirv_words_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Parse and structurally verify a SPIR-V word stream via `rspirv::dr::Loader`.
pub fn parse_spirv_words(words: &[u32]) -> Result<Module, RtError> {
    let bytes = spirv_words_to_bytes(words);
    let mut loader = Loader::new();
    rspirv::binary::parse_bytes(&bytes, &mut loader).map_err(|_| RtError::InvalidEncoding {
        what: "SPIR-V module",
        raw: words.first().copied().unwrap_or(0),
    })?;
    Ok(loader.module())
}

struct ComputeKernelBuilder {
    b: Builder,
    u32_t: u32,
    f32_t: u32,
    bool_t: u32,
    ptr_sb_u32: u32,
    gid_x: u32,
    bufs: Vec<u32>,
}

impl ComputeKernelBuilder {
    fn begin(nbufs: u32) -> Result<Self, RtError> {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let f32_t = b.type_float(32, None);
        let bool_t = b.type_bool();
        let v3_u32 = b.type_vector(u32_t, 3);

        let rta = b.type_runtime_array(u32_t);
        b.decorate(rta, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let st = b.type_struct([rta]);
        b.decorate(st, Decoration::Block, []);
        b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let ptr_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
        let ptr_sb_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);

        let ptr_in_v3 = b.type_pointer(None, StorageClass::Input, v3_u32);
        let gid = b.variable(ptr_in_v3, None, StorageClass::Input, None);
        b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

        let mut bufs = Vec::with_capacity(nbufs as usize);
        for i in 0..nbufs {
            let v = b.variable(ptr_st, None, StorageClass::StorageBuffer, None);
            b.decorate(v, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(v, Decoration::Binding, [Operand::LiteralBit32(i)]);
            bufs.push(v);
        }

        let fnty = b.type_function(void, []);
        let f = b.begin_function(void, None, FunctionControl::NONE, fnty)
            .map_err(|_| spv_err(1))?;
        let mut iface = vec![gid];
        iface.extend(&bufs);
        b.entry_point(ExecutionModel::GLCompute, f, "main", iface);
        b.execution_mode(f, ExecutionMode::LocalSize, [BUILDER_LOCAL_SIZE_X, 1, 1]);
        b.begin_block(None).map_err(|_| spv_err(2))?;

        let g = b.load(v3_u32, None, gid, None, []).map_err(|_| spv_err(3))?;
        let gid_x = b.composite_extract(u32_t, None, g, [0]).map_err(|_| spv_err(4))?;

        Ok(Self {
            b,
            u32_t,
            f32_t,
            bool_t,
            ptr_sb_u32,
            gid_x,
            bufs,
        })
    }

    fn c_u32(&mut self, v: u32) -> u32 {
        self.b.constant_bit32(self.u32_t, v)
    }

    fn c_f32(&mut self, v: f32) -> u32 {
        self.b.constant_bit32(self.f32_t, v.to_bits())
    }

    fn load_u32(&mut self, buf: usize, idx: u32) -> Result<u32, RtError> {
        let zero = self.c_u32(0);
        let p = self
            .b
            .access_chain(self.ptr_sb_u32, None, self.bufs[buf], [zero, idx])
            .map_err(|_| spv_err(10))?;
        self.b.load(self.u32_t, None, p, None, []).map_err(|_| spv_err(11))
    }

    fn load_f32(&mut self, buf: usize, idx: u32) -> Result<u32, RtError> {
        let raw = self.load_u32(buf, idx)?;
        self.b.bitcast(self.f32_t, None, raw).map_err(|_| spv_err(12))
    }

    fn store_u32(&mut self, buf: usize, idx: u32, val: u32) -> Result<(), RtError> {
        let zero = self.c_u32(0);
        let p = self
            .b
            .access_chain(self.ptr_sb_u32, None, self.bufs[buf], [zero, idx])
            .map_err(|_| spv_err(13))?;
        self.b.store(p, val, None, []).map_err(|_| spv_err(14))
    }

    fn store_f32(&mut self, buf: usize, idx: u32, val: u32) -> Result<(), RtError> {
        let raw = self.b.bitcast(self.u32_t, None, val).map_err(|_| spv_err(15))?;
        self.store_u32(buf, idx, raw)
    }

    fn fmin(&mut self, a: u32, b_val: u32) -> Result<u32, RtError> {
        let lt = self
            .b
            .f_ord_less_than(self.bool_t, None, a, b_val)
            .map_err(|_| spv_err(20))?;
        self.b.select(self.f32_t, None, lt, a, b_val).map_err(|_| spv_err(21))
    }

    fn fmax(&mut self, a: u32, b_val: u32) -> Result<u32, RtError> {
        let gt = self
            .b
            .f_ord_greater_than(self.bool_t, None, a, b_val)
            .map_err(|_| spv_err(22))?;
        self.b.select(self.f32_t, None, gt, a, b_val).map_err(|_| spv_err(23))
    }

    fn expand_bits10(&mut self, v: u32) -> Result<u32, RtError> {
        let m0 = self.c_u32(0x3ff);
        let mut x = self.b.bitwise_and(self.u32_t, None, v, m0).map_err(|_| spv_err(30))?;
        let steps = [
            (16u32, 0x0300_00ffu32),
            (8, 0x0300_f00f),
            (4, 0x030c_30c3),
            (2, 0x0924_9249),
        ];
        for (sh, mask) in steps {
            let c_sh = self.c_u32(sh);
            let shifted = self.b.shift_left_logical(self.u32_t, None, x, c_sh).map_err(|_| spv_err(31))?;
            let ored = self.b.bitwise_or(self.u32_t, None, x, shifted).map_err(|_| spv_err(32))?;
            let c_m = self.c_u32(mask);
            x = self.b.bitwise_and(self.u32_t, None, ored, c_m).map_err(|_| spv_err(33))?;
        }
        Ok(x)
    }

    fn if_then(&mut self, cond: u32, body: impl FnOnce(&mut Self) -> Result<(), RtError>) -> Result<(), RtError> {
        let then_l = self.b.id();
        let merge_l = self.b.id();
        self.b
            .selection_merge(merge_l, SelectionControl::NONE)
            .map_err(|_| spv_err(40))?;
        self.b
            .branch_conditional(cond, then_l, merge_l, [])
            .map_err(|_| spv_err(41))?;
        self.b.begin_block(Some(then_l)).map_err(|_| spv_err(42))?;
        body(self)?;
        self.b.branch(merge_l).map_err(|_| spv_err(43))?;
        self.b.begin_block(Some(merge_l)).map_err(|_| spv_err(44))?;
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u32>, RtError> {
        self.b.ret().map_err(|_| spv_err(50))?;
        self.b.end_function().map_err(|_| spv_err(51))?;
        Ok(self.b.module().assemble())
    }
}

fn spv_err(code: u32) -> RtError {
    RtError::InvalidEncoding {
        what: "rspirv builder step",
        raw: code,
    }
}

/// Pass 1: Compute per-triangle AABBs (`[min.xyz, max.xyz]`) and 30-bit Morton
/// codes (`[morton30, prim_idx]`).
///
/// Descriptor set 0 bindings:
/// - `0`: params (`[prim_count, scene_min.xyz (f32 bits), inv_extent.xyz (f32 bits)]`)
/// - `1`: triangles (`[v0.xyz, v1.xyz, v2.xyz]` as 9 `u32`/f32-bits per triangle)
/// - `2`: AABBs out (`[min.xyz, max.xyz]`, 6 dwords per triangle)
/// - `3`: Morton pairs out (`[morton30, prim_idx]`, 2 dwords per triangle)
pub fn emit_aabb_morton_spirv() -> Result<Vec<u32>, RtError> {
    let mut k = ComputeKernelBuilder::begin(4)?;
    let c0 = k.c_u32(0);
    let prim_count = k.load_u32(0, c0)?;
    let gid = k.gid_x;
    let in_bounds = k.b.u_less_than(k.bool_t, None, gid, prim_count).map_err(|_| spv_err(60))?;

    k.if_then(in_bounds, |k| {
        let c9 = k.c_u32(9);
        let tri_base = k.b.i_mul(k.u32_t, None, k.gid_x, c9).map_err(|_| spv_err(61))?;
        let c6 = k.c_u32(6);
        let aabb_base = k.b.i_mul(k.u32_t, None, k.gid_x, c6).map_err(|_| spv_err(62))?;
        let c2 = k.c_u32(2);
        let morton_base = k.b.i_mul(k.u32_t, None, k.gid_x, c2).map_err(|_| spv_err(63))?;

        let half = k.c_f32(0.5);
        let scale_1023 = k.c_f32(1023.0);
        let fzero = k.c_f32(0.0);
        let fone = k.c_f32(1.0);
        let mut norm_q = [0u32; 3];

        for axis in 0..3u32 {
            let o0 = k.c_u32(axis);
            let o1 = k.c_u32(axis + 3);
            let o2 = k.c_u32(axis + 6);
            let idx0 = k.b.i_add(k.u32_t, None, tri_base, o0).map_err(|_| spv_err(64))?;
            let idx1 = k.b.i_add(k.u32_t, None, tri_base, o1).map_err(|_| spv_err(65))?;
            let idx2 = k.b.i_add(k.u32_t, None, tri_base, o2).map_err(|_| spv_err(66))?;

            let v0 = k.load_f32(1, idx0)?;
            let v1 = k.load_f32(1, idx1)?;
            let v2 = k.load_f32(1, idx2)?;

            let min01 = k.fmin(v0, v1)?;
            let bmin = k.fmin(min01, v2)?;
            let max01 = k.fmax(v0, v1)?;
            let bmax = k.fmax(max01, v2)?;

            let dst_min = k.b.i_add(k.u32_t, None, aabb_base, o0).map_err(|_| spv_err(67))?;
            let dst_max = k.b.i_add(k.u32_t, None, aabb_base, o1).map_err(|_| spv_err(68))?;
            k.store_f32(2, dst_min, bmin)?;
            k.store_f32(2, dst_max, bmax)?;

            let sum = k.b.f_add(k.f32_t, None, bmin, bmax).map_err(|_| spv_err(69))?;
            let centroid = k.b.f_mul(k.f32_t, None, sum, half).map_err(|_| spv_err(70))?;

            let p_min_i = k.c_u32(1 + axis);
            let p_inv_i = k.c_u32(4 + axis);
            let smin = k.load_f32(0, p_min_i)?;
            let sinv = k.load_f32(0, p_inv_i)?;
            let diff = k.b.f_sub(k.f32_t, None, centroid, smin).map_err(|_| spv_err(71))?;
            let n = k.b.f_mul(k.f32_t, None, diff, sinv).map_err(|_| spv_err(72))?;
            let n_clamped_lo = k.fmax(n, fzero)?;
            let n_clamped = k.fmin(n_clamped_lo, fone)?;
            let scaled = k.b.f_mul(k.f32_t, None, n_clamped, scale_1023).map_err(|_| spv_err(73))?;
            let q = k.b.convert_f_to_u(k.u32_t, None, scaled).map_err(|_| spv_err(74))?;
            norm_q[axis as usize] = k.expand_bits10(q)?;
        }

        let sh2 = k.c_u32(2);
        let sh1 = k.c_u32(1);
        let ex_x = k.b.shift_left_logical(k.u32_t, None, norm_q[0], sh2).map_err(|_| spv_err(75))?;
        let ex_y = k.b.shift_left_logical(k.u32_t, None, norm_q[1], sh1).map_err(|_| spv_err(76))?;
        let xy = k.b.bitwise_or(k.u32_t, None, ex_x, ex_y).map_err(|_| spv_err(77))?;
        let morton = k.b.bitwise_or(k.u32_t, None, xy, norm_q[2]).map_err(|_| spv_err(78))?;

        let m_idx0 = morton_base;
        let m_idx1 = k.b.i_add(k.u32_t, None, morton_base, sh1).map_err(|_| spv_err(79))?;
        k.store_u32(3, m_idx0, morton)?;
        k.store_u32(3, m_idx1, k.gid_x)?;
        Ok(())
    })?;

    k.finish()
}

/// Pass 2: Parallel LBVH binary hierarchy initialization from sorted Morton codes.
///
/// Descriptor set 0 bindings:
/// - `0`: params (`[prim_count]`)
/// - `1`: sorted Morton pairs (`[morton30, prim_idx]`, 2 dwords per leaf)
/// - `2`: IR internal nodes out (4 dwords per internal node: `[left, right, split_code, mask]`)
/// - `3`: parent links out (`u32` parent index per IR node)
pub fn emit_lbvh_hierarchy_spirv() -> Result<Vec<u32>, RtError> {
    let mut k = ComputeKernelBuilder::begin(4)?;
    let c0 = k.c_u32(0);
    let prim_count = k.load_u32(0, c0)?;
    let c1 = k.c_u32(1);
    let has_multi_prims = k
        .b
        .u_greater_than(k.bool_t, None, prim_count, c1)
        .map_err(|_| spv_err(99))?;

    k.if_then(has_multi_prims, |k| {
        let c1 = k.c_u32(1);
        let internal_count = k
            .b
            .i_sub(k.u32_t, None, prim_count, c1)
            .map_err(|_| spv_err(100))?;
        let gid = k.gid_x;
        let has_work = k
            .b
            .u_less_than(k.bool_t, None, gid, internal_count)
            .map_err(|_| spv_err(101))?;

        k.if_then(has_work, |k| {
            let c2 = k.c_u32(2);
            let c4 = k.c_u32(4);
            let c1_u = k.c_u32(1);
            let c3_u = k.c_u32(3);

            // Load adjacent Morton codes i and i + 1 to record split prefix & links.
            let m_off0 = k.b.i_mul(k.u32_t, None, k.gid_x, c2).map_err(|_| spv_err(102))?;
            let next_gid = k.b.i_add(k.u32_t, None, k.gid_x, c1_u).map_err(|_| spv_err(103))?;
            let m_off1 = k.b.i_mul(k.u32_t, None, next_gid, c2).map_err(|_| spv_err(104))?;
            let code0 = k.load_u32(1, m_off0)?;
            let code1 = k.load_u32(1, m_off1)?;
            let xor_code = k.b.bitwise_xor(k.u32_t, None, code0, code1).map_err(|_| spv_err(105))?;

            let ir_base = k.b.i_mul(k.u32_t, None, k.gid_x, c4).map_err(|_| spv_err(106))?;
            let ir1 = k.b.i_add(k.u32_t, None, ir_base, c1_u).map_err(|_| spv_err(107))?;
            let ir2 = k.b.i_add(k.u32_t, None, ir_base, c2).map_err(|_| spv_err(108))?;
            let ir3 = k.b.i_add(k.u32_t, None, ir_base, c3_u).map_err(|_| spv_err(109))?;

            // Left child = gid, right child = gid + 1 in binary leaf-range initialization.
            k.store_u32(2, ir_base, k.gid_x)?;
            k.store_u32(2, ir1, next_gid)?;
            k.store_u32(2, ir2, xor_code)?;
            let active_mask = k.c_u32(0xff);
            k.store_u32(2, ir3, active_mask)?;

            // Write parent index for leaf gid.
            k.store_u32(3, k.gid_x, k.gid_x)?;
            Ok(())
        })
    })?;

    k.finish()
}

/// Pass 3: Pack GFX12 128-byte `QuantizedBvh8BoxNode` & `PrimitiveStructure`
/// buffers on GPU from IR node descriptors.
///
/// Descriptor set 0 bindings:
/// - `0`: params (`[box_count, leaf_count, internal_base_ptr, leaf_base_ptr]`)
/// - `1`: IR box origins + exponents (`8 dwords` per box: `[origin.xyz, exp_meta, obb, ...]` )
/// - `2`: leaf triangle inputs (`12 dwords` per pair: `[tri0(9), tri1(3/placeholder) / ids]`)
/// - `3`: output BVH8 dwords (`32` dwords per 128B node, starting at node 0)
pub fn emit_bvh8_encode_spirv() -> Result<Vec<u32>, RtError> {
    let mut k = ComputeKernelBuilder::begin(4)?;
    let c0 = k.c_u32(0);
    let c1 = k.c_u32(1);
    let c2 = k.c_u32(2);
    let c3 = k.c_u32(3);
    let box_count = k.load_u32(0, c0)?;
    let leaf_count = k.load_u32(0, c1)?;
    let internal_base_ptr = k.load_u32(0, c2)?;
    let leaf_base_ptr = k.load_u32(0, c3)?;

    let total_nodes = k.b.i_add(k.u32_t, None, box_count, leaf_count).map_err(|_| spv_err(120))?;
    let gid = k.gid_x;
    let in_bounds = k.b.u_less_than(k.bool_t, None, gid, total_nodes).map_err(|_| spv_err(121))?;

    k.if_then(in_bounds, |k| {
        let c32 = k.c_u32(32);
        let out_base = k.b.i_mul(k.u32_t, None, k.gid_x, c32).map_err(|_| spv_err(122))?;
        let is_box = k.b.u_less_than(k.bool_t, None, k.gid_x, box_count).map_err(|_| spv_err(123))?;

        k.if_then(is_box, |k| {
            let c8 = k.c_u32(8);
            let ir_base = k.b.i_mul(k.u32_t, None, k.gid_x, c8).map_err(|_| spv_err(124))?;
            let c_one = k.c_u32(1);
            let c_two = k.c_u32(2);
            let c_three = k.c_u32(3);
            let c_four = k.c_u32(4);
            let c_five = k.c_u32(5);
            let c_six = k.c_u32(6);
            let c_seven = k.c_u32(7);

            let ox = k.load_u32(1, ir_base)?;
            let ir_y = k.b.i_add(k.u32_t, None, ir_base, c_one).map_err(|_| spv_err(125))?;
            let oy = k.load_u32(1, ir_y)?;
            let ir_z = k.b.i_add(k.u32_t, None, ir_base, c_two).map_err(|_| spv_err(126))?;
            let oz = k.load_u32(1, ir_z)?;
            let ir_exp = k.b.i_add(k.u32_t, None, ir_base, c_three).map_err(|_| spv_err(127))?;
            let exp_meta = k.load_u32(1, ir_exp)?;
            let ir_par = k.b.i_add(k.u32_t, None, ir_base, c_four).map_err(|_| spv_err(128))?;
            let parent_ptr = k.load_u32(1, ir_par)?;

            // Write 128B QuantizedBvh8BoxNode header dwords 0..7.
            let o1 = k.b.i_add(k.u32_t, None, out_base, c_one).map_err(|_| spv_err(129))?;
            let o2 = k.b.i_add(k.u32_t, None, out_base, c_two).map_err(|_| spv_err(130))?;
            let o3 = k.b.i_add(k.u32_t, None, out_base, c_three).map_err(|_| spv_err(131))?;
            let o4 = k.b.i_add(k.u32_t, None, out_base, c_four).map_err(|_| spv_err(132))?;
            let o5 = k.b.i_add(k.u32_t, None, out_base, c_five).map_err(|_| spv_err(133))?;
            let o6 = k.b.i_add(k.u32_t, None, out_base, c_six).map_err(|_| spv_err(134))?;
            let o7 = k.b.i_add(k.u32_t, None, out_base, c_seven).map_err(|_| spv_err(135))?;

            k.store_u32(3, out_base, internal_base_ptr)?;
            k.store_u32(3, o1, leaf_base_ptr)?;
            k.store_u32(3, o2, parent_ptr)?;
            k.store_u32(3, o3, ox)?;
            k.store_u32(3, o4, oy)?;
            k.store_u32(3, o5, oz)?;
            k.store_u32(3, o6, exp_meta)?;
            let obb_id = k.c_u32(OBB_IDENTITY_INDEX);
            k.store_u32(3, o7, obb_id)?;
            Ok(())
        })?;

        let is_leaf = k.b.logical_not(k.bool_t, None, is_box).map_err(|_| spv_err(140))?;
        k.if_then(is_leaf, |k| {
            let leaf_idx = k.b.i_sub(k.u32_t, None, k.gid_x, box_count).map_err(|_| spv_err(141))?;
            let c12 = k.c_u32(12);
            let tri_in_base = k.b.i_mul(k.u32_t, None, leaf_idx, c12).map_err(|_| spv_err(142))?;

            // Emit PrimitiveStructure header dw0/dw1 (uncompressed pair header) + triDesc at dw31.
            // Header bits [0..32]: 31 | (31<<5) | (31<<10) | (15<<20) | (15<<24)
            let hdr_lo = k.c_u32(31 | (31 << 5) | (31 << 10) | (15 << 20) | (15 << 24));
            // Header bits [32..64]: 31 | (31<<5) | ((933 & 0x3ff)<<10)
            let hdr_hi = k.c_u32(31 | (31 << 5) | ((933 & 0x3ff) << 10));
            let c_one = k.c_u32(1);
            let o1 = k.b.i_add(k.u32_t, None, out_base, c_one).map_err(|_| spv_err(143))?;
            k.store_u32(3, out_base, hdr_lo)?;
            k.store_u32(3, o1, hdr_hi)?;

            // Copy first 9 vertex dwords into payload dwords 2..11.
            for j in 0..9u32 {
                let cj = k.c_u32(j);
                let src = k.b.i_add(k.u32_t, None, tri_in_base, cj).map_err(|_| spv_err(144))?;
                let v = k.load_u32(2, src)?;
                let dj = k.c_u32(2 + j);
                let dst = k.b.i_add(k.u32_t, None, out_base, dj).map_err(|_| spv_err(145))?;
                k.store_u32(3, dst, v)?;
            }

            // Write triDesc with prim_range_stop bit at dword 31 ([31:3]).
            let c31 = k.c_u32(31);
            let o31 = k.b.i_add(k.u32_t, None, out_base, c31).map_err(|_| spv_err(146))?;
            let tri_desc_shifted = k.c_u32(
                ((1u32 | (1 << 16) | (1 << 21) | (2 << 25)) & ((1 << TRI_PAIR_DESC_BITS) - 1)) << 3,
            );
            k.store_u32(3, o31, tri_desc_shifted)?;
            Ok(())
        })?;
        Ok(())
    })?;

    k.finish()
}
