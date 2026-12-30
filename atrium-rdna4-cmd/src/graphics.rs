//! GFX12 (RDNA4) graphics command-stream builder.
//!
//! Preserves the original 64x64 prototype [`Draw`] / [`draw`] API while adding
//! the composable [`RenderPassBuilder`] / [`GraphicsState`] / [`DynamicState`]
//! API for full offscreen graphics (up to 4096x4096, 4 MRTs, depth/stencil,
//! blending, rasterizer state, all primitive topologies, indexed/indirect draws,
//! full 16 user SGPRs per stage, and up to 16 varyings).
mod gfx10;
mod regs;
mod regs10;
use crate::{op, Blob};
use regs::*;

/// Alignment of each geometry ring base register.
pub const RING_ALIGN: u64 = 1 << 16;
const SE_COUNT: u64 = 4;
const ATTR_PER_SE: u32 = 0x160000;
const POS_PER_SE: u32 = 16384 * 16;
const PRIM_PER_SE: u32 = 16368 * 4;
const POS_OFFSET: u64 = ATTR_PER_SE as u64 * SE_COUNT;
const PRIM_OFFSET: u64 =
    POS_OFFSET + (POS_PER_SE as u64 * SE_COUNT * SE_COUNT).next_multiple_of(RING_ALIGN);
/// Private attribute, position and primitive ring footprint in bytes.
pub const RING_BYTES: u64 =
    PRIM_OFFSET + (PRIM_PER_SE as u64 * SE_COUNT * SE_COUNT).next_multiple_of(RING_ALIGN);
/// Physical row pitch of the linear color buffer, independent of the logical viewport.
pub const COLOR_PITCH: u32 = 64 * 4;

/// Maximum render target width/height supported by [`RenderPassBuilder`].
pub const MAX_EXTENT: u32 = 4096;
/// Maximum simultaneous MRT color attachments (`CB_COLOR0..3`).
pub const MAX_COLOR_ATTACHMENTS: usize = 4;
/// Maximum VS->PS varyings (`SPI_PS_INPUT_CNTL_0..15`; hardware provides 32 slots,
/// leaving slot `varyings.len()` available for optional `PRIM_ATTR`).
pub const MAX_VARYINGS: usize = 16;
/// Maximum `SPI_PS_INPUT_CNTL_0..31` registers on GFX12 hardware.
pub const MAX_PS_INPUT_CNTLS: usize = 32;
/// Maximum user SGPRs per shader stage (`SPI_SHADER_USER_DATA_{GS,PS}_0..15`).
pub const MAX_USER_SGPRS: usize = 16;
/// Required GPU virtual address & linear pitch alignment for CB/DB attachments.
pub const TARGET_ALIGN_BYTES: u64 = 256;
/// Required GPU virtual address alignment (64 KiB) for GFX12 `SW_64KB_2D` DB depth/stencil surfaces.
pub const DB_ALIGN_BYTES: u64 = 1 << 16;
/// GFX12 `ADDR3_64KB_2D` swizzle mode (`SW_MODE = 3`), required for DB depth/stencil surfaces.
pub const DB_SW_MODE_64KB_2D: u32 = 3;
/// Byte size of one half (`begin` or `end`) of a GFX12 occlusion query slot (16 RBs × 16 B).
pub const OCCLUSION_HALF_BYTES: u64 = 256;
/// Total byte size of a GFX12 occlusion query slot (`begin` + `end` halves = 512 B).
pub const OCCLUSION_SLOT_BYTES: u64 = 512;
const MAX_OCCLUSION_RBS: usize = 16;
const MAX_INDIRECT_DRAWS: u32 = 65_536;

/// Pack 4 signed 4-bit sub-pixel sample `(x, y)` coordinates (in `1/16` pixel
/// units relative to pixel center) into `PA_SC_AA_SAMPLE_LOCS_PIXEL_*_0`.
const fn pack_sample_locs_4x(locs: [(i8, i8); 4]) -> u32 {
    let mut word = 0u32;
    let mut i = 0;
    while i < 4 {
        let (x, y) = locs[i];
        let nx = (x as i32 & 0xf) as u32;
        let ny = (y as i32 & 0xf) as u32;
        word |= (nx | (ny << 4)) << (i * 8);
        i += 1;
    }
    word
}

/// Standard Vulkan 4× MSAA sample locations `[(-2,-6), (6,-2), (-6,2), (2,6)]`
/// packed for `PA_SC_AA_SAMPLE_LOCS_PIXEL_{X0Y0,X1Y0,X0Y1,X1Y1}_0`.
const SAMPLE_LOCS_4X_PACKED: u32 = pack_sample_locs_4x([(-2, -6), (6, -2), (-6, 2), (2, 6)]);
const CENTROID_PRIORITY_4X: u32 = 0x3210_3210;
const MAX_SAMPLE_DIST_4X: u32 = 6;

const VA_LIMIT: u64 = 1 << 48;
const SH_BASE: u32 = 0xb000;
const CTX_BASE: u32 = 0x28000;
const UC_BASE: u32 = 0x30000;

/// Inputs from resident pipeline objects and buffer bindings in the service.
pub struct Draw {
    /// 256-byte aligned vertex program address.
    pub vs_va: u64,
    /// 256-byte aligned fragment program address.
    pub ps_va: u64,
    /// Wave32 vector registers required by the vertex program.
    pub vs_vgprs: u32,
    /// Wave32 vector registers required by the fragment program.
    pub ps_vgprs: u32,
    /// Base of the geometry rings.
    pub rings_va: u64,
    /// Base of the 64 by 64 RGBA8 color buffer.
    pub target_va: u64,
    /// Binding-zero vertex buffer, including its binding offset.
    pub vertex_va: u64,
    /// Interleaved XYZ/RGBA fetch and one smooth vec4 parameter export.
    pub interpolated: bool,
    /// First non-indexed vertex in the bound buffer.
    pub first_vertex: u32,
    /// Vertex count for this draw.
    pub vertex_count: u32,
    /// Logical attachment width.
    pub width: u32,
    /// Logical attachment height.
    pub height: u32,
}

fn valid_va(va: u64, align: u64, size: u64) -> bool {
    va != 0 && va % align == 0 && va.checked_add(size).is_some_and(|end| end <= VA_LIMIT)
}

struct Graphics(Blob);

impl Graphics {
    fn packet(&mut self, opcode: u32, values: &[u32]) {
        self.0.packet(opcode, values);
    }

    fn regs(&mut self, reg: u32, values: &[u32]) {
        if values.is_empty() {
            return;
        }
        let (opcode, base) = if reg >= UC_BASE {
            (op::SET_UCONFIG_REG, UC_BASE)
        } else if reg >= CTX_BASE {
            (op::SET_CONTEXT_REG, CTX_BASE)
        } else {
            (op::SET_SH_REG, SH_BASE)
        };
        let header = self.0.header(opcode, values.len() + 1);
        self.0.dw.extend([header, (reg - base) / 4]);
        self.0.dw.extend_from_slice(values);
    }

    fn reg(&mut self, reg: u32, value: u32) {
        self.regs(reg, &[value]);
    }

    fn shader_mask(&mut self, reg: u32, value: u32) {
        self.packet(op::SET_SH_REG_INDEX, &[((reg - SH_BASE) / 4) | (3 << 28), value]);
    }

    fn preamble(&mut self) {
        let context = 1 << 31 | 1 << 24 | 1 << 16 | 1 << 15 | 1 << 1;
        self.packet(op::CONTEXT_CONTROL, &[context, context | 1]);
        self.shader_mask(SPI_SHADER_PGM_RSRC3_PS, 0xffff);
        self.reg(SPI_SHADER_REQ_CTRL_PS, 1 | 3 << 1);
        for i in 0..4 {
            self.reg(SPI_SHADER_USER_ACCUM_PS_0 + 4 * i, 0);
        }

        self.reg(SPI_SHADER_PGM_HI_ES, 0);
        self.shader_mask(SPI_SHADER_PGM_RSRC3_GS, 0xfffffdfd);
        for i in 0..4 {
            self.reg(SPI_SHADER_USER_ACCUM_ESGS_0 + 4 * i, 0);
        }

        self.reg(SPI_SHADER_PGM_HI_LS, 0);
        self.shader_mask(SPI_SHADER_PGM_RSRC3_HS, 0xffffffff);
        for i in 0..4 {
            self.reg(SPI_SHADER_USER_ACCUM_LSHS_0 + 4 * i, 0);
        }

        self.reg(SPI_SHADER_PGM_RSRC4_HS, 0x3ff | 1 << 11);
        self.reg(SPI_SHADER_PGM_RSRC4_PS, 0x3ff | 1 << 10);

        self.reg(DB_GL1_INTERFACE_CONTROL, 0);
        self.reg(DB_MEM_TEMPORAL, 0);
        self.reg(DB_VIEWPORT_CONTROL, 0);
        self.reg(DB_SPI_VRS_CENTER_LOCATION, 0);
        self.reg(TA_BC_BASE_ADDR, 0);
        self.reg(TA_BC_BASE_ADDR + 4, 0);
        self.reg(DB_STENCIL_OPVAL, 1 | 1 << 8);
        self.reg(SC_MEM_TEMPORAL, 0);
        self.reg(SC_MEM_SPEC_READ, 1 | 1 << 2 | 1 << 4);
        self.reg(PA_SC_SCREEN_SCISSOR_TL, 0);
        self.reg(PA_SC_SCREEN_SCISSOR_TL + 4, 65535 | 65535 << 16);
        self.reg(PA_SC_WINDOW_SCISSOR_TL, 0);
        self.reg(PA_SC_GENERIC_SCISSOR_TL, 0);
        self.reg(PA_SC_GENERIC_SCISSOR_TL + 4, 65535 | 65535 << 16);
        self.reg(PA_SC_SCREEN_EXTENT_CONTROL, 0);
        self.reg(PA_SC_TILE_STEERING_OVERRIDE, 0);
        self.reg(PA_SC_VRS_INFO, 0);

        self.reg(PA_SC_VRS_OVERRIDE_CNTL, 1);
        self.reg(CB_RMI_GL2_CACHE_CONTROL, 0);
        self.reg(SPI_BARYC_SSAA_CNTL, 1 << 2);
        self.reg(SX_PS_DOWNCONVERT_CONTROL, 0xff);
        self.reg(PA_CL_POINT_X_RAD, 0);
        self.reg(PA_CL_POINT_Y_RAD, 0);
        self.reg(PA_CL_POINT_SIZE, 0);
        self.reg(PA_CL_POINT_CULL_RAD, 0);
        self.reg(PA_CL_NANINF_CNTL, 0);
        self.reg(PA_SU_LINE_STIPPLE_CNTL, 0);
        self.reg(PA_SU_LINE_STIPPLE_SCALE, 1.0_f32.to_bits());
        self.reg(PA_SU_SMALL_PRIM_FILTER_CNTL, 1 | 1 << 6);
        self.reg(PA_SU_OVER_RASTERIZATION_CNTL, 0);
        self.reg(PA_STEREO_CNTL, 1 << 1);
        self.reg(VGT_HOS_MAX_TESS_LEVEL, 64.0_f32.to_bits());
        self.reg(VGT_HOS_MIN_TESS_LEVEL, 0);
        self.reg(GE_SE_ENHANCE, 0);
        self.reg(GE_IA_ENHANCE, 0);
        self.reg(GE_WD_ENHANCE, 0);
        // Disable VGT vertex reuse on GFX12 NGG so indexed draws never drop vertices past per-subgroup slot 18.
        self.reg(VGT_REUSE_OFF, 1);
        self.reg(VGT_DRAW_PAYLOAD_CNTL, 0);
        self.reg(DB_HTILE_SURFACE, 0);
        self.reg(
            VGT_TESS_DISTRIBUTION,
            128 | 128 << 8 | 128 << 16 | 24 << 24 | 6 << 29,
        );
        self.reg(PA_SC_HISZ_RENDER_OVERRIDE, 0);
        self.reg(PA_SC_BINNER_OUTPUT_TIMEOUT_COUNTER, 0x800);
        self.reg(PA_SC_BINNER_CNTL_1, 254 | 511 << 16);
        self.reg(PA_SC_BINNER_CNTL_2, 1 << 23);
        self.reg(PA_SC_NGG_MODE_CNTL, 64);
        self.reg(PA_SC_SHADER_CONTROL, 1);
        for i in 0..8 {
            self.reg(CB_MEM0_INFO + 4 * i, 0);
        }

        self.reg(GE_MIN_VTX_INDX, 0);
        self.reg(GE_INDX_OFFSET, 0);
        self.reg(GE_MULTI_PRIM_IB_RESET_EN, 1 << 2);
        self.reg(
            GE_GS_THROTTLE,
            1 | 4 << 3 | 3 << 6 | 0x40 << 9 | 2 << 16 | 3 << 19 | 0xff << 23,
        );
        self.reg(GE_MAX_VTX_INDX, 0xffffffff);
        self.reg(VGT_INSTANCE_BASE_ID, 0);
        self.reg(GE_STEREO_CNTL, 0);
        self.reg(GE_USER_VGPR_EN, 0);
        self.reg(VGT_PRIMITIVEID_RESET, 0);
        self.reg(GE_VRS_RATE, 0);
        self.reg(PA_SU_LINE_STIPPLE_VALUE, 0);
        self.reg(PA_SC_LINE_STIPPLE_STATE, 0);
        self.reg(PA_SU_PRIM_FILTER_CNTL, 0);
        self.reg(
            SPI_GRP_LAUNCH_GUARANTEE_ENABLE,
            1 | 1 << 2 | 1 << 3 | 2 << 5 | 2 << 8 | 1 << 11 | 1 << 15,
        );
        self.reg(
            SPI_GRP_LAUNCH_GUARANTEE_CTRL,
            3 | 4 << 3 | 4 << 6 | 4 << 10 | 8 << 19,
        );

        for i in 0..16 {
            self.reg(PA_SC_VPORT_ZMIN_0 + 8 * i, 0);
            self.reg(PA_SC_VPORT_ZMIN_0 + 8 * i + 4, 1.0_f32.to_bits());
        }

        self.reg(PA_SC_EDGERULE, 0xaaaaaaaa);
        self.reg(PA_SU_HARDWARE_SCREEN_OFFSET, 0);
        self.reg(PA_CL_NGG_CNTL, 30 << 2);
        self.reg(PA_CL_VRS_CNTL, 1 | 1 << 9);
        self.reg(VGT_MULTI_PRIM_IB_RESET_INDX, 0xffffffff);
        self.reg(PA_SU_POINT_SIZE, 8 | 8 << 16);
        self.reg(PA_SU_POINT_MINMAX, 0xffff << 16);
        self.reg(
            SPI_INTERP_CONTROL_0,
            1 | 1 << 1 | 2 << 2 | 3 << 5 | 0 << 8 | 1 << 11,
        );
        self.reg(PA_SU_VTX_CNTL, 1 | 2 << 1 | 5 << 3);
        self.reg(PA_CL_VTE_CNTL, 0x3f | 1 << 10);
        self.reg(DB_RENDER_CONTROL, 0);
        self.reg(SPI_BARYC_CNTL, 0);
        self.reg(PA_SC_CONSERVATIVE_RASTERIZATION_CNTL, 1 << 20);
        self.reg(SPI_SHADER_GS_MESHLET_CTRL, 0);
    }

    fn target(&mut self, va: u64) {
        self.reg(CB_COLOR0_BASE, (va >> 8) as u32);
        self.reg(CB_COLOR0_VIEW, 0);
        self.reg(CB_COLOR0_VIEW2, 0);
        self.reg(CB_COLOR0_ATTRIB, 0);
        self.reg(CB_COLOR0_FDCC_CONTROL, 1 << 2 | 1 << 28);
        self.reg(CB_COLOR0_ATTRIB2, 63 | 63 << 16);
        self.reg(CB_COLOR0_ATTRIB3, 0 | 0 << 15 | 0 << 19 | 1 << 24);
        self.reg(CB_COLOR0_BASE_EXT, (va >> 40) as u32);
        self.reg(CB_COLOR0_INFO, 10 | 0 << 8 | 0 << 11 | 1 << 15 | 1 << 17);
        for i in 1..8 {
            self.reg(CB_COLOR0_INFO + 4 * i, 0);
        }

        self.reg(DB_Z_INFO, 0 | 3 << 2);
        self.reg(DB_STENCIL_INFO, 0 | 1 << 29);
        self.reg(PA_SC_HIZ_INFO, 0);
        self.reg(PA_SC_HIS_INFO, 0);
        self.reg(DB_RENDER_OVERRIDE2, 1 << 27);
        self.reg(DB_RENDER_OVERRIDE, 1 << 12);
        self.reg(DB_DEPTH_CONTROL, 0);
        self.reg(DB_STENCIL_CONTROL, 0);
        self.reg(DB_EQAA, (1 << 16) | (1 << 20));
        self.reg(DB_COUNT_CONTROL, 0);
        self.reg(DB_ALPHA_TO_MASK, 0);
        self.reg(DB_SHADER_CONTROL, 1 << 4);
    }

    fn rasterizer(&mut self) {
        self.reg(PA_SC_AA_CONFIG, 0);

        self.regs(PA_SC_AA_MASK_X0Y0_X1Y0, &[u32::MAX; 2]);

        self.regs(PA_SC_CENTROID_PRIORITY_0, &[0; 2]);
        self.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y0_0, 0);
        self.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y0_0, 0);
        self.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y1_0, 0);
        self.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y1_0, 0);
        self.reg(PA_SC_SAMPLE_PROPERTIES, 0);
        self.reg(PA_SC_MODE_CNTL_0, 1 << 1 | 1 << 5);
        self.reg(PA_SC_MODE_CNTL_1, 0);
        self.reg(PA_SC_LINE_CNTL, 0);
        self.reg(PA_SU_LINE_CNTL, 8);
        self.reg(
            PA_SC_BINNER_CNTL_0,
            3 | 2 << 4 | 2 << 7 | 1 << 18 | 63 << 19 | 1 << 27 | 1 << 28,
        );
        self.reg(PA_SU_SC_MODE_CNTL, 2 << 5 | 2 << 8);
        self.reg(PA_CL_CLIP_CNTL, 1 << 19 | 1 << 24);

        self.reg(CB_TARGET_MASK, 0xf);
        self.reg(CB_SHADER_MASK, 0xf);
        self.reg(CB_COLOR_CONTROL, 1 << 4 | 0xcc << 16);
        self.reg(CB_BLEND0_CONTROL, 0);
        self.reg(SX_PS_DOWNCONVERT, 0);
        self.reg(SX_BLEND_OPT_EPSILON, 0);
        self.reg(SX_BLEND_OPT_CONTROL, 0);
        self.regs(SX_MRT0_BLEND_OPT, &[0; 8]);
    }

    fn rings(&mut self, va: u64) {
        self.regs(
            SPI_GS_THROTTLE_CNTL1,
            &[
                0x12355123,
                0x1544d,
                (va >> 16) as u32,
                ((ATTR_PER_SE >> 16) - 1) | (1 << 17),
            ],
        );
        self.regs(
            GE_POS_RING_BASE,
            &[
                ((va + POS_OFFSET) >> 16) as u32,
                POS_PER_SE >> 5,
                ((va + PRIM_OFFSET) >> 16) as u32,
                (PRIM_PER_SE >> 5) | (2 << 16) | (3 << 18) | (3 << 21) | (1 << 26) | (1 << 27),
            ],
        );
    }

    fn viewport(&mut self, width: u32, height: u32) {
        let x = (width as f32 / 2.0).to_bits();
        let y = (height as f32 / 2.0).to_bits();
        self.regs(PA_CL_VPORT_XSCALE, &[x, x, y, y, 1f32.to_bits(), 0]);
        self.regs(PA_CL_GB_VERT_CLIP_ADJ, &[1f32.to_bits(); 4]);
        self.regs(PA_SC_VPORT_SCISSOR_0_TL, &[0, width | height << 16]);
        self.reg(PA_SC_WINDOW_OFFSET, 0);
        // Window-scissor bottom right is inclusive on GFX12.
        self.reg(
            PA_SC_WINDOW_SCISSOR_TL + 4,
            (width - 1) | (height - 1) << 16,
        );
        self.reg(PA_SC_CLIPRECT_RULE, 0xffff);
    }

    fn shaders(&mut self, d: &Draw) {
        self.reg(SPI_SHADER_PGM_LO_ES, (d.vs_va >> 8) as u32);
        self.reg(SPI_SHADER_PGM_HI_ES, (d.vs_va >> 40) as u32);
        self.reg(SPI_SHADER_PGM_RSRC1_GS, (d.vs_vgprs - 1) / 8 | 0xc0 << 12);
        let descriptor_words = if d.interpolated { 4 } else { 0 };
        self.reg(SPI_SHADER_PGM_RSRC2_GS, (4 + descriptor_words) << 1);
        self.reg(SPI_SHADER_PGM_RSRC4_GS, 0x3ff | 1 << 11 | 127 << 16);
        if d.interpolated {
            // The NGG vertex program stores one XYZW float parameter per vertex
            // through this descriptor into the private attribute ring.
            self.regs(
                SPI_SHADER_USER_DATA_GS_0,
                &[
                    d.rings_va as u32,
                    (d.rings_va >> 32) as u32 | (16 << 16) | (3 << 30),
                    u32::MAX,
                    4 | 5 << 3 | 6 << 6 | 7 << 9 | 63 << 12 | 2 << 21 | 3 << 28,
                ],
            );
        }
        self.regs(
            SPI_SHADER_USER_DATA_GS_0 + descriptor_words * 4,
            &[
                d.first_vertex,
                0,
                d.vertex_va as u32,
                (d.vertex_va >> 32) as u32,
            ],
        );
        self.reg(PA_CL_VS_OUT_CNTL, 0);
        self.reg(VGT_GS_INSTANCE_CNT, 1 << 2);
        self.regs(SPI_SHADER_IDX_FORMAT, &[1, 4]); // index and XYZW position exports
        self.reg(GE_MAX_OUTPUT_PER_SUBGROUP, 128);
        self.reg(GE_NGG_SUBGRP_CNTL, 1);
        self.reg(GE_CNTL, 128 | 128 << 9 | 256 << 21 | 1 << 31);
        self.reg(VGT_PRIMITIVEID_EN, 0);
        self.reg(VGT_SHADER_STAGES_EN, 1 << 22); // wave32 NGG

        self.reg(SPI_SHADER_PGM_LO_PS, (d.ps_va >> 8) as u32);
        self.reg(SPI_SHADER_PGM_LO_PS + 4, (d.ps_va >> 40) as u32);
        self.reg(SPI_SHADER_PGM_RSRC1_PS, (d.ps_vgprs - 1) / 8 | 0xc0 << 12);
        self.reg(SPI_SHADER_PGM_RSRC2_PS, 0);
        // One parameter export (encoded as count minus one) and one PS input,
        // or NO_PC_EXPORT for the constant-color pipeline.
        self.reg(
            SPI_SHADER_GS_OUT_CONFIG_PS,
            if d.interpolated { 1 << 11 } else { 1 << 10 },
        );
        self.regs(SPI_PS_INPUT_ENA, &[2, 2]); // PERSP_CENTER required even with no varyings
        if d.interpolated {
            self.reg(SPI_PS_INPUT_CNTL_0, 0); // smooth attribute at offset zero
        }
        self.reg(SPI_PS_IN_CONTROL, 1 << 15);
        self.reg(PA_SC_HISZ_CONTROL, 2);
        self.reg(SPI_SHADER_Z_FORMAT, 0);
        self.reg(SPI_SHADER_COL_FORMAT, 9); // SPI_SHADER_32_ABGR
    }
}

/// Build a non-indexed GFX12 draw. The service separately validates allocation
/// sizes, the vertex binding range, GPU VM ownership and shader interfaces.
pub fn draw(d: &Draw) -> Result<Vec<u32>, &'static str> {
    if !(1..=64).contains(&d.width) || !(1..=64).contains(&d.height) || d.vertex_count != 3 {
        return Err("unsupported offscreen extent or vertex count");
    }
    if !(1..=256).contains(&d.vs_vgprs) || !(1..=256).contains(&d.ps_vgprs) {
        return Err("invalid shader VGPR count");
    }
    let stride = if d.interpolated { 28 } else { 12 };
    let vertex_end = (u64::from(d.first_vertex) + u64::from(d.vertex_count)) * stride;
    if vertex_end > 1 << 31
        || !valid_va(d.vertex_va, 4, vertex_end)
        || !valid_va(d.vs_va, 256, 256)
        || !valid_va(d.ps_va, 256, 256)
        || !valid_va(d.target_va, 256, u64::from(COLOR_PITCH * 64))
        || !valid_va(d.rings_va, RING_ALIGN, RING_BYTES)
    {
        return Err("invalid offscreen GPU address or range");
    }
    let mut g = Graphics(Blob::default());
    g.preamble();
    g.rings(d.rings_va);
    g.target(d.target_va);
    g.viewport(d.width, d.height);
    g.rasterizer();
    g.shaders(d);
    g.packet(op::SET_UCONFIG_REG_INDEX, &[((VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | 1 << 28, 4]); // triangle list
    g.packet(op::NUM_INSTANCES, &[1]);
    g.packet(op::DRAW_INDEX_AUTO, &[d.vertex_count, 2]);
    Ok(g.0.dw)
}

// ---------------------------------------------------------------------------
// Composable GFX12 RenderPassBuilder / GraphicsState / DynamicState API
// ---------------------------------------------------------------------------

/// Color render-target formats supported by GFX12 CB attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorFormat {
    /// Unused attachment slot (`VK_ATTACHMENT_UNUSED`): disables CB target and export mask bits.
    Unused,
    /// 8-bit single-channel R UNORM (`COLOR_8`, `NUMBER_UNORM`, `SWAP_STD`).
    R8Unorm,
    /// 8-bit single-channel R SNORM (`COLOR_8`, `NUMBER_SNORM`, `SWAP_STD`).
    R8Snorm,
    /// 8-bit single-channel R UINT (`COLOR_8`, `NUMBER_UINT`, `SWAP_STD`).
    R8Uint,
    /// 8-bit single-channel R SINT (`COLOR_8`, `NUMBER_SINT`, `SWAP_STD`).
    R8Sint,
    /// 8-bit two-channel RG UNORM (`COLOR_8_8`, `NUMBER_UNORM`, `SWAP_STD`).
    Rg8Unorm,
    /// 8-bit two-channel RG SNORM (`COLOR_8_8`, `NUMBER_SNORM`, `SWAP_STD`).
    Rg8Snorm,
    /// 8-bit two-channel RG UINT (`COLOR_8_8`, `NUMBER_UINT`, `SWAP_STD`).
    Rg8Uint,
    /// 8-bit two-channel RG SINT (`COLOR_8_8`, `NUMBER_SINT`, `SWAP_STD`).
    Rg8Sint,
    /// 8-bit per channel RGBA UNORM (`COLOR_8_8_8_8`, `NUMBER_UNORM`, `SWAP_STD`).
    Rgba8Unorm,
    /// 8-bit per channel RGBA SNORM (`COLOR_8_8_8_8`, `NUMBER_SNORM`, `SWAP_STD`).
    Rgba8Snorm,
    /// 8-bit per channel RGBA UINT (`COLOR_8_8_8_8`, `NUMBER_UINT`, `SWAP_STD`).
    Rgba8Uint,
    /// 8-bit per channel RGBA SINT (`COLOR_8_8_8_8`, `NUMBER_SINT`, `SWAP_STD`).
    Rgba8Sint,
    /// 8-bit per channel BGRA UNORM (`COLOR_8_8_8_8`, `NUMBER_UNORM`, `SWAP_ALT`).
    Bgra8Unorm,
    /// 8-bit per channel RGBA sRGB (`COLOR_8_8_8_8`, `NUMBER_SRGB`, `SWAP_STD`).
    Rgba8Srgb,
    /// 8-bit per channel BGRA sRGB (`COLOR_8_8_8_8`, `NUMBER_SRGB`, `SWAP_ALT`).
    Bgra8Srgb,
    /// 16-bit single-channel R UNORM (`COLOR_16`, `NUMBER_UNORM`, `SWAP_STD`).
    R16Unorm,
    /// 16-bit single-channel R SNORM (`COLOR_16`, `NUMBER_SNORM`, `SWAP_STD`).
    R16Snorm,
    /// 16-bit single-channel R UINT (`COLOR_16`, `NUMBER_UINT`, `SWAP_STD`).
    R16Uint,
    /// 16-bit single-channel R SINT (`COLOR_16`, `NUMBER_SINT`, `SWAP_STD`).
    R16Sint,
    /// 16-bit single-channel R half-float (`COLOR_16`, `NUMBER_FLOAT`, `SWAP_STD`).
    R16Sfloat,
    /// 16-bit two-channel RG UNORM (`COLOR_16_16`, `NUMBER_UNORM`, `SWAP_STD`).
    Rg16Unorm,
    /// 16-bit two-channel RG SNORM (`COLOR_16_16`, `NUMBER_SNORM`, `SWAP_STD`).
    Rg16Snorm,
    /// 16-bit two-channel RG UINT (`COLOR_16_16`, `NUMBER_UINT`, `SWAP_STD`).
    Rg16Uint,
    /// 16-bit two-channel RG SINT (`COLOR_16_16`, `NUMBER_SINT`, `SWAP_STD`).
    Rg16Sint,
    /// 16-bit two-channel RG half-float (`COLOR_16_16`, `NUMBER_FLOAT`, `SWAP_STD`).
    Rg16Sfloat,
    /// 16-bit per channel RGBA UNORM (`COLOR_16_16_16_16`, `NUMBER_UNORM`, `SWAP_STD`).
    Rgba16Unorm,
    /// 16-bit per channel RGBA SNORM (`COLOR_16_16_16_16`, `NUMBER_SNORM`, `SWAP_STD`).
    Rgba16Snorm,
    /// 16-bit per channel RGBA UINT (`COLOR_16_16_16_16`, `NUMBER_UINT`, `SWAP_STD`).
    Rgba16Uint,
    /// 16-bit per channel RGBA SINT (`COLOR_16_16_16_16`, `NUMBER_SINT`, `SWAP_STD`).
    Rgba16Sint,
    /// 16-bit half-float RGBA (`COLOR_16_16_16_16`, `NUMBER_FLOAT`, `SWAP_STD`).
    Rgba16F,
    /// 32-bit single-channel R UINT (`COLOR_32`, `NUMBER_UINT`, `SWAP_STD`).
    R32Uint,
    /// 32-bit single-channel R SINT (`COLOR_32`, `NUMBER_SINT`, `SWAP_STD`).
    R32Sint,
    /// 32-bit single-channel R float (`COLOR_32`, `NUMBER_FLOAT`, `SWAP_STD`).
    R32Sfloat,
    /// 32-bit two-channel RG UINT (`COLOR_32_32`, `NUMBER_UINT`, `SWAP_STD`).
    Rg32Uint,
    /// 32-bit two-channel RG SINT (`COLOR_32_32`, `NUMBER_SINT`, `SWAP_STD`).
    Rg32Sint,
    /// 32-bit two-channel RG float (`COLOR_32_32`, `NUMBER_FLOAT`, `SWAP_STD`).
    Rg32Sfloat,
    /// 32-bit per channel RGBA UINT (`COLOR_32_32_32_32`, `NUMBER_UINT`, `SWAP_STD`).
    Rgba32Uint,
    /// 32-bit per channel RGBA SINT (`COLOR_32_32_32_32`, `NUMBER_SINT`, `SWAP_STD`).
    Rgba32Sint,
    /// 32-bit float RGBA (`COLOR_32_32_32_32`, `NUMBER_FLOAT`, `SWAP_STD`).
    Rgba32F,
    /// Packed 10-bit RGB, 2-bit Alpha UNORM (`COLOR_2_10_10_10`, `NUMBER_UNORM`, `SWAP_STD`).
    Rgb10A2Unorm,
    /// Packed 11-bit R, 11-bit G, 10-bit B unsigned float (`COLOR_10_11_11`, `NUMBER_FLOAT`, `SWAP_STD`).
    B10G11R11Ufloat,
    /// Packed 5-bit R, 6-bit G, 5-bit B UNORM (`COLOR_5_6_5`, `NUMBER_UNORM`, `SWAP_STD_REV`).
    R5G6B5Unorm,
}

impl ColorFormat {
    /// Returns `true` for integer (`Uint` / `Sint`) color formats, where GFX12 CB
    /// blending must be bypassed (`BLEND_BYPASS = 1`, `CB_BLENDn_CONTROL = 0`).
    pub const fn is_integer(self) -> bool {
        matches!(
            self,
            Self::R8Uint
                | Self::R8Sint
                | Self::Rg8Uint
                | Self::Rg8Sint
                | Self::Rgba8Uint
                | Self::Rgba8Sint
                | Self::R16Uint
                | Self::R16Sint
                | Self::Rg16Uint
                | Self::Rg16Sint
                | Self::Rgba16Uint
                | Self::Rgba16Sint
                | Self::R32Uint
                | Self::R32Sint
                | Self::Rg32Uint
                | Self::Rg32Sint
                | Self::Rgba32Uint
                | Self::Rgba32Sint
        )
    }

    /// Bytes per pixel.
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Unused => 0,
            Self::R8Unorm | Self::R8Snorm | Self::R8Uint | Self::R8Sint => 1,
            Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rg8Uint
            | Self::Rg8Sint
            | Self::R16Unorm
            | Self::R16Snorm
            | Self::R16Uint
            | Self::R16Sint
            | Self::R16Sfloat
            | Self::R5G6B5Unorm => 2,
            Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Rgba8Uint
            | Self::Rgba8Sint
            | Self::Bgra8Unorm
            | Self::Rgba8Srgb
            | Self::Bgra8Srgb
            | Self::Rg16Unorm
            | Self::Rg16Snorm
            | Self::Rg16Uint
            | Self::Rg16Sint
            | Self::Rg16Sfloat
            | Self::R32Uint
            | Self::R32Sint
            | Self::R32Sfloat
            | Self::Rgb10A2Unorm
            | Self::B10G11R11Ufloat => 4,
            Self::Rgba16Unorm
            | Self::Rgba16Snorm
            | Self::Rgba16Uint
            | Self::Rgba16Sint
            | Self::Rgba16F
            | Self::Rg32Uint
            | Self::Rg32Sint
            | Self::Rg32Sfloat => 8,
            Self::Rgba32Uint | Self::Rgba32Sint | Self::Rgba32F => 16,
        }
    }

    /// Checked minimum 256B-aligned linear pitch in bytes for `width` pixels,
    /// returning `None` on `u32` overflow.
    pub const fn checked_aligned_pitch_bytes(self, width: u32) -> Option<u32> {
        match width.checked_mul(self.bytes_per_pixel()) {
            Some(bytes) => bytes.checked_next_multiple_of(TARGET_ALIGN_BYTES as u32),
            None => None,
        }
    }

    /// Minimum 256B-aligned linear pitch in bytes for `width` pixels.
    ///
    /// Panics on `u32` overflow; prefer [`Self::checked_aligned_pitch_bytes`] for
    /// untrusted widths.
    pub const fn aligned_pitch_bytes(self, width: u32) -> u32 {
        match self.checked_aligned_pitch_bytes(width) {
            Some(pitch) => pitch,
            None => panic!("color attachment pitch overflow"),
        }
    }

    /// Packed `CB_COLORn_INFO` value for linear targets.
    pub const fn cb_color_info(self) -> u32 {
        // ColorFormat enum in gfx12.json:
        // COLOR_8 = 1, COLOR_16 = 2, COLOR_8_8 = 3, COLOR_32 = 4, COLOR_16_16 = 5,
        // COLOR_10_11_11 = 6, COLOR_2_10_10_10 = 9, COLOR_8_8_8_8 = 10,
        // COLOR_32_32 = 11, COLOR_16_16_16_16 = 12, COLOR_32_32_32_32 = 14,
        // COLOR_5_6_5 = 16
        // SurfaceNumber: UNORM = 0, SNORM = 1, UINT = 4, SINT = 5, SRGB = 6, FLOAT = 7
        // SurfaceSwap: SWAP_STD = 0, SWAP_ALT = 1, SWAP_STD_REV = 2
        let (fmt, num_type, swap, blend_clamp) = match self {
            Self::Unused => return 0,
            Self::R8Unorm => (1u32, 0u32, 0u32, 1u32),
            Self::R8Snorm => (1, 1, 0, 1),
            Self::R8Uint => (1, 4, 0, 0),
            Self::R8Sint => (1, 5, 0, 0),
            Self::Rg8Unorm => (3, 0, 0, 1),
            Self::Rg8Snorm => (3, 1, 0, 1),
            Self::Rg8Uint => (3, 4, 0, 0),
            Self::Rg8Sint => (3, 5, 0, 0),
            Self::Rgba8Unorm => (10, 0, 0, 1),
            Self::Rgba8Snorm => (10, 1, 0, 1),
            Self::Rgba8Uint => (10, 4, 0, 0),
            Self::Rgba8Sint => (10, 5, 0, 0),
            Self::Bgra8Unorm => (10, 0, 1, 1),
            Self::Rgba8Srgb => (10, 6, 0, 1),
            Self::Bgra8Srgb => (10, 6, 1, 1),
            Self::R16Unorm => (2, 0, 0, 1),
            Self::R16Snorm => (2, 1, 0, 1),
            Self::R16Uint => (2, 4, 0, 0),
            Self::R16Sint => (2, 5, 0, 0),
            Self::R16Sfloat => (2, 7, 0, 0),
            Self::Rg16Unorm => (5, 0, 0, 1),
            Self::Rg16Snorm => (5, 1, 0, 1),
            Self::Rg16Uint => (5, 4, 0, 0),
            Self::Rg16Sint => (5, 5, 0, 0),
            Self::Rg16Sfloat => (5, 7, 0, 0),
            Self::Rgba16Unorm => (12, 0, 0, 1),
            Self::Rgba16Snorm => (12, 1, 0, 1),
            Self::Rgba16Uint => (12, 4, 0, 0),
            Self::Rgba16Sint => (12, 5, 0, 0),
            Self::Rgba16F => (12, 7, 0, 0),
            Self::R32Uint => (4, 4, 0, 0),
            Self::R32Sint => (4, 5, 0, 0),
            Self::R32Sfloat => (4, 7, 0, 0),
            Self::Rg32Uint => (11, 4, 0, 0),
            Self::Rg32Sint => (11, 5, 0, 0),
            Self::Rg32Sfloat => (11, 7, 0, 0),
            Self::Rgba32Uint => (14, 4, 0, 0),
            Self::Rgba32Sint => (14, 5, 0, 0),
            Self::Rgba32F => (14, 7, 0, 0),
            Self::Rgb10A2Unorm => (9, 0, 0, 1),
            Self::B10G11R11Ufloat => (6, 7, 0, 0),
            Self::R5G6B5Unorm => (16, 0, 2, 1),
        };
        let blend_bypass = if self.is_integer() { 1u32 << 16 } else { 0u32 };
        fmt | (num_type << 8)
            | (swap << 11)
            | (blend_clamp << 15)
            | blend_bypass
            | (1 << 17) // SIMPLE_FLOAT = 1
    }

    /// `SPI_SHADER_COL_FORMAT` nibble (`SPI_SHADER_32_R = 1`, `SPI_SHADER_32_GR = 2`,
    /// `SPI_SHADER_32_ABGR = 9` for active color targets, `0` if `Unused`).
    pub const fn spi_shader_col_format(self) -> u32 {
        match self {
            Self::Unused => 0,
            Self::R32Uint | Self::R32Sint | Self::R32Sfloat => 1,
            Self::Rg32Uint | Self::Rg32Sint | Self::Rg32Sfloat => 2,
            _ => 9,
        }
    }

    /// True if this format supports (and on GFX12 requires for full separate
    /// alpha blending / RB+ downconversion) packed FP16 PS exports
    /// (`SPI_SHADER_FP16_ABGR = 4`).
    pub const fn prefers_fp16_export(self) -> bool {
        matches!(
            self,
            Self::R8Unorm
                | Self::R8Snorm
                | Self::Rg8Unorm
                | Self::Rg8Snorm
                | Self::Rgba8Unorm
                | Self::Rgba8Snorm
                | Self::Bgra8Unorm
                | Self::Rgba8Srgb
                | Self::Bgra8Srgb
                | Self::R5G6B5Unorm
                | Self::Rgb10A2Unorm
                | Self::B10G11R11Ufloat
                | Self::R16Sfloat
                | Self::Rg16Sfloat
                | Self::Rgba16F
        )
    }

    /// `SX_PS_DOWNCONVERT` 4-bit field when using `SPI_SHADER_FP16_ABGR`.
    pub const fn sx_ps_downconvert_fp16(self) -> u32 {
        match self {
            Self::R8Unorm
            | Self::R8Snorm
            | Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Bgra8Unorm
            | Self::Rgba8Srgb
            | Self::Bgra8Srgb => 5, // SX_RT_EXPORT_8_8_8_8
            Self::R5G6B5Unorm => 6,     // SX_RT_EXPORT_5_6_5
            Self::Rgb10A2Unorm => 4,    // SX_RT_EXPORT_2_10_10_10
            Self::B10G11R11Ufloat => 3, // SX_RT_EXPORT_10_11_11
            _ => 0,                     // SX_RT_EXPORT_NO_CONVERSION
        }
    }

    /// `SX_BLEND_OPT_EPSILON` 4-bit field when using `SPI_SHADER_FP16_ABGR`.
    pub const fn sx_blend_opt_epsilon_fp16(self) -> u32 {
        match self {
            Self::R8Unorm
            | Self::R8Snorm
            | Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Bgra8Unorm => 6, // 8BIT_FORMAT_0_5
            Self::R5G6B5Unorm => 4, // 6BIT_FORMAT_0_5
            _ => 0,
        }
    }

    /// Required byte footprint for a single-mip `SW_64KB_2D` color plane with
    /// `samples` (`1` or `4`), returning `None` on invalid inputs or `u64` overflow.
    ///
    /// GFX12 `ADDR3_64KB_2D` packs `65536 / (bpp * samples)` pixels per 64 KiB block:
    /// - `4` bpp, `4x` (`16` B/px): `64 x 64` pixels per 64 KiB block
    /// - `8` bpp, `4x` (`32` B/px): `64 x 32` pixels per 64 KiB block
    pub const fn sw_64kb_2d_msaa_bytes(self, width: u32, height: u32, samples: u8) -> Option<u64> {
        if matches!(self, Self::Unused) || width == 0 || height == 0 || (samples != 1 && samples != 4) {
            return None;
        }
        let log2_bpp = self.bytes_per_pixel().trailing_zeros();
        let log2_samples = (samples as u32).trailing_zeros();
        let block_bits = 16u32 - (log2_bpp + log2_samples);
        let bw = 1u32 << ((block_bits >> 1) + (block_bits & 1));
        let bh = 1u32 << (block_bits >> 1);
        let bx = width.div_ceil(bw) as u64;
        let by = height.div_ceil(bh) as u64;
        match bx.checked_mul(by) {
            Some(blocks) => blocks.checked_mul(DB_ALIGN_BYTES),
            None => None,
        }
    }
}

