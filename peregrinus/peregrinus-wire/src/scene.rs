//! Guest-to-host FEN1 records: `BEGIN`, `OP`, `END`, `SHM_SURFACE`, `WINDOW_CLOSE`,
//! `CLIPBOARD`, `CURSOR`, `POINTER_LOCK`, `RUMBLE`.

use crate::v2::{
    fill_rule, group_flags, validate_affine_transform, validate_clip, validate_coord,
    validate_fill_verbs, validate_glyph_run, validate_group_transform, validate_nonneg_coord,
    validate_opacity, validate_pos_dim, validate_text_params, validate_texture_persp_homography,
    validate_texture_xf_transform, validate_uv_rect, ByteCursor, FillPaint, GlyphInstance,
    GLYPH_INSTANCE_LEN, GLYPH_RUN_HEADER_LEN, MAX_FILL_POINTS, MAX_FILL_VERBS,
    MAX_GLYPH_RUN_GLYPHS, MAX_TEXT_RUN_BYTES, NODE_SET_TEXTURE_PERSP_LEN,
};
use crate::{
    rd_f32, rd_i32, rd_u16, rd_u32, rd_u64, rd_u8, WireError, MAX_CLIPBOARD_BYTES,
    MAX_CURSOR_SIDE, MAX_MESH_TRIANGLES, MAX_PADS, MAX_RECORD_BYTES, MAX_SG_SEGMENTS,
    MAX_STRIDE, MAX_SURFACE_BYTES, MAX_SURFACE_DIM,
};

/// Canonical Fenestra scene opcodes carried inside `tag::OP`.
pub mod op {
    pub const SLOT_SET_BLOB: u16 = 0x0001;
    pub const SLOT_CLEAR: u16 = 0x0002;
    pub const SLOT_UPDATE_REGION: u16 = 0x0003;
    pub const NODE_SET_RECT: u16 = 0x0010;
    pub const NODE_SET_SURFACE: u16 = 0x0011;
    pub const NODE_SET_MESH: u16 = 0x0012;
    pub const NODE_CLEAR: u16 = 0x0013;

    // FEN1 v2 retained scenegraph ops (gated by FEATURE_SCENE_V2).
    pub const NODE_SET_RECT_ROUNDED: u16 = 0x0014;
    pub const NODE_SET_GROUP: u16 = 0x0015;
    pub const NODE_PLACE: u16 = 0x0016;
    pub const NODE_SET_FILL: u16 = 0x0017;
    pub const NODE_SET_FILL_TRANSFORM: u16 = 0x0018;
    pub const NODE_SET_TEXTURE_XF: u16 = 0x0019;
    pub const NODE_SET_TEXT_RUN: u16 = 0x001A;

    // FEN1 Part 3 scenegraph ops (gated by FEATURE_GLYPH_RUN / FEATURE_TEXTURE_PERSP).
    pub const NODE_SET_GLYPH_RUN: u16 = 0x001B;
    pub const NODE_SET_TEXTURE_PERSP: u16 = 0x001C;
}

/// Fixed header length of `op::SLOT_UPDATE_REGION` inside `tag::OP`
/// (`op:u16 + slot_id:u32 + x:u32 + y:u32 + width:u32 + height:u32 + format:u8 + plen:u32`).
const SLOT_UPDATE_REGION_HEADER_LEN: usize = 27;

/// Maximum pixel payload bytes in `op::SLOT_UPDATE_REGION` so the framed `tag::OP` record
/// (`1 B tag + 27 B header + pixels.len()`) stays within `MAX_RECORD_BYTES` (`16_777_188` B).
const MAX_SLOT_UPDATE_REGION_PIXELS: usize =
    MAX_RECORD_BYTES - (1 + SLOT_UPDATE_REGION_HEADER_LEN);

fn validate_slot_update_region_header(
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    format: PixelFormat,
) -> Result<usize, WireError> {
    let bpp = usize::try_from(format.bytes_per_pixel())
        .map_err(|_| WireError::Overflow("region bpp"))?;
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|p| p.checked_mul(bpp))
        .ok_or(WireError::Overflow("region w * h * bpp"))?;
    if width == 0 || width > MAX_SURFACE_DIM || height == 0 || height > MAX_SURFACE_DIM {
        return Err(WireError::InvalidField("region dimension out of range"));
    }
    let _ = x
        .checked_add(width)
        .ok_or(WireError::Overflow("region x + width"))?;
    let _ = y
        .checked_add(height)
        .ok_or(WireError::Overflow("region y + height"))?;
    if expected > MAX_SLOT_UPDATE_REGION_PIXELS {
        let record_len = (1usize + SLOT_UPDATE_REGION_HEADER_LEN)
            .checked_add(expected)
            .ok_or(WireError::Overflow("SLOT_UPDATE_REGION size"))?;
        return Err(WireError::RecordLength(record_len));
    }
    Ok(expected)
}

/// Standard pointer shapes named in [`Cursor::hint`].
pub mod cursor_hint {
    pub const CUSTOM: u8 = 0;
    pub const ARROW: u8 = 1;
    pub const IBEAM: u8 = 2;
    pub const CROSS: u8 = 3;
    pub const HAND: u8 = 4;
    pub const SIZE_WE: u8 = 5;
    pub const SIZE_NS: u8 = 6;
    pub const NO: u8 = 7;
    pub const LAST: u8 = NO;
}

/// Uncompressed pixel formats permitted in `SceneOp` (32-bit formats also in `ShmSurface`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    Bgra8 = 1,
    Rgba8 = 2,
    Xrgb8 = 3,
    Xbgr8 = 4,
    /// Single-channel 8-bit coverage mask (1 B/px; glyph atlases only, rejected on `ShmSurface`).
    R8 = 5,
}

impl PixelFormat {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Bgra8),
            2 => Some(Self::Rgba8),
            3 => Some(Self::Xrgb8),
            4 => Some(Self::Xbgr8),
            5 => Some(Self::R8),
            _ => None,
        }
    }

    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Bgra8 | Self::Rgba8 | Self::Xrgb8 | Self::Xbgr8 => 4,
            Self::R8 => 1,
        }
    }
}

/// Frame `BEGIN` record (`window u32, epoch u64, base u64, version u64, width u32, height u32[, features u32]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameBegin {
    pub window: u32,
    pub epoch: u64,
    pub base: u64,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub features: u32,
}

impl FrameBegin {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.width == 0 || self.width > MAX_SURFACE_DIM {
            return Err(WireError::InvalidField("BEGIN width out of bounds"));
        }
        if self.height == 0 || self.height > MAX_SURFACE_DIM {
            return Err(WireError::InvalidField("BEGIN height out of bounds"));
        }
        Ok(())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&self.window.to_le_bytes());
        out.extend_from_slice(&self.epoch.to_le_bytes());
        out.extend_from_slice(&self.base.to_le_bytes());
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.features.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != 40 && b.len() != 36 {
            return Err(WireError::LengthMismatch {
                expected: 40,
                actual: b.len(),
            });
        }
        let features = if b.len() == 40 { rd_u32(b, 36)? } else { 0 };
        let fb = Self {
            window: rd_u32(b, 0)?,
            epoch: rd_u64(b, 4)?,
            base: rd_u64(b, 12)?,
            version: rd_u64(b, 20)?,
            width: rd_u32(b, 28)?,
            height: rd_u32(b, 32)?,
            features,
        };
        fb.validate()?;
        Ok(fb)
    }
}

