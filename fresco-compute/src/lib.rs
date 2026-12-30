//! fresco-compute — Fresco's 2D renderer as two compute kernels.
//!
//! Fresco draws four ops: rounded rects, path segments (rotated rects),
//! textured quads and glyphs from an R8 coverage atlas (upright, or turned:
//! rotated text, [`GlyphRun::turn`]), plus filled paths, blended src-over
//! into an sRGB target. This crate draws them with compute alone:
//!
//! 1. `bin.comp`: one invocation per op sets the op's bit in the mask of every
//!    16x16 tile its bounding box touches. Bit index = op index, so each
//!    tile's mask lists its ops in draw order without sorting.
//! 2. `raster.comp`: one invocation per pixel walks its tile's ops in order,
//!    evaluates coverage the way the Fresco fragment shaders do, blends in
//!    linear RGB and writes sRGB BGRA8 (alpha 255) into a linear buffer with
//!    a pitch: the scanout buffer itself.
//!
//! Only storage buffers are used (no images, no samplers, no shared memory,
//! no barriers), so the same SPIR-V runs on Tier-2 (CPU), the GIR
//! interpreter, and the RDNA4 backend.
//!
//! [`Frame::pack`] turns a [`Scene`] into the kernels' buffers;
//! [`reference::render`] is a Rust model of the two kernels, the oracle the
//! executors are tested against; [`tier2::Tier2`] runs the SPIR-V on the CPU;
//! `rdna4::Rdna4` (feature `rdna4`) records it for an RDNA4 GPU.
//!
//! Draw order matches `fresco_vulkan::HeadlessRenderer`: all rects, then all
//! paths, then filled paths ([`fill`]), then texture batches, then glyph
//! batches, each in list order.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod compose;
pub mod cost;
pub mod damage;
pub mod fill;
pub mod fuzz;
pub mod gpu;
#[cfg(feature = "rdna4")]
pub mod rdna4;
pub mod reference;
pub mod tier2;
pub mod workloads;

/// SPIR-V of the bin kernel (local size 64).
pub const BIN_SPV: &[u8] = include_bytes!("../shaders/bin.comp.spv");
/// SPIR-V of the raster kernel (local size 8x8).
pub const RASTER_SPV: &[u8] = include_bytes!("../shaders/raster.comp.spv");
/// SPIR-V of the shift kernel (local size 8x8): copies a rectangle of
/// words, for the GPU renderer's scroll ([`damage::plan`],
/// [`damage::move_header`]).
pub const SHIFT_SPV: &[u8] = include_bytes!("../shaders/shift.comp.spv");
/// The shift kernel's workgroup edge.
pub const SHIFT_LOCAL: u32 = 8;

/// Bindings (set 0).
pub mod binding {
    pub const FRAME: u32 = 0;
    pub const OPS: u32 = 1;
    pub const TEX: u32 = 2;
    pub const TEXELS: u32 = 3;
    pub const MASK: u32 = 4;
    pub const TARGET: u32 = 5;
    pub const LUT: u32 = 6;
    pub const COUNT: usize = 7;
}

pub const TILE: u32 = 16;
/// Largest target edge [`Frame::validate`] accepts.
pub const MAX_DIM: u32 = 16384;
/// Most ops per frame [`Frame::validate`] accepts (bounds the work).
pub const MAX_OPS: u32 = 1 << 16;
/// The widest texture edge the kernels sample (common.glsl); wider
/// textures sample as zero.
pub const MAX_TEX_DIM: u32 = 65536;
/// Most entries of the texture table a frame may declare.
pub const MAX_TEXTURES: u32 = 1 << 16;
pub const BIN_LOCAL: u32 = 64;
pub const RASTER_LOCAL: u32 = 8;

pub const KIND_RECT: u32 = 0;
pub const KIND_PATH: u32 = 1;
pub const KIND_TEXTURE: u32 = 2;
pub const KIND_GLYPH: u32 = 3;
/// A filled path ([`fill`]).
pub const KIND_FILL: u32 = 4;
/// Start an isolated layer (exact group opacity, fresco-scene-groups.md
/// §2.4): `p1[0]` is its opacity, `p3` the group's box.
pub const KIND_PUSH: u32 = 5;
/// Blend the newest layer over what was under it (`p3` as its PUSH).
pub const KIND_POP: u32 = 6;
/// Push an isolated layer with per-pixel opacity from a packed fill.
pub const KIND_PUSH_MASK: u32 = 8;
/// A glyph under a 2x2 turn (rotated text, [`GlyphRun::turn`]): `p0` is
/// where the glyph box's top-left corner lands and its size in texels, `p2`
/// the inverse turn (target offset to texels), `meta[2..4]` the glyph's
/// top-left texel in the atlas. Drawn bilinear over the glyph's own texels,
/// on its box grown by half a texel (raster.comp `glyph_xf`).
pub const KIND_GLYPH_XF: u32 = 7;
/// A textured quad under a 2x3 affine transform, UV sub-rect, opacity, and
/// optional clip ([`TextureXf`]): `p0` is `[e, f, w, h]`, `p1` is `uv_rect`
/// `[u0, v0, u1, v1]`, `p2` is the inverse of the 2x2 linear transform, `p3`
/// is the transformed 4-corner AABB intersected with clip, and `meta` is
/// `[KIND_TEXTURE_XF, tex_index, opacity.to_bits(), 0]`.
pub const KIND_TEXTURE_XF: u32 = 9;
/// A textured quad under a 3x3 planar homography, UV sub-rect, opacity, and
/// optional clip ([`TexturePersp`]): `p0` is `[m00, m01, m02, m20]` and `p1` is
/// `[m10, m11, m12, m21]` for the center-normalized inverse homography
/// `M = W(0.5, 0.5) * H^-1` (`m22` is stored in `meta[3]`), `p2` is `uv_rect`
/// `[u0, v0, u1, v1]`, `p3` is the padded projected 4-corner AABB intersected
/// with clip, and `meta` is `[KIND_TEXTURE_PERSP, tex_index, opacity.to_bits(), m22.to_bits()]`.
pub const KIND_TEXTURE_PERSP: u32 = 10;
/// How many layers the raster kernel keeps open at once (raster.comp's
/// `SAVE_LAYER` registers); pack draws isolated groups nested deeper with
/// multiplied alpha instead.
pub const ISOLATE_DEPTH: u32 = 4;

/// The default clear colour, linear RGB (encodes to `#0A808C`), the same as
/// `fresco_vulkan::HeadlessRenderer`.
pub const CLEAR_COLOR: [f32; 4] = [0.00304, 0.2158, 0.2603, 1.0];
/// The clear for a window surface: transparent, so compose shows what is
/// under the window wherever the window draws nothing.
pub const TRANSPARENT: [f32; 4] = [0.0; 4];

// ---------------------------------------------------------------------------
// Scene input (mirrors fresco-vulkan's node types)
// ---------------------------------------------------------------------------

/// A rounded rect: `fresco_vulkan::SceneNode`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rect {
    pub position: [f32; 2],
    pub size: [f32; 2],
    /// Linear RGB, straight alpha.
    pub color: [f32; 4],
    /// Corner radius in pixels, 0 = square.
    pub radius: f32,
}

