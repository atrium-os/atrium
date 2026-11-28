//! GFX12 offscreen, linear RGBA8 triangle list on the four-SE R9700.
//! All addresses refer to storage owned or bound by the graphics service in one VM.
mod regs;
use crate::Blob;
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

const SH_BASE: u32 = 0xb000;
const CTX_BASE: u32 = 0x28000;
const UC_BASE: u32 = 0x30000;

struct Graphics(Blob);

impl Graphics {
    fn packet(&mut self, opcode: u32, values: &[u32]) {
        self.0.packet(opcode, values);
    }

    fn regs(&mut self, reg: u32, values: &[u32]) {
        let (opcode, base) = if reg >= UC_BASE {
            (0x79, UC_BASE)
        } else if reg >= CTX_BASE {
            (0x69, CTX_BASE)
        } else {
            (0x76, SH_BASE)
        };
        let header = self.0.header(opcode, values.len() + 1);
        self.0.dw.extend([header, (reg - base) / 4]);
        self.0.dw.extend_from_slice(values);
    }

    fn reg(&mut self, reg: u32, value: u32) {
        self.regs(reg, &[value]);
    }

    fn shader_mask(&mut self, reg: u32, value: u32) {
        self.packet(0x9b, &[((reg - SH_BASE) / 4) | (3 << 28), value]);
    }

    fn preamble(&mut self) {
        let context = 1 << 31 | 1 << 24 | 1 << 16 | 1 << 15 | 1 << 1;
        self.packet(0x28, &[context, context | 1]);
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
        self.reg(VGT_REUSE_OFF, 0);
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
        self.reg(DB_COUNT_CONTROL, 0);
        self.reg(DB_ALPHA_TO_MASK, 0);
        self.reg(DB_SHADER_CONTROL, 1 << 4);
    }
    fn rasterizer(&mut self) {
        self.reg(PA_SC_AA_CONFIG, 0);

        self.regs(PA_SC_AA_MASK_X0Y0_X1Y0, &[u32::MAX; 2]);

        self.regs(PA_SC_CENTROID_PRIORITY_0, &[0; 2]);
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
    const VA_LIMIT: u64 = 1 << 48;
    let valid_va = |va: u64, align: u64, size: u64| {
        va != 0 && va % align == 0 && va.checked_add(size).is_some_and(|end| end <= VA_LIMIT)
    };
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
    g.packet(0x7a, &[((VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | 1 << 28, 4]); // triangle list
    g.packet(0x2f, &[1]); // NUM_INSTANCES
    g.packet(0x2d, &[d.vertex_count, 2]); // DRAW_INDEX_AUTO
    Ok(g.0.dw)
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
}
