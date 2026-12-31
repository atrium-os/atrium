//! Strict poison-on-error transactional session validator.
//!
//! Tracks live resource handles, `BufferUse`, logical sizes, chunked-upload
//! readiness, texture groups and cascade destruction, shadow target drawn
//! state, pipeline compatibility (including `depth_only`/`depth_equal` and
//! `depth_prepass`), and shader manifest / AOT catalog invariants.
//!
//! Uses O(1)-memory strictly monotonic per-namespace IDs so a hostile peer
//! cannot cause unbounded ID-history growth by looping create/destroy. Any
//! validation error permanently poisons the session, requiring immediate
//! connection termination by the executor.

use std::collections::HashMap;

use crate::aot::{AotCatalogEntry, SystemShaderId};
use crate::error::{ProtoError, Result};
use crate::shader::{
    vertex_attrs_for_pipeline, vertex_layout_hash, ShaderRef, ShaderStage, ShaderTarget,
};
use crate::wire::{
    BufferUse, DrawDesc, PassDesc, PipelineCreateDesc, ReadbackMode, Request, ShareTarget,
};
use crate::{
    JOINTS_BLOCK, JOINT_BYTES, MAX_BUFFERS, MAX_BUFFER_BYTES, MAX_DRAWS, MAX_DRAW_CONSTANTS,
    MAX_EXTENT, MAX_FRAME_BYTES, MAX_FRAME_CONSTANTS, MAX_GROUPS, MAX_LIGHT_TABLE, MAX_MIP_LEVELS,
    MAX_OWNS, MAX_PIPELINES, MAX_POSES, MAX_SHADOW_SIDE, MAX_SHADOW_TARGETS, MAX_TEXTURES,
    MAX_TEXTURE_BYTES, MAX_TEXTURE_DIM, MAX_TOTAL_BUFFER_BYTES, OWN_BYTES, PROTOCOL_VERSION,
    ROW_BYTES,
};

/// Immutable server-side configuration supplied when constructing a `SessionValidator`.
#[derive(Debug, Clone)]
pub struct ValidatorConfig {
    pub expected_target: Option<ShaderTarget>,
    pub supports_show: bool,
    pub supports_export_share: bool,
    pub aot_catalog: HashMap<SystemShaderId, AotCatalogEntry>,
}