/// A path segment, a rect rotated about its centre: `fresco_vulkan::PathNode`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Path {
    /// cx, cy, length, width.
    pub model: [f32; 4],
    /// Radians.
    pub angle: f32,
    pub color: [f32; 4],
}

/// Texture formats Fresco uploads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexFormat {
    /// `R8G8B8A8_SRGB`: filtered after decoding to linear.
    Rgba8Srgb,
    /// `R8_UNORM`: glyph coverage atlases.
    R8,
}

impl TexFormat {
    pub fn bytes_per_texel(self) -> usize {
        match self {
            TexFormat::Rgba8Srgb => 4,
            TexFormat::R8 => 1,
        }
    }
}

/// A texture slot's pixels.
#[derive(Clone, Debug)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    pub format: TexFormat,
    /// `width * height * bytes_per_texel`, rows packed.
    pub data: Vec<u8>,
}

/// Quads sampling one texture: `fresco_vulkan::TextureBatch`.
#[derive(Clone, Debug)]
pub struct TextureBatch {
    /// Index into [`Scene::textures`].
    pub texture: usize,
    /// x, y, w, h per quad.
    pub quads: Vec<[f32; 4]>,
}

/// A textured quad under a 2x3 affine transform, UV sub-rect, straight-alpha
/// opacity, and optional target-pixel clip ([`KIND_TEXTURE_XF`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextureXf {
    /// Index into [`Scene::textures`].
    pub texture: usize,
    /// `[a, b, c, d, e, f]` mapping `(lx, ly) ∈ [0, w] × [0, h]` to
    /// `(a*lx + c*ly + e, b*lx + d*ly + f)` in target pixels.
    pub transform: [f32; 6],
    pub w: f32,
    pub h: f32,
    /// Normalised `[u0, v0, u1, v1]` in `[0.0, 1.0]`, `u0 <= u1`, `v0 <= v1`.
    pub uv_rect: [f32; 4],
    /// Straight-alpha opacity multiplier in `[0.0, 1.0]`.
    pub opacity: f32,
    /// Optional target-pixel clip `[x0, y0, x1, y1)`.
    pub clip: Option<[f32; 4]>,
}

/// Bound on [`TextureXf`] window-space dimensions and translation after group
/// composition (`GroupParams` max scale 64 × wire `FILL_MAX_COORD` 32768).
pub const TEXTURE_XF_MAX_COORD: f32 = 64.0 * 32768.0;

/// Whether `xf` has valid, finite, invertible parameters for [`pack_texture_xf`].
pub fn texture_xf_ok(xf: &TextureXf) -> bool {
    let t = &xf.transform;
    if !t.iter().all(|v| v.is_finite())
        || !xf.w.is_finite()
        || !xf.h.is_finite()
        || !xf.uv_rect.iter().all(|v| v.is_finite())
        || !xf.opacity.is_finite()
        || xf.clip.is_some_and(|c| !c.iter().all(|v| v.is_finite()))
    {
        return false;
    }
    if !(xf.w > 0.0 && xf.w <= TEXTURE_XF_MAX_COORD && xf.h > 0.0 && xf.h <= TEXTURE_XF_MAX_COORD) {
        return false;
    }
    if t[..4].iter().any(|v| v.abs() > TURN_MAX)
        || t[4].abs() > TEXTURE_XF_MAX_COORD
        || t[5].abs() > TEXTURE_XF_MAX_COORD
    {
        return false;
    }
    let det = f64::from(t[0]) * f64::from(t[3]) - f64::from(t[1]) * f64::from(t[2]);
    if !det.is_finite() || det.abs() < f64::from(TURN_MIN_DET) {
        return false;
    }
    let [u0, v0, u1, v1] = xf.uv_rect;
    if u0 < 0.0 || v0 < 0.0 || u1 > 1.0 || v1 > 1.0 || u0 > u1 || v0 > v1 {
        return false;
    }
    (0.0..=1.0).contains(&xf.opacity)
}

/// Pack one [`TextureXf`] into a [`KIND_TEXTURE_XF`] kernel [`Op`].
/// Invalid, singular, zero-opacity, or wholly-clipped inputs pack to an
/// empty-box op that bins to zero tiles and draws nothing.
pub fn pack_texture_xf(xf: &TextureXf) -> Op {
    let empty = Op { meta: [KIND_TEXTURE_XF, xf.texture as u32, 0, 0], ..Default::default() };
    if !texture_xf_ok(xf) || xf.opacity == 0.0 {
        return empty;
    }
    let [a, b, c, d, e, f] = xf.transform;
    let det = f64::from(a) * f64::from(d) - f64::from(b) * f64::from(c);
    let inv = [
        (f64::from(d) / det) as f32,
        (-f64::from(c) / det) as f32,
        (-f64::from(b) / det) as f32,
        (f64::from(a) / det) as f32,
    ];
    let aligned = (b == 0.0 && c == 0.0) || (a == 0.0 && d == 0.0);
    let (pad_x, pad_y) = if aligned {
        (0.0, 0.0)
    } else {
        (
            0.5 * (inv[0] * inv[0] + inv[1] * inv[1]).sqrt(),
            0.5 * (inv[2] * inv[2] + inv[3] * inv[3]).sqrt(),
        )
    };
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (cx, cy) in [(-pad_x, -pad_y), (xf.w + pad_x, -pad_y), (-pad_x, xf.h + pad_y), (xf.w + pad_x, xf.h + pad_y)] {
        let px = a * cx + c * cy + e;
        let py = b * cx + d * cy + f;
        x0 = x0.min(px);
        y0 = y0.min(py);
        x1 = x1.max(px);
        y1 = y1.max(py);
    }
    let op = Op {
        p0: [e, f, xf.w, xf.h],
        p1: xf.uv_rect,
        p2: inv,
        p3: bbox(x0, y0, x1, y1),
        meta: [KIND_TEXTURE_XF, xf.texture as u32, xf.opacity.to_bits(), 0],
    };
    match xf.clip {
        Some(clip) => clip_op(&op, Some(clip)).unwrap_or(empty),
        None => op,
    }
}

/// A textured quad under a 3x3 planar homography, UV sub-rect, straight-alpha
/// opacity, and optional target-pixel clip ([`KIND_TEXTURE_PERSP`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TexturePersp {
    /// Index into [`Scene::textures`].
    pub texture: usize,
    /// Row-major forward 3x3 homography mapping `(qx, qy, 1)^T ∈ [0, 1]^2 × {1}`
    /// to homogeneous target-pixel coordinates `(X, Y, W)^T`, `(x, y) = (X/W, Y/W)`.
    pub homography: [f32; 9],
    /// Normalised `[u0, v0, u1, v1]` in `[0.0, 1.0]`, `u0 <= u1`, `v0 <= v1`.
    pub uv_rect: [f32; 4],
    /// Straight-alpha opacity multiplier in `[0.0, 1.0]`.
    pub opacity: f32,
    /// Optional target-pixel clip `[x0, y0, x1, y1)`.
    pub clip: Option<[f32; 4]>,
}

