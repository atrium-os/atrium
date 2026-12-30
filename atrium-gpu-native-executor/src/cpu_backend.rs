//! Deterministic host-runnable CPU rasterizer + live PM4 emission backend (`--backend cpu`).
//!
//! Runs the identical wire protocol, copy-first validation, shader manifest
//! checks, `ByteDiskCache`, and `atrium-rdna4-cmd` `RenderPassBuilder` PM4
//! emission as `--backend gpu`, then executes a byte-accurate deterministic CPU
//! rasterizer covering every Ludus shader role so host CI can verify full
//! end-to-end frames without AMD silicon.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::f32::consts::PI;
use std::time::{Duration, Instant};

use atrium_gpu_native_proto::{
    BlendMode, BufferUse, DrawDesc, GpuParts, GpuTimestampInfo, PassDesc, PipelineCreateDesc,
    ReadbackMode, ShaderManifest, ShaderTarget, ShareFormat, ShareTarget, TargetBudget,
    CAP_CPU_BACKEND, CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHOW, CAP_TIMESTAMPS,
    CAP_VISBUF, JOINTS_BLOCK, MAX_FRAME_CONSTANTS, MAX_LIGHT_TABLE, OWN_BYTES, ROW_BYTES,
    TEXTURE_GROUP_LEN,
};
use atrium_rdna4_cmd::descriptors::gfx10_htile_bytes;
use atrium_rdna4_cmd::graphics::{ColorAttachment, ColorFormat, DepthHtile, DepthStencilFormat};

use crate::pm4::{
    build_graphics_pipeline_state, d32_depth_attachment, depth_clear_op, emit_subpass_pm4,
    emit_timestamp_calibration_pm4, emit_visbuf_compute_pm4, pack_ps_user_sgprs,
    pack_vs_user_sgprs, resolve_lean_shown_remapped, scene_color_attachments, EncodedDraw,
    PreClearOp, PsUserSgprInputs, SubpassKind, SubpassPm4Spec, VisBufComputePm4Spec,
    VisBufComputeStage, VsUserSgprInputs,
};
use crate::{
    clear_shown_word, load_env_target_budget, push_sample, sandbox, shown_byte,
    summarize_percentiles, Backend, BackendError, BackendResult, Kept, ReadbackStripe,
    ResolvedPipeline, ShareExport, TimingSnapshot,
};

// Synthetic valid aligned GPU VAs for live RenderPassBuilder PM4 emission in CPU mode.
const SYNTH_RINGS_VA: u64 = 0x0010_0000;
const SYNTH_COLOUR_VA: u64 = 0x0100_0000;
const SYNTH_SHOWN_VA: u64 = 0x0200_0000;
const SYNTH_VIS_VA: u64 = 0x0300_0000;
const SYNTH_DEPTH_VA: u64 = 0x0400_0000;
const SYNTH_HTILE_VA: u64 = 0x0500_0000;
const SYNTH_TS_BASE_VA: u64 = 0x0600_0000;
const SYNTH_DESC_VA: u64 = 0x0700_0000;
const SYNTH_PUSH_VA: u64 = 0x0800_0000;
const SYNTH_NULL_PS_VA: u64 = 0x1000_0000;
const SYNTH_SHADER_BASE_VA: u64 = 0x1001_0000;
const SYNTH_BUF_BASE_VA: u64 = 0x2000_0000;