/// Color attachment bound to `CB_COLOR{0..3}` (`1x` linear or `4x` `SW_64KB_2D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorAttachment {
    /// GPU VA of the color surface (256B-aligned for `1x` linear, 64 KiB-aligned for `SW_MODE_64KB_2D`).
    pub va: u64,
    /// Logical width in pixels (`1..=4096`).
    pub width: u32,
    /// Logical height in pixels (`1..=4096`).
    pub height: u32,
    /// Linear row stride in bytes (`0` = auto-align `width * bpp` to 256 bytes for `1x` linear,
    /// or must be `0` for `SW_MODE_64KB_2D`; otherwise must be `>= width * bpp` and 256-byte aligned).
    pub pitch_bytes: u32,
    /// Surface pixel format.
    pub format: ColorFormat,
    /// MSAA sample count (`1` or `4`).
    pub sample_count: u8,
    /// Enable `SW_MODE_64KB_2D` tiling on 1x color targets (`pitch_bytes` must be `0` and VA 64 KiB-aligned).
    pub tiled_64kb: bool,
    /// Enable GFX12 inline DCC compression (`CB_COLOR*_FDCC_CONTROL` MAX_COMPRESSED_BLOCK_SIZE=256B;
    /// requires `SW_MODE_64KB_2D` tiled target backed by an `ATRIUM_GPU_BO_DCC` allocation).
    pub dcc: bool,
    /// The mip drawn into, of a tiled target (gfx1036 only): `width` and
    /// `height` are then mip 0's and `va` the image's, and the CB finds the
    /// level itself. `0` for a linear target, whose mip is its own surface.
    pub mip_level: u32,
    /// The tiled target's mip count (`1..=15`), which places every level;
    /// `1` for a linear target.
    pub mip_levels: u32,
    /// The layer drawn into, of a layered tiled target (gfx1036 only): `va`
    /// is then the image's, and the CB finds the layer itself (its swizzle
    /// XORs the slice into the address). `0` for any other target.
    pub layer: u32,
    /// The layered tiled target's layer count (`1..=8192`); `1` otherwise.
    pub layers: u32,
}

impl Default for ColorAttachment {
    fn default() -> Self {
        Self {
            va: 0,
            width: 1,
            height: 1,
            pitch_bytes: 0,
            format: ColorFormat::Rgba8Unorm,
            sample_count: 1,
            tiled_64kb: false,
            dcc: false,
            mip_level: 0,
            mip_levels: 1,
            layer: 0,
            layers: 1,
        }
    }
}

/// Depth/stencil attachment formats supported by GFX12 DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthStencilFormat {
    /// 16-bit unorm depth without stencil (`Z_16`).
    D16Unorm,
    /// 32-bit floating-point depth without stencil (`Z_32_FLOAT`).
    D32Sfloat,
    /// 24-bit unorm depth + 8-bit stencil (`Z_24`, `STENCIL_8`).
    D24UnormS8Uint,
    /// 32-bit floating-point depth + separate 8-bit stencil (`Z_32_FLOAT`, `STENCIL_8`).
    D32SfloatS8Uint,
}

impl DepthStencilFormat {
    const fn db_z_format(self) -> u32 {
        match self {
            Self::D16Unorm => 1,                          // Z_16
            Self::D24UnormS8Uint => 2,                    // Z_24
            Self::D32Sfloat | Self::D32SfloatS8Uint => 3, // Z_32_FLOAT
        }
    }

    const fn has_stencil(self) -> bool {
        matches!(self, Self::D24UnormS8Uint | Self::D32SfloatS8Uint)
    }

    const fn poly_offset_db_fmt_cntl(self) -> (u32, f32) {
        match self {
            Self::D32Sfloat | Self::D32SfloatS8Uint => (((-23i32) as u32 & 0xff) | (1 << 8), 1.0_f32),
            Self::D24UnormS8Uint => ((-24i32) as u32 & 0xff, 2.0_f32),
            Self::D16Unorm => ((-16i32) as u32 & 0xff, 2.0_f32),
        }
    }

    /// Required byte footprint for a single-mip `SW_64KB_2D` depth plane (`1xAA`).
    ///
    /// GFX12 DB only supports `SW_64KB_2D` / `SW_256KB_2D`:
    /// - 16bpp (`D16Unorm`): `256 x 128` pixels per 64 KiB block
    /// - 32bpp (`D32Sfloat`, `D24UnormS8Uint`, `D32SfloatS8Uint`): `128 x 128` pixels per 64 KiB block
    pub const fn sw_64kb_2d_z_bytes(self, width: u32, height: u32) -> Option<u64> {
        self.sw_64kb_2d_msaa_z_bytes(width, height, 1)
    }

    /// Required byte footprint for a single-mip `SW_64KB_2D` depth plane with
    /// `samples` (`1` or `4`), returning `None` on invalid inputs or `u64` overflow.
    ///
    /// - `16` bpp (`D16Unorm`): `256 x 128` (`1x`), `128 x 64` (`4x`)
    /// - `32` bpp (`D32Sfloat`, `D24UnormS8Uint`, `D32SfloatS8Uint`): `128 x 128` (`1x`), `64 x 64` (`4x`)
    pub const fn sw_64kb_2d_msaa_z_bytes(
        self,
        width: u32,
        height: u32,
        samples: u8,
    ) -> Option<u64> {
        if width == 0 || height == 0 || (samples != 1 && samples != 4) {
            return None;
        }
        let (bw, bh) = match (self, samples) {
            (Self::D16Unorm, 1) => (256u32, 128u32),
            (Self::D16Unorm, 4) => (128u32, 64u32),
            (Self::D32Sfloat | Self::D24UnormS8Uint | Self::D32SfloatS8Uint, 1) => (128u32, 128u32),
            (Self::D32Sfloat | Self::D24UnormS8Uint | Self::D32SfloatS8Uint, 4) => (64u32, 64u32),
            _ => return None,
        };
        let bx = width.div_ceil(bw) as u64;
        let by = height.div_ceil(bh) as u64;
        match bx.checked_mul(by) {
            Some(blocks) => blocks.checked_mul(DB_ALIGN_BYTES),
            None => None,
        }
    }

    /// Required byte footprint for a single-mip `SW_64KB_2D` 8-bit stencil plane (`256 x 256` per 64 KiB block, `1xAA`).
    pub const fn sw_64kb_2d_stencil_bytes(width: u32, height: u32) -> Option<u64> {
        Self::sw_64kb_2d_msaa_stencil_bytes(width, height, 1)
    }

    /// Required byte footprint for a single-mip `SW_64KB_2D` 8-bit stencil plane
    /// with `samples` (`1` -> `256 x 256`, `4` -> `128 x 128`).
    pub const fn sw_64kb_2d_msaa_stencil_bytes(
        width: u32,
        height: u32,
        samples: u8,
    ) -> Option<u64> {
        if width == 0 || height == 0 || (samples != 1 && samples != 4) {
            return None;
        }
        let (bw, bh) = if samples == 4 { (128u32, 128u32) } else { (256u32, 256u32) };
        let bx = width.div_ceil(bw) as u64;
        let by = height.div_ceil(bh) as u64;
        match bx.checked_mul(by) {
            Some(blocks) => blocks.checked_mul(DB_ALIGN_BYTES),
            None => None,
        }
    }
}

/// Depth/stencil attachment configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthStencilAttachment {
    /// 64 KiB-aligned depth read base GPU VA.
    pub z_read_va: u64,
    /// 64 KiB-aligned depth write base GPU VA (usually equal to `z_read_va`).
    pub z_write_va: u64,
    /// Optional 64 KiB-aligned stencil read base GPU VA (for `S8` formats).
    pub stencil_read_va: Option<u64>,
    /// Optional 64 KiB-aligned stencil write base GPU VA.
    pub stencil_write_va: Option<u64>,
    /// Attachment width in pixels (`1..=4096`).
    pub width: u32,
    /// Attachment height in pixels (`1..=4096`).
    pub height: u32,
    /// Depth/stencil format.
    pub format: DepthStencilFormat,
    /// MSAA sample count (`1` or `4`).
    pub sample_count: u8,
}

impl Default for DepthStencilAttachment {
    fn default() -> Self {
        Self {
            z_read_va: 0,
            z_write_va: 0,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 1,
            height: 1,
            format: DepthStencilFormat::D32Sfloat,
            sample_count: 1,
        }
    }
}

/// Render pass target configuration passed to [`RenderPassBuilder::begin_render_pass`].
#[derive(Debug, Clone)]
pub struct RenderPassDesc {
    /// 64 KiB-aligned GPU VA of the NGG attribute/position/primitive rings ([`RING_BYTES`]).
    pub rings_va: u64,
    /// Render area width in pixels (`1..=4096`).
    pub width: u32,
    /// Render area height in pixels (`1..=4096`).
    pub height: u32,
    /// Color attachments `0..4`.
    pub color_attachments: Vec<ColorAttachment>,
    /// Optional depth/stencil attachment.
    pub depth_stencil: Option<DepthStencilAttachment>,
    /// Render pass MSAA sample count (`1` or `4`).
    pub sample_count: u8,
}

impl Default for RenderPassDesc {
    fn default() -> Self {
        Self {
            rings_va: 0,
            width: 1,
            height: 1,
            color_attachments: Vec::new(),
            depth_stencil: None,
            sample_count: 1,
        }
    }
}

/// Depth and stencil comparison function (`CompareFrag` in `gfx12.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum CompareOp {
    /// Never pass (`FRAG_NEVER`).
    Never = 0,
    /// Pass if incoming < stored (`FRAG_LESS`).
    Less = 1,
    /// Pass if incoming == stored (`FRAG_EQUAL`).
    Equal = 2,
    /// Pass if incoming <= stored (`FRAG_LEQUAL`).
    LessOrEqual = 3,
    /// Pass if incoming > stored (`FRAG_GREATER`).
    Greater = 4,
    /// Pass if incoming != stored (`FRAG_NOTEQUAL`).
    NotEqual = 5,
    /// Pass if incoming >= stored (`FRAG_GEQUAL`).
    GreaterOrEqual = 6,
    /// Always pass (`FRAG_ALWAYS`).
    #[default]
    Always = 7,
}

impl GraphicsPipelineState {
    /// `DB_SHADER_CONTROL.Z_ORDER`: `LATE_Z` (0) when the pixel shader
    /// exports depth, or writes memory without asking for early tests
    /// (the test must see the shader's depth, and a fragment that fails
    /// must still have run); `EARLY_Z_THEN_LATE_Z` (1) otherwise.
    pub const fn z_order(&self) -> u32 {
        if self.ps_writes_depth || (self.ps_writes_memory && !self.ps_early_fragment_tests) {
            0
        } else {
            1
        }
    }
}

/// Stencil buffer update operation (`StencilOp` in `gfx12.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum StencilOp {
    /// Keep current value (`STENCIL_KEEP`).
    #[default]
    Keep = 0,
    /// Set to 0 (`STENCIL_ZERO`).
    Zero = 1,
    /// Replace with reference (`STENCIL_REPLACE_TEST`).
    Replace = 3,
    /// Increment and clamp to 255 (`STENCIL_ADD_CLAMP`).
    IncrementAndClamp = 5,
    /// Decrement and clamp to 0 (`STENCIL_SUB_CLAMP`).
    DecrementAndClamp = 6,
    /// Bitwise invert (`STENCIL_INVERT`).
    Invert = 7,
    /// Increment with wrap (`STENCIL_ADD_WRAP`).
    IncrementAndWrap = 8,
    /// Decrement with wrap (`STENCIL_SUB_WRAP`).
    DecrementAndWrap = 9,
}

/// Per-face stencil test & action state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StencilFaceState {
    /// Action when stencil test fails.
    pub fail_op: StencilOp,
    /// Action when both stencil and depth tests pass.
    pub pass_op: StencilOp,
    /// Action when stencil passes and depth fails.
    pub depth_fail_op: StencilOp,
    /// Comparison function.
    pub compare_op: CompareOp,
    /// Stencil compare mask.
    pub compare_mask: u8,
    /// Stencil write mask.
    pub write_mask: u8,
    /// Stencil reference value.
    pub reference: u8,
}

impl Default for StencilFaceState {
    fn default() -> Self {
        Self {
            fail_op: StencilOp::Keep,
            pass_op: StencilOp::Keep,
            depth_fail_op: StencilOp::Keep,
            compare_op: CompareOp::Always,
            compare_mask: 0xff,
            write_mask: 0xff,
            reference: 0,
        }
    }
}

/// Scaling mode for `VK_EXT_depth_bias_control` (`PA_SU_POLY_OFFSET_DB_FMT_CNTL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DepthBiasRepresentation {
    /// Depth-buffer format least-representable value (`VK_DEPTH_BIAS_REPRESENTATION_LEAST_REPRESENTABLE_VALUE_FORMAT_EXT`).
    #[default]
    LeastRepresentableValueFormat,
    /// Force UNORM-equivalent scaling even on float depth buffers (`VK_DEPTH_BIAS_REPRESENTATION_LEAST_REPRESENTABLE_VALUE_FORCE_UNORM_EXT`).
    LeastRepresentableValueForceUnorm,
    /// Raw floating-point depth units (`VK_DEPTH_BIAS_REPRESENTATION_FLOAT_EXT`).
    Float,
}

/// Depth bias / polygon offset parameters (`PA_SU_POLY_OFFSET_*`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DepthBiasState {
    /// Constant depth bias factor.
    pub constant_factor: f32,
    /// Maximum depth bias clamp.
    pub clamp: f32,
    /// Slope-dependent depth bias factor.
    pub slope_factor: f32,
    /// Depth bias representation (`VK_EXT_depth_bias_control`).
    pub representation: DepthBiasRepresentation,
    /// When true, bypass depth-format exponent rounding factor (`depthBiasExact`).
    pub exact: bool,
}

/// Combined depth & stencil pipeline state.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DepthStencilState {
    /// Enable depth testing (`DB_DEPTH_CONTROL.Z_ENABLE`).
    pub depth_test_enable: bool,
    /// Enable depth buffer writes (`DB_DEPTH_CONTROL.Z_WRITE_ENABLE`).
    pub depth_write_enable: bool,
    /// Depth comparison function (`DB_DEPTH_CONTROL.ZFUNC`).
    pub depth_compare_op: CompareOp,
    /// Enable depth bounds testing (`DB_DEPTH_CONTROL.DEPTH_BOUNDS_ENABLE`).
    pub depth_bounds_test_enable: bool,
    /// Minimum depth bound.
    pub min_depth_bounds: f32,
    /// Maximum depth bound.
    pub max_depth_bounds: f32,
    /// Enable stencil testing (`DB_DEPTH_CONTROL.STENCIL_ENABLE`).
    pub stencil_test_enable: bool,
    /// Front-facing stencil operations, masks, and ref.
    pub front: StencilFaceState,
    /// Back-facing stencil operations, masks, and ref.
    pub back: StencilFaceState,
    /// Optional polygon depth bias.
    pub depth_bias: Option<DepthBiasState>,
}

/// Color/alpha blend factor (`BlendOp` in `gfx12.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum BlendFactor {
    /// `0` (`BLEND_ZERO`).
    Zero = 0,
    /// `1` (`BLEND_ONE`).
    #[default]
    One = 1,
    /// Source color (`BLEND_SRC_COLOR`).
    SrcColor = 2,
    /// `1 - src.rgb` (`BLEND_ONE_MINUS_SRC_COLOR`).
    OneMinusSrcColor = 3,
    /// Source alpha (`BLEND_SRC_ALPHA`).
    SrcAlpha = 4,
    /// `1 - src.a` (`BLEND_ONE_MINUS_SRC_ALPHA`).
    OneMinusSrcAlpha = 5,
    /// Destination alpha (`BLEND_DST_ALPHA`).
    DstAlpha = 6,
    /// `1 - dst.a` (`BLEND_ONE_MINUS_DST_ALPHA`).
    OneMinusDstAlpha = 7,
    /// Destination color (`BLEND_DST_COLOR`).
    DstColor = 8,
    /// `1 - dst.rgb` (`BLEND_ONE_MINUS_DST_COLOR`).
    OneMinusDstColor = 9,
    /// `min(src.a, 1 - dst.a)` (`BLEND_SRC_ALPHA_SATURATE`).
    SrcAlphaSaturate = 10,
    /// Constant blend color (`BLEND_CONSTANT_COLOR`).
    ConstantColor = 11,
    /// `1 - constant.rgb` (`BLEND_ONE_MINUS_CONSTANT_COLOR`).
    OneMinusConstantColor = 12,
    /// Dual-source color 1 (`BLEND_SRC1_COLOR`).
    Src1Color = 13,
    /// `1 - src1.rgb` (`BLEND_INV_SRC1_COLOR`).
    OneMinusSrc1Color = 14,
    /// Dual-source alpha 1 (`BLEND_SRC1_ALPHA`).
    Src1Alpha = 15,
    /// `1 - src1.a` (`BLEND_INV_SRC1_ALPHA`).
    OneMinusSrc1Alpha = 16,
    /// Constant blend alpha (`BLEND_CONSTANT_ALPHA`).
    ConstantAlpha = 17,
    /// `1 - constant.a` (`BLEND_ONE_MINUS_CONSTANT_ALPHA`).
    OneMinusConstantAlpha = 18,
}

/// Blend combine function (`CombFunc` in `gfx12.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum BlendOp {
    /// `src + dst` (`COMB_DST_PLUS_SRC`).
    #[default]
    Add = 0,
    /// `src - dst` (`COMB_SRC_MINUS_DST`).
    Subtract = 1,
    /// `min(src, dst)` (`COMB_MIN_DST_SRC`).
    Min = 2,
    /// `max(src, dst)` (`COMB_MAX_DST_SRC`).
    Max = 3,
    /// `dst - src` (`COMB_DST_MINUS_SRC`).
    ReverseSubtract = 4,
}

/// Color framebuffer logical operation (`ROP3` in `CB_COLOR_CONTROL[23:16]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum LogicOp {
    /// `0` (`ROP3_CLEAR`).
    Clear = 0x00,
    /// `s & d` (`ROP3_AND`).
    And = 0x88,
    /// `s & ~d` (`ROP3_AND_REVERSE`).
    AndReverse = 0x44,
    /// `s` (`ROP3_COPY`).
    #[default]
    Copy = 0xcc,
    /// `~s & d` (`ROP3_AND_INVERTED`).
    AndInverted = 0x22,
    /// `d` (`ROP3_NO_OP`).
    NoOp = 0xaa,
    /// `s ^ d` (`ROP3_XOR`).
    Xor = 0x66,
    /// `s | d` (`ROP3_OR`).
    Or = 0xee,
    /// `~(s | d)` (`ROP3_NOR`).
    Nor = 0x11,
    /// `~(s ^ d)` (`ROP3_EQUIVALENT`).
    Equivalent = 0x99,
    /// `~d` (`ROP3_INVERT`).
    Invert = 0x55,
    /// `s | ~d` (`ROP3_OR_REVERSE`).
    OrReverse = 0xdd,
    /// `~s` (`ROP3_COPY_INVERTED`).
    CopyInverted = 0x33,
    /// `~s | d` (`ROP3_OR_INVERTED`).
    OrInverted = 0xbb,
    /// `~(s & d)` (`ROP3_NAND`).
    Nand = 0x77,
    /// `~0` (`ROP3_SET`).
    Set = 0xff,
}

impl LogicOp {
    /// Return the 8-bit GFX12 `CB_COLOR_CONTROL.ROP3` encoding.
    pub const fn rop3(self) -> u32 {
        self as u32
    }

    /// Convert a Vulkan `VkLogicOp` raw value (`0..=15`) to [`LogicOp`].
    pub const fn from_vk(vk: u32) -> Option<Self> {
        match vk {
            0 => Some(Self::Clear),
            1 => Some(Self::And),
            2 => Some(Self::AndReverse),
            3 => Some(Self::Copy),
            4 => Some(Self::AndInverted),
            5 => Some(Self::NoOp),
            6 => Some(Self::Xor),
            7 => Some(Self::Or),
            8 => Some(Self::Nor),
            9 => Some(Self::Equivalent),
            10 => Some(Self::Invert),
            11 => Some(Self::OrReverse),
            12 => Some(Self::CopyInverted),
            13 => Some(Self::OrInverted),
            14 => Some(Self::Nand),
            15 => Some(Self::Set),
            _ => None,
        }
    }
}

/// Per-attachment blend and color write mask state (`CB_BLEND{0..3}_CONTROL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlendAttachmentState {
    /// Enable blending on this attachment.
    pub blend_enable: bool,
    /// Source RGB blend factor.
    pub src_color_blend_factor: BlendFactor,
    /// Destination RGB blend factor.
    pub dst_color_blend_factor: BlendFactor,
    /// RGB blend combine function.
    pub color_blend_op: BlendOp,
    /// Source alpha blend factor.
    pub src_alpha_blend_factor: BlendFactor,
    /// Destination alpha blend factor.
    pub dst_alpha_blend_factor: BlendFactor,
    /// Alpha blend combine function.
    pub alpha_blend_op: BlendOp,
    /// 4-bit RGBA color write mask (`bit0=R, bit1=G, bit2=B, bit3=A`).
    pub color_write_mask: u8,
}

impl Default for BlendAttachmentState {
    fn default() -> Self {
        Self {
            blend_enable: false,
            src_color_blend_factor: BlendFactor::One,
            dst_color_blend_factor: BlendFactor::Zero,
            color_blend_op: BlendOp::Add,
            src_alpha_blend_factor: BlendFactor::One,
            dst_alpha_blend_factor: BlendFactor::Zero,
            alpha_blend_op: BlendOp::Add,
            color_write_mask: 0xf,
        }
    }
}

/// Triangle face culling mode (`PA_SU_SC_MODE_CNTL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CullMode {
    /// Do not cull any faces.
    #[default]
    None,
    /// Cull front-facing triangles.
    Front,
    /// Cull back-facing triangles.
    Back,
    /// Cull all triangles.
    FrontAndBack,
}

/// Winding order defining front-facing triangles (`PA_SU_SC_MODE_CNTL.FACE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum FrontFace {
    /// Counter-clockwise vertices are front-facing (`0`).
    #[default]
    CounterClockwise = 0,
    /// Clockwise vertices are front-facing (`1`).
    Clockwise = 1,
}

/// Polygon rasterization mode (`PA_SU_SC_MODE_CNTL.POLYMODE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum PolygonMode {
    /// Draw points (`X_DRAW_POINTS`).
    Point = 0,
    /// Draw lines / wireframe (`X_DRAW_LINES`).
    Line = 1,
    /// Draw filled triangles (`X_DRAW_TRIANGLES`).
    #[default]
    Fill = 2,
}

/// Rasterizer fixed-function state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RasterizerState {
    /// Face culling mode.
    pub cull_mode: CullMode,
    /// Front-face winding order.
    pub front_face: FrontFace,
    /// Polygon fill/line/point mode.
    pub polygon_mode: PolygonMode,
    /// Clamp depth instead of clipping against `[minDepth, maxDepth]`.
    pub depth_clamp_enable: bool,
    /// Optional explicit depth-clip enable override (`VK_EXT_depth_clip_enable`).
    pub depth_clip_enable: Option<bool>,
    /// True when `VK_EXT_depth_clip_control` sets `negativeOneToOne = VK_TRUE`.
    pub negative_one_to_one: bool,
    /// Discard all primitives prior to rasterization.
    pub rasterizer_discard_enable: bool,
    /// True to use last vertex of primitive as provoking vertex (`FLAT_SHADE`).
    pub provoking_vertex_last: bool,
    /// Line rasterization mode (`0=Default, 1=Rectangular, 2=Bresenham`, `VK_{KHR,EXT}_line_rasterization`).
    pub line_rasterization_mode: u8,
    /// When true alongside `depth_clamp_enable`, clamp viewport depth to `[0.0, 1.0]` (`VK_EXT_depth_clamp_zero_one`).
    pub depth_clamp_zero_one: bool,
}

/// Input-assembly primitive topology (`VGT_PRIMITIVE_TYPE.PRIM_TYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum PrimitiveTopology {
    /// Point list (`DI_PT_POINTLIST`).
    PointList = 1,
    /// Line list (`DI_PT_LINELIST`).
    LineList = 2,
    /// Line strip (`DI_PT_LINESTRIP`).
    LineStrip = 3,
    /// Triangle list (`DI_PT_TRILIST`).
    #[default]
    TriangleList = 4,
    /// Triangle fan (`DI_PT_TRIFAN`).
    TriangleFan = 5,
    /// Triangle strip (`DI_PT_TRISTRIP`).
    TriangleStrip = 6,
}

/// Fragment-shader varying interpolation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VaryingInterp {
    /// Perspective-correct smooth interpolation (`FLAT_SHADE = 0`).
    #[default]
    Smooth,
    /// Flat (non-interpolated, provoking vertex) (`FLAT_SHADE = 1`).
    Flat,
    /// Screen-space linear (`noperspective`, `FLAT_SHADE = 0`, reads `LINEAR_CENTER`).
    NoPerspective,
}

/// Description of one fragment-shader varying slot (`SPI_PS_INPUT_CNTL_i`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VaryingDesc {
    /// Attribute-ring parameter index written by the vertex shader (`0..16`).
    pub vs_param_index: u8,
    /// Interpolation mode.
    pub interp: VaryingInterp,
}

/// Complete graphics pipeline state emitted by [`RenderPassBuilder::set_pipeline`].
#[derive(Debug, Clone, PartialEq)]
pub struct GraphicsPipelineState {
    /// 256-byte aligned NGG vertex program GPU VA.
    pub vs_va: u64,
    /// 256-byte aligned pixel program GPU VA.
    pub ps_va: u64,
    /// Wave32 VGPR count used by VS (`1..=256`).
    pub vs_vgprs: u32,
    /// Wave32 VGPR count used by PS (`1..=256`).
    pub ps_vgprs: u32,
    /// LDS bytes required by VS (`<= 65536`).
    pub vs_lds_bytes: u32,
    /// LDS bytes required by PS (`<= 65536`).
    pub ps_lds_bytes: u32,
    /// True if VS spills to scratch.
    pub vs_scratch: bool,
    /// True if PS spills to scratch.
    pub ps_scratch: bool,
    /// Graphics scratch ring configuration when either VS or PS uses scratch memory.
    pub scratch: Option<crate::Scratch>,
    /// VS user SGPRs (`SPI_SHADER_USER_DATA_GS_0..15`, max 16 dwords).
    pub vs_user_sgprs: Vec<u32>,
    /// PS user SGPRs (`SPI_SHADER_USER_DATA_PS_0..15`, max 16 dwords).
    pub ps_user_sgprs: Vec<u32>,
    /// Number of vec4 parameters exported by VS to the attribute ring (`0..=16`).
    pub vs_export_count: u8,
    /// Varying slot mappings for PS (`SPI_PS_INPUT_CNTL_0..15`, max 16; when
    /// `ps_primitive_id` is set, slot `varyings.len()` carries `PRIM_ATTR`,
    /// within the 32 hardware `SPI_PS_INPUT_CNTL_0..31` registers).
    pub varyings: Vec<VaryingDesc>,
    /// `SPI_PS_INPUT_ENA` / `SPI_PS_INPUT_ADDR` bitmask (`PERSP_CENTER` `1<<1` is
    /// ensured automatically if 0, since GFX12 PS hardware requires at least one).
    pub ps_input_ena: u32,
    /// True if PS exports depth (`gl_FragDepth` -> `SPI_SHADER_Z_FORMAT` / `Z_EXPORT_ENABLE`).
    pub ps_writes_depth: bool,
    /// True if PS exports sample coverage mask (`gl_SampleMask` -> MRTZ channel 2 / `MASK_EXPORT_ENABLE`).
    pub ps_writes_sample_mask: bool,
    /// True if PS declares `OpExecutionMode EarlyFragmentTests` (`DB_SHADER_CONTROL.DEPTH_BEFORE_SHADER`).
    pub ps_early_fragment_tests: bool,
    /// True if PS writes memory (storage buffers or images, atomics): its
    /// depth test runs late unless `ps_early_fragment_tests`.
    pub ps_writes_memory: bool,
    /// True if PS uses `discard` / `OpKill` / `OpDemoteToHelperInvocation`.
    pub ps_uses_kill: bool,
    /// True if PS reads `BuiltIn::PrimitiveId` via GFX12 per-primitive attribute export
    /// (`GS_VGPR_COMP_CNT=1`, `PRIM_EXPORT_COUNT=1`, `NUM_PRIM_INTERP=1`,
    /// and `SPI_PS_INPUT_CNTL_{varyings.len()}` with `FLAT_SHADE | PRIM_ATTR`).
    pub ps_primitive_id: bool,
    /// Optional VS user-SGPR offset (`0..=14`) of `[base_vertex, base_instance]`
    /// for automatic update on [`RenderPassBuilder::draw`].
    pub vs_base_vertex_sgpr_offset: Option<u8>,
    /// Optional VS user-SGPR offset (`0..=15`) of `gl_DrawID`.
    ///
    /// Coordinates with `Abi::draw_index_sgpr()` (`base_vertex_sgpr + 2`) so
    /// direct draws write `0` and `DRAW_INDIRECT_MULTI` writes `[BaseVertex, BaseInstance, DrawIndex]`.
    pub vs_draw_index_sgpr_offset: Option<u8>,
    /// Optional VS user-SGPR offset (`0..=15`) of `gl_ViewIndex` (`BuiltIn::ViewIndex`).
    pub vs_view_index_sgpr_offset: Option<u8>,
    /// Optional PS user-SGPR offset (`0..=15`) of `gl_ViewIndex` (`BuiltIn::ViewIndex`).
    pub ps_view_index_sgpr_offset: Option<u8>,
    /// Input primitive topology.
    pub topology: PrimitiveTopology,
    /// Enable primitive restart index (`0xFFFF` for u16 / `0xFFFF_FFFF` for u32, or custom).
    pub primitive_restart_enable: bool,
    /// Primitive restart sentinel index value.
    pub primitive_restart_index: u32,
    /// Rasterizer state.
    pub rasterizer: RasterizerState,
    /// Depth/stencil state.
    pub depth_stencil: DepthStencilState,
    /// Per-attachment blend state (`0..=4`; missing entries default to opaque RGBA write).
    pub blend_attachments: Vec<BlendAttachmentState>,
    /// Enable color framebuffer logical operation (`CB_COLOR_CONTROL.ROP3`).
    ///
    /// When `true`, per-attachment blending in `CB_BLEND{0..3}_CONTROL` is forced
    /// off (`0`) so blending does not override `ROP3`.
    pub logic_op_enable: bool,
    /// Logical operation applied when `logic_op_enable` is `true` (default: [`LogicOp::Copy`]).
    pub logic_op: LogicOp,
    /// Constant blend color `[R, G, B, A]`.
    pub blend_constants: [f32; 4],
    /// MSAA sample count (`1` or `4`, must match the active render pass).
    pub sample_count: u8,
    /// Bitmask of color attachments (`0..num_color_attachments`) whose fragment
    /// shader writes packed 2×f16 exports (`SPI_SHADER_FP16_ABGR = 4`) with
    /// matching `SX_PS_DOWNCONVERT` / `SX_BLEND_OPT_EPSILON`.
    pub ps_fp16_export_mask: u8,
    /// Per-attachment fragment shader exported component count (`0` = inherit
    /// format default; `1..=4` overrides `SPI_SHADER_32_R`/`GR` to
    /// `SPI_SHADER_32_ABGR` when the PS exports more components than the format).
    pub ps_col_export_comps: [u8; MAX_COLOR_ATTACHMENTS],
    /// Pixel shader executes in Wave32 (`true`, default) or Wave64 (`false`, requires `S_WQM_B64`).
    pub ps_wave32: bool,
    /// Enable verified GFX12 scheduler/prefetch tuning (`FWD_PROGRESS` on PS/GS, `WGP_MODE` on
    /// LDS-free GS, and `INST_PREF_SIZE = 16` on PS).
    pub ps_sched_tune: bool,
}

/// Alias matching [`GraphicsPipelineState`].
pub type GraphicsState = GraphicsPipelineState;

impl Default for GraphicsPipelineState {
    fn default() -> Self {
        Self {
            vs_va: 0,
            ps_va: 0,
            vs_vgprs: 8,
            ps_vgprs: 8,
            vs_lds_bytes: 0,
            ps_lds_bytes: 0,
            vs_scratch: false,
            ps_scratch: false,
            scratch: None,
            vs_user_sgprs: Vec::new(),
            ps_user_sgprs: Vec::new(),
            vs_export_count: 0,
            varyings: Vec::new(),
            ps_input_ena: 1 << 1, // PERSP_CENTER
            ps_writes_depth: false,
            ps_writes_memory: false,
            ps_writes_sample_mask: false,
            ps_early_fragment_tests: false,
            ps_uses_kill: false,
            ps_primitive_id: false,
            vs_base_vertex_sgpr_offset: None,
            vs_draw_index_sgpr_offset: None,
            vs_view_index_sgpr_offset: None,
            ps_view_index_sgpr_offset: None,
            topology: PrimitiveTopology::TriangleList,
            primitive_restart_enable: false,
            primitive_restart_index: u32::MAX,
            rasterizer: RasterizerState::default(),
            depth_stencil: DepthStencilState::default(),
            blend_attachments: Vec::new(),
            logic_op_enable: false,
            logic_op: LogicOp::Copy,
            blend_constants: [0.0; 4],
            sample_count: 1,
            ps_fp16_export_mask: 0,
            ps_col_export_comps: [0; MAX_COLOR_ATTACHMENTS],
            ps_wave32: true,
            ps_sched_tune: false,
        }
    }
}

/// Vulkan-style viewport rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Left X in pixels.
    pub x: f32,
    /// Top Y in pixels.
    pub y: f32,
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
    /// Minimum depth (`0.0..=1.0`).
    pub min_depth: f32,
    /// Maximum depth (`0.0..=1.0`).
    pub max_depth: f32,
}

impl Viewport {
    /// Full `[0..width, 0..height]` viewport with depth `[0.0, 1.0]`.
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }
    }
}

/// Scissor rectangle in integer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scissor {
    /// Left X.
    pub x: u32,
    /// Top Y.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Scissor {
    /// Full `[0..width, 0..height]` scissor.
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