/// Bound on [`TexturePersp`] window-space projected coordinates after group
/// composition (`GroupParams` max scale 64 × wire `FILL_MAX_COORD` 32768).
pub const TEXTURE_PERSP_MAX_COORD: f32 = 64.0 * 32768.0;
/// Bound on projective row entries `h[6..9]`.
pub const TEXTURE_PERSP_MAX_PROJ: f32 = TURN_MAX;
/// Bound on homogeneous XY rows `h[0..6]` after group composition.
pub const TEXTURE_PERSP_MAX_HOMOG_XY: f32 = TEXTURE_PERSP_MAX_COORD * TEXTURE_PERSP_MAX_PROJ;
/// Smallest `|det_f64(H)|` accepted.
pub const TEXTURE_PERSP_MIN_DET: f64 = 1.0 / 4096.0;
/// Smallest homogeneous corner `W` accepted.
pub const TEXTURE_PERSP_W_MIN: f64 = 1e-3;

/// Whether `persp` has valid, finite, invertible, in-front-of-vanishing-plane
/// parameters for [`pack_texture_persp`].
pub fn texture_persp_ok(persp: &TexturePersp) -> bool {
    let h = &persp.homography;
    if !h.iter().all(|v| v.is_finite())
        || !persp.uv_rect.iter().all(|v| v.is_finite())
        || !persp.opacity.is_finite()
        || persp.clip.is_some_and(|c| !c.iter().all(|v| v.is_finite()))
    {
        return false;
    }
    if h[6..9].iter().any(|v| v.abs() > TEXTURE_PERSP_MAX_PROJ)
        || h[0..6].iter().any(|v| v.abs() > TEXTURE_PERSP_MAX_HOMOG_XY)
    {
        return false;
    }
    let m = h.map(f64::from);
    let det = m[0] * (m[4] * m[8] - m[5] * m[7])
        - m[1] * (m[3] * m[8] - m[5] * m[6])
        + m[2] * (m[3] * m[7] - m[4] * m[6]);
    if !det.is_finite() || det.abs() < TEXTURE_PERSP_MIN_DET {
        return false;
    }
    let max_coord = f64::from(TEXTURE_PERSP_MAX_COORD);
    let (mut min_x, mut min_y, mut max_x, mut max_y) =
        (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (qx, qy) in [(0.0f64, 0.0f64), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let w = m[6] * qx + m[7] * qy + m[8];
        if !w.is_finite() || w < TEXTURE_PERSP_W_MIN {
            return false;
        }
        let px = (m[0] * qx + m[1] * qy + m[2]) / w;
        let py = (m[3] * qx + m[4] * qy + m[5]) / w;
        if !px.is_finite() || !py.is_finite() || px.abs() > max_coord || py.abs() > max_coord {
            return false;
        }
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    if !(max_x > min_x && max_y > min_y) {
        return false;
    }
    let [u0, v0, u1, v1] = persp.uv_rect;
    if u0 < 0.0 || v0 < 0.0 || u1 > 1.0 || v1 > 1.0 || u0 > u1 || v0 > v1 {
        return false;
    }
    if !(0.0..=1.0).contains(&persp.opacity) {
        return false;
    }
    if let Some(c) = persp.clip {
        if c[0] > c[2] || c[1] > c[3] {
            return false;
        }
    }
    true
}

/// Pack one [`TexturePersp`] into a [`KIND_TEXTURE_PERSP`] kernel [`Op`].
/// Invalid, singular, vanishing-plane, zero-opacity, or wholly-clipped inputs
/// pack to an empty-box op that bins to zero tiles and draws nothing.
pub fn pack_texture_persp(persp: &TexturePersp) -> Op {
    let empty = Op { meta: [KIND_TEXTURE_PERSP, persp.texture as u32, 0, 0], ..Default::default() };
    if !texture_persp_ok(persp) || persp.opacity == 0.0 {
        return empty;
    }
    let h = persp.homography.map(f64::from);
    let det = h[0] * (h[4] * h[8] - h[5] * h[7])
        - h[1] * (h[3] * h[8] - h[5] * h[6])
        + h[2] * (h[3] * h[7] - h[4] * h[6]);
    // Center-normalized inverse M = W(0.5, 0.5) * adj(H) / det(H):
    // guarantees w'(center) == 1.0 > 0, and exact [m20, m21, m22] = [0, 0, 1] for pure affine H.
    let w_center = 0.5 * h[6] + 0.5 * h[7] + h[8];
    let scale = w_center / det;
    let adj = [
        h[4] * h[8] - h[5] * h[7], h[2] * h[7] - h[1] * h[8], h[1] * h[5] - h[2] * h[4],
        h[5] * h[6] - h[3] * h[8], h[0] * h[8] - h[2] * h[6], h[2] * h[3] - h[0] * h[5],
        h[3] * h[7] - h[4] * h[6], h[1] * h[6] - h[0] * h[7], h[0] * h[4] - h[1] * h[3],
    ];
    let inv = adj.map(|v| (v * scale) as f32);
    if !inv.iter().all(|v| v.is_finite()) {
        return empty;
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) =
        (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (qx, qy) in [(0.0f64, 0.0f64), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let w = h[6] * qx + h[7] * qy + h[8];
        let px = (h[0] * qx + h[1] * qy + h[2]) / w;
        let py = (h[3] * qx + h[4] * qy + h[5]) / w;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    // Axis-aligned affine quads need no extra AA margin (floor/ceil already covers all
    // pixels with dx_px > -0.5); rotated/projective quads pad by 1 px for edge AA.
    let aligned = persp.homography[6] == 0.0
        && persp.homography[7] == 0.0
        && ((persp.homography[1] == 0.0 && persp.homography[3] == 0.0)
            || (persp.homography[0] == 0.0 && persp.homography[4] == 0.0));
    let pad = if aligned { 0.0 } else { 1.0 };
    let op = Op {
        p0: [inv[0], inv[1], inv[2], inv[6]],
        p1: [inv[3], inv[4], inv[5], inv[7]],
        p2: persp.uv_rect,
        p3: bbox(
            (min_x - pad) as f32,
            (min_y - pad) as f32,
            (max_x + pad) as f32,
            (max_y + pad) as f32,
        ),
        meta: [KIND_TEXTURE_PERSP, persp.texture as u32, persp.opacity.to_bits(), inv[8].to_bits()],
    };
    match persp.clip {
        Some(clip) => clip_op(&op, Some(clip)).unwrap_or(empty),
        None => op,
    }
}

/// One glyph of a run: `fresco_vulkan::GlyphInstance`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Glyph {
    pub d_offset: [f32; 2],
    /// u, v, w, h in atlas pixels.
    pub atlas_uv: [f32; 4],
    pub bearing: [f32; 2],
}

/// A shaped text run: `fresco_vulkan::GlyphRunNode` with its glyphs.
#[derive(Clone, Debug, Default)]
pub struct GlyphRun {
    pub origin: [f32; 2],
    pub color: [f32; 4],
    pub glyphs: Vec<Glyph>,
    /// The run turned about `origin` by `[a, b, c, d]`: a point `(x, y)`
    /// of the upright run (relative to `origin`) lands at
    /// `origin + (a x + c y, b x + d y)`. `None` (or the identity) draws
    /// it upright, as before; one that is not [`turn_ok`] draws nothing.
    pub turn: Option<[f32; 4]>,
}

/// Bound on a turn's entries (a turn may scale as well as rotate, but
/// glyphs are bitmaps at the size they were shaped: turn, do not scale).
pub const TURN_MAX: f32 = 64.0;
/// Smallest |determinant| a turn may have (it must be invertible).
pub const TURN_MIN_DET: f32 = 1.0 / 4096.0;

/// A turn [`Frame::pack`] draws: finite, entries within [`TURN_MAX`],
/// |det| at least [`TURN_MIN_DET`].
pub fn turn_ok(t: &[f32; 4]) -> bool {
    let det = t[0] * t[3] - t[1] * t[2];
    t.iter().all(|v| v.is_finite() && v.abs() <= TURN_MAX) && det.abs() >= TURN_MIN_DET
}

/// Runs sharing one atlas: `fresco_vulkan::GlyphRunBatch`.
#[derive(Clone, Debug)]
pub struct GlyphBatch {
    /// Index into [`Scene::textures`] (an [`TexFormat::R8`] atlas).
    pub atlas: usize,
    pub runs: Vec<GlyphRun>,
}

/// A node of a [`Scene`], as pack reports one it did not draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Node {
    /// Index into [`Scene::rects`].
    Rect(usize),
    /// Index into [`Scene::paths`].
    Path(usize),
    /// Index into [`Scene::fills`].
    Fill(usize),
    /// Batch and quad of [`Scene::texture_batches`].
    Quad(usize, usize),
    /// Index into the `texture_xfs` slice passed to
    /// [`Frame::pack_cached_with_texture_xfs`] /
    /// [`Frame::pack_ordered_with_texture_xfs`].
    TextureXf(usize),
    /// Index into the `texture_persps` slice passed to
    /// [`Frame::pack_cached_with_textures`] /
    /// [`Frame::pack_ordered_with_textures`].
    TexturePersp(usize),
    /// Batch and run of [`Scene::glyph_batches`].
    Run(usize, usize),
    /// In [`Frame::pack_ordered`]'s order only: start an isolated group
    /// whose opacity has these `f32` bits ([`KIND_PUSH`]); what follows up
    /// to its [`Node::Pop`] is drawn into a layer, then blended at that
    /// opacity (fresco-scene-groups.md §2.4, `ISOLATE`).
    Push(u32),
    /// Begin an isolated group with alpha from this scene fill.
    PushMask(usize),
    /// Ends the newest [`Node::Push`].
    Pop,
}

/// Everything one frame draws.
#[derive(Clone, Debug, Default)]
pub struct Scene {
    pub rects: Vec<Rect>,
    pub paths: Vec<Path>,
    /// Filled paths, drawn after `paths`.
    pub fills: Vec<fill::Fill>,
    pub textures: Vec<Texture>,
    pub texture_batches: Vec<TextureBatch>,
    pub glyph_batches: Vec<GlyphBatch>,
}

// ---------------------------------------------------------------------------
// Packed frame (the kernels' buffers)
// ---------------------------------------------------------------------------

/// One op as the kernels see it (80 bytes, std430).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Op {
    pub p0: [f32; 4],
    pub p1: [f32; 4],
    pub p2: [f32; 4],
    /// Bounding box x0, y0, x1, y1 in whole pixels (exclusive end).
    pub p3: [f32; 4],
    /// kind, texture index, 0, 0.
    pub meta: [u32; 4],
}

/// The frame header (binding 0).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub tiles_x: u32,
    pub tiles_y: u32,
    pub op_count: u32,
    pub wpt: u32,
    /// Entries of the texture table the kernels may read.
    pub tex_count: u32,
    /// Words of `texels` the kernels may read.
    pub texel_words: u32,
    pub _pad: [u32; 3],
    pub clear: [f32; 4],
}

