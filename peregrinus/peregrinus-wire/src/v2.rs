//! FEN1 v2 wire types, constants, validation helpers, and bounded LE codecs.
//!
//! Covers:
//! - Scene op support types (`GradientStop`, `FillPaint`) and geometry/transform/clip
//!   validation shared with [`crate::scene::SceneOp`].
//! - Guest-to-host v2 messages (`FontOpen`, `FontClose`, `TextMeasure`, `PopupOpen`,
//!   `PopupPlace`, `PopupClose`, `AppMenuMessage`).
//! - Host-to-guest v2 messages (`Appearance`, `FontReply`, `TextMeasureReply`,
//!   `PopupEvent`, `AppMenuPicked`).

use crate::{
    rd_f32, rd_i32, rd_u16, rd_u32, rd_u8, WireError, MAX_RECORD_BYTES, MAX_SURFACE_DIM,
};

/// Maximum absolute coordinate, size, radius, clip, or translation in FEN1 v2 scene ops.
pub const MAX_SCENE_COORD: f32 = 32_768.0;

/// Minimum uniform positive scale factor for `NODE_SET_GROUP`.
pub const MIN_GROUP_SCALE: f32 = 1.0 / 64.0;

/// Maximum uniform positive scale factor for `NODE_SET_GROUP`.
pub const MAX_GROUP_SCALE: f32 = 64.0;

/// Maximum absolute linear matrix element (`t[0..4]`) for affine scene ops.
pub const MAX_LINEAR_TRANSFORM: f32 = 64.0;

/// Minimum `f64` determinant magnitude for `NODE_SET_TEXTURE_XF` (`fresco_protocol::TextureXfParams::MIN_DET`).
pub const MIN_TEXTURE_XF_DET: f32 = 1.0 / 4096.0;

/// Maximum glyph instances per `NODE_SET_GLYPH_RUN` op (`0x001B`).
pub const MAX_GLYPH_RUN_GLYPHS: usize = 4096;

/// Bit 31 of `GlyphInstance::atlas_u`: selects the paired RGBA8 colour atlas
/// (`atlas_slot_id ^ COLOR_ATLAS_SLOT_XOR`, half dimensions; matches `fresco_protocol::GLYPH_COLOR`).
pub const GLYPH_COLOR_FLAG: u32 = 0x8000_0000;

/// XOR mask pairing an R8 glyph atlas slot with its RGBA8 colour-emoji twin
/// (matches `fresco_protocol::color_atlas_slot`).
pub const COLOR_ATLAS_SLOT_XOR: u32 = 0x0800_0000;

/// Fixed header length of `NODE_SET_GLYPH_RUN` (`0x001B`), in bytes.
pub const GLYPH_RUN_HEADER_LEN: usize = 34;

/// Byte length of one packed [`GlyphInstance`] inside `NODE_SET_GLYPH_RUN`.
pub const GLYPH_INSTANCE_LEN: usize = 32;

/// Exact byte length of `NODE_SET_TEXTURE_PERSP` (`0x001C`).
pub const NODE_SET_TEXTURE_PERSP_LEN: usize = 83;

/// Bound on projective row entries `h[6..9]` in `NODE_SET_TEXTURE_PERSP`
/// (`fresco_protocol::TexturePerspParams::MAX_PROJ`).
pub const MAX_TEXTURE_PERSP_PROJ: f32 = MAX_LINEAR_TRANSFORM;

/// Bound on homogeneous XY rows `h[0..6]` in `NODE_SET_TEXTURE_PERSP`
/// (`MAX_SCENE_COORD * MAX_TEXTURE_PERSP_PROJ = 2_097_152.0`).
pub const MAX_TEXTURE_PERSP_HOMOG_XY: f32 = MAX_SCENE_COORD * MAX_TEXTURE_PERSP_PROJ;

/// Minimum `|det_f64(H)|` for `NODE_SET_TEXTURE_PERSP`
/// (`fresco_protocol::TexturePerspParams::MIN_DET`).
pub const MIN_TEXTURE_PERSP_DET: f64 = 1.0 / 4096.0;

/// Minimum corner homogeneous `W` in `f64` for `NODE_SET_TEXTURE_PERSP`
/// (`fresco_protocol::TexturePerspParams::W_MIN`).
pub const MIN_TEXTURE_PERSP_W: f64 = 1e-3;

/// Maximum path verbs per `NODE_SET_FILL` op.
pub const MAX_FILL_VERBS: usize = 65_536;

/// Maximum path vertices per `NODE_SET_FILL` op (`3 * MAX_FILL_VERBS <= fresco FILL_MAX_VERBS`).
pub const MAX_FILL_POINTS: usize = 196_608;

/// Maximum gradient stops per linear/radial `FillPaint`.
pub const MAX_FILL_STOPS: usize = 16;

/// Maximum UTF-8 byte length for `NODE_SET_TEXT_RUN` and `TAG_TEXT_MEASURE`.
pub const MAX_TEXT_RUN_BYTES: usize = 16_384;

/// Minimum font pixel size for text runs and measurement.
pub const MIN_TEXT_SIZE_PX: f32 = 1.0;

/// Maximum font pixel size for text runs and measurement.
pub const MAX_TEXT_SIZE_PX: f32 = 512.0;

/// Maximum UTF-8 byte length of a font family name in `TAG_FONT_OPEN`.
pub const MAX_FONT_NAME_BYTES: usize = 128;

/// Maximum UTF-8 byte length of `app_name` in `TAG_APP_MENU`.
pub const MAX_APP_MENU_NAME_BYTES: usize = 64;

/// Maximum top-level sections in `TAG_APP_MENU`.
pub const MAX_APP_MENU_SECTIONS: usize = 8;

/// Maximum UTF-8 byte length of a section title in `TAG_APP_MENU`.
pub const MAX_APP_MENU_TITLE_BYTES: usize = 64;

/// Maximum items per section in `TAG_APP_MENU`.
pub const MAX_APP_MENU_ITEMS: usize = 32;

/// Maximum UTF-8 byte length of an item label in `TAG_APP_MENU`.
pub const MAX_APP_MENU_LABEL_BYTES: usize = 128;

/// Minimum non-zero `text_size_milli` in `TAG_APPEARANCE` (0 means default 1000).
pub const MIN_TEXT_SIZE_MILLI: u32 = 500;

/// Maximum `text_size_milli` in `TAG_APPEARANCE`.
pub const MAX_TEXT_SIZE_MILLI: u32 = 3000;

/// Exact byte length of `TAG_FONT_CLOSE` (`17`).
pub const FONT_CLOSE_LEN: usize = 4;
/// Exact byte length of `TAG_POPUP_OPEN` (`19`).
pub const POPUP_OPEN_LEN: usize = 35;
/// Exact byte length of `TAG_POPUP_PLACE` (`20`).
pub const POPUP_PLACE_LEN: usize = 30;
/// Exact byte length of `TAG_POPUP_CLOSE` (`21`).
pub const POPUP_CLOSE_LEN: usize = 4;
/// Exact byte length of `TAG_APPEARANCE` (`0x84`).
pub const APPEARANCE_LEN: usize = 17;
/// Exact byte length of `TAG_FONT_REPLY` (`0x85`).
pub const FONT_REPLY_LEN: usize = 24;
/// Exact byte length of `TAG_TEXT_MEASURE_REPLY` (`0x86`).
pub const TEXT_MEASURE_REPLY_LEN: usize = 16;
/// Exact byte length of `TAG_POPUP_EVENT` (`0x87`).
pub const POPUP_EVENT_LEN: usize = 22;
/// Exact byte length of `TAG_APP_MENU_PICKED` (`0x88`).
pub const APP_MENU_PICKED_LEN: usize = 12;