/// Raw `OP` record (`op u16` + raw payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpRecord {
    pub op: u16,
    pub payload: Vec<u8>,
}

impl OpRecord {
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let body_len = 2usize
            .checked_add(self.payload.len())
            .ok_or(WireError::Overflow("OP body length"))?;
        let total = 1usize
            .checked_add(body_len)
            .ok_or(WireError::Overflow("OP record length"))?;
        if total > MAX_RECORD_BYTES {
            return Err(WireError::RecordLength(total));
        }
        let mut out = Vec::with_capacity(body_len);
        out.extend_from_slice(&self.op.to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < 2 {
            return Err(WireError::Truncated {
                expected: 2,
                actual: b.len(),
            });
        }
        let op = rd_u16(b, 0)?;
        let payload = b.get(2..).ok_or(WireError::Truncated {
            expected: 2,
            actual: b.len(),
        })?;
        Ok(Self {
            op,
            payload: payload.to_vec(),
        })
    }

    pub fn decode_scene_op(&self) -> Result<SceneOp, WireError> {
        let encoded = self.encode()?;
        SceneOp::decode(&encoded)
    }
}

/// Guest physical memory scatter-gather segment for `SHM_SURFACE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestSgSeg {
    pub gpa: u64,
    pub len: u32,
}

/// Validated `SHM_SURFACE` descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShmSurfaceDesc {
    pub slot_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub dmg_x: u32,
    pub dmg_y: u32,
    pub dmg_w: u32,
    pub dmg_h: u32,
    pub segments: Vec<GuestSgSeg>,
}

impl ShmSurfaceDesc {
    pub fn validate(&self) -> Result<usize, WireError> {
        if matches!(self.format, PixelFormat::R8) {
            return Err(WireError::InvalidField("unsupported ShmSurface pixel format"));
        }
        if self.width == 0 || self.width > MAX_SURFACE_DIM {
            return Err(WireError::InvalidField("ShmSurface width out of bounds"));
        }
        if self.height == 0 || self.height > MAX_SURFACE_DIM {
            return Err(WireError::InvalidField("ShmSurface height out of bounds"));
        }
        let min_stride = self
            .width
            .checked_mul(self.format.bytes_per_pixel())
            .ok_or(WireError::Overflow("ShmSurface width * bpp"))?;
        if self.stride < min_stride || self.stride > MAX_STRIDE || (self.stride % 4) != 0 {
            return Err(WireError::InvalidField("ShmSurface invalid stride"));
        }
        if self.dmg_w == 0 || self.dmg_h == 0 {
            return Err(WireError::InvalidField("ShmSurface empty damage rect"));
        }
        let dmg_right = self
            .dmg_x
            .checked_add(self.dmg_w)
            .ok_or(WireError::Overflow("damage x + w"))?;
        let dmg_bottom = self
            .dmg_y
            .checked_add(self.dmg_h)
            .ok_or(WireError::Overflow("damage y + h"))?;
        if dmg_right > self.width || dmg_bottom > self.height {
            return Err(WireError::InvalidField(
                "ShmSurface damage rect exceeds surface",
            ));
        }

        let required_u64 = u64::from(self.height)
            .checked_mul(u64::from(self.stride))
            .ok_or(WireError::Overflow("ShmSurface height * stride"))?;
        let max_bytes_u64 = u64::try_from(MAX_SURFACE_BYTES)
            .map_err(|_| WireError::Overflow("MAX_SURFACE_BYTES"))?;
        if required_u64 > max_bytes_u64 {
            return Err(WireError::InvalidField(
                "ShmSurface exceeds MAX_SURFACE_BYTES",
            ));
        }
        let required =
            usize::try_from(required_u64).map_err(|_| WireError::Overflow("surface bytes"))?;

        if self.segments.is_empty() || self.segments.len() > MAX_SG_SEGMENTS {
            return Err(WireError::InvalidField(
                "ShmSurface segment count out of bounds",
            ));
        }

        let mut total_sg: u64 = 0;
        for seg in &self.segments {
            if seg.len == 0 {
                return Err(WireError::InvalidField("zero-length ShmSurface segment"));
            }
            seg.gpa
                .checked_add(u64::from(seg.len))
                .ok_or(WireError::Overflow("segment gpa + len"))?;
            total_sg = total_sg
                .checked_add(u64::from(seg.len))
                .ok_or(WireError::Overflow("total scatter-gather len"))?;
        }
        if total_sg < required_u64 {
            return Err(WireError::InvalidField(
                "ShmSurface segments cover fewer bytes than required",
            ));
        }
        Ok(required)
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let nseg_u32 =
            u32::try_from(self.segments.len()).map_err(|_| WireError::Overflow("nseg"))?;
        let seg_bytes = self
            .segments
            .len()
            .checked_mul(12)
            .ok_or(WireError::Overflow("segment table size"))?;
        let cap = 40usize
            .checked_add(seg_bytes)
            .ok_or(WireError::Overflow("SHM_SURFACE encode len"))?;
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.slot_id.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.stride.to_le_bytes());
        out.push(self.format as u8);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.dmg_x.to_le_bytes());
        out.extend_from_slice(&self.dmg_y.to_le_bytes());
        out.extend_from_slice(&self.dmg_w.to_le_bytes());
        out.extend_from_slice(&self.dmg_h.to_le_bytes());
        out.extend_from_slice(&nseg_u32.to_le_bytes());
        for seg in &self.segments {
            out.extend_from_slice(&seg.gpa.to_le_bytes());
            out.extend_from_slice(&seg.len.to_le_bytes());
        }
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < 40 {
            return Err(WireError::Truncated {
                expected: 40,
                actual: b.len(),
            });
        }
        let slot_id = rd_u32(b, 0)?;
        let width = rd_u32(b, 4)?;
        let height = rd_u32(b, 8)?;
        let stride = rd_u32(b, 12)?;
        let fmt_byte = rd_u8(b, 16)?;
        let format = PixelFormat::from_u8(fmt_byte)
            .filter(|f| !matches!(f, PixelFormat::R8))
            .ok_or(WireError::InvalidField("unsupported ShmSurface pixel format"))?;
        let dmg_x = rd_u32(b, 20)?;
        let dmg_y = rd_u32(b, 24)?;
        let dmg_w = rd_u32(b, 28)?;
        let dmg_h = rd_u32(b, 32)?;
        let nseg_u32 = rd_u32(b, 36)?;
        let nseg = usize::try_from(nseg_u32).map_err(|_| WireError::Overflow("nseg"))?;
        if nseg == 0 || nseg > MAX_SG_SEGMENTS {
            return Err(WireError::InvalidField(
                "SHM_SURFACE segment count out of bounds",
            ));
        }
        let seg_bytes = nseg
            .checked_mul(12)
            .ok_or(WireError::Overflow("segment table size"))?;
        let expected_len = 40usize
            .checked_add(seg_bytes)
            .ok_or(WireError::Overflow("SHM_SURFACE length"))?;
        if b.len() != expected_len {
            return Err(WireError::LengthMismatch {
                expected: expected_len,
                actual: b.len(),
            });
        }
        let mut segments = Vec::with_capacity(nseg);
        let mut pos = 40usize;
        for _ in 0..nseg {
            let gpa = rd_u64(b, pos)?;
            let len = rd_u32(b, pos + 8)?;
            segments.push(GuestSgSeg { gpa, len });
            pos += 12;
        }
        let desc = Self {
            slot_id,
            width,
            height,
            stride,
            format,
            dmg_x,
            dmg_y,
            dmg_w,
            dmg_h,
            segments,
        };
        desc.validate()?;
        Ok(desc)
    }
}