impl Header {
    /// Workgroups for the bin dispatch.
    pub fn bin_groups(&self) -> [u32; 3] {
        [self.op_count.div_ceil(BIN_LOCAL).max(1), 1, 1]
    }

    /// Workgroups for the raster dispatch.
    pub fn raster_groups(&self) -> [u32; 3] {
        [self.width.div_ceil(RASTER_LOCAL), self.height.div_ceil(RASTER_LOCAL), 1]
    }
}

/// The packed inputs of one frame. The mask and target are the executor's.
#[derive(Clone, Debug)]
pub struct Frame {
    pub header: Header,
    pub ops: Vec<Op>,
    /// Per texture: first word in `texels`, width, height, format.
    pub tex: Vec<[u32; 4]>,
    pub texels: Vec<u32>,
    pub lut: Vec<f32>,
}

/// sRGB transfer, decode one channel.
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// The LUT binding: 256 decode values, then 255 encode thresholds (+1 pad):
/// a linear value `v` encodes to the largest `b` with `v >= enc[b - 1]`,
/// which is exactly `round(encode(v) * 255)`.
pub fn lut() -> Vec<f32> {
    static LUT: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut l = Vec::with_capacity(512);
        for b in 0..256 {
            l.push(srgb_to_linear(b as f32 / 255.0));
        }
        for b in 0..255 {
            l.push(srgb_to_linear((b as f32 + 0.5) / 255.0));
        }
        l.push(f32::INFINITY);
        l
    })
    .clone()
}

fn bbox(x0: f32, y0: f32, x1: f32, y1: f32) -> [f32; 4] {
    [x0.floor(), y0.floor(), x1.ceil(), y1.ceil()]
}

/// Bring `ops` (packed from `scene`, `fill_nodes` naming the fills drawn)
/// within [`MAX_OPS`]: drop the ops off the target, then every node from
/// the one holding op `MAX_OPS` on, whole, reporting those as `OP_BUDGET`.
/// Frames within the cap never come here, so they pack as before.
fn budget(scene: &Scene, texture_xfs: &[TextureXf], texture_persps: &[TexturePersp], fill_nodes: &[usize], ops: &mut Vec<Op>, width: u32, height: u32, dropped: &mut Vec<(Node, u8)>) {
    // The node of each op, in pack order.
    let mut owner = Vec::with_capacity(ops.len());
    owner.extend((0..scene.rects.len()).map(Node::Rect));
    owner.extend((0..scene.paths.len()).map(Node::Path));
    owner.extend(fill_nodes.iter().map(|&k| Node::Fill(k)));
    for (b, t) in scene.texture_batches.iter().enumerate() {
        owner.extend((0..t.quads.len()).map(|q| Node::Quad(b, q)));
    }
    owner.extend((0..texture_xfs.len()).map(Node::TextureXf));
    owner.extend((0..texture_persps.len()).map(Node::TexturePersp));
    for (b, g) in scene.glyph_batches.iter().enumerate() {
        for (r, run) in g.runs.iter().enumerate() {
            owner.extend(std::iter::repeat_n(Node::Run(b, r), run.glyphs.len()));
        }
    }
    debug_assert_eq!(owner.len(), ops.len());
    let owned: Vec<(Op, Node)> = ops.iter().copied().zip(owner).collect();
    budget_owned(owned, ops, width, height, dropped);
}