/// Path fill winding rules (`fresco_protocol::FillRule`).
pub mod fill_rule {
    pub const NONZERO: u8 = 0;
    pub const EVEN_ODD: u8 = 1;
}

/// Vector path verbs (`fresco_protocol::FillVerb`).
pub mod fill_verb {
    pub const MOVE: u8 = 0;
    pub const LINE: u8 = 1;
    pub const QUAD: u8 = 2;
    pub const CUBIC: u8 = 3;
    pub const CLOSE: u8 = 4;
}

/// Group flags (`fresco_protocol::group_flags`).
pub mod group_flags {
    pub const SCROLL: u32 = 1 << 0;
    pub const ISOLATE: u32 = 1 << 1;
    pub const ALPHA_MASK: u32 = 1 << 2;
    pub const KNOWN: u32 = SCROLL | ISOLATE | ALPHA_MASK;
}

/// Popup placement side relative to anchor (`fresco_protocol::popup_side`).
pub mod popup_side {
    pub const BELOW: u8 = 0;
    pub const ABOVE: u8 = 1;
    pub const RIGHT: u8 = 2;
    pub const LEFT: u8 = 3;
    pub const LAST: u8 = LEFT;
}

/// Popup alignment along anchor edge (`fresco_protocol::popup_align`).
pub mod popup_align {
    pub const START: u8 = 0;
    pub const CENTER: u8 = 1;
    pub const END: u8 = 2;
    pub const LAST: u8 = END;
}

/// Popup dismissal reason (`fresco_protocol::popup_dismiss`).
pub mod popup_dismiss {
    pub const PRESS_OUTSIDE: u8 = 0;
    pub const FOCUS: u8 = 1;
    pub const PARENT: u8 = 2;
    pub const LAST: u8 = PARENT;
}

/// Appearance color scheme (`fresco_protocol::APPEARANCE_*`).
pub mod appearance_scheme {
    pub const LIGHT: u32 = 0;
    pub const DARK: u32 = 1;
    pub const LAST: u32 = DARK;
}

/// Bitflags for `TAG_APP_MENU` items.
pub mod app_menu_flags {
    pub const ENABLED: u8 = 1 << 0;
    pub const CHECKED: u8 = 1 << 1;
    pub const KNOWN: u8 = ENABLED | CHECKED;
}

/// Checked cursor over an untrusted byte slice.
pub(crate) struct ByteCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(crate) fn finish(&self) -> Result<(), WireError> {
        if self.pos != self.buf.len() {
            return Err(WireError::LengthMismatch {
                expected: self.pos,
                actual: self.buf.len(),
            });
        }
        Ok(())
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, WireError> {
        let v = rd_u8(self.buf, self.pos)?;
        self.pos = self
            .pos
            .checked_add(1)
            .ok_or(WireError::Overflow("cursor pos"))?;
        Ok(v)
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, WireError> {
        let v = rd_u16(self.buf, self.pos)?;
        self.pos = self
            .pos
            .checked_add(2)
            .ok_or(WireError::Overflow("cursor pos"))?;
        Ok(v)
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, WireError> {
        let v = rd_u32(self.buf, self.pos)?;
        self.pos = self
            .pos
            .checked_add(4)
            .ok_or(WireError::Overflow("cursor pos"))?;
        Ok(v)
    }

    pub(crate) fn read_i32(&mut self) -> Result<i32, WireError> {
        let v = rd_i32(self.buf, self.pos)?;
        self.pos = self
            .pos
            .checked_add(4)
            .ok_or(WireError::Overflow("cursor pos"))?;
        Ok(v)
    }

    pub(crate) fn read_f32(&mut self) -> Result<f32, WireError> {
        let v = rd_f32(self.buf, self.pos)?;
        self.pos = self
            .pos
            .checked_add(4)
            .ok_or(WireError::Overflow("cursor pos"))?;
        Ok(v)
    }

    pub(crate) fn read_rgba(&mut self) -> Result<[u8; 4], WireError> {
        let slice = self.read_bytes(4)?;
        let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
            expected: self.pos,
            actual: self.buf.len(),
        })?;
        Ok(arr)
    }

    pub(crate) fn read_f32_array<const N: usize>(&mut self) -> Result<[f32; N], WireError> {
        let mut out = [0.0f32; N];
        for slot in &mut out {
            *slot = self.read_f32()?;
        }
        Ok(out)
    }

    pub(crate) fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(WireError::Overflow("cursor slice end"))?;
        let slice = self.buf.get(self.pos..end).ok_or(WireError::Truncated {
            expected: end,
            actual: self.buf.len(),
        })?;
        self.pos = end;
        Ok(slice)
    }
}

pub(crate) fn validate_coord(v: f32, msg: &'static str) -> Result<(), WireError> {
    if !v.is_finite() || v.abs() > MAX_SCENE_COORD {
        return Err(WireError::InvalidField(msg));
    }
    Ok(())
}

pub(crate) fn validate_pos_dim(v: f32, msg: &'static str) -> Result<(), WireError> {
    if !v.is_finite() || v <= 0.0 || v > MAX_SCENE_COORD {
        return Err(WireError::InvalidField(msg));
    }
    Ok(())
}

pub(crate) fn validate_nonneg_coord(v: f32, msg: &'static str) -> Result<(), WireError> {
    if !v.is_finite() || v < 0.0 || v > MAX_SCENE_COORD {
        return Err(WireError::InvalidField(msg));
    }
    Ok(())
}

pub(crate) fn validate_opacity(opacity: f32) -> Result<(), WireError> {
    if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
        return Err(WireError::InvalidField("opacity out of range [0, 1]"));
    }
    Ok(())
}

pub(crate) fn validate_clip(clip: Option<[f32; 4]>) -> Result<(), WireError> {
    if let Some(c) = clip {
        for v in c {
            validate_coord(v, "clip coordinate out of range")?;
        }
        if c[0] > c[2] || c[1] > c[3] {
            return Err(WireError::InvalidField("inverted clip box (x0 > x1 or y0 > y1)"));
        }
    }
    Ok(())
}

pub(crate) fn validate_group_transform(t: &[f32; 6]) -> Result<(), WireError> {
    for &v in t {
        if !v.is_finite() {
            return Err(WireError::InvalidField("non-finite group transform"));
        }
    }
    if t[1] != 0.0 || t[2] != 0.0 || t[0] != t[3] {
        return Err(WireError::InvalidField(
            "group transform must be uniform scale + translate",
        ));
    }
    if !(MIN_GROUP_SCALE..=MAX_GROUP_SCALE).contains(&t[0]) {
        return Err(WireError::InvalidField("group scale out of bounds"));
    }
    if t[4].abs() > MAX_SCENE_COORD || t[5].abs() > MAX_SCENE_COORD {
        return Err(WireError::InvalidField("group translation out of bounds"));
    }
    Ok(())
}