/// 2D triangle primitive inside a retained Fenestra mesh node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshTri {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub rgba: [u8; 4],
}

/// Validated `SceneOp` carried inside `tag::OP` records.
#[derive(Clone, Debug, PartialEq)]
pub enum SceneOp {
    SlotSetBlob {
        slot_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        sha256: [u8; 32],
    },
    SlotClear {
        slot_id: u32,
    },
    SlotUpdateRegion {
        slot_id: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        pixels: Vec<u8>,
    },
    NodeSetRect {
        node_id: u32,
        z: i32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        rgba: [u8; 4],
    },
    NodeSetSurface {
        node_id: u32,
        z: i32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        slot_id: u32,
    },
    NodeSetMesh {
        node_id: u32,
        z: i32,
        triangles: Vec<MeshTri>,
    },
    NodeClear {
        node_id: u32,
    },
    NodeSetRectRounded {
        node_id: u32,
        z: i32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        rgba: [u8; 4],
    },
    NodeSetGroup {
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        transform: [f32; 6],
        clip: Option<[f32; 4]>,
        opacity: f32,
        flags: u32,
    },
    NodePlace {
        node_id: u32,
        parent: Option<u32>,
        order: u32,
    },
    NodeSetFill {
        node_id: u32,
        rule: u8,
        transform: [f32; 6],
        opacity: f32,
        clip: Option<[f32; 4]>,
        paint: FillPaint,
        verbs: Vec<u8>,
        points: Vec<[f32; 2]>,
    },
    NodeSetFillTransform {
        node_id: u32,
        transform: [f32; 6],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
    NodeSetTextureXf {
        node_id: u32,
        slot_id: u32,
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
    NodeSetTextRun {
        node_id: u32,
        font_id: u32,
        size_px: f32,
        weight: u16,
        x: f32,
        y: f32,
        rgba: [u8; 4],
        text: String,
    },
    NodeSetGlyphRun {
        node_id: u32,
        x: f32,
        y: f32,
        atlas_slot_id: u32,
        atlas_width: u32,
        atlas_height: u32,
        rgba: [u8; 4],
        glyphs: Vec<GlyphInstance>,
    },
    NodeSetTexturePersp {
        node_id: u32,
        slot_id: u32,
        homography: [f32; 9],
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
}

impl SceneOp {
    pub fn validate(&self) -> Result<(), WireError> {
        match self {
            Self::SlotSetBlob {
                width,
                height,
                format,
                ..
            } => {
                if *width == 0 || *width > MAX_SURFACE_DIM || *height == 0 || *height > MAX_SURFACE_DIM
                {
                    return Err(WireError::InvalidField("blob slot dimension out of range"));
                }
                let bytes = u64::from(*width)
                    .checked_mul(u64::from(*height))
                    .and_then(|p| p.checked_mul(u64::from(format.bytes_per_pixel())))
                    .ok_or(WireError::Overflow("blob slot w * h * bpp"))?;
                let max_bytes = u64::try_from(MAX_SURFACE_BYTES)
                    .map_err(|_| WireError::Overflow("MAX_SURFACE_BYTES"))?;
                if bytes > max_bytes {
                    return Err(WireError::InvalidField("blob slot exceeds MAX_SURFACE_BYTES"));
                }
            }
            Self::SlotClear { .. } | Self::NodeClear { .. } => {}
            Self::SlotUpdateRegion {
                x,
                y,
                width,
                height,
                format,
                pixels,
                ..
            } => {
                let expected =
                    validate_slot_update_region_header(*x, *y, *width, *height, *format)?;
                if pixels.len() != expected {
                    return Err(WireError::LengthMismatch {
                        expected,
                        actual: pixels.len(),
                    });
                }
            }
            Self::NodeSetRect { width, height, .. }
            | Self::NodeSetSurface { width, height, .. } => {
                if *width > MAX_SURFACE_DIM || *height > MAX_SURFACE_DIM {
                    return Err(WireError::InvalidField("node dimension out of range"));
                }
            }
            Self::NodeSetMesh { triangles, .. } => {
                if triangles.len() > MAX_MESH_TRIANGLES {
                    return Err(WireError::InvalidField("mesh triangle count exceeds cap"));
                }
                for t in triangles {
                    if !(t.x0.is_finite()
                        && t.y0.is_finite()
                        && t.x1.is_finite()
                        && t.y1.is_finite()
                        && t.x2.is_finite()
                        && t.y2.is_finite())
                    {
                        return Err(WireError::InvalidField("non-finite mesh vertex coordinate"));
                    }
                }
            }
            Self::NodeSetRectRounded {
                x, y, w, h, radius, ..
            } => {
                validate_coord(*x, "rounded rect x out of bounds")?;
                validate_coord(*y, "rounded rect y out of bounds")?;
                validate_pos_dim(*w, "rounded rect w out of bounds")?;
                validate_pos_dim(*h, "rounded rect h out of bounds")?;
                validate_nonneg_coord(*radius, "rounded rect radius out of bounds")?;
            }
            Self::NodeSetGroup {
                transform,
                clip,
                opacity,
                flags,
                ..
            } => {
                validate_group_transform(transform)?;
                validate_clip(*clip)?;
                validate_opacity(*opacity)?;
                if (*flags & !group_flags::KNOWN) != 0 {
                    return Err(WireError::InvalidField("unknown group flags"));
                }
            }
            Self::NodePlace { .. } => {}
            Self::NodeSetFill {
                rule,
                transform,
                opacity,
                clip,
                paint,
                verbs,
                points,
                ..
            } => {
                if *rule != fill_rule::NONZERO && *rule != fill_rule::EVEN_ODD {
                    return Err(WireError::InvalidField("unknown fill rule"));
                }
                validate_affine_transform(transform)?;
                validate_opacity(*opacity)?;
                validate_clip(*clip)?;
                paint.validate()?;
                let needed_points = validate_fill_verbs(verbs)?;
                if points.len() != needed_points {
                    return Err(WireError::InvalidField(
                        "fill point count does not match path verbs",
                    ));
                }
                for p in points {
                    validate_coord(p[0], "fill point x out of bounds")?;
                    validate_coord(p[1], "fill point y out of bounds")?;
                }
            }
            Self::NodeSetFillTransform {
                transform,
                opacity,
                clip,
                ..
            } => {
                validate_affine_transform(transform)?;
                validate_opacity(*opacity)?;
                validate_clip(*clip)?;
            }
            Self::NodeSetTextureXf {
                transform,
                w,
                h,
                uv_rect,
                opacity,
                clip,
                ..
            } => {
                validate_texture_xf_transform(transform)?;
                validate_pos_dim(*w, "texture_xf w out of bounds")?;
                validate_pos_dim(*h, "texture_xf h out of bounds")?;
                validate_uv_rect(
                    uv_rect,
                    "texture_xf uv_rect out of [0, 1]",
                    "inverted texture_xf uv_rect",
                )?;
                validate_opacity(*opacity)?;
                validate_clip(*clip)?;
            }
            Self::NodeSetTextRun {
                font_id,
                size_px,
                weight,
                x,
                y,
                text,
                ..
            } => {
                validate_coord(*x, "text run x out of bounds")?;
                validate_coord(*y, "text run y out of bounds")?;
                validate_text_params(*font_id, *size_px, *weight, text)?;
            }
            Self::NodeSetGlyphRun {
                x,
                y,
                atlas_width,
                atlas_height,
                glyphs,
                ..
            } => {
                validate_glyph_run(*x, *y, *atlas_width, *atlas_height, glyphs)?;
            }
            Self::NodeSetTexturePersp {
                homography,
                uv_rect,
                opacity,
                clip,
                ..
            } => {
                validate_texture_persp_homography(homography)?;
                validate_uv_rect(
                    uv_rect,
                    "texture_persp uv_rect out of [0, 1]",
                    "inverted texture_persp uv_rect",
                )?;
                validate_opacity(*opacity)?;
                validate_clip(*clip)?;
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let mut out = Vec::new();
        match self {
            Self::SlotSetBlob {
                slot_id,
                width,
                height,
                format,
                sha256,
            } => {
                out.extend_from_slice(&op::SLOT_SET_BLOB.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.push(*format as u8);
                out.extend_from_slice(sha256);
            }
            Self::SlotClear { slot_id } => {
                out.extend_from_slice(&op::SLOT_CLEAR.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
            }
            Self::SlotUpdateRegion {
                slot_id,
                x,
                y,
                width,
                height,
                format,
                pixels,
            } => {
                let plen = u32::try_from(pixels.len())
                    .map_err(|_| WireError::Overflow("region pixel len"))?;
                let total = 1usize
                    .checked_add(SLOT_UPDATE_REGION_HEADER_LEN)
                    .and_then(|n| n.checked_add(pixels.len()))
                    .ok_or(WireError::Overflow("SLOT_UPDATE_REGION size"))?;
                if total > MAX_RECORD_BYTES {
                    return Err(WireError::RecordLength(total));
                }
                out.extend_from_slice(&op::SLOT_UPDATE_REGION.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.push(*format as u8);
                out.extend_from_slice(&plen.to_le_bytes());
                out.extend_from_slice(pixels);
            }
            Self::NodeSetRect {
                node_id,
                z,
                x,
                y,
                width,
                height,
                rgba,
            } => {
                out.extend_from_slice(&op::NODE_SET_RECT.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&z.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.extend_from_slice(rgba);
            }
            Self::NodeSetSurface {
                node_id,
                z,
                x,
                y,
                width,
                height,
                slot_id,
            } => {
                out.extend_from_slice(&op::NODE_SET_SURFACE.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&z.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
            }
            Self::NodeSetMesh {
                node_id,
                z,
                triangles,
            } => {
                let count = u32::try_from(triangles.len())
                    .map_err(|_| WireError::Overflow("mesh count"))?;
                out.extend_from_slice(&op::NODE_SET_MESH.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&z.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                for t in triangles {
                    out.extend_from_slice(&t.x0.to_le_bytes());
                    out.extend_from_slice(&t.y0.to_le_bytes());
                    out.extend_from_slice(&t.x1.to_le_bytes());
                    out.extend_from_slice(&t.y1.to_le_bytes());
                    out.extend_from_slice(&t.x2.to_le_bytes());
                    out.extend_from_slice(&t.y2.to_le_bytes());
                    out.extend_from_slice(&t.rgba);
                }
            }
            Self::NodeClear { node_id } => {
                out.extend_from_slice(&op::NODE_CLEAR.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
            }
            Self::NodeSetRectRounded {
                node_id,
                z,
                x,
                y,
                w,
                h,
                radius,
                rgba,
            } => {
                out.reserve(34);
                out.extend_from_slice(&op::NODE_SET_RECT_ROUNDED.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&z.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(&w.to_le_bytes());
                out.extend_from_slice(&h.to_le_bytes());
                out.extend_from_slice(&radius.to_le_bytes());
                out.extend_from_slice(rgba);
            }
            Self::NodeSetGroup {
                node_id,
                parent,
                order,
                transform,
                clip,
                opacity,
                flags,
            } => {
                out.reserve(64);
                out.extend_from_slice(&op::NODE_SET_GROUP.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                match parent {
                    Some(pid) => {
                        out.push(1);
                        out.extend_from_slice(&pid.to_le_bytes());
                    }
                    None => {
                        out.push(0);
                        out.extend_from_slice(&0u32.to_le_bytes());
                    }
                }
                out.extend_from_slice(&order.to_le_bytes());
                for v in transform {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                match clip {
                    Some(c) => {
                        out.push(1);
                        for v in c {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    None => {
                        out.push(0);
                        for _ in 0..4 {
                            out.extend_from_slice(&0.0f32.to_le_bytes());
                        }
                    }
                }
                out.extend_from_slice(&opacity.to_le_bytes());
                out.extend_from_slice(&flags.to_le_bytes());
            }
            Self::NodePlace {
                node_id,
                parent,
                order,
            } => {
                out.reserve(15);
                out.extend_from_slice(&op::NODE_PLACE.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                match parent {
                    Some(pid) => {
                        out.push(1);
                        out.extend_from_slice(&pid.to_le_bytes());
                    }
                    None => {
                        out.push(0);
                        out.extend_from_slice(&0u32.to_le_bytes());
                    }
                }
                out.extend_from_slice(&order.to_le_bytes());
            }
            Self::NodeSetFill {
                node_id,
                rule,
                transform,
                opacity,
                clip,
                paint,
                verbs,
                points,
            } => {
                let verb_count = u32::try_from(verbs.len())
                    .map_err(|_| WireError::Overflow("fill verb_count"))?;
                let point_count = u32::try_from(points.len())
                    .map_err(|_| WireError::Overflow("fill point_count"))?;
                out.extend_from_slice(&op::NODE_SET_FILL.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.push(*rule);
                for v in transform {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&opacity.to_le_bytes());
                match clip {
                    Some(c) => {
                        out.push(1);
                        for v in c {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    None => {
                        out.push(0);
                        for _ in 0..4 {
                            out.extend_from_slice(&0.0f32.to_le_bytes());
                        }
                    }
                }
                paint.encode_into(&mut out)?;
                out.extend_from_slice(&verb_count.to_le_bytes());
                out.extend_from_slice(verbs);
                out.extend_from_slice(&point_count.to_le_bytes());
                for p in points {
                    out.extend_from_slice(&p[0].to_le_bytes());
                    out.extend_from_slice(&p[1].to_le_bytes());
                }
                let total = 1usize
                    .checked_add(out.len())
                    .ok_or(WireError::Overflow("NODE_SET_FILL record size"))?;
                if total > MAX_RECORD_BYTES {
                    return Err(WireError::RecordLength(total));
                }
            }
            Self::NodeSetFillTransform {
                node_id,
                transform,
                opacity,
                clip,
            } => {
                out.reserve(51);
                out.extend_from_slice(&op::NODE_SET_FILL_TRANSFORM.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                for v in transform {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&opacity.to_le_bytes());
                match clip {
                    Some(c) => {
                        out.push(1);
                        for v in c {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    None => {
                        out.push(0);
                        for _ in 0..4 {
                            out.extend_from_slice(&0.0f32.to_le_bytes());
                        }
                    }
                }
            }
            Self::NodeSetTextureXf {
                node_id,
                slot_id,
                transform,
                w,
                h,
                uv_rect,
                opacity,
                clip,
            } => {
                out.reserve(79);
                out.extend_from_slice(&op::NODE_SET_TEXTURE_XF.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                for v in transform {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&w.to_le_bytes());
                out.extend_from_slice(&h.to_le_bytes());
                for v in uv_rect {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&opacity.to_le_bytes());
                match clip {
                    Some(c) => {
                        out.push(1);
                        for v in c {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    None => {
                        out.push(0);
                        for _ in 0..4 {
                            out.extend_from_slice(&0.0f32.to_le_bytes());
                        }
                    }
                }
            }
            Self::NodeSetTextRun {
                node_id,
                font_id,
                size_px,
                weight,
                x,
                y,
                rgba,
                text,
            } => {
                let text_len = u32::try_from(text.len())
                    .map_err(|_| WireError::Overflow("text run len"))?;
                let body_len = 32usize
                    .checked_add(text.len())
                    .ok_or(WireError::Overflow("NODE_SET_TEXT_RUN body len"))?;
                let total = 1usize
                    .checked_add(body_len)
                    .ok_or(WireError::Overflow("NODE_SET_TEXT_RUN record len"))?;
                if total > MAX_RECORD_BYTES {
                    return Err(WireError::RecordLength(total));
                }
                out.reserve(body_len);
                out.extend_from_slice(&op::NODE_SET_TEXT_RUN.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&font_id.to_le_bytes());
                out.extend_from_slice(&size_px.to_le_bytes());
                out.extend_from_slice(&weight.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(rgba);
                out.extend_from_slice(&text_len.to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            Self::NodeSetGlyphRun {
                node_id,
                x,
                y,
                atlas_slot_id,
                atlas_width,
                atlas_height,
                rgba,
                glyphs,
            } => {
                let glyph_count = u32::try_from(glyphs.len())
                    .map_err(|_| WireError::Overflow("glyph run count"))?;
                let glyph_bytes = glyphs
                    .len()
                    .checked_mul(GLYPH_INSTANCE_LEN)
                    .ok_or(WireError::Overflow("NODE_SET_GLYPH_RUN glyph bytes"))?;
                let body_len = GLYPH_RUN_HEADER_LEN
                    .checked_add(glyph_bytes)
                    .ok_or(WireError::Overflow("NODE_SET_GLYPH_RUN body len"))?;
                let total = 1usize
                    .checked_add(body_len)
                    .ok_or(WireError::Overflow("NODE_SET_GLYPH_RUN record len"))?;
                if total > MAX_RECORD_BYTES {
                    return Err(WireError::RecordLength(total));
                }
                out.reserve(body_len);
                out.extend_from_slice(&op::NODE_SET_GLYPH_RUN.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.extend_from_slice(&atlas_slot_id.to_le_bytes());
                out.extend_from_slice(&atlas_width.to_le_bytes());
                out.extend_from_slice(&atlas_height.to_le_bytes());
                out.extend_from_slice(rgba);
                out.extend_from_slice(&glyph_count.to_le_bytes());
                for g in glyphs {
                    out.extend_from_slice(&g.dx.to_le_bytes());
                    out.extend_from_slice(&g.dy.to_le_bytes());
                    out.extend_from_slice(&g.atlas_u.to_le_bytes());
                    out.extend_from_slice(&g.atlas_v.to_le_bytes());
                    out.extend_from_slice(&g.atlas_w.to_le_bytes());
                    out.extend_from_slice(&g.atlas_h.to_le_bytes());
                    out.extend_from_slice(&g.bearing_x.to_le_bytes());
                    out.extend_from_slice(&g.bearing_y.to_le_bytes());
                }
            }
            Self::NodeSetTexturePersp {
                node_id,
                slot_id,
                homography,
                uv_rect,
                opacity,
                clip,
            } => {
                out.reserve(NODE_SET_TEXTURE_PERSP_LEN);
                out.extend_from_slice(&op::NODE_SET_TEXTURE_PERSP.to_le_bytes());
                out.extend_from_slice(&node_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                for v in homography {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                for v in uv_rect {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&opacity.to_le_bytes());
                match clip {
                    Some(c) => {
                        out.push(1);
                        for v in c {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    None => {
                        out.push(0);
                        for _ in 0..4 {
                            out.extend_from_slice(&0.0f32.to_le_bytes());
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        let code = rd_u16(b, 0)?;
        let op = match code {
            op::SLOT_SET_BLOB => {
                if b.len() != 47 {
                    return Err(WireError::LengthMismatch {
                        expected: 47,
                        actual: b.len(),
                    });
                }
                let fmt_byte = rd_u8(b, 14)?;
                let format = PixelFormat::from_u8(fmt_byte)
                    .ok_or(WireError::InvalidField("invalid pixel format"))?;
                let hash_slice = b.get(15..47).ok_or(WireError::Truncated {
                    expected: 47,
                    actual: b.len(),
                })?;
                let sha256: [u8; 32] = hash_slice.try_into().map_err(|_| WireError::Truncated {
                    expected: 47,
                    actual: b.len(),
                })?;
                Self::SlotSetBlob {
                    slot_id: rd_u32(b, 2)?,
                    width: rd_u32(b, 6)?,
                    height: rd_u32(b, 10)?,
                    format,
                    sha256,
                }
            }
            op::SLOT_CLEAR => {
                if b.len() != 6 {
                    return Err(WireError::LengthMismatch {
                        expected: 6,
                        actual: b.len(),
                    });
                }
                Self::SlotClear {
                    slot_id: rd_u32(b, 2)?,
                }
            }
            op::SLOT_UPDATE_REGION => {
                if b.len() < SLOT_UPDATE_REGION_HEADER_LEN {
                    return Err(WireError::Truncated {
                        expected: SLOT_UPDATE_REGION_HEADER_LEN,
                        actual: b.len(),
                    });
                }
                let x = rd_u32(b, 6)?;
                let y = rd_u32(b, 10)?;
                let width = rd_u32(b, 14)?;
                let height = rd_u32(b, 18)?;
                let fmt_byte = rd_u8(b, 22)?;
                let format = PixelFormat::from_u8(fmt_byte)
                    .ok_or(WireError::InvalidField("invalid pixel format"))?;
                let plen_u32 = rd_u32(b, 23)?;
                let plen = usize::try_from(plen_u32).map_err(|_| WireError::Overflow("plen"))?;
                let expected_pixels =
                    validate_slot_update_region_header(x, y, width, height, format)?;
                if plen > MAX_SLOT_UPDATE_REGION_PIXELS {
                    let record_len = (1usize + SLOT_UPDATE_REGION_HEADER_LEN)
                        .checked_add(plen)
                        .ok_or(WireError::Overflow("SLOT_UPDATE_REGION size"))?;
                    return Err(WireError::RecordLength(record_len));
                }
                if plen != expected_pixels {
                    return Err(WireError::LengthMismatch {
                        expected: expected_pixels,
                        actual: plen,
                    });
                }
                let expected_total = SLOT_UPDATE_REGION_HEADER_LEN
                    .checked_add(plen)
                    .ok_or(WireError::Overflow("SLOT_UPDATE_REGION len"))?;
                if b.len() != expected_total {
                    return Err(WireError::LengthMismatch {
                        expected: expected_total,
                        actual: b.len(),
                    });
                }
                let pixels = b
                    .get(SLOT_UPDATE_REGION_HEADER_LEN..expected_total)
                    .ok_or(WireError::Truncated {
                        expected: expected_total,
                        actual: b.len(),
                    })?
                    .to_vec();
                Self::SlotUpdateRegion {
                    slot_id: rd_u32(b, 2)?,
                    x,
                    y,
                    width,
                    height,
                    format,
                    pixels,
                }
            }
            op::NODE_SET_RECT => {
                if b.len() != 30 {
                    return Err(WireError::LengthMismatch {
                        expected: 30,
                        actual: b.len(),
                    });
                }
                Self::NodeSetRect {
                    node_id: rd_u32(b, 2)?,
                    z: rd_i32(b, 6)?,
                    x: rd_i32(b, 10)?,
                    y: rd_i32(b, 14)?,
                    width: rd_u32(b, 18)?,
                    height: rd_u32(b, 22)?,
                    rgba: [rd_u8(b, 26)?, rd_u8(b, 27)?, rd_u8(b, 28)?, rd_u8(b, 29)?],
                }
            }
            op::NODE_SET_SURFACE => {
                if b.len() != 30 {
                    return Err(WireError::LengthMismatch {
                        expected: 30,
                        actual: b.len(),
                    });
                }
                Self::NodeSetSurface {
                    node_id: rd_u32(b, 2)?,
                    z: rd_i32(b, 6)?,
                    x: rd_i32(b, 10)?,
                    y: rd_i32(b, 14)?,
                    width: rd_u32(b, 18)?,
                    height: rd_u32(b, 22)?,
                    slot_id: rd_u32(b, 26)?,
                }
            }
            op::NODE_SET_MESH => {
                if b.len() < 14 {
                    return Err(WireError::Truncated {
                        expected: 14,
                        actual: b.len(),
                    });
                }
                let count_u32 = rd_u32(b, 10)?;
                let count =
                    usize::try_from(count_u32).map_err(|_| WireError::Overflow("mesh count"))?;
                if count > MAX_MESH_TRIANGLES {
                    return Err(WireError::InvalidField("mesh triangle count exceeds cap"));
                }
                let tri_bytes = count
                    .checked_mul(28)
                    .ok_or(WireError::Overflow("mesh byte len"))?;
                let expected = 14usize
                    .checked_add(tri_bytes)
                    .ok_or(WireError::Overflow("NODE_SET_MESH len"))?;
                if b.len() != expected {
                    return Err(WireError::LengthMismatch {
                        expected,
                        actual: b.len(),
                    });
                }
                let mut triangles = Vec::with_capacity(count);
                let mut pos = 14usize;
                for _ in 0..count {
                    triangles.push(MeshTri {
                        x0: rd_f32(b, pos)?,
                        y0: rd_f32(b, pos + 4)?,
                        x1: rd_f32(b, pos + 8)?,
                        y1: rd_f32(b, pos + 12)?,
                        x2: rd_f32(b, pos + 16)?,
                        y2: rd_f32(b, pos + 20)?,
                        rgba: [
                            rd_u8(b, pos + 24)?,
                            rd_u8(b, pos + 25)?,
                            rd_u8(b, pos + 26)?,
                            rd_u8(b, pos + 27)?,
                        ],
                    });
                    pos += 28;
                }
                Self::NodeSetMesh {
                    node_id: rd_u32(b, 2)?,
                    z: rd_i32(b, 6)?,
                    triangles,
                }
            }
            op::NODE_CLEAR => {
                if b.len() != 6 {
                    return Err(WireError::LengthMismatch {
                        expected: 6,
                        actual: b.len(),
                    });
                }
                Self::NodeClear {
                    node_id: rd_u32(b, 2)?,
                }
            }
            op::NODE_SET_RECT_ROUNDED => {
                if b.len() != 34 {
                    return Err(WireError::LengthMismatch {
                        expected: 34,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let z = cur.read_i32()?;
                let x = cur.read_f32()?;
                let y = cur.read_f32()?;
                let w = cur.read_f32()?;
                let h = cur.read_f32()?;
                let radius = cur.read_f32()?;
                let rgba = cur.read_rgba()?;
                cur.finish()?;
                Self::NodeSetRectRounded {
                    node_id,
                    z,
                    x,
                    y,
                    w,
                    h,
                    radius,
                    rgba,
                }
            }
            op::NODE_SET_GROUP => {
                if b.len() != 64 {
                    return Err(WireError::LengthMismatch {
                        expected: 64,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let has_parent = cur.read_u8()?;
                let parent_id = cur.read_u32()?;
                if has_parent > 1 {
                    return Err(WireError::InvalidField("has_parent must be 0 or 1"));
                }
                let parent = if has_parent == 1 {
                    Some(parent_id)
                } else {
                    None
                };
                let order = cur.read_u32()?;
                let transform = cur.read_f32_array::<6>()?;
                let has_clip = cur.read_u8()?;
                let clip_raw = cur.read_f32_array::<4>()?;
                if has_clip > 1 {
                    return Err(WireError::InvalidField("has_clip must be 0 or 1"));
                }
                let clip = if has_clip == 1 { Some(clip_raw) } else { None };
                let opacity = cur.read_f32()?;
                let flags = cur.read_u32()?;
                cur.finish()?;
                Self::NodeSetGroup {
                    node_id,
                    parent,
                    order,
                    transform,
                    clip,
                    opacity,
                    flags,
                }
            }
            op::NODE_PLACE => {
                if b.len() != 15 {
                    return Err(WireError::LengthMismatch {
                        expected: 15,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let has_parent = cur.read_u8()?;
                let parent_id = cur.read_u32()?;
                if has_parent > 1 {
                    return Err(WireError::InvalidField("has_parent must be 0 or 1"));
                }
                let parent = if has_parent == 1 {
                    Some(parent_id)
                } else {
                    None
                };
                let order = cur.read_u32()?;
                cur.finish()?;
                Self::NodePlace {
                    node_id,
                    parent,
                    order,
                }
            }
            op::NODE_SET_FILL => {
                if b.len() < 53 {
                    return Err(WireError::Truncated {
                        expected: 53,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let rule = cur.read_u8()?;
                let transform = cur.read_f32_array::<6>()?;
                let opacity = cur.read_f32()?;
                let has_clip = cur.read_u8()?;
                let clip_raw = cur.read_f32_array::<4>()?;
                if has_clip > 1 {
                    return Err(WireError::InvalidField("has_clip must be 0 or 1"));
                }
                let clip = if has_clip == 1 { Some(clip_raw) } else { None };
                let paint = FillPaint::decode_from(&mut cur)?;

                let verb_count_u32 = cur.read_u32()?;
                let verb_count = usize::try_from(verb_count_u32)
                    .map_err(|_| WireError::Overflow("fill verb_count"))?;
                if verb_count > MAX_FILL_VERBS {
                    return Err(WireError::InvalidField(
                        "fill verb count exceeds MAX_FILL_VERBS",
                    ));
                }
                let verb_slice = cur.read_bytes(verb_count)?;
                let needed_points = validate_fill_verbs(verb_slice)?;

                let point_count_u32 = cur.read_u32()?;
                let point_count = usize::try_from(point_count_u32)
                    .map_err(|_| WireError::Overflow("fill point_count"))?;
                if point_count > MAX_FILL_POINTS {
                    return Err(WireError::InvalidField(
                        "fill point count exceeds MAX_FILL_POINTS",
                    ));
                }
                if point_count != needed_points {
                    return Err(WireError::InvalidField(
                        "fill point count does not match path verbs",
                    ));
                }
                let point_bytes = point_count
                    .checked_mul(8)
                    .ok_or(WireError::Overflow("fill point bytes"))?;
                let expected_end = cur
                    .pos()
                    .checked_add(point_bytes)
                    .ok_or(WireError::Overflow("NODE_SET_FILL end"))?;
                if b.len() != expected_end {
                    return Err(WireError::LengthMismatch {
                        expected: expected_end,
                        actual: b.len(),
                    });
                }

                let verbs = verb_slice.to_vec();
                let mut points = Vec::with_capacity(point_count);
                for _ in 0..point_count {
                    let px = cur.read_f32()?;
                    let py = cur.read_f32()?;
                    points.push([px, py]);
                }
                cur.finish()?;
                Self::NodeSetFill {
                    node_id,
                    rule,
                    transform,
                    opacity,
                    clip,
                    paint,
                    verbs,
                    points,
                }
            }
            op::NODE_SET_FILL_TRANSFORM => {
                if b.len() != 51 {
                    return Err(WireError::LengthMismatch {
                        expected: 51,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let transform = cur.read_f32_array::<6>()?;
                let opacity = cur.read_f32()?;
                let has_clip = cur.read_u8()?;
                let clip_raw = cur.read_f32_array::<4>()?;
                if has_clip > 1 {
                    return Err(WireError::InvalidField("has_clip must be 0 or 1"));
                }
                let clip = if has_clip == 1 { Some(clip_raw) } else { None };
                cur.finish()?;
                Self::NodeSetFillTransform {
                    node_id,
                    transform,
                    opacity,
                    clip,
                }
            }
            op::NODE_SET_TEXTURE_XF => {
                if b.len() != 79 {
                    return Err(WireError::LengthMismatch {
                        expected: 79,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let slot_id = cur.read_u32()?;
                let transform = cur.read_f32_array::<6>()?;
                let w = cur.read_f32()?;
                let h = cur.read_f32()?;
                let uv_rect = cur.read_f32_array::<4>()?;
                let opacity = cur.read_f32()?;
                let has_clip = cur.read_u8()?;
                let clip_raw = cur.read_f32_array::<4>()?;
                if has_clip > 1 {
                    return Err(WireError::InvalidField("has_clip must be 0 or 1"));
                }
                let clip = if has_clip == 1 { Some(clip_raw) } else { None };
                cur.finish()?;
                Self::NodeSetTextureXf {
                    node_id,
                    slot_id,
                    transform,
                    w,
                    h,
                    uv_rect,
                    opacity,
                    clip,
                }
            }
            op::NODE_SET_TEXT_RUN => {
                if b.len() < 32 {
                    return Err(WireError::Truncated {
                        expected: 32,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let font_id = cur.read_u32()?;
                let size_px = cur.read_f32()?;
                let weight = cur.read_u16()?;
                let x = cur.read_f32()?;
                let y = cur.read_f32()?;
                let rgba = cur.read_rgba()?;
                let text_len_u32 = cur.read_u32()?;
                let text_len = usize::try_from(text_len_u32)
                    .map_err(|_| WireError::Overflow("text run text_len"))?;
                if text_len > MAX_TEXT_RUN_BYTES {
                    return Err(WireError::InvalidField(
                        "text exceeds MAX_TEXT_RUN_BYTES",
                    ));
                }
                let expected = 32usize
                    .checked_add(text_len)
                    .ok_or(WireError::Overflow("NODE_SET_TEXT_RUN len"))?;
                if b.len() != expected {
                    return Err(WireError::LengthMismatch {
                        expected,
                        actual: b.len(),
                    });
                }
                let raw = cur.read_bytes(text_len)?;
                let text_str = std::str::from_utf8(raw).map_err(|_| WireError::InvalidUtf8)?;
                cur.finish()?;
                Self::NodeSetTextRun {
                    node_id,
                    font_id,
                    size_px,
                    weight,
                    x,
                    y,
                    rgba,
                    text: text_str.to_owned(),
                }
            }
            op::NODE_SET_GLYPH_RUN => {
                if b.len() < GLYPH_RUN_HEADER_LEN {
                    return Err(WireError::Truncated {
                        expected: GLYPH_RUN_HEADER_LEN,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let x = cur.read_f32()?;
                let y = cur.read_f32()?;
                let atlas_slot_id = cur.read_u32()?;
                let atlas_width = cur.read_u32()?;
                let atlas_height = cur.read_u32()?;
                let rgba = cur.read_rgba()?;
                let glyph_count_u32 = cur.read_u32()?;
                let glyph_count = usize::try_from(glyph_count_u32)
                    .map_err(|_| WireError::Overflow("glyph run count"))?;
                if glyph_count > MAX_GLYPH_RUN_GLYPHS {
                    return Err(WireError::InvalidField(
                        "glyph count exceeds MAX_GLYPH_RUN_GLYPHS",
                    ));
                }
                let glyph_bytes = glyph_count
                    .checked_mul(GLYPH_INSTANCE_LEN)
                    .ok_or(WireError::Overflow("NODE_SET_GLYPH_RUN glyph bytes"))?;
                let expected = GLYPH_RUN_HEADER_LEN
                    .checked_add(glyph_bytes)
                    .ok_or(WireError::Overflow("NODE_SET_GLYPH_RUN len"))?;
                if b.len() != expected {
                    return Err(WireError::LengthMismatch {
                        expected,
                        actual: b.len(),
                    });
                }
                let mut glyphs = Vec::with_capacity(glyph_count);
                for _ in 0..glyph_count {
                    glyphs.push(GlyphInstance {
                        dx: cur.read_f32()?,
                        dy: cur.read_f32()?,
                        atlas_u: cur.read_u32()?,
                        atlas_v: cur.read_u32()?,
                        atlas_w: cur.read_u32()?,
                        atlas_h: cur.read_u32()?,
                        bearing_x: cur.read_f32()?,
                        bearing_y: cur.read_f32()?,
                    });
                }
                cur.finish()?;
                Self::NodeSetGlyphRun {
                    node_id,
                    x,
                    y,
                    atlas_slot_id,
                    atlas_width,
                    atlas_height,
                    rgba,
                    glyphs,
                }
            }
            op::NODE_SET_TEXTURE_PERSP => {
                if b.len() != NODE_SET_TEXTURE_PERSP_LEN {
                    return Err(WireError::LengthMismatch {
                        expected: NODE_SET_TEXTURE_PERSP_LEN,
                        actual: b.len(),
                    });
                }
                let mut cur = ByteCursor::new(b);
                let _op = cur.read_u16()?;
                let node_id = cur.read_u32()?;
                let slot_id = cur.read_u32()?;
                let homography = cur.read_f32_array::<9>()?;
                let uv_rect = cur.read_f32_array::<4>()?;
                let opacity = cur.read_f32()?;
                let has_clip = cur.read_u8()?;
                let clip_raw = cur.read_f32_array::<4>()?;
                if has_clip > 1 {
                    return Err(WireError::InvalidField("has_clip must be 0 or 1"));
                }
                let clip = if has_clip == 1 { Some(clip_raw) } else { None };
                cur.finish()?;
                Self::NodeSetTexturePersp {
                    node_id,
                    slot_id,
                    homography,
                    uv_rect,
                    opacity,
                    clip,
                }
            }
            _ => return Err(WireError::InvalidField("unsupported SceneOp opcode")),
        };
        op.validate()?;
        Ok(op)
    }

    pub fn to_op_record(&self) -> Result<OpRecord, WireError> {
        let encoded = self.encode()?;
        OpRecord::decode(&encoded)
    }
}

/// Cursor shape record (`tag = 10`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub window: u32,
    pub hint: u8,
    pub w: u16,
    pub h: u16,
    pub hot: (u16, u16),
    pub pixels: Vec<u8>,
}

impl Cursor {
    pub fn validate(&self) -> Result<usize, WireError> {
        if self.hint > cursor_hint::LAST {
            return Err(WireError::InvalidField("unknown cursor hint"));
        }
        if self.w > MAX_CURSOR_SIDE || self.h > MAX_CURSOR_SIDE {
            return Err(WireError::InvalidField("cursor side exceeds 256"));
        }
        if (self.w == 0) != (self.h == 0) {
            return Err(WireError::InvalidField("cursor has one zero dimension"));
        }
        if self.w == 0 {
            if self.hot != (0, 0) {
                return Err(WireError::InvalidField("hidden cursor must have (0,0) hotspot"));
            }
        } else if self.hot.0 >= self.w || self.hot.1 >= self.h {
            return Err(WireError::InvalidField("cursor hotspot outside bounds"));
        }
        let expected = usize::from(self.w)
            .checked_mul(usize::from(self.h))
            .and_then(|p| p.checked_mul(4))
            .ok_or(WireError::Overflow("cursor w * h * 4"))?;
        if self.pixels.len() != expected {
            return Err(WireError::LengthMismatch {
                expected,
                actual: self.pixels.len(),
            });
        }
        Ok(expected)
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let cap = 13usize
            .checked_add(self.pixels.len())
            .ok_or(WireError::Overflow("cursor record len"))?;
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.window.to_le_bytes());
        out.push(self.hint);
        out.extend_from_slice(&self.w.to_le_bytes());
        out.extend_from_slice(&self.h.to_le_bytes());
        out.extend_from_slice(&self.hot.0.to_le_bytes());
        out.extend_from_slice(&self.hot.1.to_le_bytes());
        out.extend_from_slice(&self.pixels);
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < 13 {
            return Err(WireError::Truncated {
                expected: 13,
                actual: b.len(),
            });
        }
        let window = rd_u32(b, 0)?;
        let hint = rd_u8(b, 4)?;
        let w = rd_u16(b, 5)?;
        let h = rd_u16(b, 7)?;
        let hot_x = rd_u16(b, 9)?;
        let hot_y = rd_u16(b, 11)?;

        if hint > cursor_hint::LAST {
            return Err(WireError::InvalidField("unknown cursor hint"));
        }
        if w > MAX_CURSOR_SIDE || h > MAX_CURSOR_SIDE {
            return Err(WireError::InvalidField("cursor side exceeds 256"));
        }
        if (w == 0) != (h == 0) {
            return Err(WireError::InvalidField("cursor has one zero dimension"));
        }
        if w == 0 {
            if hot_x != 0 || hot_y != 0 {
                return Err(WireError::InvalidField("hidden cursor must have (0,0) hotspot"));
            }
        } else if hot_x >= w || hot_y >= h {
            return Err(WireError::InvalidField("cursor hotspot outside bounds"));
        }

        let pixel_bytes = usize::from(w)
            .checked_mul(usize::from(h))
            .and_then(|p| p.checked_mul(4))
            .ok_or(WireError::Overflow("cursor w * h * 4"))?;
        let expected_len = 13usize
            .checked_add(pixel_bytes)
            .ok_or(WireError::Overflow("cursor total len"))?;
        if b.len() != expected_len {
            return Err(WireError::LengthMismatch {
                expected: expected_len,
                actual: b.len(),
            });
        }

        let pixels = b
            .get(13..expected_len)
            .ok_or(WireError::Truncated {
                expected: expected_len,
                actual: b.len(),
            })?
            .to_vec();
        Ok(Self {
            window,
            hint,
            w,
            h,
            hot: (hot_x, hot_y),
            pixels,
        })
    }
}

/// Decode `CLIPBOARD` (`tag = 9`) or `HOST_CLIPBOARD` (`tag = 0x83`) body:
/// `window u32 | UTF-8 text (<= 1 MiB, no NUL)`.
pub fn clipboard_record_decode(body: &[u8]) -> Result<(u32, &str), WireError> {
    if body.len() < 4 {
        return Err(WireError::Truncated {
            expected: 4,
            actual: body.len(),
        });
    }
    let window = rd_u32(body, 0)?;
    let text_bytes = body.get(4..).ok_or(WireError::Truncated {
        expected: 4,
        actual: body.len(),
    })?;
    if text_bytes.len() > MAX_CLIPBOARD_BYTES {
        return Err(WireError::InvalidField("clipboard text exceeds 1 MiB"));
    }
    let text = std::str::from_utf8(text_bytes).map_err(|_| WireError::InvalidUtf8)?;
    if text.contains('\0') {
        return Err(WireError::InvalidField("NUL byte in clipboard text"));
    }
    Ok((window, text))
}

/// Encode `CLIPBOARD` or `HOST_CLIPBOARD` body.
pub fn clipboard_record_encode(window: u32, text: &str) -> Result<Vec<u8>, WireError> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(WireError::InvalidField("clipboard text exceeds 1 MiB"));
    }
    if text.contains('\0') {
        return Err(WireError::InvalidField("NUL byte in clipboard text"));
    }
    let cap = 4usize
        .checked_add(text.len())
        .ok_or(WireError::Overflow("clipboard len"))?;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&window.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(out)
}

/// Decode `POINTER_LOCK` (`tag = 11`) body: `window u32 | on u8` (`on <= 1`).
pub fn pointer_lock_decode(body: &[u8]) -> Result<(u32, bool), WireError> {
    if body.len() != 5 {
        return Err(WireError::LengthMismatch {
            expected: 5,
            actual: body.len(),
        });
    }
    let window = rd_u32(body, 0)?;
    let on = rd_u8(body, 4)?;
    if on > 1 {
        return Err(WireError::InvalidField("pointer_lock on must be 0 or 1"));
    }
    Ok((window, on == 1))
}

/// Encode `POINTER_LOCK` body.
pub fn pointer_lock_encode(window: u32, on: bool) -> [u8; 5] {
    let mut out = [0u8; 5];
    out[0..4].copy_from_slice(&window.to_le_bytes());
    out[4] = u8::from(on);
    out
}

/// Decode `RUMBLE` (`tag = 12`) body: `pad u8 (< 4) | low u16 | high u16`.
pub fn rumble_decode(body: &[u8]) -> Result<(u8, u16, u16), WireError> {
    if body.len() != 5 {
        return Err(WireError::LengthMismatch {
            expected: 5,
            actual: body.len(),
        });
    }
    let pad = rd_u8(body, 0)?;
    if pad >= MAX_PADS {
        return Err(WireError::InvalidField("rumble pad index >= MAX_PADS"));
    }
    let low = rd_u16(body, 1)?;
    let high = rd_u16(body, 3)?;
    Ok((pad, low, high))
}

/// Encode `RUMBLE` body.
pub fn rumble_encode(pad: u8, low: u16, high: u16) -> Result<[u8; 5], WireError> {
    if pad >= MAX_PADS {
        return Err(WireError::InvalidField("rumble pad index >= MAX_PADS"));
    }
    let mut out = [0u8; 5];
    out[0] = pad;
    out[1..3].copy_from_slice(&low.to_le_bytes());
    out[3..5].copy_from_slice(&high.to_le_bytes());
    Ok(out)
}