/// [`budget`] for ops that already know their node, in paint order.
fn budget_owned(owned: Vec<(Op, Node)>, ops: &mut Vec<Op>, width: u32, height: u32, dropped: &mut Vec<(Node, u8)>) {
    // Culled: no pixel centre of the target inside its box (raster
    // clips every op to p3, so these draw nothing).
    let (w, h) = (width as f32, height as f32);
    let on = |o: &Op| {
        let [x0, y0, x1, y1] = o.p3;
        x0 < w && y0 < h && x1 > 0.0 && y1 > 0.0 && x1 > x0 && y1 > y0
    };
    let kept: Vec<(Op, Node)> = owned.into_iter().filter(|(o, _)| on(o)).collect();
    ops.clear();
    let cap = MAX_OPS as usize;
    if kept.len() <= cap {
        ops.extend(kept.into_iter().map(|(o, _)| o));
        return;
    }
    // The node that crosses the cap goes whole, with all after it.
    let first = kept[cap].1;
    let cut = kept[..cap].iter().position(|(_, n)| *n == first).unwrap_or(cap);
    ops.extend(kept[..cut].iter().map(|(o, _)| *o));
    let mut last = None;
    for (_, n) in &kept[cut..] {
        // A group's PUSH or POP is not a node a client sent; the kernel
        // closes a layer left open by the cut.
        if matches!(n, Node::Push(_) | Node::PushMask(_) | Node::Pop) {
            continue;
        }
        if last != Some(*n) {
            dropped.push((*n, fill::drop::OP_BUDGET));
            last = Some(*n);
        }
    }
}
/// An element in paint order, with the clip it is drawn under.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    pub item: Node,
    /// Target pixels `[x0, y0, x1, y1)`; `None`: unclipped.
    pub clip: Option<[f32; 4]>,
}

/// The raster kernel tests each pixel against its op's box (`p3`, f1b66f3),
/// so a clip narrows the box (fresco-scene-groups.md §3 step 4). Were it
/// false, a clip would only cull ops wholly outside it.
pub const CLIP_IN_RASTER: bool = true;

/// `op` under `clip`: `None` when wholly outside it.
fn clip_op(op: &Op, clip: Option<[f32; 4]>) -> Option<Op> {
    let Some(c) = clip else { return Some(*op) };
    let c = bbox(c[0], c[1], c[2], c[3]);
    let b = op.p3;
    let i = [b[0].max(c[0]), b[1].max(c[1]), b[2].min(c[2]), b[3].min(c[3])];
    if i[0] >= i[2] || i[1] >= i[3] {
        return None;
    }
    let mut o = *op;
    if CLIP_IN_RASTER {
        o.p3 = i;
    }
    Some(o)
}

/// A scene's ops, by kind and by element.
struct KindOps {
    rects: Vec<Op>,
    paths: Vec<Op>,
    /// `None`: culled or dropped.
    fills: Vec<Option<Op>>,
    /// Per texture batch, per quad.
    quads: Vec<Vec<Op>>,
    /// Per [`TextureXf`].
    texture_xfs: Vec<Op>,
    /// Per [`TexturePersp`].
    texture_persps: Vec<Op>,
    /// Per glyph batch, per run, per glyph.
    runs: Vec<Vec<Vec<Op>>>,
}

#[allow(clippy::type_complexity)]
fn kind_ops(
    scene: &Scene,
    texture_xfs: &[TextureXf],
    texture_persps: &[TexturePersp],
    width: u32,
    height: u32,
    mut cache: Option<&mut fill::FillCache>,
) -> (KindOps, Vec<[u32; 4]>, Vec<u32>, Vec<(Node, u8)>) {
    let mut dropped = Vec::new();
    let mut rects = Vec::with_capacity(scene.rects.len());
    for r in &scene.rects {
        let [x, y] = r.position;
        let [w, h] = r.size;
        rects.push(Op {
            p0: [x, y, w, h],
            p1: r.color,
            p2: [r.radius, 0.0, 0.0, 0.0],
            p3: bbox(x, y, x + w, y + h),
            meta: [KIND_RECT, 0, 0, 0],
        });
    }
    let mut paths = Vec::with_capacity(scene.paths.len());
    for p in &scene.paths {
        let [cx, cy, len, wid] = p.model;
        let (s, c) = p.angle.sin_cos();
        let ex = (c * len).abs() * 0.5 + (s * wid).abs() * 0.5;
        let ey = (s * len).abs() * 0.5 + (c * wid).abs() * 0.5;
        paths.push(Op {
            p0: p.model,
            p1: p.color,
            p2: [c, s, 0.0, 0.0],
            p3: bbox(cx - ex, cy - ey, cx + ex, cy + ey),
            meta: [KIND_PATH, 0, 0, 0],
        });
    }
    let mut tex = Vec::with_capacity(scene.textures.len());
    let mut texels: Vec<u32> = Vec::new();
    for t in &scene.textures {
        let n = (t.width * t.height) as usize;
        assert_eq!(t.data.len(), n * t.format.bytes_per_texel(), "texture size");
        tex.push([texels.len() as u32, t.width, t.height, (t.format == TexFormat::R8) as u32]);
        match t.format {
            TexFormat::Rgba8Srgb => texels.extend(t.data.chunks_exact(4).map(|c| {
                u32::from_le_bytes([c[0], c[1], c[2], c[3]])
            })),
            TexFormat::R8 => texels.extend(t.data.chunks(4).map(|c| {
                let mut b = [0u8; 4];
                b[..c.len()].copy_from_slice(c);
                u32::from_le_bytes(b)
            })),
        }
    }
    // Filled paths: each one's tiled block in `texels` (see `fill`).
    let mut fills = Vec::with_capacity(scene.fills.len());
    let (mut lines_total, mut indices_total, mut words_total) = (0usize, 0usize, 0usize);
    if let Some(c) = cache.as_deref_mut() {
        c.begin();
    }
    for (k, fl) in scene.fills.iter().enumerate() {
        // Past the block budget, later fills are not even prepared: their
        // blocks would only be thrown away (and kept in the cache).
        if words_total >= fill::MAX_FRAME_BLOCK_WORDS {
            dropped.push((Node::Fill(k), fill::drop::FRAME_BUDGET));
            fills.push(None);
            continue;
        }
        let r = match cache.as_deref_mut() {
            Some(c) => c.get(fl, width, height),
            None => std::sync::Arc::new(fill::prepare(fl, width, height)),
        };
        let p = match &*r {
            Ok(p) => p,
            Err(fill::CULLED) => {
                fills.push(None);
                continue;
            }
            Err(why) => {
                dropped.push((Node::Fill(k), *why));
                fills.push(None);
                continue;
            }
        };
        if lines_total + p.lines > fill::MAX_FRAME_SEGMENTS
            || indices_total + p.indices > fill::MAX_FRAME_INDICES
            || words_total + p.block.len() > fill::MAX_FRAME_BLOCK_WORDS
        {
            dropped.push((Node::Fill(k), fill::drop::FRAME_BUDGET));
            fills.push(None);
            continue;
        }
        lines_total += p.lines;
        indices_total += p.indices;
        words_total += p.block.len();
        let base = texels.len();
        fills.push(Some(Op {
            p0: p.clip,
            p1: fl.color,
            p2: [0.0; 4],
            p3: p.bbox,
            meta: [KIND_FILL, base as u32, 0, 0],
        }));
        texels.extend_from_slice(&p.block);
        fill::rebase(&mut texels[base..], base as u32);
    }
    if texels.is_empty() {
        texels.push(0); // a binding may not be empty
    }
    let quads = scene.texture_batches.iter().map(|b| {
        b.quads.iter().map(|q| {
            let [x, y, w, h] = *q;
            Op {
                p0: *q,
                p3: bbox(x, y, x + w, y + h),
                meta: [KIND_TEXTURE, b.texture as u32, 0, 0],
                ..Default::default()
            }
        }).collect()
    }).collect();
    let texture_xf_ops = texture_xfs.iter().map(pack_texture_xf).collect();
    let texture_persp_ops = texture_persps.iter().map(pack_texture_persp).collect();
    let runs = scene.glyph_batches.iter().map(|b| {
        let t = &scene.textures[b.atlas];
        let (aw, ah) = (t.width as f32, t.height as f32);
        b.runs.iter().map(|run| {
            match run.turn {
                None | Some([1.0, 0.0, 0.0, 1.0]) => {}
                Some(m) => return turned_glyphs(run, m, b.atlas as u32),
            }
            run.glyphs.iter().map(|g| {
                // As op_glyph_run: bearing_y is baseline-to-top.
                let x = run.origin[0] + g.d_offset[0] + g.bearing[0];
                let y = run.origin[1] + g.d_offset[1] - g.bearing[1];
                let [u, v, w, h] = g.atlas_uv;
                Op {
                    p0: [x, y, w, h],
                    p1: run.color,
                    p2: [u / aw, v / ah, (u + w) / aw, (v + h) / ah],
                    p3: bbox(x, y, x + w, y + h),
                    meta: [KIND_GLYPH, b.atlas as u32, 0, 0],
                }
            }).collect()
        }).collect()
    }).collect();
    (KindOps { rects, paths, fills, quads, texture_xfs: texture_xf_ops, texture_persps: texture_persp_ops, runs }, tex, texels, dropped)
}