pub(crate) fn validate_affine_transform(t: &[f32; 6]) -> Result<(), WireError> {
    for &v in &t[0..4] {
        if !v.is_finite() || v.abs() > MAX_LINEAR_TRANSFORM {
            return Err(WireError::InvalidField("linear transform entry out of bounds"));
        }
    }
    for &v in &t[4..6] {
        if !v.is_finite() || v.abs() > MAX_SCENE_COORD {
            return Err(WireError::InvalidField("transform translation out of bounds"));
        }
    }
    Ok(())
}

pub(crate) fn validate_texture_xf_transform(t: &[f32; 6]) -> Result<(), WireError> {
    validate_affine_transform(t)?;
    let det = f64::from(t[0]) * f64::from(t[3]) - f64::from(t[1]) * f64::from(t[2]);
    if !det.is_finite() || det.abs() < f64::from(MIN_TEXTURE_XF_DET) {
        return Err(WireError::InvalidField(
            "texture transform matrix is singular or near-singular",
        ));
    }
    Ok(())
}

pub(crate) fn validate_uv_rect(
    uv_rect: &[f32; 4],
    msg_range: &'static str,
    msg_inv: &'static str,
) -> Result<(), WireError> {
    for &u in uv_rect {
        if !u.is_finite() || !(0.0..=1.0).contains(&u) {
            return Err(WireError::InvalidField(msg_range));
        }
    }
    if uv_rect[0] > uv_rect[2] || uv_rect[1] > uv_rect[3] {
        return Err(WireError::InvalidField(msg_inv));
    }
    Ok(())
}

/// Validates a row-major 3x3 forward homography `[0, 1]^2 x {1} -> (X, Y, W)`
/// with bounds bit-for-bit identical to `fresco_protocol::TexturePerspParams::validate()`.
pub(crate) fn validate_texture_persp_homography(h: &[f32; 9]) -> Result<(), WireError> {
    if h.iter().any(|v| !v.is_finite()) {
        return Err(WireError::InvalidField("texture_persp parameter not finite"));
    }
    if h[6..9].iter().any(|v| v.abs() > MAX_TEXTURE_PERSP_PROJ) {
        return Err(WireError::InvalidField(
            "texture_persp projective row past bound",
        ));
    }
    if h[0..6].iter().any(|v| v.abs() > MAX_TEXTURE_PERSP_HOMOG_XY) {
        return Err(WireError::InvalidField(
            "texture_persp homography entry past bound",
        ));
    }
    let m = h.map(f64::from);
    let det = m[0] * (m[4] * m[8] - m[5] * m[7])
        - m[1] * (m[3] * m[8] - m[5] * m[6])
        + m[2] * (m[3] * m[7] - m[4] * m[6]);
    if !det.is_finite() || det.abs() < MIN_TEXTURE_PERSP_DET {
        return Err(WireError::InvalidField(
            "texture_persp homography not invertible",
        ));
    }
    let max_coord = f64::from(MAX_SCENE_COORD);
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for (qx, qy) in [(0.0f64, 0.0f64), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let w = m[6] * qx + m[7] * qy + m[8];
        if !w.is_finite() || w < MIN_TEXTURE_PERSP_W {
            return Err(WireError::InvalidField(
                "texture_persp corner crosses vanishing plane",
            ));
        }
        let px = (m[0] * qx + m[1] * qy + m[2]) / w;
        let py = (m[3] * qx + m[4] * qy + m[5]) / w;
        if !px.is_finite() || !py.is_finite() || px.abs() > max_coord || py.abs() > max_coord {
            return Err(WireError::InvalidField(
                "texture_persp projected corner past coordinate bound",
            ));
        }
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    if !(max_x > min_x && max_y > min_y) {
        return Err(WireError::InvalidField(
            "texture_persp projected bounds empty",
        ));
    }
    Ok(())
}

/// One positioned glyph inside [`crate::scene::SceneOp::NodeSetGlyphRun`] (32 B LE).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphInstance {
    pub dx: f32,
    pub dy: f32,
    /// Atlas X texel origin; bit 31 ([`GLYPH_COLOR_FLAG`]) selects the paired
    /// RGBA8 colour atlas (`atlas_slot_id ^ COLOR_ATLAS_SLOT_XOR`, half dims).
    pub atlas_u: u32,
    pub atlas_v: u32,
    pub atlas_w: u32,
    pub atlas_h: u32,
    pub bearing_x: f32,
    pub bearing_y: f32,
}

