//! GFX10.3 (RDNA2, gfx1036) state for [`RenderPassBuilder`].
//!
//! The same builder drives both generations; [`RenderPassBuilder::set_gfx10`]
//! switches the render pass, pipeline, viewport and user-SGPR paths to the
//! registers here. The state is radv's for GFX10.3 as captured from
//! `RADV_DEBUG=dumpibs` on gfx1036, and is the state the hand-built
//! triangle test (`atrium-gpu-amd/tests/si_client_test.c`, `tri10_build`)
//! drew pixel-exact with on the iGPU. What GFX10.3 does not have here yet
//! (tiled or 4x colour targets, D24 stencil, indirect draws,
//! scratch, VS LDS) is
//! refused by name, never emitted as GFX12 state.
use super::regs10 as r;
use super::*;

/// `CB_COLOR0_INFO` for GFX10.3: the GFX12 encoding with `FORMAT` at
/// bits 6:2 instead of 4:0 (every other field sits at the same bit).
const fn cb_color_info10(fmt: ColorFormat) -> u32 {
    let v = fmt.cb_color_info();
    (v & !0x1f) | ((v & 0x1f) << 2)
}

/// GFX10.3 `BlendOp` numbering: GFX11 dropped `BOTH_SRC_ALPHA` and
/// `BOTH_INV_SRC_ALPHA` (10 and 11 here), so every factor from
/// `CONSTANT_COLOR` up sits two higher than in [`BlendFactor`].
const fn blend_factor10(f: BlendFactor) -> u32 {
    let v = f as u32;
    if v >= BlendFactor::ConstantColor as u32 {
        v + 2
    } else {
        v
    }
}

/// NGG subgroup size: up to 128 vertices and primitives (four wave32s).
const SUBGRP: u32 = 128;

impl RenderPassBuilder {
    /// Emit GFX10.3 state instead of GFX12 (the iGPU). Set it before the
    /// first packet.
    pub fn set_gfx10(&mut self, on: bool) -> &mut Self {
        self.gfx10 = on;
        self
    }

    /// GFX10.3 primitive batch binning, as radv runs gfx1036: binning
    /// allowed, 128x64 bins, one context and one persistent state a bin
    /// (higher hangs GFX10+, radv says), so no batch breaks on state
    /// changes. Off: binning disabled on the new scan converter.
    pub fn set_gfx10_binning(&mut self, on: bool) -> &mut Self {
        self.gfx10_binning = on;
        self
    }

    /// Geometry-engine settings: `GE_CNTL.BREAK_WAVE_AT_EOI` (no wave
    /// holds two instances; off by default), `VGT_REUSE_OFF` (on by
    /// default: with vertex reuse, indexed draws of shared-corner meshes
    /// lose instances on gfx1036, see the RDNA2 spec), and
    /// `VGT_SHADER_STAGES_EN.VS_W32_EN`, which radv also sets for an NGG
    /// wave32 vertex shader (off by default).
    pub fn set_gfx10_ge_tests(&mut self, break_wave_at_eoi: bool, reuse_off: bool, vs_w32_en: bool) -> &mut Self {
        self.gfx10_break_wave_at_eoi = break_wave_at_eoi;
        self.gfx10_reuse_off = reuse_off;
        self.gfx10_vs_w32_en = vs_w32_en;
        self
    }

    /// On (the default), a pixel shader that discards and exports neither
    /// colour nor depth has `SPI_SHADER_COL_FORMAT` 32_R, so export memory
    /// is allocated: without it the hardware ignores EXEC, and the discarded
    /// pixels still write depth (radv_needs_null_export_workaround). Off is
    /// a test's negative control only.
    pub fn set_gfx10_kill_export(&mut self, on: bool) -> &mut Self {
        self.gfx10_kill_export = on;
        self
    }

    /// A diagnostic for the depth tests: `db_render_override` goes in
    /// `DB_RENDER_OVERRIDE` of every pass (0, the default, leaves the
    /// hierarchical tests to the DB; 0x2a forces HiZ and HiS off), and
    /// `late_z` makes every draw `Z_ORDER` `LATE_Z`.
    pub fn set_gfx10_db_tests(&mut self, db_render_override: u32, late_z: bool) -> &mut Self {
        self.gfx10_db_render_override = db_render_override;
        self.gfx10_late_z = late_z;
        self
    }