/// The ops of a run under turn `m` ([`KIND_GLYPH_XF`], one per glyph);
/// when `m` is not [`turn_ok`], ops with an empty box (they draw nothing).
fn turned_glyphs(run: &GlyphRun, m: [f32; 4], atlas: u32) -> Vec<Op> {
    if !turn_ok(&m) {
        let none = Op { meta: [KIND_GLYPH_XF, atlas, 0, 0], ..Default::default() };
        return vec![none; run.glyphs.len()];
    }
    let [a, b, c, d] = m;
    let det = a * d - b * c;
    let inv = [d / det, -c / det, -b / det, a / det];
    let at = |x: f32, y: f32| [run.origin[0] + a * x + c * y, run.origin[1] + b * x + d * y];
    run.glyphs.iter().map(|g| {
        // The upright box's top-left, relative to the origin (as
        // op_glyph_run: bearing_y is baseline-to-top).
        let lx = g.d_offset[0] + g.bearing[0];
        let ly = g.d_offset[1] - g.bearing[1];
        let [u, v, w, h] = g.atlas_uv;
        let p = at(lx, ly);
        // The box grown by half a texel, where its edges fade.
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (cx, cy) in [(-0.5, -0.5), (w + 0.5, -0.5), (-0.5, h + 0.5), (w + 0.5, h + 0.5)] {
            let q = at(lx + cx, ly + cy);
            x0 = x0.min(q[0]);
            y0 = y0.min(q[1]);
            x1 = x1.max(q[0]);
            y1 = y1.max(q[1]);
        }
        Op {
            p0: [p[0], p[1], w, h],
            p1: run.color,
            p2: inv,
            p3: bbox(x0, y0, x1, y1),
            meta: [KIND_GLYPH_XF, atlas, u.max(0.0) as u32, v.max(0.0) as u32],
        }
    }).collect()
}

fn finish(mut ops: Vec<Op>, mut tex: Vec<[u32; 4]>, texels: Vec<u32>, tex_count: usize, width: u32, height: u32, pitch: u32) -> Frame {
    if tex.is_empty() {
        tex.push([0; 4]);
    }
    let tiles_x = width.div_ceil(TILE);
    let tiles_y = height.div_ceil(TILE);
    let header = Header {
        width,
        height,
        pitch,
        tiles_x,
        tiles_y,
        op_count: ops.len() as u32,
        wpt: (ops.len() as u32).div_ceil(32),
        tex_count: tex_count as u32,
        texel_words: texels.len() as u32,
        _pad: [0; 3],
        clear: CLEAR_COLOR,
    };
    if ops.is_empty() {
        ops.push(Op::default()); // a binding may not be empty
    }
    Frame { header, ops, tex, texels, lut: lut() }
}

impl Frame {
    /// Pack `scene` for a `width` x `height` target with `pitch` pixels per
    /// line.
    pub fn pack(scene: &Scene, width: u32, height: u32, pitch: u32) -> Frame {
        Self::pack_report(scene, width, height, pitch).0
    }

    /// [`Frame::pack`], and the nodes it did not draw, with a `fill::drop`
    /// reason: the fills it could not tile, then, when the frame passes
    /// [`MAX_OPS`] ops after culling, every node in paint order from the
    /// one that crosses it on (`OP_BUDGET`). A node that is off the target
    /// (culled) is not listed.
    pub fn pack_report(scene: &Scene, width: u32, height: u32, pitch: u32) -> (Frame, Vec<(Node, u8)>) {
        Self::pack_cached(scene, width, height, pitch, None)
    }

    /// [`Frame::pack_report`], taking fills that did not change since an
    /// earlier pack from `cache` (the frame is the same either way).
    pub fn pack_cached(
        scene: &Scene,
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        Self::pack_cached_with_texture_xfs(scene, &[], width, height, pitch, cache)
    }

    /// [`Frame::pack_cached`], also packing `texture_xfs` (`KIND_TEXTURE_XF`)
    /// after `scene.texture_batches` and before `scene.glyph_batches`.
    pub fn pack_cached_with_texture_xfs(
        scene: &Scene,
        texture_xfs: &[TextureXf],
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        Self::pack_cached_with_textures(scene, texture_xfs, &[], width, height, pitch, cache)
    }

    /// [`Frame::pack_cached`], also packing `texture_xfs` (`KIND_TEXTURE_XF`)
    /// and `texture_persps` (`KIND_TEXTURE_PERSP`) after `scene.texture_batches`
    /// and before `scene.glyph_batches`.
    pub fn pack_cached_with_textures(
        scene: &Scene,
        texture_xfs: &[TextureXf],
        texture_persps: &[TexturePersp],
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        assert!(pitch >= width);
        let (k, tex, texels, mut dropped) = kind_ops(scene, texture_xfs, texture_persps, width, height, cache);
        let fill_nodes: Vec<usize> = (0..k.fills.len()).filter(|&i| k.fills[i].is_some()).collect();
        // Draw order by kind: rects, paths, fills, textures, texture_xfs, texture_persps, glyphs.
        let mut ops = k.rects;
        ops.extend(k.paths);
        ops.extend(k.fills.into_iter().flatten());
        ops.extend(k.quads.into_iter().flatten());
        ops.extend(k.texture_xfs);
        ops.extend(k.texture_persps);
        ops.extend(k.runs.into_iter().flatten().flatten());
        if ops.len() > MAX_OPS as usize {
            budget(scene, texture_xfs, texture_persps, &fill_nodes, &mut ops, width, height, &mut dropped);
        }
        (finish(ops, tex, texels, scene.textures.len(), width, height, pitch), dropped)
    }