/// Dynamic pipeline state updates emitted via [`RenderPassBuilder::set_dynamic_state`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DynamicState {
    /// Optional viewport update.
    pub viewport: Option<Viewport>,
    /// Optional scissor update.
    pub scissor: Option<Scissor>,
    /// Optional constant blend color update (`CB_BLEND_{RED,GREEN,BLUE,ALPHA}`).
    pub blend_constants: Option<[f32; 4]>,
    /// Optional depth bias update (`PA_SU_POLY_OFFSET_*`).
    pub depth_bias: Option<DepthBiasState>,
    /// Optional `(front, back)` stencil reference update (`DB_STENCIL_REF`).
    pub stencil_reference: Option<(u8, u8)>,
    /// Optional `(front, back)` stencil compare mask update (`DB_STENCIL_READ_MASK`).
    pub stencil_compare_mask: Option<(u8, u8)>,
    /// Optional `(front, back)` stencil write mask update (`DB_STENCIL_WRITE_MASK`).
    pub stencil_write_mask: Option<(u8, u8)>,
    /// Optional `(min, max)` depth bounds update (`DB_DEPTH_BOUNDS_{MIN,MAX}`).
    pub depth_bounds: Option<(f32, f32)>,
}

/// Index buffer element type (`VGT_INDEX_TYPE_MODE` in `gfx12.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum IndexType {
    /// 16-bit unsigned integer indices (`VGT_INDEX_16`).
    U16 = 0,
    /// 32-bit unsigned integer indices (`VGT_INDEX_32`).
    U32 = 1,
    /// 8-bit unsigned integer indices (`VGT_INDEX_8`).
    U8 = 2,
}

/// Composable GFX12 graphics render-pass command-stream builder.
pub struct RenderPassBuilder {
    g: Graphics,
    in_render_pass: bool,
    pass_ended: bool,
    pass_extent: (u32, u32),
    pass_sample_count: u8,
    num_color_attachments: usize,
    color_formats: Vec<ColorFormat>,
    depth_format: Option<DepthStencilFormat>,
    has_pipeline: bool,
    db_written_since_flush: bool,
    vs_base_vertex_sgpr_offset: Option<u8>,
    vs_draw_index_sgpr_offset: Option<u8>,
    vs_view_index_sgpr_offset: Option<u8>,
    ps_view_index_sgpr_offset: Option<u8>,
    active_occlusion_queries: u32,
    deferred_flush_pending: bool,
    deferred_db_flush: bool,
    rast_tune: bool,
    binning_enabled: bool,
    bin_size_extend: Option<(u8, u8)>,
    binner_states: Option<(u8, u8)>,
    binner_cntl_2: Option<u32>,
    fpovs_per_batch: u8,
    ps_shader_control: Option<u32>,
    early_z_force: bool,
    depth_render_override: Option<u32>,
    preamble_emitted: bool,
    draw_state_dedup: bool,
    multi_draw_indirect: bool,
    last_index_type: Option<IndexType>,
    last_instance_count: Option<u32>,
    last_first_vertex: Option<u32>,
    last_first_instance: Option<u32>,
    last_draw_id: Option<u32>,
    last_stencil_enable: bool,
    last_viewport: Option<Viewport>,
    last_negative_one_to_one: bool,
    last_z_clamp_viewport: bool,
    last_depth_clamp_zero_one: bool,
    gfx10: bool,
    /// GFX10.3 primitive batch binning (`set_gfx10_binning`).
    gfx10_binning: bool,
    /// GFX10.3 `DB_RENDER_OVERRIDE` and late Z for every draw
    /// (`set_gfx10_db_tests`).
    gfx10_db_render_override: u32,
    gfx10_late_z: bool,
    /// GFX10.3 geometry-engine diagnostics (`set_gfx10_ge_tests`).
    gfx10_break_wave_at_eoi: bool,
    gfx10_reuse_off: bool,
    gfx10_vs_w32_en: bool,
    /// GFX10.3 packs each face's reference, compare mask and write mask
    /// in one register (`DB_STENCILREFMASK`, `_BF`): the last values, so a
    /// dynamic update of one field rewrites the others unchanged.
    gfx10_stencil: [[u8; 3]; 2],
    /// GFX10.3: a depth-only draw whose pixel shader discards gets export
    /// memory ([`Self::set_gfx10_kill_export`]).
    gfx10_kill_export: bool,
    /// The next render pass's depth HTILE (gfx1036; [`Self::set_depth_htile`]).
    next_depth_htile: Option<DepthHtile>,
    /// The bound depth target has HTILE: its metadata is flushed with it.
    depth_htile_bound: bool,
}

/// A depth target's HTILE for the next GFX10.3 render pass
/// (`descriptors::gfx10_htile_bytes` bytes at `va`, TC-compatible).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthHtile {
    /// HTILE base, [`crate::descriptors::GFX10_HTILE_ALIGN`] aligned.
    pub va: u64,
    /// The value cleared tiles hold: the image's last HTILE fast clear (0.0
    /// or 1.0), into `DB_DEPTH_CLEAR`.
    pub clear_depth: f32,
    /// A decompress pass (`DB_RENDER_CONTROL.DEPTH_COMPRESS_DISABLE`): a
    /// draw over the whole target with the depth test off leaves its
    /// texels plain for readers that don't know HTILE.
    pub decompress: bool,
}

impl Default for RenderPassBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderPassBuilder {
    /// Create a fresh GFX12 render-pass command builder.
    pub fn new() -> Self {
        Self {
            g: Graphics(Blob::default()),
            in_render_pass: false,
            pass_ended: false,
            pass_extent: (0, 0),
            pass_sample_count: 1,
            num_color_attachments: 0,
            color_formats: Vec::new(),
            depth_format: None,
            has_pipeline: false,
            db_written_since_flush: false,
            vs_base_vertex_sgpr_offset: None,
            vs_draw_index_sgpr_offset: None,
            vs_view_index_sgpr_offset: None,
            ps_view_index_sgpr_offset: None,
            active_occlusion_queries: 0,
            deferred_flush_pending: false,
            deferred_db_flush: false,
            rast_tune: false,
            binning_enabled: true,
            bin_size_extend: None,
            binner_states: None,
            binner_cntl_2: None,
            fpovs_per_batch: 63,
            ps_shader_control: None,
            early_z_force: false,
            depth_render_override: None,
            preamble_emitted: false,
            draw_state_dedup: false,
            multi_draw_indirect: false,
            last_index_type: None,
            last_instance_count: None,
            last_first_vertex: None,
            last_first_instance: None,
            last_draw_id: None,
            last_stencil_enable: false,
            last_viewport: None,
            last_negative_one_to_one: false,
            last_z_clamp_viewport: true,
            last_depth_clamp_zero_one: false,
            gfx10: false,
            gfx10_binning: false,
            gfx10_db_render_override: 0,
            gfx10_late_z: false,
            gfx10_break_wave_at_eoi: false,
            gfx10_reuse_off: true,
            gfx10_vs_w32_en: false,
            gfx10_stencil: [[0; 3]; 2],
            gfx10_kill_export: true,
            next_depth_htile: None,
            depth_htile_bound: false,
        }
    }

    /// Enable or disable per-pass PM4 draw-state deduplication (`VGT_INDEX_TYPE`,
    /// `NUM_INSTANCES`, and unchanged `first_instance`/`draw_id` user SGPRs).
    pub fn set_draw_state_dedup(&mut self, enabled: bool) -> &mut Self {
        self.draw_state_dedup = enabled;
        self
    }

    /// Enable or disable hardware single-packet multi-draw indirect
    /// (`DRAW_INDIRECT_MULTI` / `DRAW_INDEX_INDIRECT_MULTI` with `COUNT_INDIRECT_ENABLE = 0`)
    /// when `draw_count > 1`.
    pub fn set_multi_draw_indirect(&mut self, enabled: bool) -> &mut Self {
        self.multi_draw_indirect = enabled;
        self
    }

    fn reset_draw_state_cache(&mut self) {
        self.last_index_type = None;
        self.last_instance_count = None;
        self.last_first_vertex = None;
        self.last_first_instance = None;
        self.last_draw_id = None;
        self.last_stencil_enable = false;
    }

    /// Enable GFX12 rasterizer/DB tuning (`PA_SC_MODE_CNTL_1` walk-fence / SE prim-discard
    /// and clean depthless `DB_Z_INFO` / `DB_RENDER_OVERRIDE`).
    pub fn set_rast_tune(&mut self, enabled: bool) -> &mut Self {
        self.rast_tune = enabled;
        self
    }

    /// Enable or disable primitive batch binning (`PA_SC_BINNER_CNTL_0.BINNING_MODE`).
    pub fn set_binning_enabled(&mut self, enabled: bool) -> &mut Self {
        self.binning_enabled = enabled;
        self
    }

    /// Override `PA_SC_BINNER_CNTL_0.BIN_SIZE_X_EXTEND` / `BIN_SIZE_Y_EXTEND` (2-bit shifts above 32 px).
    pub fn set_bin_size_extend(&mut self, x_ext: u8, y_ext: u8) -> &mut Self {
        self.bin_size_extend = Some((x_ext & 3, y_ext & 3));
        self
    }

    /// Override `PA_SC_BINNER_CNTL_0.CONTEXT_STATES_PER_BIN` (bits `12:10`) and
    /// `PERSISTENT_STATES_PER_BIN` (bits `17:13`).
    pub fn set_binner_states(&mut self, ctx_states: u8, persistent_states: u8) -> &mut Self {
        self.binner_states = Some((ctx_states & 7, persistent_states & 31));
        self
    }

    /// Override `PA_SC_BINNER_CNTL_2` emitted in `begin_render_pass`.
    pub fn set_binner_cntl_2(&mut self, value: u32) -> &mut Self {
        self.binner_cntl_2 = Some(value);
        self
    }

    /// Override `PA_SC_BINNER_CNTL_0.FPOVS_PER_BATCH` (bits `24:19`, clamped to `0..=63`).
    pub fn set_fpovs_per_batch(&mut self, count: u8) -> &mut Self {
        self.fpovs_per_batch = count.min(63);
        self
    }

    /// Override `PA_SC_SHADER_CONTROL` emitted in `begin_render_pass`.
    pub fn set_ps_shader_control(&mut self, value: u32) -> &mut Self {
        self.ps_shader_control = Some(value);
        self
    }

    /// Force `DB_SHADER_CONTROL.DEPTH_BEFORE_SHADER` (early-Z) on pure pipelines
    /// that do not write depth/sample-mask or use discard/kill.
    pub fn set_early_z_force(&mut self, enabled: bool) -> &mut Self {
        self.early_z_force = enabled;
        self
    }

    /// Override `DB_RENDER_OVERRIDE` when a depth/stencil attachment is bound.
    pub fn set_depth_render_override(&mut self, value: u32) -> &mut Self {
        self.depth_render_override = Some(value);
        self
    }