pub(crate) fn validate_glyph_run(
    x: f32,
    y: f32,
    atlas_width: u32,
    atlas_height: u32,
    glyphs: &[GlyphInstance],
) -> Result<(), WireError> {
    validate_coord(x, "glyph run x out of bounds")?;
    validate_coord(y, "glyph run y out of bounds")?;
    if atlas_width == 0 || atlas_width > MAX_SURFACE_DIM {
        return Err(WireError::InvalidField("glyph atlas width out of bounds"));
    }
    if atlas_height == 0 || atlas_height > MAX_SURFACE_DIM {
        return Err(WireError::InvalidField("glyph atlas height out of bounds"));
    }
    if glyphs.len() > MAX_GLYPH_RUN_GLYPHS {
        return Err(WireError::InvalidField(
            "glyph count exceeds MAX_GLYPH_RUN_GLYPHS",
        ));
    }
    for g in glyphs {
        validate_coord(g.dx, "glyph dx out of bounds")?;
        validate_coord(g.dy, "glyph dy out of bounds")?;
        validate_coord(g.bearing_x, "glyph bearing_x out of bounds")?;
        validate_coord(g.bearing_y, "glyph bearing_y out of bounds")?;
        let is_color = (g.atlas_u & GLYPH_COLOR_FLAG) != 0;
        let u = g.atlas_u & !GLYPH_COLOR_FLAG;
        let (eff_w, eff_h) = if is_color {
            (atlas_width / 2, atlas_height / 2)
        } else {
            (atlas_width, atlas_height)
        };
        let u_end = u
            .checked_add(g.atlas_w)
            .ok_or(WireError::Overflow("glyph atlas_u + atlas_w"))?;
        let v_end = g
            .atlas_v
            .checked_add(g.atlas_h)
            .ok_or(WireError::Overflow("glyph atlas_v + atlas_h"))?;
        if u_end > eff_w || v_end > eff_h {
            return Err(WireError::InvalidField(
                "glyph atlas sub-rect exceeds atlas bounds",
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_text_params(
    font_id: u32,
    size_px: f32,
    weight: u16,
    text: &str,
) -> Result<(), WireError> {
    if font_id == 0 {
        return Err(WireError::InvalidField("font_id must be non-zero"));
    }
    if !size_px.is_finite() || !(MIN_TEXT_SIZE_PX..=MAX_TEXT_SIZE_PX).contains(&size_px) {
        return Err(WireError::InvalidField("text size_px out of bounds"));
    }
    if weight != 0 && !(100..=900).contains(&weight) {
        return Err(WireError::InvalidField("text weight out of bounds"));
    }
    if text.len() > MAX_TEXT_RUN_BYTES {
        return Err(WireError::InvalidField("text exceeds MAX_TEXT_RUN_BYTES"));
    }
    if text.contains('\0') {
        return Err(WireError::InvalidField("NUL byte in text payload"));
    }
    Ok(())
}

fn validate_no_control_chars(s: &str, msg: &'static str) -> Result<(), WireError> {
    if s.chars().any(char::is_control) {
        return Err(WireError::InvalidField(msg));
    }
    Ok(())
}

pub(crate) fn validate_fill_verbs(verbs: &[u8]) -> Result<usize, WireError> {
    if verbs.len() > MAX_FILL_VERBS {
        return Err(WireError::InvalidField("fill verb count exceeds MAX_FILL_VERBS"));
    }
    if let Some(&first) = verbs.first() {
        if first != fill_verb::MOVE {
            return Err(WireError::InvalidField("non-empty fill path must start with MOVE"));
        }
    }
    let mut needed: usize = 0;
    for &v in verbs {
        let pts: usize = match v {
            fill_verb::MOVE | fill_verb::LINE => 1,
            fill_verb::QUAD => 2,
            fill_verb::CUBIC => 3,
            fill_verb::CLOSE => 0,
            _ => return Err(WireError::InvalidField("unknown fill path verb")),
        };
        needed = needed
            .checked_add(pts)
            .ok_or(WireError::Overflow("fill point count"))?;
    }
    if needed > MAX_FILL_POINTS {
        return Err(WireError::InvalidField("fill point count exceeds MAX_FILL_POINTS"));
    }
    Ok(needed)
}

/// One stop of a linear or radial gradient in `NODE_SET_FILL` (sRGB RGBA8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    pub rgba: [u8; 4],
}

/// Paint specification for `NODE_SET_FILL`.
#[derive(Clone, Debug, PartialEq)]
pub enum FillPaint {
    Solid {
        rgba: [u8; 4],
    },
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        stops: Vec<GradientStop>,
    },
    Radial {
        cx: f32,
        cy: f32,
        radius: f32,
        stops: Vec<GradientStop>,
    },
}

fn validate_gradient_stops(stops: &[GradientStop]) -> Result<(), WireError> {
    if stops.is_empty() || stops.len() > MAX_FILL_STOPS {
        return Err(WireError::InvalidField("gradient stop count out of range 1..=16"));
    }
    let mut prev = 0.0f32;
    for s in stops {
        if !s.offset.is_finite() || !(0.0..=1.0).contains(&s.offset) {
            return Err(WireError::InvalidField("gradient stop offset out of range [0, 1]"));
        }
        if s.offset < prev {
            return Err(WireError::InvalidField("gradient stop offsets must be non-decreasing"));
        }
        prev = s.offset;
    }
    Ok(())
}

impl FillPaint {
    pub fn validate(&self) -> Result<(), WireError> {
        match self {
            Self::Solid { .. } => Ok(()),
            Self::Linear {
                x0,
                y0,
                x1,
                y1,
                stops,
            } => {
                validate_coord(*x0, "linear gradient x0 out of bounds")?;
                validate_coord(*y0, "linear gradient y0 out of bounds")?;
                validate_coord(*x1, "linear gradient x1 out of bounds")?;
                validate_coord(*y1, "linear gradient y1 out of bounds")?;
                validate_gradient_stops(stops)
            }
            Self::Radial {
                cx,
                cy,
                radius,
                stops,
            } => {
                validate_coord(*cx, "radial gradient cx out of bounds")?;
                validate_coord(*cy, "radial gradient cy out of bounds")?;
                validate_nonneg_coord(*radius, "radial gradient radius out of bounds")?;
                validate_gradient_stops(stops)
            }
        }
    }

    pub(crate) fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        match self {
            Self::Solid { rgba } => {
                out.push(0);
                out.extend_from_slice(rgba);
            }
            Self::Linear {
                x0,
                y0,
                x1,
                y1,
                stops,
            } => {
                let count = u8::try_from(stops.len())
                    .map_err(|_| WireError::Overflow("gradient stop count"))?;
                out.push(1);
                out.extend_from_slice(&x0.to_le_bytes());
                out.extend_from_slice(&y0.to_le_bytes());
                out.extend_from_slice(&x1.to_le_bytes());
                out.extend_from_slice(&y1.to_le_bytes());
                out.push(count);
                for s in stops {
                    out.extend_from_slice(&s.offset.to_le_bytes());
                    out.extend_from_slice(&s.rgba);
                }
            }
            Self::Radial {
                cx,
                cy,
                radius,
                stops,
            } => {
                let count = u8::try_from(stops.len())
                    .map_err(|_| WireError::Overflow("gradient stop count"))?;
                out.push(2);
                out.extend_from_slice(&cx.to_le_bytes());
                out.extend_from_slice(&cy.to_le_bytes());
                out.extend_from_slice(&radius.to_le_bytes());
                out.push(count);
                for s in stops {
                    out.extend_from_slice(&s.offset.to_le_bytes());
                    out.extend_from_slice(&s.rgba);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn decode_from(cur: &mut ByteCursor<'_>) -> Result<Self, WireError> {
        let kind = cur.read_u8()?;
        let paint = match kind {
            0 => Self::Solid {
                rgba: cur.read_rgba()?,
            },
            1 => {
                let x0 = cur.read_f32()?;
                let y0 = cur.read_f32()?;
                let x1 = cur.read_f32()?;
                let y1 = cur.read_f32()?;
                let stops = decode_stops_from(cur)?;
                Self::Linear {
                    x0,
                    y0,
                    x1,
                    y1,
                    stops,
                }
            }
            2 => {
                let cx = cur.read_f32()?;
                let cy = cur.read_f32()?;
                let radius = cur.read_f32()?;
                let stops = decode_stops_from(cur)?;
                Self::Radial {
                    cx,
                    cy,
                    radius,
                    stops,
                }
            }
            _ => return Err(WireError::InvalidField("unknown FillPaint kind")),
        };
        paint.validate()?;
        Ok(paint)
    }
}

fn decode_stops_from(cur: &mut ByteCursor<'_>) -> Result<Vec<GradientStop>, WireError> {
    let count_u8 = cur.read_u8()?;
    let count = usize::from(count_u8);
    if count == 0 || count > MAX_FILL_STOPS {
        return Err(WireError::InvalidField("gradient stop count out of range 1..=16"));
    }
    let need_bytes = count
        .checked_mul(8)
        .ok_or(WireError::Overflow("gradient stop bytes"))?;
    if cur.remaining() < need_bytes {
        return Err(WireError::Truncated {
            expected: cur.pos().saturating_add(need_bytes),
            actual: cur.pos().saturating_add(cur.remaining()),
        });
    }
    let mut stops = Vec::with_capacity(count);
    for _ in 0..count {
        let offset = cur.read_f32()?;
        let rgba = cur.read_rgba()?;
        stops.push(GradientStop { offset, rgba });
    }
    Ok(stops)
}

/// Guest-to-host font open request (`tag = 16`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontOpen {
    pub req_id: u32,
    pub name: String,
}

impl FontOpen {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.name.is_empty() || self.name.len() > MAX_FONT_NAME_BYTES {
            return Err(WireError::InvalidField("font name length out of range 1..=128"));
        }
        validate_no_control_chars(&self.name, "control character in font name")
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let name_len =
            u16::try_from(self.name.len()).map_err(|_| WireError::Overflow("font name len"))?;
        let cap = 6usize
            .checked_add(self.name.len())
            .ok_or(WireError::Overflow("FontOpen len"))?;
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(self.name.as_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < 6 {
            return Err(WireError::Truncated {
                expected: 6,
                actual: b.len(),
            });
        }
        let req_id = rd_u32(b, 0)?;
        let name_len = usize::from(rd_u16(b, 4)?);
        if name_len == 0 || name_len > MAX_FONT_NAME_BYTES {
            return Err(WireError::InvalidField("font name length out of range 1..=128"));
        }
        let expected = 6usize
            .checked_add(name_len)
            .ok_or(WireError::Overflow("FontOpen len"))?;
        if b.len() != expected {
            return Err(WireError::LengthMismatch {
                expected,
                actual: b.len(),
            });
        }
        let raw = b.get(6..expected).ok_or(WireError::Truncated {
            expected,
            actual: b.len(),
        })?;
        let name_str = std::str::from_utf8(raw).map_err(|_| WireError::InvalidUtf8)?;
        validate_no_control_chars(name_str, "control character in font name")?;
        Ok(Self {
            req_id,
            name: name_str.to_owned(),
        })
    }
}

/// Encode `TAG_FONT_CLOSE` (`17`, 4 B).
pub fn font_close_encode(font_id: u32) -> Result<[u8; FONT_CLOSE_LEN], WireError> {
    if font_id == 0 {
        return Err(WireError::InvalidField("font_id must be non-zero"));
    }
    Ok(font_id.to_le_bytes())
}

/// Decode `TAG_FONT_CLOSE` (`17`, 4 B).
pub fn font_close_decode(b: &[u8]) -> Result<u32, WireError> {
    if b.len() != FONT_CLOSE_LEN {
        return Err(WireError::LengthMismatch {
            expected: FONT_CLOSE_LEN,
            actual: b.len(),
        });
    }
    let font_id = rd_u32(b, 0)?;
    if font_id == 0 {
        return Err(WireError::InvalidField("font_id must be non-zero"));
    }
    Ok(font_id)
}

/// Guest-to-host text measurement request (`tag = 18`).
#[derive(Clone, Debug, PartialEq)]
pub struct TextMeasure {
    pub req_id: u32,
    pub font_id: u32,
    pub size_px: f32,
    pub weight: u16,
    pub text: String,
}

impl TextMeasure {
    pub fn validate(&self) -> Result<(), WireError> {
        validate_text_params(self.font_id, self.size_px, self.weight, &self.text)
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let text_len = u32::try_from(self.text.len())
            .map_err(|_| WireError::Overflow("TextMeasure text_len"))?;
        let body_len = 18usize
            .checked_add(self.text.len())
            .ok_or(WireError::Overflow("TextMeasure len"))?;
        let total = 1usize
            .checked_add(body_len)
            .ok_or(WireError::Overflow("TextMeasure record len"))?;
        if total > MAX_RECORD_BYTES {
            return Err(WireError::RecordLength(total));
        }
        let mut out = Vec::with_capacity(body_len);
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&self.font_id.to_le_bytes());
        out.extend_from_slice(&self.size_px.to_le_bytes());
        out.extend_from_slice(&self.weight.to_le_bytes());
        out.extend_from_slice(&text_len.to_le_bytes());
        out.extend_from_slice(self.text.as_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() < 18 {
            return Err(WireError::Truncated {
                expected: 18,
                actual: b.len(),
            });
        }
        let req_id = rd_u32(b, 0)?;
        let font_id = rd_u32(b, 4)?;
        let size_px = rd_f32(b, 8)?;
        let weight = rd_u16(b, 12)?;
        let text_len_u32 = rd_u32(b, 14)?;
        let text_len =
            usize::try_from(text_len_u32).map_err(|_| WireError::Overflow("text_len"))?;
        if text_len > MAX_TEXT_RUN_BYTES {
            return Err(WireError::InvalidField("text exceeds MAX_TEXT_RUN_BYTES"));
        }
        let expected = 18usize
            .checked_add(text_len)
            .ok_or(WireError::Overflow("TextMeasure len"))?;
        if b.len() != expected {
            return Err(WireError::LengthMismatch {
                expected,
                actual: b.len(),
            });
        }
        let raw = b.get(18..expected).ok_or(WireError::Truncated {
            expected,
            actual: b.len(),
        })?;
        let text_str = std::str::from_utf8(raw).map_err(|_| WireError::InvalidUtf8)?;
        validate_text_params(font_id, size_px, weight, text_str)?;
        Ok(Self {
            req_id,
            font_id,
            size_px,
            weight,
            text: text_str.to_owned(),
        })
    }
}

fn validate_popup_geometry(
    anchor: &[f32; 4],
    side: u8,
    align: u8,
    width: u32,
    height: u32,
) -> Result<(), WireError> {
    validate_coord(anchor[0], "popup anchor x out of bounds")?;
    validate_coord(anchor[1], "popup anchor y out of bounds")?;
    validate_nonneg_coord(anchor[2], "popup anchor w out of bounds")?;
    validate_nonneg_coord(anchor[3], "popup anchor h out of bounds")?;
    if side > popup_side::LAST {
        return Err(WireError::InvalidField("popup side out of range 0..=3"));
    }
    if align > popup_align::LAST {
        return Err(WireError::InvalidField("popup align out of range 0..=2"));
    }
    if width == 0 || width > MAX_SURFACE_DIM {
        return Err(WireError::InvalidField("popup width out of bounds"));
    }
    if height == 0 || height > MAX_SURFACE_DIM {
        return Err(WireError::InvalidField("popup height out of bounds"));
    }
    Ok(())
}

/// Guest-to-host popup creation request (`tag = 19`, 35 B).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupOpen {
    pub popup_id: u32,
    pub parent_window: u32,
    pub anchor: [f32; 4],
    pub side: u8,
    pub align: u8,
    pub width: u32,
    pub height: u32,
    pub grab: bool,
}

impl PopupOpen {
    pub fn validate(&self) -> Result<(), WireError> {
        validate_popup_geometry(&self.anchor, self.side, self.align, self.width, self.height)
    }

    pub fn encode(&self) -> Result<[u8; POPUP_OPEN_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; POPUP_OPEN_LEN];
        out[0..4].copy_from_slice(&self.popup_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.parent_window.to_le_bytes());
        out[8..12].copy_from_slice(&self.anchor[0].to_le_bytes());
        out[12..16].copy_from_slice(&self.anchor[1].to_le_bytes());
        out[16..20].copy_from_slice(&self.anchor[2].to_le_bytes());
        out[20..24].copy_from_slice(&self.anchor[3].to_le_bytes());
        out[24] = self.side;
        out[25] = self.align;
        out[26..30].copy_from_slice(&self.width.to_le_bytes());
        out[30..34].copy_from_slice(&self.height.to_le_bytes());
        out[34] = u8::from(self.grab);
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != POPUP_OPEN_LEN {
            return Err(WireError::LengthMismatch {
                expected: POPUP_OPEN_LEN,
                actual: b.len(),
            });
        }
        let grab_u8 = rd_u8(b, 34)?;
        if grab_u8 > 1 {
            return Err(WireError::InvalidField("popup grab must be 0 or 1"));
        }
        let msg = Self {
            popup_id: rd_u32(b, 0)?,
            parent_window: rd_u32(b, 4)?,
            anchor: [
                rd_f32(b, 8)?,
                rd_f32(b, 12)?,
                rd_f32(b, 16)?,
                rd_f32(b, 20)?,
            ],
            side: rd_u8(b, 24)?,
            align: rd_u8(b, 25)?,
            width: rd_u32(b, 26)?,
            height: rd_u32(b, 30)?,
            grab: grab_u8 == 1,
        };
        msg.validate()?;
        Ok(msg)
    }
}

/// Guest-to-host popup reposition/resize request (`tag = 20`, 30 B).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupPlace {
    pub popup_id: u32,
    pub anchor: [f32; 4],
    pub side: u8,
    pub align: u8,
    pub width: u32,
    pub height: u32,
}

impl PopupPlace {
    pub fn validate(&self) -> Result<(), WireError> {
        validate_popup_geometry(&self.anchor, self.side, self.align, self.width, self.height)
    }

    pub fn encode(&self) -> Result<[u8; POPUP_PLACE_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; POPUP_PLACE_LEN];
        out[0..4].copy_from_slice(&self.popup_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.anchor[0].to_le_bytes());
        out[8..12].copy_from_slice(&self.anchor[1].to_le_bytes());
        out[12..16].copy_from_slice(&self.anchor[2].to_le_bytes());
        out[16..20].copy_from_slice(&self.anchor[3].to_le_bytes());
        out[20] = self.side;
        out[21] = self.align;
        out[22..26].copy_from_slice(&self.width.to_le_bytes());
        out[26..30].copy_from_slice(&self.height.to_le_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != POPUP_PLACE_LEN {
            return Err(WireError::LengthMismatch {
                expected: POPUP_PLACE_LEN,
                actual: b.len(),
            });
        }
        let msg = Self {
            popup_id: rd_u32(b, 0)?,
            anchor: [
                rd_f32(b, 4)?,
                rd_f32(b, 8)?,
                rd_f32(b, 12)?,
                rd_f32(b, 16)?,
            ],
            side: rd_u8(b, 20)?,
            align: rd_u8(b, 21)?,
            width: rd_u32(b, 22)?,
            height: rd_u32(b, 26)?,
        };
        msg.validate()?;
        Ok(msg)
    }
}

/// Encode `TAG_POPUP_CLOSE` (`21`, 4 B).
pub fn popup_close_encode(popup_id: u32) -> [u8; POPUP_CLOSE_LEN] {
    popup_id.to_le_bytes()
}

/// Decode `TAG_POPUP_CLOSE` (`21`, 4 B).
pub fn popup_close_decode(b: &[u8]) -> Result<u32, WireError> {
    if b.len() != POPUP_CLOSE_LEN {
        return Err(WireError::LengthMismatch {
            expected: POPUP_CLOSE_LEN,
            actual: b.len(),
        });
    }
    rd_u32(b, 0)
}

/// One entry inside an [`AppMenuSection`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppMenuItem {
    Action {
        label: String,
        enabled: bool,
    },
    Check {
        label: String,
        enabled: bool,
        checked: bool,
    },
    Radio {
        label: String,
        enabled: bool,
        checked: bool,
    },
    Separator,
}

/// One top-level dropdown section inside [`AppMenuMessage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMenuSection {
    pub title: String,
    pub items: Vec<AppMenuItem>,
}