    /// Pack `scene` drawing its elements in the order `order` names them,
    /// kinds interleaved (fresco-scene-groups.md §3). An element not named
    /// is not drawn. Each element may carry a clip (target pixels,
    /// `[x0, y0, x1, y1)`): its ops' boxes are narrowed to it, and an op
    /// wholly outside it is culled. A fill's own clip is
    /// `fill::Fill::clip`; set it there too.
    ///
    /// Returns the frame and the nodes not drawn, as [`Frame::pack_report`]
    /// does: fills that could not be tiled, and past [`MAX_OPS`] ops (after
    /// culling) every node in paint order from the one that crosses it on.
    pub fn pack_ordered(
        scene: &Scene,
        order: &[Placed],
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        Self::pack_ordered_with_texture_xfs(scene, &[], order, width, height, pitch, cache)
    }

    /// [`Frame::pack_ordered`], also supplying `texture_xfs` referenced by
    /// [`Node::TextureXf`] entries in `order`.
    pub fn pack_ordered_with_texture_xfs(
        scene: &Scene,
        texture_xfs: &[TextureXf],
        order: &[Placed],
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        Self::pack_ordered_with_textures(scene, texture_xfs, &[], order, width, height, pitch, cache)
    }

    /// [`Frame::pack_ordered`], also supplying `texture_xfs` and `texture_persps`
    /// referenced by [`Node::TextureXf`] and [`Node::TexturePersp`] entries in `order`.
    #[allow(clippy::too_many_arguments)]
    pub fn pack_ordered_with_textures(
        scene: &Scene,
        texture_xfs: &[TextureXf],
        texture_persps: &[TexturePersp],
        order: &[Placed],
        width: u32,
        height: u32,
        pitch: u32,
        cache: Option<&mut fill::FillCache>,
    ) -> (Frame, Vec<(Node, u8)>) {
        assert!(pitch >= width);
        let (k, tex, texels, fill_drops) = kind_ops(scene, texture_xfs, texture_persps, width, height, cache);
        // Fills not drawn are reported in paint order, once each.
        let mut dropped = Vec::new();
        let mut owned: Vec<(Op, Node)> = Vec::new();
        // Where each open group's PUSH sits in `owned`.
        let mut open: Vec<usize> = Vec::new();
        // Close the newest group: its PUSH and POP get the box of what it
        // drew (so both bin to the same tiles); a group that drew nothing
        // leaves no ops.
        let close = |owned: &mut Vec<(Op, Node)>, at: usize| {
            let b = owned[at + 1..].iter().map(|(o, _)| o.p3).filter(|b| b[0] < b[2] && b[1] < b[3]).reduce(|a, b| {
                [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
            });
            match b {
                None => owned.truncate(at),
                Some(b) => {
                    owned[at].0.p3 = b;
                    owned.push((Op { p3: b, meta: [KIND_POP, 0, 0, 0], ..Op::default() }, Node::Pop));
                }
            }
        };
        for pl in order {
            match pl.item {
                Node::PushMask(i) => {
                    open.push(owned.len());
                    // A missing or over-budget mask contributes zero coverage.
                    let mut op = Op { meta: [KIND_PUSH, 0, 0, 0], ..Op::default() };
                    if let Some(Some(fill)) = k.fills.get(i) {
                        op = *fill;
                        op.meta[0] = KIND_PUSH_MASK;
                    } else if let Some(reason) = fill_drops.iter().find(|d| d.0 == Node::Fill(i)) {
                        dropped.push(*reason);
                    }
                    owned.push((op, pl.item));
                    continue;
                }
                Node::Push(bits) => {
                    open.push(owned.len());
                    let o = Op { p1: [f32::from_bits(bits), 0.0, 0.0, 0.0], meta: [KIND_PUSH, 0, 0, 0], ..Op::default() };
                    owned.push((o, pl.item));
                    continue;
                }
                Node::Pop => {
                    if let Some(at) = open.pop() {
                        close(&mut owned, at);
                    }
                    continue;
                }
                _ => {}
            }
            let slice: &[Op] = match pl.item {
                Node::Rect(i) => k.rects.get(i..=i).unwrap_or(&[]),
                Node::Path(i) => k.paths.get(i..=i).unwrap_or(&[]),
                Node::Fill(i) => match k.fills.get(i) {
                    Some(Some(op)) => std::slice::from_ref(op),
                    _ => {
                        if let Some(d) = fill_drops.iter().find(|d| d.0 == Node::Fill(i)) {
                            dropped.push(*d);
                        }
                        &[]
                    }
                },
                Node::Quad(b, q) => k.quads.get(b).and_then(|v| v.get(q..=q)).unwrap_or(&[]),
                Node::TextureXf(i) => k.texture_xfs.get(i..=i).unwrap_or(&[]),
                Node::TexturePersp(i) => k.texture_persps.get(i..=i).unwrap_or(&[]),
                Node::Run(b, r) => k.runs.get(b).and_then(|v| v.get(r)).map(|v| v.as_slice()).unwrap_or(&[]),
                Node::Push(_) | Node::PushMask(_) | Node::Pop => unreachable!(),
            };
            owned.extend(slice.iter().filter_map(|op| clip_op(op, pl.clip)).map(|op| (op, pl.item)));
        }
        while let Some(at) = open.pop() {
            close(&mut owned, at);
        }
        let mut ops: Vec<Op>;
        if owned.len() > MAX_OPS as usize {
            ops = Vec::new();
            budget_owned(owned, &mut ops, width, height, &mut dropped);
        } else {
            ops = owned.into_iter().map(|(o, _)| o).collect();
        }
        (finish(ops, tex, texels, scene.textures.len(), width, height, pitch), dropped)
    }
}

/// Checked mask-buffer word count (`max(tiles_x * tiles_y * wpt, 1)`).
pub(crate) fn checked_mask_words(tiles_x: u32, tiles_y: u32, wpt: u32) -> Option<usize> {
    let tiles = u64::from(tiles_x).checked_mul(u64::from(tiles_y))?;
    let words = tiles.checked_mul(u64::from(wpt))?;
    usize::try_from(words.max(1)).ok()
}

/// Checked target-buffer word count (`pitch * height`).
pub(crate) fn checked_target_words(pitch: u32, height: u32) -> Option<usize> {
    let words = u64::from(pitch).checked_mul(u64::from(height))?;
    usize::try_from(words).ok()
}

/// Zero-allocation header validator matching [`Frame::validate`].
pub(crate) fn valid_frame_header(
    h: &Header,
    target_words: usize,
    ops_len: usize,
    tex_len: usize,
    texels_len: usize,
    lut_len: usize,
) -> Result<(), &'static str> {
    if h.width == 0 || h.height == 0 || h.width > MAX_DIM || h.height > MAX_DIM {
        return Err("size out of range");
    }
    if h.pitch < h.width
        || checked_target_words(h.pitch, h.height).is_none_or(|n| n > target_words)
    {
        return Err("pitch or target too small");
    }
    if h.tiles_x != h.width.div_ceil(TILE) || h.tiles_y != h.height.div_ceil(TILE) {
        return Err("tile grid does not match the size");
    }
    if h.op_count > MAX_OPS
        || h.op_count as usize > ops_len
        || h.wpt != h.op_count.div_ceil(32)
    {
        return Err("op count");
    }
    if checked_mask_words(h.tiles_x, h.tiles_y, h.wpt).is_none() {
        return Err("mask buffer overflow");
    }
    if h.tex_count > MAX_TEXTURES
        || h.tex_count as usize > tex_len
        || h.texel_words as usize > texels_len
    {
        return Err("texture table or texels past their buffers");
    }
    if lut_len != 512 {
        return Err("lut");
    }
    Ok(())
}