    /// Emit GFX12 context preamble and NGG ring base registers before `begin_render_pass`
    /// (e.g. before a leading `write_timestamp` so one-time preamble writes are not billed to
    /// the pass GPU interval).
    pub fn emit_preamble_and_rings(&mut self, rings_va: u64) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("emit_preamble_and_rings called after pass began");
        }
        if !valid_va(rings_va, RING_ALIGN, RING_BYTES) {
            return Err("invalid NGG ring GPU address or range");
        }
        if self.gfx10 {
            self.gfx10_preamble();
        } else if !self.preamble_emitted {
            self.g.preamble();
            self.g.rings(rings_va);
            self.preamble_emitted = true;
        }
        Ok(self)
    }

    /// Append PM4 compute-queue packets (`Blob::compute()`) to the GFX IB before
    /// `begin_render_pass` so compute-to-graphics chains execute in one submission.
    pub fn append_compute_blob(&mut self, comp_dw: &[u32]) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("append_compute_blob called after render pass began");
        }
        self.g.0.dw.extend_from_slice(comp_dw);
        Ok(self)
    }

    /// Synchronize prior inline compute packets with subsequent graphics work inside
    /// the same GFX IB (`CS_PARTIAL_FLUSH` if needed + scoped per-WGP `ACQUIRE_MEM`
    /// `acquire_l1` if needed).
    pub fn compute_to_gfx_barrier(
        &mut self,
        need_cs_flush: bool,
        need_l1_acquire: bool,
    ) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("compute_to_gfx_barrier called after render pass began");
        }
        if need_cs_flush {
            self.g.0.cs_partial_flush();
        }
        if need_l1_acquire {
            self.g.0.acquire_l1();
        }
        Ok(self)
    }

    /// Synchronize prior inline compute packets with subsequent draws inside an
    /// active render pass (e.g. deferred until after an independent fullscreen fast clear).
    pub fn compute_to_gfx_barrier_in_pass(
        &mut self,
        need_cs_flush: bool,
        need_l1_acquire: bool,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || self.pass_ended {
            return Err("compute_to_gfx_barrier_in_pass requires an active render pass");
        }
        if need_cs_flush {
            self.g.0.cs_partial_flush();
        }
        if need_l1_acquire {
            self.g.0.acquire_l1();
        }
        Ok(self)
    }

    /// Begin a render pass: emit GFX12 preamble, NGG rings, color targets (`CB_COLOR0..3`),
    /// and depth/stencil targets (`DB_*`).
    pub fn begin_render_pass(&mut self, desc: &RenderPassDesc) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("render pass already active or finished");
        }
        if !(1..=MAX_EXTENT).contains(&desc.width) || !(1..=MAX_EXTENT).contains(&desc.height) {
            return Err("render pass extent must be within 1..=4096");
        }
        if desc.color_attachments.len() > MAX_COLOR_ATTACHMENTS {
            return Err("at most 4 color attachments supported");
        }
        if desc.sample_count != 1 && desc.sample_count != 4 {
            return Err("unsupported render pass sample_count (expected 1 or 4)");
        }
        if !valid_va(desc.rings_va, RING_ALIGN, RING_BYTES) {
            return Err("invalid NGG ring GPU address or range");
        }
        for att in &desc.color_attachments {
            if att.format == ColorFormat::Unused {
                continue;
            }
            if !(1..=MAX_EXTENT).contains(&att.width) || !(1..=MAX_EXTENT).contains(&att.height) {
                return Err("color attachment extent must be within 1..=4096");
            }
            if att.sample_count != 1 && att.sample_count != 4 {
                return Err("unsupported color attachment sample_count (expected 1 or 4)");
            }
            if att.sample_count != desc.sample_count {
                return Err("color attachment sample_count does not match render pass sample_count");
            }
            if att.sample_count == 4 {
                if att.pitch_bytes != 0 {
                    return Err("4x MSAA color attachment requires SW_64KB_2D tiling (pitch_bytes == 0)");
                }
                let total_bytes = att
                    .format
                    .sw_64kb_2d_msaa_bytes(att.width, att.height, 4)
                    .ok_or("4x MSAA color attachment SW_64KB_2D size overflow")?;
                if !valid_va(att.va, DB_ALIGN_BYTES, total_bytes) {
                    return Err("invalid 4x MSAA color attachment GPU address or range");
                }
            } else if att.tiled_64kb {
                if att.pitch_bytes != 0 {
                    return Err("1x tiled color attachment requires SW_64KB_2D tiling (pitch_bytes == 0)");
                }
                let total_bytes = att
                    .format
                    .sw_64kb_2d_msaa_bytes(att.width, att.height, 1)
                    .ok_or("1x color attachment SW_64KB_2D size overflow")?;
                if !valid_va(att.va, DB_ALIGN_BYTES, total_bytes) {
                    return Err("invalid 1x SW_64KB_2D color attachment GPU address or range");
                }
            } else {
                if att.dcc {
                    return Err("GFX12 DCC requires SW_MODE_64KB_2D tiled color attachment");
                }
                let bpp = att.format.bytes_per_pixel();
                let min_pitch = att
                    .width
                    .checked_mul(bpp)
                    .ok_or("color attachment row byte size overflow")?;
                let pitch_bytes = if att.pitch_bytes == 0 {
                    att.format
                        .checked_aligned_pitch_bytes(att.width)
                        .ok_or("color attachment aligned pitch overflow")?
                } else {
                    if att.pitch_bytes < min_pitch
                        || att.pitch_bytes % (TARGET_ALIGN_BYTES as u32) != 0
                    {
                        return Err("color attachment pitch must be >= width * bpp and 256B-aligned");
                    }
                    att.pitch_bytes
                };
                let pitch_pixels = pitch_bytes / bpp;
                if pitch_pixels == 0 || pitch_pixels > 16384 {
                    return Err("color attachment pitch_pixels must be within 1..=16384");
                }
                let total_bytes = u64::from(pitch_bytes) * u64::from(att.height);
                if !valid_va(att.va, TARGET_ALIGN_BYTES, total_bytes) {
                    return Err("invalid color attachment GPU address or range");
                }
            }
        }
        if let Some(ds) = &desc.depth_stencil {
            if !(1..=MAX_EXTENT).contains(&ds.width) || !(1..=MAX_EXTENT).contains(&ds.height) {
                return Err("depth/stencil attachment extent must be within 1..=4096");
            }
            if ds.sample_count != 1 && ds.sample_count != 4 {
                return Err("unsupported depth/stencil attachment sample_count (expected 1 or 4)");
            }
            if ds.sample_count != desc.sample_count {
                return Err("depth/stencil attachment sample_count does not match render pass sample_count");
            }
            let z_bytes = ds
                .format
                .sw_64kb_2d_msaa_z_bytes(ds.width, ds.height, ds.sample_count)
                .ok_or("depth attachment SW_64KB_2D size overflow")?;
            if !valid_va(ds.z_read_va, DB_ALIGN_BYTES, z_bytes)
                || !valid_va(ds.z_write_va, DB_ALIGN_BYTES, z_bytes)
            {
                return Err("invalid depth attachment GPU address or range");
            }
            let s_bytes =
                DepthStencilFormat::sw_64kb_2d_msaa_stencil_bytes(ds.width, ds.height, ds.sample_count)
                    .ok_or("stencil attachment SW_64KB_2D size overflow")?;
            if ds.format.has_stencil()
                && (ds.stencil_read_va.is_none() || ds.stencil_write_va.is_none())
            {
                return Err("stencil-bearing depth format requires explicit stencil_read_va and stencil_write_va");
            }
            if let Some(sr) = ds.stencil_read_va {
                if !valid_va(sr, DB_ALIGN_BYTES, s_bytes) {
                    return Err("invalid stencil read GPU address or range");
                }
            }
            if let Some(sw) = ds.stencil_write_va {
                if !valid_va(sw, DB_ALIGN_BYTES, s_bytes) {
                    return Err("invalid stencil write GPU address or range");
                }
            }
        }

        if self.gfx10 {
            return self.gfx10_begin(desc);
        }
        if !self.preamble_emitted {
            self.g.preamble();
            self.g.rings(desc.rings_va);
            self.preamble_emitted = true;
        }
        self.depth_format = desc.depth_stencil.map(|d| d.format);
        self.last_negative_one_to_one = false;
        self.last_z_clamp_viewport = true;
        self.last_depth_clamp_zero_one = false;
        self.emit_color_targets(&desc.color_attachments)?;
        self.emit_depth_target(desc.depth_stencil.as_ref(), desc.sample_count);
        self.emit_viewport_scissor_raw(
            Viewport::full(desc.width, desc.height),
            Scissor::full(desc.width, desc.height),
        );
        self.g.reg(PA_SC_CLIPRECT_RULE, 0xffff);
        self.emit_msaa_state(desc.sample_count);
        let sc_mode_cntl_1 = if self.rast_tune {
            (1 << 2)   // WALK_ALIGN8_PRIM_FITS_ST
                | (1 << 3)  // WALK_FENCE_ENABLE
                | (2 << 4)  // WALK_FENCE_SIZE
                | (1 << 7)  // SUPERTILE_WALK_ORDER_ENABLE
                | (1 << 8)  // TILE_WALK_ORDER_ENABLE
                | (1 << 17) // MULTI_SHADER_ENGINE_PRIM_DISCARD_ENABLE
                | (1 << 25) // FORCE_EOV_CNTDWN_ENABLE
                | (1 << 26) // FORCE_EOV_REZ_ENABLE
        } else {
            0
        };
        self.g.reg(PA_SC_MODE_CNTL_1, sc_mode_cntl_1);
        self.g.reg(PA_SC_LINE_CNTL, 0);
        self.g.reg(PA_SU_LINE_CNTL, 8);
        let binning_mode = if self.binning_enabled { 0u32 } else { 3u32 };
        let (bx, by) = self.bin_size_extend.unwrap_or((3, 3));
        let (ctx_states, pers_states) = self.binner_states.unwrap_or((0, 0));
        self.g.reg(
            PA_SC_BINNER_CNTL_0,
            // BINNING_MODE: 0 = BINNING_ALLOWED, 3 = DISABLE_BINNING_USE_LEGACY_SC.
            binning_mode
                | (u32::from(bx) << 4)
                | (u32::from(by) << 7)
                | (u32::from(ctx_states) << 10)
                | (u32::from(pers_states) << 13)
                | (1 << 18)
                | (u32::from(self.fpovs_per_batch) << 19)
                | (1 << 27)
                | (1 << 28),
        );
        if let Some(cntl2) = self.binner_cntl_2 {
            self.g.reg(PA_SC_BINNER_CNTL_2, cntl2);
        }
        if let Some(ctrl) = self.ps_shader_control {
            self.g.reg(PA_SC_SHADER_CONTROL, ctrl);
        }
        let any_active_color = desc.color_attachments.iter().any(|a| a.format != ColorFormat::Unused);
        self.g.reg(
            SX_PS_DOWNCONVERT,
            if any_active_color { 0 } else { 1 },
        );
        self.g.reg(SX_BLEND_OPT_EPSILON, 0);
        self.g.reg(SX_BLEND_OPT_CONTROL, 0);
        self.g.regs(SX_MRT0_BLEND_OPT, &[0; 8]);

        self.in_render_pass = true;
        self.pass_extent = (desc.width, desc.height);
        self.pass_sample_count = desc.sample_count;
        self.num_color_attachments = desc.color_attachments.len();
        self.color_formats = desc.color_attachments.iter().map(|a| a.format).collect();
        self.depth_format = desc.depth_stencil.map(|d| d.format);
        self.db_written_since_flush = false;
        self.deferred_db_flush = false;
        self.active_occlusion_queries = 0;
        self.reset_draw_state_cache();
        Ok(self)
    }

    fn emit_msaa_state(&mut self, sample_count: u8) {
        if sample_count == 4 {
            self.g.reg(PA_SC_AA_CONFIG, (2 << 0) | (2 << 20));
            self.g.regs(PA_SC_AA_MASK_X0Y0_X1Y0, &[u32::MAX; 2]);
            self.g
                .regs(PA_SC_CENTROID_PRIORITY_0, &[CENTROID_PRIORITY_4X; 2]);
            self.g
                .reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y0_0, SAMPLE_LOCS_4X_PACKED);
            self.g
                .reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y0_0, SAMPLE_LOCS_4X_PACKED);
            self.g
                .reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y1_0, SAMPLE_LOCS_4X_PACKED);
            self.g
                .reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y1_0, SAMPLE_LOCS_4X_PACKED);
            self.g.reg(PA_SC_SAMPLE_PROPERTIES, MAX_SAMPLE_DIST_4X);
            self.g
                .reg(PA_SC_MODE_CNTL_0, (1 << 0) | (1 << 1) | (1 << 5));
        } else {
            self.g.reg(PA_SC_AA_CONFIG, 0);
            self.g.regs(PA_SC_AA_MASK_X0Y0_X1Y0, &[u32::MAX; 2]);
            self.g.regs(PA_SC_CENTROID_PRIORITY_0, &[0; 2]);
            self.g.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y0_0, 0);
            self.g.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y0_0, 0);
            self.g.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y1_0, 0);
            self.g.reg(PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y1_0, 0);
            self.g.reg(PA_SC_SAMPLE_PROPERTIES, 0);
            self.g.reg(PA_SC_MODE_CNTL_0, (1 << 1) | (1 << 5));
        }
    }

    fn emit_color_targets(&mut self, atts: &[ColorAttachment]) -> Result<(), &'static str> {
        const CB_BASE_REGS: [(u32, u32, u32, u32, u32, u32, u32, u32, u32); 4] = [
            (
                CB_COLOR0_BASE,
                CB_COLOR0_VIEW,
                CB_COLOR0_VIEW2,
                CB_COLOR0_ATTRIB,
                CB_COLOR0_FDCC_CONTROL,
                CB_COLOR0_ATTRIB2,
                CB_COLOR0_ATTRIB3,
                CB_COLOR0_BASE_EXT,
                CB_COLOR0_INFO,
            ),
            (
                CB_COLOR1_BASE,
                CB_COLOR1_VIEW,
                CB_COLOR1_VIEW2,
                CB_COLOR1_ATTRIB,
                CB_COLOR1_FDCC_CONTROL,
                CB_COLOR1_ATTRIB2,
                CB_COLOR1_ATTRIB3,
                CB_COLOR1_BASE_EXT,
                CB_COLOR1_INFO,
            ),
            (
                CB_COLOR2_BASE,
                CB_COLOR2_VIEW,
                CB_COLOR2_VIEW2,
                CB_COLOR2_ATTRIB,
                CB_COLOR2_FDCC_CONTROL,
                CB_COLOR2_ATTRIB2,
                CB_COLOR2_ATTRIB3,
                CB_COLOR2_BASE_EXT,
                CB_COLOR2_INFO,
            ),
            (
                CB_COLOR3_BASE,
                CB_COLOR3_VIEW,
                CB_COLOR3_VIEW2,
                CB_COLOR3_ATTRIB,
                CB_COLOR3_FDCC_CONTROL,
                CB_COLOR3_ATTRIB2,
                CB_COLOR3_ATTRIB3,
                CB_COLOR3_BASE_EXT,
                CB_COLOR3_INFO,
            ),
        ];

        let active_count = atts.iter().filter(|a| a.format != ColorFormat::Unused).count();
        if active_count == 0 {
            // Enable RB+ for depth-only / unused-color rendering (CB_DISABLE + dummy COLOR_32 FLOAT MRT0).
            self.g.reg(CB_COLOR0_INFO, 4 | (7 << 8));
            for i in 1..8 {
                self.g.reg(CB_COLOR0_INFO + 4 * (i as u32), 0);
            }
            self.g.reg(CB_TARGET_MASK, 0);
            self.g.reg(CB_SHADER_MASK, 0);
            self.g.reg(SPI_SHADER_COL_FORMAT, 1); // SPI_SHADER_32_R
            return Ok(());
        }

        for (i, att) in atts.iter().enumerate() {
            let (r_base, r_view, r_view2, r_attrib, r_fdcc, r_attrib2, r_attrib3, r_ext, r_info) =
                CB_BASE_REGS[i];
            if att.format == ColorFormat::Unused {
                self.g.reg(r_info, 0);
                continue;
            }
            if att.mip_level != 0 || att.mip_levels != 1 || att.layer != 0 || att.layers != 1 {
                return Err("GFX12 colour attachments are one mip of their own");
            }
            let (num_fragments, mip0_width, color_sw_mode) = if att.sample_count == 4 {
                (2u32, att.width - 1, DB_SW_MODE_64KB_2D)
            } else if att.tiled_64kb {
                (0u32, att.width - 1, DB_SW_MODE_64KB_2D)
            } else {
                if att.dcc {
                    return Err("GFX12 DCC requires SW_MODE_64KB_2D tiled color attachment");
                }
                let bpp = att.format.bytes_per_pixel();
                let pitch_bytes = if att.pitch_bytes == 0 {
                    att.format
                        .checked_aligned_pitch_bytes(att.width)
                        .ok_or("color attachment aligned pitch overflow")?
                } else {
                    att.pitch_bytes
                };
                let pitch_pixels = pitch_bytes / bpp;
                (0u32, pitch_pixels - 1, 0u32)
            };
            self.g.reg(r_base, (att.va >> 8) as u32);
            self.g.reg(r_view, 0);
            self.g.reg(r_view2, 0);
            self.g.reg(r_attrib, num_fragments);
            let fdcc_ctl = if att.dcc {
                let max_comp_frags = if att.sample_count >= 4 { 2u32 } else { 0u32 };
                (1u32 << 2) | (2u32 << 5) | (1u32 << 28) | (max_comp_frags << 29)
            } else {
                (1u32 << 2) | (1u32 << 28)
            };
            self.g.reg(r_fdcc, fdcc_ctl);
            self.g
                .reg(r_attrib2, (att.height - 1) | (mip0_width << 16));
            self.g
                .reg(r_attrib3, (color_sw_mode << 15) | (1 << 24));
            self.g.reg(r_ext, (att.va >> 40) as u32);
            self.g.reg(r_info, att.format.cb_color_info());
        }
        for i in atts.len()..8 {
            self.g.reg(CB_COLOR0_INFO + 4 * (i as u32), 0);
        }

        // Emit default masks & export format matching active attachments.
        let mut mask = 0u32;
        let mut spi_col_fmt = 0u32;

        for (i, att) in atts.iter().enumerate() {
            if att.format != ColorFormat::Unused {
                mask |= 0xf << (4 * i);
                spi_col_fmt |= att.format.spi_shader_col_format() << (4 * i);
            }
        }
        self.g.reg(CB_TARGET_MASK, mask);
        self.g.reg(CB_SHADER_MASK, mask);
        self.g.reg(SPI_SHADER_COL_FORMAT, spi_col_fmt);
        Ok(())
    }

    fn emit_depth_target(&mut self, ds: Option<&DepthStencilAttachment>, sample_count: u8) {
        let num_samples_log2 = if sample_count == 4 { 2u32 } else { 0u32 };
        let db_eqaa = if sample_count == 4 {
            (2 << 8) | (2 << 12) | (1 << 16) | (1 << 20)
        } else {
            (1 << 16) | (1 << 20)
        };
        match ds {
            None => {
                let (db_z_info, db_render_override) = if self.rast_tune {
                    let z_samples = if sample_count == 4 { 2 << 2 } else { 0 };
                    (z_samples, 0)
                } else {
                    (3 << 2, 1 << 12)
                };
                self.g.reg(DB_Z_INFO, db_z_info);
                self.g.reg(DB_STENCIL_INFO, 1 << 29);
                self.g.reg(PA_SC_HIZ_INFO, 0);
                self.g.reg(PA_SC_HIS_INFO, 0);
                self.g.reg(DB_RENDER_OVERRIDE2, 1 << 27);
                self.g.reg(DB_RENDER_OVERRIDE, db_render_override);
                self.g.reg(DB_DEPTH_CONTROL, 0);
                self.g.reg(DB_STENCIL_CONTROL, 0);
                self.g.reg(DB_EQAA, db_eqaa);
                self.g.reg(DB_COUNT_CONTROL, 0);
                self.g.reg(DB_ALPHA_TO_MASK, 0);
                self.g.reg(DB_SHADER_CONTROL, 1 << 4);
            }
            Some(ds) => {
                self.g.reg(DB_DEPTH_VIEW, 0);
                self.g.reg(DB_DEPTH_VIEW1, 0);
                self.g
                    .reg(DB_DEPTH_SIZE_XY, (ds.width - 1) | ((ds.height - 1) << 16));
                self.g.reg(
                    DB_Z_INFO,
                    ds.format.db_z_format()
                        | (num_samples_log2 << 2)
                        | (DB_SW_MODE_64KB_2D << 4),
                );
                self.g.reg(DB_Z_READ_BASE, (ds.z_read_va >> 8) as u32);
                self.g.reg(DB_Z_READ_BASE_HI, (ds.z_read_va >> 40) as u32);
                self.g.reg(DB_Z_WRITE_BASE, (ds.z_write_va >> 8) as u32);
                self.g.reg(DB_Z_WRITE_BASE_HI, (ds.z_write_va >> 40) as u32);

                if ds.format.has_stencil() {
                    if let (Some(sr), Some(sw)) = (ds.stencil_read_va, ds.stencil_write_va) {
                        self.g.reg(
                            DB_STENCIL_INFO,
                            1 | (DB_SW_MODE_64KB_2D << 4) | (1 << 29), // STENCIL_8 | SW_64KB_2D | TILE_STENCIL_DISABLE
                        );
                        self.g.reg(DB_STENCIL_READ_BASE, (sr >> 8) as u32);
                        self.g.reg(DB_STENCIL_READ_BASE_HI, (sr >> 40) as u32);
                        self.g.reg(DB_STENCIL_WRITE_BASE, (sw >> 8) as u32);
                        self.g.reg(DB_STENCIL_WRITE_BASE_HI, (sw >> 40) as u32);
                    } else {
                        self.g.reg(DB_STENCIL_INFO, 1 << 29);
                    }
                } else {
                    self.g.reg(DB_STENCIL_INFO, 1 << 29);
                }
                self.g.reg(PA_SC_HIZ_INFO, 0);
                self.g.reg(PA_SC_HIS_INFO, 0);
                self.g.reg(DB_RENDER_OVERRIDE2, 1 << 27);
                self.g
                    .reg(DB_RENDER_OVERRIDE, self.depth_render_override.unwrap_or(0));
                self.g.reg(DB_EQAA, db_eqaa);
                self.g.reg(DB_COUNT_CONTROL, 0);
                self.g.reg(DB_ALPHA_TO_MASK, 0);
            }
        }
    }

    fn viewport_z_params(&self, vp: Viewport) -> (u32, u32, u32, u32) {
        let (zscale, zoffset) = if self.last_negative_one_to_one {
            ((vp.max_depth - vp.min_depth) * 0.5, (vp.max_depth + vp.min_depth) * 0.5)
        } else {
            (vp.max_depth - vp.min_depth, vp.min_depth)
        };
        let (zmin, zmax) = if self.last_z_clamp_viewport {
            let z0 = vp.min_depth.min(vp.max_depth);
            let z1 = vp.min_depth.max(vp.max_depth);
            if self.last_depth_clamp_zero_one {
                (z0.clamp(0.0, 1.0), z1.clamp(0.0, 1.0))
            } else {
                (z0, z1)
            }
        } else if self.depth_format == Some(DepthStencilFormat::D16Unorm) {
            (0.0_f32, 1.0_f32)
        } else {
            (-f32::MAX, f32::MAX)
        };
        (zscale.to_bits(), zoffset.to_bits(), zmin.to_bits(), zmax.to_bits())
    }

    fn emit_viewport_z_regs(&mut self, vp: Viewport) {
        let (zscale, zoffset, zmin, zmax) = self.viewport_z_params(vp);
        self.g.regs(PA_CL_VPORT_XSCALE + 16, &[zscale, zoffset]);
        self.g.regs(PA_SC_VPORT_ZMIN_0, &[zmin, zmax]);
    }

    fn emit_viewport_scissor_raw(&mut self, vp: Viewport, sc: Scissor) {
        self.last_viewport = Some(vp);
        let half_w = vp.width / 2.0;
        let half_h = vp.height / 2.0;
        let xscale = half_w.to_bits();
        let xoffset = (vp.x + half_w).to_bits();
        let yscale = half_h.to_bits();
        let yoffset = (vp.y + half_h).to_bits();
        let (zscale, zoffset, zmin, zmax) = self.viewport_z_params(vp);
        self.g.regs(
            PA_CL_VPORT_XSCALE,
            &[xscale, xoffset, yscale, yoffset, zscale, zoffset],
        );
        self.g.regs(PA_SC_VPORT_ZMIN_0, &[zmin, zmax]);
        self.g.regs(PA_CL_GB_VERT_CLIP_ADJ, &[1.0_f32.to_bits(); 4]);

        let tl = (sc.x & 0xffff) | ((sc.y & 0xffff) << 16);
        let br_x_excl = sc.x.saturating_add(sc.width).min(u32::from(u16::MAX));
        let br_y_excl = sc.y.saturating_add(sc.height).min(u32::from(u16::MAX));
        self.g.regs(
            PA_SC_VPORT_SCISSOR_0_TL,
            &[tl, br_x_excl | (br_y_excl << 16)],
        );
        self.g.reg(PA_SC_WINDOW_OFFSET, 0);
        // GFX12 PA_SC_WINDOW_SCISSOR_BR is inclusive; handle 0-size scissor safely.
        let win_br = if sc.width == 0 || sc.height == 0 {
            0
        } else {
            let rx = br_x_excl.saturating_sub(1);
            let ry = br_y_excl.saturating_sub(1);
            rx | (ry << 16)
        };
        self.g.reg(PA_SC_WINDOW_SCISSOR_TL, tl);
        self.g.reg(PA_SC_WINDOW_SCISSOR_BR, win_br);
    }

    fn emit_depth_bias(&mut self, bias: Option<DepthBiasState>, fmt: Option<DepthStencilFormat>) {
        let Some(b) = bias else {
            return;
        };
        let (db_fmt_cntl, offset_scale) = match b.representation {
            DepthBiasRepresentation::LeastRepresentableValueFormat => {
                let (cntl, base_scale) = fmt.map_or_else(
                    || (((-23i32) as u32 & 0xff) | (1 << 8), 1.0_f32),
                    DepthStencilFormat::poly_offset_db_fmt_cntl,
                );
                (cntl, if b.exact { 1.0_f32 } else { base_scale })
            }
            DepthBiasRepresentation::LeastRepresentableValueForceUnorm => {
                let (cntl, base_scale) = match fmt {
                    None | Some(DepthStencilFormat::D32Sfloat | DepthStencilFormat::D32SfloatS8Uint | DepthStencilFormat::D24UnormS8Uint) => {
                        ((-24i32) as u32 & 0xff, 2.0_f32)
                    }
                    Some(DepthStencilFormat::D16Unorm) => ((-16i32) as u32 & 0xff, 2.0_f32),
                };
                (cntl, if b.exact { 1.0_f32 } else { base_scale })
            }
            DepthBiasRepresentation::Float => (0u32, 1.0_f32),
        };
        self.g.reg(PA_SU_POLY_OFFSET_DB_FMT_CNTL, db_fmt_cntl);
        self.g.reg(PA_SU_POLY_OFFSET_CLAMP, b.clamp.to_bits());
        let scale = (b.slope_factor * 16.0).to_bits();
        let offset = (b.constant_factor * offset_scale).to_bits();
        self.g.reg(PA_SU_POLY_OFFSET_FRONT_SCALE, scale);
        self.g.reg(PA_SU_POLY_OFFSET_FRONT_OFFSET, offset);
        self.g.reg(PA_SU_POLY_OFFSET_BACK_SCALE, scale);
        self.g.reg(PA_SU_POLY_OFFSET_BACK_OFFSET, offset);
    }

    /// Bind and emit full graphics pipeline state (shaders, user SGPRs, varyings,
    /// blending, depth/stencil, rasterizer, topology, primitive restart).
    pub fn set_pipeline(&mut self, s: &GraphicsPipelineState) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_pipeline called outside begin_render_pass/end_render_pass");
        }
        if s.sample_count != 1 && s.sample_count != 4 {
            return Err("unsupported pipeline sample_count (expected 1 or 4)");
        }
        if s.sample_count != self.pass_sample_count {
            return Err("pipeline sample_count does not match active render pass sample_count");
        }
        if !valid_va(s.vs_va, 256, 256) || !valid_va(s.ps_va, 256, 256) {
            return Err("shader VA must be non-zero, 256-byte aligned, within 48-bit VA space");
        }
        if !(1..=256).contains(&s.vs_vgprs) || !(1..=256).contains(&s.ps_vgprs) {
            return Err("shader VGPR count must be in 1..=256");
        }
        if s.vs_lds_bytes > 64 * 1024 || s.ps_lds_bytes > 64 * 1024 {
            return Err("shader LDS bytes exceeds 64 KiB");
        }
        if s.vs_user_sgprs.len() > MAX_USER_SGPRS || s.ps_user_sgprs.len() > MAX_USER_SGPRS {
            return Err("user SGPR count exceeds 16");
        }
        if usize::from(s.vs_export_count) > MAX_VARYINGS || s.varyings.len() > MAX_VARYINGS {
            return Err("varying / export count exceeds 16");
        }
        if s.varyings.len() + usize::from(s.ps_primitive_id) > MAX_PS_INPUT_CNTLS {
            return Err("SPI_PS_INPUT_CNTL count exceeds 32");
        }
        if !s.varyings.is_empty() && s.vs_export_count == 0 {
            return Err("vs_export_count must be > 0 when varyings are present");
        }
        if s.varyings
            .iter()
            .any(|v| v.vs_param_index >= s.vs_export_count)
        {
            return Err("varying vs_param_index exceeds vs_export_count");
        }
        if s.blend_constants.iter().any(|c| !c.is_finite()) {
            return Err("blend_constants must be finite");
        }
        if !s.depth_stencil.min_depth_bounds.is_finite()
            || !s.depth_stencil.max_depth_bounds.is_finite()
        {
            return Err("depth bounds must be finite");
        }
        if let Some(bias) = s.depth_stencil.depth_bias {
            if !bias.constant_factor.is_finite()
                || !bias.clamp.is_finite()
                || !bias.slope_factor.is_finite()
            {
                return Err("depth_bias parameters must be finite");
            }
        }
        if s.blend_attachments.len() > MAX_COLOR_ATTACHMENTS {
            return Err("blend attachment count exceeds 4");
        }
        if let Some(off) = s.vs_base_vertex_sgpr_offset {
            if usize::from(off) + 2 > MAX_USER_SGPRS {
                return Err("vs_base_vertex_sgpr_offset exceeds 14");
            }
        }
        if let Some(off) = s.vs_draw_index_sgpr_offset {
            if usize::from(off) >= MAX_USER_SGPRS {
                return Err("vs_draw_index_sgpr_offset exceeds 15");
            }
            if let Some(base) = s.vs_base_vertex_sgpr_offset {
                if off == base || off == base + 1 {
                    return Err("vs_draw_index_sgpr_offset overlaps vs_base_vertex_sgpr_offset");
                }
            }
        }
        if let Some(off) = s.vs_view_index_sgpr_offset {
            if usize::from(off) >= MAX_USER_SGPRS {
                return Err("vs_view_index_sgpr_offset exceeds 15");
            }
            if let Some(base) = s.vs_base_vertex_sgpr_offset {
                if off == base || off == base + 1 {
                    return Err("vs_view_index_sgpr_offset overlaps vs_base_vertex_sgpr_offset");
                }
            }
            if let Some(draw_id) = s.vs_draw_index_sgpr_offset {
                if off == draw_id {
                    return Err("vs_view_index_sgpr_offset overlaps vs_draw_index_sgpr_offset");
                }
            }
        }
        if let Some(off) = s.ps_view_index_sgpr_offset {
            if usize::from(off) >= MAX_USER_SGPRS {
                return Err("ps_view_index_sgpr_offset exceeds 15");
            }
        }
        if self.gfx10 {
            return self.gfx10_set_pipeline(s);
        }
        // Flush prior DB depth/stencil writes before changing DB pipeline state.
        // On GFX12 depth-only passes without stencil, DB cache writes stay coherent across
        // consecutive draws on the same Z attachment.
        let need_db_flush = if self.draw_state_dedup {
            self.depth_format.is_some_and(DepthStencilFormat::has_stencil)
                && (self.last_stencil_enable || s.depth_stencil.stencil_test_enable)
        } else {
            true
        };
        if need_db_flush {
            self.flush_db_if_dirty();
        }

        // Rasterizer & primitive restart
        let (cull_front, cull_back) = match s.rasterizer.cull_mode {
            CullMode::None => (0u32, 0u32),
            CullMode::Front => (1, 0),
            CullMode::Back => (0, 1),
            CullMode::FrontAndBack => (1, 1),
        };
        let poly_mode = u32::from(s.rasterizer.polygon_mode != PolygonMode::Fill);
        let ptype = s.rasterizer.polygon_mode as u32;
        let bias_en = u32::from(s.depth_stencil.depth_bias.is_some());
        let sc_mode_cntl = cull_front
            | (cull_back << 1)
            | ((s.rasterizer.front_face as u32) << 2)
            | (poly_mode << 3)
            | (ptype << 5)
            | (ptype << 8)
            | (bias_en << 11)
            | (bias_en << 12)
            | (u32::from(s.rasterizer.provoking_vertex_last) << 19)
            | (u32::from(s.primitive_restart_enable) << 21);
        self.g.reg(PA_SU_SC_MODE_CNTL, sc_mode_cntl);

        let depth_clip_en = s
            .rasterizer
            .depth_clip_enable
            .unwrap_or(!s.rasterizer.depth_clamp_enable);
        let zclip_disable = u32::from(!depth_clip_en);
        let clip_cntl = (u32::from(!s.rasterizer.negative_one_to_one) << 19)
            | (1 << 24)
            | (u32::from(s.rasterizer.rasterizer_discard_enable) << 22)
            | (zclip_disable << 26)
            | (zclip_disable << 27);
        self.g.reg(PA_CL_CLIP_CNTL, clip_cntl);
        // GFX12 PA_SC_LINE_CNTL: PERPENDICULAR_ENDCAP_ENA[11] | DX10_DIAMOND_TEST_ENA[12] for Rectangular.
        let line_cntl = if s.rasterizer.line_rasterization_mode == 1 {
            (1u32 << 11) | (1u32 << 12)
        } else {
            0
        };
        self.g.reg(PA_SC_LINE_CNTL, line_cntl);
        let z_clamp_vp = s.rasterizer.depth_clamp_enable || depth_clip_en;
        let z_clamp_01 = s.rasterizer.depth_clamp_enable && s.rasterizer.depth_clamp_zero_one;
        if self.last_negative_one_to_one != s.rasterizer.negative_one_to_one
            || self.last_z_clamp_viewport != z_clamp_vp
            || self.last_depth_clamp_zero_one != z_clamp_01
        {
            self.last_negative_one_to_one = s.rasterizer.negative_one_to_one;
            self.last_z_clamp_viewport = z_clamp_vp;
            self.last_depth_clamp_zero_one = z_clamp_01;
            if let Some(vp) = self.last_viewport {
                self.emit_viewport_z_regs(vp);
            }
        }

        // Topology & primitive restart
        self.g.packet(
            op::SET_UCONFIG_REG_INDEX,
            &[
                ((VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | (1 << 28),
                s.topology as u32,
            ],
        );
        self.g.reg(
            GE_MULTI_PRIM_IB_RESET_EN,
            u32::from(s.primitive_restart_enable) | (1 << 2),
        );
        self.g
            .reg(VGT_MULTI_PRIM_IB_RESET_INDX, s.primitive_restart_index);

        // Blending & color target masks
        let mut target_mask = 0u32;
        let mut shader_mask = 0u32;
        for i in 0..self.num_color_attachments {
            let fmt = self.color_formats.get(i).copied().unwrap_or(ColorFormat::Unused);
            if fmt == ColorFormat::Unused {
                self.g.reg(CB_BLEND0_CONTROL + 4 * (i as u32), 0);
                continue;
            }
            let b = s.blend_attachments.get(i).copied().unwrap_or_default();
            target_mask |= u32::from(b.color_write_mask & 0xf) << (4 * i);
            shader_mask |= 0xf << (4 * i);
            let is_integer_att = fmt.is_integer();
            // GFX12 CB_BLENDn_CONTROL.ENABLE overrides ROP3 when set; keep 0 when logic_op_enable
            // is true or when the bound attachment is an integer format.
            let reg_val = if !s.logic_op_enable && !is_integer_att && b.blend_enable {
                (b.src_color_blend_factor as u32)
                    | ((b.color_blend_op as u32) << 5)
                    | ((b.dst_color_blend_factor as u32) << 8)
                    | ((b.src_alpha_blend_factor as u32) << 16)
                    | ((b.alpha_blend_op as u32) << 21)
                    | ((b.dst_alpha_blend_factor as u32) << 24)
                    | (1 << 29) // SEPARATE_ALPHA_BLEND
                    | (1 << 30) // ENABLE
            } else {
                0
            };
            self.g.reg(CB_BLEND0_CONTROL + 4 * (i as u32), reg_val);
        }
        self.g.reg(CB_TARGET_MASK, target_mask);
        self.g.reg(CB_SHADER_MASK, shader_mask);
        let valid_mask: u8 = if self.num_color_attachments >= 8 {
            u8::MAX
        } else {
            (1u8 << self.num_color_attachments) - 1
        };
        if (s.ps_fp16_export_mask & !valid_mask) != 0 {
            return Err("ps_fp16_export_mask references unbound color attachment");
        }
        let any_active_color = self.color_formats.iter().any(|&f| f != ColorFormat::Unused);
        if any_active_color {
            let mut spi_col_fmt = 0u32;
            let mut sx_downconvert = 0u32;
            let mut sx_epsilon = 0u32;
            for (i, &fmt) in self.color_formats.iter().enumerate() {
                if (s.ps_fp16_export_mask & (1u8 << i)) != 0 {
                    if !fmt.prefers_fp16_export() {
                        return Err("ps_fp16_export_mask set for incompatible color format");
                    }
                    spi_col_fmt |= 4u32 << (4 * i);
                    sx_downconvert |= fmt.sx_ps_downconvert_fp16() << (4 * i);
                    sx_epsilon |= fmt.sx_blend_opt_epsilon_fp16() << (4 * i);
                } else {
                    let base_spi = fmt.spi_shader_col_format();
                    let comps = s.ps_col_export_comps[i];
                    let spi = match (base_spi, comps) {
                        (0, _) => 0,
                        (1, 0 | 1) => 1,
                        (2, 0 | 1 | 2) => 2,
                        _ => 9,
                    };
                    spi_col_fmt |= spi << (4 * i);
                }
            }
            self.g.reg(SPI_SHADER_COL_FORMAT, spi_col_fmt);
            self.g.reg(SX_PS_DOWNCONVERT, sx_downconvert);
            self.g.reg(SX_BLEND_OPT_EPSILON, sx_epsilon);
        }
        let cb_mode = if any_active_color { 1u32 } else { 0u32 }; // CB_NORMAL vs CB_DISABLE
        let rop3 = if s.logic_op_enable {
            s.logic_op.rop3()
        } else {
            LogicOp::Copy.rop3()
        };
        // RB+ dual-quad mode is incompatible with ROP3 logic ops on GFX12 (DISABLE_DUAL_QUAD = bit 0).
        let disable_dual_quad = u32::from(s.logic_op_enable);
        self.g.reg(
            CB_COLOR_CONTROL,
            disable_dual_quad | (cb_mode << 4) | (rop3 << 16),
        );
        self.g.regs(
            CB_BLEND_RED,
            &s.blend_constants.map(f32::to_bits),
        );

        // Depth & stencil control
        let ds = &s.depth_stencil;
        let depth_ctrl = u32::from(ds.stencil_test_enable)
            | (u32::from(ds.depth_test_enable) << 1)
            | (u32::from(ds.depth_write_enable) << 2)
            | (u32::from(ds.depth_bounds_test_enable) << 3)
            | ((ds.depth_compare_op as u32) << 4)
            | (1 << 7) // BACKFACE_ENABLE
            | ((ds.front.compare_op as u32) << 8)
            | ((ds.back.compare_op as u32) << 20);
        self.g.reg(DB_DEPTH_CONTROL, depth_ctrl);

        let stencil_ctrl = (ds.front.fail_op as u32)
            | ((ds.front.pass_op as u32) << 4)
            | ((ds.front.depth_fail_op as u32) << 8)
            | ((ds.back.fail_op as u32) << 12)
            | ((ds.back.pass_op as u32) << 16)
            | ((ds.back.depth_fail_op as u32) << 20);
        self.g.reg(DB_STENCIL_CONTROL, stencil_ctrl);
        self.g.reg(
            DB_STENCIL_REF,
            u32::from(ds.front.reference) | (u32::from(ds.back.reference) << 8),
        );
        self.g.reg(
            DB_STENCIL_READ_MASK,
            u32::from(ds.front.compare_mask) | (u32::from(ds.back.compare_mask) << 8),
        );
        self.g.reg(
            DB_STENCIL_WRITE_MASK,
            u32::from(ds.front.write_mask) | (u32::from(ds.back.write_mask) << 8),
        );
        self.g.reg(DB_STENCIL_OPVAL, 1 | (1 << 8));
        self.g
            .reg(DB_DEPTH_BOUNDS_MIN, ds.min_depth_bounds.to_bits());
        self.g
            .reg(DB_DEPTH_BOUNDS_MAX, ds.max_depth_bounds.to_bits());
        self.emit_depth_bias(ds.depth_bias, self.depth_format);

        // NGG Vertex Stage (`ES`/`GS`)
        let vs_vgpr_field = (s.vs_vgprs - 1) / 8;
        let vs_lds_field = s.vs_lds_bytes.div_ceil(crate::LDS_SIZE_UNIT);
        let gs_vgpr_comp_cnt = u32::from(s.ps_primitive_id);
        let gs_sched = if s.ps_sched_tune {
            (1u32 << 26) // FWD_PROGRESS
                | if s.vs_lds_bytes == 0 { 1u32 << 27 } else { 0 } // WGP_MODE
        } else {
            0
        };
        self.g.reg(SPI_SHADER_PGM_LO_ES, (s.vs_va >> 8) as u32);
        self.g.reg(SPI_SHADER_PGM_HI_ES, (s.vs_va >> 40) as u32);
        self.g.reg(
            SPI_SHADER_PGM_RSRC1_GS,
            vs_vgpr_field | (0xc0 << 12) | gs_sched | (gs_vgpr_comp_cnt << 29),
        );
        self.g.reg(
            SPI_SHADER_PGM_RSRC2_GS,
            u32::from(s.vs_scratch)
                | ((s.vs_user_sgprs.len() as u32) << 1)
                | (1 << 16) // ES_VGPR_COMP_CNT=1: GFX12 loads v3 (VertexID) and v4 (InstanceID)
                | (vs_lds_field << 19),
        );
        self.g.reg(SPI_SHADER_PGM_RSRC4_GS, 0x3ff | (1 << 11) | (127 << 16));
        if !s.vs_user_sgprs.is_empty() {
            self.g.regs(SPI_SHADER_USER_DATA_GS_0, &s.vs_user_sgprs);
        }
        self.g.reg(PA_CL_VS_OUT_CNTL, 0);
        self.g.reg(VGT_GS_INSTANCE_CNT, 1 << 2);
        self.g.regs(SPI_SHADER_IDX_FORMAT, &[1, 4]);
        let ngg_subgrp = if s.vs_lds_bytes > 0 { 32 } else { 128 };
        self.g.reg(GE_MAX_OUTPUT_PER_SUBGROUP, ngg_subgrp);
        self.g.reg(GE_NGG_SUBGRP_CNTL, 1);
        self.g
            .reg(GE_CNTL, ngg_subgrp | (ngg_subgrp << 9) | (256 << 21) | (1 << 31));
        self.g.reg(VGT_PRIMITIVEID_EN, 0);
        self.g.reg(VGT_SHADER_STAGES_EN, 1 << 22); // GS_W32_EN

        // Fragment Stage (`PS`)
        let ps_vgpr_granule = if s.ps_wave32 { 8 } else { 4 };
        let ps_vgpr_field = (s.ps_vgprs.max(1) + ps_vgpr_granule - 1) / ps_vgpr_granule - 1;
        let ps_sched = if s.ps_sched_tune { 1u32 << 26 } else { 0 }; // FWD_PROGRESS
        let ps_extra_lds = s.ps_lds_bytes.div_ceil(crate::LDS_SIZE_UNIT);
        self.g.reg(SPI_SHADER_PGM_LO_PS, (s.ps_va >> 8) as u32);
        self.g.reg(SPI_SHADER_PGM_HI_PS, (s.ps_va >> 40) as u32);
        self.g
            .reg(SPI_SHADER_PGM_RSRC1_PS, ps_vgpr_field | (0xc0 << 12) | ps_sched);
        if s.ps_sched_tune {
            self.g
                .reg(SPI_SHADER_PGM_RSRC4_PS, 0x3ff | (1 << 10) | (16 << 16));
        }
        self.g.reg(
            SPI_SHADER_PGM_RSRC2_PS,
            u32::from(s.ps_scratch)
                | ((s.ps_user_sgprs.len() as u32) << 1)
                | (ps_extra_lds << 8),
        );
        if !s.ps_user_sgprs.is_empty() {
            self.g.regs(SPI_SHADER_USER_DATA_PS_0, &s.ps_user_sgprs);
        }

        let gs_out_cfg = if s.vs_export_count == 0 && s.varyings.is_empty() && !s.ps_primitive_id {
            1 << 10 // NO_PC_EXPORT
        } else {
            let export_cnt = u32::from(s.vs_export_count.saturating_sub(1)) & 0x1f;
            let prim_export_cnt = u32::from(s.ps_primitive_id);
            let num_interp = (s.varyings.len() as u32) & 0x3f;
            let num_prim_interp = u32::from(s.ps_primitive_id);
            export_cnt | (prim_export_cnt << 5) | (num_interp << 11) | (num_prim_interp << 17)
        };
        self.g.reg(SPI_SHADER_GS_OUT_CONFIG_PS, gs_out_cfg);

        // GFX12 requires at least one interpolation mode bit in SPI_PS_INPUT_ENA.
        let ps_ena = if s.ps_input_ena == 0 { 1 << 1 } else { s.ps_input_ena };
        self.g.regs(SPI_PS_INPUT_ENA, &[ps_ena, ps_ena]);
        if !s.varyings.is_empty() || s.ps_primitive_id {
            let mut cntls: Vec<u32> = s
                .varyings
                .iter()
                .map(|v| {
                    let flat = u32::from(v.interp == VaryingInterp::Flat) << 10;
                    u32::from(v.vs_param_index & 0x3f) | flat
                })
                .collect();
            if s.ps_primitive_id {
                // GFX12 per-primitive attribute: PRIM_ATTR (1<<12) | FLAT_SHADE (1<<10), OFFSET = 0.
                cntls.push((1 << 10) | (1 << 12));
            }
            if cntls.len() > MAX_PS_INPUT_CNTLS {
                return Err("SPI_PS_INPUT_CNTL count exceeds 32");
            }
            self.g.regs(SPI_PS_INPUT_CNTL_0, &cntls);
        }
        self.g
            .reg(SPI_PS_IN_CONTROL, if s.ps_wave32 { 1 << 15 } else { 0 }); // PS_W32_EN
        self.g.reg(PA_SC_HISZ_CONTROL, 2);
        let z_format = if s.ps_writes_sample_mask {
            9u32 // SPI_SHADER_32_ABGR for MRTZ channel 2 (Mask)
        } else if s.ps_writes_depth {
            1u32 // SPI_SHADER_32_R
        } else {
            0u32
        };
        self.g.reg(SPI_SHADER_Z_FORMAT, z_format);
        // Set EXEC_ON_NOOP (bit 10) when the pass has no color or depth/stencil
        // attachments so DB executes fragment shaders with memory side effects
        // instead of culling attachment-less draws as no-ops.
        let exec_on_noop = !any_active_color && self.depth_format.is_none();
        let depth_before_shader = s.ps_early_fragment_tests
            || (self.early_z_force && !s.ps_writes_depth && !s.ps_uses_kill && !s.ps_writes_sample_mask);
        self.g.reg(
            DB_SHADER_CONTROL,
            (u32::from(s.ps_writes_depth))
                | (s.z_order() << 4)
                | (u32::from(s.ps_uses_kill) << 6)
                | (u32::from(s.ps_writes_sample_mask) << 8) // MASK_EXPORT_ENABLE
                | (u32::from(exec_on_noop) << 10)
                | (u32::from(depth_before_shader) << 12), // DEPTH_BEFORE_SHADER
        );
        if (s.vs_scratch || s.ps_scratch) && s.scratch.is_none() {
            return Err("graphics shader requires scratch ring");
        }
        match s.scratch {
            Some(sc) => {
                if (sc.va & 0xff) != 0
                    || sc.wave_bytes == 0
                    || (sc.wave_bytes % crate::SCRATCH_WAVE_UNIT) != 0
                    || !(1..=crate::MAX_SCRATCH_WAVES_PER_SE).contains(&sc.waves)
                {
                    return Err("invalid graphics scratch ring parameters");
                }
                let size = sc.waves | ((sc.wave_bytes / crate::SCRATCH_WAVE_UNIT) << 12);
                self.g.regs(
                    SPI_TMPRING_SIZE,
                    &[size, (sc.va >> 8) as u32, ((sc.va >> 40) as u32) & 0xff],
                );
            }
            None => {
                self.g.reg(SPI_TMPRING_SIZE, 0);
            }
        }

        self.has_pipeline = true;
        self.vs_base_vertex_sgpr_offset = s.vs_base_vertex_sgpr_offset;
        self.vs_draw_index_sgpr_offset = s.vs_draw_index_sgpr_offset;
        self.vs_view_index_sgpr_offset = s.vs_view_index_sgpr_offset;
        self.ps_view_index_sgpr_offset = s.ps_view_index_sgpr_offset;
        self.reset_draw_state_cache();
        self.last_stencil_enable = s.depth_stencil.stencil_test_enable;
        Ok(self)
    }

    /// Update viewport and scissor rectangles (`PA_CL_VPORT_*`, `PA_SC_*_SCISSOR_*`).
    pub fn set_viewport_scissor(
        &mut self,
        viewport: Viewport,
        scissor: Scissor,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_viewport_scissor called outside render pass");
        }
        if viewport.width <= 0.0
            || viewport.height == 0.0
            || !viewport.x.is_finite()
            || !viewport.y.is_finite()
            || !viewport.width.is_finite()
            || !viewport.height.is_finite()
            || !viewport.min_depth.is_finite()
            || !viewport.max_depth.is_finite()
        {
            return Err("invalid viewport parameters");
        }
        if scissor.x > 65535 || scissor.y > 65535 {
            return Err("scissor origin exceeds 16-bit hardware limit");
        }
        if self.gfx10 {
            self.gfx10_viewport_scissor(viewport, scissor);
        } else {
            self.emit_viewport_scissor_raw(viewport, scissor);
        }
        Ok(self)
    }

    /// Update constant blend color (`CB_BLEND_RED..CB_BLEND_ALPHA`, `0x28414..0x28420`)
    /// inside an active render pass.
    pub fn set_blend_constants(&mut self, constants: [f32; 4]) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_blend_constants called outside render pass");
        }
        if constants.iter().any(|c| !c.is_finite()) {
            return Err("blend_constants must be finite");
        }
        self.g.regs(CB_BLEND_RED, &constants.map(f32::to_bits));
        Ok(self)
    }

    /// Apply any subset of [`DynamicState`] updates inside an active render pass.
    pub fn set_dynamic_state(&mut self, dyn_state: &DynamicState) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_dynamic_state called outside render pass");
        }
        if let Some(c) = dyn_state.blend_constants {
            if c.iter().any(|v| !v.is_finite()) {
                return Err("blend_constants must be finite");
            }
        }
        if let Some(bias) = dyn_state.depth_bias {
            if !bias.constant_factor.is_finite()
                || !bias.clamp.is_finite()
                || !bias.slope_factor.is_finite()
            {
                return Err("depth_bias parameters must be finite");
            }
        }
        if dyn_state.stencil_reference.is_some()
            || dyn_state.stencil_compare_mask.is_some()
            || dyn_state.stencil_write_mask.is_some()
            || dyn_state.depth_bounds.is_some()
            || dyn_state.depth_bias.is_some()
        {
            self.flush_db_if_dirty();
        }
        if let Some((min_z, max_z)) = dyn_state.depth_bounds {
            if !min_z.is_finite() || !max_z.is_finite() {
                return Err("depth_bounds must be finite");
            }
        }
        if dyn_state.viewport.is_some() || dyn_state.scissor.is_some() {
            let (w, h) = self.pass_extent;
            let vp = dyn_state.viewport.unwrap_or(Viewport::full(w, h));
            let sc = dyn_state.scissor.unwrap_or(Scissor::full(w, h));
            self.set_viewport_scissor(vp, sc)?;
        }
        if let Some(c) = dyn_state.blend_constants {
            self.set_blend_constants(c)?;
        }
        if dyn_state.depth_bias.is_some() {
            self.emit_depth_bias(dyn_state.depth_bias, self.depth_format);
        }
        if self.gfx10 {
            let st = &mut self.gfx10_stencil;
            for (field, v) in [
                (0, dyn_state.stencil_reference),
                (1, dyn_state.stencil_compare_mask),
                (2, dyn_state.stencil_write_mask),
            ] {
                if let Some((front, back)) = v {
                    st[0][field] = front;
                    st[1][field] = back;
                }
            }
            if dyn_state.stencil_reference.is_some()
                || dyn_state.stencil_compare_mask.is_some()
                || dyn_state.stencil_write_mask.is_some()
            {
                self.gfx10_emit_stencil_refmask();
            }
            if let Some((min_z, max_z)) = dyn_state.depth_bounds {
                self.gfx10_depth_bounds(min_z, max_z);
            }
            return Ok(self);
        }
        if let Some((front, back)) = dyn_state.stencil_reference {
            self.g
                .reg(DB_STENCIL_REF, u32::from(front) | (u32::from(back) << 8));
        }
        if let Some((front, back)) = dyn_state.stencil_compare_mask {
            self.g.reg(
                DB_STENCIL_READ_MASK,
                u32::from(front) | (u32::from(back) << 8),
            );
        }
        if let Some((front, back)) = dyn_state.stencil_write_mask {
            self.g.reg(
                DB_STENCIL_WRITE_MASK,
                u32::from(front) | (u32::from(back) << 8),
            );
        }
        if let Some((min_z, max_z)) = dyn_state.depth_bounds {
            self.g.reg(DB_DEPTH_BOUNDS_MIN, min_z.to_bits());
            self.g.reg(DB_DEPTH_BOUNDS_MAX, max_z.to_bits());
        }
        Ok(self)
    }

    /// Write consecutive VS user SGPRs (`SPI_SHADER_USER_DATA_GS_{start..}`).
    pub fn set_vs_user_sgprs(
        &mut self,
        start_idx: u32,
        values: &[u32],
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_vs_user_sgprs called outside render pass");
        }
        if (start_idx as usize).saturating_add(values.len()) > MAX_USER_SGPRS {
            return Err("VS user SGPR range exceeds 16");
        }
        let base = self.user_data_gs_0();
        self.g.regs(base + start_idx * 4, values);
        let end_idx = start_idx + values.len() as u32;
        if let Some(base) = self.vs_base_vertex_sgpr_offset {
            let b = u32::from(base);
            if start_idx <= b && b < end_idx {
                self.last_first_vertex = None;
            }
            if start_idx <= b + 1 && (b + 1) < end_idx {
                self.last_first_instance = None;
            }
        }
        if let Some(draw_id) = self.vs_draw_index_sgpr_offset {
            let d = u32::from(draw_id);
            if start_idx <= d && d < end_idx {
                self.last_draw_id = None;
            }
        }
        Ok(self)
    }

    /// Write consecutive PS user SGPRs (`SPI_SHADER_USER_DATA_PS_{start..}`).
    pub fn set_ps_user_sgprs(
        &mut self,
        start_idx: u32,
        values: &[u32],
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("set_ps_user_sgprs called outside render pass");
        }
        if (start_idx as usize).saturating_add(values.len()) > MAX_USER_SGPRS {
            return Err("PS user SGPR range exceeds 16");
        }
        let base = self.user_data_ps_0();
        self.g.regs(base + start_idx * 4, values);
        Ok(self)
    }

    /// Update only VS/PS user SGPRs for a consecutive draw that shares the
    /// currently bound pipeline's static register state (same shaders, raster,
    /// depth/stencil, blend, varyings, and user SGPR counts).
    ///
    /// Empty slices skip emitting that stage's `SET_SH_REG` packet. Overlapping
    /// `base_vertex` / `base_instance` / `draw_id` dedup caches are invalidated
    /// automatically via [`Self::set_vs_user_sgprs`].
    pub fn update_user_sgprs(
        &mut self,
        vs_user_sgprs: &[u32],
        ps_user_sgprs: &[u32],
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("update_user_sgprs requires an active render pass and bound pipeline");
        }
        if vs_user_sgprs.len() > MAX_USER_SGPRS || ps_user_sgprs.len() > MAX_USER_SGPRS {
            return Err("user SGPR count exceeds 16");
        }
        if !vs_user_sgprs.is_empty() {
            self.set_vs_user_sgprs(0, vs_user_sgprs)?;
        }
        if !ps_user_sgprs.is_empty() {
            self.set_ps_user_sgprs(0, ps_user_sgprs)?;
        }
        Ok(self)
    }

    /// Update the Multiview `gl_ViewIndex` (`BuiltIn::ViewIndex`) user SGPR(s)
    /// inside an active render pass with a bound pipeline.
    pub fn set_view_index(&mut self, view_index: u32) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("set_view_index requires an active render pass and bound pipeline");
        }
        if let Some(off) = self.vs_view_index_sgpr_offset {
            self.set_vs_user_sgprs(u32::from(off), &[view_index])?;
        }
        if let Some(off) = self.ps_view_index_sgpr_offset {
            self.set_ps_user_sgprs(u32::from(off), &[view_index])?;
        }
        Ok(self)
    }

    /// Emit a non-indexed draw (`NUM_INSTANCES` + `DRAW_INDEX_AUTO`) with `gl_DrawID = 0`.
    pub fn draw(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    ) -> Result<&mut Self, &'static str> {
        self.draw_with_id(vertex_count, instance_count, first_vertex, first_instance, 0)
    }

    /// Emit a non-indexed draw (`NUM_INSTANCES` + `DRAW_INDEX_AUTO`) with an explicit `draw_id`.
    pub fn draw_with_id(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
        draw_id: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("draw requires an active render pass and bound pipeline");
        }
        if self.draw_state_dedup {
            let need_fv =
                self.vs_base_vertex_sgpr_offset.is_some() && self.last_first_vertex != Some(first_vertex);
            let need_fi = self.vs_base_vertex_sgpr_offset.is_some()
                && self.last_first_instance != Some(first_instance);
            let need_di = self.vs_draw_index_sgpr_offset.is_some() && self.last_draw_id != Some(draw_id);
            match (self.vs_base_vertex_sgpr_offset, self.vs_draw_index_sgpr_offset) {
                (Some(base), Some(draw_id_off)) if draw_id_off == base + 2 => {
                    if need_fv && need_fi && need_di {
                        self.set_vs_user_sgprs(u32::from(base), &[first_vertex, first_instance, draw_id])?;
                    } else if need_fv && need_fi {
                        self.set_vs_user_sgprs(u32::from(base), &[first_vertex, first_instance])?;
                    } else if need_fi && need_di {
                        self.set_vs_user_sgprs(u32::from(base) + 1, &[first_instance, draw_id])?;
                    } else {
                        if need_fv {
                            self.set_vs_user_sgprs(u32::from(base), &[first_vertex])?;
                        }
                        if need_fi {
                            self.set_vs_user_sgprs(u32::from(base) + 1, &[first_instance])?;
                        }
                        if need_di {
                            self.set_vs_user_sgprs(u32::from(draw_id_off), &[draw_id])?;
                        }
                    }
                }
                (base, draw_id_off) => {
                    if let Some(off) = base {
                        if need_fv && need_fi {
                            self.set_vs_user_sgprs(u32::from(off), &[first_vertex, first_instance])?;
                        } else if need_fv {
                            self.set_vs_user_sgprs(u32::from(off), &[first_vertex])?;
                        } else if need_fi {
                            self.set_vs_user_sgprs(u32::from(off) + 1, &[first_instance])?;
                        }
                    }
                    if need_di {
                        if let Some(off) = draw_id_off {
                            self.set_vs_user_sgprs(u32::from(off), &[draw_id])?;
                        }
                    }
                }
            }
            if self.vs_base_vertex_sgpr_offset.is_some() {
                self.last_first_vertex = Some(first_vertex);
                self.last_first_instance = Some(first_instance);
            }
            if self.vs_draw_index_sgpr_offset.is_some() {
                self.last_draw_id = Some(draw_id);
            }
            if self.last_instance_count != Some(instance_count) {
                self.g.packet(op::NUM_INSTANCES, &[instance_count]);
                self.last_instance_count = Some(instance_count);
            }
        } else {
            match (self.vs_base_vertex_sgpr_offset, self.vs_draw_index_sgpr_offset) {
                (Some(base), Some(draw_id_off)) if draw_id_off == base + 2 => {
                    self.set_vs_user_sgprs(u32::from(base), &[first_vertex, first_instance, draw_id])?;
                }
                (base, draw_id_off) => {
                    if let Some(off) = base {
                        self.set_vs_user_sgprs(u32::from(off), &[first_vertex, first_instance])?;
                    }
                    if let Some(off) = draw_id_off {
                        self.set_vs_user_sgprs(u32::from(off), &[draw_id])?;
                    }
                }
            }
            self.g.packet(op::NUM_INSTANCES, &[instance_count]);
        }
        self.g.packet(op::DRAW_INDEX_AUTO, &[vertex_count, 2]);
        self.mark_db_draw();
        Ok(self)
    }

    /// Emit an indexed draw (`VGT_INDEX_TYPE` + `IT_NUM_INSTANCES` + `IT_DRAW_INDEX_2`) with `gl_DrawID = 0`.
    pub fn draw_indexed(
        &mut self,
        index_va: u64,
        index_type: IndexType,
        index_count: u32,
        max_index_count: u32,
        instance_count: u32,
        first_instance: u32,
    ) -> Result<&mut Self, &'static str> {
        self.draw_indexed_with_id(
            index_va,
            index_type,
            index_count,
            max_index_count,
            instance_count,
            first_instance,
            0,
        )
    }

    /// Emit an indexed draw (`VGT_INDEX_TYPE` + `IT_NUM_INSTANCES` + `IT_DRAW_INDEX_2`) with an explicit `draw_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_indexed_with_id(
        &mut self,
        index_va: u64,
        index_type: IndexType,
        index_count: u32,
        max_index_count: u32,
        instance_count: u32,
        first_instance: u32,
        draw_id: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("draw_indexed requires an active render pass and bound pipeline");
        }
        let align = match index_type {
            IndexType::U8 => 1,
            IndexType::U16 => 2,
            IndexType::U32 => 4,
        };
        let byte_size = u64::from(max_index_count).max(u64::from(index_count)) * align;
        if !valid_va(index_va, align, byte_size.max(align)) {
            return Err("invalid index buffer VA or alignment");
        }
        if self.draw_state_dedup {
            let need_fi = self.vs_base_vertex_sgpr_offset.is_some()
                && self.last_first_instance != Some(first_instance);
            let need_di = self.vs_draw_index_sgpr_offset.is_some() && self.last_draw_id != Some(draw_id);
            match (self.vs_base_vertex_sgpr_offset, self.vs_draw_index_sgpr_offset) {
                (Some(base), Some(draw_id_off)) if draw_id_off == base + 2 => {
                    if need_fi && need_di {
                        self.set_vs_user_sgprs(u32::from(base) + 1, &[first_instance, draw_id])?;
                    } else if need_fi {
                        self.set_vs_user_sgprs(u32::from(base) + 1, &[first_instance])?;
                    } else if need_di {
                        self.set_vs_user_sgprs(u32::from(draw_id_off), &[draw_id])?;
                    }
                }
                (base, draw_id_off) => {
                    if need_fi {
                        if let Some(off) = base {
                            self.set_vs_user_sgprs(u32::from(off) + 1, &[first_instance])?;
                        }
                    }
                    if need_di {
                        if let Some(off) = draw_id_off {
                            self.set_vs_user_sgprs(u32::from(off), &[draw_id])?;
                        }
                    }
                }
            }
            if self.vs_base_vertex_sgpr_offset.is_some() {
                self.last_first_instance = Some(first_instance);
            }
            if self.vs_draw_index_sgpr_offset.is_some() {
                self.last_draw_id = Some(draw_id);
            }
            if self.last_index_type != Some(index_type) {
                self.g.packet(
                    op::SET_UCONFIG_REG_INDEX,
                    &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), index_type as u32],
                );
                self.last_index_type = Some(index_type);
            }
            if self.last_instance_count != Some(instance_count) {
                self.g.packet(op::NUM_INSTANCES, &[instance_count]);
                self.last_instance_count = Some(instance_count);
            }
        } else {
            match (self.vs_base_vertex_sgpr_offset, self.vs_draw_index_sgpr_offset) {
                (Some(base), Some(draw_id_off)) if draw_id_off == base + 2 => {
                    // For indexed draws without explicit vertexOffset, caller sets vertexOffset via user SGPRs
                    // or updates first_instance and gl_DrawID cleanly.
                    self.set_vs_user_sgprs(u32::from(base) + 1, &[first_instance, draw_id])?;
                }
                (base, draw_id_off) => {
                    if let Some(off) = base {
                        self.set_vs_user_sgprs(u32::from(off) + 1, &[first_instance])?;
                    }
                    if let Some(off) = draw_id_off {
                        self.set_vs_user_sgprs(u32::from(off), &[draw_id])?;
                    }
                }
            }
            self.g.packet(
                op::SET_UCONFIG_REG_INDEX,
                &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), index_type as u32],
            );
            self.g.packet(op::NUM_INSTANCES, &[instance_count]);
        }
        self.g.packet(
            op::DRAW_INDEX_2,
            &[
                max_index_count,
                index_va as u32,
                (index_va >> 32) as u32,
                index_count,
                0, // DI_SRC_SEL_DMA
            ],
        );
        self.mark_db_draw();
        Ok(self)
    }

    fn sh_reg_dword_offset(user_sgpr_off: u8) -> u32 {
        ((SPI_SHADER_USER_DATA_GS_0 + u32::from(user_sgpr_off) * 4) - SH_BASE) / 4
    }

    /// Emit non-indexed indirect draw(s) (`SET_BASE` + `DRAW_INDIRECT`).
    ///
    /// Each indirect command in device memory at `indirect_va` is 16 bytes
    /// (`VkDrawIndirectCommand`: `vertexCount, instanceCount, firstVertex, firstInstance`).
    pub fn draw_indirect(
        &mut self,
        indirect_va: u64,
        draw_count: u32,
        stride: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("draw_indirect requires an active render pass and bound pipeline");
        }
        if draw_count == 0 {
            return Ok(self);
        }
        if draw_count > MAX_INDIRECT_DRAWS {
            return Err("draw_indirect draw_count exceeds MAX_INDIRECT_DRAWS");
        }
        if draw_count > 1 && (stride < 16 || stride % 4 != 0) {
            return Err("draw_indirect stride must be >= 16 and 4B-aligned");
        }
        let max_off = u64::from(draw_count - 1)
            .checked_mul(u64::from(stride))
            .ok_or("draw_indirect offset overflow")?;
        if max_off > u64::from(u32::MAX) {
            return Err("draw_indirect byte offset exceeds u32::MAX");
        }
        let span = max_off.checked_add(16).ok_or("draw_indirect span overflow")?;
        if !valid_va(indirect_va, 4, span) {
            return Err("invalid indirect draw buffer VA or range");
        }
        if self.multi_draw_indirect && draw_count > 1 {
            self.emit_indirect_multi(
                op::DRAW_INDIRECT_MULTI,
                indirect_va,
                0,
                draw_count,
                stride,
                2, // DI_SRC_SEL_AUTO_INDEX
                false,
            );
            self.mark_db_draw();
            return Ok(self);
        }
        let base_sgpr_sh = self.vs_base_vertex_sgpr_offset.map(Self::sh_reg_dword_offset);
        let base_vtx_reg = base_sgpr_sh.unwrap_or(0);
        let base_inst_reg = base_sgpr_sh.map_or(0, |r| r + 1);

        self.reset_draw_state_cache();
        self.g.packet(
            op::SET_BASE,
            &[1, indirect_va as u32, (indirect_va >> 32) as u32],
        );
        for i in 0..draw_count {
            if let Some(off) = self.vs_draw_index_sgpr_offset {
                self.set_vs_user_sgprs(u32::from(off), &[i])?;
            }
            let offset = i * stride;
            self.g.packet(
                op::DRAW_INDIRECT,
                &[
                    offset,
                    base_vtx_reg,
                    base_inst_reg,
                    2, // DI_SRC_SEL_AUTO_INDEX
                ],
            );
        }
        self.mark_db_draw();
        Ok(self)
    }

    /// Emit indexed indirect draw(s) (`VGT_INDEX_TYPE` + `INDEX_BASE` + `INDEX_BUFFER_SIZE` +
    /// `SET_BASE` + `DRAW_INDEX_INDIRECT`).
    ///
    /// Each indirect command in device memory at `indirect_va` is 20 bytes
    /// (`VkDrawIndexedIndirectCommand`: `indexCount, instanceCount, firstIndex, vertexOffset, firstInstance`).
    pub fn draw_indexed_indirect(
        &mut self,
        index_va: u64,
        index_type: IndexType,
        max_index_count: u32,
        indirect_va: u64,
        draw_count: u32,
        stride: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("draw_indexed_indirect requires an active render pass and bound pipeline");
        }
        let align = match index_type {
            IndexType::U8 => 1,
            IndexType::U16 => 2,
            IndexType::U32 => 4,
        };
        let ib_bytes = u64::from(max_index_count.max(1)) * align;
        if !valid_va(index_va, align, ib_bytes) {
            return Err("invalid index buffer VA or alignment");
        }
        if draw_count == 0 {
            return Ok(self);
        }
        if draw_count > MAX_INDIRECT_DRAWS {
            return Err("draw_indexed_indirect draw_count exceeds MAX_INDIRECT_DRAWS");
        }
        if draw_count > 1 && (stride < 20 || stride % 4 != 0) {
            return Err("draw_indexed_indirect stride must be >= 20 and 4B-aligned");
        }
        let max_off = u64::from(draw_count - 1)
            .checked_mul(u64::from(stride))
            .ok_or("draw_indexed_indirect offset overflow")?;
        if max_off > u64::from(u32::MAX) {
            return Err("draw_indexed_indirect byte offset exceeds u32::MAX");
        }
        let span = max_off
            .checked_add(20)
            .ok_or("draw_indexed_indirect span overflow")?;
        if !valid_va(indirect_va, 4, span) {
            return Err("invalid indirect indexed draw buffer VA or range");
        }
        if self.multi_draw_indirect && draw_count > 1 {
            self.reset_draw_state_cache();
            self.g.packet(
                op::SET_UCONFIG_REG_INDEX,
                &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), index_type as u32],
            );
            self.g
                .packet(op::INDEX_BASE, &[index_va as u32, (index_va >> 32) as u32]);
            self.g.packet(op::INDEX_BUFFER_SIZE, &[max_index_count]);
            self.emit_indirect_multi(
                op::DRAW_INDEX_INDIRECT_MULTI,
                indirect_va,
                0,
                draw_count,
                stride,
                0, // DI_SRC_SEL_DMA
                false,
            );
            self.mark_db_draw();
            return Ok(self);
        }

        let base_sgpr_sh = self.vs_base_vertex_sgpr_offset.map(Self::sh_reg_dword_offset);
        let base_vtx_reg = base_sgpr_sh.unwrap_or(0);
        let base_inst_reg = base_sgpr_sh.map_or(0, |r| r + 1);

        self.reset_draw_state_cache();
        self.g.packet(
            op::SET_UCONFIG_REG_INDEX,
            &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), index_type as u32],
        );
        self.g
            .packet(op::INDEX_BASE, &[index_va as u32, (index_va >> 32) as u32]);
        self.g.packet(op::INDEX_BUFFER_SIZE, &[max_index_count]);
        self.reset_draw_state_cache();
        self.g.packet(
            op::SET_BASE,
            &[1, indirect_va as u32, (indirect_va >> 32) as u32],
        );
        for i in 0..draw_count {
            if let Some(off) = self.vs_draw_index_sgpr_offset {
                self.set_vs_user_sgprs(u32::from(off), &[i])?;
            }
            let offset = i * stride;
            self.g.packet(
                op::DRAW_INDEX_INDIRECT,
                &[
                    offset,
                    base_vtx_reg,
                    base_inst_reg,
                    0, // DI_SRC_SEL_DMA
                ],
            );
        }
        self.mark_db_draw();
        Ok(self)
    }

    fn validate_indirect_count(
        &self,
        indirect_va: u64,
        count_va: u64,
        max_draw_count: u32,
        stride: u32,
        min_stride: u32,
    ) -> Result<(), &'static str> {
        if max_draw_count > MAX_INDIRECT_DRAWS {
            return Err("indirect draw max_draw_count exceeds MAX_INDIRECT_DRAWS");
        }
        if stride < min_stride || stride % 4 != 0 {
            return Err("indirect draw stride below minimum or not 4B-aligned");
        }
        if !valid_va(count_va, 4, 4) {
            return Err("invalid indirect draw count buffer VA or alignment");
        }
        if max_draw_count == 0 {
            if !valid_va(indirect_va, 4, 4) {
                return Err("invalid indirect draw buffer VA or alignment");
            }
            return Ok(());
        }
        if max_draw_count.checked_mul(stride).is_none() {
            return Err("indirect draw max_draw_count * stride overflow");
        }
        let max_off = u64::from(max_draw_count - 1)
            .checked_mul(u64::from(stride))
            .ok_or("indirect draw offset overflow")?;
        let span = max_off
            .checked_add(u64::from(min_stride))
            .ok_or("indirect draw span overflow")?;
        if !valid_va(indirect_va, 4, span) {
            return Err("invalid indirect draw buffer VA or range");
        }
        Ok(())
    }

    fn emit_indirect_multi(
        &mut self,
        opcode: u32,
        indirect_va: u64,
        count_va: u64,
        max_draw_count: u32,
        stride: u32,
        di_src_sel: u32,
        count_indirect_enable: bool,
    ) {
        let base_vtx_reg = self
            .vs_base_vertex_sgpr_offset
            .map_or(0, Self::sh_reg_dword_offset);
        let base_inst_reg = self
            .vs_base_vertex_sgpr_offset
            .map_or(0, |o| Self::sh_reg_dword_offset(o + 1));
        let draw_id_reg = self
            .vs_draw_index_sgpr_offset
            .map_or(0, Self::sh_reg_dword_offset);
        let draw_index_enable = u32::from(self.vs_draw_index_sgpr_offset.is_some()) << 31;
        let count_indirect_bit = u32::from(count_indirect_enable) << 30;
        let word5 = draw_id_reg | count_indirect_bit | draw_index_enable;
        let (cnt_lo, cnt_hi) = if count_indirect_enable {
            (count_va as u32, (count_va >> 32) as u32)
        } else {
            (0, 0)
        };

        self.reset_draw_state_cache();
        self.g.packet(
            op::SET_BASE,
            &[1, indirect_va as u32, (indirect_va >> 32) as u32],
        );
        self.g.packet(
            opcode,
            &[
                0,
                base_vtx_reg,
                base_inst_reg,
                word5,
                max_draw_count,
                cnt_lo,
                cnt_hi,
                stride,
                di_src_sel,
            ],
        );
    }

    /// Emit hardware non-indexed multi-draw indirect with GPU-sourced draw count
    /// (`SET_BASE` + `DRAW_INDIRECT_MULTI`, `COUNT_INDIRECT_ENABLE = 1`).
    pub fn draw_indirect_count(
        &mut self,
        indirect_va: u64,
        count_va: u64,
        max_draw_count: u32,
        stride: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err("draw_indirect_count requires an active render pass and bound pipeline");
        }
        self.validate_indirect_count(indirect_va, count_va, max_draw_count, stride, 16)?;
        if max_draw_count == 0 {
            return Ok(self);
        }
        self.reset_draw_state_cache();
        self.emit_indirect_multi(
            op::DRAW_INDIRECT_MULTI,
            indirect_va,
            count_va,
            max_draw_count,
            stride,
            2, // DI_SRC_SEL_AUTO_INDEX
            true,
        );
        self.mark_db_draw();
        Ok(self)
    }

    /// Emit hardware indexed multi-draw indirect with GPU-sourced draw count
    /// (`VGT_INDEX_TYPE` + `INDEX_BASE` + `INDEX_BUFFER_SIZE` + `SET_BASE` +
    /// `DRAW_INDEX_INDIRECT_MULTI`, `COUNT_INDIRECT_ENABLE = 1`).
    pub fn draw_indexed_indirect_count(
        &mut self,
        index_va: u64,
        index_type: IndexType,
        max_index_count: u32,
        indirect_va: u64,
        count_va: u64,
        max_draw_count: u32,
        stride: u32,
    ) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass || !self.has_pipeline {
            return Err(
                "draw_indexed_indirect_count requires an active render pass and bound pipeline",
            );
        }
        let align = match index_type {
            IndexType::U8 => 1,
            IndexType::U16 => 2,
            IndexType::U32 => 4,
        };
        let ib_bytes = u64::from(max_index_count.max(1)) * align;
        if !valid_va(index_va, align, ib_bytes) {
            return Err("invalid index buffer VA or alignment");
        }
        self.validate_indirect_count(indirect_va, count_va, max_draw_count, stride, 20)?;
        if max_draw_count == 0 {
            return Ok(self);
        }
        self.reset_draw_state_cache();
        self.g.packet(
            op::SET_UCONFIG_REG_INDEX,
            &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), index_type as u32],
        );
        self.g
            .packet(op::INDEX_BASE, &[index_va as u32, (index_va >> 32) as u32]);
        self.g.packet(op::INDEX_BUFFER_SIZE, &[max_index_count]);
        self.emit_indirect_multi(
            op::DRAW_INDEX_INDIRECT_MULTI,
            indirect_va,
            count_va,
            max_draw_count,
            stride,
            0, // DI_SRC_SEL_DMA
            true,
        );
        self.mark_db_draw();
        Ok(self)
    }

    /// Give the next render pass's depth target its HTILE (GFX10.3 only; a
    /// single-sample depth target without stencil). The HTILE must hold
    /// valid words for the image: see `descriptors::GFX10_HTILE_EXPANDED`.
    pub fn set_depth_htile(&mut self, htile: Option<DepthHtile>) -> Result<&mut Self, &'static str> {
        if htile.is_some() && !self.gfx10 {
            return Err("depth HTILE is implemented for RDNA2 (gfx1036) only");
        }
        if self.in_render_pass {
            return Err("set_depth_htile must be called before begin_render_pass");
        }
        if let Some(h) = htile {
            if h.va % crate::descriptors::GFX10_HTILE_ALIGN != 0
                || !valid_va(h.va, 4, crate::descriptors::GFX10_HTILE_ALIGN)
                || !(h.clear_depth == 0.0 || h.clear_depth == 1.0)
            {
                return Err("an HTILE needs an 8 KiB aligned VA and a 0.0 or 1.0 clear value");
            }
        }
        self.next_depth_htile = htile;
        Ok(self)
    }

    /// Fill `bytes` at `dst_va` with repeated `value` using CP `DMA_DATA`
    /// and flush L2/CB/DB caches (`acquire_all`) on the graphics queue.
    ///
    /// Must be called outside an active render pass (e.g. pre-clear before `begin_render_pass`).
    pub fn dma_fill(&mut self, dst_va: u64, bytes: u64, value: u32) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("dma_fill must be called before begin_render_pass");
        }
        if bytes < 4 || bytes % 4 != 0 || !valid_va(dst_va, 4, bytes) {
            return Err("invalid dma_fill VA or byte size");
        }
        self.g.0.dma_fill(dst_va, bytes, value);
        self.g.0.acquire_all();
        Ok(self)
    }

    /// Expand a CPU-seeded prefix (`[va, va + seed_bytes)`) across `[va, va + total_bytes)`
    /// using non-overlapping CP `DMA_DATA` doubling copies on the graphics queue.
    ///
    /// Emits `acquire_all()` before copying (so CPU-written seed bytes are visible
    /// through L2) and `acquire_all()` after copying (so CB/DB sees the cleared
    /// surface before `begin_render_pass`). Must be called before `begin_render_pass`.
    pub fn dma_repeat_seed(
        &mut self,
        va: u64,
        seed_bytes: u64,
        total_bytes: u64,
    ) -> Result<&mut Self, &'static str> {
        if self.in_render_pass || self.pass_ended {
            return Err("dma_repeat_seed must be called before begin_render_pass");
        }
        if seed_bytes < 4
            || seed_bytes % 4 != 0
            || total_bytes < seed_bytes
            || total_bytes % 4 != 0
            || !valid_va(va, 4, total_bytes)
        {
            return Err("invalid dma_repeat_seed VA or byte sizes");
        }
        self.g.0.acquire_all();
        let mut filled = seed_bytes;
        while filled < total_bytes {
            let chunk = filled.min(total_bytes - filled);
            let dst = va
                .checked_add(filled)
                .ok_or("dma_repeat_seed VA overflow")?;
            self.g.0.dma_copy(dst, va, chunk);
            filled = filled
                .checked_add(chunk)
                .ok_or("dma_repeat_seed size overflow")?;
        }
        self.g.0.acquire_all();
        Ok(self)
    }

    /// Fill a depth target's HTILE (GFX10.3) with `word`, before
    /// `begin_render_pass`. The DB first writes back and drops its metadata
    /// lines (`DB_CACHE_FLUSH_AND_INV`, `FLUSH_AND_INV_DB_META` after a
    /// `PS_PARTIAL_FLUSH`), so no older line can land over the fill; the
    /// `DMA_DATA` has `CP_SYNC`, so the CP waits for it before the next
    /// packet; `acquire_all` follows, and `begin_render_pass` invalidates the
    /// DB's metadata cache again.
    pub fn htile_fill(&mut self, htile_va: u64, bytes: u64, word: u32) -> Result<&mut Self, &'static str> {
        if !self.gfx10 {
            return Err("htile_fill is for RDNA2 (gfx1036) only");
        }
        if self.in_render_pass || self.pass_ended {
            return Err("htile_fill must be called before begin_render_pass");
        }
        if htile_va % crate::descriptors::GFX10_HTILE_ALIGN != 0
            || bytes % crate::descriptors::GFX10_HTILE_ALIGN != 0
            || !valid_va(htile_va, 4, bytes)
        {
            return Err("an HTILE fill needs an 8 KiB aligned VA and size");
        }
        const PS_PARTIAL_FLUSH: u32 = 16;
        const DB_CACHE_FLUSH_AND_INV: u32 = 42;
        const FLUSH_AND_INV_DB_META: u32 = 44;
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        self.g.packet(op::EVENT_WRITE, &[DB_CACHE_FLUSH_AND_INV]);
        self.g.packet(op::EVENT_WRITE, &[FLUSH_AND_INV_DB_META]);
        self.g.0.dma_fill(htile_va, bytes, word);
        self.g.0.acquire_all();
        Ok(self)
    }

    /// Emit a 64-bit GPU clock counter timestamp write (`RELEASE_MEM`,
    /// `BOTTOM_OF_PIPE_TS`, `DATA_SEL = 3`, `INT_SEL = 0`) to `va`.
    ///
    /// May be called either inside or outside an active render pass.
    pub fn write_timestamp(&mut self, va: u64) -> Result<&mut Self, &'static str> {
        self.g.0.write_timestamp(va, false)?;
        Ok(self)
    }

    /// Begin a GFX12 hardware occlusion query targeting the buffer slot at `slot_va`.
    ///
    /// Configures `PIXEL_PIPE_STAT_CONTROL` (`STRIDE = 2`, 16 B interleaved per RB)
    /// and `DB_COUNT_CONTROL` when the first nested query opens, then emits
    /// `PS_PARTIAL_FLUSH` + `EVENT_WRITE` (`PIXEL_PIPE_STAT_DUMP`, `EVENT_INDEX = 1`)
    /// targeting each RB's begin counter (`slot_va + 16 * rb`).
    pub fn begin_occlusion_query(
        &mut self,
        slot_va: u64,
        precise: bool,
    ) -> Result<&mut Self, &'static str> {
        self.gfx10_refuse("occlusion queries are not implemented for RDNA2 (gfx1036) yet")?;
        if !self.in_render_pass {
            return Err("begin_occlusion_query requires an active render pass");
        }
        if !valid_va(slot_va, 256, OCCLUSION_SLOT_BYTES) {
            return Err("invalid occlusion query slot VA or alignment");
        }
        let next = self
            .active_occlusion_queries
            .checked_add(1)
            .ok_or("active_occlusion_queries overflow")?;
        let _ = precise; // GFX12 enables PERFECT_ZPASS_COUNTS + DISABLE_CONSERVATIVE_ZPASS_COUNTS per Mesa RADV.
        if self.active_occlusion_queries == 0 {
            const PIXEL_PIPE_STAT_CONTROL: u32 = 56;
            const PIXEL_PIPE_STAT_COUNTER_ID_ZPASS: u32 = 0 << 3;
            const PIXEL_PIPE_STAT_STRIDE_16B: u32 = 2 << 9;
            const PIXEL_PIPE_STAT_INSTANCE_EN_ALL_RBS: u32 = 0xffffu32 << 11;
            self.g.packet(
                op::EVENT_WRITE,
                &[
                    PIXEL_PIPE_STAT_CONTROL | (1 << 8),
                    PIXEL_PIPE_STAT_COUNTER_ID_ZPASS
                        | PIXEL_PIPE_STAT_STRIDE_16B
                        | PIXEL_PIPE_STAT_INSTANCE_EN_ALL_RBS,
                    0,
                ],
            );

            const PERFECT_ZPASS_COUNTS: u32 = 1 << 1;
            const DISABLE_CONSERVATIVE_ZPASS_COUNTS: u32 = 1 << 2;
            const ZPASS_ENABLE: u32 = 1 << 8;
            const SLICE_EVEN_ENABLE: u32 = 1 << 24;
            const SLICE_ODD_ENABLE: u32 = 1 << 28;
            let db_count_control = PERFECT_ZPASS_COUNTS
                | DISABLE_CONSERVATIVE_ZPASS_COUNTS
                | ZPASS_ENABLE
                | SLICE_EVEN_ENABLE
                | SLICE_ODD_ENABLE;
            self.g.reg(DB_COUNT_CONTROL, db_count_control);
        }
        self.active_occlusion_queries = next;
        const PS_PARTIAL_FLUSH: u32 = 16;
        const PIXEL_PIPE_STAT_DUMP: u32 = 57; // GFX11/GFX12 ZPASS occlusion counter dump
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        self.g.packet(
            op::EVENT_WRITE,
            &[
                PIXEL_PIPE_STAT_DUMP | (1 << 8),
                slot_va as u32,
                (slot_va >> 32) as u32,
            ],
        );
        Ok(self)
    }

    /// End a GFX12 hardware occlusion query targeting `slot_va`.
    ///
    /// Emits `PS_PARTIAL_FLUSH` + `EVENT_WRITE` (`PIXEL_PIPE_STAT_DUMP`, `EVENT_INDEX = 1`)
    /// targeting each RB's interleaved end counter (`slot_va + 8`), and restores
    /// `DB_COUNT_CONTROL = 0` when the last active occlusion query closes.
    pub fn end_occlusion_query(&mut self, slot_va: u64) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("end_occlusion_query requires an active render pass");
        }
        if self.active_occlusion_queries == 0 {
            return Err("end_occlusion_query called with no active occlusion query");
        }
        if !valid_va(slot_va, 256, OCCLUSION_SLOT_BYTES) {
            return Err("invalid occlusion query slot VA or alignment");
        }
        let end_va = slot_va + 8;
        const PS_PARTIAL_FLUSH: u32 = 16;
        const PIXEL_PIPE_STAT_DUMP: u32 = 57; // GFX11/GFX12 ZPASS occlusion counter dump
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        self.g.packet(
            op::EVENT_WRITE,
            &[
                PIXEL_PIPE_STAT_DUMP | (1 << 8),
                end_va as u32,
                (end_va >> 32) as u32,
            ],
        );
        self.active_occlusion_queries -= 1;
        if self.active_occlusion_queries == 0 {
            self.g.reg(DB_COUNT_CONTROL, 0);
        }
        Ok(self)
    }

    fn emit_db_flush_events(&mut self) {
        const PS_PARTIAL_FLUSH: u32 = 16;
        const DB_CACHE_FLUSH_AND_INV: u32 = 42;
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        self.g.packet(op::EVENT_WRITE, &[DB_CACHE_FLUSH_AND_INV]);
    }

    fn flush_db_if_dirty(&mut self) {
        if self.db_written_since_flush {
            self.emit_db_flush_events();
            self.db_written_since_flush = false;
        }
    }

    fn mark_db_draw(&mut self) {
        if self.depth_format.is_some() {
            self.db_written_since_flush = true;
        }
    }

    fn end_render_pass_common(&mut self, defer_cache_flush: bool) -> Result<&mut Self, &'static str> {
        if !self.in_render_pass {
            return Err("end_render_pass called without an active render pass");
        }
        if self.active_occlusion_queries > 0 {
            self.g.reg(DB_COUNT_CONTROL, 0);
            self.active_occlusion_queries = 0;
        }
        const PS_PARTIAL_FLUSH: u32 = 16;
        const DB_CACHE_FLUSH_AND_INV: u32 = 42;
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        const FLUSH_AND_INV_DB_META: u32 = 44;
        if !defer_cache_flush && self.depth_format.is_some() {
            self.g.packet(op::EVENT_WRITE, &[DB_CACHE_FLUSH_AND_INV]);
            if self.depth_htile_bound {
                // radv's barrier before a TC-compatible HTILE is sampled.
                self.g.packet(op::EVENT_WRITE, &[FLUSH_AND_INV_DB_META]);
            }
        }
        self.db_written_since_flush = false;
        if self.pass_sample_count == 4 {
            self.emit_msaa_state(1);
            self.g.reg(DB_EQAA, (1 << 16) | (1 << 20));
        }
        self.in_render_pass = false;
        self.pass_ended = true;
        if defer_cache_flush {
            self.deferred_db_flush = self.depth_format.is_some();
            self.deferred_flush_pending = true;
        } else {
            self.deferred_db_flush = false;
            self.flush_caches()?;
        }
        Ok(self)
    }

    /// Flush CB/DB caches (`DB_CACHE_FLUSH_AND_INV` when deferred + `CACHE_FLUSH_AND_INV_EVENT`
    /// + `ACQUIRE_MEM` `acquire_all`) after a [`Self::end_render_pass_deferred_flush`] / trailing
    /// timestamp sequence.
    pub fn flush_caches(&mut self) -> Result<&mut Self, &'static str> {
        const DB_CACHE_FLUSH_AND_INV: u32 = 42;
        const CACHE_FLUSH_AND_INV_EVENT: u32 = 22;
        if self.deferred_db_flush {
            self.g.packet(op::EVENT_WRITE, &[DB_CACHE_FLUSH_AND_INV]);
            if self.depth_htile_bound {
                self.g.packet(op::EVENT_WRITE, &[44]); // FLUSH_AND_INV_DB_META
            }
            self.deferred_db_flush = false;
        }
        self.g.packet(op::EVENT_WRITE, &[CACHE_FLUSH_AND_INV_EVENT]);
        self.g.0.acquire_all();
        self.deferred_flush_pending = false;
        Ok(self)
    }

    /// End the render pass: flush CB/DB caches (`PS_PARTIAL_FLUSH` + `CACHE_FLUSH_AND_INV_EVENT`)
    /// and emit `ACQUIRE_MEM` (`acquire_all`) so rendered targets are coherent in L2/memory.
    pub fn end_render_pass(&mut self) -> Result<&mut Self, &'static str> {
        self.end_render_pass_common(false)
    }

    /// End the render pass (`PS_PARTIAL_FLUSH` + depth flush when a depth target is bound),
    /// deferring `CACHE_FLUSH_AND_INV_EVENT` and `acquire_all()` until [`Self::flush_caches`] or
    /// [`Self::finish`] so an immediate trailing timestamp only measures draw/RB work.
    pub fn end_render_pass_deferred_flush(&mut self) -> Result<&mut Self, &'static str> {
        self.end_render_pass_common(true)
    }

    /// Consume the builder and return the constructed [`Blob`].
    pub fn finish(mut self) -> Result<Blob, &'static str> {
        if self.in_render_pass {
            return Err("render pass was begun but end_render_pass was not called");
        }
        if self.deferred_flush_pending {
            self.flush_caches()?;
        }
        Ok(self.g.0)
    }

    /// Consume the builder and return the raw command stream dwords.
    pub fn into_dwords(self) -> Result<Vec<u32>, &'static str> {
        Ok(self.finish()?.dw)
    }
}