/// Guest-to-host top-level menu publication (`tag = 22`).
///
/// `sections.is_empty()` represents `ClearAppMenu`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMenuMessage {
    pub window: u32,
    pub app_name: String,
    pub sections: Vec<AppMenuSection>,
}

impl AppMenuMessage {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.app_name.len() > MAX_APP_MENU_NAME_BYTES {
            return Err(WireError::InvalidField("app_name exceeds MAX_APP_MENU_NAME_BYTES"));
        }
        validate_no_control_chars(&self.app_name, "control character in app_name")?;
        if self.sections.len() > MAX_APP_MENU_SECTIONS {
            return Err(WireError::InvalidField(
                "section count exceeds MAX_APP_MENU_SECTIONS",
            ));
        }
        for sec in &self.sections {
            if sec.title.is_empty() || sec.title.len() > MAX_APP_MENU_TITLE_BYTES {
                return Err(WireError::InvalidField(
                    "menu section title length out of range 1..=64",
                ));
            }
            validate_no_control_chars(&sec.title, "control character in menu section title")?;
            if sec.items.len() > MAX_APP_MENU_ITEMS {
                return Err(WireError::InvalidField(
                    "menu item count exceeds MAX_APP_MENU_ITEMS",
                ));
            }
            for item in &sec.items {
                match item {
                    AppMenuItem::Action { label, .. }
                    | AppMenuItem::Check { label, .. }
                    | AppMenuItem::Radio { label, .. } => {
                        if label.len() > MAX_APP_MENU_LABEL_BYTES {
                            return Err(WireError::InvalidField(
                                "menu item label exceeds MAX_APP_MENU_LABEL_BYTES",
                            ));
                        }
                        validate_no_control_chars(label, "control character in menu item label")?;
                    }
                    AppMenuItem::Separator => {}
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let app_name_len = u16::try_from(self.app_name.len())
            .map_err(|_| WireError::Overflow("app_name_len"))?;
        let section_count = u8::try_from(self.sections.len())
            .map_err(|_| WireError::Overflow("section_count"))?;
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&self.window.to_le_bytes());
        out.extend_from_slice(&app_name_len.to_le_bytes());
        out.extend_from_slice(self.app_name.as_bytes());
        out.push(section_count);
        for sec in &self.sections {
            let title_len =
                u16::try_from(sec.title.len()).map_err(|_| WireError::Overflow("title_len"))?;
            let item_count =
                u8::try_from(sec.items.len()).map_err(|_| WireError::Overflow("item_count"))?;
            out.extend_from_slice(&title_len.to_le_bytes());
            out.extend_from_slice(sec.title.as_bytes());
            out.push(item_count);
            for item in &sec.items {
                match item {
                    AppMenuItem::Action { label, enabled } => {
                        let flags = if *enabled { app_menu_flags::ENABLED } else { 0 };
                        let label_len = u16::try_from(label.len())
                            .map_err(|_| WireError::Overflow("label_len"))?;
                        out.push(0);
                        out.push(flags);
                        out.extend_from_slice(&label_len.to_le_bytes());
                        out.extend_from_slice(label.as_bytes());
                    }
                    AppMenuItem::Check {
                        label,
                        enabled,
                        checked,
                    } => {
                        let mut flags = 0u8;
                        if *enabled {
                            flags |= app_menu_flags::ENABLED;
                        }
                        if *checked {
                            flags |= app_menu_flags::CHECKED;
                        }
                        let label_len = u16::try_from(label.len())
                            .map_err(|_| WireError::Overflow("label_len"))?;
                        out.push(1);
                        out.push(flags);
                        out.extend_from_slice(&label_len.to_le_bytes());
                        out.extend_from_slice(label.as_bytes());
                    }
                    AppMenuItem::Radio {
                        label,
                        enabled,
                        checked,
                    } => {
                        let mut flags = 0u8;
                        if *enabled {
                            flags |= app_menu_flags::ENABLED;
                        }
                        if *checked {
                            flags |= app_menu_flags::CHECKED;
                        }
                        let label_len = u16::try_from(label.len())
                            .map_err(|_| WireError::Overflow("label_len"))?;
                        out.push(2);
                        out.push(flags);
                        out.extend_from_slice(&label_len.to_le_bytes());
                        out.extend_from_slice(label.as_bytes());
                    }
                    AppMenuItem::Separator => {
                        out.push(3);
                        out.push(0);
                        out.extend_from_slice(&0u16.to_le_bytes());
                    }
                }
            }
        }
        let total = 1usize
            .checked_add(out.len())
            .ok_or(WireError::Overflow("AppMenuMessage record len"))?;
        if total > MAX_RECORD_BYTES {
            return Err(WireError::RecordLength(total));
        }
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        let mut cur = ByteCursor::new(b);
        let window = cur.read_u32()?;
        let app_name_len = usize::from(cur.read_u16()?);
        if app_name_len > MAX_APP_MENU_NAME_BYTES {
            return Err(WireError::InvalidField("app_name exceeds MAX_APP_MENU_NAME_BYTES"));
        }
        let app_name_raw = cur.read_bytes(app_name_len)?;
        let app_name_str = std::str::from_utf8(app_name_raw).map_err(|_| WireError::InvalidUtf8)?;
        validate_no_control_chars(app_name_str, "control character in app_name")?;
        let app_name = app_name_str.to_owned();

        let section_count = usize::from(cur.read_u8()?);
        if section_count > MAX_APP_MENU_SECTIONS {
            return Err(WireError::InvalidField(
                "section count exceeds MAX_APP_MENU_SECTIONS",
            ));
        }
        // Each section requires at least 4 bytes (title_len u16 + >=1B title + item_count u8).
        let min_sec_bytes = section_count
            .checked_mul(4)
            .ok_or(WireError::Overflow("app menu section bytes"))?;
        if cur.remaining() < min_sec_bytes {
            return Err(WireError::Truncated {
                expected: cur.pos().saturating_add(min_sec_bytes),
                actual: b.len(),
            });
        }
        let mut sections = Vec::with_capacity(section_count);
        for _ in 0..section_count {
            let title_len = usize::from(cur.read_u16()?);
            if title_len == 0 || title_len > MAX_APP_MENU_TITLE_BYTES {
                return Err(WireError::InvalidField(
                    "menu section title length out of range 1..=64",
                ));
            }
            let title_raw = cur.read_bytes(title_len)?;
            let title_str = std::str::from_utf8(title_raw).map_err(|_| WireError::InvalidUtf8)?;
            validate_no_control_chars(title_str, "control character in menu section title")?;

            let item_count = usize::from(cur.read_u8()?);
            if item_count > MAX_APP_MENU_ITEMS {
                return Err(WireError::InvalidField(
                    "menu item count exceeds MAX_APP_MENU_ITEMS",
                ));
            }
            let min_item_bytes = item_count
                .checked_mul(4)
                .ok_or(WireError::Overflow("app menu item bytes"))?;
            if cur.remaining() < min_item_bytes {
                return Err(WireError::Truncated {
                    expected: cur.pos().saturating_add(min_item_bytes),
                    actual: b.len(),
                });
            }
            let mut items = Vec::with_capacity(item_count);
            for _ in 0..item_count {
                let kind = cur.read_u8()?;
                let flags = cur.read_u8()?;
                let label_len = usize::from(cur.read_u16()?);
                if label_len > MAX_APP_MENU_LABEL_BYTES {
                    return Err(WireError::InvalidField(
                        "menu item label exceeds MAX_APP_MENU_LABEL_BYTES",
                    ));
                }
                let label_raw = cur.read_bytes(label_len)?;
                let label_str =
                    std::str::from_utf8(label_raw).map_err(|_| WireError::InvalidUtf8)?;
                validate_no_control_chars(label_str, "control character in menu item label")?;

                let item = match kind {
                    0 => {
                        if (flags & !app_menu_flags::ENABLED) != 0 {
                            return Err(WireError::InvalidField("invalid flags for Action item"));
                        }
                        AppMenuItem::Action {
                            label: label_str.to_owned(),
                            enabled: (flags & app_menu_flags::ENABLED) != 0,
                        }
                    }
                    1 => {
                        if (flags & !app_menu_flags::KNOWN) != 0 {
                            return Err(WireError::InvalidField("invalid flags for Check item"));
                        }
                        AppMenuItem::Check {
                            label: label_str.to_owned(),
                            enabled: (flags & app_menu_flags::ENABLED) != 0,
                            checked: (flags & app_menu_flags::CHECKED) != 0,
                        }
                    }
                    2 => {
                        if (flags & !app_menu_flags::KNOWN) != 0 {
                            return Err(WireError::InvalidField("invalid flags for Radio item"));
                        }
                        AppMenuItem::Radio {
                            label: label_str.to_owned(),
                            enabled: (flags & app_menu_flags::ENABLED) != 0,
                            checked: (flags & app_menu_flags::CHECKED) != 0,
                        }
                    }
                    3 => {
                        if flags != 0 || label_len != 0 {
                            return Err(WireError::InvalidField(
                                "Separator item must have flags == 0 and empty label",
                            ));
                        }
                        AppMenuItem::Separator
                    }
                    _ => return Err(WireError::InvalidField("unknown app menu item kind")),
                };
                items.push(item);
            }
            sections.push(AppMenuSection {
                title: title_str.to_owned(),
                items,
            });
        }
        cur.finish()?;
        Ok(Self {
            window,
            app_name,
            sections,
        })
    }
}

/// Host-to-guest appearance & capability advertisement (`tag = 0x84`, 17 B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appearance {
    pub scheme: u32,
    pub high_contrast: bool,
    pub accent: u32,
    pub text_size_milli: u32,
    pub host_features: u32,
}