    /// A pipeline barrier inside the pass (a subpass self-dependency):
    /// `BREAK_BATCH` closes the binner's batch, so no later draw's pixels
    /// in one bin run before the earlier draws' pixels in the others,
    /// `PS_PARTIAL_FLUSH` waits for the earlier draws' pixel shaders, and
    /// `acquire_l1` drops the shader caches so their writes are seen.
    /// With `attachments` (the barrier's source has the colour-output or
    /// fragment-test stages) the CB and DB caches, and the DB's HTILE
    /// lines, are written back first and the acquire is `acquire_all`, as
    /// `end_render_pass` does, so a later read of an attachment through a
    /// descriptor sees the earlier draws' colour and depth.
    pub fn gfx10_in_pass_barrier(&mut self, attachments: bool) -> Result<&mut Self, &'static str> {
        if !self.gfx10 {
            return Err("gfx10_in_pass_barrier is for RDNA2 (gfx1036) only");
        }
        if !self.in_render_pass || self.pass_ended {
            return Err("gfx10_in_pass_barrier requires an active render pass");
        }
        const BREAK_BATCH: u32 = 14;
        const PS_PARTIAL_FLUSH: u32 = 16;
        self.g.packet(op::EVENT_WRITE, &[BREAK_BATCH]);
        const CACHE_FLUSH_AND_INV_EVENT: u32 = 22;
        const DB_CACHE_FLUSH_AND_INV: u32 = 42;
        const FLUSH_AND_INV_DB_META: u32 = 44;
        self.g.packet(op::EVENT_WRITE, &[PS_PARTIAL_FLUSH | (4 << 8)]);
        if attachments {
            if self.depth_format.is_some() {
                self.g.packet(op::EVENT_WRITE, &[DB_CACHE_FLUSH_AND_INV]);
                if self.depth_htile_bound {
                    self.g.packet(op::EVENT_WRITE, &[FLUSH_AND_INV_DB_META]);
                }
            }
            self.g.packet(op::EVENT_WRITE, &[CACHE_FLUSH_AND_INV_EVENT]);
            // Nothing to wait for in a pass with no attachment.
            if self.depth_format.is_some() || self.color_formats.iter().any(|&f| f != ColorFormat::Unused) {
                self.gfx10_wait_cb_db_flush();
            }
            self.g.0.acquire_all();
        } else {
            self.g.0.acquire_l1();
        }
        Ok(self)
    }

    /// The dword at `va` (4-byte aligned, mapped GPU-writable for as long as
    /// the IB may run, or the wait never ends; used by one ring at a time)
    /// that the CP writes and polls at an attachment barrier to wait for the
    /// CB and DB flush ([`Self::gfx10_wait_cb_db_flush`]). Without it no wait
    /// is emitted.
    pub fn set_gfx10_flush_wait_va(&mut self, va: Option<u64>) -> Result<&mut Self, &'static str> {
        if va.is_some_and(|v| v & 3 != 0) {
            return Err("the GFX10.3 flush-wait dword must be 4-byte aligned");
        }
        self.gfx10_flush_wait_va = va;
        Ok(self)
    }

    /// GFX10.3: wait until the CB and DB caches are written back, for a
    /// draw later in the same IB that reads an attachment. The `EVENT_WRITE`
    /// flushes do not wait, `PS_PARTIAL_FLUSH` waits only for the pixel
    /// shaders, and `ACQUIRE_MEM` does not wait for the flushes. As radv's
    /// `gfx10_cs_emit_cache_flush`: the flush as an end-of-pipe event
    /// (`CACHE_FLUSH_AND_INV_TS_EVENT` in `RELEASE_MEM`) that writes 1 to the
    /// dword, and `WAIT_REG_MEM` for it. The dword is set to 0 first
    /// (`WRITE_DATA`, write-confirmed), so no earlier 1 satisfies the wait.
    ///
    /// Only the barrier needs it. A pass is an IB of its own, and the
    /// kernel's fence after an IB is the same end-of-pipe flush, waited for
    /// before the next IB: so a pass end, a clear, a resolve, a blit and an
    /// HTILE fill (the CP's, at the start of an IB) read or overwrite what
    /// has already landed.
    pub(crate) fn gfx10_wait_cb_db_flush(&mut self) {
        let Some(va) = self.gfx10_flush_wait_va.filter(|_| self.gfx10) else { return };
        let (lo, hi) = (va as u32, (va >> 32) as u32);
        const DST_SEL_MEM: u32 = 5 << 8;
        const WR_CONFIRM: u32 = 1 << 20;
        self.g.packet(op::WRITE_DATA, &[DST_SEL_MEM | WR_CONFIRM, lo, hi, 0]);
        const CACHE_FLUSH_AND_INV_TS_EVENT: u32 = 0x14;
        const EVENT_INDEX_EOP: u32 = 5 << 8;
        const DATA_SEL_32: u32 = 1 << 29;
        self.g.packet(op::RELEASE_MEM, &[CACHE_FLUSH_AND_INV_TS_EVENT | EVENT_INDEX_EOP, DATA_SEL_32, lo, hi, 1, 0, 0]);
        const FUNC_EQ: u32 = 3;
        const MEM_SPACE: u32 = 1 << 4;
        self.g.packet(op::WAIT_REG_MEM, &[FUNC_EQ | MEM_SPACE, lo, hi, 1, 0xffff_ffff, 4]);
    }

    /// Whether this builder emits GFX10.3 state.
    pub fn is_gfx10(&self) -> bool {
        self.gfx10
    }

    pub(super) fn gfx10_refuse(&self, what: &'static str) -> Result<(), &'static str> {
        if self.gfx10 {
            return Err(what);
        }
        Ok(())
    }

    /// radv_emit_graphics for GFX10.3: load and shadow enables,
    /// `CLEAR_STATE` (the kernel gives the CP its clear-state buffer), then
    /// gfx10_init_graphics_preamble_state. No rings: GFX10.3 vertex shaders
    /// export varyings to the parameter cache.
    pub(super) fn gfx10_preamble(&mut self) {
        if self.preamble_emitted {
            return;
        }
        self.preamble_emitted = true;
        let g = &mut self.g;
        g.packet(op::CONTEXT_CONTROL, &[1 << 31, 1 << 31]);
        g.packet(op::CLEAR_STATE, &[0]);

        g.shader_mask(r::SPI_SHADER_PGM_RSRC3_PS, 0xffff | 0x3f << 16);
        g.reg(r::SPI_SHADER_REQ_CTRL_PS, 1 | 3 << 1);
        for i in 0..4 {
            g.reg(r::SPI_SHADER_USER_ACCUM_PS_0 + 4 * i, 0);
        }
        g.shader_mask(r::SPI_SHADER_PGM_RSRC4_VS, 0xffff);
        g.reg(r::SPI_SHADER_REQ_CTRL_VS, 0);
        for i in 0..4 {
            g.reg(r::SPI_SHADER_USER_ACCUM_VS_0 + 4 * i, 0);
        }
        g.shader_mask(r::SPI_SHADER_PGM_RSRC4_PS, 0xffff);
        g.shader_mask(r::SPI_SHADER_PGM_RSRC4_HS, 0xffff);
        for i in 0..4 {
            g.reg(r::SPI_SHADER_USER_ACCUM_ESGS_0 + 4 * i, 0);
        }
        g.reg(r::SPI_SHADER_PGM_HI_ES, 0);
        g.shader_mask(r::SPI_SHADER_PGM_RSRC3_HS, 0x3f | 0xffff << 16);
        for i in 0..4 {
            g.reg(r::SPI_SHADER_USER_ACCUM_LSHS_0 + 4 * i, 0);
        }
        g.reg(r::SPI_SHADER_PGM_HI_LS, 0);
        g.reg(r::DB_DFSM_CONTROL, 2); // PUNCHOUT_MODE FORCE_OFF
        // Z, S, HTILE: write STREAM, read NOA; ZPCPSD STREAM.
        g.reg(
            r::DB_RMI_L2_CACHE_CONTROL,
            1 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 16 | 1 << 18 | 1 << 20,
        );
        g.reg(r::TA_BC_BASE_ADDR, 0);
        g.reg(r::TA_BC_BASE_ADDR + 4, 0);
        // Colour STREAM/NOA; CMASK and DCC LRU.
        g.reg(r::CB_RMI_GL2_CACHE_CONTROL, 1 << 6 | 1 << 22 | 1 << 2 | 1 << 18);
        g.reg(r::SX_PS_DOWNCONVERT_CONTROL, 0xff);
        g.reg(r::VGT_HOS_MAX_TESS_LEVEL, 64.0_f32.to_bits());
        g.reg(r::VGT_ESGS_RING_ITEMSIZE, 1);
        g.reg(
            r::VGT_TESS_DISTRIBUTION,
            12 | 30 << 8 | 24 << 16 | 24 << 24 | 6 << 29,
        );
        // MAX_ALLOC_COUNT is radv's pbb_max_alloc_count - 1 (gfx1036's 256
        // parameter-cache lines / 3) when binning; MAX_PRIM_PER_BATCH 1023.
        g.reg(r::PA_SC_BINNER_CNTL_1, if self.gfx10_binning { 84 } else { 15 } | 1023 << 16);
        g.reg(r::PA_SC_NGG_MODE_CNTL, 512);
        // 14 here; radv leaves it at its clear-state value on gfx10 (it
        // made no difference to vertex reuse, run igpu-20261226T125047Z-reuse).
        g.reg(r::VGT_VERTEX_REUSE_BLOCK_CNTL, 14);
        g.reg(r::GE_MIN_VTX_INDX, 0);
        g.reg(r::GE_INDX_OFFSET, 0);
        g.reg(r::GE_MAX_VTX_INDX, u32::MAX);
        g.reg(r::VGT_INSTANCE_BASE_ID, 0);
        g.reg(r::GE_STEREO_CNTL, 0);
        g.reg(r::GE_USER_VGPR_EN, 0);
        // CLEAR_STATE leaves primitive restart on with index 0, which drops
        // auto-index vertex 0; set_pipeline writes the pipeline's own.
        g.reg(r::GE_MULTI_PRIM_IB_RESET_EN, 0);
        g.reg(r::PA_SU_LINE_STIPPLE_VALUE, 0);
        g.reg(r::PA_SC_LINE_STIPPLE_STATE, 0);

        g.reg(r::PA_CL_NGG_CNTL, 30 << 2); // VERTEX_REUSE_DEPTH
        g.reg(r::PA_SU_POINT_SIZE, 8 | 8 << 16);
        g.reg(r::PA_SU_POINT_MINMAX, 0xffff << 16);
        // SMALL_PRIM_FILTER_ENABLE, SC_1XMSAA_COMPATIBLE_DISABLE.
        g.reg(r::PA_SU_SMALL_PRIM_FILTER_CNTL, 1 | 1 << 6);
        g.reg(
            r::SPI_INTERP_CONTROL_0,
            1 | 1 << 1 | 2 << 2 | 3 << 5 | 4 << 8 | 5 << 11,
        );
        g.reg(r::PA_SU_VTX_CNTL, 1 | 2 << 1 | 5 << 3);
        g.reg(r::PA_CL_VTE_CNTL, 0x3f | 1 << 10);
        g.reg(r::PA_SU_LINE_STIPPLE_SCALE, 1.0_f32.to_bits());
        g.reg(r::PA_SU_HARDWARE_SCREEN_OFFSET, 0);
    }

    /// The GFX10.3 half of [`RenderPassBuilder::begin_render_pass`], after
    /// the generation-neutral checks.
    pub(super) fn gfx10_begin(&mut self, desc: &RenderPassDesc) -> Result<&mut Self, &'static str> {
        if desc.sample_count != 1 {
            return Err("multisampled render passes are not implemented for RDNA2 (gfx1036) yet");
        }
        if let Some(ds) = &desc.depth_stencil {
            // The stencil plane is a separate 8-bit surface; a stencil
            // format needs both of its addresses, and a depth-only one none.
            let planes = (ds.stencil_read_va, ds.stencil_write_va);
            match (ds.format.has_stencil(), planes) {
                (true, (Some(_), Some(_))) | (false, (None, None)) => {}
                (true, _) => return Err("a stencil format needs its stencil plane's addresses"),
                (false, _) => return Err("a depth-only format has no stencil plane"),
            }
            if ds.format == DepthStencilFormat::D24UnormS8Uint {
                return Err("D24_UNORM_S8_UINT is not implemented for RDNA2 (gfx1036)");
            }
        }
        for att in &desc.color_attachments {
            if att.format == ColorFormat::Unused {
                continue;
            }
            if att.dcc {
                return Err("DCC colour attachments are not implemented for RDNA2 (gfx1036) yet");
            }
            if att.tiled_64kb {
                // The host allocates every gfx1036 tiled colour image as
                // SW_64KB_R_X (SW_MODE_GFX10_64KB_R_X), so a tiled target
                // here is that swizzle.
                if att.pitch_bytes != 0 || att.va & 0xffff != 0 {
                    return Err("an RDNA2 tiled colour attachment needs pitch 0 and a 64 KiB aligned VA");
                }
                if !(1..=15).contains(&att.mip_levels) || att.mip_level >= att.mip_levels {
                    return Err("an RDNA2 tiled colour attachment's mip is past its mip count");
                }
                if !(1..=8192).contains(&att.layers) || att.layer >= att.layers {
                    return Err("an RDNA2 tiled colour attachment's layer is past its layer count");
                }
                continue;
            }
            if att.mip_level != 0 || att.mip_levels != 1 || att.layer != 0 || att.layers != 1 {
                return Err("an RDNA2 linear colour attachment is one mip and one layer of its own");
            }
            // GFX10 has no colour pitch register: a linear target's pitch
            // is its width rounded up to 256 bytes.
            let pitch = att
                .format
                .checked_aligned_pitch_bytes(att.width)
                .ok_or("color attachment aligned pitch overflow")?;
            if att.pitch_bytes != 0 && att.pitch_bytes != pitch {
                return Err("RDNA2 linear colour attachments need a pitch of width * bpp rounded up to 256 bytes");
            }
        }
        let htile = self.next_depth_htile.take();
        if htile.is_some()
            && !desc.depth_stencil.is_some_and(|d| !d.format.has_stencil() && d.sample_count == 1)
        {
            return Err("RDNA2 HTILE needs a single-sample depth target without stencil");
        }
        self.gfx10_preamble();
        self.depth_htile_bound = htile.is_some();
        if htile.is_some() {
            // Whatever wrote the HTILE (a clear or init fill) went through
            // GL2; the DB's metadata cache must not keep older words.
            self.g.packet(op::EVENT_WRITE, &[44]); // FLUSH_AND_INV_DB_META
        }
        self.depth_format = desc.depth_stencil.map(|d| d.format);
        self.last_negative_one_to_one = false;
        self.last_z_clamp_viewport = true;
        self.last_depth_clamp_zero_one = false;

        let g = &mut self.g;
        for (i, att) in desc.color_attachments.iter().enumerate() {
            let i = i as u32;
            if att.format == ColorFormat::Unused {
                g.reg(r::CB_COLOR0_INFO + 0x3c * i, 0);
                continue;
            }
            g.reg(r::CB_COLOR0_BASE + 0x3c * i, (att.va >> 8) as u32);
            g.reg(r::CB_COLOR0_BASE_EXT + 4 * i, (att.va >> 40) as u32);
            // SLICE_START, SLICE_MAX (the one layer drawn), MIP_LEVEL;
            // MIP0_HEIGHT, MIP0_WIDTH, MAX_MIP, and MIP0_DEPTH (the last
            // layer): the CB places the level and layer from mip 0's extent
            // and the counts, as radv's ac_init_gfx10_cb_surface sets them.
            g.reg(r::CB_COLOR0_VIEW + 0x3c * i, att.layer | att.layer << 13 | att.mip_level << 26);
            g.reg(r::CB_COLOR0_ATTRIB + 0x3c * i, 0);
            g.reg(
                r::CB_COLOR0_ATTRIB2 + 4 * i,
                (att.height - 1) | (att.width - 1) << 14 | (att.mip_levels - 1) << 28,
            );
            // COLOR_SW_MODE (linear, or SW_64KB_R_X), RESOURCE_TYPE 2D.
            let sw = if att.tiled_64kb { crate::descriptors::GFX10_SW_MODE_64KB_R_X } else { 0 };
            g.reg(r::CB_COLOR0_ATTRIB3 + 4 * i, (att.layers - 1) | sw << 14 | 1 << 24);
            g.reg(r::CB_COLOR0_DCC_CONTROL + 0x3c * i, 0);
            g.reg(r::CB_COLOR0_INFO + 0x3c * i, cb_color_info10(att.format));
        }
        for i in desc.color_attachments.len() as u32..8 {
            g.reg(r::CB_COLOR0_INFO + 0x3c * i, 0);
        }
        match &desc.depth_stencil {
            // SW_64KB_Z_X (the depth layout radv picks on gfx1036; its 64 KiB
            // blocks have the GFX12 SW_64KB_2D footprint), with or without
            // a TC-compatible HTILE.
            Some(ds) => {
                const SW_64KB_Z_X: u32 = 24;
                let stencil = ds.stencil_read_va.zip(ds.stencil_write_va);
                // STENCIL_READ_ONLY without a stencil plane.
                g.reg(r::DB_DEPTH_VIEW, u32::from(stencil.is_none()) << 25);
                g.reg(r::DB_DEPTH_SIZE_XY, (ds.width - 1) | (ds.height - 1) << 16);
                g.reg(r::DB_RESERVED_REG_2, 1 << 28); // RESOURCE_LEVEL 1
                // FORMAT, SW_MODE, ITERATE_FLUSH; ZRANGE_PRECISION 0 only
                // after a fast clear to 0.0 (radv's TC-compatible HTILE
                // workaround). With HTILE: DECOMPRESS_ON_N_ZPLANES 5 (radv's
                // value for one sample) and TILE_SURFACE_ENABLE.
                let mut z_info = ds.format.db_z_format() | SW_64KB_Z_X << 4 | 1 << 11;
                match htile {
                    Some(h) => {
                        g.reg(r::DB_HTILE_DATA_BASE, (h.va >> 8) as u32);
                        g.reg(r::DB_HTILE_DATA_BASE_HI, (h.va >> 40) as u32);
                        g.reg(r::DB_HTILE_SURFACE, 1 << 1 | 1 << 18); // FULL_CACHE, PIPE_ALIGNED
                        g.reg(r::DB_DEPTH_CLEAR, h.clear_depth.to_bits());
                        z_info |= 5 << 23 | 1 << 29 | u32::from(h.clear_depth != 0.0) << 31;
                    }
                    None => {
                        g.reg(r::DB_HTILE_DATA_BASE, 0);
                        g.reg(r::DB_HTILE_SURFACE, 0);
                        z_info |= 1 << 31;
                    }
                }
                g.reg(r::DB_Z_INFO, z_info);
                let (zr, zw) = (ds.z_read_va, ds.z_write_va);
                // With no stencil plane the stencil bases repeat the depth
                // ones (radv); FORMAT INVALID keeps the DB off them.
                let (sr, sw, s_info) = match stencil {
                    // STENCIL_8, SW_64KB_Z_X (addrlib's stencil swizzle
                    // beside a Z_X depth plane), ITERATE_FLUSH.
                    Some((sr, sw)) => (sr, sw, 1 | SW_64KB_Z_X << 4 | 1 << 11 | 1 << 29),
                    None => (zr, zw, 1 << 29),
                };
                g.reg(r::DB_STENCIL_INFO, s_info); // TILE_STENCIL_DISABLE: no HTILE
                g.reg(r::DB_Z_READ_BASE, (zr >> 8) as u32);
                g.reg(r::DB_Z_READ_BASE_HI, (zr >> 40) as u32);
                g.reg(r::DB_Z_WRITE_BASE, (zw >> 8) as u32);
                g.reg(r::DB_Z_WRITE_BASE_HI, (zw >> 40) as u32);
                g.reg(r::DB_STENCIL_READ_BASE, (sr >> 8) as u32);
                g.reg(r::DB_STENCIL_READ_BASE_HI, (sr >> 40) as u32);
                g.reg(r::DB_STENCIL_WRITE_BASE, (sw >> 8) as u32);
                g.reg(r::DB_STENCIL_WRITE_BASE_HI, (sw >> 40) as u32);
            }
            None => {
                g.reg(r::DB_Z_INFO, 0);
                g.reg(r::DB_STENCIL_INFO, 0);
            }
        }
        // With HTILE: STENCIL_COMPRESS_DISABLE (no stencil plane, as radv),
        // and DEPTH_COMPRESS_DISABLE for a decompress pass, whose draw makes
        // the DB write every tile it touches back as plain texels.
        g.reg(
            r::DB_RENDER_CONTROL,
            htile.map_or(0, |h| 1 << 5 | u32::from(h.decompress) << 6),
        );
        g.reg(r::DB_RENDER_OVERRIDE, self.gfx10_db_render_override);
        g.reg(r::DB_RENDER_OVERRIDE2, 0);
        g.reg(r::DB_DEPTH_CONTROL, 0);
        g.reg(r::DB_STENCIL_CONTROL, 0);
        g.reg(r::DB_COUNT_CONTROL, 0);
        // EARLY_Z_THEN_LATE_Z, or LATE_Z (`set_gfx10_db_tests`).
        g.reg(r::DB_SHADER_CONTROL, u32::from(!self.gfx10_late_z) << 4);

        g.reg(r::PA_SC_AA_CONFIG, 0);
        g.regs(r::PA_SC_AA_MASK_X0Y0_X1Y0, &[u32::MAX, u32::MAX]);
        g.reg(r::PA_SC_MODE_CNTL_0, 1 << 1); // VPORT_SCISSOR_ENABLE
        g.reg(r::PA_SC_MODE_CNTL_1, 0);
        g.reg(r::PA_SC_LINE_CNTL, 0);
        g.reg(r::PA_SU_LINE_CNTL, 8);
        g.reg(r::PA_SC_CLIPRECT_RULE, 0xffff);
        // Binning on: BINNING_ALLOWED, BIN_SIZE_X_EXTEND 2 (128),
        // BIN_SIZE_Y_EXTEND 1 (64), one state of each kind a bin,
        // DISABLE_START_OF_PRIM, FPOVS 63, OPTIMAL_BIN_SELECTION,
        // FLUSH_ON_BINNING_TRANSITION: 0x19fc00a0, radv's word on gfx1036
        // (its drm-shim capture). radv_gfx10_compute_bin_size gives 128x64
        // for every single-sample colour and depth target there: its tag
        // budgets with one RB never exceed the 128x64 floor.
        // Binning off: DISABLE_BINNING_USE_NEW_SC, DISABLE_START_OF_PRIM,
        // FPOVS 63, OPTIMAL_BIN_SELECTION (radv_get_disabled_binning_state).
        // Binning is single-sample only here: radv's bin-size table picks
        // smaller bins at 4x, and that has not been checked on gfx1036.
        let binner = if self.gfx10_binning && desc.sample_count == 1 {
            2 << 4 | 1 << 7 | 1 << 18 | 63 << 19 | 1 << 27 | 1 << 28
        } else {
            2 | 1 << 18 | 63 << 19 | 1 << 27
        };
        g.reg(r::PA_SC_BINNER_CNTL_0, binner);
        let any_active_color = desc
            .color_attachments
            .iter()
            .any(|a| a.format != ColorFormat::Unused);
        g.reg(r::SX_PS_DOWNCONVERT, 0);
        g.reg(r::SX_BLEND_OPT_EPSILON, 0);
        g.reg(r::SX_BLEND_OPT_CONTROL, 0);
        g.regs(r::SX_MRT0_BLEND_OPT, &[0; 8]);
        g.reg(r::CB_COLOR_CONTROL, u32::from(any_active_color) << 4 | 0xcc << 16);

        let (w, h) = (desc.width, desc.height);
        self.pass_extent = (w, h);
        self.gfx10_viewport_scissor(Viewport::full(w, h), Scissor::full(w, h));

        self.in_render_pass = true;
        self.pass_sample_count = 1;
        self.num_color_attachments = desc.color_attachments.len();
        self.color_formats = desc.color_attachments.iter().map(|a| a.format).collect();
        self.db_written_since_flush = false;
        self.deferred_db_flush = false;
        self.active_occlusion_queries = 0;
        self.reset_draw_state_cache();
        Ok(self)
    }

    /// Viewport 0, its scissor and the window scissor (GFX10.3: the window
    /// scissor's bottom right is exclusive and its top left carries
    /// `WINDOW_OFFSET_DISABLE`).
    pub(super) fn gfx10_viewport_scissor(&mut self, vp: Viewport, sc: Scissor) {
        self.last_viewport = Some(vp);
        let half_w = vp.width / 2.0;
        let half_h = vp.height / 2.0;
        let (zscale, zoffset, zmin, zmax) = self.viewport_z_params(vp);
        let g = &mut self.g;
        g.regs(
            r::PA_CL_VPORT_XSCALE,
            &[
                half_w.to_bits(),
                (vp.x + half_w).to_bits(),
                half_h.to_bits(),
                (vp.y + half_h).to_bits(),
                zscale,
                zoffset,
            ],
        );
        g.regs(r::PA_SC_VPORT_ZMIN_0, &[zmin, zmax]);
        g.regs(r::PA_CL_GB_VERT_CLIP_ADJ, &[1.0_f32.to_bits(); 4]);
        let tl = (sc.x & 0xffff) | ((sc.y & 0xffff) << 16);
        let br_x = sc.x.saturating_add(sc.width).min(u32::from(u16::MAX));
        let br_y = sc.y.saturating_add(sc.height).min(u32::from(u16::MAX));
        let br = br_x | br_y << 16;
        g.regs(r::PA_SC_VPORT_SCISSOR_0_TL, &[tl, br]);
        // The screen scissor is the pass's extent (a mip's, for a pass into
        // one): whatever the app's scissor, nothing lands past the level,
        // which a tiled chain's CB would place in another mip.
        let (pw, ph) = self.pass_extent;
        g.regs(r::PA_SC_SCREEN_SCISSOR_TL, &[0, pw.min(0x4000) | ph.min(0x4000) << 16]);
        g.regs(r::PA_SC_GENERIC_SCISSOR_TL, &[1 << 31, 0x4000 | 0x4000 << 16]);
        g.regs(r::PA_SC_WINDOW_SCISSOR_TL, &[tl | 1 << 31, br]);
        g.reg(r::PA_SC_WINDOW_OFFSET, 0);
    }

    fn gfx10_viewport_z(&mut self, vp: Viewport) {
        let (zscale, zoffset, zmin, zmax) = self.viewport_z_params(vp);
        self.g.regs(r::PA_CL_VPORT_XSCALE + 16, &[zscale, zoffset]);
        self.g.regs(r::PA_SC_VPORT_ZMIN_0, &[zmin, zmax]);
    }

    /// The GFX10.3 half of [`RenderPassBuilder::set_pipeline`], after the
    /// generation-neutral checks: an NGG passthrough vertex shader
    /// (radv_precompute_registers_hw_ngg) and a wave32 pixel shader.
    pub(super) fn gfx10_set_pipeline(
        &mut self,
        s: &GraphicsPipelineState,
    ) -> Result<&mut Self, &'static str> {
        if s.vs_scratch || s.ps_scratch || s.scratch.is_some() {
            return Err("shader scratch is not implemented for RDNA2 (gfx1036) yet");
        }
        if s.vs_lds_bytes != 0 {
            return Err("vertex shaders using LDS are not implemented for RDNA2 (gfx1036) yet");
        }
        // RSRC1_PS.VGPRS is 6 bits: 256 VGPRs in granules of 4 (wave64) or 8.
        if !(1..=256).contains(&s.ps_vgprs) {
            return Err("a gfx1036 pixel shader needs 1 to 256 VGPRs");
        }
        if s.ps_primitive_id {
            return Err("gl_PrimitiveID in pixel shaders is not implemented for RDNA2 (gfx1036) yet");
        }
        if s.ps_writes_sample_mask {
            return Err("pixel shader sample-mask exports are not implemented for RDNA2 (gfx1036) yet");
        }
        for i in 0..MAX_COLOR_ATTACHMENTS {
            if s.ps_fp16_export_mask & (1 << i) != 0 {
                let fmt = self.color_formats.get(i).copied().unwrap_or(ColorFormat::Unused);
                if i >= self.num_color_attachments || !fmt.prefers_fp16_export() {
                    return Err("ps_fp16_export_mask set for an unbound or incompatible color attachment");
                }
            }
        }

        let bias_en = u32::from(s.depth_stencil.depth_bias.is_some());
        let (cull_front, cull_back) = match s.rasterizer.cull_mode {
            CullMode::None => (0u32, 0u32),
            CullMode::Front => (1, 0),
            CullMode::Back => (0, 1),
            CullMode::FrontAndBack => (1, 1),
        };
        let poly_mode = u32::from(s.rasterizer.polygon_mode != PolygonMode::Fill);
        let ptype = s.rasterizer.polygon_mode as u32;
        self.g.reg(
            r::PA_SU_SC_MODE_CNTL,
            cull_front
                | cull_back << 1
                | (s.rasterizer.front_face as u32) << 2
                | poly_mode << 3
                | ptype << 5
                | ptype << 8
                | bias_en << 11
                | bias_en << 12
                | u32::from(s.rasterizer.provoking_vertex_last) << 19
                | u32::from(s.primitive_restart_enable) << 21,
        );
        let depth_clip_en = s
            .rasterizer
            .depth_clip_enable
            .unwrap_or(!s.rasterizer.depth_clamp_enable);
        let zclip_disable = u32::from(!depth_clip_en);
        self.g.reg(
            r::PA_CL_CLIP_CNTL,
            u32::from(!s.rasterizer.negative_one_to_one) << 19
                | 1 << 24
                | u32::from(s.rasterizer.rasterizer_discard_enable) << 22
                | zclip_disable << 26
                | zclip_disable << 27,
        );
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
                self.gfx10_viewport_z(vp);
            }
        }

        // Depth and stencil. Without a depth target the DB tests nothing,
        // and without a stencil plane the stencil test passes (Vulkan:
        // no stencil attachment, no stencil test).
        let ds = &s.depth_stencil;
        let has_stencil = self.depth_format.is_some_and(DepthStencilFormat::has_stencil);
        let stencil_on = ds.stencil_test_enable && has_stencil;
        let (front, back) = if stencil_on {
            (ds.front, ds.back)
        } else {
            let off = StencilFaceState { compare_op: CompareOp::Always, ..ds.front };
            (off, off)
        };
        let depth_ctrl = if self.depth_format.is_some() {
            u32::from(stencil_on)
                | u32::from(ds.depth_test_enable) << 1
                | u32::from(ds.depth_write_enable) << 2
                | u32::from(ds.depth_bounds_test_enable) << 3
                | (ds.depth_compare_op as u32) << 4
                | u32::from(stencil_on) << 7 // BACKFACE_ENABLE
                | (front.compare_op as u32) << 8
                | (back.compare_op as u32) << 20
        } else {
            0
        };
        self.g.reg(r::DB_DEPTH_CONTROL, depth_ctrl);
        let stencil_ctrl = if stencil_on {
            front.fail_op as u32
                | (front.pass_op as u32) << 4
                | (front.depth_fail_op as u32) << 8
                | (back.fail_op as u32) << 12
                | (back.pass_op as u32) << 16
                | (back.depth_fail_op as u32) << 20
        } else {
            0
        };
        self.g.reg(r::DB_STENCIL_CONTROL, stencil_ctrl);
        self.gfx10_stencil = [
            [front.reference, front.compare_mask, front.write_mask],
            [back.reference, back.compare_mask, back.write_mask],
        ];
        self.gfx10_emit_stencil_refmask();
        self.gfx10_depth_bounds(ds.min_depth_bounds, ds.max_depth_bounds);
        self.emit_depth_bias(ds.depth_bias, self.depth_format);

        // Topology and primitive restart.
        self.g.packet(
            op::SET_UCONFIG_REG_INDEX,
            &[((r::VGT_PRIMITIVE_TYPE - UC_BASE) / 4) | 1 << 28, s.topology as u32],
        );
        self.g
            .reg(r::GE_MULTI_PRIM_IB_RESET_EN, u32::from(s.primitive_restart_enable));
        self.g
            .reg(r::VGT_MULTI_PRIM_IB_RESET_INDX, s.primitive_restart_index);
        let out_prim = match s.topology {
            PrimitiveTopology::PointList => 0,
            PrimitiveTopology::LineList | PrimitiveTopology::LineStrip => 1,
            _ => 2, // TRISTRIP
        };
        self.g.reg(r::VGT_GS_OUT_PRIM_TYPE, out_prim);

        // Blending and colour masks.
        let mut target_mask = 0u32;
        let mut shader_mask = 0u32;
        let mut spi_col_fmt = 0u32;
        let (mut sx_downconvert, mut sx_epsilon) = (0u32, 0u32);
        // SX_MRTn_BLEND_OPT: COLOR_COMB_FCN and ALPHA_COMB_FCN
        // OPT_COMB_BLEND_DISABLED for a target that does not blend, so RB+
        // can bypass the blender (radv's value); no optimisation (0) for
        // one that does.
        const SX_BLEND_DISABLED: u32 = 6 << 8 | 6 << 24;
        let mut sx_blend_opt = [SX_BLEND_DISABLED; 8];
        let mut sx_blend_opt_control = 0u32;
        let mut dual_source = false;
        for i in 0..self.num_color_attachments {
            let fmt = self.color_formats.get(i).copied().unwrap_or(ColorFormat::Unused);
            let reg = r::CB_BLEND0_CONTROL + 4 * i as u32;
            if fmt == ColorFormat::Unused {
                self.g.reg(reg, 0);
                continue;
            }
            let b = s.blend_attachments.get(i).copied().unwrap_or_default();
            target_mask |= u32::from(b.color_write_mask & 0xf) << (4 * i);
            shader_mask |= 0xf << (4 * i);
            let val = if !s.logic_op_enable && !fmt.is_integer() && b.blend_enable {
                blend_factor10(b.src_color_blend_factor)
                    | (b.color_blend_op as u32) << 5
                    | blend_factor10(b.dst_color_blend_factor) << 8
                    | blend_factor10(b.src_alpha_blend_factor) << 16
                    | (b.alpha_blend_op as u32) << 21
                    | blend_factor10(b.dst_alpha_blend_factor) << 24
                    | 1 << 29 // SEPARATE_ALPHA_BLEND
                    | 1 << 30 // ENABLE
            } else {
                0
            };
            self.g.reg(reg, val);
            if val != 0 {
                sx_blend_opt[i] = 0;
                // RB+ breaks with dual-source blending (radeonsi's
                // DISABLE_DUAL_QUAD rule, with logic ops below).
                dual_source |= [
                    b.src_color_blend_factor,
                    b.dst_color_blend_factor,
                    b.src_alpha_blend_factor,
                    b.dst_alpha_blend_factor,
                ]
                .iter()
                .any(|f| {
                    matches!(
                        f,
                        BlendFactor::Src1Color | BlendFactor::OneMinusSrc1Color | BlendFactor::Src1Alpha | BlendFactor::OneMinusSrc1Alpha
                    )
                });
            }
            // SX_BLEND_OPT_CONTROL: the SX may not test a channel group the
            // write mask leaves out (ac_set_sx_downconvert_state_for_mrt).
            // One-channel formats count their channel as alpha.
            let one_channel = matches!(fmt.cb_color_info() & 0x1f, 1 | 2 | 4);
            let mask = b.color_write_mask & 0xf;
            let has_alpha = mask & 8 != 0;
            let has_rgb = !one_channel && mask & 7 != 0;
            if !has_rgb {
                sx_blend_opt_control |= 1 << (4 * i);
            }
            if !has_alpha {
                sx_blend_opt_control |= 2 << (4 * i);
            }
            let spi = if s.ps_fp16_export_mask & (1 << i) != 0 {
                // FP16_ABGR (EXP COMPR), and RB+'s down-conversion of it.
                sx_downconvert |= fmt.sx_ps_downconvert_fp16() << (4 * i);
                sx_epsilon |= fmt.sx_blend_opt_epsilon_fp16() << (4 * i);
                4
            } else {
                match (fmt.spi_shader_col_format(), s.ps_col_export_comps[i]) {
                    (0, _) => 0,
                    (1, 0 | 1) => 1,
                    (2, 0 | 1 | 2) => 2,
                    _ => 9,
                }
            };
            spi_col_fmt |= spi << (4 * i);
        }
        // A discard with nothing exported (`set_gfx10_kill_export`): MRT0 is
        // 32_R to the SPI and the SX, over a COLOR_32 FLOAT MRT0 as radv
        // sets it. CB_SHADER_MASK stays 0 and the CB off: no colour lands.
        if self.gfx10_kill_export && s.ps_uses_kill && !s.ps_writes_depth && spi_col_fmt == 0 {
            spi_col_fmt = 1;
            sx_downconvert = 1;
            self.g.reg(r::CB_COLOR0_INFO, 4 << 2 | 7 << 8);
        }
        self.g.regs(r::SX_MRT0_BLEND_OPT, &sx_blend_opt);
        self.g.reg(r::SX_BLEND_OPT_CONTROL, sx_blend_opt_control);
        self.g.reg(r::SX_PS_DOWNCONVERT, sx_downconvert);
        self.g.reg(r::SX_BLEND_OPT_EPSILON, sx_epsilon);
        self.g.reg(r::CB_TARGET_MASK, target_mask);
        self.g.reg(r::CB_SHADER_MASK, shader_mask);
        self.g.reg(r::SPI_SHADER_COL_FORMAT, spi_col_fmt);
        let any_active_color = self.color_formats.iter().any(|&f| f != ColorFormat::Unused);
        let rop3 = if s.logic_op_enable { s.logic_op.rop3() } else { LogicOp::Copy.rop3() };
        self.g.reg(
            r::CB_COLOR_CONTROL,
            // DISABLE_DUAL_QUAD for logic ops and dual-source blending.
            u32::from(s.logic_op_enable || dual_source) | u32::from(any_active_color) << 4 | rop3 << 16,
        );
        self.g.regs(r::CB_BLEND_RED, &s.blend_constants.map(f32::to_bits));

        // Vertex shader on the NGG stage, passthrough: the GE packs each
        // primitive into v0, which the shader exports. Wave32; GS VGPRs
        // v0-v4, ES VGPRs from v5 (vertex id; instance id v8).
        let vs_user = s.vs_user_sgprs.len() as u32;
        self.g.reg(r::SPI_SHADER_PGM_LO_ES, (s.vs_va >> 8) as u32);
        self.g.reg(r::SPI_SHADER_PGM_HI_ES, (s.vs_va >> 40) as u32);
        self.g.reg(
            r::SPI_SHADER_PGM_RSRC1_GS,
            (s.vs_vgprs - 1) / 8 | 0xc0 << 12 | 1 << 21 | 3 << 29, // DX10_CLAMP, GS_VGPR_COMP_CNT 3
        );
        self.g
            .reg(r::SPI_SHADER_PGM_RSRC2_GS, vs_user << 1 | 3 << 16); // ES_VGPR_COMP_CNT 3
        self.g.shader_mask(r::SPI_SHADER_PGM_RSRC3_GS, 0xffff | 0x3f << 16);
        self.g.shader_mask(r::SPI_SHADER_PGM_RSRC4_GS, 0xffff);
        self.g.reg(r::GE_PC_ALLOC, 0);
        if !s.vs_user_sgprs.is_empty() {
            self.g.regs(r::SPI_SHADER_USER_DATA_GS_0, &s.vs_user_sgprs);
        }
        // VS_EXPORT_COUNT (params - 1), or NO_PC_EXPORT.
        self.g.reg(
            r::SPI_VS_OUT_CONFIG,
            if s.vs_export_count == 0 {
                1 << 7
            } else {
                u32::from(s.vs_export_count - 1) << 1
            },
        );
        self.g.regs(r::SPI_SHADER_IDX_FORMAT, &[1, 4]); // IDX0 1COMP, POS0 4COMP
        self.g.reg(r::PA_CL_VS_OUT_CNTL, 0);
        self.g.reg(r::VGT_GS_INSTANCE_CNT, 1 << 2);
        self.g.reg(r::VGT_PRIMITIVEID_EN, 0);
        self.g.reg(r::VGT_REUSE_OFF, u32::from(self.gfx10_reuse_off));
        self.g.reg(r::GE_MAX_OUTPUT_PER_SUBGROUP, SUBGRP);
        self.g.reg(r::GE_NGG_SUBGRP_CNTL, 1); // PRIM_AMP_FACTOR 1
        self.g
            .reg(r::VGT_GS_ONCHIP_CNTL, SUBGRP | SUBGRP << 11 | SUBGRP << 22);
        self.g.reg(r::GE_CNTL, SUBGRP | SUBGRP << 9 | u32::from(self.gfx10_break_wave_at_eoi) << 18);
        // ES_EN REAL, PRIMGEN_EN, MAX_PRIMGRP_IN_WAVE 2, GS_W32_EN,
        // PRIMGEN_PASSTHRU_EN (the shader sends GS_ALLOC_REQ itself).
        self.g.reg(
            r::VGT_SHADER_STAGES_EN,
            2 << 3 | 1 << 13 | 2 << 15 | 1 << 22 | u32::from(self.gfx10_vs_w32_en) << 23 | 1 << 25,
        );

        // Pixel shader, wave32.
        let ps_user = s.ps_user_sgprs.len() as u32;
        let ps_lds = s.ps_lds_bytes.div_ceil(crate::LDS_SIZE_UNIT);
        self.g.reg(r::SPI_SHADER_PGM_LO_PS, (s.ps_va >> 8) as u32);
        self.g.reg(r::SPI_SHADER_PGM_HI_PS, (s.ps_va >> 40) as u32);
        self.g.reg(
            r::SPI_SHADER_PGM_RSRC1_PS,
            // VGPRS in granules of 8 for wave32, 4 for wave64 (radv).
            (s.ps_vgprs - 1) / if s.ps_wave32 { 8 } else { 4 } | 0xc0 << 12 | 1 << 21,
        );
        self.g
            .reg(r::SPI_SHADER_PGM_RSRC2_PS, ps_user << 1 | ps_lds << 8);
        if !s.ps_user_sgprs.is_empty() {
            self.g.regs(r::SPI_SHADER_USER_DATA_PS_0, &s.ps_user_sgprs);
        }
        let ps_ena = if s.ps_input_ena == 0 { 1 << 1 } else { s.ps_input_ena };
        self.g.regs(r::SPI_PS_INPUT_ENA, &[ps_ena, ps_ena]);
        let cntls: Vec<u32> = s
            .varyings
            .iter()
            .map(|v| u32::from(v.vs_param_index & 0x3f) | u32::from(v.interp == VaryingInterp::Flat) << 10)
            .collect();
        if !cntls.is_empty() {
            self.g.regs(r::SPI_PS_INPUT_CNTL_0, &cntls);
        }
        // NUM_INTERP, PS_W32_EN (clear for a wave64 pixel shader).
        self.g
            .reg(r::SPI_PS_IN_CONTROL, (cntls.len() as u32 & 0x3f) | u32::from(s.ps_wave32) << 15);
        // FRONT_FACE_ALL_BITS 0: the front-face VGPR is a float whose sign
        // says front, which the compiler tests with V_CMP_LT_F32 0 < f (as
        // RADV does); all bits would make it the integer 1, a denormal.
        self.g.reg(r::SPI_BARYC_CNTL, 0);
        // gl_FragDepth is MRTZ's red channel (SPI_SHADER_32_R).
        self.g.reg(r::SPI_SHADER_Z_FORMAT, u32::from(s.ps_writes_depth));
        self.g.reg(
            r::DB_SHADER_CONTROL,
            // Z_EXPORT_ENABLE, Z_ORDER, KILL_ENABLE; a shader that writes
            // memory runs even where the hierarchical test fails or it
            // exports nothing (EXEC_ON_HIER_FAIL, EXEC_ON_NOOP), as radv
            // sets them: else a pixel shader with no colour target written
            // and no depth export is never run.
            u32::from(s.ps_writes_depth)
                | if self.gfx10_late_z { 0 } else { s.z_order() << 4 }
                | u32::from(s.ps_uses_kill) << 6
                | u32::from(s.ps_writes_memory) * (1 << 9 | 1 << 10),
        );

        self.vs_base_vertex_sgpr_offset = s.vs_base_vertex_sgpr_offset;
        self.vs_draw_index_sgpr_offset = s.vs_draw_index_sgpr_offset;
        self.vs_view_index_sgpr_offset = s.vs_view_index_sgpr_offset;
        self.ps_view_index_sgpr_offset = s.ps_view_index_sgpr_offset;
        self.has_pipeline = true;
        self.reset_draw_state_cache();
        Ok(self)
    }

    /// `SPI_SHADER_USER_DATA_GS_0` for this builder's generation.
    /// `DB_STENCILREFMASK` and `_BF` from the faces' last reference,
    /// compare mask and write mask (`STENCILOPVAL` 1, for the INC/DEC ops).
    pub(super) fn gfx10_emit_stencil_refmask(&mut self) {
        let word = |[r, m, w]: [u8; 3]| u32::from(r) | u32::from(m) << 8 | u32::from(w) << 16 | 1 << 24;
        let [f, b] = self.gfx10_stencil;
        self.g.reg(r::DB_STENCILREFMASK, word(f));
        self.g.reg(r::DB_STENCILREFMASK_BF, word(b));
    }

    pub(super) fn gfx10_depth_bounds(&mut self, min_z: f32, max_z: f32) {
        self.g.reg(r::DB_DEPTH_BOUNDS_MIN, min_z.to_bits());
        self.g.reg(r::DB_DEPTH_BOUNDS_MAX, max_z.to_bits());
    }

    pub(super) fn user_data_gs_0(&self) -> u32 {
        if self.gfx10 {
            r::SPI_SHADER_USER_DATA_GS_0
        } else {
            SPI_SHADER_USER_DATA_GS_0
        }
    }

    /// `SPI_SHADER_USER_DATA_PS_0` for this builder's generation.
    pub(super) fn user_data_ps_0(&self) -> u32 {
        if self.gfx10 {
            r::SPI_SHADER_USER_DATA_PS_0
        } else {
            SPI_SHADER_USER_DATA_PS_0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Every register write in a stream, the last value winning, and the
    /// opcodes in order.
    fn decode(dw: &[u32]) -> (HashMap<u32, u32>, Vec<u32>) {
        let mut regs = HashMap::new();
        let mut ops = Vec::new();
        let mut i = 0;
        while i < dw.len() {
            let h = dw[i];
            assert_eq!(h >> 30, 3, "type-3 header at {i}");
            let opc = (h >> 8) & 0xff;
            let n = ((h >> 16) & 0x3fff) as usize + 1;
            let body = &dw[i + 1..i + 1 + n];
            ops.push(opc);
            let base = match opc {
                0x76 | 0x9b => Some(SH_BASE),
                0x69 => Some(CTX_BASE),
                0x79 | 0x7a => Some(UC_BASE),
                _ => None,
            };
            if let Some(base) = base {
                let off = (body[0] & 0xffff) * 4 + base;
                for (k, v) in body[1..].iter().enumerate() {
                    regs.insert(off + 4 * k as u32, *v);
                }
            }
            i += 1 + n;
        }
        (regs, ops)
    }

    fn pass(w: u32, h: u32) -> RenderPassDesc {
        RenderPassDesc {
            rings_va: RING_ALIGN,
            width: w,
            height: h,
            color_attachments: vec![ColorAttachment {
                va: 0x10_0000,
                width: w,
                height: h,
                pitch_bytes: 256,
                format: ColorFormat::Rgba8Unorm,
                ..ColorAttachment::default()
            }],
            ..RenderPassDesc::default()
        }
    }

    fn pipeline() -> GraphicsPipelineState {
        GraphicsPipelineState {
            vs_va: 0x20_0000,
            ps_va: 0x20_0400,
            vs_vgprs: 12,
            ps_vgprs: 8,
            vs_user_sgprs: vec![0, 0, 0x30_0000, 0],
            vs_export_count: 1,
            varyings: vec![VaryingDesc {
                vs_param_index: 0,
                interp: VaryingInterp::Smooth,
            }],
            ps_input_ena: 1 << 1,
            vs_base_vertex_sgpr_offset: Some(0),
            ..GraphicsPipelineState::default()
        }
    }

    /// The state the hand-built gfx1036 triangle drew pixel-exact with
    /// (tri10_build), for the registers a Vulkan triangle shares with it.
    #[test]
    fn gfx10_triangle_matches_the_hardware_tested_state() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.set_pipeline(&pipeline()).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, ops) = decode(&b.into_dwords().unwrap());

        assert_eq!(ops[0], op::CONTEXT_CONTROL);
        assert_eq!(ops[1], op::CLEAR_STATE);
        assert_eq!(regs[&r::GE_MULTI_PRIM_IB_RESET_EN], 0);
        assert_eq!(regs[&r::VGT_SHADER_STAGES_EN], 2 << 3 | 1 << 13 | 2 << 15 | 1 << 22 | 1 << 25);
        assert_eq!(regs[&r::GE_CNTL], 128 | 128 << 9);
        assert_eq!(regs[&r::VGT_GS_ONCHIP_CNTL], 128 | 128 << 11 | 128 << 22);
        assert_eq!(regs[&r::SPI_SHADER_PGM_LO_ES], 0x2000);
        assert_eq!(regs[&r::SPI_SHADER_PGM_LO_PS], 0x2004);
        assert_eq!(regs[&r::SPI_SHADER_PGM_RSRC1_GS], 1 | 0xc0 << 12 | 1 << 21 | 3 << 29);
        assert_eq!(regs[&r::SPI_SHADER_PGM_RSRC2_GS], 4 << 1 | 3 << 16);
        assert_eq!(regs[&(r::SPI_SHADER_USER_DATA_GS_0 + 8)], 0x30_0000);
        assert_eq!(regs[&r::SPI_VS_OUT_CONFIG], 0);
        assert_eq!(regs[&r::SPI_PS_IN_CONTROL], 1 | 1 << 15);
        assert_eq!(regs[&r::SPI_PS_INPUT_CNTL_0], 0);
        assert_eq!(regs[&r::SPI_SHADER_COL_FORMAT], 9);
        assert_eq!(regs[&r::CB_COLOR0_BASE], 0x1000);
        assert_eq!(regs[&r::CB_COLOR0_INFO], 10 << 2 | 1 << 15 | 1 << 17);
        assert_eq!(regs[&r::CB_COLOR0_ATTRIB2], 7 | 7 << 14);
        assert_eq!(regs[&r::CB_COLOR0_ATTRIB3], 1 << 24);
        assert_eq!(regs[&r::SPI_BARYC_CNTL], 0, "front face as a signed float");
        assert_eq!(regs[&r::CB_TARGET_MASK], 0xf);
        assert_eq!(regs[&r::PA_CL_VPORT_XSCALE], 4.0_f32.to_bits());
        assert_eq!(regs[&r::PA_SC_WINDOW_SCISSOR_TL], 1 << 31);
        assert_eq!(regs[&(r::PA_SC_WINDOW_SCISSOR_TL + 4)], 8 | 8 << 16);
        assert_eq!(regs[&r::PA_SC_BINNER_CNTL_0], 2 | 1 << 18 | 63 << 19 | 1 << 27);
        assert_eq!(regs[&r::PA_SC_BINNER_CNTL_1], 15 | 1023 << 16);
        // Binning on: radv's gfx1036 words.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true).set_gfx10_binning(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.end_render_pass().unwrap();
        let (on, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(on[&r::PA_SC_BINNER_CNTL_0], 0x19fc_00a0);
        assert_eq!(on[&r::PA_SC_BINNER_CNTL_1], 84 | 1023 << 16);
        // 4x passes are refused on gfx1036 before any binning state; when
        // they come, the binner takes the disabled word (gfx10_begin) until
        // a radv 4x capture gives the bin size.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true).set_gfx10_binning(true);
        let mut d = pass(8, 8);
        d.sample_count = 4;
        d.color_attachments[0].sample_count = 4;
        d.color_attachments[0].pitch_bytes = 0;
        assert!(b.begin_render_pass(&d).is_err());
        assert_eq!(regs[&r::VGT_PRIMITIVE_TYPE], 4);
        assert!(ops.contains(&op::DRAW_INDEX_AUTO));
        // Nothing lands in a GFX12-only register: the GFX12 PS export
        // config is not GFX10 state.
        assert!(!regs.contains_key(&SPI_SHADER_GS_OUT_CONFIG_PS));
    }

    /// An FP16 export to an RGBA8 target: FP16_ABGR and RB+'s 8-bit
    /// down-conversion, as radv's gfx1036 stream has them; a mask bit for a
    /// target that has no FP16 path is refused.
    /// A wave64 pixel shader: PS_W32_EN clear and VGPRS in granules of 4,
    /// as radv programs gfx1036 by default; wave32 keeps granules of 8.
    #[test]
    fn gfx10_ge_tests_override() {
        let regs_for = |on: bool| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true).set_gfx10_ge_tests(on, on, on);
            b.begin_render_pass(&pass(8, 8)).unwrap();
            b.set_pipeline(&pipeline()).unwrap();
            b.end_render_pass().unwrap();
            decode(&b.into_dwords().unwrap()).0
        };
        // A builder left alone keeps vertex reuse off.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.set_pipeline(&pipeline()).unwrap();
        b.end_render_pass().unwrap();
        assert_eq!(decode(&b.into_dwords().unwrap()).0[&r::VGT_REUSE_OFF], 1);
        let d = regs_for(false);
        assert_eq!(d[&r::GE_CNTL], 128 | 128 << 9);
        assert_eq!(d[&r::VGT_REUSE_OFF], 0);
        assert_eq!(d[&r::VGT_SHADER_STAGES_EN] & 1 << 23, 0);
        let o = regs_for(true);
        assert_eq!(o[&r::GE_CNTL], 128 | 128 << 9 | 1 << 18);
        assert_eq!(o[&r::VGT_REUSE_OFF], 1);
        assert_eq!(o[&r::VGT_SHADER_STAGES_EN] & 1 << 23, 1 << 23);
    }

    #[test]
    fn gfx10_db_tests_override() {
        let regs_for = |over: u32, late: bool| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true).set_gfx10_db_tests(over, late);
            b.begin_render_pass(&pass(8, 8)).unwrap();
            b.set_pipeline(&pipeline()).unwrap();
            b.end_render_pass().unwrap();
            decode(&b.into_dwords().unwrap()).0
        };
        let d = regs_for(0, false);
        assert_eq!(d[&r::DB_RENDER_OVERRIDE], 0);
        assert_eq!(d[&r::DB_SHADER_CONTROL] >> 4 & 3, 1, "EARLY_Z_THEN_LATE_Z");
        let o = regs_for(0x2a, true);
        assert_eq!(o[&r::DB_RENDER_OVERRIDE], 0x2a);
        assert_eq!(o[&r::DB_SHADER_CONTROL] >> 4 & 3, 0, "LATE_Z");
    }

    #[test]
    fn gfx10_wave64_pixel_shader() {
        let regs_for = |wave32: bool, vgprs: u32| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            b.begin_render_pass(&pass(8, 8)).unwrap();
            let mut s = pipeline();
            s.ps_wave32 = wave32;
            s.ps_vgprs = vgprs;
            b.set_pipeline(&s).unwrap();
            b.end_render_pass().unwrap();
            decode(&b.into_dwords().unwrap()).0
        };
        let w64 = regs_for(false, 24);
        assert_eq!(w64[&r::SPI_PS_IN_CONTROL] & 1 << 15, 0, "PS_W32_EN clear");
        assert_eq!(w64[&r::SPI_SHADER_PGM_RSRC1_PS] & 0x3f, 5, "(24 - 1) / 4");
        let w64_max = regs_for(false, 256);
        assert_eq!(w64_max[&r::SPI_SHADER_PGM_RSRC1_PS] & 0x3ff, 63, "VGPRS 63, SGPRS untouched");
        for bad in [0, 257] {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            b.begin_render_pass(&pass(8, 8)).unwrap();
            let mut s = pipeline();
            s.ps_wave32 = false;
            s.ps_vgprs = bad;
            assert!(b.set_pipeline(&s).is_err(), "{bad} VGPRs");
        }
        let w32 = regs_for(true, 24);
        assert_eq!(w32[&r::SPI_PS_IN_CONTROL] & 1 << 15, 1 << 15);
        assert_eq!(w32[&r::SPI_SHADER_PGM_RSRC1_PS] & 0x3f, 2, "(24 - 1) / 8");
    }

    #[test]
    fn gfx10_in_pass_barrier_breaks_the_batch_and_waits_for_pixels() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true).set_gfx10_binning(true);
        assert!(b.gfx10_in_pass_barrier(false).is_err(), "outside a pass");
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.gfx10_in_pass_barrier(false).unwrap();
        b.end_render_pass().unwrap();
        let dw = b.into_dwords().unwrap();
        let ev = |e: u32| [3 << 30 | (op::EVENT_WRITE as u32) << 8, e];
        let want: Vec<u32> = ev(14).into_iter().chain(ev(16 | 4 << 8)).collect();
        let at = dw.windows(4).position(|w| w == want.as_slice()).expect("BREAK_BATCH then PS_PARTIAL_FLUSH");
        let acq = dw[at + 4];
        assert_eq!((acq >> 8) & 0xff, op::ACQUIRE_MEM as u32, "then ACQUIRE_MEM");
        assert_eq!(dw[at + 11], 1 << 7 | 1 << 8 | 1 << 9, "GLK, GLV and GL1 invalidated");
        let mut g12 = RenderPassBuilder::new();
        assert!(g12.gfx10_in_pass_barrier(false).is_err(), "gfx10 only");
        // From the colour output: the CB written back, then acquire_all.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let before = b.g.0.dw.len();
        b.gfx10_in_pass_barrier(true).unwrap();
        let mut acq = Blob::default();
        acq.acquire_all();
        let tail: Vec<u32> = b.g.0.dw[before..].to_vec();
        let want: Vec<u32> = [ev(14), ev(16 | 4 << 8), ev(22)].concat().into_iter().chain(acq.dw.iter().copied()).collect();
        assert_eq!(tail, want, "BREAK_BATCH, PS_PARTIAL_FLUSH, CACHE_FLUSH_AND_INV, acquire_all");
    }

    #[test]
    fn gfx10_fp16_export_turns_on_rb_plus() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let mut s = pipeline();
        s.ps_fp16_export_mask = 1;
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::SPI_SHADER_COL_FORMAT], 4);
        assert_eq!(regs[&r::SX_PS_DOWNCONVERT], 5);
        assert_eq!(regs[&r::SX_BLEND_OPT_EPSILON], 6);
        assert_eq!(regs[&r::SX_MRT0_BLEND_OPT], 0x0600_0600);

        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let mut s = pipeline();
        s.ps_fp16_export_mask = 2;
        assert!(b.set_pipeline(&s).is_err());

        // A blending target gets no SX blend optimisation.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let mut s = pipeline();
        s.blend_attachments = vec![BlendAttachmentState { blend_enable: true, ..Default::default() }];
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_ne!(regs[&r::CB_BLEND0_CONTROL], 0);
        assert_eq!(regs[&r::SX_MRT0_BLEND_OPT], 0);
        assert_eq!(regs[&(r::SX_MRT0_BLEND_OPT + 4)], 0x0600_0600);
        assert_eq!(regs[&r::CB_COLOR_CONTROL] & 1, 0, "dual quad stays on");

        // Dual-source blending turns RB+'s dual quad off; an R|A write mask
        // stops the SX testing neither group (R counts as RGB here).
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let mut s = pipeline();
        s.blend_attachments = vec![BlendAttachmentState {
            blend_enable: true,
            src_color_blend_factor: BlendFactor::Src1Color,
            color_write_mask: 0b1001,
            ..Default::default()
        }];
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::CB_COLOR_CONTROL] & 1, 1);
        assert_eq!(regs[&r::SX_BLEND_OPT_CONTROL], 0);

        // A G-only mask: the alpha group is left out.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        let mut s = pipeline();
        s.blend_attachments = vec![BlendAttachmentState { color_write_mask: 0b0010, ..Default::default() }];
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::SX_BLEND_OPT_CONTROL], 2);
    }

    #[test]
    fn gfx10_refuses_what_it_cannot_draw_yet() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(128, 128);
        p.color_attachments[0].pitch_bytes = 0;
        p.color_attachments[0].tiled_64kb = true;
        p.color_attachments[0].dcc = true;
        assert!(b.begin_render_pass(&p).err().unwrap().contains("RDNA2"));
        // Tiled without DCC is SW_64KB_R_X; a pitch or an unaligned VA is refused.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        p.color_attachments[0].dcc = false;
        b.begin_render_pass(&p).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::CB_COLOR0_ATTRIB3], 27 << 14 | 1 << 24);
        for (pitch, va) in [(512, 0x10_0000), (0, 0x10_0100)] {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            let mut q = p.clone();
            q.color_attachments[0].pitch_bytes = pitch;
            q.color_attachments[0].va = va;
            assert!(b.begin_render_pass(&q).is_err(), "{pitch} {va:#x}");
        }

        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(8, 8);
        p.color_attachments[0].pitch_bytes = 512;
        assert!(b.begin_render_pass(&p).err().unwrap().contains("RDNA2"));

        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.set_pipeline(&pipeline()).unwrap();
        let e = b.draw_indirect(0x40_0000, 1, 16).err().unwrap();
        assert!(e.contains("RDNA2"));
    }

    /// A tiled target's mip goes to the CB as radv's `ac_init_gfx10_cb_surface`
    /// puts it: MIP_LEVEL in the view, mip 0's extent and MAX_MIP in ATTRIB2.
    #[test]
    fn gfx10_tiled_colour_mips_go_to_the_cb_as_radv_puts_them() {
        let mut p = pass(256, 256);
        p.color_attachments[0].pitch_bytes = 0;
        p.color_attachments[0].tiled_64kb = true;
        p.color_attachments[0].mip_level = 3;
        p.color_attachments[0].mip_levels = 9;
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&p).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::CB_COLOR0_VIEW], 3 << 26);
        // Layer 4 of 6: the base address, the layer named.
        let mut l = p.clone();
        l.color_attachments[0].layer = 4;
        l.color_attachments[0].layers = 6;
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&l).unwrap();
        b.end_render_pass().unwrap();
        let (lr, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(lr[&r::CB_COLOR0_VIEW], 4 | 4 << 13 | 3 << 26);
        assert_eq!(lr[&r::CB_COLOR0_ATTRIB3], 5 | 27 << 14 | 1 << 24);
        assert_eq!(lr[&r::CB_COLOR0_BASE], regs[&r::CB_COLOR0_BASE]);
        for (layer, layers) in [(6, 6), (0, 0)] {
            let mut bad = p.clone();
            bad.color_attachments[0].layer = layer;
            bad.color_attachments[0].layers = layers;
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            assert!(b.begin_render_pass(&bad).is_err(), "layer {layer} of {layers}");
        }
        assert_eq!(regs[&r::CB_COLOR0_ATTRIB2], 255 | 255 << 14 | 8 << 28);
        assert_eq!(regs[&r::CB_COLOR0_ATTRIB3], 27 << 14 | 1 << 24);
        // A pass into mip 1 (128x128) whose app scissor and viewport are
        // mip 0's: the screen scissor keeps every pixel inside the level.
        let mut q = p.clone();
        (q.width, q.height) = (128, 128);
        q.color_attachments[0].mip_level = 1;
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&q).unwrap();
        b.set_viewport_scissor(Viewport::full(256, 256), Scissor::full(256, 256)).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&(r::PA_SC_SCREEN_SCISSOR_TL + 4)], 128 | 128 << 16);
        assert_eq!(regs[&(r::PA_SC_WINDOW_SCISSOR_TL + 4)], 256 | 256 << 16);
        // A mip past the count, a count past 15, and a mip of a linear
        // target are refused.
        for (tiled, mip, mips) in [(true, 9, 9), (true, 0, 16), (true, 0, 0), (false, 1, 2), (false, 0, 2)] {
            let mut q = p.clone();
            q.color_attachments[0].tiled_64kb = tiled;
            q.color_attachments[0].mip_level = mip;
            q.color_attachments[0].mip_levels = mips;
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            assert!(b.begin_render_pass(&q).is_err(), "{tiled} {mip} {mips}");
        }
    }

    /// A D32 depth target in radv's gfx1036 layout (SW_64KB_Z_X, no
    /// HTILE) with a LESS test that writes.
    #[test]
    fn gfx10_htile_fill_flushes_the_db_metadata_first() {
        let mut b = RenderPassBuilder::new();
        assert!(b.htile_fill(0x10_0000, 8192, 0).is_err()); // not gfx10
        b.set_gfx10(true);
        assert!(b.htile_fill(0x10_1000, 8192, 0).is_err()); // misaligned
        assert!(b.htile_fill(0x10_0000, 4096, 0).is_err());
        b.htile_fill(0x10_0000, 16384, 0xffff_fff0).unwrap();
        b.set_depth_htile(Some(DepthHtile { va: 0x10_0000, clear_depth: 1.0, decompress: false })).unwrap();
        let mut p = pass(1000, 600);
        p.color_attachments = vec![];
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            width: 1000,
            height: 600,
            format: DepthStencilFormat::D32Sfloat,
            ..DepthStencilAttachment::default()
        });
        b.begin_render_pass(&p).unwrap();
        b.end_render_pass().unwrap();
        let dw = b.into_dwords().unwrap();
        let op_at = |i: usize| dw[i] >> 8 & 0xff;
        let is_pkt = |i: usize| dw[i] >> 30 == 3;
        let events: Vec<(usize, u32)> =
            (0..dw.len() - 1).filter(|&i| is_pkt(i) && op_at(i) == 0x46).map(|i| (i, dw[i + 1] & 0x3f)).collect();
        let dma = (0..dw.len()).find(|&i| is_pkt(i) && op_at(i) == 0x50).expect("DMA_DATA");
        // DB_CACHE_FLUSH_AND_INV and FLUSH_AND_INV_DB_META before the fill ...
        assert!(events.iter().any(|&(i, e)| i < dma && e == 42));
        assert!(events.iter().any(|&(i, e)| i < dma && e == 44));
        // ... CP_SYNC on it, the clear word, the whole size ...
        assert_eq!(dw[dma + 1] >> 31, 1);
        assert_eq!(dw[dma + 2], 0xffff_fff0);
        assert_eq!(dw[dma + 6] & 0x3ff_ffff, 16384);
        // ... and the DB's metadata invalidated again before the pass.
        assert!(events.iter().filter(|&&(i, e)| i > dma && e == 44).count() >= 2);
    }

    #[test]
    fn gfx10_depth_htile_matches_radv() {
        // radv's 4096x4096 D32 shadow map (dumps-htile, clear 1.0): depth
        // at 0x8001_0020_0000, HTILE 64 MiB on.
        let dwords = |clear: f32, decompress: bool| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            let mut p = pass(4096, 4096);
            p.color_attachments = vec![];
            p.depth_stencil = Some(DepthStencilAttachment {
                z_read_va: 0x8001_0020_0000,
                z_write_va: 0x8001_0020_0000,
                width: 4096,
                height: 4096,
                format: DepthStencilFormat::D32Sfloat,
                ..DepthStencilAttachment::default()
            });
            b.set_depth_htile(Some(DepthHtile { va: 0x8001_0420_0000, clear_depth: clear, decompress })).unwrap();
            b.begin_render_pass(&p).unwrap();
            b.end_render_pass().unwrap();
            b.into_dwords().unwrap()
        };
        let dw = dwords(1.0, false);
        let (regs, _) = decode(&dw);
        assert_eq!(regs[&r::DB_Z_INFO], 0xa280_0983);
        assert_eq!(regs[&r::DB_HTILE_SURFACE], 0x0004_0002);
        assert_eq!(regs[&r::DB_HTILE_DATA_BASE], 0x0104_2000);
        assert_eq!(regs[&r::DB_HTILE_DATA_BASE_HI], 0x80);
        assert_eq!(regs[&r::DB_DEPTH_CLEAR], 0x3f80_0000);
        assert_eq!(regs[&r::DB_STENCIL_INFO], 0x2000_0000);
        assert_eq!(regs[&r::DB_RENDER_CONTROL], 0x20); // radv: STENCIL_COMPRESS_DISABLE
        // FLUSH_AND_INV_DB_META before the pass and after it.
        let meta = dw.windows(2).filter(|w| w[0] >> 8 & 0xff == 0x46 && w[1] == 44).count();
        assert_eq!(meta, 2);
        // After a fast clear to 0.0, ZRANGE_PRECISION 0 (radv's workaround).
        let (regs, _) = decode(&dwords(0.0, false));
        assert_eq!(regs[&r::DB_Z_INFO], 0x2280_0983);
        assert_eq!(regs[&r::DB_DEPTH_CLEAR], 0);
        // A decompress pass adds DEPTH_COMPRESS_DISABLE (radv's expand).
        let (regs, _) = decode(&dwords(1.0, true));
        assert_eq!(regs[&r::DB_RENDER_CONTROL], 0x60);
        // A stencil format, or no gfx10, is refused.
        let mut b = RenderPassBuilder::new();
        assert!(b.set_depth_htile(Some(DepthHtile { va: 0x2000, clear_depth: 1.0, decompress: false })).is_err());
        b.set_gfx10(true);
        assert!(b.set_depth_htile(Some(DepthHtile { va: 0x2000, clear_depth: 0.5, decompress: false })).is_err());
        b.set_depth_htile(Some(DepthHtile { va: 0x2000, clear_depth: 1.0, decompress: false })).unwrap();
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            stencil_read_va: Some(0x90_0000),
            stencil_write_va: Some(0x90_0000),
            width: 8,
            height: 8,
            format: DepthStencilFormat::D32SfloatS8Uint,
            ..DepthStencilAttachment::default()
        });
        assert!(b.begin_render_pass(&p).is_err());
    }

    #[test]
    fn gfx10_depth_target_and_test() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(64, 64);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            width: 64,
            height: 64,
            format: DepthStencilFormat::D32Sfloat,
            ..DepthStencilAttachment::default()
        });
        b.begin_render_pass(&p).unwrap();
        let mut s = pipeline();
        s.depth_stencil.depth_test_enable = true;
        s.depth_stencil.depth_write_enable = true;
        s.depth_stencil.depth_compare_op = CompareOp::Less;
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        // radv's DB_Z_INFO is 0xa2800983; without HTILE it drops
        // TILE_SURFACE_ENABLE and DECOMPRESS_ON_N_ZPLANES.
        assert_eq!(regs[&r::DB_Z_INFO], 0x8000_0983);
        assert_eq!(regs[&r::DB_STENCIL_INFO], 0x2000_0000);
        assert_eq!(regs[&r::DB_DEPTH_SIZE_XY], 0x003f_003f);
        assert_eq!(regs[&r::DB_Z_WRITE_BASE], 0x8000);
        assert_eq!(regs[&r::DB_DEPTH_CONTROL], 0x0070_0716);
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            stencil_read_va: Some(0x90_0000),
            stencil_write_va: Some(0x90_0000),
            width: 8,
            height: 8,
            format: DepthStencilFormat::D32SfloatS8Uint,
            ..DepthStencilAttachment::default()
        });
        b.begin_render_pass(&p).unwrap();
        let mut s = pipeline();
        s.depth_stencil.stencil_test_enable = true;
        s.depth_stencil.front = StencilFaceState {
            fail_op: StencilOp::Keep,
            pass_op: StencilOp::Replace,
            depth_fail_op: StencilOp::Zero,
            compare_op: CompareOp::Equal,
            compare_mask: 0xf0,
            write_mask: 0x0f,
            reference: 1,
        };
        s.depth_stencil.back = StencilFaceState {
            pass_op: StencilOp::IncrementAndWrap,
            compare_op: CompareOp::Always,
            reference: 2,
            ..s.depth_stencil.front
        };
        b.set_pipeline(&s).unwrap();
        b.draw(3, 1, 0, 0).unwrap();
        // A dynamic reference keeps the masks.
        b.set_dynamic_state(&DynamicState { stencil_reference: Some((7, 9)), ..DynamicState::default() })
            .unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        // STENCIL_8 | SW_64KB_Z_X | ITERATE_FLUSH | TILE_STENCIL_DISABLE.
        assert_eq!(regs[&r::DB_STENCIL_INFO], 0x2000_0981);
        assert_eq!(regs[&r::DB_STENCIL_READ_BASE], 0x9000);
        assert_eq!(regs[&r::DB_STENCIL_WRITE_BASE], 0x9000);
        assert_eq!(regs[&r::DB_Z_READ_BASE], 0x8000);
        assert_eq!(regs[&r::DB_DEPTH_VIEW], 0, "stencil writable");
        // STENCIL_ENABLE, BACKFACE_ENABLE, EQUAL front, ALWAYS back.
        assert_eq!(regs[&r::DB_DEPTH_CONTROL], 1 | 7 << 4 | 1 << 7 | (CompareOp::Equal as u32) << 8 | 7 << 20);
        assert_eq!(regs[&r::DB_STENCIL_CONTROL], 0 | 3 << 4 | 1 << 8 | 0 << 12 | 8 << 16 | 1 << 20);
        assert_eq!(regs[&r::DB_STENCILREFMASK], 7 | 0xf0 << 8 | 0x0f << 16 | 1 << 24);
        assert_eq!(regs[&r::DB_STENCILREFMASK_BF], 9 | 0xf0 << 8 | 0x0f << 16 | 1 << 24);

        // A stencil test with no stencil plane tests nothing.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            width: 8,
            height: 8,
            format: DepthStencilFormat::D32Sfloat,
            ..DepthStencilAttachment::default()
        });
        b.begin_render_pass(&p).unwrap();
        b.set_pipeline(&s).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::DB_DEPTH_CONTROL] & (1 | 1 << 7), 0);
        assert_eq!(regs[&r::DB_STENCIL_CONTROL], 0);
        // A stencil plane off its 64 KiB alignment is refused (the common
        // render-pass check, which gfx10 shares).
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            stencil_read_va: Some(0x90_1000),
            stencil_write_va: Some(0x90_1000),
            width: 8,
            height: 8,
            format: DepthStencilFormat::D32SfloatS8Uint,
            ..DepthStencilAttachment::default()
        });
        assert!(b.begin_render_pass(&p).err().unwrap().contains("stencil"));
        // Dynamic depth bias on gfx10 writes the same PA_SU registers
        // (their GFX10.3 addresses match GFX12's) with D32's encoding:
        // NEG_NUM_DB_BITS -23 and DB_IS_FLOAT_FMT, offset unscaled.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment {
            z_read_va: 0x80_0000,
            z_write_va: 0x80_0000,
            width: 8,
            height: 8,
            format: DepthStencilFormat::D32Sfloat,
            ..DepthStencilAttachment::default()
        });
        b.begin_render_pass(&p).unwrap();
        b.set_pipeline(&pipeline()).unwrap();
        b.set_dynamic_state(&DynamicState {
            depth_bias: Some(DepthBiasState { constant_factor: 3.0, slope_factor: 0.5, clamp: 0.0, ..DepthBiasState::default() }),
            ..DynamicState::default()
        })
        .unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&PA_SU_POLY_OFFSET_DB_FMT_CNTL], ((-23i32) as u32 & 0xff) | 1 << 8);
        assert_eq!(regs[&PA_SU_POLY_OFFSET_FRONT_OFFSET], 3.0f32.to_bits());
        assert_eq!(regs[&PA_SU_POLY_OFFSET_BACK_SCALE], 8.0f32.to_bits());
        // gl_FragDepth: MRTZ red, Z_EXPORT_ENABLE; a sample mask is refused.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&p).unwrap();
        let mut fd = pipeline();
        fd.ps_writes_depth = true;
        b.set_pipeline(&fd).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::SPI_SHADER_Z_FORMAT], 1);
        let mut m = pipeline();
        assert_eq!(m.z_order(), 1);
        m.ps_writes_memory = true;
        assert_eq!(m.z_order(), 0, "a memory write without early tests runs late");
        m.ps_early_fragment_tests = true;
        assert_eq!(m.z_order(), 1);
        // Z_EXPORT_ENABLE and LATE_Z: the test must see the shader's depth.
        assert_eq!(regs[&r::DB_SHADER_CONTROL] & 0x31, 0x01);
        assert_eq!(regs[&r::DB_SHADER_CONTROL] & (3 << 9), 0, "no memory write: no EXEC_ON_*");
        // A memory write: EXEC_ON_HIER_FAIL and EXEC_ON_NOOP.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&p).unwrap();
        let mut mw = pipeline();
        mw.ps_writes_memory = true;
        b.set_pipeline(&mw).unwrap();
        b.end_render_pass().unwrap();
        let (regs, _) = decode(&b.into_dwords().unwrap());
        assert_eq!(regs[&r::DB_SHADER_CONTROL] & (3 << 9 | 3 << 4), 3 << 9, "EXEC_ON_HIER_FAIL, EXEC_ON_NOOP, LATE_Z");
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&p).unwrap();
        fd.ps_writes_sample_mask = true;
        assert!(b.set_pipeline(&fd).is_err());
        // A stencil format without its plane, and D24S8, are refused.
        for (format, sva) in [
            (DepthStencilFormat::D32SfloatS8Uint, None),
            (DepthStencilFormat::D24UnormS8Uint, Some(0x90_0000)),
        ] {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            let mut p = pass(8, 8);
            p.depth_stencil = Some(DepthStencilAttachment {
                z_read_va: 0x80_0000,
                z_write_va: 0x80_0000,
                stencil_read_va: sva,
                stencil_write_va: sva,
                width: 8,
                height: 8,
                format,
                ..DepthStencilAttachment::default()
            });
            assert!(b.begin_render_pass(&p).is_err(), "{format:?}");
        }
    }

    /// The DB plane sizes the backend allocates by the GFX12 SW_64KB_2D rule
    /// are the GFX10.3 SW_64KB_Z_X sizes too: addrlib's 64 KiB block is
    /// 256x256 texels at 1 byte (the stencil plane) and 128x128 at 4
    /// (D32), whatever the swizzle inside the block.
    #[test]
    fn gfx10_z_x_plane_sizes_match_the_allocation_rule() {
        let z_x = |w: u32, h: u32, bw: u32, bh: u32| u64::from(w.div_ceil(bw) * h.div_ceil(bh)) * 65536;
        for (w, h) in [(1, 1), (8, 8), (200, 136), (256, 256), (257, 1), (1920, 1080), (4096, 4096)] {
            assert_eq!(DepthStencilFormat::sw_64kb_2d_stencil_bytes(w, h), Some(z_x(w, h, 256, 256)), "S8 {w}x{h}");
            assert_eq!(DepthStencilFormat::D32Sfloat.sw_64kb_2d_z_bytes(w, h), Some(z_x(w, h, 128, 128)), "D32 {w}x{h}");
        }
    }

    /// Indexed draws use the same packets on GFX10.3 (radv:
    /// `VGT_INDEX_TYPE` by `SET_UCONFIG_REG_INDEX` index 2, `DRAW_INDEX_2`).
    #[test]
    fn gfx10_indexed_draw() {
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&pass(8, 8)).unwrap();
        b.set_pipeline(&pipeline()).unwrap();
        b.draw_indexed(0x40_0000, IndexType::U32, 3, 3, 1, 0).unwrap();
        b.end_render_pass().unwrap();
        let dw = b.into_dwords().unwrap();
        let (regs, ops) = decode(&dw);
        assert_eq!(regs[&r::VGT_INDEX_TYPE], 1);
        assert!(ops.contains(&op::DRAW_INDEX_2));
        let at = dw
            .windows(6)
            .position(|w| (w[0] >> 8) & 0xff == op::DRAW_INDEX_2)
            .unwrap();
        assert_eq!(&dw[at + 1..at + 6], &[3, 0x40_0000, 0, 3, 0]);
    }

    #[test]
    fn gfx10_blend_factors_skip_the_two_gfx11_dropped() {
        assert_eq!(blend_factor10(BlendFactor::SrcAlphaSaturate), 10);
        assert_eq!(blend_factor10(BlendFactor::ConstantColor), 13);
        assert_eq!(blend_factor10(BlendFactor::OneMinusConstantAlpha), 20);
    }

    /// A depth-only draw whose pixel shader discards has export memory
    /// (else EXEC is ignored and the discarded pixels write depth); one
    /// that does not discard, one that exports depth, and one with the
    /// switch off have none, and a later pipeline takes it away again.
    #[test]
    fn gfx10_depth_only_discard_has_export_memory() {
        let mut d = pass(8, 8);
        d.color_attachments = vec![];
        d.depth_stencil = Some(DepthStencilAttachment { z_read_va: 0x40_0000, z_write_va: 0x40_0000, width: 8, height: 8, ..DepthStencilAttachment::default() });
        let regs = |on: bool, pipes: &[GraphicsPipelineState]| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true).set_gfx10_kill_export(on);
            b.begin_render_pass(&d).unwrap();
            for p in pipes {
                b.set_pipeline(p).unwrap();
            }
            b.end_render_pass().unwrap();
            decode(&b.into_dwords().unwrap()).0
        };
        let plain = GraphicsPipelineState { blend_attachments: vec![], ..pipeline() };
        let kill = GraphicsPipelineState { ps_uses_kill: true, ..plain.clone() };
        let k = regs(true, &[kill.clone()]);
        assert_eq!(k[&r::SPI_SHADER_COL_FORMAT], 1, "32_R");
        assert_eq!(k[&r::SX_PS_DOWNCONVERT], 1);
        assert_eq!(k[&r::CB_SHADER_MASK], 0);
        assert_eq!(k[&r::CB_TARGET_MASK], 0);
        assert_eq!(k[&r::CB_COLOR_CONTROL] >> 4 & 7, 0, "CB_DISABLE");
        assert_eq!(k[&r::DB_SHADER_CONTROL] >> 6 & 1, 1, "KILL_ENABLE");
        assert_eq!(regs(false, &[kill.clone()])[&r::SPI_SHADER_COL_FORMAT], 0, "the control");
        assert_eq!(regs(true, &[plain.clone()])[&r::SPI_SHADER_COL_FORMAT], 0, "no discard");
        let z = GraphicsPipelineState { ps_writes_depth: true, ..kill.clone() };
        assert_eq!(regs(true, &[z])[&r::SPI_SHADER_COL_FORMAT], 0, "MRTZ carries the mask");
        // Each pipeline writes the pair itself, so none is left for the next.
        let after = regs(true, &[kill.clone(), plain.clone()]);
        assert_eq!(after[&r::SPI_SHADER_COL_FORMAT], 0, "not left for the next pipeline");
        assert_eq!(after[&r::SX_PS_DOWNCONVERT], 0);
        assert_eq!(after[&r::CB_SHADER_MASK] | after[&r::CB_TARGET_MASK], 0);
        assert_eq!(after[&r::CB_COLOR_CONTROL] >> 4 & 7, 0, "CB_DISABLE");
        assert_eq!(after[&r::DB_SHADER_CONTROL] >> 6 & 1, 0);
        // CB_COLOR0_INFO stays for the pass (the CB is off); every pass
        // begin writes its own, with a colour target or without.
        for (colours, want) in [(vec![], 0), (pass(8, 8).color_attachments, cb_color_info10(ColorFormat::Rgba8Unorm))] {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            b.begin_render_pass(&RenderPassDesc { color_attachments: colours, ..pass(8, 8) }).unwrap();
            assert_eq!(decode(&b.g.0.dw).0.get(&r::CB_COLOR0_INFO), Some(&want));
        }
    }

    /// Where a wait for the CB and DB flush sits in `dw`: WRITE_DATA 0,
    /// RELEASE_MEM CACHE_FLUSH_AND_INV_TS_EVENT writing 1, WAIT_REG_MEM == 1,
    /// all at `va`, then ACQUIRE_MEM. The opcode indexes of each found.
    fn flush_waits(dw: &[u32], va: u64) -> Vec<usize> {
        let (_, ops) = decode(dw);
        let mut bodies = vec![];
        let mut i = 0;
        while i < dw.len() {
            let n = ((dw[i] >> 16) & 0x3fff) as usize + 1;
            bodies.push(dw[i + 1..i + 1 + n].to_vec());
            i += 1 + n;
        }
        let (lo, hi) = (va as u32, (va >> 32) as u32);
        (0..ops.len().saturating_sub(3))
            .filter(|&k| {
                ops[k] == op::WRITE_DATA
                    && bodies[k] == [5 << 8 | 1 << 20, lo, hi, 0]
                    && ops[k + 1] == op::RELEASE_MEM
                    && bodies[k + 1] == [0x14 | 5 << 8, 1 << 29, lo, hi, 1, 0, 0]
                    && ops[k + 2] == op::WAIT_REG_MEM
                    && bodies[k + 2] == [3 | 1 << 4, lo, hi, 1, 0xffff_ffff, 4]
                    && ops[k + 3] == op::ACQUIRE_MEM
            })
            .collect()
    }

    fn depth_pass() -> RenderPassDesc {
        let mut p = pass(8, 8);
        p.depth_stencil = Some(DepthStencilAttachment { z_read_va: 0x40_0000, z_write_va: 0x40_0000, width: 8, height: 8, ..DepthStencilAttachment::default() });
        p
    }

    /// The CB and DB flush at a barrier from the attachments is waited for
    /// on GFX10.3 before the caches are invalidated; a pass end, a pass with
    /// no attachments, a builder without the dword and an HTILE fill have no
    /// wait.
    #[test]
    fn gfx10_attachment_barrier_waits_for_the_cb_and_db_flush() {
        const VA: u64 = 0x80_0000;
        let build = |desc: &RenderPassDesc, va: Option<u64>, barrier: Option<bool>| {
            let mut b = RenderPassBuilder::new();
            b.set_gfx10(true);
            b.set_gfx10_flush_wait_va(va).unwrap();
            b.begin_render_pass(desc).unwrap();
            if let Some(attachments) = barrier {
                b.gfx10_in_pass_barrier(attachments).unwrap();
            }
            b.end_render_pass().unwrap();
            b.into_dwords().unwrap()
        };
        let waits = |dw: &[u32]| decode(dw).1.iter().filter(|o| **o == op::WAIT_REG_MEM).count();
        let d = depth_pass();
        assert_eq!(flush_waits(&build(&d, Some(VA), Some(true)), VA).len(), 1, "attachment barrier");
        assert_eq!(waits(&build(&d, Some(VA), Some(true))), 1);
        assert_eq!(waits(&build(&d, Some(VA), Some(false))), 0, "a barrier from the shaders only");
        assert_eq!(waits(&build(&d, Some(VA), None)), 0, "a pass end: the kernel's fence waits");
        assert_eq!(waits(&build(&d, None, Some(true))), 0, "no dword");
        let bare = RenderPassDesc { color_attachments: vec![], ..pass(8, 8) };
        assert_eq!(waits(&build(&bare, Some(VA), Some(true))), 0, "no attachments");
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.set_gfx10_flush_wait_va(Some(VA)).unwrap();
        b.htile_fill(0x10_0000, 16384, 0).unwrap();
        assert_eq!(waits(&b.into_dwords().unwrap()), 0, "an HTILE fill");
        assert!(RenderPassBuilder::new().set_gfx10_flush_wait_va(Some(VA + 2)).is_err(), "unaligned");
        // One builder, one pass: two in one IB would need the wait between.
        let mut b = RenderPassBuilder::new();
        b.set_gfx10(true);
        b.begin_render_pass(&d).unwrap();
        b.end_render_pass().unwrap();
        assert!(b.begin_render_pass(&d).is_err(), "a second pass in one IB");
    }
}