const NEAR_A_SPOT: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VsRole {
    Scene { rows: bool, skin: bool },
    Shadow { rows: bool, skin: bool, cut: bool },
    Particle,
    Show,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FsRole {
    DepthOnly,
    ShadowCut,
    DepthPrepassCut,
    ScenePlain { rows: bool },
    Finish { rows: bool, bare: bool, cut: bool, sheer: bool },
    SurfaceToon,
    Particle,
    Show,
}

fn classify_vs(desc: &PipelineCreateDesc) -> VsRole {
    if desc.show {
        VsRole::Show
    } else if desc.blend.is_some() && !desc.finish {
        VsRole::Particle
    } else if !desc.depth_only && (desc.fragment.is_none() || desc.cut) {
        VsRole::Shadow {
            rows: desc.rows,
            skin: desc.skin_offset.is_some(),
            cut: desc.cut,
        }
    } else {
        VsRole::Scene {
            rows: desc.rows,
            skin: desc.skin_offset.is_some(),
        }
    }
}

fn classify_fs(desc: &PipelineCreateDesc, fs_manifest: Option<&ShaderManifest>) -> FsRole {
    let Some(fm) = fs_manifest else {
        return FsRole::DepthOnly;
    };
    if desc.show {
        FsRole::Show
    } else if desc.depth_only && desc.cut {
        FsRole::DepthPrepassCut
    } else if !desc.depth_only && desc.cut {
        FsRole::ShadowCut
    } else if desc.blend.is_some() && !desc.finish {
        FsRole::Particle
    } else if desc.own {
        FsRole::SurfaceToon
    } else if desc.finish {
        FsRole::Finish {
            rows: desc.rows,
            bare: !fm.abi.images.contains(&(1, 0)),
            cut: fm.ps_uses_kill,
            sheer: desc.blend.is_some(),
        }
    } else {
        FsRole::ScenePlain { rows: desc.rows }
    }
}

struct CpuBuffer {
    usage: BufferUse,
    total_bytes: usize,
    data: Vec<u8>,
}

struct CpuTexture {
    plain: bool,
    levels: Vec<(u32, u32, Vec<[f32; 4]>)>,
    raw_l0: Vec<u8>,
    packed_levels: Vec<(u32, u32)>,
    packed_staging: Vec<u8>,
    packed_total: usize,
    written: usize,
}

impl CpuTexture {
    fn finalize(&mut self) -> BackendResult<()> {
        let mut levels = Vec::with_capacity(self.packed_levels.len());
        let mut off = 0usize;
        for (idx, &(w, h)) in self.packed_levels.iter().enumerate() {
            let px_count = (w as usize)
                .checked_mul(h as usize)
                .ok_or_else(|| BackendError::invalid("texture pixel count overflow"))?;
            let byte_len = px_count
                .checked_mul(4)
                .ok_or_else(|| BackendError::invalid("texture byte length overflow"))?;
            let end = off
                .checked_add(byte_len)
                .ok_or_else(|| BackendError::invalid("texture slice overflow"))?;
            let slice = self
                .packed_staging
                .get(off..end)
                .ok_or_else(|| BackendError::invalid("texture upload truncated"))?;
            if idx == 0 {
                self.raw_l0 = slice.to_vec();
            }
            let mut decoded = Vec::with_capacity(px_count);
            for px in slice.as_chunks::<4>().0 {
                let r = if self.plain {
                    px[0] as f32 / 255.0
                } else {
                    srgb_to_linear(px[0])
                };
                let g = if self.plain {
                    px[1] as f32 / 255.0
                } else {
                    srgb_to_linear(px[1])
                };
                let b = if self.plain {
                    px[2] as f32 / 255.0
                } else {
                    srgb_to_linear(px[2])
                };
                let a = px[3] as f32 / 255.0;
                decoded.push([r, g, b, a]);
            }
            levels.push((w, h, decoded));
            off = end;
        }
        self.levels = levels;
        self.packed_staging.clear();
        self.packed_staging.shrink_to_fit();
        Ok(())
    }

    fn sample_bilinear_level(&self, level: usize, u: f32, v: f32) -> [f32; 4] {
        let Some((w, h, data)) = self.levels.get(level) else {
            return [1.0, 1.0, 1.0, 1.0];
        };
        if *w == 0 || *h == 0 || data.is_empty() {
            return [1.0, 1.0, 1.0, 1.0];
        }
        let wf = *w as f32;
        let hf = *h as f32;
        let wi = *w as i32;
        let hi = *h as i32;
        let uw = u.rem_euclid(1.0) * wf - 0.5;
        let vh = v.rem_euclid(1.0) * hf - 0.5;
        let x0 = uw.floor() as i32;
        let y0 = vh.floor() as i32;
        let fx = uw - x0 as f32;
        let fy = vh - y0 as f32;
        let ix0 = x0.rem_euclid(wi) as usize;
        let ix1 = (x0 + 1).rem_euclid(wi) as usize;
        let iy0 = y0.rem_euclid(hi) as usize;
        let iy1 = (y0 + 1).rem_euclid(hi) as usize;
        let wu = *w as usize;
        let c00 = data[iy0 * wu + ix0];
        let c10 = data[iy0 * wu + ix1];
        let c01 = data[iy1 * wu + ix0];
        let c11 = data[iy1 * wu + ix1];
        let mut out = [0.0f32; 4];
        for i in 0..4 {
            let top = c00[i] + (c10[i] - c00[i]) * fx;
            let bot = c01[i] + (c11[i] - c01[i]) * fx;
            out[i] = top + (bot - top) * fy;
        }
        out
    }

    fn sample_trilinear(&self, u: f32, v: f32, lod: f32) -> [f32; 4] {
        if self.levels.is_empty() {
            return [1.0, 1.0, 1.0, 1.0];
        }
        let max_l = (self.levels.len() - 1) as f32;
        let l = lod.clamp(0.0, max_l);
        let l0 = l.floor() as usize;
        let l1 = (l0 + 1).min(self.levels.len() - 1);
        let frac = l - l0 as f32;
        let a = self.sample_bilinear_level(l0, u, v);
        if l0 == l1 || frac <= 0.0 {
            return a;
        }
        let b = self.sample_bilinear_level(l1, u, v);
        [
            a[0] + (b[0] - a[0]) * frac,
            a[1] + (b[1] - a[1]) * frac,
            a[2] + (b[2] - a[2]) * frac,
            a[3] + (b[3] - a[3]) * frac,
        ]
    }

    fn size_l0(&self) -> (u32, u32) {
        self.levels.first().map_or((1, 1), |&(w, h, _)| (w, h))
    }
}

struct CpuShadow {
    side: u32,
    depth: Vec<f32>,
    drawn: bool,
}

impl CpuShadow {
    fn sample_nearest(&self, u: f32, v: f32) -> f32 {
        if self.side == 0 || self.depth.is_empty() {
            return 1.0;
        }
        let s = self.side as f32;
        let tx = (u.clamp(0.0, 1.0) * s).floor().clamp(0.0, s - 1.0) as u32;
        let ty = (v.clamp(0.0, 1.0) * s).floor().clamp(0.0, s - 1.0) as u32;
        self.depth[(ty * self.side + tx) as usize]
    }
}

struct CpuPipeline {
    resolved: ResolvedPipeline,
    vs_role: VsRole,
    fs_role: FsRole,
    synth_vs_va: u64,
    synth_ps_va: u64,
    made: [bool; 3],
}

/// Deterministic CPU rasterizer + live PM4 emitter backend.
pub struct CpuBackend {
    target: ShaderTarget,
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
    target_budget: TargetBudget,
    colour: Vec<[f32; 4]>,
    shown: Vec<[u8; 4]>,
    visibility: Vec<[u32; 2]>,
    visbuf: Vec<[u32; 2]>,
    depth: Vec<f32>,
    buffers: HashMap<u32, CpuBuffer>,
    textures: HashMap<u32, CpuTexture>,
    groups: HashMap<u32, [Option<u32>; TEXTURE_GROUP_LEN]>,
    shadows: HashMap<u32, CpuShadow>,
    pipelines: HashMap<u32, CpuPipeline>,
    next_synth_shader_slot: u64,
    readback: ReadbackMode,
    read_as: Option<ReadbackMode>,
    visbuf_enabled: bool,
    last_visbuf_tiles: [u32; 3],
    pipelines_made: u64,
    timing_enabled: bool,
    cpu_parts: [Vec<u64>; 4],
    gpu_parts: [Vec<u64>; 4],
    timestamp_info: GpuTimestampInfo,
    last_scene_us: Option<u64>,
    last_pm4_dwords: usize,
}

impl CpuBackend {
    /// Construct a new deterministic CPU backend targeting `target` (`Gfx1036` or `Gfx12`).
    pub fn new(target: ShaderTarget) -> Self {
        Self {
            target,
            width: 0,
            height: 0,
            render_width: 0,
            render_height: 0,
            target_budget: load_env_target_budget(),
            colour: Vec::new(),
            shown: Vec::new(),
            visibility: Vec::new(),
            visbuf: Vec::new(),
            depth: Vec::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            groups: HashMap::new(),
            shadows: HashMap::new(),
            pipelines: HashMap::new(),
            next_synth_shader_slot: 0,
            readback: ReadbackMode::Check,
            read_as: None,
            visbuf_enabled: false,
            last_visbuf_tiles: [0; 3],
            pipelines_made: 0,
            timing_enabled: false,
            cpu_parts: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            gpu_parts: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            timestamp_info: GpuTimestampInfo {
                valid_bits: 64,
                period_ns: 1.0,
                calibration_ratio: None,
            },
            last_scene_us: None,
            last_pm4_dwords: 0,
        }
    }

    /// Override the active target budget (used by host tests without mutating process env).
    pub fn set_target_budget(&mut self, budget: TargetBudget) {
        self.target_budget = budget;
    }

    /// Active dynamic render extent `(render_width, render_height)`.
    pub fn render_extent(&self) -> (u32, u32) {
        (self.render_width, self.render_height)
    }

    /// Per-class active 8x8 tile counts `[plain, bare, finish]` from the most recent VisBuf pass.
    pub fn last_visbuf_tiles(&self) -> [u32; 3] {
        self.last_visbuf_tiles
    }

    /// Number of PM4 dwords emitted by the most recent sub-pass (for diagnostic/test checks).
    pub fn last_pm4_dwords(&self) -> usize {
        self.last_pm4_dwords
    }

    fn realize_pipeline(&mut self, pid: u32, kept: Kept) -> BackendResult<()> {
        let p = self
            .pipelines
            .get_mut(&pid)
            .ok_or_else(|| BackendError::invalid("unknown pipeline id"))?;
        let d = &p.resolved.desc;
        let is_shadow = !d.depth_only && (d.fragment.is_none() || d.cut);
        let slot = if is_shadow || d.depth_only || d.show || d.blend.is_some() {
            0
        } else {
            kept as usize
        };
        if !p.made[slot] {
            p.made[slot] = true;
            self.pipelines_made = self.pipelines_made.saturating_add(1);
        }
        Ok(())
    }

    fn build_encoded_draw_for_pm4(
        &self,
        draw: &DrawDesc,
        pid: u32,
        subpass: SubpassKind,
    ) -> BackendResult<EncodedDraw> {
        let pipe = self
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::invalid("unknown pipeline id"))?;
        let vs = &pipe.resolved.vertex;
        let fs = pipe.resolved.fragment.as_ref();
        let (instance_count, first_instance) = draw
            .rows
            .map_or((1u32, 0u32), |r| (r.count, r.first));

        let vs_direct: Vec<u64> = if vs.manifest.abi.descriptor_table {
            Vec::new()
        } else {
            (0..vs.manifest.abi.buffers.len())
                .map(|i| SYNTH_BUF_BASE_VA + (i as u64) * 0x1000)
                .collect()
        };
        let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
            abi: &vs.manifest.abi,
            rings_va: SYNTH_RINGS_VA,
            base_vertex: 0,
            base_instance: first_instance,
            desc_table_va: SYNTH_DESC_VA,
            direct_buffer_vas: &vs_direct,
            push_va: SYNTH_PUSH_VA,
            push_bytes: &draw.constants,
            vertex_ptr_va: SYNTH_BUF_BASE_VA + u64::from(draw.vertices) * 0x1000,
        })
        .map_err(BackendError::runtime)?;

        let ps_sgprs = if let Some(f) = fs {
            let ps_direct: Vec<u64> = if f.manifest.abi.descriptor_table {
                Vec::new()
            } else {
                (0..f.manifest.abi.buffers.len())
                    .map(|i| SYNTH_BUF_BASE_VA + 0x10_0000 + (i as u64) * 0x1000)
                    .collect()
            };
            pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: &f.manifest.abi,
                desc_table_va: SYNTH_DESC_VA + 0x1000,
                direct_buffer_vas: &ps_direct,
                push_va: SYNTH_PUSH_VA,
                push_bytes: &draw.constants,
            })
            .map_err(BackendError::runtime)?
        } else {
            Vec::new()
        };

        let gp = build_graphics_pipeline_state(
            self.target,
            subpass,
            &pipe.resolved.desc,
            vs,
            fs,
            pipe.synth_vs_va,
            pipe.synth_ps_va,
            vs_sgprs,
            ps_sgprs,
        )
        .map_err(BackendError::runtime)?;

        let index_va = SYNTH_BUF_BASE_VA + 0x4000_0000 + u64::from(draw.indices) * 0x1000;
        let max_index_count = self
            .buffers
            .get(&draw.indices)
            .map_or(draw.index_count, |b| (b.total_bytes / 4) as u32);
        Ok(EncodedDraw {
            pipeline: gp,
            index_va,
            index_count: draw.index_count,
            max_index_count,
            instance_count,
            first_instance,
            non_indexed: subpass == SubpassKind::VisBuf,
        })
    }

    fn emit_and_verify_pm4(&mut self, spec: &SubpassPm4Spec) -> BackendResult<()> {
        let dwords = emit_subpass_pm4(spec).map_err(BackendError::runtime)?;
        if dwords.is_empty() || dwords.len() % 8 != 0 {
            return Err(BackendError::runtime(
                "PM4 emission returned empty or unaligned command stream",
            ));
        }
        self.last_pm4_dwords = dwords.len();
        Ok(())
    }

    fn resolve_material_tex(&self, tex_or_group: Option<u32>, slot: usize) -> Option<&CpuTexture> {
        let id = tex_or_group?;
        if let Some(group) = self.groups.get(&id) {
            let member = (*group.get(slot)?)?;
            return self.textures.get(&member);
        }
        if slot == 0 {
            return self.textures.get(&id);
        }
        None
    }

    fn sample_slot_lod(&self, tex_or_group: Option<u32>, slot: usize, st: [f32; 2], lod: f32) -> [f32; 4] {
        match self.resolve_material_tex(tex_or_group, slot) {
            Some(t) => t.sample_trilinear(st[0], st[1], lod),
            None => [1.0, 1.0, 1.0, 1.0],
        }
    }

    fn sample_slot_levelled(
        &self,
        tex_or_group: Option<u32>,
        slot: usize,
        st: [f32; 2],
        sx: [f32; 2],
        sy: [f32; 2],
    ) -> [f32; 4] {
        let Some(t) = self.resolve_material_tex(tex_or_group, slot) else {
            return [1.0, 1.0, 1.0, 1.0];
        };
        let (w0, h0) = t.size_l0();
        let sz = [w0 as f32, h0 as f32];
        let dx = [sx[0] * sz[0], sx[1] * sz[1]];
        let dy = [sy[0] * sz[0], sy[1] * sz[1]];
        let texels = len2(dx).max(len2(dy));
        let level = if texels > 1.0 {
            texels.min(4096.0).log2().clamp(0.0, 12.0)
        } else {
            0.0
        };
        t.sample_trilinear(st[0], st[1], level)
    }

    fn execute_shadow_pass(&mut self, pass: &PassDesc) -> BackendResult<()> {
        let side = self
            .shadows
            .get(&pass.shadow)
            .ok_or_else(|| BackendError::invalid("unknown shadow target"))?
            .side;

        // Emit and verify real PM4 for shadow sub-pass.
        let mut encoded = Vec::with_capacity(pass.draws.len());
        for draw in &pass.draws {
            let pid = draw.pipeline.unwrap_or(pass.pipeline);
            self.realize_pipeline(pid, Kept::All)?;
            encoded.push(self.build_encoded_draw_for_pm4(draw, pid, SubpassKind::Shadow)?);
        }
        let z_bytes = DepthStencilFormat::D32Sfloat
            .sw_64kb_2d_z_bytes(side, side)
            .ok_or_else(|| BackendError::runtime("shadow depth size overflow"))?;
        let htile = self
            .target
            .is_gfx10()
            .then_some((SYNTH_HTILE_VA, gfx10_htile_bytes(side, side)));
        self.emit_and_verify_pm4(&SubpassPm4Spec {
            target: self.target,
            rings_va: SYNTH_RINGS_VA,
            width: side,
            height: side,
            viewport: None,
            color_attachments: Vec::new(),
            depth_stencil: Some(d32_depth_attachment(SYNTH_DEPTH_VA, side, side)),
            depth_htile: htile.map(|(va, _)| DepthHtile {
                va,
                clear_depth: 1.0,
                decompress: false,
            }),
            pre_clears: vec![depth_clear_op(
                self.target,
                SYNTH_DEPTH_VA,
                z_bytes,
                htile,
                1.0,
            )],
            timestamps: self
                .timing_enabled
                .then_some((SYNTH_TS_BASE_VA, SYNTH_TS_BASE_VA + 8)),
            draws: encoded,
        })?;

        // Rasterize shadow pass (clear depth to 1.0, CompareOp::Less).
        let mut depth_buf = vec![1.0f32; (side as usize) * (side as usize)];
        for draw in &pass.draws {
            let pid = draw.pipeline.unwrap_or(pass.pipeline);
            self.rasterize_shadow_draw(draw, pid, side, &mut depth_buf)?;
        }
        if let Some(sh) = self.shadows.get_mut(&pass.shadow) {
            sh.depth = depth_buf;
            sh.drawn = true;
        }
        Ok(())
    }

    fn rasterize_shadow_draw(
        &self,
        draw: &DrawDesc,
        pid: u32,
        side: u32,
        depth_buf: &mut [f32],
    ) -> BackendResult<()> {
        let pipe = self
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::invalid("unknown shadow pipeline"))?;
        let desc = &pipe.resolved.desc;
        let vb = self
            .buffers
            .get(&draw.vertices)
            .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
        let ib = self
            .buffers
            .get(&draw.indices)
            .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
        let rows_buf = draw.rows.and_then(|r| self.buffers.get(&r.buffer));
        let joints_buf = draw.joints.and_then(|j| self.buffers.get(&j));

        let clip_from_mesh = read_mat4(&draw.constants, 0);
        let sheer = if pipe.fs_role == FsRole::ShadowCut {
            read_vec4(&draw.constants, 64)
        } else {
            [1.0, 0.0, 0.0, 0.0]
        };
        let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));
        let tri_count = (draw.index_count / 3) as usize;

        for inst_i in 0..inst_count {
            let inst = first_inst + inst_i;
            let row = rows_buf.map(|rb| read_row_instance(&rb.data, inst));
            for t in 0..tri_count {
                let i0 = read_u32_le(&ib.data, (t * 3) * 4);
                let i1 = read_u32_le(&ib.data, (t * 3 + 1) * 4);
                let i2 = read_u32_le(&ib.data, (t * 3 + 2) * 4);
                let v0 = eval_shadow_vertex(desc, &vb.data, i0, row, joints_buf.map(|b| b.data.as_slice()), &clip_from_mesh);
                let v1 = eval_shadow_vertex(desc, &vb.data, i1, row, joints_buf.map(|b| b.data.as_slice()), &clip_from_mesh);
                let v2 = eval_shadow_vertex(desc, &vb.data, i2, row, joints_buf.map(|b| b.data.as_slice()), &clip_from_mesh);

                for [cv0, cv1, cv2] in clip_triangle([v0, v1, v2]) {
                    let Some(setup) = TriSetup::new(cv0, cv1, cv2, side, side) else {
                        continue;
                    };
                    for py in setup.min_y..setup.max_y {
                        for px in setup.min_x..setup.max_x {
                            let Some(sample) = setup.eval_pixel(px, py) else {
                                continue;
                            };
                            let idx = (py as usize) * (side as usize) + (px as usize);
                            if sample.z >= depth_buf[idx] || !sample.z.is_finite() {
                                continue;
                            }
                            if pipe.fs_role == FsRole::ShadowCut {
                                let alpha = self.sample_slot_lod(draw.texture, 0, sample.st, 0.0)[3];
                                if sheer[0] * alpha < sheer[1] {
                                    continue;
                                }
                            }
                            depth_buf[idx] = sample.z;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn execute_scene_pass(&mut self, pass: &PassDesc) -> BackendResult<()> {
        let w = self.width;
        let h = self.height;
        let rw = self.render_width.clamp(1, w);
        let rh = self.render_height.clamp(1, h);
        let kept = Kept::for_mode(self.readback, pass.show.is_some());

        let colour_pitch = ColorFormat::Rgba32F
            .checked_aligned_pitch_bytes(w)
            .ok_or_else(|| BackendError::runtime("colour pitch overflow"))?;
        let shown_pitch = ColorFormat::Rgba8Unorm
            .checked_aligned_pitch_bytes(w)
            .ok_or_else(|| BackendError::runtime("shown pitch overflow"))?;
        let vis_pitch = ColorFormat::Rg32Uint
            .checked_aligned_pitch_bytes(w)
            .ok_or_else(|| BackendError::runtime("visibility pitch overflow"))?;
        let z_bytes = DepthStencilFormat::D32Sfloat
            .sw_64kb_2d_z_bytes(w, h)
            .ok_or_else(|| BackendError::runtime("scene depth size overflow"))?;
        let htile = self
            .target
            .is_gfx10()
            .then_some((SYNTH_HTILE_VA, gfx10_htile_bytes(w, h)));

        // Clear framebuffers: reverse-Z depth = 0.0, COLOUR = pass.clear, SHOWN = sRGB(clear), VIS = [0, 0].
        self.depth.fill(0.0);
        self.colour.fill(pass.clear);
        let clear_srgb = [
            shown_byte(pass.clear[0]),
            shown_byte(pass.clear[1]),
            shown_byte(pass.clear[2]),
            255,
        ];
        self.shown.fill(clear_srgb);
        self.visibility.fill([0, 0]);

        let frame = FrameUbo::parse(&pass.frame_constants);
        let lamps = pass.lights.as_ref().map(|l| LampsUbo::parse(&l.table));

        if self.visbuf_enabled {
            self.execute_scene_pass_visbuf(
                pass,
                kept,
                w,
                h,
                rw,
                rh,
                colour_pitch,
                shown_pitch,
                vis_pitch,
                z_bytes,
                htile,
                &frame,
                lamps.as_ref(),
            )?;
        } else {
            // 1. Optional depth pre-pass.
            let ran_prepass = !pass.depth_prepass.is_empty();
            if ran_prepass {
                let pre_t0 = Instant::now();
                let mut pre_encoded = Vec::with_capacity(pass.depth_prepass.len());
                for draw in &pass.depth_prepass {
                    let pid = draw
                        .pipeline
                        .ok_or_else(|| BackendError::invalid("depth_prepass draw missing pipeline"))?;
                    self.realize_pipeline(pid, kept)?;
                    pre_encoded.push(self.build_encoded_draw_for_pm4(
                        draw,
                        pid,
                        SubpassKind::DepthPrepass,
                    )?);
                }
                self.emit_and_verify_pm4(&SubpassPm4Spec {
                    target: self.target,
                    rings_va: SYNTH_RINGS_VA,
                    width: w,
                    height: h,
                    viewport: Some((rw, rh)),
                    color_attachments: Vec::new(),
                    depth_stencil: Some(d32_depth_attachment(SYNTH_DEPTH_VA, w, h)),
                    depth_htile: htile.map(|(va, _)| DepthHtile {
                        va,
                        clear_depth: 0.0,
                        decompress: false,
                    }),
                    pre_clears: vec![depth_clear_op(
                        self.target,
                        SYNTH_DEPTH_VA,
                        z_bytes,
                        htile,
                        0.0,
                    )],
                    timestamps: self
                        .timing_enabled
                        .then_some((SYNTH_TS_BASE_VA + 16, SYNTH_TS_BASE_VA + 24)),
                    draws: pre_encoded,
                })?;

                for draw in &pass.depth_prepass {
                    let pid = draw
                        .pipeline
                        .ok_or_else(|| BackendError::invalid("depth_prepass draw missing pipeline"))?;
                    self.rasterize_depth_prepass_draw(draw, pid)?;
                }
                if self.timing_enabled {
                    push_sample(
                        &mut self.gpu_parts[1],
                        pre_t0.elapsed().as_micros().max(1) as u64,
                    );
                }
            }

            // 2. Scene colour pass (real PM4 emission + deterministic rasterization).
            let scene_t0 = Instant::now();
            let mut shown_check = Vec::with_capacity(pass.draws.len());
            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                let pipe = self
                    .pipelines
                    .get(&pid)
                    .ok_or_else(|| BackendError::invalid("unknown scene draw pipeline"))?;
                shown_check.push((&pipe.resolved.desc, pipe.resolved.fragment.as_ref()));
            }
            let lean_shown_remapped =
                resolve_lean_shown_remapped(kept, shown_check).map_err(BackendError::invalid)?;

            let mut scene_encoded = Vec::with_capacity(pass.draws.len());
            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                self.realize_pipeline(pid, kept)?;
                scene_encoded.push(self.build_encoded_draw_for_pm4(
                    draw,
                    pid,
                    SubpassKind::SceneColour {
                        kept,
                        lean_shown_remapped,
                    },
                )?);
            }
            let mut pre_clears = Vec::new();
            if kept == Kept::All || kept == Kept::Shown {
                pre_clears.push(PreClearOp::DmaFill {
                    va: SYNTH_SHOWN_VA,
                    bytes: u64::from(shown_pitch) * u64::from(h),
                    value: clear_shown_word(pass.clear),
                });
            }
            if !ran_prepass {
                pre_clears.push(depth_clear_op(
                    self.target,
                    SYNTH_DEPTH_VA,
                    z_bytes,
                    htile,
                    0.0,
                ));
            }

            self.emit_and_verify_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: SYNTH_RINGS_VA,
                width: w,
                height: h,
                viewport: Some((rw, rh)),
                color_attachments: scene_color_attachments(
                    kept,
                    w,
                    h,
                    SYNTH_COLOUR_VA,
                    colour_pitch,
                    SYNTH_SHOWN_VA,
                    shown_pitch,
                    SYNTH_VIS_VA,
                    vis_pitch,
                    lean_shown_remapped,
                ),
                depth_stencil: Some(d32_depth_attachment(SYNTH_DEPTH_VA, w, h)),
                depth_htile: htile.map(|(va, _)| DepthHtile {
                    va,
                    clear_depth: 0.0,
                    decompress: false,
                }),
                pre_clears,
                timestamps: self
                    .timing_enabled
                    .then_some((SYNTH_TS_BASE_VA + 32, SYNTH_TS_BASE_VA + 40)),
                draws: scene_encoded,
            })?;

            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                self.rasterize_scene_draw(pass, draw, pid, &frame, lamps.as_ref())?;
            }
            if self.timing_enabled {
                push_sample(
                    &mut self.gpu_parts[2],
                    scene_t0.elapsed().as_micros().max(1) as u64,
                );
            }
        }

        // 3. Optional show pass (`COLOUR` -> sRGB `SHOWN`).
        if let Some(show_draw) = &pass.show {
            let copy_t0 = Instant::now();
            let pid = show_draw
                .pipeline
                .ok_or_else(|| BackendError::invalid("show draw missing pipeline"))?;
            self.realize_pipeline(pid, kept)?;
            let encoded = self.build_encoded_draw_for_pm4(show_draw, pid, SubpassKind::Show)?;
            let show_att = ColorAttachment {
                va: SYNTH_SHOWN_VA,
                width: w,
                height: h,
                pitch_bytes: shown_pitch,
                format: ColorFormat::Rgba8Unorm,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            };
            self.emit_and_verify_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: SYNTH_RINGS_VA,
                width: w,
                height: h,
                viewport: None,
                color_attachments: vec![show_att],
                depth_stencil: None,
                depth_htile: None,
                pre_clears: Vec::new(),
                timestamps: self
                    .timing_enabled
                    .then_some((SYNTH_TS_BASE_VA + 48, SYNTH_TS_BASE_VA + 56)),
                draws: vec![encoded],
            })?;
            self.rasterize_show_draw(show_draw, pid)?;
            let copy_us = copy_t0.elapsed().as_micros().max(1) as u64;
            if self.timing_enabled {
                push_sample(&mut self.cpu_parts[2], copy_us);
                push_sample(&mut self.gpu_parts[3], copy_us);
            }
        } else {
            if (rw < w || rh < h) && (kept == Kept::All || kept == Kept::Shown) {
                // Reverse-order in-place upscale from [0..rw, 0..rh] into [0..w, 0..h]
                // with zero allocation: since rw <= w and rh <= h, src_x <= x and src_y <= y.
                let stride = w as usize;
                for y in (0..h as usize).rev() {
                    let src_y = (y * (rh as usize)) / (h as usize);
                    for x in (0..w as usize).rev() {
                        let src_x = (x * (rw as usize)) / (w as usize);
                        self.shown[y * stride + x] = self.shown[src_y * stride + src_x];
                    }
                }
            }
            if self.timing_enabled {
                push_sample(&mut self.cpu_parts[2], 0);
            }
        }

        Ok(())
    }

    /// Classify whether a scene draw is eligible for the Step 1.4 VisBuf path:
    /// returns `Some(0)` (`plain`), `Some(1)` (`bare`), or `Some(2)` (`finish`),
    /// or `None` when the draw must run in the trailing forward pass.
    fn visbuf_draw_class(desc: &PipelineCreateDesc, fs_role: FsRole, draw: &DrawDesc) -> Option<u8> {
        if desc.own
            || desc.show
            || desc.depth_only
            || desc.blend.is_some()
            || desc.skin_offset.is_some()
        {
            return None;
        }
        if draw.index_count == 0
            || !draw.index_count.is_multiple_of(3)
            || desc.vertex_stride < 12
            || desc.vertex_stride > 255 * 4
            || !desc.vertex_stride.is_multiple_of(4)
        {
            return None;
        }
        if desc.uv_offset.is_some_and(|o| o != 12)
            || desc.normal_offset.is_some_and(|o| o != 20)
            || (desc.uv_offset.is_some() && desc.vertex_stride < 20)
            || (desc.normal_offset.is_some() && desc.vertex_stride < 32)
        {
            return None;
        }
        let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));
        if first_inst.checked_add(inst_count).is_none_or(|end| end > 0xFFFF) {
            return None;
        }
        match fs_role {
            FsRole::ScenePlain { .. } => Some(0),
            FsRole::Finish {
                bare: true,
                sheer: false,
                cut,
                ..
            } => {
                if cut && (desc.uv_offset != Some(12) || desc.vertex_stride < 20) {
                    return None;
                }
                Some(1)
            }
            FsRole::Finish {
                bare: false,
                sheer: false,
                cut,
                ..
            } => {
                if cut && (desc.uv_offset != Some(12) || desc.vertex_stride < 20) {
                    return None;
                }
                Some(2)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_scene_pass_visbuf(
        &mut self,
        pass: &PassDesc,
        kept: Kept,
        w: u32,
        h: u32,
        rw: u32,
        rh: u32,
        colour_pitch: u32,
        shown_pitch: u32,
        vis_pitch: u32,
        z_bytes: u64,
        htile: Option<(u64, u64)>,
        frame: &FrameUbo,
        lamps: Option<&LampsUbo>,
    ) -> BackendResult<()> {
        const MAX_VIS_DRAWS: usize = 4096;

        if !pass.depth_prepass.is_empty() {
            return Err(BackendError::invalid(
                "depth_prepass is incompatible with SetVisbuf(true)",
            ));
        }

        let raster_t0 = Instant::now();
        let mut vis_draws: Vec<(usize, u32, u8)> = Vec::new();
        let mut trailing_draws: Vec<(usize, u32)> = Vec::new();

        for (di, draw) in pass.draws.iter().enumerate() {
            let pid = draw.pipeline.unwrap_or(pass.pipeline);
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| BackendError::invalid("unknown scene draw pipeline"))?;
            if vis_draws.len() < MAX_VIS_DRAWS {
                if let Some(cls) = Self::visbuf_draw_class(&pipe.resolved.desc, pipe.fs_role, draw)
                {
                    vis_draws.push((di, pid, cls));
                    continue;
                }
            }
            if pipe.resolved.desc.depth_equal {
                return Err(BackendError::invalid(
                    "depth_equal trailing pipelines are incompatible with SetVisbuf(true)",
                ));
            }
            trailing_draws.push((di, pid));
        }

        // Exercise live VisBuf raster PM4 (`SubpassKind::VisBuf`, `non_indexed: true`)
        // and VisBuf compute PM4 (`vis_classify` direct + 3x `vis_shade` indirect).
        let mut vis_encoded = Vec::with_capacity(vis_draws.len());
        for &(di, pid, _) in &vis_draws {
            self.realize_pipeline(pid, kept)?;
            vis_encoded.push(self.build_encoded_draw_for_pm4(
                &pass.draws[di],
                pid,
                SubpassKind::VisBuf,
            )?);
        }
        let vis_att = ColorAttachment {
            va: SYNTH_VIS_VA + 0x0080_0000,
            width: w,
            height: h,
            pitch_bytes: vis_pitch,
            format: ColorFormat::Rg32Uint,
            sample_count: 1,
            tiled_64kb: false,
            dcc: false,
            mip_level: 0,
            mip_levels: 1,
            layer: 0,
            layers: 1,
        };
        self.emit_and_verify_pm4(&SubpassPm4Spec {
            target: self.target,
            rings_va: SYNTH_RINGS_VA,
            width: w,
            height: h,
            viewport: Some((rw, rh)),
            color_attachments: vec![vis_att],
            depth_stencil: Some(d32_depth_attachment(SYNTH_DEPTH_VA, w, h)),
            depth_htile: htile.map(|(va, _)| DepthHtile {
                va,
                clear_depth: 0.0,
                decompress: false,
            }),
            pre_clears: vec![
                PreClearOp::DmaFill {
                    va: SYNTH_VIS_VA + 0x0080_0000,
                    bytes: u64::from(vis_pitch) * u64::from(h),
                    value: 0,
                },
                depth_clear_op(self.target, SYNTH_DEPTH_VA, z_bytes, htile, 0.0),
            ],
            timestamps: self
                .timing_enabled
                .then_some((SYNTH_TS_BASE_VA + 16, SYNTH_TS_BASE_VA + 24)),
            draws: vis_encoded,
        })?;

        // Stage 1: Deterministic VisBuf rasterization into `(visbuf, depth)`.
        self.visbuf.fill([0, 0]);
        let mut visbuf_buf = std::mem::take(&mut self.visbuf);
        let mut depth_buf = std::mem::take(&mut self.depth);

        for (slot_idx, &(di, pid, _cls)) in vis_draws.iter().enumerate() {
            let draw_slot = (slot_idx as u32) + 1;
            let draw = &pass.draws[di];
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| BackendError::invalid("unknown visbuf pipeline"))?;
            let desc = pipe.resolved.desc.clone();
            let is_cut = matches!(pipe.fs_role, FsRole::Finish { cut: true, .. });
            let vb_data = self
                .buffers
                .get(&draw.vertices)
                .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?
                .data
                .clone();
            let ib_data = self
                .buffers
                .get(&draw.indices)
                .ok_or_else(|| BackendError::invalid("unknown index buffer"))?
                .data
                .clone();
            let rows_data = draw
                .rows
                .and_then(|r| self.buffers.get(&r.buffer))
                .map(|b| b.data.clone());
            let finish_ubo = draw
                .own
                .and_then(|o| self.buffers.get(&o))
                .map(|b| FinishUbo::parse(&b.data));
            let pc = ScenePush::parse(&draw.constants);
            let tri_count = (draw.index_count / 3) as usize;
            let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));

            for inst_i in 0..inst_count {
                let inst = first_inst + inst_i;
                let row = rows_data.as_deref().map(|d| read_row_instance(d, inst));
                let packed_draw = (draw_slot & 0xFFFF) | (inst << 16);
                for t in 0..tri_count {
                    let i0 = read_u32_le(&ib_data, (t * 3) * 4);
                    let i1 = read_u32_le(&ib_data, (t * 3 + 1) * 4);
                    let i2 = read_u32_le(&ib_data, (t * 3 + 2) * 4);
                    let v0 = eval_scene_vertex(&desc, &vb_data, i0, row, None, &pc);
                    let v1 = eval_scene_vertex(&desc, &vb_data, i1, row, None, &pc);
                    let v2 = eval_scene_vertex(&desc, &vb_data, i2, row, None, &pc);

                    for [cv0, cv1, cv2] in clip_triangle([v0, v1, v2]) {
                        let Some(setup) = TriSetup::new(cv0, cv1, cv2, rw, rh) else {
                            continue;
                        };
                        for py in setup.min_y..setup.max_y {
                            for px in setup.min_x..setup.max_x {
                                let Some(sample) = setup.eval_pixel(px, py) else {
                                    continue;
                                };
                                let idx = (py as usize) * (w as usize) + (px as usize);
                                if sample.z <= depth_buf[idx] || !sample.z.is_finite() {
                                    continue;
                                }
                                if is_cut {
                                    if let Some(ref fubo) = finish_ubo {
                                        let alpha = self
                                            .sample_slot_lod(draw.texture, 0, sample.st, 0.0)[3];
                                        if fubo.sheer[0] * alpha < fubo.sheer[1] {
                                            continue;
                                        }
                                    }
                                }
                                depth_buf[idx] = sample.z;
                                visbuf_buf[idx] = [packed_draw, t as u32];
                            }
                        }
                    }
                }
            }
        }
        self.visbuf = visbuf_buf;
        self.depth = depth_buf;
        if self.timing_enabled {
            push_sample(
                &mut self.gpu_parts[1],
                raster_t0.elapsed().as_micros().max(1) as u64,
            );
        }

        // Stage 2: 8x8 tile classification + live VisBuf compute PM4 validation.
        let shade_t0 = Instant::now();
        let tiles_x = rw.div_ceil(8);
        let tiles_y = rh.div_ceil(8);
        let synth_cs_stage = |va: u64, lds: u32| VisBufComputeStage {
            shader_va: va,
            vgprs: 48,
            lds_bytes: lds,
            user_sgprs: vec![
                (SYNTH_DESC_VA + 0x2000) as u32,
                ((SYNTH_DESC_VA + 0x2000) >> 32) as u32,
            ],
            threads: [8, 8, 1],
        };
        let comp_dw = emit_visbuf_compute_pm4(&VisBufComputePm4Spec {
            target: self.target,
            classify: synth_cs_stage(SYNTH_SHADER_BASE_VA + 0x10_0000, 4),
            classify_groups: [tiles_x.max(1), tiles_y.max(1), 1],
            shade_classes: [
                synth_cs_stage(SYNTH_SHADER_BASE_VA + 0x11_0000, 0),
                synth_cs_stage(SYNTH_SHADER_BASE_VA + 0x12_0000, 0),
                synth_cs_stage(SYNTH_SHADER_BASE_VA + 0x13_0000, 0),
            ],
            dispatch_args_va: SYNTH_DESC_VA + 0x4000,
            timestamps: self
                .timing_enabled
                .then_some((SYNTH_TS_BASE_VA + 32, SYNTH_TS_BASE_VA + 40)),
        })
        .map_err(BackendError::runtime)?;
        if comp_dw.is_empty() || comp_dw.len() % 8 != 0 {
            return Err(BackendError::runtime(
                "VisBuf compute PM4 emission returned empty or unaligned command stream",
            ));
        }
        self.last_pm4_dwords = comp_dw.len();

        let mut tile_lists: [Vec<(u32, u32)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for ty in 0..tiles_y {
            for tx in 0..tiles_x {
                let mut mask = 0u8;
                let y0 = ty * 8;
                let x0 = tx * 8;
                for ly in 0..8 {
                    let py = y0 + ly;
                    if py >= rh {
                        break;
                    }
                    let row_off = (py as usize) * (w as usize);
                    for lx in 0..8 {
                        let px = x0 + lx;
                        if px >= rw {
                            break;
                        }
                        let slot = self.visbuf[row_off + (px as usize)][0] & 0xFFFF;
                        if slot > 0 && (slot as usize) <= vis_draws.len() {
                            let cls = vis_draws[(slot - 1) as usize].2;
                            if cls < 3 {
                                mask |= 1u8 << cls;
                            }
                        }
                    }
                }
                for (k, list) in tile_lists.iter_mut().enumerate() {
                    if (mask & (1u8 << k)) != 0 {
                        list.push((tx, ty));
                    }
                }
            }
        }
        self.last_visbuf_tiles = [
            tile_lists[0].len() as u32,
            tile_lists[1].len() as u32,
            tile_lists[2].len() as u32,
        ];

        // Stage 3: Per-class tile shading using homogeneous clip-space analytic barycentrics.
        struct VisShadePrep<'a> {
            draw: &'a DrawDesc,
            desc: PipelineCreateDesc,
            fs_role: FsRole,
            cls: u8,
            pc: ScenePush,
            finish_ubo: Option<FinishUbo>,
        }
        let mut preps: Vec<VisShadePrep<'_>> = Vec::with_capacity(vis_draws.len());
        for &(di, pid, cls) in &vis_draws {
            let draw = &pass.draws[di];
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| BackendError::invalid("unknown visbuf pipeline"))?;
            let finish_ubo = draw
                .own
                .and_then(|o| self.buffers.get(&o))
                .map(|b| FinishUbo::parse(&b.data));
            preps.push(VisShadePrep {
                draw,
                desc: pipe.resolved.desc.clone(),
                fs_role: pipe.fs_role,
                cls,
                pc: ScenePush::parse(&draw.constants),
                finish_ubo,
            });
        }

        let mut colour_buf = std::mem::take(&mut self.colour);
        let mut shown_buf = std::mem::take(&mut self.shown);
        let mut pick_buf = std::mem::take(&mut self.visibility);

        for (cls_idx, tiles) in tile_lists.iter().enumerate() {
            let target_cls = cls_idx as u8;
            for &(tx, ty) in tiles {
                let y0 = ty * 8;
                let x0 = tx * 8;
                for ly in 0..8 {
                    let py = y0 + ly;
                    if py >= rh {
                        break;
                    }
                    let row_off = (py as usize) * (w as usize);
                    for lx in 0..8 {
                        let px = x0 + lx;
                        if px >= rw {
                            break;
                        }
                        let idx = row_off + (px as usize);
                        let [packed, prim] = self.visbuf[idx];
                        let draw_slot = packed & 0xFFFF;
                        if draw_slot == 0 || (draw_slot as usize) > preps.len() {
                            continue;
                        }
                        let prep = &preps[(draw_slot - 1) as usize];
                        if prep.cls != target_cls {
                            continue;
                        }
                        let inst = packed >> 16;
                        let vb = self
                            .buffers
                            .get(&prep.draw.vertices)
                            .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
                        let ib = self
                            .buffers
                            .get(&prep.draw.indices)
                            .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
                        let row = prep
                            .draw
                            .rows
                            .and_then(|r| self.buffers.get(&r.buffer))
                            .map(|b| read_row_instance(&b.data, inst));
                        let row_tint = row.map_or([1.0, 1.0, 1.0, 1.0], |r| r.tint);

                        let base_idx = (prim as usize) * 3;
                        let i0 = read_u32_le(&ib.data, base_idx * 4);
                        let i1 = read_u32_le(&ib.data, (base_idx + 1) * 4);
                        let i2 = read_u32_le(&ib.data, (base_idx + 2) * 4);
                        let v0 = eval_scene_vertex(&prep.desc, &vb.data, i0, row, None, &prep.pc);
                        let v1 = eval_scene_vertex(&prep.desc, &vb.data, i1, row, None, &prep.pc);
                        let v2 = eval_scene_vertex(&prep.desc, &vb.data, i2, row, None, &prep.pc);

                        let Some(sample) = eval_visbuf_frag_sample(v0, v1, v2, px, py, rw, rh)
                        else {
                            continue;
                        };
                        let shaded = self.shade_scene_fragment(
                            pass,
                            prep.draw,
                            prep.fs_role,
                            frame,
                            lamps,
                            &prep.pc,
                            prep.finish_ubo.as_ref(),
                            None,
                            row_tint,
                            inst,
                            px as f32 + 0.5,
                            py as f32 + 0.5,
                            &sample,
                        );
                        if let Some((lit, out_id)) = shaded {
                            colour_buf[idx] = lit;
                            pick_buf[idx] = [out_id, len3(sample.rel).to_bits()];
                            if frame.forward[3] > 0.5 {
                                shown_buf[idx] = [0, 0, 0, 0];
                            } else {
                                shown_buf[idx] = [
                                    shown_byte(lit[0]),
                                    shown_byte(lit[1]),
                                    shown_byte(lit[2]),
                                    255,
                                ];
                            }
                        }
                    }
                }
            }
        }

        self.colour = colour_buf;
        self.shown = shown_buf;
        self.visibility = pick_buf;

        // Stage 4: Trailing forward draws (skinned, custom Stage, blended Sheer, Particle)
        // rendered over the exact same reversed-Z depth buffer and shaded targets.
        if !trailing_draws.is_empty() {
            let mut trail_check = Vec::with_capacity(trailing_draws.len());
            for &(_, pid) in &trailing_draws {
                let pipe = self
                    .pipelines
                    .get(&pid)
                    .ok_or_else(|| BackendError::invalid("unknown trailing pipeline"))?;
                trail_check.push((&pipe.resolved.desc, pipe.resolved.fragment.as_ref()));
            }
            let lean_shown_remapped =
                resolve_lean_shown_remapped(kept, trail_check).map_err(BackendError::invalid)?;
            let mut trail_encoded = Vec::with_capacity(trailing_draws.len());
            for &(di, pid) in &trailing_draws {
                self.realize_pipeline(pid, kept)?;
                trail_encoded.push(self.build_encoded_draw_for_pm4(
                    &pass.draws[di],
                    pid,
                    SubpassKind::SceneColour {
                        kept,
                        lean_shown_remapped,
                    },
                )?);
            }
            self.emit_and_verify_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: SYNTH_RINGS_VA,
                width: w,
                height: h,
                viewport: Some((rw, rh)),
                color_attachments: scene_color_attachments(
                    kept,
                    w,
                    h,
                    SYNTH_COLOUR_VA,
                    colour_pitch,
                    SYNTH_SHOWN_VA,
                    shown_pitch,
                    SYNTH_VIS_VA,
                    vis_pitch,
                    lean_shown_remapped,
                ),
                depth_stencil: Some(d32_depth_attachment(SYNTH_DEPTH_VA, w, h)),
                depth_htile: htile.map(|(va, _)| DepthHtile {
                    va,
                    clear_depth: 0.0,
                    decompress: false,
                }),
                pre_clears: Vec::new(),
                timestamps: None,
                draws: trail_encoded,
            })?;

            for &(di, pid) in &trailing_draws {
                self.rasterize_scene_draw(pass, &pass.draws[di], pid, frame, lamps)?;
            }
        }

        if self.timing_enabled {
            push_sample(
                &mut self.gpu_parts[2],
                shade_t0.elapsed().as_micros().max(1) as u64,
            );
        }
        Ok(())
    }

    fn rasterize_depth_prepass_draw(&mut self, draw: &DrawDesc, pid: u32) -> BackendResult<()> {
        let pipe = self
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::invalid("unknown depth_prepass pipeline"))?;
        let desc = pipe.resolved.desc.clone();
        let fs_role = pipe.fs_role;
        let vb = self
            .buffers
            .get(&draw.vertices)
            .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
        let ib = self
            .buffers
            .get(&draw.indices)
            .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
        let rows_data = draw
            .rows
            .and_then(|r| self.buffers.get(&r.buffer))
            .map(|b| b.data.as_slice());
        let joints_data = draw
            .joints
            .and_then(|j| self.buffers.get(&j))
            .map(|b| b.data.as_slice());
        let finish_ubo = draw
            .own
            .and_then(|o| self.buffers.get(&o))
            .map(|b| FinishUbo::parse(&b.data));

        let pc = ScenePush::parse(&draw.constants);
        let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));
        let tri_count = (draw.index_count / 3) as usize;
        let w = self.width;
        let h = self.height;
        let rw = self.render_width.clamp(1, w);
        let rh = self.render_height.clamp(1, h);

        // Collect writes into a local copy? Better: take depth vec temporarily so `self` is borrowable for texture sampling!
        let mut depth_buf = std::mem::take(&mut self.depth);

        for inst_i in 0..inst_count {
            let inst = first_inst + inst_i;
            let row = rows_data.map(|d| read_row_instance(d, inst));
            for t in 0..tri_count {
                let i0 = read_u32_le(&ib.data, (t * 3) * 4);
                let i1 = read_u32_le(&ib.data, (t * 3 + 1) * 4);
                let i2 = read_u32_le(&ib.data, (t * 3 + 2) * 4);
                // Identical vertex evaluation as scene colour pass so depth is bit-exact!
                let v0 = eval_scene_vertex(&desc, &vb.data, i0, row, joints_data, &pc);
                let v1 = eval_scene_vertex(&desc, &vb.data, i1, row, joints_data, &pc);
                let v2 = eval_scene_vertex(&desc, &vb.data, i2, row, joints_data, &pc);

                for [cv0, cv1, cv2] in clip_triangle([v0, v1, v2]) {
                    let Some(setup) = TriSetup::new(cv0, cv1, cv2, rw, rh) else {
                        continue;
                    };
                    for py in setup.min_y..setup.max_y {
                        for px in setup.min_x..setup.max_x {
                            let Some(sample) = setup.eval_pixel(px, py) else {
                                continue;
                            };
                            let idx = (py as usize) * (w as usize) + (px as usize);
                            if sample.z <= depth_buf[idx] || !sample.z.is_finite() {
                                continue;
                            }
                            if fs_role == FsRole::DepthPrepassCut {
                                if let Some(ref fubo) = finish_ubo {
                                    let alpha =
                                        self.sample_slot_lod(draw.texture, 0, sample.st, 0.0)[3];
                                    if fubo.sheer[0] * alpha < fubo.sheer[1] {
                                        continue;
                                    }
                                }
                            }
                            depth_buf[idx] = sample.z;
                        }
                    }
                }
            }
        }

        self.depth = depth_buf;
        Ok(())
    }

    fn rasterize_scene_draw(
        &mut self,
        pass: &PassDesc,
        draw: &DrawDesc,
        pid: u32,
        frame: &FrameUbo,
        lamps: Option<&LampsUbo>,
    ) -> BackendResult<()> {
        let pipe = self
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::invalid("unknown scene pipeline"))?;
        let desc = pipe.resolved.desc.clone();
        let vs_role = pipe.vs_role;
        let fs_role = pipe.fs_role;

        let vb_data = self
            .buffers
            .get(&draw.vertices)
            .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?
            .data
            .clone();
        let ib_data = self
            .buffers
            .get(&draw.indices)
            .ok_or_else(|| BackendError::invalid("unknown index buffer"))?
            .data
            .clone();
        let rows_data = draw
            .rows
            .and_then(|r| self.buffers.get(&r.buffer))
            .map(|b| b.data.clone());
        let joints_data = draw
            .joints
            .and_then(|j| self.buffers.get(&j))
            .map(|b| b.data.clone());
        let own_data = draw
            .own
            .and_then(|o| self.buffers.get(&o))
            .map(|b| b.data.clone());

        let w = self.width;
        let h = self.height;
        let rw = self.render_width.clamp(1, w);
        let rh = self.render_height.clamp(1, h);
        let tri_count = (draw.index_count / 3) as usize;
        let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));

        let mut colour_buf = std::mem::take(&mut self.colour);
        let mut shown_buf = std::mem::take(&mut self.shown);
        let mut vis_buf = std::mem::take(&mut self.visibility);
        let mut depth_buf = std::mem::take(&mut self.depth);

        let depth_equal = desc.depth_equal;
        let depth_write = !depth_equal && desc.blend.is_none();
        let blend = desc.blend;
        let is_particle = vs_role == VsRole::Particle && fs_role == FsRole::Particle;

        let pc = if !is_particle {
            Some(ScenePush::parse(&draw.constants))
        } else {
            None
        };
        let particle_clip = if is_particle {
            read_mat4(&draw.constants, 0)
        } else {
            [[0.0; 4]; 4]
        };
        let particle_shape_x = if is_particle {
            read_f32_le(&draw.constants, 64)
        } else {
            0.0
        };
        let finish_ubo = own_data.as_deref().map(FinishUbo::parse);
        let toon_own = own_data.as_deref().map(OwnRawUbo::parse);

        for inst_i in 0..inst_count {
            let inst = first_inst + inst_i;
            let row = rows_data.as_deref().map(|d| read_row_instance(d, inst));
            let row_tint = row.map_or([1.0, 1.0, 1.0, 1.0], |r| r.tint);

            for t in 0..tri_count {
                let i0 = read_u32_le(&ib_data, (t * 3) * 4);
                let i1 = read_u32_le(&ib_data, (t * 3 + 1) * 4);
                let i2 = read_u32_le(&ib_data, (t * 3 + 2) * 4);

                let (v0, v1, v2) = if is_particle {
                    let r = row.unwrap_or_default();
                    (
                        eval_particle_vertex(&desc, &vb_data, i0, r, &particle_clip),
                        eval_particle_vertex(&desc, &vb_data, i1, r, &particle_clip),
                        eval_particle_vertex(&desc, &vb_data, i2, r, &particle_clip),
                    )
                } else {
                    let Some(ref p) = pc else {
                        continue;
                    };
                    (
                        eval_scene_vertex(&desc, &vb_data, i0, row, joints_data.as_deref(), p),
                        eval_scene_vertex(&desc, &vb_data, i1, row, joints_data.as_deref(), p),
                        eval_scene_vertex(&desc, &vb_data, i2, row, joints_data.as_deref(), p),
                    )
                };

                for [cv0, cv1, cv2] in clip_triangle([v0, v1, v2]) {
                    let Some(setup) = TriSetup::new(cv0, cv1, cv2, rw, rh) else {
                        continue;
                    };
                    for py in setup.min_y..setup.max_y {
                        for px in setup.min_x..setup.max_x {
                            let Some(sample) = setup.eval_pixel(px, py) else {
                                continue;
                            };
                            let idx = (py as usize) * (w as usize) + (px as usize);
                            let stored_z = depth_buf[idx];
                            let depth_pass = if depth_equal {
                                sample.z == stored_z
                            } else {
                                sample.z > stored_z
                            };
                            if !depth_pass {
                                continue;
                            }

                            if is_particle {
                                let base = self.sample_slot_lod(draw.texture, 0, sample.st, 0.0);
                                let qx = 2.0 * sample.st[0] - 1.0;
                                let qy = 2.0 * sample.st[1] - 1.0;
                                let disc = (1.0 - (qx * qx + qy * qy)).max(0.0);
                                let shape = 1.0 + (disc - 1.0) * particle_shape_x;
                                let amount = row_tint[3] * shape;
                                let src = [
                                    row_tint[0] * base[0] * amount,
                                    row_tint[1] * base[1] * amount,
                                    row_tint[2] * base[2] * amount,
                                    amount,
                                ];
                                if let Some(bmode) = blend {
                                    colour_buf[idx] = apply_blend(bmode, src, colour_buf[idx]);
                                }
                                continue;
                            }

                            let Some(ref p) = pc else {
                                continue;
                            };
                            let shaded = self.shade_scene_fragment(
                                pass,
                                draw,
                                fs_role,
                                frame,
                                lamps,
                                p,
                                finish_ubo.as_ref(),
                                toon_own.as_ref(),
                                row_tint,
                                inst,
                                px as f32 + 0.5,
                                py as f32 + 0.5,
                                &sample,
                            );
                            let Some((lit, out_id)) = shaded else {
                                continue; // discarded by cut-out
                            };

                            if depth_write {
                                depth_buf[idx] = sample.z;
                            }

                            if let Some(bmode) = blend {
                                colour_buf[idx] = apply_blend(bmode, lit, colour_buf[idx]);
                            } else {
                                colour_buf[idx] = lit;
                                vis_buf[idx] = [out_id, len3(sample.rel).to_bits()];
                                let is_surface = fs_role == FsRole::SurfaceToon;
                                if !is_surface && frame.forward[3] > 0.5 {
                                    shown_buf[idx] = [0, 0, 0, 0];
                                } else {
                                    shown_buf[idx] = [
                                        shown_byte(lit[0]),
                                        shown_byte(lit[1]),
                                        shown_byte(lit[2]),
                                        255,
                                    ];
                                }
                            }
                        }
                    }
                }
            }
        }

        self.colour = colour_buf;
        self.shown = shown_buf;
        self.visibility = vis_buf;
        self.depth = depth_buf;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn shade_scene_fragment(
        &self,
        pass: &PassDesc,
        draw: &DrawDesc,
        fs_role: FsRole,
        frame: &FrameUbo,
        lamps: Option<&LampsUbo>,
        pc: &ScenePush,
        finish_ubo: Option<&FinishUbo>,
        toon_own: Option<&OwnRawUbo>,
        row_tint: [f32; 4],
        inst: u32,
        frag_x: f32,
        frag_y: f32,
        sample: &FragSample,
    ) -> Option<([f32; 4], u32)> {
        let is_surface = fs_role == FsRole::SurfaceToon;
        let (is_finish, is_rows, is_bare, is_cut, is_sheer) = match fs_role {
            FsRole::Finish {
                rows,
                bare,
                cut,
                sheer,
            } => (true, rows, bare, cut, sheer),
            FsRole::ScenePlain { rows } => (false, rows, false, false, false),
            FsRole::SurfaceToon => (false, false, false, false, false),
            _ => (false, false, false, false, false),
        };

        // Cut-out discard happens BEFORE shading/writes.
        if is_cut {
            if let Some(m) = finish_ubo {
                let alpha = self.sample_slot_lod(draw.texture, 0, sample.st, 0.0)[3];
                if m.sheer[0] * alpha < m.sheer[1] {
                    return None;
                }
            }
        }

        // Geometric facing normal from analytic screen-space derivatives of `rel`.
        let mut facing = cross3(sample.drel_dx, sample.drel_dy);
        let flen = len3(facing);
        if flen > 0.0 && flen.is_finite() {
            facing = scale3(facing, 1.0 / flen);
        } else {
            facing = [0.0, 0.0, 1.0];
        }
        if dot3(facing, sample.rel) > 0.0 {
            facing = scale3(facing, -1.0);
        }

        let mut n = facing;
        let lit_len = len3(sample.lit);
        if lit_len > 0.5 && lit_len < 2.0 {
            n = scale3(sample.lit, 1.0 / lit_len);
            if dot3(n, facing) < 0.0 {
                n = scale3(n, -1.0);
            }
        }

        // Sun + 3-cascade shadow sampling.
        let mut light = [
            frame.environment[0],
            frame.environment[1],
            frame.environment[2],
        ];
        let sun_dir = [
            frame.sun_direction[0],
            frame.sun_direction[1],
            frame.sun_direction[2],
        ];
        let sun_irr = [
            frame.sun_irradiance[0],
            frame.sun_irradiance[1],
            frame.sun_irradiance[2],
        ];
        let cosine = dot3(n, sun_dir);
        let mut sunlit = 0.0f32;
        if frame.sun_direction[3] > 0.0
            && dot3(facing, sun_dir) > 0.0
            && (is_finish || cosine > 0.0)
        {
            let p_bias = add3(sample.rel, scale3(facing, frame.shadow_bias[0]));
            let s = mat4_mul_vec4(&frame.shadow_from_rel, [p_bias[0], p_bias[1], p_bias[2], 1.0]);
            let nearest = self
                .shadows
                .get(&pass.shadow)
                .map_or(1.0, |sh| sh.sample_nearest(s[0] * 0.5 + 0.5, s[1] * 0.5 + 0.5));
            let dist = len3(sample.rel);
            let faded = ((dist - frame.shadow_bias[3]) * frame.shadow_bias[2]).clamp(0.0, 1.0);
            let beyond = if !is_surface && faded > 0.0 {
                self.sun_beyond(pass, facing, sample.rel, frame)
            } else {
                1.0
            };
            let local_lit = if s[2] - frame.shadow_bias[1] <= nearest {
                1.0
            } else {
                0.0
            };
            let lit_by_sun = local_lit + (beyond - local_lit) * faded;
            if is_finish {
                sunlit = lit_by_sun;
            } else {
                light = add3(light, scale3(sun_irr, cosine * lit_by_sun));
            }
        }

        // Instance reflectance & ID.
        let mut reflectance = pc.reflectance;
        let mut id = pc.id;
        if is_rows {
            reflectance = mul3(reflectance, [row_tint[0], row_tint[1], row_tint[2]]);
            id = id.wrapping_add(inst);
        }

        if is_surface {
            let base_tex = self.sample_slot_lod(draw.texture, 0, sample.st, 0.0);
            let s_base = mul3(reflectance, [base_tex[0], base_tex[1], base_tex[2]]);
            let brightness = light[0] * 0.2126 + light[1] * 0.7152 + light[2] * 0.0722;
            let o = toon_own.copied().unwrap_or_default();
            let steps = o.own[0][0].max(1.0);
            let max_light = o.own[0][1];
            let level = if max_light > 0.0 {
                ((brightness / max_light * steps).floor().min(steps)) / steps
            } else {
                0.0
            };
            let dark = [o.own[1][0], o.own[1][1], o.own[1][2]];
            let tone = [
                dark[0] + (max_light - dark[0]) * level,
                dark[1] + (max_light - dark[1]) * level,
                dark[2] + (max_light - dark[2]) * level,
            ];
            let col = mul3(s_base, tone);
            return Some(([col[0], col[1], col[2], 1.0], id));
        }

        if !is_finish {
            // Clustered local lights for plain scene shaders.
            if frame.cells[2] > 0.0 {
                if let (Some(l_desc), Some(l_ubo)) = (pass.lights.as_ref(), lamps) {
                    self.accumulate_lamplight_plain(
                        pass,
                        l_desc,
                        l_ubo,
                        frame,
                        sample.rel,
                        facing,
                        n,
                        frag_x,
                        frag_y,
                        &mut light,
                    );
                }
            }
            let base = self.sample_slot_lod(draw.texture, 0, sample.st, 0.0);
            let col = mul3(mul3(reflectance, [base[0], base[1], base[2]]), light);
            return Some(([col[0], col[1], col[2], 1.0], id));
        }

        // PBR Finish path.
        let m = finish_ubo.copied().unwrap_or_default();
        let mut colour_here = reflectance;
        let mut there = m.sheer[0];
        let mut metallic = m.numbers[0];
        let mut roughness = m.numbers[1];
        let mut open = 1.0f32;
        let mut glowing = [m.emissive[0], m.emissive[1], m.emissive[2]];

        if !is_bare {
            if m.named[3] > 0.5 {
                let sampled = self.sample_slot_levelled(
                    draw.texture,
                    0,
                    sample.st,
                    sample.dst_dx,
                    sample.dst_dy,
                );
                colour_here = mul3(colour_here, [sampled[0], sampled[1], sampled[2]]);
                there *= sampled[3];
            }
            if m.named[0] > 0.5 {
                let measured = self.sample_slot_levelled(
                    draw.texture,
                    1,
                    sample.st,
                    sample.dst_dx,
                    sample.dst_dy,
                );
                metallic *= measured[2];
                roughness *= measured[1];
            }
            if m.emissive[3] > 0.5 {
                let sx = sample.dst_dx;
                let sy = sample.dst_dy;
                let px = sample.drel_dx;
                let py = sample.drel_dy;
                let det = sx[0] * sy[1] - sy[0] * sx[1];
                if det.abs() > 1e-30 {
                    let inv_det = 1.0 / det;
                    let along = scale3(sub3(scale3(px, sy[1]), scale3(py, sx[1])), inv_det);
                    let down = scale3(sub3(scale3(py, sx[0]), scale3(px, sy[0])), inv_det);
                    let la = len3(along);
                    let ld = len3(down);
                    let framed = la > 1e-18
                        && la < 1e18
                        && ld > 1e-18
                        && ld < 1e18
                        && la.min(ld) > 1e-2 * la.max(ld)
                        && len3(cross3(along, down)) > 1e-2 * la * ld;
                    let proj = sub3(along, scale3(n, dot3(n, along)));
                    let plen = len3(proj);
                    if framed && plen > 1e-18 && plen < 1e18 {
                        let t_vec = scale3(proj, 1.0 / plen);
                        let mut b_vec = cross3(n, t_vec);
                        if dot3(b_vec, down) > 0.0 {
                            b_vec = scale3(b_vec, -1.0);
                        }
                        let bump_s = self.sample_slot_levelled(
                            draw.texture,
                            2,
                            sample.st,
                            sample.dst_dx,
                            sample.dst_dy,
                        );
                        let bump = [
                            bump_s[0] * 2.0 - 1.0,
                            bump_s[1] * 2.0 - 1.0,
                            bump_s[2] * 2.0 - 1.0,
                        ];
                        let scale = m.numbers[2];
                        let turned = add3(
                            add3(scale3(t_vec, bump[0] * scale), scale3(b_vec, bump[1] * scale)),
                            scale3(n, bump[2]),
                        );
                        let tlen = len3(turned);
                        if tlen > 1e-6 && tlen < 1e6 {
                            n = scale3(turned, 1.0 / tlen);
                        }
                    }
                }
            }
            if m.named[1] > 0.5 {
                let occ = self.sample_slot_levelled(
                    draw.texture,
                    3,
                    sample.st,
                    sample.dst_dx,
                    sample.dst_dy,
                );
                open = 1.0 + m.numbers[3] * (occ[0] - 1.0);
            }
            if m.named[2] > 0.5 {
                let em = self.sample_slot_levelled(
                    draw.texture,
                    4,
                    sample.st,
                    sample.dst_dx,
                    sample.dst_dy,
                );
                glowing = mul3(glowing, [em[0], em[1], em[2]]);
            }
        }

        let rlen = len3(sample.rel);
        let to_eye = if rlen > 1e-18 {
            scale3(sample.rel, -1.0 / rlen)
        } else {
            [0.0, 0.0, 1.0]
        };
        let env = [
            frame.environment[0],
            frame.environment[1],
            frame.environment[2],
        ];
        let mut sent = add3(
            scale3(
                mul3(under_sky(colour_here, metallic, roughness, n, to_eye), env),
                open,
            ),
            glowing,
        );
        let nv = dot3(n, to_eye);
        if nv > 0.0 {
            let nl = dot3(n, sun_dir);
            if sunlit > 0.0 && nl > 0.0 {
                let contrib = lit_by(colour_here, metallic, roughness, n, to_eye, sun_dir, nl, nv);
                sent = add3(sent, scale3(mul3(contrib, sun_irr), PI * sunlit));
            }
            if frame.cells[2] > 0.0 {
                if let (Some(l_desc), Some(l_ubo)) = (pass.lights.as_ref(), lamps) {
                    self.accumulate_lamplight_finish(
                        pass,
                        l_desc,
                        l_ubo,
                        frame,
                        sample.rel,
                        facing,
                        n,
                        colour_here,
                        metallic,
                        roughness,
                        to_eye,
                        nv,
                        frag_x,
                        frag_y,
                        &mut sent,
                    );
                }
            }
        }

        let out = if is_sheer {
            [sent[0] * there, sent[1] * there, sent[2] * there, there]
        } else {
            [sent[0], sent[1], sent[2], 1.0]
        };
        Some((out, id))
    }

    fn sun_beyond(
        &self,
        pass: &PassDesc,
        facing: [f32; 3],
        rel: [f32; 3],
        frame: &FrameUbo,
    ) -> f32 {
        if frame.cells[3] < 0.5 {
            return 1.0;
        }
        let dist = len3(rel);
        let p1 = add3(rel, scale3(facing, frame.shadow1_bias[0]));
        let s1 = mat4_mul_vec4(&frame.shadow1_from_rel, [p1[0], p1[1], p1[2], 1.0]);
        let sh1_id = pass.far_shadows[0].unwrap_or(pass.shadow);
        let nearest1 = self
            .shadows
            .get(&sh1_id)
            .map_or(1.0, |sh| sh.sample_nearest(s1[0] * 0.5 + 0.5, s1[1] * 0.5 + 0.5));
        let lit1 = if s1[2] - frame.shadow1_bias[1] <= nearest1 {
            1.0
        } else {
            0.0
        };
        let faded1 = ((dist - frame.shadow1_bias[3]) * frame.shadow1_bias[2]).clamp(0.0, 1.0);
        if faded1 <= 0.0 || !faded1.is_finite() {
            return lit1;
        }
        let beyond1 = if frame.cells[3] > 1.5 {
            let p2 = add3(rel, scale3(facing, frame.shadow2_bias[0]));
            let s2 = mat4_mul_vec4(&frame.shadow2_from_rel, [p2[0], p2[1], p2[2], 1.0]);
            let sh2_id = pass.far_shadows[1].unwrap_or(pass.shadow);
            let nearest2 = self
                .shadows
                .get(&sh2_id)
                .map_or(1.0, |sh| sh.sample_nearest(s2[0] * 0.5 + 0.5, s2[1] * 0.5 + 0.5));
            let last2 = if s2[2] - frame.shadow2_bias[1] <= nearest2 {
                1.0
            } else {
                0.0
            };
            let faded2 =
                ((dist - frame.shadow2_bias[3]) * frame.shadow2_bias[2]).clamp(0.0, 1.0);
            last2 + (1.0 - last2) * faded2
        } else {
            1.0
        };
        lit1 + (beyond1 - lit1) * faded1
    }

    #[allow(clippy::too_many_arguments)]
    fn spot_unhidden(
        &self,
        pass: &PassDesc,
        l_desc: &atrium_gpu_native_proto::LightsDesc,
        lamps: &LampsUbo,
        light_idx: usize,
        range: f32,
        rel: [f32; 3],
        facing: [f32; 3],
    ) -> bool {
        let target_f = light_idx as f32;
        for which in 0..4 {
            if lamps.shadowed[which] == target_f {
                let m = &lamps.map_from_rel[which];
                let wide = lamps.texel[which];
                let row3 = [m[0][3], m[1][3], m[2][3], m[3][3]];
                let along = dot4(row3, [rel[0], rel[1], rel[2], 1.0]).max(NEAR_A_SPOT);
                let step_off = 1.5 * wide * along;
                let p = add3(rel, scale3(facing, step_off));
                let s = mat4_mul_vec4(m, [p[0], p[1], p[2], 1.0]);
                if s[3] <= NEAR_A_SPOT || !s[3].is_finite() {
                    return true;
                }
                let ax = (s[0] / s[3]) * 0.5 + 0.5;
                let ay = (s[1] / s[3]) * 0.5 + 0.5;
                if !(0.0..=1.0).contains(&ax) || !(0.0..=1.0).contains(&ay) {
                    return true;
                }
                let sid = l_desc.shadows[which].unwrap_or(pass.shadow);
                let d_map = self
                    .shadows
                    .get(&sid)
                    .map_or(1.0, |sh| sh.sample_nearest(ax, ay));
                let denom = range - d_map * (range - NEAR_A_SPOT);
                let nearest = if denom > 1e-6 {
                    NEAR_A_SPOT * range / denom
                } else {
                    range
                };
                return s[3] - step_off - 0.002 <= nearest;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_lamplight_plain(
        &self,
        pass: &PassDesc,
        l_desc: &atrium_gpu_native_proto::LightsDesc,
        lamps: &LampsUbo,
        frame: &FrameUbo,
        rel: [f32; 3],
        facing: [f32; 3],
        n: [f32; 3],
        frag_x: f32,
        frag_y: f32,
        light: &mut [f32; 3],
    ) {
        let Some(row_bytes) = self.cell_row_bytes(l_desc.cells, frame, rel, frag_x, frag_y) else {
            return;
        };
        let count = (row_bytes[0] as usize).min(32).min(row_bytes.len().saturating_sub(1));
        for &num_b in &row_bytes[1..=count] {
            let num = num_b as usize;
            let Some((to, faint, power_rgb, range)) = eval_lamp(lamps, num, rel) else {
                continue;
            };
            if faint > 0.0 && dot3(facing, to) > 0.0 {
                let nl = dot3(n, to);
                if nl > 0.0 && self.spot_unhidden(pass, l_desc, lamps, num, range, rel, facing) {
                    *light = add3(*light, scale3(power_rgb, faint * (nl / PI)));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_lamplight_finish(
        &self,
        pass: &PassDesc,
        l_desc: &atrium_gpu_native_proto::LightsDesc,
        lamps: &LampsUbo,
        frame: &FrameUbo,
        rel: [f32; 3],
        facing: [f32; 3],
        n: [f32; 3],
        colour_here: [f32; 3],
        metallic: f32,
        roughness: f32,
        to_eye: [f32; 3],
        nv: f32,
        frag_x: f32,
        frag_y: f32,
        sent: &mut [f32; 3],
    ) {
        let Some(row_bytes) = self.cell_row_bytes(l_desc.cells, frame, rel, frag_x, frag_y) else {
            return;
        };
        let count = (row_bytes[0] as usize).min(32).min(row_bytes.len().saturating_sub(1));
        for &num_b in &row_bytes[1..=count] {
            let num = num_b as usize;
            let Some((to, faint, power_rgb, range)) = eval_lamp(lamps, num, rel) else {
                continue;
            };
            if faint > 0.0 && dot3(facing, to) > 0.0 {
                let nl = dot3(n, to);
                if nl > 0.0 && self.spot_unhidden(pass, l_desc, lamps, num, range, rel, facing) {
                    let arriving = scale3(power_rgb, faint);
                    let brdf = lit_by(colour_here, metallic, roughness, n, to_eye, to, nl, nv);
                    *sent = add3(*sent, mul3(brdf, arriving));
                }
            }
        }
    }

    fn cell_row_bytes(
        &self,
        cells_tex_id: u32,
        frame: &FrameUbo,
        rel: [f32; 3],
        frag_x: f32,
        frag_y: f32,
    ) -> Option<&[u8]> {
        let tex = self.textures.get(&cells_tex_id)?;
        let (cw, ch) = tex.size_l0();
        if cw == 0 || ch == 0 {
            return None;
        }
        let fwd = [frame.forward[0], frame.forward[1], frame.forward[2]];
        let depth = dot3(rel, fwd);
        let slice = (24.0 * (depth.max(1e-6) / 0.1).ln() / 10000.0_f32.ln())
            .floor()
            .clamp(0.0, 23.0);
        let tile_x = (frag_x * frame.cells[0]).floor().clamp(0.0, 15.0);
        let tile_y = (frag_y * frame.cells[1]).floor().clamp(0.0, 8.0);
        let row_idx = (tile_x + 16.0 * (tile_y + 9.0 * slice)) as usize;
        if row_idx >= ch as usize {
            return None;
        }
        let stride = (cw as usize) * 4;
        let off = row_idx * stride;
        tex.raw_l0.get(off..off + stride)
    }

    fn rasterize_show_draw(&mut self, draw: &DrawDesc, pid: u32) -> BackendResult<()> {
        let pipe = self
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::invalid("unknown show pipeline"))?;
        let desc = &pipe.resolved.desc;
        let vb = self
            .buffers
            .get(&draw.vertices)
            .ok_or_else(|| BackendError::invalid("unknown show vertex buffer"))?;
        let ib = self
            .buffers
            .get(&draw.indices)
            .ok_or_else(|| BackendError::invalid("unknown show index buffer"))?;
        let w = self.width;
        let h = self.height;
        let rw = self.render_width.clamp(1, w);
        let rh = self.render_height.clamp(1, h);
        let scaled = rw < w || rh < h;
        let tri_count = (draw.index_count / 3) as usize;

        for t in 0..tri_count {
            let i0 = read_u32_le(&ib.data, (t * 3) * 4);
            let i1 = read_u32_le(&ib.data, (t * 3 + 1) * 4);
            let i2 = read_u32_le(&ib.data, (t * 3 + 2) * 4);
            let v0 = eval_show_vertex(desc, &vb.data, i0);
            let v1 = eval_show_vertex(desc, &vb.data, i1);
            let v2 = eval_show_vertex(desc, &vb.data, i2);

            for [cv0, cv1, cv2] in clip_triangle([v0, v1, v2]) {
                let Some(setup) = TriSetup::new(cv0, cv1, cv2, w, h) else {
                    continue;
                };
                for py in setup.min_y..setup.max_y {
                    for px in setup.min_x..setup.max_x {
                        let Some(sample) = setup.eval_pixel(px, py) else {
                            continue;
                        };
                        let c = if !scaled {
                            let tx = (sample.st[0].clamp(0.0, 1.0) * w as f32)
                                .floor()
                                .clamp(0.0, (w - 1) as f32) as usize;
                            let ty = (sample.st[1].clamp(0.0, 1.0) * h as f32)
                                .floor()
                                .clamp(0.0, (h - 1) as f32) as usize;
                            self.colour[ty * (w as usize) + tx]
                        } else {
                            let u = (sample.st[0].clamp(0.0, 1.0) * (rw as f32) - 0.5)
                                .clamp(0.0, (rw - 1) as f32);
                            let v = (sample.st[1].clamp(0.0, 1.0) * (rh as f32) - 0.5)
                                .clamp(0.0, (rh - 1) as f32);
                            let x0 = u.floor() as usize;
                            let y0 = v.floor() as usize;
                            let x1 = (x0 + 1).min((rw - 1) as usize);
                            let y1 = (y0 + 1).min((rh - 1) as usize);
                            let fx = u - (x0 as f32);
                            let fy = v - (y0 as f32);
                            let stride = w as usize;
                            let c00 = self.colour[y0 * stride + x0];
                            let c10 = self.colour[y0 * stride + x1];
                            let c01 = self.colour[y1 * stride + x0];
                            let c11 = self.colour[y1 * stride + x1];
                            let mut out = [0.0f32; 4];
                            for ch in 0..4 {
                                let top = c00[ch] + (c10[ch] - c00[ch]) * fx;
                                let bot = c01[ch] + (c11[ch] - c01[ch]) * fx;
                                out[ch] = top + (bot - top) * fy;
                            }
                            out
                        };
                        let idx = (py as usize) * (w as usize) + (px as usize);
                        self.shown[idx] = [shown_byte(c[0]), shown_byte(c[1]), shown_byte(c[2]), 255];
                    }
                }
            }
        }
        Ok(())
    }

    fn checked_stripe_bounds(
        &self,
        start_row: u32,
        row_count: u32,
        elem_bytes: usize,
    ) -> BackendResult<(usize, usize, usize, u32, usize)> {
        if row_count == 0 {
            return Err(BackendError::invalid("readback row_count must be > 0"));
        }
        let end_row_u32 = start_row
            .checked_add(row_count)
            .ok_or_else(|| BackendError::invalid("readback row range overflow"))?;
        if end_row_u32 > self.height {
            return Err(BackendError::invalid("readback row range out of bounds"));
        }
        let w = self.width as usize;
        let sr = start_row as usize;
        let rc = row_count as usize;
        let end_row = end_row_u32 as usize;
        let row_stride_usize = w
            .checked_mul(elem_bytes)
            .ok_or_else(|| BackendError::invalid("readback row stride overflow"))?;
        let row_stride = u32::try_from(row_stride_usize)
            .map_err(|_| BackendError::invalid("readback row stride exceeds u32"))?;
        let total_bytes = row_stride_usize
            .checked_mul(rc)
            .ok_or_else(|| BackendError::invalid("readback byte size overflow"))?;
        Ok((sr, end_row, w, row_stride, total_bytes))
    }

    fn copy_colour_stripe(&self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let (sr, end_row, w, row_stride, total_bytes) =
            self.checked_stripe_bounds(start_row, row_count, 16)?;
        let mut data = Vec::with_capacity(total_bytes);
        for y in sr..end_row {
            let row_base = y
                .checked_mul(w)
                .ok_or_else(|| BackendError::invalid("colour row offset overflow"))?;
            for x in 0..w {
                let idx = row_base
                    .checked_add(x)
                    .ok_or_else(|| BackendError::invalid("colour pixel index overflow"))?;
                let c = *self
                    .colour
                    .get(idx)
                    .ok_or_else(|| BackendError::invalid("colour readback out of bounds"))?;
                for ch in c {
                    data.extend_from_slice(&ch.to_le_bytes());
                }
            }
        }
        Ok(ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: row_stride,
            data,
        })
    }

    fn copy_shown_stripe(&self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let (sr, end_row, w, row_stride, total_bytes) =
            self.checked_stripe_bounds(start_row, row_count, 4)?;
        let mut data = Vec::with_capacity(total_bytes);
        if self.read_as == Some(ReadbackMode::Shown) {
            for y in sr..end_row {
                let row_base = y
                    .checked_mul(w)
                    .ok_or_else(|| BackendError::invalid("shown row offset overflow"))?;
                for x in 0..w {
                    let idx = row_base
                        .checked_add(x)
                        .ok_or_else(|| BackendError::invalid("shown pixel index overflow"))?;
                    let px = *self
                        .shown
                        .get(idx)
                        .ok_or_else(|| BackendError::invalid("shown readback out of bounds"))?;
                    data.extend_from_slice(&px);
                }
            }
        } else {
            let rw = self.render_width.clamp(1, self.width) as usize;
            let rh = self.render_height.clamp(1, self.height) as usize;
            let h = self.height as usize;
            for y in sr..end_row {
                let sy = if rh < h { (y * rh) / h } else { y };
                let row_base = sy
                    .checked_mul(w)
                    .ok_or_else(|| BackendError::invalid("colour row offset overflow"))?;
                for x in 0..w {
                    let sx = if rw < w { (x * rw) / w } else { x };
                    let idx = row_base
                        .checked_add(sx)
                        .ok_or_else(|| BackendError::invalid("colour pixel index overflow"))?;
                    let c = *self
                        .colour
                        .get(idx)
                        .ok_or_else(|| BackendError::invalid("colour readback out of bounds"))?;
                    data.push(shown_byte(c[0]));
                    data.push(shown_byte(c[1]));
                    data.push(shown_byte(c[2]));
                    data.push(255);
                }
            }
        }
        Ok(ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: row_stride,
            data,
        })
    }
}

impl Backend for CpuBackend {
    fn shader_target(&self) -> ShaderTarget {
        self.target
    }

    fn caps_flags(&self, transport_supports_fdpass: bool) -> u32 {
        let mut flags =
            CAP_SHOW | CAP_TIMESTAMPS | CAP_CPU_BACKEND | CAP_DYNAMIC_RENDER_SCALE | CAP_VISBUF;
        if transport_supports_fdpass {
            flags |= CAP_EXPORT_SHARE;
        }
        flags
    }

    fn adapter_name(&self) -> &str {
        "atrium-native-cpu"
    }

    fn timestamp_info(&self) -> Option<GpuTimestampInfo> {
        Some(self.timestamp_info)
    }

    fn init_surface(&mut self, width: u32, height: u32) -> BackendResult<()> {
        let n = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| BackendError::invalid("surface pixel count overflow"))?;
        self.width = width;
        self.height = height;
        self.render_width = width;
        self.render_height = height;
        self.colour = vec![[0.0; 4]; n];
        self.shown = vec![[0, 0, 0, 255]; n];
        self.visibility = vec![[0, 0]; n];
        self.visbuf = vec![[0, 0]; n];
        self.depth = vec![0.0; n];
        Ok(())
    }

    fn get_target_budget(&self) -> TargetBudget {
        self.target_budget
    }

    fn set_render_scale(&mut self, render_width: u32, render_height: u32) -> BackendResult<()> {
        if self.width == 0 || self.height == 0 {
            return Err(BackendError::invalid("surface not initialized"));
        }
        if render_width == 0
            || render_width > self.width
            || render_height == 0
            || render_height > self.height
        {
            return Err(BackendError::invalid(
                "set_render_scale extent must be in 1..=surface extent",
            ));
        }
        // Zero reallocation: reuse pre-allocated surface buffers with updated viewport.
        self.render_width = render_width;
        self.render_height = render_height;
        Ok(())
    }

    fn set_visbuf(&mut self, enabled: bool) -> BackendResult<()> {
        self.visbuf_enabled = enabled;
        Ok(())
    }

    fn create_buffer(
        &mut self,
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        data: &[u8],
    ) -> BackendResult<()> {
        let logical = usize::try_from(total_bytes)
            .map_err(|_| BackendError::invalid("buffer total_bytes overflow"))?;
        let mut buf = vec![0u8; logical];
        if !data.is_empty() {
            buf.get_mut(..data.len())
                .ok_or_else(|| BackendError::invalid("initial buffer data exceeds total_bytes"))?
                .copy_from_slice(data);
        }
        self.buffers.insert(
            id,
            CpuBuffer {
                usage,
                total_bytes: logical,
                data: buf,
            },
        );
        Ok(())
    }

    fn write_buffer(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()> {
        let buf = self
            .buffers
            .get_mut(&id)
            .ok_or_else(|| BackendError::invalid("unknown buffer id"))?;
        let off = usize::try_from(offset)
            .map_err(|_| BackendError::invalid("write_buffer offset overflow"))?;
        let end = off
            .checked_add(data.len())
            .ok_or_else(|| BackendError::invalid("write_buffer end overflow"))?;
        buf.data
            .get_mut(off..end)
            .ok_or_else(|| BackendError::invalid("write_buffer out of bounds"))?
            .copy_from_slice(data);
        let _ = buf.usage;
        Ok(())
    }

    fn destroy_buffer(&mut self, id: u32) -> BackendResult<()> {
        self.buffers.remove(&id);
        Ok(())
    }

    fn create_texture(
        &mut self,
        id: u32,
        plain: bool,
        levels: &[(u32, u32)],
        data: &[u8],
    ) -> BackendResult<()> {
        let mut packed_total = 0usize;
        for &(lw, lh) in levels {
            let b = (lw as usize)
                .checked_mul(lh as usize)
                .and_then(|p| p.checked_mul(4))
                .ok_or_else(|| BackendError::invalid("texture byte size overflow"))?;
            packed_total = packed_total
                .checked_add(b)
                .ok_or_else(|| BackendError::invalid("texture total byte size overflow"))?;
        }
        let mut staging = vec![0u8; packed_total];
        if !data.is_empty() {
            staging
                .get_mut(..data.len())
                .ok_or_else(|| BackendError::invalid("initial texture data exceeds total"))?
                .copy_from_slice(data);
        }
        let mut tex = CpuTexture {
            plain,
            levels: Vec::new(),
            raw_l0: Vec::new(),
            packed_levels: levels.to_vec(),
            packed_staging: staging,
            packed_total,
            written: data.len(),
        };
        if tex.written == tex.packed_total {
            tex.finalize()?;
        }
        self.textures.insert(id, tex);
        Ok(())
    }

    fn upload_texture_chunk(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()> {
        let tex = self
            .textures
            .get_mut(&id)
            .ok_or_else(|| BackendError::invalid("unknown texture id"))?;
        let off = usize::try_from(offset)
            .map_err(|_| BackendError::invalid("texture chunk offset overflow"))?;
        let end = off
            .checked_add(data.len())
            .ok_or_else(|| BackendError::invalid("texture chunk end overflow"))?;
        tex.packed_staging
            .get_mut(off..end)
            .ok_or_else(|| BackendError::invalid("texture chunk out of bounds"))?
            .copy_from_slice(data);
        tex.written = tex.written.max(end);
        if tex.written == tex.packed_total {
            tex.finalize()?;
        }
        Ok(())
    }

    fn create_texture_group(
        &mut self,
        id: u32,
        members: [Option<u32>; TEXTURE_GROUP_LEN],
    ) -> BackendResult<()> {
        self.groups.insert(id, members);
        Ok(())
    }

    fn destroy_texture(&mut self, id: u32) -> BackendResult<()> {
        if self.groups.remove(&id).is_some() {
            return Ok(());
        }
        self.textures.remove(&id);
        self.groups.retain(|_, members| !members.contains(&Some(id)));
        Ok(())
    }

    fn create_shadow_target(&mut self, id: u32, side: u32) -> BackendResult<()> {
        let n = (side as usize)
            .checked_mul(side as usize)
            .ok_or_else(|| BackendError::invalid("shadow target pixel overflow"))?;
        self.shadows.insert(
            id,
            CpuShadow {
                side,
                depth: vec![1.0; n],
                drawn: false,
            },
        );
        Ok(())
    }

    fn load_pipeline(&mut self, id: u32, resolved: ResolvedPipeline) -> BackendResult<()> {
        let vs_role = classify_vs(&resolved.desc);
        let fs_role = classify_fs(
            &resolved.desc,
            resolved.fragment.as_ref().map(|f| &f.manifest),
        );
        let synth_vs_va = SYNTH_SHADER_BASE_VA + self.next_synth_shader_slot * 0x1000;
        self.next_synth_shader_slot += 1;
        let synth_ps_va = if resolved.fragment.is_some() {
            let va = SYNTH_SHADER_BASE_VA + self.next_synth_shader_slot * 0x1000;
            self.next_synth_shader_slot += 1;
            va
        } else {
            SYNTH_NULL_PS_VA
        };
        self.pipelines.insert(
            id,
            CpuPipeline {
                resolved,
                vs_role,
                fs_role,
                synth_vs_va,
                synth_ps_va,
                made: [false; 3],
            },
        );
        Ok(())
    }

    fn make_ready(&mut self, pipelines: &[u32], showing: bool) -> BackendResult<u64> {
        let kept = Kept::for_mode(self.readback, showing);
        for &pid in pipelines {
            self.realize_pipeline(pid, kept)?;
        }
        Ok(self.pipelines_made)
    }

    fn set_readback(&mut self, mode: ReadbackMode) -> BackendResult<()> {
        self.readback = mode;
        Ok(())
    }

    fn render_pass(&mut self, pass: &PassDesc) -> BackendResult<(Option<u64>, u64)> {
        let t0 = Instant::now();
        let is_shadow = {
            let p = self
                .pipelines
                .get(&pass.pipeline)
                .ok_or_else(|| BackendError::invalid("unknown pass pipeline"))?;
            !p.resolved.desc.depth_only
                && (p.resolved.desc.fragment.is_none() || p.resolved.desc.cut)
        };

        if is_shadow {
            self.execute_shadow_pass(pass)?;
            let us = t0.elapsed().as_micros().max(1) as u64;
            if self.timing_enabled {
                push_sample(&mut self.cpu_parts[0], us);
                push_sample(&mut self.gpu_parts[0], us);
            }
            return Ok((self.last_scene_us, self.pipelines_made));
        }

        self.execute_scene_pass(pass)?;
        let scene_us = t0.elapsed().as_micros().max(1) as u64;
        self.last_scene_us = Some(scene_us);
        self.read_as = Some(self.readback);
        if self.timing_enabled {
            push_sample(&mut self.cpu_parts[1], scene_us);
        }
        Ok((self.last_scene_us, self.pipelines_made))
    }

    fn read_colour(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        self.copy_colour_stripe(start_row, row_count)
    }

    fn read_visibility(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let (sr, end_row, w, row_stride, total_bytes) =
            self.checked_stripe_bounds(start_row, row_count, 8)?;
        let mut data = Vec::with_capacity(total_bytes);
        for y in sr..end_row {
            let row_base = y
                .checked_mul(w)
                .ok_or_else(|| BackendError::invalid("visibility row offset overflow"))?;
            for x in 0..w {
                let idx = row_base
                    .checked_add(x)
                    .ok_or_else(|| BackendError::invalid("visibility pixel index overflow"))?;
                let v = *self
                    .visibility
                    .get(idx)
                    .ok_or_else(|| BackendError::invalid("visibility readback out of bounds"))?;
                data.extend_from_slice(&v[0].to_le_bytes());
                data.extend_from_slice(&v[1].to_le_bytes());
            }
        }
        Ok(ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: row_stride,
            data,
        })
    }

    fn read_shown(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let t0 = Instant::now();
        let stripe = self.copy_shown_stripe(start_row, row_count)?;
        if self.timing_enabled
            && self.read_as == Some(ReadbackMode::Shown)
            && start_row.checked_add(row_count) == Some(self.height)
        {
            push_sample(&mut self.cpu_parts[3], t0.elapsed().as_micros().max(1) as u64);
        }
        Ok(stripe)
    }

    fn export_share(
        &mut self,
        target: ShareTarget,
        transport_supports_fdpass: bool,
    ) -> BackendResult<ShareExport> {
        // Use side-effect-free stripe helpers so ExportShare never pollutes `cpu_parts[3]`.
        let (bytes, stride_bytes, format) = match target {
            ShareTarget::Shown => {
                let stripe = self.copy_shown_stripe(0, self.height)?;
                (stripe.data, stripe.row_stride_bytes, ShareFormat::Rgba8Unorm)
            }
            ShareTarget::Colour => {
                let stripe = self.copy_colour_stripe(0, self.height)?;
                (stripe.data, stripe.row_stride_bytes, ShareFormat::Rgba32F)
            }
        };
        let size_bytes = bytes.len() as u64;
        let fd = if transport_supports_fdpass {
            let owned = sandbox::create_readonly_share_fd(&bytes)
                .map_err(|e| BackendError::runtime(format!("create_readonly_share_fd: {e}")))?;
            Some(owned)
        } else {
            None
        };
        Ok(ShareExport {
            width: self.width,
            height: self.height,
            stride_bytes,
            size_bytes,
            format,
            fd,
        })
    }

    fn set_timing(
        &mut self,
        enabled: bool,
        calibrate_gpu: bool,
    ) -> BackendResult<Option<GpuTimestampInfo>> {
        self.timing_enabled = enabled;
        if calibrate_gpu {
            // Exercise calibration PM4 emission without polluting pass sample counts!
            let cal_dw = emit_timestamp_calibration_pm4(SYNTH_TS_BASE_VA + 64)
                .map_err(BackendError::runtime)?;
            if cal_dw.is_empty() {
                return Err(BackendError::runtime("calibration PM4 stream empty"));
            }
            let t0 = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            let dt = t0.elapsed().as_nanos() as f64;
            if dt > 0.0 {
                self.timestamp_info.calibration_ratio = Some(1.0);
            }
        }
        Ok(Some(self.timestamp_info))
    }

    fn get_timing(&self) -> TimingSnapshot {
        let cpu_parts = if self.timing_enabled {
            Some([
                summarize_percentiles(&self.cpu_parts[0]),
                summarize_percentiles(&self.cpu_parts[1]),
                summarize_percentiles(&self.cpu_parts[2]),
                summarize_percentiles(&self.cpu_parts[3]),
            ])
        } else {
            None
        };
        let gpu_parts = if self.timing_enabled {
            Some(GpuParts {
                shadow: summarize_percentiles(&self.gpu_parts[0]),
                depth_prepass: summarize_percentiles(&self.gpu_parts[1]),
                scene_colour: summarize_percentiles(&self.gpu_parts[2]),
                show: summarize_percentiles(&self.gpu_parts[3]),
            })
        } else {
            None
        };
        TimingSnapshot {
            cpu_parts,
            gpu_parts,
            timestamp_info: Some(self.timestamp_info),
            last_scene_us: self.last_scene_us,
            pipelines_made: self.pipelines_made,
        }
    }
}

// ---------- UBO / Push Constant / Vertex Helpers ----------

#[derive(Clone, Copy)]
struct FrameUbo {
    shadow_from_rel: [[f32; 4]; 4],
    environment: [f32; 4],
    sun_direction: [f32; 4],
    sun_irradiance: [f32; 4],
    shadow_bias: [f32; 4],
    forward: [f32; 4],
    cells: [f32; 4],
    shadow1_from_rel: [[f32; 4]; 4],
    shadow2_from_rel: [[f32; 4]; 4],
    shadow1_bias: [f32; 4],
    shadow2_bias: [f32; 4],
}

impl FrameUbo {
    fn parse(raw: &[u8]) -> Self {
        let mut padded = [0u8; MAX_FRAME_CONSTANTS];
        let n = raw.len().min(MAX_FRAME_CONSTANTS);
        padded[..n].copy_from_slice(&raw[..n]);
        Self {
            shadow_from_rel: read_mat4(&padded, 0),
            environment: read_vec4(&padded, 64),
            sun_direction: read_vec4(&padded, 80),
            sun_irradiance: read_vec4(&padded, 96),
            shadow_bias: read_vec4(&padded, 112),
            forward: read_vec4(&padded, 128),
            cells: read_vec4(&padded, 144),
            shadow1_from_rel: read_mat4(&padded, 160),
            shadow2_from_rel: read_mat4(&padded, 224),
            shadow1_bias: read_vec4(&padded, 288),
            shadow2_bias: read_vec4(&padded, 304),
        }
    }
}

struct LampsUbo {
    rows: Vec<[f32; 4]>,
    map_from_rel: [[[f32; 4]; 4]; 4],
    shadowed: [f32; 4],
    texel: [f32; 4],
}

impl LampsUbo {
    fn parse(raw: &[u8]) -> Self {
        let mut padded = vec![0u8; MAX_LIGHT_TABLE];
        let n = raw.len().min(MAX_LIGHT_TABLE);
        padded[..n].copy_from_slice(&raw[..n]);
        let mut rows = Vec::with_capacity(768);
        for i in 0..768 {
            rows.push(read_vec4(&padded, i * 16));
        }
        let map_from_rel = [
            read_mat4(&padded, 12288),
            read_mat4(&padded, 12288 + 64),
            read_mat4(&padded, 12288 + 128),
            read_mat4(&padded, 12288 + 192),
        ];
        let shadowed = read_vec4(&padded, 12544);
        let texel = read_vec4(&padded, 12560);
        Self {
            rows,
            map_from_rel,
            shadowed,
            texel,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FinishUbo {
    numbers: [f32; 4],
    emissive: [f32; 4],
    sheer: [f32; 4],
    named: [f32; 4],
}

impl FinishUbo {
    fn parse(raw: &[u8]) -> Self {
        let mut padded = [0u8; OWN_BYTES as usize];
        let n = raw.len().min(OWN_BYTES as usize);
        padded[..n].copy_from_slice(&raw[..n]);
        Self {
            numbers: read_vec4(&padded, 0),
            emissive: read_vec4(&padded, 16),
            sheer: read_vec4(&padded, 32),
            named: read_vec4(&padded, 48),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct OwnRawUbo {
    own: [[f32; 4]; 4],
}

impl OwnRawUbo {
    fn parse(raw: &[u8]) -> Self {
        let mut padded = [0u8; OWN_BYTES as usize];
        let n = raw.len().min(OWN_BYTES as usize);
        padded[..n].copy_from_slice(&raw[..n]);
        Self {
            own: [
                read_vec4(&padded, 0),
                read_vec4(&padded, 16),
                read_vec4(&padded, 32),
                read_vec4(&padded, 48),
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct ScenePush {
    clip_from_mesh: [[f32; 4]; 4],
    rel0: [f32; 4],
    rel1: [f32; 4],
    rel2: [f32; 4],
    reflectance: [f32; 3],
    id: u32,
}

impl ScenePush {
    fn parse(raw: &[u8]) -> Self {
        Self {
            clip_from_mesh: read_mat4(raw, 0),
            rel0: read_vec4(raw, 64),
            rel1: read_vec4(raw, 80),
            rel2: read_vec4(raw, 96),
            reflectance: [
                read_f32_le(raw, 112),
                read_f32_le(raw, 116),
                read_f32_le(raw, 120),
            ],
            id: read_u32_le(raw, 124),
        }
    }
}

#[derive(Clone, Copy)]
struct RowInstance {
    r0: [f32; 4],
    r1: [f32; 4],
    r2: [f32; 4],
    tint: [f32; 4],
}

impl Default for RowInstance {
    fn default() -> Self {
        Self {
            r0: [1.0, 0.0, 0.0, 0.0],
            r1: [0.0, 1.0, 0.0, 0.0],
            r2: [0.0, 0.0, 1.0, 0.0],
            tint: [1.0, 1.0, 1.0, 1.0],
        }
    }
}

fn read_row_instance(data: &[u8], inst: u32) -> RowInstance {
    let base = (inst as usize).saturating_mul(ROW_BYTES as usize);
    let r0 = read_vec4(data, base);
    let r1 = read_vec4(data, base + 16);
    let r2 = read_vec4(data, base + 32);
    let tint = [
        data.get(base + 48).copied().unwrap_or(255) as f32 / 255.0,
        data.get(base + 49).copied().unwrap_or(255) as f32 / 255.0,
        data.get(base + 50).copied().unwrap_or(255) as f32 / 255.0,
        data.get(base + 51).copied().unwrap_or(255) as f32 / 255.0,
    ];
    RowInstance { r0, r1, r2, tint }
}

fn read_joint(pose_data: &[u8], joint: u8) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let base = (joint as usize) * 48;
    if base + 48 > pose_data.len() || base + 48 > JOINTS_BLOCK as usize {
        return ([0.0; 4], [0.0; 4], [0.0; 4]);
    }
    (
        read_vec4(pose_data, base),
        read_vec4(pose_data, base + 16),
        read_vec4(pose_data, base + 32),
    )
}

#[derive(Clone, Copy)]
struct ClipVertex {
    clip: [f32; 4],
    rel: [f32; 3],
    st: [f32; 2],
    lit: [f32; 3],
}

fn eval_scene_vertex(
    desc: &PipelineCreateDesc,
    vb: &[u8],
    index: u32,
    row: Option<RowInstance>,
    joints: Option<&[u8]>,
    pc: &ScenePush,
) -> ClipVertex {
    let base = (index as usize).saturating_mul(desc.vertex_stride as usize);
    let mut p = [
        read_f32_le(vb, base),
        read_f32_le(vb, base + 4),
        read_f32_le(vb, base + 8),
        1.0,
    ];
    let st = match desc.uv_offset {
        Some(off) => [
            read_f32_le(vb, base + off as usize),
            read_f32_le(vb, base + off as usize + 4),
        ],
        None => [0.0, 0.0],
    };
    let mut n = match desc.normal_offset {
        Some(off) => [
            read_f32_le(vb, base + off as usize),
            read_f32_le(vb, base + off as usize + 4),
            read_f32_le(vb, base + off as usize + 8),
        ],
        None => [0.0, 0.0, 0.0],
    };

    if let Some(r) = row {
        n = moved_normal(r.r0, r.r1, r.r2, n);
        p = [dot4(r.r0, p), dot4(r.r1, p), dot4(r.r2, p), 1.0];
    }

    if let (Some(soff), Some(pose)) = (desc.skin_offset, joints) {
        let jbase = base + soff as usize;
        let wbase = jbase + 4;
        let mut p_acc = [0.0f32; 3];
        let mut n_acc = [0.0f32; 3];
        for k in 0..4 {
            let j = vb.get(jbase + k).copied().unwrap_or(0);
            let w = vb.get(wbase + k).copied().unwrap_or(0) as f32 / 255.0;
            let (jr0, jr1, jr2) = read_joint(pose, j);
            p_acc[0] += w * dot4(jr0, p);
            p_acc[1] += w * dot4(jr1, p);
            p_acc[2] += w * dot4(jr2, p);
            let mn = moved_normal(jr0, jr1, jr2, n);
            n_acc[0] += w * mn[0];
            n_acc[1] += w * mn[1];
            n_acc[2] += w * mn[2];
        }
        p = [p_acc[0], p_acc[1], p_acc[2], 1.0];
        n = n_acc;
    }

    let rel = [dot4(pc.rel0, p), dot4(pc.rel1, p), dot4(pc.rel2, p)];
    let mn = moved_normal(pc.rel0, pc.rel1, pc.rel2, n);
    let mlen = len3(mn);
    let lit = if mlen > 1e-18 && mlen < 1e18 {
        scale3(mn, 1.0 / mlen)
    } else {
        [0.0, 0.0, 0.0]
    };
    let clip = mat4_mul_vec4(&pc.clip_from_mesh, p);
    ClipVertex { clip, rel, st, lit }
}

fn eval_shadow_vertex(
    desc: &PipelineCreateDesc,
    vb: &[u8],
    index: u32,
    row: Option<RowInstance>,
    joints: Option<&[u8]>,
    clip_from_mesh: &[[f32; 4]; 4],
) -> ClipVertex {
    let base = (index as usize).saturating_mul(desc.vertex_stride as usize);
    let mut p = [
        read_f32_le(vb, base),
        read_f32_le(vb, base + 4),
        read_f32_le(vb, base + 8),
        1.0,
    ];
    let st = match desc.uv_offset {
        Some(off) => [
            read_f32_le(vb, base + off as usize),
            read_f32_le(vb, base + off as usize + 4),
        ],
        None => [0.0, 0.0],
    };
    if let Some(r) = row {
        p = [dot4(r.r0, p), dot4(r.r1, p), dot4(r.r2, p), 1.0];
    }
    if let (Some(soff), Some(pose)) = (desc.skin_offset, joints) {
        let jbase = base + soff as usize;
        let wbase = jbase + 4;
        let mut p_acc = [0.0f32; 3];
        for k in 0..4 {
            let j = vb.get(jbase + k).copied().unwrap_or(0);
            let w = vb.get(wbase + k).copied().unwrap_or(0) as f32 / 255.0;
            let (jr0, jr1, jr2) = read_joint(pose, j);
            p_acc[0] += w * dot4(jr0, p);
            p_acc[1] += w * dot4(jr1, p);
            p_acc[2] += w * dot4(jr2, p);
        }
        p = [p_acc[0], p_acc[1], p_acc[2], 1.0];
    }
    let clip = mat4_mul_vec4(clip_from_mesh, p);
    ClipVertex {
        clip,
        rel: [0.0; 3],
        st,
        lit: [0.0; 3],
    }
}

fn eval_particle_vertex(
    desc: &PipelineCreateDesc,
    vb: &[u8],
    index: u32,
    row: RowInstance,
    clip_from_rows: &[[f32; 4]; 4],
) -> ClipVertex {
    let base = (index as usize).saturating_mul(desc.vertex_stride as usize);
    let raw_p = [
        read_f32_le(vb, base),
        read_f32_le(vb, base + 4),
        read_f32_le(vb, base + 8),
        1.0,
    ];
    let st = match desc.uv_offset {
        Some(off) => [
            read_f32_le(vb, base + off as usize),
            read_f32_le(vb, base + off as usize + 4),
        ],
        None => [0.0, 0.0],
    };
    let p = [
        dot4(row.r0, raw_p),
        dot4(row.r1, raw_p),
        dot4(row.r2, raw_p),
        1.0,
    ];
    let clip = mat4_mul_vec4(clip_from_rows, p);
    ClipVertex {
        clip,
        rel: [0.0; 3],
        st,
        lit: [0.0; 3],
    }
}

fn eval_show_vertex(desc: &PipelineCreateDesc, vb: &[u8], index: u32) -> ClipVertex {
    let base = (index as usize).saturating_mul(desc.vertex_stride as usize);
    let pos = [
        read_f32_le(vb, base),
        read_f32_le(vb, base + 4),
        read_f32_le(vb, base + 8),
        1.0,
    ];
    let st = match desc.uv_offset {
        Some(off) => [
            read_f32_le(vb, base + off as usize),
            read_f32_le(vb, base + off as usize + 4),
        ],
        None => [0.0, 0.0],
    };
    ClipVertex {
        clip: pos,
        rel: [0.0; 3],
        st,
        lit: [0.0; 3],
    }
}

// ---------- Homogeneous 3D Clipping & Triangle Rasterizer ----------

fn clip_plane_dist(v: &ClipVertex, plane: usize) -> f32 {
    let c = v.clip;
    match plane {
        0 => c[0] + c[3], // x >= -w
        1 => c[3] - c[0], // x <= w
        2 => c[1] + c[3], // y >= -w
        3 => c[3] - c[1], // y <= w
        4 => c[2],        // z >= 0
        _ => c[3] - c[2], // z <= w
    }
}

fn lerp_clip_vertex(a: &ClipVertex, b: &ClipVertex, t: f32) -> ClipVertex {
    let mix = |x: f32, y: f32| x + (y - x) * t;
    ClipVertex {
        clip: [
            mix(a.clip[0], b.clip[0]),
            mix(a.clip[1], b.clip[1]),
            mix(a.clip[2], b.clip[2]),
            mix(a.clip[3], b.clip[3]),
        ],
        rel: [
            mix(a.rel[0], b.rel[0]),
            mix(a.rel[1], b.rel[1]),
            mix(a.rel[2], b.rel[2]),
        ],
        st: [mix(a.st[0], b.st[0]), mix(a.st[1], b.st[1])],
        lit: [
            mix(a.lit[0], b.lit[0]),
            mix(a.lit[1], b.lit[1]),
            mix(a.lit[2], b.lit[2]),
        ],
    }
}

fn clip_triangle(tri: [ClipVertex; 3]) -> Vec<[ClipVertex; 3]> {
    // Fast-path: completely inside all 6 clip planes with positive w.
    if tri.iter().all(|v| {
        let w = v.clip[3];
        w > 1e-7
            && v.clip[0] >= -w
            && v.clip[0] <= w
            && v.clip[1] >= -w
            && v.clip[1] <= w
            && v.clip[2] >= 0.0
            && v.clip[2] <= w
    }) {
        return vec![tri];
    }

    let mut poly: Vec<ClipVertex> = tri.to_vec();
    let mut next: Vec<ClipVertex> = Vec::with_capacity(9);

    for plane in 0..6 {
        next.clear();
        if poly.is_empty() {
            return Vec::new();
        }
        let n = poly.len();
        for i in 0..n {
            let cur = poly[i];
            let nxt = poly[(i + 1) % n];
            let d0 = clip_plane_dist(&cur, plane);
            let d1 = clip_plane_dist(&nxt, plane);
            let in0 = d0 >= 0.0;
            let in1 = d1 >= 0.0;
            if in0 {
                next.push(cur);
            }
            if in0 != in1 {
                let denom = d0 - d1;
                if denom.abs() > 1e-20 {
                    let t = (d0 / denom).clamp(0.0, 1.0);
                    next.push(lerp_clip_vertex(&cur, &nxt, t));
                }
            }
        }
        std::mem::swap(&mut poly, &mut next);
    }

    if poly.len() < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() - 2);
    for i in 1..(poly.len() - 1) {
        out.push([poly[0], poly[i], poly[i + 1]]);
    }
    out
}

struct FragSample {
    z: f32,
    rel: [f32; 3],
    st: [f32; 2],
    lit: [f32; 3],
    drel_dx: [f32; 3],
    drel_dy: [f32; 3],
    dst_dx: [f32; 2],
    dst_dy: [f32; 2],
}

struct TriSetup {
    sx: [f32; 3],
    sy: [f32; 3],
    sz: [f32; 3],
    inv_w: [f32; 3],
    rel_w: [[f32; 3]; 3],
    st_w: [[f32; 2]; 3],
    lit_w: [[f32; 3]; 3],
    inv_area: f32,
    top_left_12: bool,
    top_left_20: bool,
    top_left_01: bool,
    dw_dx: f32,
    dw_dy: f32,
    drelw_dx: [f32; 3],
    drelw_dy: [f32; 3],
    dstw_dx: [f32; 2],
    dstw_dy: [f32; 2],
    min_x: u32,
    max_x: u32,
    min_y: u32,
    max_y: u32,
}

impl TriSetup {
    fn new(v0: ClipVertex, mut v1: ClipVertex, mut v2: ClipVertex, width: u32, height: u32) -> Option<Self> {
        if v0.clip[3] <= 1e-7 || v1.clip[3] <= 1e-7 || v2.clip[3] <= 1e-7 {
            return None;
        }
        let wf = width as f32;
        let hf = height as f32;
        let screen = |v: &ClipVertex| -> ([f32; 3], f32) {
            let iw = 1.0 / v.clip[3];
            (
                [
                    (v.clip[0] * iw * 0.5 + 0.5) * wf,
                    (v.clip[1] * iw * 0.5 + 0.5) * hf,
                    v.clip[2] * iw,
                ],
                iw,
            )
        };
        let (s0, iw0) = screen(&v0);
        let (mut s1, mut iw1) = screen(&v1);
        let (mut s2, mut iw2) = screen(&v2);

        let mut area = (s1[0] - s0[0]) * (s2[1] - s0[1]) - (s1[1] - s0[1]) * (s2[0] - s0[0]);
        if !area.is_finite() || area.abs() < 1e-12 {
            return None;
        }
        if area < 0.0 {
            std::mem::swap(&mut v1, &mut v2);
            std::mem::swap(&mut s1, &mut s2);
            std::mem::swap(&mut iw1, &mut iw2);
            area = -area;
        }
        let inv_area = 1.0 / area;
        let sx = [s0[0], s1[0], s2[0]];
        let sy = [s0[1], s1[1], s2[1]];
        let sz = [s0[2], s1[2], s2[2]];
        let inv_w = [iw0, iw1, iw2];

        let min_xf = sx[0].min(sx[1]).min(sx[2]).floor();
        let max_xf = sx[0].max(sx[1]).max(sx[2]).ceil();
        let min_yf = sy[0].min(sy[1]).min(sy[2]).floor();
        let max_yf = sy[0].max(sy[1]).max(sy[2]).ceil();
        if max_xf <= 0.0 || max_yf <= 0.0 || min_xf >= wf || min_yf >= hf {
            return None;
        }
        let min_x = min_xf.max(0.0) as u32;
        let max_x = (max_xf.min(wf) as u32).min(width);
        let min_y = min_yf.max(0.0) as u32;
        let max_y = (max_yf.min(hf) as u32).min(height);
        if min_x >= max_x || min_y >= max_y {
            return None;
        }

        let rel_w = [
            scale3(v0.rel, iw0),
            scale3(v1.rel, iw1),
            scale3(v2.rel, iw2),
        ];
        let st_w = [
            [v0.st[0] * iw0, v0.st[1] * iw0],
            [v1.st[0] * iw1, v1.st[1] * iw1],
            [v2.st[0] * iw2, v2.st[1] * iw2],
        ];
        let lit_w = [
            scale3(v0.lit, iw0),
            scale3(v1.lit, iw1),
            scale3(v2.lit, iw2),
        ];

        // Screen-space gradients of barycentric weights l0 (edge 1->2), l1 (edge 2->0), l2 (edge 0->1).
        let dl_dx = [
            (sy[1] - sy[2]) * inv_area,
            (sy[2] - sy[0]) * inv_area,
            (sy[0] - sy[1]) * inv_area,
        ];
        let dl_dy = [
            (sx[2] - sx[1]) * inv_area,
            (sx[0] - sx[2]) * inv_area,
            (sx[1] - sx[0]) * inv_area,
        ];

        let dw_dx = dl_dx[0] * inv_w[0] + dl_dx[1] * inv_w[1] + dl_dx[2] * inv_w[2];
        let dw_dy = dl_dy[0] * inv_w[0] + dl_dy[1] * inv_w[1] + dl_dy[2] * inv_w[2];
        let mut drelw_dx = [0.0f32; 3];
        let mut drelw_dy = [0.0f32; 3];
        for c in 0..3 {
            drelw_dx[c] =
                dl_dx[0] * rel_w[0][c] + dl_dx[1] * rel_w[1][c] + dl_dx[2] * rel_w[2][c];
            drelw_dy[c] =
                dl_dy[0] * rel_w[0][c] + dl_dy[1] * rel_w[1][c] + dl_dy[2] * rel_w[2][c];
        }
        let mut dstw_dx = [0.0f32; 2];
        let mut dstw_dy = [0.0f32; 2];
        for c in 0..2 {
            dstw_dx[c] = dl_dx[0] * st_w[0][c] + dl_dx[1] * st_w[1][c] + dl_dx[2] * st_w[2][c];
            dstw_dy[c] = dl_dy[0] * st_w[0][c] + dl_dy[1] * st_w[1][c] + dl_dy[2] * st_w[2][c];
        }

        let is_top_left = |ax: f32, ay: f32, bx: f32, by: f32| (by < ay) || (by == ay && bx > ax);
        Some(Self {
            sx,
            sy,
            sz,
            inv_w,
            rel_w,
            st_w,
            lit_w,
            inv_area,
            top_left_12: is_top_left(sx[1], sy[1], sx[2], sy[2]),
            top_left_20: is_top_left(sx[2], sy[2], sx[0], sy[0]),
            top_left_01: is_top_left(sx[0], sy[0], sx[1], sy[1]),
            dw_dx,
            dw_dy,
            drelw_dx,
            drelw_dy,
            dstw_dx,
            dstw_dy,
            min_x,
            max_x,
            min_y,
            max_y,
        })
    }

    #[inline]
    fn eval_pixel(&self, px: u32, py: u32) -> Option<FragSample> {
        let x = px as f32 + 0.5;
        let y = py as f32 + 0.5;
        let e12 = (self.sx[2] - self.sx[1]) * (y - self.sy[1])
            - (self.sy[2] - self.sy[1]) * (x - self.sx[1]);
        if e12 < 0.0 || (e12 == 0.0 && !self.top_left_12) {
            return None;
        }
        let e20 = (self.sx[0] - self.sx[2]) * (y - self.sy[2])
            - (self.sy[0] - self.sy[2]) * (x - self.sx[2]);
        if e20 < 0.0 || (e20 == 0.0 && !self.top_left_20) {
            return None;
        }
        let e01 = (self.sx[1] - self.sx[0]) * (y - self.sy[0])
            - (self.sy[1] - self.sy[0]) * (x - self.sx[0]);
        if e01 < 0.0 || (e01 == 0.0 && !self.top_left_01) {
            return None;
        }

        let l0 = e12 * self.inv_area;
        let l1 = e20 * self.inv_area;
        let l2 = e01 * self.inv_area;
        let z = l0 * self.sz[0] + l1 * self.sz[1] + l2 * self.sz[2];
        let w_denom = l0 * self.inv_w[0] + l1 * self.inv_w[1] + l2 * self.inv_w[2];
        if w_denom <= 0.0 || !w_denom.is_finite() {
            return None;
        }
        let w = 1.0 / w_denom;
        let rel = [
            (l0 * self.rel_w[0][0] + l1 * self.rel_w[1][0] + l2 * self.rel_w[2][0]) * w,
            (l0 * self.rel_w[0][1] + l1 * self.rel_w[1][1] + l2 * self.rel_w[2][1]) * w,
            (l0 * self.rel_w[0][2] + l1 * self.rel_w[1][2] + l2 * self.rel_w[2][2]) * w,
        ];
        let st = [
            (l0 * self.st_w[0][0] + l1 * self.st_w[1][0] + l2 * self.st_w[2][0]) * w,
            (l0 * self.st_w[0][1] + l1 * self.st_w[1][1] + l2 * self.st_w[2][1]) * w,
        ];
        let lit = [
            (l0 * self.lit_w[0][0] + l1 * self.lit_w[1][0] + l2 * self.lit_w[2][0]) * w,
            (l0 * self.lit_w[0][1] + l1 * self.lit_w[1][1] + l2 * self.lit_w[2][1]) * w,
            (l0 * self.lit_w[0][2] + l1 * self.lit_w[1][2] + l2 * self.lit_w[2][2]) * w,
        ];
        let drel_dx = [
            (self.drelw_dx[0] - rel[0] * self.dw_dx) * w,
            (self.drelw_dx[1] - rel[1] * self.dw_dx) * w,
            (self.drelw_dx[2] - rel[2] * self.dw_dx) * w,
        ];
        let drel_dy = [
            (self.drelw_dy[0] - rel[0] * self.dw_dy) * w,
            (self.drelw_dy[1] - rel[1] * self.dw_dy) * w,
            (self.drelw_dy[2] - rel[2] * self.dw_dy) * w,
        ];
        let dst_dx = [
            (self.dstw_dx[0] - st[0] * self.dw_dx) * w,
            (self.dstw_dx[1] - st[1] * self.dw_dx) * w,
        ];
        let dst_dy = [
            (self.dstw_dy[0] - st[0] * self.dw_dy) * w,
            (self.dstw_dy[1] - st[1] * self.dw_dy) * w,
        ];
        Some(FragSample {
            z,
            rel,
            st,
            lit,
            drel_dx,
            drel_dy,
            dst_dx,
            dst_dy,
        })
    }
}

/// Evaluate perspective-correct barycentrics and exact screen-space derivatives
/// for pixel `(px, py)` from unclipped triangle vertices `(v0, v1, v2)` using
/// homogeneous clip-space edge equations (works even when a vertex has `c.w <= 0`).
#[inline]
fn eval_visbuf_frag_sample(
    v0: ClipVertex,
    v1: ClipVertex,
    v2: ClipVertex,
    px: u32,
    py: u32,
    rw: u32,
    rh: u32,
) -> Option<FragSample> {
    let h0 = [v0.clip[0], v0.clip[1], v0.clip[3]];
    let h1 = [v1.clip[0], v1.clip[1], v1.clip[3]];
    let h2 = [v2.clip[0], v2.clip[1], v2.clip[3]];
    let e0 = cross3(h1, h2);
    let e1 = cross3(h2, h0);
    let e2 = cross3(h0, h1);

    let rwf = rw as f32;
    let rhf = rh as f32;
    let ndc_h = [
        (px as f32 + 0.5) / rwf * 2.0 - 1.0,
        (py as f32 + 0.5) / rhf * 2.0 - 1.0,
        1.0,
    ];
    let u = [dot3(e0, ndc_h), dot3(e1, ndc_h), dot3(e2, ndc_h)];
    let u_sum = u[0] + u[1] + u[2];
    if !u_sum.is_finite() || u_sum.abs() <= 1e-20 {
        return None;
    }
    let inv_sum = 1.0 / u_sum;
    let lam = [u[0] * inv_sum, u[1] * inv_sum, u[2] * inv_sum];

    let sx_scale = 2.0 / rwf;
    let sy_scale = 2.0 / rhf;
    let du_dx = [e0[0] * sx_scale, e1[0] * sx_scale, e2[0] * sx_scale];
    let du_dy = [e0[1] * sy_scale, e1[1] * sy_scale, e2[1] * sy_scale];
    let sum_dx = du_dx[0] + du_dx[1] + du_dx[2];
    let sum_dy = du_dy[0] + du_dy[1] + du_dy[2];
    let dlam_dx = [
        (du_dx[0] - lam[0] * sum_dx) * inv_sum,
        (du_dx[1] - lam[1] * sum_dx) * inv_sum,
        (du_dx[2] - lam[2] * sum_dx) * inv_sum,
    ];
    let dlam_dy = [
        (du_dy[0] - lam[0] * sum_dy) * inv_sum,
        (du_dy[1] - lam[1] * sum_dy) * inv_sum,
        (du_dy[2] - lam[2] * sum_dy) * inv_sum,
    ];

    let interp3 = |a: [f32; 3], b: [f32; 3], c: [f32; 3], w: [f32; 3]| -> [f32; 3] {
        [
            a[0] * w[0] + b[0] * w[1] + c[0] * w[2],
            a[1] * w[0] + b[1] * w[1] + c[1] * w[2],
            a[2] * w[0] + b[2] * w[1] + c[2] * w[2],
        ]
    };
    let interp2 = |a: [f32; 2], b: [f32; 2], c: [f32; 2], w: [f32; 3]| -> [f32; 2] {
        [
            a[0] * w[0] + b[0] * w[1] + c[0] * w[2],
            a[1] * w[0] + b[1] * w[1] + c[1] * w[2],
        ]
    };

    let cz = v0.clip[2] * lam[0] + v1.clip[2] * lam[1] + v2.clip[2] * lam[2];
    let cw = v0.clip[3] * lam[0] + v1.clip[3] * lam[1] + v2.clip[3] * lam[2];
    let z = if cw.abs() > 1e-20 { cz / cw } else { 0.0 };

    Some(FragSample {
        z,
        rel: interp3(v0.rel, v1.rel, v2.rel, lam),
        st: interp2(v0.st, v1.st, v2.st, lam),
        lit: interp3(v0.lit, v1.lit, v2.lit, lam),
        drel_dx: interp3(v0.rel, v1.rel, v2.rel, dlam_dx),
        drel_dy: interp3(v0.rel, v1.rel, v2.rel, dlam_dy),
        dst_dx: interp2(v0.st, v1.st, v2.st, dlam_dx),
        dst_dy: interp2(v0.st, v1.st, v2.st, dlam_dy),
    })
}

// ---------- Shading & Math Utilities ----------

fn apply_blend(mode: BlendMode, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    // Ludus blend alpha factors are (ZERO, ONE): dst.a is preserved.
    match mode {
        BlendMode::Add => [src[0] + dst[0], src[1] + dst[1], src[2] + dst[2], dst[3]],
        BlendMode::Over => {
            let inv_a = 1.0 - src[3];
            [
                src[0] + dst[0] * inv_a,
                src[1] + dst[1] * inv_a,
                src[2] + dst[2] * inv_a,
                dst[3],
            ]
        }
    }
}

fn eval_lamp(lamps: &LampsUbo, num: usize, rel: [f32; 3]) -> Option<([f32; 3], f32, [f32; 3], f32)> {
    let idx = num.checked_mul(3)?;
    let placed = *lamps.rows.get(idx)?;
    let power = *lamps.rows.get(idx + 1)?;
    let pointed = *lamps.rows.get(idx + 2)?;
    let to_raw = [placed[0] - rel[0], placed[1] - rel[1], placed[2] - rel[2]];
    let sq = dot3(to_raw, to_raw);
    let far = sq.sqrt();
    if !(far > 0.0 && far < placed[3]) {
        return None;
    }
    let to = scale3(to_raw, 1.0 / far);
    let part = far / placed[3];
    let p2 = part * part;
    let left = (1.0 - p2 * p2).clamp(0.0, 1.0);
    let along = -dot3(to, [pointed[0], pointed[1], pointed[2]]);
    let cone = if along <= pointed[3] {
        return None;
    } else if along < power[3] {
        let place = (along - pointed[3]) / (power[3] - pointed[3]);
        place * place
    } else {
        1.0
    };
    let faint = left * left * cone / sq;
    Some((to, faint, [power[0], power[1], power[2]], placed[3]))
}

#[allow(clippy::too_many_arguments)]
fn lit_by(
    base: [f32; 3],
    metallic: f32,
    roughness: f32,
    n: [f32; 3],
    v: [f32; 3],
    l: [f32; 3],
    nl: f32,
    nv: f32,
) -> [f32; 3] {
    let h_raw = add3(v, l);
    let hlen = len3(h_raw);
    if hlen <= 1e-6 || !hlen.is_finite() {
        return [0.0; 3];
    }
    let h = scale3(h_raw, 1.0 / hlen);
    let nh = dot3(n, h).clamp(0.0, 1.0);
    let vh = dot3(v, h).clamp(0.0, 1.0);
    let mut alpha = roughness.clamp(0.045, 1.0);
    alpha *= alpha;
    let a2 = alpha * alpha;
    let spread = nh * nh * (a2 - 1.0) + 1.0;
    let facing = a2 / (PI * spread * spread);
    let seen = 0.5
        / (nl * (nv * nv * (1.0 - a2) + a2).sqrt() + nv * (nl * nl * (1.0 - a2) + a2).sqrt());
    let r1 = 1.0 - vh;
    let rise = r1 * r1 * r1 * r1 * r1;
    let mut out = [0.0f32; 3];
    for c in 0..3 {
        let head_on = 0.04 + (base[c] - 0.04) * metallic;
        let scattered = base[c] * (1.0 - metallic);
        let fresnel = head_on + (1.0 - head_on) * rise;
        out[c] = (scattered * (1.0 - fresnel) / PI + fresnel * facing * seen) * nl;
    }
    out
}

fn under_sky(base: [f32; 3], metallic: f32, roughness: f32, n: [f32; 3], v: [f32; 3]) -> [f32; 3] {
    let nv = dot3(n, v).clamp(0.0, 1.0);
    let r = roughness.clamp(0.045, 1.0);
    let q0 = 1.0 - r;
    let q1 = r * -0.0275 + 0.0425;
    let q2 = r * -0.572 + 1.04;
    let q3 = r * 0.022 - 0.04;
    let a004 = (q0 * q0).min((-9.28 * nv).exp2()) * q0 + q1;
    let scale = -1.04 * a004 + q2;
    let bias = a004 + q3;
    let mut out = [0.0f32; 3];
    for c in 0..3 {
        let head_on = 0.04 + (base[c] - 0.04) * metallic;
        out[c] = base[c] * (1.0 - metallic) + head_on * scale + bias;
    }
    out
}

fn moved_normal(r0: [f32; 4], r1: [f32; 4], r2: [f32; 4], n: [f32; 3]) -> [f32; 3] {
    let c0 = [r0[0], r1[0], r2[0]];
    let c1 = [r0[1], r1[1], r2[1]];
    let c2 = [r0[2], r1[2], r2[2]];
    let x0 = cross3(c1, c2);
    let x1 = cross3(c2, c0);
    let x2 = cross3(c0, c1);
    add3(scale3(x0, n[0]), add3(scale3(x1, n[1]), scale3(x2, n[2])))
}

#[inline]
fn srgb_to_linear(u: u8) -> f32 {
    let c = u as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn read_f32_le(data: &[u8], off: usize) -> f32 {
    match data.get(off..off + 4) {
        Some(b) => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0.0,
    }
}

#[inline]
fn read_u32_le(data: &[u8], off: usize) -> u32 {
    match data.get(off..off + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

#[inline]
fn read_vec4(data: &[u8], off: usize) -> [f32; 4] {
    [
        read_f32_le(data, off),
        read_f32_le(data, off + 4),
        read_f32_le(data, off + 8),
        read_f32_le(data, off + 12),
    ]
}

#[inline]
fn read_mat4(data: &[u8], off: usize) -> [[f32; 4]; 4] {
    [
        read_vec4(data, off),
        read_vec4(data, off + 16),
        read_vec4(data, off + 32),
        read_vec4(data, off + 48),
    ]
}

#[inline]
fn mat4_mul_vec4(m: &[[f32; 4]; 4], v: [f32; 4]) -> [f32; 4] {
    [
        m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2] + m[3][0] * v[3],
        m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2] + m[3][1] * v[3],
        m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2] + m[3][2] * v[3],
        m[0][3] * v[0] + m[1][3] * v[1] + m[2][3] * v[2] + m[3][3] * v[3],
    ]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn dot4(a: [f32; 4], b: [f32; 4]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn mul3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] * b[0], a[1] * b[1], a[2] * b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn len2(a: [f32; 2]) -> f32 {
    (a[0] * a[0] + a[1] * a[1]).sqrt()
}

#[inline]
fn len3(a: [f32; 3]) -> f32 {
    dot3(a, a).sqrt()
}