impl Appearance {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.scheme > appearance_scheme::LAST {
            return Err(WireError::InvalidField("appearance scheme out of range 0..=1"));
        }
        if self.text_size_milli != 0
            && !(MIN_TEXT_SIZE_MILLI..=MAX_TEXT_SIZE_MILLI).contains(&self.text_size_milli)
        {
            return Err(WireError::InvalidField("appearance text_size_milli out of bounds"));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; APPEARANCE_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; APPEARANCE_LEN];
        out[0..4].copy_from_slice(&self.scheme.to_le_bytes());
        out[4] = u8::from(self.high_contrast);
        out[5..9].copy_from_slice(&self.accent.to_le_bytes());
        out[9..13].copy_from_slice(&self.text_size_milli.to_le_bytes());
        out[13..17].copy_from_slice(&self.host_features.to_le_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != APPEARANCE_LEN {
            return Err(WireError::LengthMismatch {
                expected: APPEARANCE_LEN,
                actual: b.len(),
            });
        }
        let hc = rd_u8(b, 4)?;
        if hc > 1 {
            return Err(WireError::InvalidField("appearance high_contrast must be 0 or 1"));
        }
        let msg = Self {
            scheme: rd_u32(b, 0)?,
            high_contrast: hc == 1,
            accent: rd_u32(b, 5)?,
            text_size_milli: rd_u32(b, 9)?,
            host_features: rd_u32(b, 13)?,
        };
        msg.validate()?;
        Ok(msg)
    }
}