impl Frame {
    /// Check the header against the buffers, as the broker must before it
    /// submits a frame it did not pack itself (threat model §2.5.1, F2/F3):
    /// derived fields consistent, every count within its buffer, the target
    /// within `target_words`, and the work bounded. The kernels then need
    /// only the per-element checks they make on data-derived indices.
    pub fn validate(&self, target_words: usize) -> Result<(), String> {
        valid_frame_header(
            &self.header,
            target_words,
            self.ops.len(),
            self.tex.len(),
            self.texels.len(),
            self.lut.len(),
        )
        .map_err(|m| format!("frame header: {m}"))
    }

    /// Words in the tile-mask buffer (at least 1).
    pub fn mask_words(&self) -> usize {
        checked_mask_words(self.header.tiles_x, self.header.tiles_y, self.header.wpt)
            .unwrap_or(1)
    }

    /// Words in the target buffer.
    pub fn target_words(&self) -> usize {
        checked_target_words(self.header.pitch, self.header.height).unwrap_or(0)
    }

    /// Workgroups for the bin dispatch.
    pub fn bin_groups(&self) -> [u32; 3] {
        self.header.bin_groups()
    }

    /// Workgroups for the raster dispatch.
    pub fn raster_groups(&self) -> [u32; 3] {
        self.header.raster_groups()
    }

    /// The buffers by binding as bytes, with a zeroed mask and target.
    pub fn buffers(&self) -> Vec<Vec<u8>> {
        let mut b = vec![Vec::new(); binding::COUNT];
        b[binding::FRAME as usize] = bytes_of(std::slice::from_ref(&self.header));
        b[binding::OPS as usize] = bytes_of(&self.ops);
        b[binding::TEX as usize] = bytes_of(&self.tex);
        b[binding::TEXELS as usize] = bytes_of(&self.texels);
        b[binding::MASK as usize] = vec![0; self.mask_words() * 4];
        b[binding::TARGET as usize] = vec![0; self.target_words() * 4];
        b[binding::LUT as usize] = bytes_of(&self.lut);
        b
    }
}

/// The bytes of a slice of plain-old-data values.
pub fn bytes_of<T: Copy>(v: &[T]) -> Vec<u8> {
    let n = std::mem::size_of_val(v);
    let mut out = vec![0u8; n];
    // SAFETY: T is Copy plain data (repr(C) structs of u32/f32 here); the
    // source is n readable bytes and the destination n writable bytes.
    unsafe { std::ptr::copy_nonoverlapping(v.as_ptr() as *const u8, out.as_mut_ptr(), n) };
    out
}

/// BGRA8 words to bytes (B, G, R, A in memory).
pub fn target_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_std430() {
        assert_eq!(std::mem::size_of::<Op>(), 80);
        assert_eq!(std::mem::size_of::<Header>(), 64);
    }

    #[test]
    fn lut_encodes_exactly() {
        let l = lut();
        for b in 0..256u32 {
            let v = l[b as usize];
            assert_eq!(reference::encode(&l, v), b, "byte {b}");
        }
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn header_mask_and_target_word_bounds() {
        assert_eq!(checked_mask_words(0, 0, 0), Some(1));
        assert_eq!(checked_mask_words(1024, 1024, 2048), Some(2_147_483_648));
        assert_eq!(checked_target_words(u32::MAX, 2), Some((u32::MAX as usize) * 2));

        let mut h = Header {
            width: 16,
            height: 16,
            pitch: 16,
            tiles_x: 1,
            tiles_y: 1,
            op_count: 1,
            wpt: 1,
            tex_count: 0,
            texel_words: 0,
            ..Header::default()
        };
        assert!(valid_frame_header(&h, 256, 1, 0, 0, 512).is_ok());
        h.pitch = 15;
        assert!(valid_frame_header(&h, 256, 1, 0, 0, 512).is_err());
        h.pitch = 16;
        h.op_count = MAX_OPS + 1;
        assert!(valid_frame_header(&h, 256, (MAX_OPS + 1) as usize, 0, 0, 512).is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_checked_target_words_matches_exact_u64_product() {
        let pitch: u32 = kani::any();
        let height: u32 = kani::any();
        let expected = u64::from(pitch) * u64::from(height);
        assert_eq!(checked_target_words(pitch, height), usize::try_from(expected).ok());
    }

    #[kani::proof]
    fn prove_checked_mask_words_at_least_one_and_overflow_safe() {
        let tx: u32 = kani::any();
        let ty: u32 = kani::any();
        let wpt: u32 = kani::any();
        kani::assume(tx <= 4096 || tx == u32::MAX);
        kani::assume(ty <= 4096 || ty == u32::MAX);
        if let Some(words) = checked_mask_words(tx, ty, wpt) {
            assert!(words >= 1);
            if tx == 0 || ty == 0 || wpt == 0 {
                assert_eq!(words, 1);
            }
        } else {
            assert!(tx == u32::MAX || ty == u32::MAX);
        }
    }

    #[kani::proof]
    fn prove_valid_frame_header_enforces_dims_pitch_and_caps() {
        let h = Header {
            width: kani::any(),
            height: kani::any(),
            pitch: kani::any(),
            tiles_x: kani::any(),
            tiles_y: kani::any(),
            op_count: kani::any(),
            wpt: kani::any(),
            tex_count: kani::any(),
            texel_words: kani::any(),
            ..Header::default()
        };
        let target_words: usize = kani::any();
        let ops_len: usize = kani::any();
        let tex_len: usize = kani::any();
        let texels_len: usize = kani::any();
        let lut_len: usize = kani::any();
        if valid_frame_header(&h, target_words, ops_len, tex_len, texels_len, lut_len).is_ok() {
            assert!(h.width >= 1 && h.width <= MAX_DIM);
            assert!(h.height >= 1 && h.height <= MAX_DIM);
            assert!(h.pitch >= h.width);
            assert!(h.op_count <= MAX_OPS);
            assert!(h.tex_count <= MAX_TEXTURES);
            assert_eq!(lut_len, 512);
        }
    }
}