impl Default for ValidatorConfig {
    fn default() -> Self {
        Self {
            expected_target: None,
            supports_show: true,
            supports_export_share: false,
            aot_catalog: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BufferMeta {
    usage: BufferUse,
    total_bytes: u64,
    written: u64,
    ready: bool,
}

#[derive(Debug, Clone, Copy)]
struct TextureMeta {
    plain: bool,
    total_bytes: u64,
    written: u64,
    ready: bool,
}

#[derive(Debug, Clone, Copy)]
struct TextureGroupMeta {
    members: [Option<u32>; 5],
}

#[derive(Debug, Clone, Copy)]
struct ShadowTargetMeta {
    drawn: bool,
}

#[derive(Debug, Clone, Copy)]
struct PipelineMeta {
    draw_constants: u32,
    rows: bool,
    skin: bool,
    own: bool,
    show: bool,
    shadow: bool,
    depth_only: bool,
}

/// Poison-on-error transactional protocol state machine for one peer session.
#[derive(Debug)]
pub struct SessionValidator {
    config: ValidatorConfig,
    poisoned: bool,
    handshaken: bool,
    closed: bool,
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
    readback: ReadbackMode,
    rendered: bool,
    read_as: Option<ReadbackMode>,

    // O(1)-memory strictly monotonic non-reuse ID watermarks per namespace.
    max_buffer_id: u32,
    max_texture_id: u32,
    max_target_id: u32,
    max_pipeline_id: u32,

    buffers: HashMap<u32, BufferMeta>,
    total_buffer_bytes: u64,
    joints_count: usize,
    own_count: usize,

    textures: HashMap<u32, TextureMeta>,
    groups: HashMap<u32, TextureGroupMeta>,
    total_texture_bytes: u64,

    targets: HashMap<u32, ShadowTargetMeta>,
    pipelines: HashMap<u32, PipelineMeta>,
}

impl SessionValidator {
    /// Create a fresh session validator awaiting `Request::Handshake`.
    pub fn new(config: ValidatorConfig) -> Self {
        Self {
            config,
            poisoned: false,
            handshaken: false,
            closed: false,
            width: 0,
            height: 0,
            render_width: 0,
            render_height: 0,
            readback: ReadbackMode::Check,
            rendered: false,
            read_as: None,
            max_buffer_id: 0,
            max_texture_id: 0,
            max_target_id: 0,
            max_pipeline_id: 0,
            buffers: HashMap::new(),
            total_buffer_bytes: 0,
            joints_count: 0,
            own_count: 0,
            textures: HashMap::new(),
            groups: HashMap::new(),
            total_texture_bytes: 0,
            targets: HashMap::new(),
            pipelines: HashMap::new(),
        }
    }

    /// True if a prior request failed validation and the session must be dropped.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// True if `Request::Shutdown` has been validated.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Current validated framebuffer extent `(width, height)`, or `(0, 0)` pre-handshake.
    pub fn extent(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Active dynamic render extent `(render_width, render_height)` inside `extent()`.
    pub fn render_extent(&self) -> (u32, u32) {
        (self.render_width, self.render_height)
    }

    /// Validate `req` transactionally. Any error permanently poisons the session.
    pub fn validate(&mut self, req: &Request) -> Result<()> {
        if self.poisoned {
            return Err(ProtoError::SessionPoisoned);
        }
        match self.validate_inner(req) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.poisoned = true;
                Err(e)
            }
        }
    }

    fn validate_inner(&mut self, req: &Request) -> Result<()> {
        if self.closed {
            return Err(ProtoError::ProtocolState("request after Shutdown"));
        }
        if !self.handshaken {
            return match req {
                Request::Handshake {
                    client_version,
                    width,
                    height,
                    flags: _,
                } => {
                    if *client_version != PROTOCOL_VERSION {
                        return Err(ProtoError::UnsupportedVersion(*client_version));
                    }
                    if *width == 0 || *width > MAX_EXTENT || *height == 0 || *height > MAX_EXTENT {
                        return Err(ProtoError::InvalidResource(
                            "handshake extent must be in 1..=MAX_EXTENT",
                        ));
                    }
                    self.handshaken = true;
                    self.width = *width;
                    self.height = *height;
                    self.render_width = *width;
                    self.render_height = *height;
                    Ok(())
                }
                _ => Err(ProtoError::ProtocolState(
                    "Handshake must be the first request",
                )),
            };
        }

        match req {
            Request::Handshake { .. } => Err(ProtoError::ProtocolState("duplicate Handshake")),
            Request::CreateBuffer {
                id,
                usage,
                total_bytes,
                data,
            } => self.validate_create_buffer(*id, *usage, *total_bytes, data),
            Request::WriteBuffer { id, offset, data } => {
                self.validate_write_buffer(*id, *offset, data)
            }
            Request::DestroyBuffer { id } => self.validate_destroy_buffer(*id),
            Request::CreateTexture {
                id,
                plain,
                levels,
                data,
            } => self.validate_create_texture(*id, *plain, levels, data),
            Request::UploadTextureChunk { id, offset, data } => {
                self.validate_upload_texture_chunk(*id, *offset, data)
            }
            Request::CreateTextureGroup { id, members } => {
                self.validate_create_texture_group(*id, *members)
            }
            Request::DestroyTexture { id } => self.validate_destroy_texture(*id),
            Request::CreateShadowTarget { id, side } => {
                self.validate_create_shadow_target(*id, *side)
            }
            Request::LoadCompiledPipeline { id, desc } => {
                self.validate_load_pipeline(*id, desc)
            }
            Request::MakeReady {
                pipelines,
                showing: _,
            } => self.validate_make_ready(pipelines),
            Request::SetReadback { mode } => {
                self.readback = *mode;
                Ok(())
            }
            Request::RenderPass { pass } => self.validate_render_pass(pass),
            Request::ReadColour {
                start_row,
                row_count,
            } => self.validate_readback(*start_row, *row_count, 16, true),
            Request::ReadVisibility {
                start_row,
                row_count,
            } => self.validate_readback(*start_row, *row_count, 8, true),
            Request::ReadShown {
                start_row,
                row_count,
            } => self.validate_readback(*start_row, *row_count, 4, false),
            Request::ExportShare { target } => self.validate_export_share(*target),
            Request::SetTiming { .. } | Request::GetTiming | Request::GetTargetBudget => Ok(()),
            Request::SetRenderScale {
                render_width,
                render_height,
            } => {
                if *render_width == 0
                    || *render_width > self.width
                    || *render_height == 0
                    || *render_height > self.height
                {
                    return Err(ProtoError::InvalidResource(
                        "SetRenderScale extent must be in 1..=surface extent",
                    ));
                }
                self.render_width = *render_width;
                self.render_height = *render_height;
                Ok(())
            }
            Request::SetVisbuf { .. } => Ok(()),
            Request::LookupShader {
                stage,
                mrt_remap,
                compiler_version,
                ..
            } => {
                if *compiler_version == 0 {
                    return Err(ProtoError::InvalidShader(
                        "LookupShader compiler_version must be non-zero",
                    ));
                }
                crate::shader::validate_mrt_remap(*mrt_remap, *stage)
            }
            Request::Shutdown => {
                self.closed = true;
                Ok(())
            }
        }
    }

    fn validate_create_buffer(
        &mut self,
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        data: &[u8],
    ) -> Result<()> {
        if id <= self.max_buffer_id {
            return Err(ProtoError::InvalidResource(
                "buffer id must be strictly monotonic and non-zero",
            ));
        }
        if total_bytes == 0 || total_bytes > MAX_BUFFER_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "buffer total_bytes",
                got: total_bytes,
                max: MAX_BUFFER_BYTES,
            });
        }
        if (data.len() as u64) > total_bytes {
            return Err(ProtoError::InvalidResource(
                "CreateBuffer initial data exceeds total_bytes",
            ));
        }
        if self.buffers.len() >= MAX_BUFFERS {
            return Err(ProtoError::CapExceeded {
                what: "live buffers",
                got: self.buffers.len() as u64 + 1,
                max: MAX_BUFFERS as u64,
            });
        }
        let new_total = self
            .total_buffer_bytes
            .checked_add(total_bytes)
            .ok_or(ProtoError::ArithmeticOverflow("total_buffer_bytes"))?;
        if new_total > MAX_TOTAL_BUFFER_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "total_buffer_bytes",
                got: new_total,
                max: MAX_TOTAL_BUFFER_BYTES,
            });
        }
        match usage {
            BufferUse::Own => {
                if total_bytes != u64::from(OWN_BYTES) {
                    return Err(ProtoError::InvalidResource(
                        "BufferUse::Own must be exactly 64 bytes",
                    ));
                }
                if data.len() as u64 != total_bytes {
                    return Err(ProtoError::InvalidResource(
                        "BufferUse::Own must arrive complete",
                    ));
                }
                if self.own_count >= MAX_OWNS {
                    return Err(ProtoError::CapExceeded {
                        what: "live Own buffers",
                        got: self.own_count as u64 + 1,
                        max: MAX_OWNS as u64,
                    });
                }
            }
            BufferUse::Rows => {
                if !total_bytes.is_multiple_of(u64::from(ROW_BYTES)) {
                    return Err(ProtoError::InvalidResource(
                        "BufferUse::Rows size must be a multiple of ROW_BYTES (52)",
                    ));
                }
            }
            BufferUse::Joints => {
                if !total_bytes.is_multiple_of(u64::from(JOINT_BYTES))
                    || total_bytes > JOINTS_BLOCK
                {
                    return Err(ProtoError::InvalidResource(
                        "BufferUse::Joints size must be a multiple of 48 and <= 12288",
                    ));
                }
                if data.len() as u64 != total_bytes {
                    return Err(ProtoError::InvalidResource(
                        "BufferUse::Joints must arrive complete",
                    ));
                }
                if self.joints_count >= MAX_POSES {
                    return Err(ProtoError::CapExceeded {
                        what: "live Joints buffers",
                        got: self.joints_count as u64 + 1,
                        max: MAX_POSES as u64,
                    });
                }
            }
            BufferUse::Vertex | BufferUse::Index => {}
        }

        // All checks passed; commit state atomically.
        let written = data.len() as u64;
        let ready = written == total_bytes;
        self.max_buffer_id = id;
        self.total_buffer_bytes = new_total;
        if usage == BufferUse::Own {
            self.own_count += 1;
        } else if usage == BufferUse::Joints {
            self.joints_count += 1;
        }
        self.buffers.insert(
            id,
            BufferMeta {
                usage,
                total_bytes,
                written,
                ready,
            },
        );
        Ok(())
    }

    fn validate_write_buffer(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Err(ProtoError::InvalidResource(
                "WriteBuffer data must be non-empty",
            ));
        }
        let buf = self
            .buffers
            .get(&id)
            .copied()
            .ok_or(ProtoError::InvalidResource("WriteBuffer unknown buffer id"))?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(ProtoError::ArithmeticOverflow("WriteBuffer offset + len"))?;
        if end > buf.total_bytes {
            return Err(ProtoError::InvalidResource(
                "WriteBuffer exceeds buffer logical total_bytes",
            ));
        }
        if !buf.ready {
            if offset != buf.written {
                return Err(ProtoError::InvalidResource(
                    "chunked WriteBuffer upload must be strictly sequential",
                ));
            }
            let entry = self
                .buffers
                .get_mut(&id)
                .ok_or(ProtoError::InvalidResource("buffer missing"))?;
            entry.written = end;
            if entry.written == entry.total_bytes {
                entry.ready = true;
            }
            Ok(())
        } else {
            if !matches!(buf.usage, BufferUse::Rows | BufferUse::Joints | BufferUse::Own) {
                return Err(ProtoError::InvalidResource(
                    "WriteBuffer on ready buffer only allowed for Rows/Joints/Own",
                ));
            }
            Ok(())
        }
    }

    fn validate_destroy_buffer(&mut self, id: u32) -> Result<()> {
        let meta = self
            .buffers
            .remove(&id)
            .ok_or(ProtoError::InvalidResource("DestroyBuffer unknown buffer id"))?;
        self.total_buffer_bytes = self.total_buffer_bytes.saturating_sub(meta.total_bytes);
        if meta.usage == BufferUse::Own {
            self.own_count = self.own_count.saturating_sub(1);
        } else if meta.usage == BufferUse::Joints {
            self.joints_count = self.joints_count.saturating_sub(1);
        }
        Ok(())
    }

    fn validate_create_texture(
        &mut self,
        id: u32,
        plain: bool,
        levels: &[(u32, u32)],
        data: &[u8],
    ) -> Result<()> {
        if id <= self.max_texture_id {
            return Err(ProtoError::InvalidResource(
                "texture id must be strictly monotonic and non-zero",
            ));
        }
        if levels.is_empty() || levels.len() > MAX_MIP_LEVELS {
            return Err(ProtoError::InvalidResource(
                "CreateTexture mip level count must be in 1..=13",
            ));
        }
        if self.textures.len() >= MAX_TEXTURES {
            return Err(ProtoError::CapExceeded {
                what: "live textures",
                got: self.textures.len() as u64 + 1,
                max: MAX_TEXTURES as u64,
            });
        }
        let (w0, h0) = levels[0];
        if w0 == 0 || w0 > MAX_TEXTURE_DIM || h0 == 0 || h0 > MAX_TEXTURE_DIM {
            return Err(ProtoError::InvalidResource(
                "CreateTexture base level dimensions must be in 1..=4096",
            ));
        }
        let max_chain = (32 - w0.max(h0).leading_zeros()) as usize;
        if levels.len() > max_chain {
            return Err(ProtoError::InvalidResource(
                "CreateTexture mip level count exceeds halving chain for base dimensions",
            ));
        }
        let mut expected_w = w0;
        let mut expected_h = h0;
        let mut total_bytes: u64 = 0;
        for &(lw, lh) in levels {
            if lw != expected_w || lh != expected_h {
                return Err(ProtoError::InvalidResource(
                    "CreateTexture mip level does not follow exact halving chain",
                ));
            }
            let level_bytes = u64::from(lw)
                .checked_mul(u64::from(lh))
                .and_then(|px| px.checked_mul(4))
                .ok_or(ProtoError::ArithmeticOverflow("texture level bytes"))?;
            total_bytes = total_bytes
                .checked_add(level_bytes)
                .ok_or(ProtoError::ArithmeticOverflow("texture total bytes"))?;
            expected_w = (expected_w / 2).max(1);
            expected_h = (expected_h / 2).max(1);
        }
        if (data.len() as u64) > total_bytes {
            return Err(ProtoError::InvalidResource(
                "CreateTexture initial data exceeds total mip bytes",
            ));
        }
        let new_total = self
            .total_texture_bytes
            .checked_add(total_bytes)
            .ok_or(ProtoError::ArithmeticOverflow("total_texture_bytes"))?;
        if new_total > MAX_TEXTURE_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "total_texture_bytes",
                got: new_total,
                max: MAX_TEXTURE_BYTES,
            });
        }

        let written = data.len() as u64;
        let ready = written == total_bytes;
        self.max_texture_id = id;
        self.total_texture_bytes = new_total;
        self.textures.insert(
            id,
            TextureMeta {
                plain,
                total_bytes,
                written,
                ready,
            },
        );
        Ok(())
    }

    fn validate_upload_texture_chunk(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Err(ProtoError::InvalidResource(
                "UploadTextureChunk data must be non-empty",
            ));
        }
        let tex = self.textures.get(&id).copied().ok_or(
            ProtoError::InvalidResource("UploadTextureChunk unknown texture id"),
        )?;
        if tex.ready {
            return Err(ProtoError::InvalidResource(
                "UploadTextureChunk on already-ready texture",
            ));
        }
        if offset != tex.written {
            return Err(ProtoError::InvalidResource(
                "UploadTextureChunk offset must equal written byte count",
            ));
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(ProtoError::ArithmeticOverflow("UploadTextureChunk offset + len"))?;
        if end > tex.total_bytes {
            return Err(ProtoError::InvalidResource(
                "UploadTextureChunk exceeds texture total_bytes",
            ));
        }
        let entry = self
            .textures
            .get_mut(&id)
            .ok_or(ProtoError::InvalidResource("texture missing"))?;
        entry.written = end;
        if entry.written == entry.total_bytes {
            entry.ready = true;
        }
        Ok(())
    }

    fn validate_create_texture_group(&mut self, id: u32, members: [Option<u32>; 5]) -> Result<()> {
        if id <= self.max_texture_id {
            return Err(ProtoError::InvalidResource(
                "texture group id must be strictly monotonic and non-zero",
            ));
        }
        if self.groups.len() >= MAX_GROUPS {
            return Err(ProtoError::CapExceeded {
                what: "live texture groups",
                got: self.groups.len() as u64 + 1,
                max: MAX_GROUPS as u64,
            });
        }
        for (slot, maybe_tid) in members.iter().enumerate() {
            if let Some(tid) = *maybe_tid {
                let tex = self.textures.get(&tid).ok_or(ProtoError::InvalidResource(
                    "CreateTextureGroup references unknown or non-texture id",
                ))?;
                if !tex.ready {
                    return Err(ProtoError::InvalidResource(
                        "CreateTextureGroup references incomplete texture",
                    ));
                }
                let expected_plain = (1..=3).contains(&slot);
                if tex.plain != expected_plain {
                    return Err(ProtoError::InvalidResource(
                        "CreateTextureGroup member plain/sRGB mismatch for slot",
                    ));
                }
            }
        }
        self.max_texture_id = id;
        self.groups.insert(id, TextureGroupMeta { members });
        Ok(())
    }

    fn validate_destroy_texture(&mut self, id: u32) -> Result<()> {
        if let Some(tex) = self.textures.remove(&id) {
            self.total_texture_bytes = self.total_texture_bytes.saturating_sub(tex.total_bytes);
            // Cascade-destroy any texture group referencing this texture.
            self.groups.retain(|_, g| !g.members.contains(&Some(id)));
            Ok(())
        } else if self.groups.remove(&id).is_some() {
            Ok(())
        } else {
            Err(ProtoError::InvalidResource(
                "DestroyTexture unknown texture or group id",
            ))
        }
    }

    fn validate_create_shadow_target(&mut self, id: u32, side: u32) -> Result<()> {
        if id <= self.max_target_id {
            return Err(ProtoError::InvalidResource(
                "shadow target id must be strictly monotonic and non-zero",
            ));
        }
        if self.targets.len() >= MAX_SHADOW_TARGETS {
            return Err(ProtoError::CapExceeded {
                what: "live shadow targets",
                got: self.targets.len() as u64 + 1,
                max: MAX_SHADOW_TARGETS as u64,
            });
        }
        if side == 0 || side > MAX_SHADOW_SIDE {
            return Err(ProtoError::InvalidResource(
                "shadow target side must be in 1..=8192",
            ));
        }
        self.max_target_id = id;
        self.targets.insert(id, ShadowTargetMeta { drawn: false });
        Ok(())
    }

    fn validate_load_pipeline(&mut self, id: u32, desc: &PipelineCreateDesc) -> Result<()> {
        if id <= self.max_pipeline_id {
            return Err(ProtoError::InvalidResource(
                "pipeline id must be strictly monotonic and non-zero",
            ));
        }
        if self.pipelines.len() >= MAX_PIPELINES {
            return Err(ProtoError::CapExceeded {
                what: "live pipelines",
                got: self.pipelines.len() as u64 + 1,
                max: MAX_PIPELINES as u64,
            });
        }
        if (desc.draw_constants == 0 && !desc.show)
            || (desc.draw_constants as usize) > MAX_DRAW_CONSTANTS
            || desc.draw_constants % 4 != 0
        {
            return Err(ProtoError::InvalidResource(
                "invalid pipeline draw_constants size",
            ));
        }

        // Validate stride/offsets and compute canonical expected vertex attributes.
        let expected_attrs = vertex_attrs_for_pipeline(
            desc.vertex_stride,
            desc.uv_offset,
            desc.normal_offset,
            desc.rows,
            desc.skin_offset,
        )?;
        let expected_layout_hash = vertex_layout_hash(&expected_attrs);

        // depth_only & depth_equal exclusivity (Interface Contract #1).
        if desc.depth_only && desc.depth_equal {
            return Err(ProtoError::InvalidResource(
                "pipeline cannot set both depth_only and depth_equal",
            ));
        }
        if desc.depth_only
            && (desc.show || desc.blend.is_some() || desc.own || desc.depth_equal)
        {
            return Err(ProtoError::InvalidResource(
                "depth_only pipeline cannot combine with show/blend/own/depth_equal",
            ));
        }
        if desc.depth_only && desc.fragment.is_some() && !desc.cut {
            return Err(ProtoError::InvalidResource(
                "depth_only pipeline takes a fragment stage only when cut is true",
            ));
        }
        if desc.depth_only && desc.finish && !desc.cut {
            return Err(ProtoError::InvalidResource(
                "depth_only pipeline takes finish only when cut is true",
            ));
        }
        let shadow = !desc.depth_only && (desc.fragment.is_none() || desc.cut);
        if desc.depth_equal && (desc.depth_only || shadow || desc.show || desc.blend.is_some()) {
            return Err(ProtoError::InvalidResource(
                "depth_equal pipeline cannot combine with depth_only/shadow/show/blend",
            ));
        }
        if shadow
            && (desc.blend.is_some() || desc.show || desc.own || desc.finish || desc.depth_equal)
        {
            return Err(ProtoError::InvalidResource(
                "shadow pipeline cannot combine with blend/show/own/finish/depth_equal",
            ));
        }
        if desc.cut && (desc.fragment.is_none() || desc.uv_offset.is_none()) {
            return Err(ProtoError::InvalidResource(
                "cut pipeline requires fragment shader and uv_offset",
            ));
        }
        if desc.show {
            if !self.config.supports_show {
                return Err(ProtoError::Unsupported("show pipelines are not supported"));
            }
            if desc.fragment.is_none()
                || desc.rows
                || desc.skin_offset.is_some()
                || desc.blend.is_some()
                || desc.own
                || desc.finish
                || desc.cut
                || desc.depth_only
                || desc.depth_equal
            {
                return Err(ProtoError::InvalidResource(
                    "show pipeline incompatible with extra flags",
                ));
            }
        }
        if desc.own
            && (desc.fragment.is_none()
                || desc.rows
                || desc.skin_offset.is_some()
                || desc.blend.is_some()
                || desc.show
                || desc.finish
                || desc.depth_only)
        {
            return Err(ProtoError::InvalidResource(
                "own pipeline incompatible with rows/skin/blend/show/finish/depth_only",
            ));
        }
        if desc.finish
            && (desc.fragment.is_none() || desc.own || desc.show || (desc.depth_only && !desc.cut))
        {
            return Err(ProtoError::InvalidResource(
                "finish pipeline requires fragment and cannot combine with own/show or non-cut depth_only",
            ));
        }

        // Validate vertex shader reference.
        match &desc.vertex {
            ShaderRef::SystemAot(sid) => {
                let entry = self
                    .config
                    .aot_catalog
                    .get(sid)
                    .ok_or(ProtoError::InvalidShader("unknown vertex SystemShaderId"))?;
                if entry.stage != ShaderStage::Vertex {
                    return Err(ProtoError::InvalidShader(
                        "vertex SystemShaderId is not a Vertex shader",
                    ));
                }
                if entry.vertex_layout_hash != expected_layout_hash {
                    return Err(ProtoError::InvalidShader(
                        "vertex SystemShaderId layout hash mismatch",
                    ));
                }
            }
            ShaderRef::Compiled(cs) | ShaderRef::CompiledGen { shader: cs, .. } => {
                cs.validate(self.config.expected_target)?;
                if cs.manifest.stage != ShaderStage::Vertex {
                    return Err(ProtoError::InvalidShader(
                        "compiled vertex shader has non-Vertex stage",
                    ));
                }
                if cs.manifest.abi.vertex_attributes != expected_attrs {
                    return Err(ProtoError::InvalidShader(
                        "compiled vertex shader attributes do not match PipelineCreateDesc",
                    ));
                }
            }
            ShaderRef::CachedSource {
                vertex_layout_hash: vhash,
                mrt_remap,
                compiler_version,
                ..
            } => {
                if *compiler_version == 0 {
                    return Err(ProtoError::InvalidShader(
                        "CachedSource compiler_version must be non-zero",
                    ));
                }
                crate::shader::validate_mrt_remap(*mrt_remap, ShaderStage::Vertex)?;
                if *vhash != expected_layout_hash {
                    return Err(ProtoError::InvalidShader(
                        "cached vertex shader layout hash mismatch",
                    ));
                }
            }
        }

        // Validate optional fragment shader reference.
        if let Some(frag_ref) = &desc.fragment {
            match frag_ref {
                ShaderRef::SystemAot(sid) => {
                    let entry = self
                        .config
                        .aot_catalog
                        .get(sid)
                        .ok_or(ProtoError::InvalidShader("unknown fragment SystemShaderId"))?;
                    if entry.stage != ShaderStage::Fragment {
                        return Err(ProtoError::InvalidShader(
                            "fragment SystemShaderId is not a Fragment shader",
                        ));
                    }
                }
                ShaderRef::Compiled(cs) | ShaderRef::CompiledGen { shader: cs, .. } => {
                    cs.validate(self.config.expected_target)?;
                    if cs.manifest.stage != ShaderStage::Fragment {
                        return Err(ProtoError::InvalidShader(
                            "compiled fragment shader has non-Fragment stage",
                        ));
                    }
                }
                ShaderRef::CachedSource {
                    mrt_remap,
                    compiler_version,
                    ..
                } => {
                    if *compiler_version == 0 {
                        return Err(ProtoError::InvalidShader(
                            "CachedSource compiler_version must be non-zero",
                        ));
                    }
                    crate::shader::validate_mrt_remap(*mrt_remap, ShaderStage::Fragment)?;
                }
            }
        }

        // When both stages are inline CompiledShader, verify VS->FS varying compatibility.
        let inline_vs = match &desc.vertex {
            ShaderRef::Compiled(vs) | ShaderRef::CompiledGen { shader: vs, .. } => Some(vs),
            ShaderRef::SystemAot(_) | ShaderRef::CachedSource { .. } => None,
        };
        let inline_fs = match &desc.fragment {
            Some(ShaderRef::Compiled(fs) | ShaderRef::CompiledGen { shader: fs, .. }) => Some(fs),
            _ => None,
        };
        if let (Some(vs), Some(fs)) = (inline_vs, inline_fs) {
            for &(loc, _) in &fs.manifest.ps_inputs {
                if !vs.manifest.vs_params.contains(&loc) {
                    return Err(ProtoError::InvalidShader(
                        "fragment ps_inputs location missing from vertex vs_params",
                    ));
                }
            }
            if fs.manifest.ps_primitive_id && !vs.manifest.gs_prim_export {
                return Err(ProtoError::InvalidShader(
                    "fragment reads PrimitiveId but vertex does not set gs_prim_export",
                ));
            }
        }

        self.max_pipeline_id = id;
        self.pipelines.insert(
            id,
            PipelineMeta {
                draw_constants: desc.draw_constants,
                rows: desc.rows,
                skin: desc.skin_offset.is_some(),
                own: desc.own || desc.finish,
                show: desc.show,
                shadow,
                depth_only: desc.depth_only,
            },
        );
        Ok(())
    }

    /// Current highest allocated pipeline id (for non-fatal rollback on
    /// `ERR_HMAC_GENERATION_STALE`).
    pub fn max_pipeline_id(&self) -> u32 {
        self.max_pipeline_id
    }

    /// Roll back a just-validated pipeline id when the executor rejects it with
    /// non-fatal `ERR_HMAC_GENERATION_STALE` without poisoning the session.
    pub fn rollback_pipeline(&mut self, id: u32, prev_max_pipeline_id: u32) {
        self.pipelines.remove(&id);
        if self.max_pipeline_id == id {
            self.max_pipeline_id = prev_max_pipeline_id;
        }
    }

    fn validate_make_ready(&self, pipelines: &[u32]) -> Result<()> {
        if pipelines.len() > MAX_PIPELINES {
            return Err(ProtoError::CapExceeded {
                what: "MakeReady pipelines",
                got: pipelines.len() as u64,
                max: MAX_PIPELINES as u64,
            });
        }
        for &pid in pipelines {
            if !self.pipelines.contains_key(&pid) {
                return Err(ProtoError::InvalidResource(
                    "MakeReady references unknown pipeline id",
                ));
            }
        }
        Ok(())
    }

    fn validate_render_pass(&mut self, pass: &PassDesc) -> Result<()> {
        if !pass.clear.iter().all(|c| c.is_finite()) {
            return Err(ProtoError::InvalidResource(
                "RenderPass clear colour must be finite",
            ));
        }
        let total_draws = pass
            .draws
            .len()
            .checked_add(pass.depth_prepass.len())
            .ok_or(ProtoError::ArithmeticOverflow("pass total draws"))?;
        if total_draws > MAX_DRAWS {
            return Err(ProtoError::CapExceeded {
                what: "pass draws",
                got: total_draws as u64,
                max: MAX_DRAWS as u64,
            });
        }
        let pass_pipe = *self
            .pipelines
            .get(&pass.pipeline)
            .ok_or(ProtoError::InvalidResource("RenderPass unknown pipeline"))?;
        if pass_pipe.show || pass_pipe.depth_only {
            return Err(ProtoError::InvalidResource(
                "RenderPass main pipeline cannot be show or depth_only",
            ));
        }
        let shadow_meta = *self
            .targets
            .get(&pass.shadow)
            .ok_or(ProtoError::InvalidResource(
                "RenderPass unknown shadow target",
            ))?;

        if pass_pipe.shadow {
            if !pass.frame_constants.is_empty()
                || pass.show.is_some()
                || pass.lights.is_some()
                || pass.far_shadows != [None, None]
                || !pass.depth_prepass.is_empty()
            {
                return Err(ProtoError::InvalidResource(
                    "shadow pass cannot specify frame_constants, show, lights, far_shadows, or depth_prepass",
                ));
            }
        } else {
            if !shadow_meta.drawn {
                return Err(ProtoError::ProtocolState(
                    "scene pass samples undrawn shadow target",
                ));
            }
            if pass.frame_constants.len() > MAX_FRAME_CONSTANTS {
                return Err(ProtoError::CapExceeded {
                    what: "pass.frame_constants",
                    got: pass.frame_constants.len() as u64,
                    max: MAX_FRAME_CONSTANTS as u64,
                });
            }
            if let Some(lights) = &pass.lights {
                if lights.table.len() > MAX_LIGHT_TABLE {
                    return Err(ProtoError::CapExceeded {
                        what: "lights.table",
                        got: lights.table.len() as u64,
                        max: MAX_LIGHT_TABLE as u64,
                    });
                }
                let cells_tex = self.textures.get(&lights.cells).ok_or(
                    ProtoError::InvalidResource("lights.cells must be a live non-group texture"),
                )?;
                if !cells_tex.ready || !cells_tex.plain {
                    return Err(ProtoError::InvalidResource(
                        "lights.cells must be ready and plain",
                    ));
                }
                for spot in lights.shadows.iter().flatten() {
                    let t = self.targets.get(spot).ok_or(ProtoError::InvalidResource(
                        "lights.shadows references unknown shadow target",
                    ))?;
                    if !t.drawn {
                        return Err(ProtoError::ProtocolState(
                            "lights.shadows references undrawn shadow target",
                        ));
                    }
                }
            }
            for far in pass.far_shadows.iter().flatten() {
                let t = self.targets.get(far).ok_or(ProtoError::InvalidResource(
                    "far_shadows references unknown shadow target",
                ))?;
                if !t.drawn {
                    return Err(ProtoError::ProtocolState(
                        "far_shadows references undrawn shadow target",
                    ));
                }
            }
        }

        // Validate depth_prepass draws (each must explicitly bind a depth_only pipeline).
        for draw in &pass.depth_prepass {
            let pid = draw.pipeline.ok_or(ProtoError::InvalidResource(
                "depth_prepass draw must specify an explicit depth_only pipeline",
            ))?;
            let eff = *self.pipelines.get(&pid).ok_or(ProtoError::InvalidResource(
                "depth_prepass draw unknown pipeline",
            ))?;
            if !eff.depth_only {
                return Err(ProtoError::InvalidResource(
                    "depth_prepass draw pipeline must have depth_only = true",
                ));
            }
            self.validate_draw(draw, eff)?;
        }

        // Validate main draws.
        for draw in &pass.draws {
            let eff = match draw.pipeline {
                Some(pid) => *self
                    .pipelines
                    .get(&pid)
                    .ok_or(ProtoError::InvalidResource("draw unknown pipeline"))?,
                None => pass_pipe,
            };
            if eff.show || eff.depth_only || eff.shadow != pass_pipe.shadow {
                return Err(ProtoError::InvalidResource(
                    "draw pipeline incompatible with render pass kind",
                ));
            }
            self.validate_draw(draw, eff)?;
        }

        // Validate optional show draw.
        if let Some(show_draw) = &pass.show {
            if !self.config.supports_show {
                return Err(ProtoError::Unsupported("show pass not supported"));
            }
            let pid = show_draw.pipeline.ok_or(ProtoError::InvalidResource(
                "show draw must specify an explicit show pipeline",
            ))?;
            let eff = *self
                .pipelines
                .get(&pid)
                .ok_or(ProtoError::InvalidResource("show draw unknown pipeline"))?;
            if !eff.show {
                return Err(ProtoError::InvalidResource(
                    "show draw pipeline must have show = true",
                ));
            }
            if show_draw.rows.is_some() || show_draw.joints.is_some() || show_draw.own.is_some() {
                return Err(ProtoError::InvalidResource(
                    "show draw cannot bind rows, joints, or own buffers",
                ));
            }
            self.validate_draw(show_draw, eff)?;
        }

        // Commit pass state only after every single draw validated cleanly.
        if pass_pipe.shadow {
            if let Some(t) = self.targets.get_mut(&pass.shadow) {
                t.drawn = true;
            }
        } else {
            self.rendered = true;
            self.read_as = Some(self.readback);
        }
        Ok(())
    }

    fn validate_draw(&self, draw: &DrawDesc, pipe: PipelineMeta) -> Result<()> {
        let vbuf = self.buffers.get(&draw.vertices).ok_or(
            ProtoError::InvalidResource("draw references unknown vertex buffer"),
        )?;
        if !vbuf.ready || vbuf.usage != BufferUse::Vertex {
            return Err(ProtoError::InvalidResource(
                "draw vertex buffer must be ready and BufferUse::Vertex",
            ));
        }

        let ibuf = self.buffers.get(&draw.indices).ok_or(
            ProtoError::InvalidResource("draw references unknown index buffer"),
        )?;
        if !ibuf.ready || ibuf.usage != BufferUse::Index {
            return Err(ProtoError::InvalidResource(
                "draw index buffer must be ready and BufferUse::Index",
            ));
        }
        let idx_bytes = u64::from(draw.index_count)
            .checked_mul(4)
            .ok_or(ProtoError::ArithmeticOverflow("draw index_count * 4"))?;
        if idx_bytes > ibuf.total_bytes {
            return Err(ProtoError::InvalidResource(
                "draw index_count * 4 exceeds index buffer size",
            ));
        }

        if draw.constants.len() != (pipe.draw_constants as usize) {
            return Err(ProtoError::InvalidResource(
                "draw constants length does not match pipeline.draw_constants",
            ));
        }

        if let Some(tid) = draw.texture {
            if let Some(tex) = self.textures.get(&tid) {
                if !tex.ready {
                    return Err(ProtoError::InvalidResource(
                        "draw references incomplete texture",
                    ));
                }
            } else if !self.groups.contains_key(&tid) {
                return Err(ProtoError::InvalidResource(
                    "draw references unknown texture or group",
                ));
            }
        }

        if draw.rows.is_some() != pipe.rows {
            return Err(ProtoError::InvalidResource(
                "draw rows presence does not match pipeline.rows",
            ));
        }
        if let Some(rows) = draw.rows {
            if rows.count == 0 {
                return Err(ProtoError::InvalidResource("draw rows.count must be > 0"));
            }
            let rbuf = self.buffers.get(&rows.buffer).ok_or(
                ProtoError::InvalidResource("draw references unknown rows buffer"),
            )?;
            if !rbuf.ready || rbuf.usage != BufferUse::Rows {
                return Err(ProtoError::InvalidResource(
                    "draw rows buffer must be ready and BufferUse::Rows",
                ));
            }
            let end_row = u64::from(rows.first)
                .checked_add(u64::from(rows.count))
                .ok_or(ProtoError::ArithmeticOverflow("rows first + count"))?;
            let max_rows = rbuf.total_bytes / u64::from(ROW_BYTES);
            if end_row > max_rows {
                return Err(ProtoError::InvalidResource(
                    "draw rows range exceeds rows buffer capacity",
                ));
            }
        }

        if draw.joints.is_some() != pipe.skin {
            return Err(ProtoError::InvalidResource(
                "draw joints presence does not match pipeline skin_offset",
            ));
        }
        if let Some(jid) = draw.joints {
            let jbuf = self.buffers.get(&jid).ok_or(ProtoError::InvalidResource(
                "draw references unknown joints buffer",
            ))?;
            if !jbuf.ready || jbuf.usage != BufferUse::Joints {
                return Err(ProtoError::InvalidResource(
                    "draw joints buffer must be ready and BufferUse::Joints",
                ));
            }
        }

        if draw.own.is_some() != pipe.own {
            return Err(ProtoError::InvalidResource(
                "draw own presence does not match pipeline own/finish requirement",
            ));
        }
        if let Some(oid) = draw.own {
            let obuf = self.buffers.get(&oid).ok_or(ProtoError::InvalidResource(
                "draw references unknown own buffer",
            ))?;
            if !obuf.ready || obuf.usage != BufferUse::Own {
                return Err(ProtoError::InvalidResource(
                    "draw own buffer must be ready and BufferUse::Own",
                ));
            }
        }

        Ok(())
    }

    fn validate_readback(
        &self,
        start_row: u32,
        row_count: u32,
        bpp: u64,
        requires_check: bool,
    ) -> Result<()> {
        if !self.rendered {
            return Err(ProtoError::ProtocolState(
                "readback requested before any scene RenderPass",
            ));
        }
        if requires_check {
            if self.read_as != Some(ReadbackMode::Check) {
                return Err(ProtoError::ProtocolState(
                    "ReadColour/ReadVisibility requires ReadbackMode::Check",
                ));
            }
        } else if self.read_as.is_none() {
            return Err(ProtoError::ProtocolState(
                "ReadShown requested before any scene RenderPass",
            ));
        }
        if row_count == 0 {
            return Err(ProtoError::InvalidResource("readback row_count must be >= 1"));
        }
        let end_row = start_row
            .checked_add(row_count)
            .ok_or(ProtoError::ArithmeticOverflow("readback start_row + row_count"))?;
        if end_row > self.height {
            return Err(ProtoError::InvalidResource(
                "readback row range exceeds framebuffer height",
            ));
        }
        // Reply payload overhead: start_row(4) + row_count(4) + row_stride_bytes(4) + data_len(4) = 16.
        let pixel_bytes = u64::from(row_count)
            .checked_mul(u64::from(self.width))
            .and_then(|px| px.checked_mul(bpp))
            .ok_or(ProtoError::ArithmeticOverflow("readback pixel bytes"))?;
        let reply_bytes = pixel_bytes
            .checked_add(16)
            .ok_or(ProtoError::ArithmeticOverflow("readback reply bytes"))?;
        if reply_bytes > (MAX_FRAME_BYTES as u64) {
            return Err(ProtoError::CapExceeded {
                what: "readback stripe reply bytes",
                got: reply_bytes,
                max: MAX_FRAME_BYTES as u64,
            });
        }
        Ok(())
    }

    fn validate_export_share(&self, target: ShareTarget) -> Result<()> {
        if !self.config.supports_export_share {
            return Err(ProtoError::Unsupported("ExportShare is not supported"));
        }
        if !self.rendered {
            return Err(ProtoError::ProtocolState(
                "ExportShare requested before any scene RenderPass",
            ));
        }
        if target == ShareTarget::Colour && self.read_as != Some(ReadbackMode::Check) {
            return Err(ProtoError::ProtocolState(
                "ExportShare(Colour) requires ReadbackMode::Check",
            ));
        }
        Ok(())
    }
}