/// Host-to-guest font open reply (`tag = 0x85`, 24 B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontReply {
    pub req_id: u32,
    pub font_id: u32,
    pub units_per_em: u32,
    pub ascent_units: i32,
    pub descent_units: i32,
    pub mono_advance_units: i32,
}

impl FontReply {
    pub fn encode(&self) -> [u8; FONT_REPLY_LEN] {
        let mut out = [0u8; FONT_REPLY_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.font_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.units_per_em.to_le_bytes());
        out[12..16].copy_from_slice(&self.ascent_units.to_le_bytes());
        out[16..20].copy_from_slice(&self.descent_units.to_le_bytes());
        out[20..24].copy_from_slice(&self.mono_advance_units.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != FONT_REPLY_LEN {
            return Err(WireError::LengthMismatch {
                expected: FONT_REPLY_LEN,
                actual: b.len(),
            });
        }
        Ok(Self {
            req_id: rd_u32(b, 0)?,
            font_id: rd_u32(b, 4)?,
            units_per_em: rd_u32(b, 8)?,
            ascent_units: rd_i32(b, 12)?,
            descent_units: rd_i32(b, 16)?,
            mono_advance_units: rd_i32(b, 20)?,
        })
    }
}

/// Host-to-guest text measurement reply (`tag = 0x86`, 16 B).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextMeasureReply {
    pub req_id: u32,
    pub width_px: f32,
    pub ascent_px: f32,
    pub descent_px: f32,
}