/// Sum passed samples from a GFX12 occlusion query slot (16 RBs × 16 B interleaved:
/// `begin` at `rb * 16 + 0`, `end` at `rb * 16 + 8`).
///
/// Each RB writes a 64-bit value with bit 63 as the hardware valid bit and bits
/// `62:0` as the sample counter. Returns `None` if `raw.len() < 512`, if any RB
/// has incomplete or non-zero invalid data (bit 63 clear), or if no RB has both
/// valid bits set.
pub fn sum_occlusion_slot(raw: &[u8]) -> Option<u64> {
    if raw.len() < OCCLUSION_SLOT_BYTES as usize {
        return None;
    }
    const VALID_BIT: u64 = 1u64 << 63;
    const COUNT_MASK: u64 = VALID_BIT - 1;
    let mut total = 0u64;
    let mut any_valid = false;
    for rb in 0..MAX_OCCLUSION_RBS {
        let begin_off = rb * 16;
        let end_off = begin_off + 8;
        let start = u64::from_le_bytes(raw[begin_off..begin_off + 8].try_into().ok()?);
        let end = u64::from_le_bytes(raw[end_off..end_off + 8].try_into().ok()?);
        let start_valid = (start & VALID_BIT) != 0;
        let end_valid = (end & VALID_BIT) != 0;
        if start_valid && end_valid {
            any_valid = true;
            total = total.wrapping_add(end.wrapping_sub(start) & COUNT_MASK);
        } else if start == 0 && end == 0 {
            // Harvested / disabled RB slot left zero-initialized.
        } else {
            return None;
        }
    }
    any_valid.then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Draw {
        Draw {
            vs_va: 0x40000,
            ps_va: 0x50000,
            vs_vgprs: 16,
            ps_vgprs: 8,
            rings_va: 0x18000000,
            target_va: 0x90000,
            vertex_va: 0x100050004,
            interpolated: false,
            first_vertex: 2,
            vertex_count: 3,
            width: 8,
            height: 8,
        }
    }

    fn packets(mut rest: &[u32]) -> Vec<(u32, &[u32])> {
        let mut packets = Vec::new();
        while let Some((&h, tail)) = rest.split_first() {
            assert_eq!(h >> 30, 3);
            assert_eq!(h & 2, 0, "graphics packet");
            let count = ((h >> 16) & 0x3fff) as usize + 1;
            let (payload, next) = tail.split_at(count);
            packets.push(((h >> 8) & 255, payload));
            rest = next;
        }
        packets
    }

    #[test]
    fn offscreen_stream_programs_fetch_draw_and_logical_viewport() {
        let words = draw(&input()).unwrap();
        let packets = packets(&words);
        assert!(packets.contains(&(
            0x76,
            &[(SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4, 2, 0, 0x50004, 1][..]
        )));
        assert!(packets.contains(&(
            0x69,
            &[(PA_SC_WINDOW_SCISSOR_TL + 4 - CTX_BASE) / 4, 7 | (7 << 16)][..]
        )));
        assert_eq!(packets.last(), Some(&(0x2d, &[3, 2][..])));
    }

    #[test]
    fn smooth_color_binds_the_ring_and_links_one_interpolant() {
        let rings_va = 0x1_1800_0000;
        let words = draw(&Draw {
            rings_va,
            interpolated: true,
            ..input()
        })
        .unwrap();
        let packets = packets(&words);
        assert!(packets.contains(&(0x76, &[(SPI_SHADER_PGM_RSRC2_GS - SH_BASE) / 4, 8 << 1][..])));
        assert!(packets.contains(&(
            0x76,
            &[
                (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4,
                0x1800_0000,
                0xc010_0001,
                u32::MAX,
                0x3043_ffac
            ][..]
        )));
        assert!(packets.contains(&(
            0x76,
            &[
                (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4 + 4,
                2,
                0,
                0x50004,
                1
            ][..]
        )));
        assert!(packets.contains(&(
            0x76,
            &[(SPI_SHADER_GS_OUT_CONFIG_PS - SH_BASE) / 4, 1 << 11][..]
        )));
        assert!(packets.contains(&(0x69, &[(SPI_PS_INPUT_CNTL_0 - CTX_BASE) / 4, 0][..])));
        let first_vertex = (1 << 30) / 12;
        assert!(draw(&Draw {
            first_vertex,
            ..input()
        })
        .is_ok());
        assert!(draw(&Draw {
            first_vertex,
            interpolated: true,
            ..input()
        })
        .is_err());
    }

    #[test]
    fn rejects_unrepresentable_draws_before_building_a_stream() {
        assert!(draw(&Draw {
            rings_va: 0x18000004,
            ..input()
        })
        .is_err());
        assert!(draw(&Draw {
            first_vertex: u32::MAX,
            ..input()
        })
        .is_err());
        assert!(draw(&Draw {
            height: 65,
            ..input()
        })
        .is_err());
    }

    fn base_render_pass(width: u32, height: u32) -> RenderPassDesc {
        RenderPassDesc {
            rings_va: 0x1800_0000,
            width,
            height,
            color_attachments: vec![ColorAttachment {
                va: 0x2000_0000,
                width,
                height,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: None,
            sample_count: 1,
        }
    }

    fn base_pipeline() -> GraphicsState {
        GraphicsState {
            vs_va: 0x10_0000,
            ps_va: 0x20_0000,
            vs_vgprs: 16,
            ps_vgprs: 12,
            ..Default::default()
        }
    }

    #[test]
    fn render_pass_supports_4k_mrt_formats_and_linear_pitch() {
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 4096,
            height: 4096,
            color_attachments: vec![
                ColorAttachment {
                    va: 0x1_0000_0000,
                    width: 4096,
                    height: 4096,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Unorm,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                },
                ColorAttachment {
                    va: 0x2_0000_0000,
                    width: 4096,
                    height: 4096,
                    pitch_bytes: 0,
                    format: ColorFormat::Bgra8Unorm,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                },
                ColorAttachment {
                    va: 0x3_0000_0000,
                    width: 4096,
                    height: 4096,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Srgb,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                },
                ColorAttachment {
                    va: 0x4_0000_0000,
                    width: 4096,
                    height: 4096,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba16F,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                },
            ],
            depth_stencil: None,
            sample_count: 1,
        })
        .unwrap()
        .set_pipeline(&base_pipeline())
        .unwrap()
        .draw(3, 1, 0, 0)
        .unwrap()
        .end_render_pass()
        .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        // Check CB_TARGET_MASK = 0xffff for 4 attachments.
        assert!(pkts.contains(&(0x69, &[(CB_TARGET_MASK - CTX_BASE) / 4, 0xffff][..])));
        assert!(pkts.contains(&(0x69, &[(CB_SHADER_MASK - CTX_BASE) / 4, 0xffff][..])));
        assert!(pkts.contains(&(
            0x69,
            &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 0x9999][..]
        )));
        // CB_COLOR1_INFO: BGRA8_UNORM (SWAP_ALT = 1 << 11).
        assert!(pkts.contains(&(
            0x69,
            &[
                (CB_COLOR1_INFO - CTX_BASE) / 4,
                10 | (1 << 11) | (1 << 15) | (1 << 17)
            ][..]
        )));
        // CB_COLOR2_INFO: RGBA8_SRGB (NUMBER_SRGB = 6 << 8).
        assert!(pkts.contains(&(
            0x69,
            &[
                (CB_COLOR2_INFO - CTX_BASE) / 4,
                10 | (6 << 8) | (1 << 15) | (1 << 17)
            ][..]
        )));
        // CB_COLOR3_INFO: RGBA16F (COLOR_16_16_16_16 = 12, NUMBER_FLOAT = 7 << 8, BLEND_CLAMP = 0).
        assert!(pkts.contains(&(
            0x69,
            &[(CB_COLOR3_INFO - CTX_BASE) / 4, 12 | (7 << 8) | (1 << 17)][..]
        )));
        // Ends with ACQUIRE_MEM (0x58).
        assert_eq!(pkts.last().map(|p| p.0), Some(op::ACQUIRE_MEM));
    }

    #[test]
    fn render_pass_depth_stencil_blend_rasterizer_and_varyings() {
        let mut desc = base_render_pass(1920, 1080);
        desc.color_attachments[0].format = ColorFormat::Rgba32F;
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: Some(0x3400_0000),
            stencil_write_va: Some(0x3400_0000),
            width: 1920,
            height: 1080,
            format: DepthStencilFormat::D32SfloatS8Uint,
            sample_count: 1,
        });

        let mut pipe = base_pipeline();
        pipe.vs_user_sgprs = (0..16).collect();
        pipe.ps_user_sgprs = (100..116).collect();
        pipe.vs_export_count = 16;
        pipe.varyings = (0..16)
            .map(|i| VaryingDesc {
                vs_param_index: i,
                interp: if i % 2 == 0 {
                    VaryingInterp::Smooth
                } else {
                    VaryingInterp::Flat
                },
            })
            .collect();
        pipe.topology = PrimitiveTopology::TriangleStrip;
        pipe.primitive_restart_enable = true;
        pipe.primitive_restart_index = 0xffff_ffff;
        pipe.rasterizer = RasterizerState {
            cull_mode: CullMode::Back,
            front_face: FrontFace::Clockwise,
            polygon_mode: PolygonMode::Fill,
            depth_clamp_enable: false,
            depth_clip_enable: None,
            negative_one_to_one: false,
            rasterizer_discard_enable: false,
            provoking_vertex_last: true,
            ..Default::default()
        };
        pipe.depth_stencil = DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: true,
            depth_compare_op: CompareOp::LessOrEqual,
            depth_bounds_test_enable: false,
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
            stencil_test_enable: true,
            front: StencilFaceState {
                fail_op: StencilOp::Keep,
                pass_op: StencilOp::Replace,
                depth_fail_op: StencilOp::IncrementAndClamp,
                compare_op: CompareOp::Equal,
                compare_mask: 0xaa,
                write_mask: 0x55,
                reference: 0x42,
            },
            back: StencilFaceState::default(),
            depth_bias: Some(DepthBiasState {
                constant_factor: 1.5,
                clamp: 0.25,
                slope_factor: 2.0,
                ..Default::default()
            }),
        };
        pipe.blend_attachments = vec![BlendAttachmentState {
            blend_enable: true,
            src_color_blend_factor: BlendFactor::SrcAlpha,
            dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
            color_blend_op: BlendOp::Add,
            src_alpha_blend_factor: BlendFactor::One,
            dst_alpha_blend_factor: BlendFactor::Zero,
            alpha_blend_op: BlendOp::Add,
            color_write_mask: 0b0111,
        }];

        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .set_dynamic_state(&DynamicState {
                stencil_reference: Some((0x7f, 0x01)),
                ..Default::default()
            })
            .unwrap()
            .draw_indexed(0x4000_0000, IndexType::U32, 36, 36, 2, 0)
            .unwrap()
            .draw_indirect(0x5000_0000, 2, 16)
            .unwrap()
            .draw_indexed_indirect(0x4000_0000, IndexType::U16, 64, 0x6000_0000, 1, 20)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        // Check DB_Z_INFO = 3 | (3 << 4) (Z_32_FLOAT | SW_64KB_2D), DB_STENCIL_INFO = 1 | (3 << 4) | (1 << 29).
        assert!(pkts.contains(&(
            0x69,
            &[(DB_Z_INFO - CTX_BASE) / 4, 3 | (DB_SW_MODE_64KB_2D << 4)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[
                (DB_STENCIL_INFO - CTX_BASE) / 4,
                1 | (DB_SW_MODE_64KB_2D << 4) | (1 << 29)
            ][..]
        )));
        // Check 16 varyings in SPI_SHADER_GS_OUT_CONFIG_PS: export_cnt=15, num_interp=16 << 11.
        assert!(pkts.contains(&(
            0x76,
            &[(SPI_SHADER_GS_OUT_CONFIG_PS - SH_BASE) / 4, 15 | (16 << 11)][..]
        )));
        // Check TriangleStrip (6) in VGT_PRIMITIVE_TYPE.
        assert!(pkts.contains(&(
            op::SET_UCONFIG_REG_INDEX,
            &[((VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | (1 << 28), 6][..]
        )));
        // Check primitive restart enabled.
        assert!(pkts.contains(&(
            0x79,
            &[(GE_MULTI_PRIM_IB_RESET_EN - UC_BASE) / 4, 1 | (1 << 2)][..]
        )));
        // Check indexed & indirect draw packets emitted, VGT_INDEX_TYPE, and blend control/opts.
        assert!(pkts.contains(&(0x69, &[(SX_BLEND_OPT_CONTROL - CTX_BASE) / 4, 0][..])));
        assert!(pkts.contains(&(
            0x69,
            &[(SX_MRT0_BLEND_OPT - CTX_BASE) / 4, 0, 0, 0, 0, 0, 0, 0, 0][..]
        )));
        let expected_blend0 = (BlendFactor::SrcAlpha as u32)
            | ((BlendOp::Add as u32) << 5)
            | ((BlendFactor::OneMinusSrcAlpha as u32) << 8)
            | ((BlendFactor::One as u32) << 16)
            | ((BlendOp::Add as u32) << 21)
            | ((BlendFactor::Zero as u32) << 24)
            | (1 << 29)
            | (1 << 30);
        assert_eq!(expected_blend0 & (1 << 31), 0);
        assert!(pkts.contains(&(
            0x69,
            &[(CB_BLEND0_CONTROL - CTX_BASE) / 4, expected_blend0][..]
        )));
        assert!(pkts.contains(&(
            op::SET_UCONFIG_REG_INDEX,
            &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), IndexType::U32 as u32][..]
        )));
        assert!(pkts.contains(&(
            op::SET_UCONFIG_REG_INDEX,
            &[((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28), IndexType::U16 as u32][..]
        )));
        assert!(pkts.iter().any(|(opc, _)| *opc == op::DRAW_INDEX_2));
        assert_eq!(
            pkts.iter()
                .filter(|(opc, _)| *opc == op::DRAW_INDIRECT)
                .count(),
            2
        );
        assert!(pkts.iter().any(|(opc, _)| *opc == op::DRAW_INDEX_INDIRECT));
        // Dynamic stencil ref override landed.
        assert!(pkts.contains(&(
            0x69,
            &[(DB_STENCIL_REF - CTX_BASE) / 4, 0x7f | (0x01 << 8)][..]
        )));
    }

    #[test]
    fn render_pass_rejects_invalid_limits() {
        let mut rp = RenderPassBuilder::new();
        assert!(rp.begin_render_pass(&base_render_pass(4097, 64)).is_err());

        let mut rp2 = RenderPassBuilder::new();
        assert!(rp2
            .begin_render_pass(&RenderPassDesc {
                rings_va: 0x1800_0000,
                width: 64,
                height: 64,
                color_attachments: vec![
                    ColorAttachment {
                        va: 0x2000_0000,
                        width: 64,
                        height: 64,
                        pitch_bytes: 0,
                        format: ColorFormat::Rgba8Unorm,
                        sample_count: 1,
                        tiled_64kb: false,
                        dcc: false,
                        mip_level: 0,
                        mip_levels: 1,
                        layer: 0,
                        layers: 1,
                    };
                    5
                ],
                depth_stencil: None,
                sample_count: 1,
            })
            .is_err());

        // Cannot draw before set_pipeline or finish before end_render_pass.
        let mut rp3 = RenderPassBuilder::new();
        rp3.begin_render_pass(&base_render_pass(64, 64)).unwrap();
        assert!(rp3.draw(3, 1, 0, 0).is_err());
        let mut bad_pipe = base_pipeline();
        bad_pipe.vs_user_sgprs = vec![0; 17];
        assert!(rp3.set_pipeline(&bad_pipe).is_err());
        bad_pipe.vs_user_sgprs.clear();
        bad_pipe.varyings = vec![VaryingDesc::default(); 17];
        assert!(rp3.set_pipeline(&bad_pipe).is_err());
        assert!(rp3.finish().is_err());
    }

    #[test]
    fn render_pass_topologies_depth_formats_dynamic_state_and_multi_draw() {
        for (topo, expected_pt) in [
            (PrimitiveTopology::PointList, 1u32),
            (PrimitiveTopology::LineList, 2),
            (PrimitiveTopology::LineStrip, 3),
            (PrimitiveTopology::TriangleList, 4),
            (PrimitiveTopology::TriangleFan, 5),
            (PrimitiveTopology::TriangleStrip, 6),
        ] {
            let mut rp = RenderPassBuilder::new();
            let mut pipe = base_pipeline();
            pipe.topology = topo;
            rp.begin_render_pass(&base_render_pass(256, 256))
                .unwrap()
                .set_pipeline(&pipe)
                .unwrap()
                .draw(3, 1, 0, 0)
                .unwrap()
                .end_render_pass()
                .unwrap();
            let dw = rp.into_dwords().unwrap();
            let pkts = packets(&dw);
            assert!(pkts.contains(&(
                op::SET_UCONFIG_REG_INDEX,
                &[((VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | (1 << 28), expected_pt][..]
            )));
        }

        // Depth D24_UNORM_S8_UINT + D32_SFLOAT + dynamic state + multi-draw user SGPRs.
        let mut desc = base_render_pass(512, 512);
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: Some(0x3400_0000),
            stencil_write_va: Some(0x3400_0000),
            width: 512,
            height: 512,
            format: DepthStencilFormat::D24UnormS8Uint,
            sample_count: 1,
        });
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(0);
        pipe.vs_user_sgprs = vec![0, 0, 0xaaaa, 0xbbbb];
        pipe.ps_writes_depth = true;
        pipe.ps_uses_kill = true;
        pipe.rasterizer.cull_mode = CullMode::Front;
        pipe.rasterizer.front_face = FrontFace::CounterClockwise;
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .set_viewport_scissor(Viewport::full(256, 256), Scissor::full(256, 256))
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .set_vs_user_sgprs(2, &[0xcccc, 0xdddd])
            .unwrap()
            .set_ps_user_sgprs(0, &[0x1234, 0x5678])
            .unwrap()
            .set_dynamic_state(&DynamicState {
                blend_constants: Some([0.1, 0.2, 0.3, 0.4]),
                depth_bias: Some(DepthBiasState {
                    constant_factor: 1.0,
                    clamp: 0.0,
                    slope_factor: 1.0,
                    ..Default::default()
                }),
                stencil_compare_mask: Some((0xf0, 0x0f)),
                stencil_write_mask: Some((0x3c, 0xc3)),
                depth_bounds: Some((0.2, 0.8)),
                ..Default::default()
            })
            .unwrap()
            .draw(6, 2, 3, 1)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            0x69,
            &[(DB_Z_INFO - CTX_BASE) / 4, 2 | (DB_SW_MODE_64KB_2D << 4)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[
                (DB_STENCIL_INFO - CTX_BASE) / 4,
                1 | (DB_SW_MODE_64KB_2D << 4) | (1 << 29)
            ][..]
        )));
        assert!(pkts.contains(&(0x69, &[(SPI_SHADER_Z_FORMAT - CTX_BASE) / 4, 1][..])));
        assert!(pkts.contains(&(
            0x69,
            &[(DB_STENCIL_READ_MASK - CTX_BASE) / 4, 0xf0 | (0x0f << 8)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[(DB_STENCIL_WRITE_MASK - CTX_BASE) / 4, 0x3c | (0xc3 << 8)][..]
        )));
        assert_eq!(
            pkts.iter()
                .filter(|(opc, _)| *opc == op::DRAW_INDEX_AUTO)
                .count(),
            2
        );
    }

    #[test]
    fn regression_render_pass_pitch_indirect_stencil_scissor_and_pipeline_checks() {
        // HIGH #6: reject color attachment pitch_pixels > 16384
        let mut big_pitch = base_render_pass(64, 1);
        big_pitch.color_attachments[0].pitch_bytes = 16448 * 4;
        assert!(RenderPassBuilder::new().begin_render_pass(&big_pitch).is_err());

        // MEDIUM #18a: stencil-bearing format requires explicit stencil VAs
        let mut missing_stencil = base_render_pass(64, 64);
        missing_stencil.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 64,
            height: 64,
            format: DepthStencilFormat::D24UnormS8Uint,
            sample_count: 1,
        });
        assert!(RenderPassBuilder::new()
            .begin_render_pass(&missing_stencil)
            .is_err());

        // MEDIUM #18b/c: scissor > 65535, vs_param_index >= vs_export_count, non-finite floats
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(64, 64)).unwrap();
        assert!(rp
            .set_viewport_scissor(
                Viewport::full(64, 64),
                Scissor {
                    x: 70000,
                    y: 0,
                    width: 64,
                    height: 64,
                },
            )
            .is_err());

        let mut bad_varyings = base_pipeline();
        bad_varyings.vs_export_count = 0;
        bad_varyings.varyings = vec![VaryingDesc {
            vs_param_index: 0,
            interp: VaryingInterp::Smooth,
        }];
        assert!(rp.set_pipeline(&bad_varyings).is_err());

        let mut oob_varying = base_pipeline();
        oob_varying.vs_export_count = 1;
        oob_varying.varyings = vec![VaryingDesc {
            vs_param_index: 1,
            interp: VaryingInterp::Smooth,
        }];
        assert!(rp.set_pipeline(&oob_varying).is_err());

        let mut nan_pipe = base_pipeline();
        nan_pipe.blend_constants = [f32::NAN, 0.0, 0.0, 1.0];
        assert!(rp.set_pipeline(&nan_pipe).is_err());

        rp.set_pipeline(&base_pipeline()).unwrap();
        assert!(rp
            .set_dynamic_state(&DynamicState {
                depth_bounds: Some((f32::INFINITY, 1.0)),
                ..Default::default()
            })
            .is_err());

        // HIGH #8: indirect draw stride/offset u32 overflow & MAX_INDIRECT_DRAWS bound
        assert!(rp.draw_indirect(0x5000_0000, 100_000, 16).is_err());
        assert!(rp.draw_indirect(0x5000_0000, 4, 0x8000_0000).is_err());
        assert!(rp
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x5000_0000, 100_000, 20)
            .is_err());
        assert!(rp
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x5000_0000, 4, 0x8000_0000)
            .is_err());
    }

    #[test]
    fn extended_color_d16_polygon_mode_restart_and_primitive_id() {
        let mut desc = base_render_pass(512, 512);
        desc.color_attachments = vec![
            ColorAttachment {
                va: 0x1000_0000,
                width: 512,
                height: 512,
                pitch_bytes: 0,
                format: ColorFormat::R8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
            ColorAttachment {
                va: 0x2000_0000,
                width: 512,
                height: 512,
                pitch_bytes: 0,
                format: ColorFormat::Rg8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
            ColorAttachment {
                va: 0x3000_0000,
                width: 512,
                height: 512,
                pitch_bytes: 0,
                format: ColorFormat::Bgra8Srgb,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
            ColorAttachment {
                va: 0x4000_0000,
                width: 512,
                height: 512,
                pitch_bytes: 0,
                format: ColorFormat::Rgb10A2Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
        ];
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x5000_0000,
            z_write_va: 0x5000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 512,
            height: 512,
            format: DepthStencilFormat::D16Unorm,
            sample_count: 1,
        });

        let mut pipe = base_pipeline();
        pipe.rasterizer.polygon_mode = PolygonMode::Line;
        pipe.primitive_restart_enable = true;
        pipe.primitive_restart_index = 0xffff;
        pipe.ps_primitive_id = true;
        pipe.vs_export_count = 1;
        pipe.varyings = vec![VaryingDesc {
            vs_param_index: 0,
            interp: VaryingInterp::Smooth,
        }];
        pipe.depth_stencil.depth_test_enable = true;
        pipe.depth_stencil.depth_write_enable = true;
        pipe.depth_stencil.depth_bias = Some(DepthBiasState {
            constant_factor: 1.0,
            clamp: 0.0,
            slope_factor: 1.0,
            ..Default::default()
        });

        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);

        // CB_COLOR0..3_INFO
        assert!(pkts.contains(&(
            0x69,
            &[(CB_COLOR0_INFO - CTX_BASE) / 4, 1 | (1 << 15) | (1 << 17)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[(CB_COLOR1_INFO - CTX_BASE) / 4, 3 | (1 << 15) | (1 << 17)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[
                (CB_COLOR2_INFO - CTX_BASE) / 4,
                10 | (6 << 8) | (1 << 11) | (1 << 15) | (1 << 17)
            ][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[(CB_COLOR3_INFO - CTX_BASE) / 4, 9 | (1 << 15) | (1 << 17)][..]
        )));

        // D16_UNORM: DB_Z_INFO = 1 | (3 << 4), PA_SU_POLY_OFFSET_DB_FMT_CNTL = -16 & 0xff
        assert!(pkts.contains(&(
            0x69,
            &[(DB_Z_INFO - CTX_BASE) / 4, 1 | (DB_SW_MODE_64KB_2D << 4)][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[
                (PA_SU_POLY_OFFSET_DB_FMT_CNTL - CTX_BASE) / 4,
                (-16i32) as u32 & 0xff
            ][..]
        )));

        // PolygonMode::Line + primitive_restart_enable + custom index
        let expected_sc_mode = (1 << 3) | (1 << 5) | (1 << 8) | (1 << 11) | (1 << 12) | (1 << 21);
        assert!(pkts.contains(&(
            0x69,
            &[(PA_SU_SC_MODE_CNTL - CTX_BASE) / 4, expected_sc_mode][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[(VGT_MULTI_PRIM_IB_RESET_INDX - CTX_BASE) / 4, 0xffff][..]
        )));

        // PrimitiveId: GS_VGPR_COMP_CNT=1, PRIM_EXPORT_COUNT=1, NUM_PRIM_INTERP=1, PRIM_ATTR|FLAT_SHADE
        assert!(pkts.contains(&(
            0x76,
            &[
                (SPI_SHADER_PGM_RSRC1_GS - SH_BASE) / 4,
                ((16 - 1) / 8) | (0xc0 << 12) | (1 << 29)
            ][..]
        )));
        assert!(pkts.contains(&(
            0x76,
            &[
                (SPI_SHADER_GS_OUT_CONFIG_PS - SH_BASE) / 4,
                0 | (1 << 5) | (1 << 11) | (1 << 17)
            ][..]
        )));
        assert!(pkts.contains(&(
            0x69,
            &[
                (SPI_PS_INPUT_CNTL_0 - CTX_BASE) / 4,
                0,
                (1 << 10) | (1 << 12)
            ][..]
        )));

        // PolygonMode::Point + PrimitiveId without per-vertex varyings
        let mut rp_pt = RenderPassBuilder::new();
        let mut pt_pipe = base_pipeline();
        pt_pipe.rasterizer.polygon_mode = PolygonMode::Point;
        pt_pipe.ps_primitive_id = true;
        rp_pt
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pt_pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_pt = rp_pt.into_dwords().unwrap();
        let pkts_pt = packets(&dw_pt);
        assert!(pkts_pt.contains(&(0x69, &[(PA_SU_SC_MODE_CNTL - CTX_BASE) / 4, 1 << 3][..])));
        assert!(pkts_pt.contains(&(
            0x76,
            &[
                (SPI_SHADER_GS_OUT_CONFIG_PS - SH_BASE) / 4,
                (1 << 5) | (1 << 17)
            ][..]
        )));
        assert!(pkts_pt.contains(&(
            0x69,
            &[(SPI_PS_INPUT_CNTL_0 - CTX_BASE) / 4, (1 << 10) | (1 << 12)][..]
        )));
    }

    #[test]
    fn max_varyings_plus_primitive_id_and_checked_pitch_overflow() {
        // 16 varyings + ps_primitive_id emits 17 SPI_PS_INPUT_CNTL registers (<= 32 hardware limit).
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.vs_export_count = 16;
        pipe.varyings = (0..16u8)
            .map(|i| VaryingDesc {
                vs_param_index: i,
                interp: VaryingInterp::Smooth,
            })
            .collect();
        pipe.ps_primitive_id = true;
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let mut expected_cntls: Vec<u32> = Vec::with_capacity(18);
        expected_cntls.push((SPI_PS_INPUT_CNTL_0 - CTX_BASE) / 4);
        expected_cntls.extend(0..16u32);
        expected_cntls.push((1 << 10) | (1 << 12));
        assert!(pkts.contains(&(0x69, &expected_cntls[..])));

        // 17 varyings must be rejected.
        let mut bad_pipe = base_pipeline();
        bad_pipe.vs_export_count = 16;
        bad_pipe.varyings = (0..17)
            .map(|i| VaryingDesc {
                vs_param_index: (i as u8) % 16,
                interp: VaryingInterp::Smooth,
            })
            .collect();
        let mut rp_bad = RenderPassBuilder::new();
        assert!(rp_bad
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&bad_pipe)
            .is_err());

        // checked_aligned_pitch_bytes returns None on u32 overflow.
        assert_eq!(ColorFormat::Rgba8Unorm.checked_aligned_pitch_bytes(64), Some(256));
        assert_eq!(ColorFormat::Rgba32F.checked_aligned_pitch_bytes(u32::MAX / 4), None);
        assert_eq!(ColorFormat::R8Unorm.checked_aligned_pitch_bytes(u32::MAX), None);
    }

    #[test]
    fn db_sw_64kb_2d_and_depth_only_rbplus_state() {
        // 1. Non-64KiB-aligned Z or stencil VA must be rejected.
        let mut bad_z = base_render_pass(64, 64);
        bad_z.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0100, // 256B aligned, not 64 KiB aligned
            z_write_va: 0x3000_0100,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 64,
            height: 64,
            format: DepthStencilFormat::D32Sfloat,
            sample_count: 1,
        });
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_z).is_err());

        let mut bad_s = base_render_pass(32, 32);
        bad_s.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: Some(0x3400_1000), // 4 KiB aligned, not 64 KiB aligned
            stencil_write_va: Some(0x3400_1000),
            width: 32,
            height: 32,
            format: DepthStencilFormat::D32SfloatS8Uint,
            sample_count: 1,
        });
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_s).is_err());

        // 2. Depth-only pass emits RB+ dummy COLOR_32 FLOAT MRT0 + SPI_SHADER_32_R + SX_RT_EXPORT_32_R + CB_DISABLE.
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 64,
            height: 64,
            color_attachments: Vec::new(),
            depth_stencil: Some(DepthStencilAttachment {
                z_read_va: 0x3000_0000,
                z_write_va: 0x3000_0000,
                stencil_read_va: None,
                stencil_write_va: None,
                width: 64,
                height: 64,
                format: DepthStencilFormat::D32Sfloat,
                sample_count: 1,
            }),
            sample_count: 1,
        })
        .unwrap()
        .set_pipeline(&base_pipeline())
        .unwrap()
        .draw(3, 1, 0, 0)
        .unwrap()
        .end_render_pass()
        .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(0x69, &[(CB_COLOR0_INFO - CTX_BASE) / 4, 4 | (7 << 8)][..])));
        assert!(pkts.contains(&(0x69, &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 1][..])));
        assert!(pkts.contains(&(0x69, &[(SX_PS_DOWNCONVERT - CTX_BASE) / 4, 1][..])));
        assert!(pkts.contains(&(0x69, &[(CB_COLOR_CONTROL - CTX_BASE) / 4, 0xcc << 16][..])));
        assert!(pkts.contains(&(
            0x69,
            &[(DB_Z_INFO - CTX_BASE) / 4, 3 | (DB_SW_MODE_64KB_2D << 4)][..]
        )));
    }

    #[test]
    fn render_pass_emits_db_eqaa_and_intra_pass_db_flush_before_stencil_reuse() {
        let mut p_write = base_pipeline();
        p_write.depth_stencil = DepthStencilState {
            stencil_test_enable: true,
            front: StencilFaceState {
                fail_op: StencilOp::Replace,
                pass_op: StencilOp::Replace,
                depth_fail_op: StencilOp::Replace,
                compare_op: CompareOp::Always,
                compare_mask: 0xff,
                write_mask: 0xff,
                reference: 1,
            },
            ..DepthStencilState::default()
        };
        let mut p_test = base_pipeline();
        p_test.depth_stencil = DepthStencilState {
            stencil_test_enable: true,
            front: StencilFaceState {
                fail_op: StencilOp::Keep,
                pass_op: StencilOp::Keep,
                depth_fail_op: StencilOp::Keep,
                compare_op: CompareOp::Equal,
                compare_mask: 0xff,
                write_mask: 0x00,
                reference: 1,
            },
            ..DepthStencilState::default()
        };

        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 64,
            height: 64,
            color_attachments: vec![ColorAttachment {
                va: 0x2000_0000,
                width: 64,
                height: 64,
                pitch_bytes: 256,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: Some(DepthStencilAttachment {
                z_read_va: 0x3000_0000,
                z_write_va: 0x3000_0000,
                stencil_read_va: Some(0x3010_0000),
                stencil_write_va: Some(0x3010_0000),
                width: 64,
                height: 64,
                format: DepthStencilFormat::D32SfloatS8Uint,
                sample_count: 1,
            }),
            sample_count: 1,
        })
        .unwrap()
        .set_pipeline(&p_write)
        .unwrap()
        .draw(6, 1, 0, 0)
        .unwrap()
        .set_pipeline(&p_test)
        .unwrap()
        .draw(6, 1, 6, 0)
        .unwrap()
        .end_render_pass()
        .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            0x69,
            &[(DB_EQAA - CTX_BASE) / 4, (1 << 16) | (1 << 20)][..]
        )));
        let draw0 = pkts
            .iter()
            .position(|(opc, _)| *opc == op::DRAW_INDEX_AUTO)
            .expect("first draw");
        let draw1 = pkts
            .iter()
            .rposition(|(opc, _)| *opc == op::DRAW_INDEX_AUTO)
            .expect("second draw");
        assert!(draw0 < draw1);
        let between = &pkts[draw0..draw1];
        assert!(between.contains(&(op::EVENT_WRITE, &[16 | (4 << 8)][..])));
        assert!(between.contains(&(op::EVENT_WRITE, &[42][..])));
    }

    #[test]
    fn render_pass_write_timestamp_works_inside_and_outside_pass() {
        let mut rp = RenderPassBuilder::new();
        rp.write_timestamp(0x1000_0000).unwrap();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .write_timestamp(0x1000_0008)
            .unwrap()
            .end_render_pass()
            .unwrap();
        rp.write_timestamp(0x1000_0010).unwrap();

        assert!(rp.write_timestamp(0).is_err());
        assert!(rp.write_timestamp(0x1000_0004).is_err());

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let ts_pkts: Vec<_> = pkts
            .iter()
            .filter(|(opc, _)| *opc == op::RELEASE_MEM)
            .collect();
        assert_eq!(ts_pkts.len(), 3);
        for (_, body) in &ts_pkts {
            assert_eq!(body.len(), 7);
            assert_eq!(body[0], 0x28 | (5 << 8));
            assert_eq!(body[1], 3 << 29);
            assert_eq!(&body[4..7], &[0, 0, 0]);
        }
        assert_eq!(ts_pkts[0].1[2], 0x1000_0000);
        assert_eq!(ts_pkts[1].1[2], 0x1000_0008);
        assert_eq!(ts_pkts[2].1[2], 0x1000_0010);
    }

    #[test]
    fn occlusion_queries_emit_gfx12_events_nest_cleanly_and_sum_with_wraparound() {
        assert_eq!(OCCLUSION_HALF_BYTES, 256);
        assert_eq!(OCCLUSION_SLOT_BYTES, 512);

        let mut rp = RenderPassBuilder::new();
        assert!(rp.begin_occlusion_query(0x3000_0000, true).is_err());
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap();

        assert!(rp.end_occlusion_query(0x3000_0000).is_err());
        assert!(rp.begin_occlusion_query(0, false).is_err());
        assert!(rp.begin_occlusion_query(0x3000_0080, false).is_err());
        assert!(rp
            .begin_occlusion_query(u64::MAX - 255, false)
            .is_err());

        rp.begin_occlusion_query(0x1_0000_1000, false)
            .unwrap()
            .begin_occlusion_query(0x1_0000_2000, true)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_occlusion_query(0x1_0000_2000)
            .unwrap()
            .end_occlusion_query(0x1_0000_1000)
            .unwrap();
        assert!(rp.end_occlusion_query(0x1_0000_1000).is_err());
        rp.end_render_pass().unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let expected_ctrl = (1 << 1) | (1 << 2) | (1 << 8) | (1 << 24) | (1 << 28);
        let db_ctrl_writes: Vec<u32> = pkts
            .iter()
            .filter_map(|(opc, body)| {
                if *opc == op::SET_CONTEXT_REG
                    && body.len() == 2
                    && body[0] == (DB_COUNT_CONTROL - CTX_BASE) / 4
                {
                    Some(body[1])
                } else {
                    None
                }
            })
            .collect();
        // begin_render_pass resets to 0, first begin enables, last end restores 0.
        assert_eq!(db_ctrl_writes, vec![0, expected_ctrl, 0]);

        let stat_cntl_events: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| {
                if *opc == op::EVENT_WRITE && body.len() == 3 && body[0] == (56 | (1 << 8)) {
                    Some(*body)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            stat_cntl_events,
            vec![&[56 | (1 << 8), (2 << 9) | (0xffffu32 << 11), 0][..]]
        );

        let zpass_events: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| {
                if *opc == op::EVENT_WRITE && body.len() == 3 && body[0] == (57 | (1 << 8)) {
                    Some(*body)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(zpass_events.len(), 4);
        assert_eq!(zpass_events[0], &[57 | (1 << 8), 0x0000_1000, 1][..]);
        assert_eq!(zpass_events[1], &[57 | (1 << 8), 0x0000_2000, 1][..]);
        assert_eq!(zpass_events[2], &[57 | (1 << 8), 0x0000_2008, 1][..]);
        assert_eq!(zpass_events[3], &[57 | (1 << 8), 0x0000_1008, 1][..]);

        // Test sum_occlusion_slot across 16 interleaved RBs + 63-bit wraparound + negative cases.
        assert_eq!(sum_occlusion_slot(&[0u8; 511]), None);
        assert_eq!(sum_occlusion_slot(&[0u8; 512]), None);

        let valid_bit = 1u64 << 63;
        let count_mask = valid_bit - 1;
        let mut slot = [0u8; 512];
        // Incomplete: begin valid, end missing.
        slot[0..8].copy_from_slice(&(valid_bit | 100).to_le_bytes());
        assert_eq!(sum_occlusion_slot(&slot), None);

        // Non-zero without valid bit must fail.
        slot[8..16].copy_from_slice(&200u64.to_le_bytes());
        assert_eq!(sum_occlusion_slot(&slot), None);

        // Populate all 16 RBs (interleaved +0/+8), including a 63-bit counter wraparound on RB 15.
        for rb in 0..15usize {
            let b = valid_bit | (1000 + rb as u64 * 10);
            let e = valid_bit | (1000 + rb as u64 * 10 + (rb as u64 + 1));
            slot[rb * 16..rb * 16 + 8].copy_from_slice(&b.to_le_bytes());
            slot[rb * 16 + 8..rb * 16 + 16].copy_from_slice(&e.to_le_bytes());
        }
        // RB 15 wraps from (count_mask - 5) to 9 -> delta = 15.
        slot[15 * 16..15 * 16 + 8].copy_from_slice(&(valid_bit | (count_mask - 5)).to_le_bytes());
        slot[15 * 16 + 8..15 * 16 + 16].copy_from_slice(&(valid_bit | 9).to_le_bytes());
        let expected_sum: u64 = (1..=15).sum::<u64>() + 15;
        assert_eq!(sum_occlusion_slot(&slot), Some(expected_sum));

        // Partial (harvested) GPU where only RB 0..4 are active and RB 4..16 are zero.
        let mut partial = [0u8; 512];
        for rb in 0..4usize {
            partial[rb * 16..rb * 16 + 8].copy_from_slice(&(valid_bit | 50).to_le_bytes());
            partial[rb * 16 + 8..rb * 16 + 16]
                .copy_from_slice(&(valid_bit | (50 + 7)).to_le_bytes());
        }
        assert_eq!(sum_occlusion_slot(&partial), Some(28));
    }

    #[test]
    fn draw_indirect_multi_and_draw_id_sgpr_encoding_and_bounds() {
        let mut rp = RenderPassBuilder::new();
        let mut desc = base_render_pass(128, 128);
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 128,
            height: 128,
            format: DepthStencilFormat::D32Sfloat,
            sample_count: 1,
        });
        rp.begin_render_pass(&desc).unwrap();

        // Reject out-of-range or overlapping vs_draw_index_sgpr_offset.
        let mut bad_pipe = base_pipeline();
        bad_pipe.vs_draw_index_sgpr_offset = Some(16);
        assert!(rp.set_pipeline(&bad_pipe).is_err());
        bad_pipe.vs_base_vertex_sgpr_offset = Some(4);
        bad_pipe.vs_draw_index_sgpr_offset = Some(4);
        assert!(rp.set_pipeline(&bad_pipe).is_err());
        bad_pipe.vs_draw_index_sgpr_offset = Some(5);
        assert!(rp.set_pipeline(&bad_pipe).is_err());

        // Consecutive 3-SGPR layout: [BaseVertex=4, BaseInstance=5, DrawIndex=6].
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);
        rp.set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 10, 20)
            .unwrap()
            .draw_indexed(0x4000_0000, IndexType::U32, 36, 36, 1, 30)
            .unwrap()
            .draw_indirect_count(0x5000_0000, 0x5000_1000, 8, 16)
            .unwrap()
            .draw_indexed_indirect_count(
                0x4000_0000,
                IndexType::U16,
                128,
                0x6000_0000,
                0x6000_1000,
                4,
                24,
            )
            .unwrap();

        // Zero max_draw_count succeeds cleanly as a no-op after validation.
        rp.draw_indirect_count(0x5000_0000, 0x5000_1000, 0, 16)
            .unwrap()
            .draw_indexed_indirect_count(
                0x4000_0000,
                IndexType::U32,
                64,
                0x6000_0000,
                0x6000_1000,
                0,
                20,
            )
            .unwrap();

        // Negative cases for indirect count draws.
        assert!(rp.draw_indirect_count(0, 0x5000_1000, 4, 16).is_err());
        assert!(rp.draw_indirect_count(0x5000_0002, 0x5000_1000, 4, 16).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0, 4, 16).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0x5000_1002, 4, 16).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0x5000_1000, 65_537, 16).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0x5000_1000, 1, 12).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0x5000_1000, 4, 18).is_err());
        assert!(rp.draw_indirect_count(0x5000_0000, 0x5000_1000, 4, 0x8000_0000).is_err());
        assert!(rp
            .draw_indexed_indirect_count(
                0x4000_0000,
                IndexType::U32,
                64,
                0x6000_0000,
                0x6000_1000,
                1,
                16,
            )
            .is_err());
        assert!(rp
            .draw_indexed_indirect_count(
                0x4000_0002,
                IndexType::U32,
                64,
                0x6000_0000,
                0x6000_1000,
                1,
                20,
            )
            .is_err());

        // Switching pipeline after indirect count draw must emit DB flush (mark_db_draw).
        let mut no_draw_id_pipe = base_pipeline();
        no_draw_id_pipe.vs_base_vertex_sgpr_offset = Some(2);
        rp.set_pipeline(&no_draw_id_pipe)
            .unwrap()
            .draw_indirect_count(0x7000_0000, 0x7000_1000, 2, 16)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let gs0_sh = (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4;
        // Direct draw writes [10, 20, 0] starting at GS_4.
        assert!(pkts.contains(&(op::SET_SH_REG, &[gs0_sh + 4, 10, 20, 0][..])));
        // Direct indexed draw writes [30, 0] starting at GS_5.
        assert!(pkts.contains(&(op::SET_SH_REG, &[gs0_sh + 5, 30, 0][..])));

        // DRAW_INDIRECT_MULTI with draw_id enabled.
        assert!(pkts.contains(&(
            op::DRAW_INDIRECT_MULTI,
            &[
                0,
                gs0_sh + 4,
                gs0_sh + 5,
                (gs0_sh + 6) | (1 << 30) | (1 << 31),
                8,
                0x5000_1000,
                0,
                16,
                2,
            ][..]
        )));
        // DRAW_INDEX_INDIRECT_MULTI with draw_id enabled.
        assert!(pkts.contains(&(
            op::DRAW_INDEX_INDIRECT_MULTI,
            &[
                0,
                gs0_sh + 4,
                gs0_sh + 5,
                (gs0_sh + 6) | (1 << 30) | (1 << 31),
                4,
                0x6000_1000,
                0,
                24,
                0,
            ][..]
        )));
        // DRAW_INDIRECT_MULTI without draw_id (COUNT_INDIRECT_ENABLE=1, DRAW_INDEX_ENABLE=0).
        assert!(pkts.contains(&(
            op::DRAW_INDIRECT_MULTI,
            &[
                0,
                gs0_sh + 2,
                gs0_sh + 3,
                1 << 30,
                2,
                0x7000_1000,
                0,
                16,
                2,
            ][..]
        )));
    }

    #[test]
    fn unclosed_occlusion_query_restores_db_count_control_on_end_render_pass() {
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .begin_occlusion_query(0x1_0000_1000, false)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();

        assert_eq!(rp.active_occlusion_queries, 0);

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let expected_ctrl = (1 << 1) | (1 << 2) | (1 << 8) | (1 << 24) | (1 << 28);
        let db_ctrl_writes: Vec<u32> = pkts
            .iter()
            .filter_map(|(opc, body)| {
                if *opc == op::SET_CONTEXT_REG
                    && body.len() == 2
                    && body[0] == (DB_COUNT_CONTROL - CTX_BASE) / 4
                {
                    Some(body[1])
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(db_ctrl_writes, vec![0, expected_ctrl, 0]);
    }

    #[test]
    fn msaa_4x_sw_64kb_2d_footprint_and_register_state_and_validation() {
        // 1. Verify SW_64KB_2D footprint math (color + depth/stencil) and overflow protection.
        assert_eq!(ColorFormat::Rgba8Unorm.sw_64kb_2d_msaa_bytes(64, 64, 1), Some(65_536));
        assert_eq!(ColorFormat::Rgba8Unorm.sw_64kb_2d_msaa_bytes(64, 64, 4), Some(65_536));
        assert_eq!(ColorFormat::Rgba8Unorm.sw_64kb_2d_msaa_bytes(65, 64, 4), Some(2 * 65_536));
        assert_eq!(ColorFormat::Rgba16F.sw_64kb_2d_msaa_bytes(64, 32, 4), Some(65_536));
        assert_eq!(ColorFormat::Rgba16F.sw_64kb_2d_msaa_bytes(64, 64, 4), Some(2 * 65_536));
        assert_eq!(ColorFormat::Rgba8Unorm.sw_64kb_2d_msaa_bytes(0, 64, 4), None);
        assert_eq!(ColorFormat::Rgba8Unorm.sw_64kb_2d_msaa_bytes(64, 64, 2), None);
        assert_eq!(ColorFormat::Rgba32F.sw_64kb_2d_msaa_bytes(u32::MAX, u32::MAX, 4), None);

        assert_eq!(DepthStencilFormat::D32Sfloat.sw_64kb_2d_msaa_z_bytes(64, 64, 4), Some(65_536));
        assert_eq!(DepthStencilFormat::D32Sfloat.sw_64kb_2d_msaa_z_bytes(65, 64, 4), Some(2 * 65_536));
        assert_eq!(DepthStencilFormat::D16Unorm.sw_64kb_2d_msaa_z_bytes(128, 64, 4), Some(65_536));
        assert_eq!(DepthStencilFormat::D16Unorm.sw_64kb_2d_msaa_z_bytes(128, 65, 4), Some(2 * 65_536));
        assert_eq!(DepthStencilFormat::sw_64kb_2d_msaa_stencil_bytes(128, 128, 4), Some(65_536));
        assert_eq!(DepthStencilFormat::D32Sfloat.sw_64kb_2d_msaa_z_bytes(64, 64, 2), None);
        assert_eq!(DepthStencilFormat::D32Sfloat.sw_64kb_2d_msaa_z_bytes(u32::MAX, u32::MAX, 4), None);

        // 2. Verify packed Vulkan 4x sample locations [(-2,-6), (6,-2), (-6,2), (2,6)].
        assert_eq!(SAMPLE_LOCS_4X_PACKED, 0x622a_e6ae);

        // 3. Emit full 4x MSAA render pass with RGBA8 color + D32Sfloat depth and check registers + 1x restore.
        let desc = RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 128,
            height: 96,
            color_attachments: vec![ColorAttachment {
                va: 0x2000_0000,
                width: 128,
                height: 96,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 4,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: Some(DepthStencilAttachment {
                z_read_va: 0x3000_0000,
                z_write_va: 0x3000_0000,
                stencil_read_va: None,
                stencil_write_va: None,
                width: 128,
                height: 96,
                format: DepthStencilFormat::D32Sfloat,
                sample_count: 4,
            }),
            sample_count: 4,
        };
        let pipe = GraphicsState {
            sample_count: 4,
            ..base_pipeline()
        };
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);

        // CB_COLOR0_ATTRIB = 2 (NUM_FRAGMENTS = log2(4) = 2), ATTRIB2 = (95 | 127<<16), ATTRIB3 = SW_64KB_2D (3<<15) | RESOURCE_TYPE=1 (1<<24).
        assert!(pkts.contains(&(0x69, &[(CB_COLOR0_ATTRIB - CTX_BASE) / 4, 2][..])));
        assert!(pkts.contains(&(0x69, &[(CB_COLOR0_ATTRIB2 - CTX_BASE) / 4, 95 | (127 << 16)][..])));
        assert!(pkts.contains(&(
            0x69,
            &[(CB_COLOR0_ATTRIB3 - CTX_BASE) / 4, (DB_SW_MODE_64KB_2D << 15) | (1 << 24)][..]
        )));
        // DB_Z_INFO: Z_32_FLOAT (3) | NUM_SAMPLES=2 (2<<2) | SW_64KB_2D (3<<4).
        assert!(pkts.contains(&(
            0x69,
            &[(DB_Z_INFO - CTX_BASE) / 4, 3 | (2 << 2) | (DB_SW_MODE_64KB_2D << 4)][..]
        )));
        // DB_EQAA: MASK_EXPORT_NUM_SAMPLES(2) | ALPHA_TO_MASK_NUM_SAMPLES(2) | HIGH_QUALITY_INTERSECTIONS(1) | STATIC_ANCHOR_ASSOCIATIONS(1).
        let expected_eqaa_4x = (2 << 8) | (2 << 12) | (1 << 16) | (1 << 20);
        assert!(pkts.contains(&(0x69, &[(DB_EQAA - CTX_BASE) / 4, expected_eqaa_4x][..])));
        // PA_SC_AA_CONFIG: MSAA_NUM_SAMPLES(2) | MSAA_EXPOSED_SAMPLES(2).
        assert!(pkts.contains(&(0x69, &[(PA_SC_AA_CONFIG - CTX_BASE) / 4, 2 | (2 << 20)][..])));
        // PA_SC_MODE_CNTL_0: MSAA_ENABLE(1) | VPORT_SCISSOR_ENABLE(1) | ALTERNATE_RBS_PER_TILE(1).
        assert!(pkts.contains(&(0x69, &[(PA_SC_MODE_CNTL_0 - CTX_BASE) / 4, 1 | (1 << 1) | (1 << 5)][..])));
        // PA_SC_SAMPLE_PROPERTIES: MAX_SAMPLE_DIST = 6.
        assert!(pkts.contains(&(0x69, &[(PA_SC_SAMPLE_PROPERTIES - CTX_BASE) / 4, 6][..])));
        // PA_SC_CENTROID_PRIORITY_{0,1} = 0x3210_3210.
        assert!(pkts.contains(&(
            0x69,
            &[(PA_SC_CENTROID_PRIORITY_0 - CTX_BASE) / 4, 0x3210_3210, 0x3210_3210][..]
        )));
        // PA_SC_AA_SAMPLE_LOCS_PIXEL_{X0Y0,X1Y0,X0Y1,X1Y1}_0 = 0x622a_e6ae.
        for reg in [
            PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y0_0,
            PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y0_0,
            PA_SC_AA_SAMPLE_LOCS_PIXEL_X0Y1_0,
            PA_SC_AA_SAMPLE_LOCS_PIXEL_X1Y1_0,
        ] {
            assert!(pkts.contains(&(0x69, &[(reg - CTX_BASE) / 4, 0x622a_e6ae][..])));
        }

        // Verify end_render_pass restores clean 1x defaults after 4x MSAA.
        let draw_pos = pkts
            .iter()
            .position(|(opc, _)| *opc == op::DRAW_INDEX_AUTO)
            .unwrap();
        let tail = &pkts[draw_pos + 1..];
        assert!(tail.contains(&(0x69, &[(PA_SC_AA_CONFIG - CTX_BASE) / 4, 0][..])));
        assert!(tail.contains(&(0x69, &[(PA_SC_MODE_CNTL_0 - CTX_BASE) / 4, (1 << 1) | (1 << 5)][..])));
        assert!(tail.contains(&(0x69, &[(PA_SC_SAMPLE_PROPERTIES - CTX_BASE) / 4, 0][..])));
        assert!(tail.contains(&(0x69, &[(DB_EQAA - CTX_BASE) / 4, (1 << 16) | (1 << 20)][..])));

        // 4. Reject invalid sample counts, linear pitch on 4x, unaligned VA, and mismatches.
        let mut bad_pass_samples = desc.clone();
        bad_pass_samples.sample_count = 2;
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_pass_samples).is_err());

        let mut bad_color_mismatch = desc.clone();
        bad_color_mismatch.color_attachments[0].sample_count = 1;
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_color_mismatch).is_err());

        let mut bad_linear_pitch = desc.clone();
        bad_linear_pitch.color_attachments[0].pitch_bytes = 512;
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_linear_pitch).is_err());

        let mut bad_unaligned_va = desc.clone();
        bad_unaligned_va.color_attachments[0].va = 0x2000_0100;
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_unaligned_va).is_err());

        let mut bad_ds_mismatch = desc.clone();
        bad_ds_mismatch.depth_stencil.as_mut().unwrap().sample_count = 1;
        assert!(RenderPassBuilder::new().begin_render_pass(&bad_ds_mismatch).is_err());

        let mut rp_mismatch = RenderPassBuilder::new();
        rp_mismatch.begin_render_pass(&desc).unwrap();
        assert!(rp_mismatch.set_pipeline(&base_pipeline()).is_err()); // 1x pipeline on 4x pass
        assert!(rp_mismatch
            .set_pipeline(&GraphicsState {
                sample_count: 8,
                ..base_pipeline()
            })
            .is_err());
    }

    #[test]
    fn set_blend_constants_emits_cb_blend_regs_and_rejects_invalid() {
        assert_eq!(CB_BLEND_GREEN, CB_BLEND_RED + 4);
        assert_eq!(CB_BLEND_BLUE, CB_BLEND_RED + 8);
        assert_eq!(CB_BLEND_ALPHA, CB_BLEND_RED + 12);

        let mut rp = RenderPassBuilder::new();
        assert!(rp.set_blend_constants([0.1, 0.2, 0.3, 0.4]).is_err());

        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap();

        assert!(rp.set_blend_constants([f32::NAN, 0.0, 0.0, 1.0]).is_err());
        assert!(rp
            .set_blend_constants([0.0, f32::INFINITY, 0.0, 1.0])
            .is_err());
        assert!(rp
            .set_blend_constants([0.0, 0.0, f32::NEG_INFINITY, 1.0])
            .is_err());

        let constants = [0.25_f32, 0.5, 0.75, 1.0];
        rp.set_blend_constants(constants)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();

        assert!(rp.set_blend_constants(constants).is_err());

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (CB_BLEND_RED - CTX_BASE) / 4,
                constants[0].to_bits(),
                constants[1].to_bits(),
                constants[2].to_bits(),
                constants[3].to_bits(),
            ][..]
        )));
    }

    #[test]
    fn logic_op_rop3_encodings_and_cb_color_control() {
        let cases = [
            (0u32, LogicOp::Clear, 0x00u32),
            (1, LogicOp::And, 0x88),
            (2, LogicOp::AndReverse, 0x44),
            (3, LogicOp::Copy, 0xcc),
            (4, LogicOp::AndInverted, 0x22),
            (5, LogicOp::NoOp, 0xaa),
            (6, LogicOp::Xor, 0x66),
            (7, LogicOp::Or, 0xee),
            (8, LogicOp::Nor, 0x11),
            (9, LogicOp::Equivalent, 0x99),
            (10, LogicOp::Invert, 0x55),
            (11, LogicOp::OrReverse, 0xdd),
            (12, LogicOp::CopyInverted, 0x33),
            (13, LogicOp::OrInverted, 0xbb),
            (14, LogicOp::Nand, 0x77),
            (15, LogicOp::Set, 0xff),
        ];
        assert_eq!(LogicOp::from_vk(16), None);
        assert_eq!(LogicOp::default(), LogicOp::Copy);
        assert!(!GraphicsPipelineState::default().logic_op_enable);
        assert_eq!(GraphicsPipelineState::default().logic_op, LogicOp::Copy);

        for (vk, op_val, expected_rop3) in cases {
            assert_eq!(LogicOp::from_vk(vk), Some(op_val));
            assert_eq!(op_val.rop3(), expected_rop3);

            let mut pipe = base_pipeline();
            pipe.logic_op_enable = true;
            pipe.logic_op = op_val;
            pipe.blend_attachments = vec![BlendAttachmentState {
                blend_enable: true,
                src_color_blend_factor: BlendFactor::SrcAlpha,
                dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
                ..Default::default()
            }];

            let mut rp = RenderPassBuilder::new();
            rp.begin_render_pass(&base_render_pass(64, 64))
                .unwrap()
                .set_pipeline(&pipe)
                .unwrap()
                .draw(3, 1, 0, 0)
                .unwrap()
                .end_render_pass()
                .unwrap();
            let dw = rp.into_dwords().unwrap();
            let pkts = packets(&dw);
            assert!(pkts.contains(&(
                op::SET_CONTEXT_REG,
                &[
                    (CB_COLOR_CONTROL - CTX_BASE) / 4,
                    1 | (1 << 4) | (expected_rop3 << 16)
                ][..]
            )));
            assert!(pkts.contains(&(
                op::SET_CONTEXT_REG,
                &[(CB_BLEND0_CONTROL - CTX_BASE) / 4, 0][..]
            )));
            assert!(pkts.iter().any(|(opc, body)| {
                *opc == op::SET_SH_REG
                    && body.len() == 2
                    && body[0] == (SPI_SHADER_PGM_RSRC2_GS - SH_BASE) / 4
                    && ((body[1] >> 16) & 0x3) == 1
            }));
        }

        // logic_op_enable == false preserves ROP3_COPY (0xcc) even when logic_op != Copy.
        let mut disabled_pipe = base_pipeline();
        disabled_pipe.logic_op_enable = false;
        disabled_pipe.logic_op = LogicOp::Xor;
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&disabled_pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR_CONTROL - CTX_BASE) / 4, (1 << 4) | (0xcc << 16)][..]
        )));
        assert!(pkts.iter().any(|(opc, body)| {
            *opc == op::SET_SH_REG
                && body.len() == 2
                && body[0] == (SPI_SHADER_PGM_RSRC2_GS - SH_BASE) / 4
                && ((body[1] >> 16) & 0x3) == 1
        }));
    }

    #[test]
    fn draw_indirect_and_indexed_indirect_multi_stride_and_first_instance() {
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);

        rp.begin_render_pass(&base_render_pass(128, 128))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap();

        // draw_count == 0 is a no-op; draw_count == 1 ignores stride.
        rp.draw_indirect(0x5000_0000, 0, 0)
            .unwrap()
            .draw_indirect(0x5000_0000, 1, 0)
            .unwrap()
            .draw_indirect(0x5000_0000, 3, 20)
            .unwrap()
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x6000_0000, 1, 0)
            .unwrap()
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x6000_0000, 3, 24)
            .unwrap();

        // Reject invalid multi-draw strides (< min or unaligned).
        assert!(rp.draw_indirect(0x5000_0000, 3, 12).is_err());
        assert!(rp.draw_indirect(0x5000_0000, 3, 18).is_err());
        assert!(rp
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x6000_0000, 3, 16)
            .is_err());
        assert!(rp
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 64, 0x6000_0000, 3, 22)
            .is_err());

        rp.end_render_pass().unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let gs0_sh = (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4;
        let base_vtx_reg = gs0_sh + 4;
        let base_inst_reg = gs0_sh + 5;
        let draw_id_reg = gs0_sh + 6;

        let indirect_pkts: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| (*opc == op::DRAW_INDIRECT).then_some(*body))
            .collect();
        // 1 from draw_count=1 + 3 from draw_count=3
        assert_eq!(indirect_pkts.len(), 4);
        assert_eq!(indirect_pkts[0], &[0, base_vtx_reg, base_inst_reg, 2][..]);
        assert_eq!(indirect_pkts[1], &[0, base_vtx_reg, base_inst_reg, 2][..]);
        assert_eq!(indirect_pkts[2], &[20, base_vtx_reg, base_inst_reg, 2][..]);
        assert_eq!(indirect_pkts[3], &[40, base_vtx_reg, base_inst_reg, 2][..]);

        let indexed_indirect_pkts: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| (*opc == op::DRAW_INDEX_INDIRECT).then_some(*body))
            .collect();
        assert_eq!(indexed_indirect_pkts.len(), 4);
        assert_eq!(
            indexed_indirect_pkts[0],
            &[0, base_vtx_reg, base_inst_reg, 0][..]
        );
        assert_eq!(
            indexed_indirect_pkts[1],
            &[0, base_vtx_reg, base_inst_reg, 0][..]
        );
        assert_eq!(
            indexed_indirect_pkts[2],
            &[24, base_vtx_reg, base_inst_reg, 0][..]
        );
        assert_eq!(
            indexed_indirect_pkts[3],
            &[48, base_vtx_reg, base_inst_reg, 0][..]
        );

        assert!(pkts.contains(&(op::SET_SH_REG, &[draw_id_reg, 0][..])));
        assert!(pkts.contains(&(op::SET_SH_REG, &[draw_id_reg, 1][..])));
        assert!(pkts.contains(&(op::SET_SH_REG, &[draw_id_reg, 2][..])));
    }

    #[test]
    fn extended_color_format_encodings_and_render_pass_emission() {
        let cases = [
            // (ColorFormat, bpp, expected_cb_color_info, expected_spi_shader_col_format)
            (ColorFormat::R8Snorm, 1u32, 1u32 | (1 << 8) | (1 << 15) | (1 << 17), 9u32),
            (ColorFormat::R8Uint, 1, 1 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::R8Sint, 1, 1 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rg8Snorm, 2, 3 | (1 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rg8Uint, 2, 3 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rg8Sint, 2, 3 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rgba8Snorm, 4, 10 | (1 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rgba8Uint, 4, 10 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rgba8Sint, 4, 10 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::R16Unorm, 2, 2 | (0 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::R16Snorm, 2, 2 | (1 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::R16Uint, 2, 2 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::R16Sint, 2, 2 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::R16Sfloat, 2, 2 | (7 << 8) | (1 << 17), 9),
            (ColorFormat::Rg16Unorm, 4, 5 | (0 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rg16Snorm, 4, 5 | (1 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rg16Uint, 4, 5 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rg16Sint, 4, 5 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rg16Sfloat, 4, 5 | (7 << 8) | (1 << 17), 9),
            (ColorFormat::Rgba16Unorm, 8, 12 | (0 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rgba16Snorm, 8, 12 | (1 << 8) | (1 << 15) | (1 << 17), 9),
            (ColorFormat::Rgba16Uint, 8, 12 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rgba16Sint, 8, 12 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::R32Uint, 4, 4 | (4 << 8) | (1 << 16) | (1 << 17), 1),
            (ColorFormat::R32Sint, 4, 4 | (5 << 8) | (1 << 16) | (1 << 17), 1),
            (ColorFormat::R32Sfloat, 4, 4 | (7 << 8) | (1 << 17), 1),
            (ColorFormat::Rg32Uint, 8, 11 | (4 << 8) | (1 << 16) | (1 << 17), 2),
            (ColorFormat::Rg32Sint, 8, 11 | (5 << 8) | (1 << 16) | (1 << 17), 2),
            (ColorFormat::Rg32Sfloat, 8, 11 | (7 << 8) | (1 << 17), 2),
            (ColorFormat::Rgba32Uint, 16, 14 | (4 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::Rgba32Sint, 16, 14 | (5 << 8) | (1 << 16) | (1 << 17), 9),
            (ColorFormat::B10G11R11Ufloat, 4, 6 | (7 << 8) | (1 << 17), 9),
            (ColorFormat::R5G6B5Unorm, 2, 16 | (0 << 8) | (2 << 11) | (1 << 15) | (1 << 17), 9),
        ];

        for (fmt, bpp, expected_info, expected_spi) in cases {
            assert_eq!(fmt.bytes_per_pixel(), bpp);
            assert_eq!(fmt.cb_color_info(), expected_info);
            assert_eq!(fmt.spi_shader_col_format(), expected_spi);
            assert_eq!(
                fmt.checked_aligned_pitch_bytes(64),
                Some((64 * bpp).next_multiple_of(256))
            );

            let mut desc = base_render_pass(64, 64);
            desc.color_attachments[0].format = fmt;
            let mut rp = RenderPassBuilder::new();
            rp.begin_render_pass(&desc)
                .unwrap()
                .set_pipeline(&base_pipeline())
                .unwrap()
                .draw(3, 1, 0, 0)
                .unwrap()
                .end_render_pass()
                .unwrap();
            let dw = rp.into_dwords().unwrap();
            let pkts = packets(&dw);
            assert!(pkts.contains(&(
                op::SET_CONTEXT_REG,
                &[(CB_COLOR0_INFO - CTX_BASE) / 4, expected_info][..]
            )));
            assert!(pkts.contains(&(
                op::SET_CONTEXT_REG,
                &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, expected_spi][..]
            )));
        }
    }

    #[test]
    fn multiview_set_view_index_validation_and_sgpr_updates() {
        // Default offsets are None.
        let def = GraphicsPipelineState::default();
        assert_eq!(def.vs_view_index_sgpr_offset, None);
        assert_eq!(def.ps_view_index_sgpr_offset, None);

        // Reject set_view_index outside render pass or before set_pipeline.
        let mut rp_bad = RenderPassBuilder::new();
        assert!(rp_bad.set_view_index(0).is_err());
        rp_bad.begin_render_pass(&base_render_pass(64, 64)).unwrap();
        assert!(rp_bad.set_view_index(0).is_err());

        // Reject out-of-range and overlapping ViewIndex SGPR offsets in set_pipeline.
        let mut bad_vs_range = base_pipeline();
        bad_vs_range.vs_view_index_sgpr_offset = Some(16);
        assert!(rp_bad.set_pipeline(&bad_vs_range).is_err());

        let mut bad_ps_range = base_pipeline();
        bad_ps_range.ps_view_index_sgpr_offset = Some(16);
        assert!(rp_bad.set_pipeline(&bad_ps_range).is_err());

        for overlap in [4u8, 5u8] {
            let mut bad_base_overlap = base_pipeline();
            bad_base_overlap.vs_base_vertex_sgpr_offset = Some(4);
            bad_base_overlap.vs_view_index_sgpr_offset = Some(overlap);
            assert!(rp_bad.set_pipeline(&bad_base_overlap).is_err());
        }

        let mut bad_draw_overlap = base_pipeline();
        bad_draw_overlap.vs_base_vertex_sgpr_offset = Some(4);
        bad_draw_overlap.vs_draw_index_sgpr_offset = Some(6);
        bad_draw_overlap.vs_view_index_sgpr_offset = Some(6);
        assert!(rp_bad.set_pipeline(&bad_draw_overlap).is_err());

        // Valid VS + PS ViewIndex SGPRs emit both SPI_SHADER_USER_DATA_GS_{off} and _PS_{off}.
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);
        pipe.vs_view_index_sgpr_offset = Some(7);
        pipe.ps_view_index_sgpr_offset = Some(3);

        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .set_view_index(2)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .set_view_index(5)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();

        // Reject set_view_index after end_render_pass.
        assert!(rp.set_view_index(0).is_err());

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let gs7_sh = (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4 + 7;
        let ps3_sh = (SPI_SHADER_USER_DATA_PS_0 - SH_BASE) / 4 + 3;
        assert!(pkts.contains(&(op::SET_SH_REG, &[gs7_sh, 2][..])));
        assert!(pkts.contains(&(op::SET_SH_REG, &[ps3_sh, 2][..])));
        assert!(pkts.contains(&(op::SET_SH_REG, &[gs7_sh, 5][..])));
        assert!(pkts.contains(&(op::SET_SH_REG, &[ps3_sh, 5][..])));
    }

    #[test]
    fn integer_color_formats_set_blend_bypass_and_suppress_blend_control() {
        let int_formats = [
            ColorFormat::R8Uint,
            ColorFormat::R8Sint,
            ColorFormat::Rg8Uint,
            ColorFormat::Rg8Sint,
            ColorFormat::Rgba8Uint,
            ColorFormat::Rgba8Sint,
            ColorFormat::R16Uint,
            ColorFormat::R16Sint,
            ColorFormat::Rg16Uint,
            ColorFormat::Rg16Sint,
            ColorFormat::Rgba16Uint,
            ColorFormat::Rgba16Sint,
            ColorFormat::R32Uint,
            ColorFormat::R32Sint,
            ColorFormat::Rg32Uint,
            ColorFormat::Rg32Sint,
            ColorFormat::Rgba32Uint,
            ColorFormat::Rgba32Sint,
        ];
        for fmt in int_formats {
            assert!(fmt.is_integer());
            assert_ne!(fmt.cb_color_info() & (1 << 16), 0);
        }
        for non_int in [
            ColorFormat::Rgba8Unorm,
            ColorFormat::Rgba16F,
            ColorFormat::R32Sfloat,
            ColorFormat::Rg32Sfloat,
            ColorFormat::Rgba32F,
            ColorFormat::B10G11R11Ufloat,
            ColorFormat::R5G6B5Unorm,
        ] {
            assert!(!non_int.is_integer());
            assert_eq!(non_int.cb_color_info() & (1 << 16), 0);
        }

        // Mixed attachments: MRT0 is integer (Rgba8Uint), MRT1 is float (Rgba8Unorm).
        // Even with blend_enable = true on both, MRT0 gets CB_BLEND0_CONTROL = 0 + BLEND_BYPASS,
        // while MRT1 still gets blending enabled.
        let mut desc = base_render_pass(64, 64);
        desc.color_attachments = vec![
            ColorAttachment {
                va: 0x2000_0000,
                width: 64,
                height: 64,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Uint,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
            ColorAttachment {
                va: 0x2100_0000,
                width: 64,
                height: 64,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            },
        ];
        let mut pipe = base_pipeline();
        pipe.blend_attachments = vec![
            BlendAttachmentState {
                blend_enable: true,
                ..Default::default()
            },
            BlendAttachmentState {
                blend_enable: true,
                src_color_blend_factor: BlendFactor::SrcAlpha,
                dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
                color_blend_op: BlendOp::Add,
                src_alpha_blend_factor: BlendFactor::One,
                dst_alpha_blend_factor: BlendFactor::Zero,
                alpha_blend_op: BlendOp::Add,
                color_write_mask: 0xf,
            },
        ];

        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR0_INFO - CTX_BASE) / 4, ColorFormat::Rgba8Uint.cb_color_info()][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_BLEND0_CONTROL - CTX_BASE) / 4, 0][..]
        )));
        let expected_blend1 = (BlendFactor::SrcAlpha as u32)
            | ((BlendOp::Add as u32) << 5)
            | ((BlendFactor::OneMinusSrcAlpha as u32) << 8)
            | ((BlendFactor::One as u32) << 16)
            | ((BlendOp::Add as u32) << 21)
            | ((BlendFactor::Zero as u32) << 24)
            | (1 << 29)
            | (1 << 30);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_BLEND1_CONTROL - CTX_BASE) / 4, expected_blend1][..]
        )));
    }

    #[test]
    fn set_pipeline_fp16_export_emits_spi_and_sx_downconvert_and_validates() {
        // Single RGBA8 target with ps_fp16_export_mask = 1 -> SPI=0x4, DOWNCONVERT=0x5, EPSILON=0x6.
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.ps_fp16_export_mask = 1;
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(0x69, &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 0x4][..])));
        assert!(pkts.contains(&(0x69, &[(SX_PS_DOWNCONVERT - CTX_BASE) / 4, 0x5][..])));
        assert!(pkts.contains(&(0x69, &[(SX_BLEND_OPT_EPSILON - CTX_BASE) / 4, 0x6][..])));

        // Mixed MRT: MRT0 = Rgba8Unorm (FP16), MRT1 = Rgba32F (32_ABGR).
        let mut mrt_desc = base_render_pass(64, 64);
        mrt_desc.color_attachments.push(ColorAttachment {
            va: 0x3000_0000,
            width: 64,
            height: 64,
            pitch_bytes: 0,
            format: ColorFormat::Rgba32F,
            sample_count: 1,
            tiled_64kb: false,
            dcc: false,
            mip_level: 0,
            mip_levels: 1,
            layer: 0,
            layers: 1,
        });
        let mut rp_mrt = RenderPassBuilder::new();
        rp_mrt
            .begin_render_pass(&mrt_desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_mrt = rp_mrt.into_dwords().unwrap();
        let pkts_mrt = packets(&dw_mrt);
        assert!(pkts_mrt.contains(&(0x69, &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 0x94][..])));
        assert!(pkts_mrt.contains(&(0x69, &[(SX_PS_DOWNCONVERT - CTX_BASE) / 4, 0x05][..])));
        assert!(pkts_mrt.contains(&(0x69, &[(SX_BLEND_OPT_EPSILON - CTX_BASE) / 4, 0x06][..])));

        // Reject ps_fp16_export_mask for Rgba32F, Rgba8Uint, and depth-only passes.
        for fmt in [ColorFormat::Rgba32F, ColorFormat::Rgba8Uint] {
            let mut bad_desc = base_render_pass(64, 64);
            bad_desc.color_attachments[0].format = fmt;
            let mut rp_bad = RenderPassBuilder::new();
            rp_bad.begin_render_pass(&bad_desc).unwrap();
            assert!(rp_bad.set_pipeline(&pipe).is_err(), "expected err for {fmt:?}");
        }
        let mut rp_depth = RenderPassBuilder::new();
        rp_depth
            .begin_render_pass(&RenderPassDesc {
                rings_va: 0x1800_0000,
                width: 64,
                height: 64,
                color_attachments: vec![],
                depth_stencil: Some(DepthStencilAttachment {
                    z_read_va: 0x2000_0000,
                    z_write_va: 0x2000_0000,
                    stencil_read_va: None,
                    stencil_write_va: None,
                    width: 64,
                    height: 64,
                    format: DepthStencilFormat::D32Sfloat,
                    sample_count: 1,
                }),
                sample_count: 1,
            })
            .unwrap();
        assert!(rp_depth.set_pipeline(&pipe).is_err());
    }

    #[test]
    fn tiled_1x_color_and_gfx_dma_fill_pre_clear_emit_64kb_2d() {
        let mut rp = RenderPassBuilder::new();
        rp.write_timestamp(0x1900_0000).unwrap();
        rp.dma_fill(0x2000_0000, 512 * 512 * 4, 0xff20_1810).unwrap();
        rp.begin_render_pass(&RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 512,
            height: 512,
            color_attachments: vec![ColorAttachment {
                va: 0x2000_0000,
                width: 512,
                height: 512,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: true,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: None,
            sample_count: 1,
        })
        .unwrap()
        .set_pipeline(&base_pipeline())
        .unwrap()
        .draw(3, 1, 0, 0)
        .unwrap()
        .end_render_pass()
        .unwrap()
        .write_timestamp(0x1900_0008)
        .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.iter().any(|(opcode, _)| *opcode == op::DMA_DATA));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR0_ATTRIB3 - CTX_BASE) / 4, (DB_SW_MODE_64KB_2D << 15) | (1 << 24)][..]
        )));
    }

    #[test]
    fn ps_wave64_and_sched_tune_program_verified_gfx12_bits() {
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.ps_vgprs = 9;
        pipe.ps_wave32 = false;
        pipe.ps_sched_tune = true;
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        // PS_W32_EN (bit 15) must be clear when ps_wave32 is false.
        assert!(pkts.contains(&(0x69, &[(SPI_PS_IN_CONTROL - CTX_BASE) / 4, 0][..])));
        // Wave64 VGPR granule = 4 => 9 VGPRs -> (9 + 3)/4 - 1 = 2; FWD_PROGRESS bit 26 set; bit 29 (FP16_OVFL) clear.
        let rsrc1_ps = pkts
            .iter()
            .filter(|(opcode, _)| *opcode == op::SET_SH_REG)
            .filter_map(|(_, payload)| {
                let off = (SPI_SHADER_PGM_RSRC1_PS - SH_BASE) / 4;
                (payload.first() == Some(&off)).then(|| payload[1])
            })
            .last()
            .expect("SPI_SHADER_PGM_RSRC1_PS");
        assert_eq!(rsrc1_ps & 0x3f, 2);
        assert_ne!(rsrc1_ps & (1 << 26), 0);
        assert_eq!(rsrc1_ps & (1 << 29), 0);
        assert!(pkts.contains(&(
            op::SET_SH_REG,
            &[
                (SPI_SHADER_PGM_RSRC4_PS - SH_BASE) / 4,
                0x3ff | (1 << 10) | (16 << 16),
            ][..]
        )));
        let rsrc1_gs = pkts
            .iter()
            .filter(|(opcode, _)| *opcode == op::SET_SH_REG)
            .filter_map(|(_, payload)| {
                let off = (SPI_SHADER_PGM_RSRC1_GS - SH_BASE) / 4;
                (payload.first() == Some(&off)).then(|| payload[1])
            })
            .last()
            .expect("SPI_SHADER_PGM_RSRC1_GS");
        assert_ne!(rsrc1_gs & (1 << 26), 0); // FWD_PROGRESS
        assert_ne!(rsrc1_gs & (1 << 27), 0); // WGP_MODE
    }

    #[test]
    fn depthless_end_render_pass_skips_db_flush_and_deferred_flush_orders_after_timestamp() {
        let mut depthless = RenderPassBuilder::new();
        depthless
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass_deferred_flush()
            .unwrap()
            .write_timestamp(0x1900_0008)
            .unwrap();
        let dw = depthless.into_dwords().unwrap();
        let pkts = packets(&dw);
        // Depthless pass must not emit DB_CACHE_FLUSH_AND_INV (EVENT_WRITE 42).
        assert!(!pkts.iter().any(|(opcode, p)| *opcode == op::EVENT_WRITE && p.first() == Some(&42)));
        // Deferred flush places CACHE_FLUSH_AND_INV_EVENT (22) AFTER trailing RELEASE_MEM timestamp.
        let rel_pos = pkts
            .iter()
            .rposition(|(opcode, _)| *opcode == op::RELEASE_MEM)
            .expect("RELEASE_MEM timestamp");
        let flush_pos = pkts
            .iter()
            .rposition(|(opcode, p)| *opcode == op::EVENT_WRITE && p.first() == Some(&22))
            .expect("CACHE_FLUSH_AND_INV_EVENT");
        let acq_pos = pkts
            .iter()
            .rposition(|(opcode, _)| *opcode == op::ACQUIRE_MEM)
            .expect("ACQUIRE_MEM");
        assert!(rel_pos < flush_pos && flush_pos < acq_pos);

        // Depth-bearing pass must still emit DB_CACHE_FLUSH_AND_INV (42).
        let mut with_depth_desc = base_render_pass(64, 64);
        with_depth_desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x2200_0000,
            z_write_va: 0x2200_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 64,
            height: 64,
            format: DepthStencilFormat::D32Sfloat,
            sample_count: 1,
        });
        let mut with_depth = RenderPassBuilder::new();
        with_depth
            .begin_render_pass(&with_depth_desc)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let depth_dw = with_depth.into_dwords().unwrap();
        let depth_pkts = packets(&depth_dw);
        assert!(depth_pkts
            .iter()
            .any(|(opcode, p)| *opcode == op::EVENT_WRITE && p.first() == Some(&42)));
    }

    #[test]
    fn rast_tune_binning_toggle_and_preamble_hoist_emit_expected_packets() {
        let mut rp = RenderPassBuilder::new();
        rp.set_rast_tune(true)
            .set_binning_enabled(false)
            .emit_preamble_and_rings(0x1800_0000)
            .unwrap()
            .write_timestamp(0x1900_0000)
            .unwrap()
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let ctx_pos = pkts
            .iter()
            .position(|(opcode, _)| *opcode == op::CONTEXT_CONTROL)
            .expect("CONTEXT_CONTROL");
        let ts_pos = pkts
            .iter()
            .position(|(opcode, _)| *opcode == op::RELEASE_MEM)
            .expect("leading RELEASE_MEM");
        assert!(ctx_pos < ts_pos, "preamble must precede leading timestamp");
        // No duplicate CONTEXT_CONTROL after leading timestamp.
        assert_eq!(
            pkts.iter()
                .filter(|(opcode, _)| *opcode == op::CONTEXT_CONTROL)
                .count(),
            1
        );
        let expected_sc_mode_cntl_1 =
            (1 << 2) | (1 << 3) | (2 << 4) | (1 << 7) | (1 << 8) | (1 << 17) | (1 << 25) | (1 << 26);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_MODE_CNTL_1 - CTX_BASE) / 4, expected_sc_mode_cntl_1][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_BINNER_CNTL_0 - CTX_BASE) / 4,
                3 | (3 << 4) | (3 << 7) | (1 << 18) | (63 << 19) | (1 << 27) | (1 << 28),
            ][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(DB_Z_INFO - CTX_BASE) / 4, 0][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(DB_RENDER_OVERRIDE - CTX_BASE) / 4, 0][..]
        )));
    }

    #[test]
    fn bin_size_extend_and_depth_override_emit_expected_packets() {
        let mut desc = base_render_pass(64, 64);
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            width: 64,
            height: 64,
            format: DepthStencilFormat::D32Sfloat,
            sample_count: 1,
        });
        let mut rp = RenderPassBuilder::new();
        rp.set_bin_size_extend(1, 1)
            .set_depth_render_override(0)
            .begin_render_pass(&desc)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_BINNER_CNTL_0 - CTX_BASE) / 4,
                0 | (1 << 4) | (1 << 7) | (1 << 18) | (63 << 19) | (1 << 27) | (1 << 28),
            ][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(DB_RENDER_OVERRIDE - CTX_BASE) / 4, 0][..]
        )));
    }

    #[test]
    fn binner_states_and_cntl2_emit_expected_packets() {
        let mut rp = RenderPassBuilder::new();
        rp.set_binner_states(5, 31)
            .set_binner_cntl_2(0x00a0_1800)
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_BINNER_CNTL_0 - CTX_BASE) / 4,
                0 | (3 << 4)
                    | (3 << 7)
                    | (5 << 10)
                    | (31 << 13)
                    | (1 << 18)
                    | (63 << 19)
                    | (1 << 27)
                    | (1 << 28),
            ][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_BINNER_CNTL_2 - CTX_BASE) / 4, 0x00a0_1800][..]
        )));
    }

    #[test]
    fn graphics_pipeline_emits_spi_tmpring_and_scratch_base() {
        let mut bad = base_pipeline();
        bad.vs_scratch = true;
        bad.scratch = None;
        let mut rp_bad = RenderPassBuilder::new();
        rp_bad.begin_render_pass(&base_render_pass(64, 64)).unwrap();
        assert!(rp_bad.set_pipeline(&bad).is_err());

        let mut pipe = base_pipeline();
        pipe.vs_scratch = true;
        pipe.scratch = Some(crate::Scratch {
            va: 0x1_2345_6700,
            wave_bytes: 1024,
            waves: 64,
        });
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (SPI_TMPRING_SIZE - CTX_BASE) / 4,
                64 | (4 << 12),
                0x0123_4567,
                0,
            ][..],
        )));

        let mut rp_none = RenderPassBuilder::new();
        rp_none
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_none = rp_none.into_dwords().unwrap();
        assert!(packets(&dw_none).contains(&(
            op::SET_CONTEXT_REG,
            &[(SPI_TMPRING_SIZE - CTX_BASE) / 4, 0][..],
        )));
    }

    #[test]
    fn ngg_subgroup_clamps_to_wave32_when_vs_uses_lds() {
        let mut no_lds = base_pipeline();
        no_lds.vs_lds_bytes = 0;
        let mut rp0 = RenderPassBuilder::new();
        rp0.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&no_lds)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw0 = rp0.into_dwords().unwrap();
        assert!(packets(&dw0).contains(&(
            op::SET_CONTEXT_REG,
            &[(GE_MAX_OUTPUT_PER_SUBGROUP - CTX_BASE) / 4, 128][..],
        )));
        assert!(packets(&dw0).contains(&(
            op::SET_UCONFIG_REG,
            &[(GE_CNTL - UC_BASE) / 4, 128 | (128 << 9) | (256 << 21) | (1 << 31)][..],
        )));

        let mut with_lds = base_pipeline();
        with_lds.vs_lds_bytes = 4096;
        let mut rp1 = RenderPassBuilder::new();
        rp1.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&with_lds)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw1 = rp1.into_dwords().unwrap();
        assert!(packets(&dw1).contains(&(
            op::SET_CONTEXT_REG,
            &[(GE_MAX_OUTPUT_PER_SUBGROUP - CTX_BASE) / 4, 32][..],
        )));
        assert!(packets(&dw1).contains(&(
            op::SET_UCONFIG_REG,
            &[(GE_CNTL - UC_BASE) / 4, 32 | (32 << 9) | (256 << 21) | (1 << 31)][..],
        )));
    }

    #[test]
    fn attachmentless_render_pass_sets_db_shader_control_exec_on_noop() {
        let mut attachmentless = base_render_pass(64, 64);
        attachmentless.color_attachments.clear();
        attachmentless.depth_stencil = None;

        let mut rp_empty = RenderPassBuilder::new();
        rp_empty
            .begin_render_pass(&attachmentless)
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_empty = rp_empty.into_dwords().unwrap();
        let db_reg = (DB_SHADER_CONTROL - CTX_BASE) / 4;
        let last_empty_db = packets(&dw_empty)
            .into_iter()
            .filter_map(|(op, body)| (op == op::SET_CONTEXT_REG && body.len() == 2 && body[0] == db_reg).then(|| body[1]))
            .last();
        assert_eq!(last_empty_db, Some((1 << 4) | (1 << 10)));

        let mut rp_color = RenderPassBuilder::new();
        rp_color
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_color = rp_color.into_dwords().unwrap();
        let last_color_db = packets(&dw_color)
            .into_iter()
            .filter_map(|(op, body)| (op == op::SET_CONTEXT_REG && body.len() == 2 && body[0] == db_reg).then(|| body[1]))
            .last();
        assert_eq!(last_color_db, Some(1 << 4));
    }

    #[test]
    fn draw_state_dedup_elides_redundant_index_type_instances_and_sgprs() {
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);
        pipe.vs_user_sgprs = vec![0; 7];

        let ib_va = 0x4000_0000u64;
        let indirect_va = 0x5000_0000u64;

        let mut rp = RenderPassBuilder::new();
        rp.set_draw_state_dedup(true)
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            // Two identical indexed draws: VGT_INDEX_TYPE & NUM_INSTANCES emitted once, DRAW_INDEX_2 twice.
            .draw_indexed(ib_va, IndexType::U32, 6, 6, 1, 0)
            .unwrap()
            .draw_indexed(ib_va, IndexType::U32, 6, 6, 1, 0)
            .unwrap()
            // Changing index_type, instance_count, and first_instance re-emits them.
            .draw_indexed(ib_va, IndexType::U16, 6, 6, 2, 3)
            .unwrap()
            // set_pipeline and draw_indexed_indirect invalidate cached state for subsequent draws.
            .set_pipeline(&pipe)
            .unwrap()
            .draw_indexed(ib_va, IndexType::U16, 6, 6, 2, 3)
            .unwrap()
            .draw_indexed_indirect(ib_va, IndexType::U32, 6, indirect_va, 1, 20)
            .unwrap()
            .draw_indexed(ib_va, IndexType::U32, 6, 6, 2, 3)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let idx_type_reg = (VGT_INDEX_TYPE - UC_BASE) / 4;
        let count_vgt_idx = pkts
            .iter()
            .filter(|(opc, body)| *opc == op::SET_UCONFIG_REG_INDEX && (body[0] & 0x0fff_ffff) == idx_type_reg)
            .count();
        let count_num_inst = pkts.iter().filter(|(opc, _)| *opc == op::NUM_INSTANCES).count();
        let count_draw_idx = pkts.iter().filter(|(opc, _)| *opc == op::DRAW_INDEX_2).count();
        let gs4_sh_reg = (SPI_SHADER_USER_DATA_GS_0 + 5 * 4 - SH_BASE) / 4;
        let count_first_inst_writes = pkts
            .iter()
            .filter(|(opc, body)| {
                *opc == op::SET_SH_REG && body[0] <= gs4_sh_reg && gs4_sh_reg < body[0] + (body.len() as u32 - 1)
            })
            .count();

        // Expected VGT_INDEX_TYPE emissions:
        // draw 1 (U32), draw 3 (U16), draw 4 after set_pipeline (U16), indirect (U32), draw 5 after indirect (U32) = 5.
        assert_eq!(count_vgt_idx, 5);
        // Expected NUM_INSTANCES emissions: draw 1, draw 3, draw 4 (after set_pipeline), draw 5 (after indirect) = 4.
        assert_eq!(count_num_inst, 4);
        assert_eq!(count_draw_idx, 5);
        // 2 set_pipeline bulk writes + 4 draw updates (draw 1, draw 3, draw 4, draw 5; draw 2 elided) = 6.
        assert_eq!(count_first_inst_writes, 6);
    }

    #[test]
    fn deferred_flush_defers_db_cache_flush_until_after_trailing_timestamp() {
        let mut desc = base_render_pass(64, 64);
        desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            format: DepthStencilFormat::D32Sfloat,
            width: 64,
            height: 64,
            sample_count: 1,
        });
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass_deferred_flush()
            .unwrap()
            .write_timestamp(0x4000_0000)
            .unwrap()
            .flush_caches()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let pos = |pred: &dyn Fn(&(u32, &[u32])) -> bool| {
            pkts.iter().position(pred).expect("missing expected packet")
        };
        let ps_flush_pos = pos(&|(opc, b)| *opc == op::EVENT_WRITE && b.first() == Some(&(16 | (4 << 8))));
        let ts_pos = pos(&|(opc, _)| *opc == op::RELEASE_MEM);
        let db_flush_pos = pos(&|(opc, b)| *opc == op::EVENT_WRITE && b.first() == Some(&42));
        let cb_flush_pos = pos(&|(opc, b)| *opc == op::EVENT_WRITE && b.first() == Some(&22));
        assert!(ps_flush_pos < ts_pos, "PS_PARTIAL_FLUSH must precede trailing timestamp");
        assert!(ts_pos < db_flush_pos, "DB_CACHE_FLUSH_AND_INV must be deferred past timestamp");
        assert!(db_flush_pos < cb_flush_pos, "DB flush should precede CB cache flush in flush_caches");
    }

    #[test]
    fn dedup_skips_intra_pass_db_flush_on_depth_only_but_keeps_for_stencil() {
        let mut depth_desc = base_render_pass(64, 64);
        depth_desc.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x3000_0000,
            z_write_va: 0x3000_0000,
            stencil_read_va: None,
            stencil_write_va: None,
            format: DepthStencilFormat::D32Sfloat,
            width: 64,
            height: 64,
            sample_count: 1,
        });
        let mut clear_p = base_pipeline();
        clear_p.depth_stencil.depth_test_enable = true;
        clear_p.depth_stencil.depth_write_enable = true;
        clear_p.depth_stencil.depth_compare_op = CompareOp::Always;

        let mut draw_p = base_pipeline();
        draw_p.depth_stencil.depth_test_enable = true;
        draw_p.depth_stencil.depth_write_enable = true;
        draw_p.depth_stencil.depth_compare_op = CompareOp::Less;

        let mut rp = RenderPassBuilder::new();
        rp.set_draw_state_dedup(true)
            .begin_render_pass(&depth_desc)
            .unwrap()
            .set_pipeline(&clear_p)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .set_pipeline(&draw_p)
            .unwrap()
            .draw_indexed(0x2800_0000, IndexType::U32, 6, 6, 1, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let draw0 = pkts
            .iter()
            .position(|(opc, _)| *opc == op::DRAW_INDEX_AUTO)
            .expect("clear draw");
        let draw1 = pkts
            .iter()
            .position(|(opc, _)| *opc == op::DRAW_INDEX_2)
            .expect("indexed draw");
        assert!(draw0 < draw1);
        let between_depth_only = &pkts[draw0..draw1];
        assert!(
            !between_depth_only.contains(&(op::EVENT_WRITE, &[42][..])),
            "depth-only set_pipeline transition should skip redundant intra-pass DB_CACHE_FLUSH_AND_INV"
        );

        let mut ds_desc = depth_desc;
        ds_desc.depth_stencil.as_mut().unwrap().format = DepthStencilFormat::D32SfloatS8Uint;
        ds_desc.depth_stencil.as_mut().unwrap().stencil_read_va = Some(0x3010_0000);
        ds_desc.depth_stencil.as_mut().unwrap().stencil_write_va = Some(0x3010_0000);
        let mut s_write = clear_p;
        s_write.depth_stencil.stencil_test_enable = true;
        let mut s_test = draw_p;
        s_test.depth_stencil.stencil_test_enable = true;

        let mut rp2 = RenderPassBuilder::new();
        rp2.set_draw_state_dedup(true)
            .begin_render_pass(&ds_desc)
            .unwrap()
            .set_pipeline(&s_write)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .set_pipeline(&s_test)
            .unwrap()
            .draw_indexed(0x2800_0000, IndexType::U32, 6, 6, 1, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw2 = rp2.into_dwords().unwrap();
        let pkts2 = packets(&dw2);
        let s_draw0 = pkts2.iter().position(|(opc, _)| *opc == op::DRAW_INDEX_AUTO).unwrap();
        let s_draw1 = pkts2.iter().position(|(opc, _)| *opc == op::DRAW_INDEX_2).unwrap();
        let between_stencil = &pkts2[s_draw0..s_draw1];
        assert!(between_stencil.contains(&(op::EVENT_WRITE, &[16 | (4 << 8)][..])));
        assert!(between_stencil.contains(&(op::EVENT_WRITE, &[42][..])));
    }

    #[test]
    fn multi_draw_indirect_emits_single_pm4_packet_with_count_indirect_disabled() {
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);

        rp.set_multi_draw_indirect(true)
            .begin_render_pass(&base_render_pass(128, 128))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw_indirect(0x5000_0000, 64, 16)
            .unwrap()
            .draw_indexed_indirect(0x4000_0000, IndexType::U32, 256, 0x6000_0000, 64, 20)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let mdi: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| (*opc == op::DRAW_INDIRECT_MULTI).then_some(*body))
            .collect();
        let mdii: Vec<&[u32]> = pkts
            .iter()
            .filter_map(|(opc, body)| (*opc == op::DRAW_INDEX_INDIRECT_MULTI).then_some(*body))
            .collect();
        assert_eq!(mdi.len(), 1);
        assert_eq!(mdii.len(), 1);
        assert!(!pkts.iter().any(|(opc, _)| *opc == op::DRAW_INDIRECT));
        assert!(!pkts.iter().any(|(opc, _)| *opc == op::DRAW_INDEX_INDIRECT));

        let gs0_sh = (SPI_SHADER_USER_DATA_GS_0 - SH_BASE) / 4;
        let expected_word5 = (gs0_sh + 6) | (1u32 << 31); // draw_index_enable=1, count_indirect_enable=0
        assert_eq!(mdi[0][3], expected_word5);
        assert_eq!(mdi[0][4], 64);
        assert_eq!(mdi[0][5], 0);
        assert_eq!(mdi[0][6], 0);
        assert_eq!(mdi[0][7], 16);
        assert_eq!(mdi[0][8], 2);

        assert_eq!(mdii[0][3], expected_word5);
        assert_eq!(mdii[0][4], 64);
        assert_eq!(mdii[0][5], 0);
        assert_eq!(mdii[0][6], 0);
        assert_eq!(mdii[0][7], 20);
        assert_eq!(mdii[0][8], 0);
    }

    #[test]
    fn early_fragment_tests_sets_db_shader_control_depth_before_shader() {
        let mut rp_off = RenderPassBuilder::new();
        let mut pipe_off = base_pipeline();
        pipe_off.ps_uses_kill = true;
        pipe_off.ps_early_fragment_tests = false;
        rp_off
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe_off)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_off = rp_off.into_dwords().unwrap();
        let pkts_off = packets(&dw_off);
        let db_off = pkts_off
            .iter()
            .filter_map(|(opc, body)| {
                (*opc == op::SET_CONTEXT_REG && body.len() == 2 && body[0] == (DB_SHADER_CONTROL - CTX_BASE) / 4)
                    .then(|| body[1])
            })
            .last()
            .expect("DB_SHADER_CONTROL written");
        assert_eq!(db_off & (1 << 12), 0);

        let mut rp_on = RenderPassBuilder::new();
        let mut pipe_on = base_pipeline();
        pipe_on.ps_uses_kill = true;
        pipe_on.ps_early_fragment_tests = true;
        rp_on
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe_on)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_on = rp_on.into_dwords().unwrap();
        let pkts_on = packets(&dw_on);
        let db_on = pkts_on
            .iter()
            .filter_map(|(opc, body)| {
                (*opc == op::SET_CONTEXT_REG && body.len() == 2 && body[0] == (DB_SHADER_CONTROL - CTX_BASE) / 4)
                    .then(|| body[1])
            })
            .last()
            .expect("DB_SHADER_CONTROL written");
        assert_ne!(db_on & (1 << 12), 0);
    }

    #[test]
    fn wave33_unused_mrt_slots_and_sample_mask_regs() {
        let mut rp = RenderPassBuilder::new();
        let mut desc = RenderPassDesc {
            width: 64,
            height: 64,
            sample_count: 1,
            color_attachments: vec![
                ColorAttachment {
                    va: 0,
                    format: ColorFormat::Unused,
                    ..ColorAttachment::default()
                },
                ColorAttachment {
                    va: 0x2000_0000,
                    width: 64,
                    height: 64,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Unorm,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                },
                ColorAttachment {
                    va: 0,
                    format: ColorFormat::Unused,
                    ..ColorAttachment::default()
                },
                ColorAttachment {
                    va: 0,
                    format: ColorFormat::Unused,
                    ..ColorAttachment::default()
                },
            ],
            depth_stencil: None,
            rings_va: 0x1000_0000,
        };
        let mut pipe = base_pipeline();
        pipe.ps_writes_sample_mask = true;
        pipe.blend_attachments = vec![
            BlendAttachmentState::default(),
            BlendAttachmentState {
                color_write_mask: 0xf,
                ..BlendAttachmentState::default()
            },
        ];
        rp.begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let reg_val = |reg: u32| -> u32 {
            pkts.iter()
                .filter_map(|(opc, body)| {
                    (*opc == op::SET_CONTEXT_REG && body.len() == 2 && body[0] == (reg - CTX_BASE) / 4)
                        .then(|| body[1])
                })
                .last()
                .unwrap_or_else(|| panic!("missing register 0x{reg:05x}"))
        };
        assert_eq!(reg_val(CB_COLOR0_INFO), 0);
        assert_eq!(reg_val(CB_COLOR1_INFO), ColorFormat::Rgba8Unorm.cb_color_info());
        assert_eq!(reg_val(CB_TARGET_MASK), 0x00f0);
        assert_eq!(reg_val(CB_SHADER_MASK), 0x00f0);
        assert_eq!(reg_val(SPI_SHADER_COL_FORMAT), 0x0090);
        assert_eq!(reg_val(SPI_SHADER_Z_FORMAT), 9);
        assert_ne!(reg_val(DB_SHADER_CONTROL) & (1 << 8), 0);

        // Reject FP16 export bit targeting an Unused slot.
        desc.color_attachments[0].format = ColorFormat::Unused;
        let mut bad_pipe = base_pipeline();
        bad_pipe.ps_fp16_export_mask = 1;
        let mut bad_rp = RenderPassBuilder::new();
        bad_rp.begin_render_pass(&desc).unwrap();
        assert!(bad_rp.set_pipeline(&bad_pipe).is_err());
    }

    #[test]
    fn wave34_append_compute_blob_and_barrier_before_render_pass() {
        let mut comp = crate::Blob::compute();
        comp.acquire_all();
        comp.set_sh(crate::regs::COMPUTE_PGM_LO, &[0x1234, 0]);
        comp.packet(op::DISPATCH_DIRECT, &[1, 1, 1, 0x21]);

        let desc = RenderPassDesc {
            rings_va: RING_ALIGN,
            width: 64,
            height: 64,
            color_attachments: vec![ColorAttachment {
                va: 0x20_0000,
                width: 64,
                height: 64,
                pitch_bytes: 256,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: None,
            sample_count: 1,
        };
        assert!(!comp.ends_with_acquire_l1());
        let mut rp = RenderPassBuilder::new();
        rp.emit_preamble_and_rings(RING_ALIGN)
            .unwrap()
            .append_compute_blob(&comp.dw)
            .unwrap()
            .compute_to_gfx_barrier(true, true)
            .unwrap()
            .begin_render_pass(&desc)
            .unwrap()
            .set_viewport_scissor(Viewport::full(64, 64), Scissor::full(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let mut pkts = Vec::new();
        let mut rest = dw.as_slice();
        while let Some((&h, tail)) = rest.split_first() {
            assert_eq!(h >> 30, 3);
            let is_compute = (h & 2) == 2;
            let count = ((h >> 16) & 0x3fff) as usize + 1;
            let (payload, next) = tail.split_at(count);
            pkts.push(((h >> 8) & 255, is_compute, payload));
            rest = next;
        }
        let pos_dispatch = pkts
            .iter()
            .position(|(o, is_comp, _)| *o == op::DISPATCH_DIRECT && *is_comp)
            .unwrap();
        let pos_cs_flush = pkts
            .iter()
            .position(|(o, is_comp, b)| {
                *o == op::EVENT_WRITE && !*is_comp && b.first() == Some(&(0x07 | (4 << 8)))
            })
            .unwrap();
        let pos_acquire = pkts
            .iter()
            .enumerate()
            .filter_map(|(i, (o, is_comp, _))| (*o == op::ACQUIRE_MEM && !*is_comp).then_some(i))
            .find(|&i| i > pos_cs_flush)
            .unwrap();
        assert_eq!(pkts[pos_acquire].2.last().copied(), Some((1 << 7) | (1 << 8) | (1 << 9)));
        let pos_draw = pkts
            .iter()
            .position(|(o, is_comp, _)| *o == op::DRAW_INDEX_AUTO && !*is_comp)
            .unwrap();
        assert!(pos_dispatch < pos_cs_flush);
        assert!(pos_cs_flush < pos_acquire);
        assert!(pos_acquire < pos_draw);

        let mut comp_flushed = comp.clone();
        comp_flushed.acquire_l1();
        assert!(comp_flushed.ends_with_acquire_l1());
        let mut rp_noop = RenderPassBuilder::new();
        rp_noop.append_compute_blob(&comp_flushed.dw).unwrap();
        let len_before = rp_noop.g.0.dw.len();
        rp_noop.compute_to_gfx_barrier(false, false).unwrap();
        assert_eq!(rp_noop.g.0.dw.len(), len_before);

        let mut after_begin = RenderPassBuilder::new();
        after_begin.begin_render_pass(&desc).unwrap();
        assert!(after_begin.append_compute_blob(&comp.dw).is_err());
        assert!(after_begin.compute_to_gfx_barrier(true, true).is_err());
    }

    #[test]
    fn wave35_strip_trailing_cs_barrier_and_in_pass_barrier() {
        let mut comp = crate::Blob::compute();
        comp.acquire_all();
        comp.set_sh(crate::regs::COMPUTE_PGM_LO, &[0x1234, 0]);
        comp.packet(op::DISPATCH_DIRECT, &[1, 1, 1, 0x21]);
        // Mid-blob barrier must stay intact when trailing barrier is stripped.
        comp.cs_partial_flush();
        comp.acquire_l1();
        comp.packet(op::DISPATCH_DIRECT, &[2, 1, 1, 0x21]);
        let before_trailing = comp.dw.len();
        comp.cs_partial_flush();
        comp.acquire_l1();
        assert!(comp.ends_with_acquire_l1());
        assert_eq!(comp.strip_trailing_cs_barrier(), (true, true));
        assert_eq!(comp.dw.len(), before_trailing);
        assert_eq!(comp.strip_trailing_cs_barrier(), (false, false));

        // Trailing write_timestamp must NOT be stripped.
        let mut comp_ts = crate::Blob::compute();
        comp_ts.packet(op::DISPATCH_DIRECT, &[1, 1, 1, 0x21]);
        comp_ts.cs_partial_flush();
        comp_ts.acquire_l1();
        comp_ts.write_timestamp(0x1_0000, false).unwrap();
        let ts_len = comp_ts.dw.len();
        assert_eq!(comp_ts.strip_trailing_cs_barrier(), (false, false));
        assert_eq!(comp_ts.dw.len(), ts_len);

        // In-pass barrier must fail outside an active render pass and succeed after fast clear inside one.
        let mut outside = RenderPassBuilder::new();
        assert!(outside.compute_to_gfx_barrier_in_pass(true, true).is_err());

        let desc = RenderPassDesc {
            rings_va: RING_ALIGN,
            width: 64,
            height: 64,
            color_attachments: vec![ColorAttachment {
                va: 0x20_0000,
                width: 64,
                height: 64,
                pitch_bytes: 256,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: None,
            sample_count: 1,
        };
        let mut rp = RenderPassBuilder::new();
        rp.emit_preamble_and_rings(RING_ALIGN)
            .unwrap()
            .append_compute_blob(&comp.dw)
            .unwrap()
            .begin_render_pass(&desc)
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .compute_to_gfx_barrier_in_pass(true, true)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        assert!(!dw.is_empty());
        assert!(rp_ended_barrier_err_check(&desc));
    }

    fn rp_ended_barrier_err_check(desc: &RenderPassDesc) -> bool {
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(desc).unwrap().end_render_pass().unwrap();
        rp.compute_to_gfx_barrier_in_pass(true, true).is_err()
    }

    #[test]
    fn wave36_vgt_reuse_off_enabled_in_preamble() {
        let mut rp = RenderPassBuilder::new();
        rp.emit_preamble_and_rings(RING_ALIGN).unwrap();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .draw_indexed(0x4000_0000, IndexType::U32, 384, 384, 1, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(
            pkts.contains(&(0x69, &[(VGT_REUSE_OFF - CTX_BASE) / 4, 1][..])),
            "preamble must set VGT_REUSE_OFF=1 to avoid indexed NGG vertex drop"
        );
    }

    #[test]
    fn wave37_fpovs_ps_shader_ctrl_and_early_z_force_knobs() {
        let mut rp_def = RenderPassBuilder::new();
        rp_def
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_def = rp_def.into_dwords().unwrap();
        let pkts_def = packets(&dw_def);
        assert!(pkts_def.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_BINNER_CNTL_0 - CTX_BASE) / 4,
                (3 << 4) | (3 << 7) | (1 << 18) | (63 << 19) | (1 << 27) | (1 << 28),
            ][..]
        )));
        assert!(pkts_def.contains(&(
            op::SET_CONTEXT_REG,
            &[(DB_SHADER_CONTROL - CTX_BASE) / 4, 1 << 4][..]
        )));
        assert!(
            pkts_def.contains(&(
                op::SET_CONTEXT_REG,
                &[(PA_SC_SHADER_CONTROL - CTX_BASE) / 4, 1][..]
            )),
            "default begin_render_pass should only keep preamble PA_SC_SHADER_CONTROL = 1"
        );
        assert_eq!(
            pkts_def
                .iter()
                .filter(|(op, data)| *op == op::SET_CONTEXT_REG && data[0] == (PA_SC_SHADER_CONTROL - CTX_BASE) / 4)
                .count(),
            1
        );

        let mut rp = RenderPassBuilder::new();
        rp.set_fpovs_per_batch(16)
            .set_ps_shader_control(0x11)
            .set_early_z_force(true)
            .begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&base_pipeline())
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_BINNER_CNTL_0 - CTX_BASE) / 4,
                (3 << 4) | (3 << 7) | (1 << 18) | (16 << 19) | (1 << 27) | (1 << 28),
            ][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_SHADER_CONTROL - CTX_BASE) / 4, 0x11][..]
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(DB_SHADER_CONTROL - CTX_BASE) / 4, (1 << 4) | (1 << 12)][..]
        )));
    }

    #[test]
    fn color_attachment_dcc_fdcc_control_1x_and_4x() {
        let mut rp_off = RenderPassBuilder::new();
        rp_off
            .begin_render_pass(&RenderPassDesc {
                rings_va: 0x1800_0000,
                width: 128,
                height: 128,
                color_attachments: vec![ColorAttachment {
                    va: 0x2000_0000,
                    width: 128,
                    height: 128,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Unorm,
                    sample_count: 1,
                    tiled_64kb: true,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                }],
                depth_stencil: None,
                sample_count: 1,
            })
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_off = rp_off.into_dwords().unwrap();
        let pkts_off = packets(&dw_off);
        assert!(pkts_off.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR0_FDCC_CONTROL - CTX_BASE) / 4, (1 << 2) | (1 << 28)][..]
        )));

        let mut rp_1x = RenderPassBuilder::new();
        rp_1x
            .begin_render_pass(&RenderPassDesc {
                rings_va: 0x1800_0000,
                width: 128,
                height: 128,
                color_attachments: vec![ColorAttachment {
                    va: 0x2000_0000,
                    width: 128,
                    height: 128,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Unorm,
                    sample_count: 1,
                    tiled_64kb: true,
                    dcc: true,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                }],
                depth_stencil: None,
                sample_count: 1,
            })
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_1x = rp_1x.into_dwords().unwrap();
        let pkts_1x = packets(&dw_1x);
        assert!(pkts_1x.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR0_FDCC_CONTROL - CTX_BASE) / 4, 0x1000_0044][..]
        )));

        let mut rp_4x = RenderPassBuilder::new();
        rp_4x
            .begin_render_pass(&RenderPassDesc {
                rings_va: 0x1800_0000,
                width: 128,
                height: 128,
                color_attachments: vec![ColorAttachment {
                    va: 0x2000_0000,
                    width: 128,
                    height: 128,
                    pitch_bytes: 0,
                    format: ColorFormat::Rgba8Unorm,
                    sample_count: 4,
                    tiled_64kb: true,
                    dcc: true,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                }],
                depth_stencil: None,
                sample_count: 4,
            })
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw_4x = rp_4x.into_dwords().unwrap();
        let pkts_4x = packets(&dw_4x);
        assert!(pkts_4x.contains(&(
            op::SET_CONTEXT_REG,
            &[(CB_COLOR0_FDCC_CONTROL - CTX_BASE) / 4, 0x5000_0044][..]
        )));
    }

    #[test]
    fn color_attachment_dcc_rejects_linear() {
        let mut rp = RenderPassBuilder::new();
        let err = rp.begin_render_pass(&RenderPassDesc {
            rings_va: 0x1800_0000,
            width: 128,
            height: 128,
            color_attachments: vec![ColorAttachment {
                va: 0x2000_0000,
                width: 128,
                height: 128,
                pitch_bytes: 0,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: true,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            }],
            depth_stencil: None,
            sample_count: 1,
        });
        assert!(err.is_err());
    }

    #[test]
    fn draw_with_id_updates_and_deduplicates_draw_index_sgpr() {
        let mut pipe = base_pipeline();
        pipe.vs_base_vertex_sgpr_offset = Some(4);
        pipe.vs_draw_index_sgpr_offset = Some(6);
        let draw_id_sh_off = (SPI_SHADER_USER_DATA_GS_0 + 6 * 4 - SH_BASE) / 4;

        for dedup in [false, true] {
            let mut rp = RenderPassBuilder::new();
            rp.set_draw_state_dedup(dedup)
                .begin_render_pass(&base_render_pass(64, 64))
                .unwrap()
                .set_pipeline(&pipe)
                .unwrap()
                .draw_with_id(3, 1, 0, 0, 0)
                .unwrap()
                .draw_with_id(3, 1, 0, 0, 1)
                .unwrap()
                .draw_with_id(3, 1, 0, 0, 1)
                .unwrap()
                .draw_indexed_with_id(0x4000_0000, IndexType::U32, 3, 3, 1, 0, 2)
                .unwrap()
                .draw_indexed_with_id(0x4000_0000, IndexType::U32, 3, 3, 1, 0, 2)
                .unwrap()
                .end_render_pass()
                .unwrap();

            let dw = rp.into_dwords().unwrap();
            let pkts = packets(&dw);
            let mut written_draw_ids = Vec::new();
            for (pkt_op, payload) in pkts {
                if pkt_op == op::SET_SH_REG && payload.len() >= 2 {
                    let reg = payload[0];
                    let end = reg + (payload.len() as u32 - 1);
                    if reg <= draw_id_sh_off && draw_id_sh_off < end {
                        written_draw_ids.push(payload[(draw_id_sh_off - reg + 1) as usize]);
                    }
                }
            }
            if dedup {
                assert_eq!(written_draw_ids, vec![0, 1, 2]);
            } else {
                assert_eq!(written_draw_ids, vec![0, 1, 1, 2, 2]);
            }
        }
    }

    #[test]
    fn draw_indexed_u8_emits_vgt_index_type_2_and_accepts_1b_va() {
        let pipe = base_pipeline();
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(128, 128))
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw_indexed_with_id(0x4000_0003, IndexType::U8, 3, 3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        let idx_type_reg = ((VGT_INDEX_TYPE - UC_BASE) / 4) | (2 << 28);
        assert!(
            pkts.contains(&(op::SET_UCONFIG_REG_INDEX, &[idx_type_reg, 2][..])),
            "expected VGT_INDEX_TYPE = 2 (VGT_INDEX_8)"
        );
    }

    #[test]
    fn wave41_depth_clip_enable_control_and_provoking_vertex_packets() {
        let mut pipe = base_pipeline();
        pipe.rasterizer.depth_clamp_enable = true;
        pipe.rasterizer.depth_clip_enable = Some(true);
        pipe.rasterizer.negative_one_to_one = true;
        pipe.rasterizer.provoking_vertex_last = true;

        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(128, 128))
            .unwrap()
            .set_viewport_scissor(
                Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: 128.0,
                    height: 128.0,
                    min_depth: 0.25,
                    max_depth: 0.75,
                },
                Scissor::full(128, 128),
            )
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .end_render_pass()
            .unwrap();

        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        // DX_CLIP_SPACE_DEF (bit 19) = 0 for negativeOneToOne, ZCLIP_*_DISABLE (bits 26,27) = 0 for depth_clip_enable = Some(true).
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_CL_CLIP_CNTL - CTX_BASE) / 4, 1 << 24][..]
        )));
        // VPORT_ZSCALE = 0.25, VPORT_ZOFFSET = 0.50 re-emitted on set_pipeline for [-1, 1] -> [0.25, 0.75].
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                ((PA_CL_VPORT_XSCALE + 16) - CTX_BASE) / 4,
                0.25f32.to_bits(),
                0.5f32.to_bits(),
            ][..]
        )));
        // provoking_vertex_last => PA_SU_SC_MODE_CNTL bit 19 set.
        let sc_mode = pkts
            .iter()
            .filter_map(|(k, p)| {
                (*k == op::SET_CONTEXT_REG && p.first() == Some(&((PA_SU_SC_MODE_CNTL - CTX_BASE) / 4)))
                    .then(|| p[1])
            })
            .last()
            .expect("PA_SU_SC_MODE_CNTL");
        assert_ne!(sc_mode & (1 << 19), 0);

        // Now verify depth_clip_enable = Some(false) without depth_clamp widens PA_SC_VPORT_ZMIN/ZMAX.
        let mut pipe_unclamped = base_pipeline();
        pipe_unclamped.rasterizer.depth_clamp_enable = false;
        pipe_unclamped.rasterizer.depth_clip_enable = Some(false);
        let mut rp2 = RenderPassBuilder::new();
        rp2.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_pipeline(&pipe_unclamped)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw2 = rp2.into_dwords().unwrap();
        let pkts2 = packets(&dw2);
        assert!(pkts2.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_SC_VPORT_ZMIN_0 - CTX_BASE) / 4,
                (-f32::MAX).to_bits(),
                f32::MAX.to_bits(),
            ][..]
        )));
    }

    #[test]
    fn wave42_negative_viewport_height_maintenance1() {
        let mut rp = RenderPassBuilder::new();
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_viewport_scissor(
                Viewport {
                    x: 0.0,
                    y: 64.0,
                    width: 64.0,
                    height: -64.0,
                    min_depth: 0.0,
                    max_depth: 1.0,
                },
                Scissor::full(64, 64),
            )
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[
                (PA_CL_VPORT_XSCALE - CTX_BASE) / 4,
                32.0f32.to_bits(),
                32.0f32.to_bits(),
                (-32.0f32).to_bits(),
                32.0f32.to_bits(),
                1.0f32.to_bits(),
                0.0f32.to_bits(),
            ][..]
        )));

        let mut rp_bad = RenderPassBuilder::new();
        rp_bad.begin_render_pass(&base_render_pass(64, 64)).unwrap();
        assert!(rp_bad
            .set_viewport_scissor(
                Viewport { x: 0.0, y: 0.0, width: 64.0, height: 0.0, min_depth: 0.0, max_depth: 1.0 },
                Scissor::full(64, 64),
            )
            .is_err());
        assert!(rp_bad
            .set_viewport_scissor(
                Viewport { x: 0.0, y: 0.0, width: 64.0, height: f32::NAN, min_depth: 0.0, max_depth: 1.0 },
                Scissor::full(64, 64),
            )
            .is_err());
    }

    #[test]
    fn wave44_depth_bias_control_representations_and_exact() {
        let check = |rep: DepthBiasRepresentation, exact: bool, expected_cntl: u32, expected_off: f32| {
            let mut rp = RenderPassBuilder::new();
            let mut pipe = base_pipeline();
            pipe.depth_stencil.depth_bias = Some(DepthBiasState {
                constant_factor: 3.0,
                clamp: 0.5,
                slope_factor: 1.0,
                representation: rep,
                exact,
            });
            rp.begin_render_pass(&base_render_pass(64, 64))
                .unwrap()
                .set_pipeline(&pipe)
                .unwrap()
                .draw(3, 1, 0, 0)
                .unwrap()
                .end_render_pass()
                .unwrap();
            let dw = rp.into_dwords().unwrap();
            let pkts = packets(&dw);
            assert!(pkts.contains(&(op::SET_CONTEXT_REG, &[(PA_SU_POLY_OFFSET_DB_FMT_CNTL - CTX_BASE) / 4, expected_cntl][..])));
            assert!(pkts.contains(&(op::SET_CONTEXT_REG, &[(PA_SU_POLY_OFFSET_FRONT_OFFSET - CTX_BASE) / 4, expected_off.to_bits()][..])));
        };
        check(DepthBiasRepresentation::LeastRepresentableValueFormat, false, ((-23i32) as u32 & 0xff) | (1 << 8), 3.0);
        check(DepthBiasRepresentation::LeastRepresentableValueForceUnorm, false, (-24i32) as u32 & 0xff, 6.0);
        check(DepthBiasRepresentation::LeastRepresentableValueForceUnorm, true, (-24i32) as u32 & 0xff, 3.0);
        check(DepthBiasRepresentation::Float, false, 0, 3.0);
    }

    #[test]
    fn wave45_line_rasterization_and_depth_clamp_zero_one() {
        let mut rp = RenderPassBuilder::new();
        let mut pipe = base_pipeline();
        pipe.rasterizer.line_rasterization_mode = 1; // Rectangular (PERPENDICULAR_ENDCAP_ENA | DX10_DIAMOND_TEST_ENA)
        pipe.rasterizer.depth_clamp_enable = true;
        pipe.rasterizer.depth_clamp_zero_one = true;
        rp.begin_render_pass(&base_render_pass(64, 64))
            .unwrap()
            .set_viewport_scissor(
                Viewport { x: 0.0, y: 0.0, width: 64.0, height: 64.0, min_depth: 0.25, max_depth: 0.75 },
                Scissor::full(64, 64),
            )
            .unwrap()
            .set_pipeline(&pipe)
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .set_viewport_scissor(
                Viewport { x: 0.0, y: 0.0, width: 64.0, height: 64.0, min_depth: -0.5, max_depth: 1.5 },
                Scissor::full(64, 64),
            )
            .unwrap()
            .draw(3, 1, 0, 0)
            .unwrap()
            .end_render_pass()
            .unwrap();
        let dw = rp.into_dwords().unwrap();
        let pkts = packets(&dw);
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_LINE_CNTL - CTX_BASE) / 4, (1 << 11) | (1 << 12)][..],
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_VPORT_ZMIN_0 - CTX_BASE) / 4, 0.25f32.to_bits(), 0.75f32.to_bits()][..],
        )));
        assert!(pkts.contains(&(
            op::SET_CONTEXT_REG,
            &[(PA_SC_VPORT_ZMIN_0 - CTX_BASE) / 4, 0.0f32.to_bits(), 1.0f32.to_bits()][..],
        )));
    }

    #[test]
    fn wave45_spi_shader_col_format_respects_ps_export_comps() {
        let mut rp_desc = base_render_pass(64, 64);
        rp_desc.color_attachments[0].format = ColorFormat::R32Uint;

        let mut pipe_1ch = base_pipeline();
        pipe_1ch.ps_col_export_comps = [1, 0, 0, 0];
        let mut rp1 = RenderPassBuilder::new();
        rp1.begin_render_pass(&rp_desc).unwrap();
        rp1.set_pipeline(&pipe_1ch).unwrap();
        rp1.draw(3, 1, 0, 0).unwrap();
        rp1.end_render_pass().unwrap();
        let dw1 = rp1.into_dwords().unwrap();
        assert!(packets(&dw1).contains(&(
            op::SET_CONTEXT_REG,
            &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 1][..],
        )));

        let mut pipe_4ch = base_pipeline();
        pipe_4ch.ps_col_export_comps = [4, 0, 0, 0];
        let mut rp4 = RenderPassBuilder::new();
        rp4.begin_render_pass(&rp_desc).unwrap();
        rp4.set_pipeline(&pipe_4ch).unwrap();
        rp4.draw(3, 1, 0, 0).unwrap();
        rp4.end_render_pass().unwrap();
        let dw4 = rp4.into_dwords().unwrap();
        assert!(packets(&dw4).contains(&(
            op::SET_CONTEXT_REG,
            &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 9][..],
        )));

        let mut rg_desc = base_render_pass(64, 64);
        rg_desc.color_attachments[0].format = ColorFormat::Rg32Sfloat;
        let mut pipe_2ch = base_pipeline();
        pipe_2ch.ps_col_export_comps = [2, 0, 0, 0];
        let mut rp2 = RenderPassBuilder::new();
        rp2.begin_render_pass(&rg_desc).unwrap();
        rp2.set_pipeline(&pipe_2ch).unwrap();
        rp2.draw(3, 1, 0, 0).unwrap();
        rp2.end_render_pass().unwrap();
        let dw2 = rp2.into_dwords().unwrap();
        assert!(packets(&dw2).contains(&(
            op::SET_CONTEXT_REG,
            &[(SPI_SHADER_COL_FORMAT - CTX_BASE) / 4, 2][..],
        )));
    }

    #[test]
    fn update_user_sgprs_emits_sh_regs_only_and_invalidates_dedup() {
        for gfx10 in [false, true] {
            let mut rp = RenderPassBuilder::new();
            rp.set_gfx10(gfx10);
            rp.set_draw_state_dedup(true);
            // Must reject outside render pass / before pipeline bind.
            assert!(rp.update_user_sgprs(&[1], &[]).is_err());

            let desc = base_render_pass(64, 64);
            rp.begin_render_pass(&desc).unwrap();
            assert!(rp.update_user_sgprs(&[1], &[]).is_err());

            let mut pipe = base_pipeline();
            pipe.vs_base_vertex_sgpr_offset = Some(2);
            pipe.vs_user_sgprs = vec![0x10, 0x20, 0, 0, 0x30, 0x40];
            pipe.ps_user_sgprs = vec![0x50, 0x60];
            rp.set_pipeline(&pipe).unwrap();
            rp.draw(3, 1, 0, 7).unwrap();

            // Must reject >16 SGPRs.
            assert!(rp.update_user_sgprs(&[0; 17], &[]).is_err());
            assert!(rp.update_user_sgprs(&[], &[0; 17]).is_err());

            let before = rp.g.0.dw.len();
            // Overwrite VS SGPRs (including base_vertex/base_instance slot 2..4) and PS SGPRs.
            rp.update_user_sgprs(&[0x10, 0x20, 0, 0, 0x99, 0xAA], &[0x77, 0x88])
                .unwrap();
            let delta = rp.g.0.dw.len() - before;
            // Expect only 2 SET_SH_REG packets: (2+6) + (2+2) = 12 dwords!
            assert_eq!(delta, 12, "gfx10={gfx10}: expected 12 dwords for VS+PS SGPR update");
            // Because VS SGPRs overlapped base_vertex/base_instance (slot 2..4),
            // dedup cache must have been invalidated so drawing with first_instance=7
            // re-emits [0, 7] into slot 2..4.
            assert!(rp.last_first_vertex.is_none());
            assert!(rp.last_first_instance.is_none());
            rp.draw(3, 1, 0, 7).unwrap();
            assert_eq!(rp.last_first_instance, Some(7));

            // Empty slices emit 0 dwords.
            let before_empty = rp.g.0.dw.len();
            rp.update_user_sgprs(&[], &[]).unwrap();
            assert_eq!(rp.g.0.dw.len(), before_empty);

            rp.end_render_pass().unwrap();
            let dw = rp.into_dwords().unwrap();
            assert!(!dw.is_empty());
        }
    }

    #[test]
    fn dma_repeat_seed_validates_and_emits_non_overlapping_doubling_copies() {
        for gfx10 in [false, true] {
            let mut bad = RenderPassBuilder::new();
            bad.set_gfx10(gfx10);
            assert!(bad.dma_repeat_seed(0x2000_0000, 0, 4096).is_err());
            assert!(bad.dma_repeat_seed(0x2000_0000, 6, 4096).is_err());
            assert!(bad.dma_repeat_seed(0x2000_0000, 4096, 2048).is_err());
            assert!(bad.dma_repeat_seed(0x2000_0002, 4096, 8192).is_err());

            let mut rp = RenderPassBuilder::new();
            rp.set_gfx10(gfx10);
            let va = 0x2000_0000u64;
            let seed = 4096u64;
            let total = 1920u64 * 1080 * 16; // 33,177,600 B
            rp.dma_repeat_seed(va, seed, total).unwrap();
            let desc = base_render_pass(64, 64);
            rp.begin_render_pass(&desc).unwrap();
            // Must reject inside render pass.
            assert!(rp.dma_repeat_seed(va, seed, total).is_err());
            rp.end_render_pass().unwrap();
            let dw = rp.into_dwords().unwrap();

            // Verify every DMA_DATA copy is non-overlapping and covers [seed..total) exactly.
            let mut covered = seed;
            let mut copies = 0usize;
            for (opcode, body) in packets(&dw) {
                if opcode == op::DMA_DATA {
                    let src = u64::from(body[1]) | (u64::from(body[2]) << 32);
                    let dst = u64::from(body[3]) | (u64::from(body[4]) << 32);
                    let len = u64::from(body[5]);
                    assert_eq!(src, va);
                    assert_eq!(dst, va + covered);
                    assert!(len <= covered, "DMA copy must be non-overlapping");
                    covered += len;
                    copies += 1;
                }
            }
            assert_eq!(covered, total, "gfx10={gfx10}: must cover entire surface");
            assert_eq!(copies, 13, "gfx10={gfx10}: 4 KiB -> 33.18 MB takes 13 doublings");
        }
    }
}