impl TextMeasureReply {
    pub fn validate(&self) -> Result<(), WireError> {
        if !self.width_px.is_finite() || self.width_px < 0.0 {
            return Err(WireError::InvalidField("TextMeasureReply width_px invalid"));
        }
        if !self.ascent_px.is_finite() || !self.descent_px.is_finite() {
            return Err(WireError::InvalidField(
                "TextMeasureReply ascent_px/descent_px non-finite",
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; TEXT_MEASURE_REPLY_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; TEXT_MEASURE_REPLY_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.width_px.to_le_bytes());
        out[8..12].copy_from_slice(&self.ascent_px.to_le_bytes());
        out[12..16].copy_from_slice(&self.descent_px.to_le_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != TEXT_MEASURE_REPLY_LEN {
            return Err(WireError::LengthMismatch {
                expected: TEXT_MEASURE_REPLY_LEN,
                actual: b.len(),
            });
        }
        let msg = Self {
            req_id: rd_u32(b, 0)?,
            width_px: rd_f32(b, 4)?,
            ascent_px: rd_f32(b, 8)?,
            descent_px: rd_f32(b, 12)?,
        };
        msg.validate()?;
        Ok(msg)
    }
}

/// Host-to-guest popup lifecycle event (`tag = 0x87`, 22 B).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PopupEvent {
    Placed {
        popup_id: u32,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        side: u8,
    },
    Dismissed {
        popup_id: u32,
        reason: u8,
    },
}

impl PopupEvent {
    pub fn validate(&self) -> Result<(), WireError> {
        match *self {
            Self::Placed {
                x,
                y,
                width,
                height,
                side,
                ..
            } => {
                if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite()) {
                    return Err(WireError::InvalidField("non-finite PopupEvent::Placed geometry"));
                }
                if width < 0.0 || height < 0.0 {
                    return Err(WireError::InvalidField("negative PopupEvent::Placed size"));
                }
                if side > popup_side::LAST {
                    return Err(WireError::InvalidField("PopupEvent::Placed side out of range"));
                }
            }
            Self::Dismissed { reason, .. } => {
                if reason > popup_dismiss::LAST {
                    return Err(WireError::InvalidField(
                        "PopupEvent::Dismissed reason out of range",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; POPUP_EVENT_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; POPUP_EVENT_LEN];
        match *self {
            Self::Placed {
                popup_id,
                x,
                y,
                width,
                height,
                side,
            } => {
                out[0..4].copy_from_slice(&popup_id.to_le_bytes());
                out[4] = 1;
                out[5..9].copy_from_slice(&x.to_le_bytes());
                out[9..13].copy_from_slice(&y.to_le_bytes());
                out[13..17].copy_from_slice(&width.to_le_bytes());
                out[17..21].copy_from_slice(&height.to_le_bytes());
                out[21] = side;
            }
            Self::Dismissed { popup_id, reason } => {
                out[0..4].copy_from_slice(&popup_id.to_le_bytes());
                out[4] = 2;
                out[21] = reason;
            }
        }
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != POPUP_EVENT_LEN {
            return Err(WireError::LengthMismatch {
                expected: POPUP_EVENT_LEN,
                actual: b.len(),
            });
        }
        let popup_id = rd_u32(b, 0)?;
        let kind = rd_u8(b, 4)?;
        let x = rd_f32(b, 5)?;
        let y = rd_f32(b, 9)?;
        let width = rd_f32(b, 13)?;
        let height = rd_f32(b, 17)?;
        let side_or_reason = rd_u8(b, 21)?;
        let ev = match kind {
            1 => Self::Placed {
                popup_id,
                x,
                y,
                width,
                height,
                side: side_or_reason,
            },
            2 => {
                if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite()) {
                    return Err(WireError::InvalidField(
                        "non-finite PopupEvent::Dismissed coordinates",
                    ));
                }
                Self::Dismissed {
                    popup_id,
                    reason: side_or_reason,
                }
            }
            _ => return Err(WireError::InvalidField("unknown PopupEvent kind")),
        };
        ev.validate()?;
        Ok(ev)
    }
}

/// Host-to-guest menu item selection (`tag = 0x88`, 12 B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppMenuPicked {
    pub window: u32,
    pub menu: u32,
    pub index: u32,
}

impl AppMenuPicked {
    pub fn encode(&self) -> [u8; APP_MENU_PICKED_LEN] {
        let mut out = [0u8; APP_MENU_PICKED_LEN];
        out[0..4].copy_from_slice(&self.window.to_le_bytes());
        out[4..8].copy_from_slice(&self.menu.to_le_bytes());
        out[8..12].copy_from_slice(&self.index.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != APP_MENU_PICKED_LEN {
            return Err(WireError::LengthMismatch {
                expected: APP_MENU_PICKED_LEN,
                actual: b.len(),
            });
        }
        Ok(Self {
            window: rd_u32(b, 0)?,
            menu: rd_u32(b, 4)?,
            index: rd_u32(b, 8)?,
        })
    }
}
