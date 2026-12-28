//! The retained-mode scene-graph node tree that Pergola maintains.
//!
//! Apps don't construct `Node`s directly — they write `View`s. The
//! `View::render` pass produces this tree; commit diffs it against the
//! previous tree and emits the wire deltas (`SCENE_NODE_SET` /
//! `SCENE_NODE_CLEAR`) via `fresco-client`.
//!
//! Phase 0 ships only the primitive node kinds we need to demonstrate
//! the commit cycle. Layout primitives (`Stack`), `Text`, `Image`,
//! `Path` arrive in subsequent phases.

use std::collections::HashMap;

use crate::color::Color;
use crate::geom::{Axis, Rect, Size};
use crate::theme::tokens::Weight;

/// Stable identifier for a node in the tree. Allocated by the `Ctx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const ROOT: Self = Self(0);
}

/// A text-rendering style. Text nodes carry one of these alongside
/// their content. Real shaping happens via `fresco-text` once wire
/// emission lands (phase 4); for now `Text::measured_size` returns a
/// proportional-font estimate good enough to drive layout smoke tests.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// PostScript family name. Use `theme::font::SANS` / `MONO`.
    pub family: String,
    /// Logical pixels — pick from `theme::type_size`.
    pub size: f32,
    /// Weight from the theme's weight enum.
    pub weight: Weight,
    /// Fill color — use a `Semantic::text_*` token.
    pub color: Color,
}

impl TextStyle {
    /// The size text is drawn and measured at: `size` (the type ramp's,
    /// in points) times the system text size ([`crate::text::text_scale`],
    /// resolution-independence.md §6).
    pub fn em(&self) -> f32 {
        self.size * crate::text::text_scale()
    }
}

/// Per-node payload. Keep this small; structural layout sits in
/// `NodeTree`'s parent/children indices, not duplicated per node.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// Filled rectangle with optional rounded corners.
    Rect {
        rect: Rect,
        fill: Color,
        radius: f32,
    },
    /// Single-line text. `rect.size` is overwritten by the layout
    /// pass to match the shaped width × line-height; views that want
    /// hard wrapping or multi-line text should use a `Stack` of
    /// per-line `Text` nodes (this is fine — text is glyph-runs at
    /// the GPU layer, not a rich layout primitive).
    Text {
        rect: Rect,
        content: String,
        style: TextStyle,
    },
    /// A layout container that arranges children along an axis with
    /// uniform spacing. The layout pass walks Stacks and assigns
    /// child rects based on intrinsic sizes + spacing + axis.
    ///
    /// With `fill: Some(_)` the container also *paints* — one rounded
    /// rect behind its children (panels, chips, popover bodies). A
    /// filled Stack is a hit-target; a layout-only Stack is
    /// transparent to hits. Borders are composed by nesting: an outer
    /// filled Stack in the border color with 1px padding around an
    /// inner filled Stack.
    Stack {
        rect: Rect,
        axis: Axis,
        spacing: f32,
        fill: Option<Color>,
        radius: f32,
        /// Multiplies everything in it (1: as drawn). A Stack at 0 draws
        /// nothing but stays in the scene, ready to be shown or animated
        /// in (`crate::anim`) with no new content sent.
        opacity: f32,
        /// Composite the children together before applying group opacity.
        isolate: bool,
        alpha_mask: bool,
        /// Its children are cut to its box.
        clip: bool,
    },
    /// A scrolling viewport (`ScrollView`, pergola.md §10): on the wire a
    /// `SCROLL` group clipped to `rect`, an optional opaque `backdrop`
    /// under everything, and one content group holding the children. The
    /// children are laid out once, in a column `rect.w` wide starting at
    /// `rect.origin`, as if not scrolled; a scroll changes only the
    /// content group's transform.
    ///
    /// - `offset`: scroll position, content px at zoom 1.
    /// - `zoom`: the settled zoom the children are sent at (their
    ///   payloads are multiplied by it).
    /// - `stretch`: the gesture's zoom over `zoom` while a pinch runs (the
    ///   content group's scale: existing content stretched until it settles).
    /// - `content_h`: the children's height at zoom 1, written by layout.
    /// - `offset_x`, `content_w`: the same across. Content no wider than
    ///   the view never scrolls across (`content_w` is written by layout
    ///   from what the children span).
    Scroll {
        rect: Rect,
        offset: f32,
        zoom: f32,
        stretch: f32,
        backdrop: Option<Color>,
        content_h: f32,
        offset_x: f32,
        content_w: f32,
    },
    /// A single stroked line segment (a thick rotated quad at the GPU layer).
    /// Absolutely positioned — layout doesn't touch it. Vector icons are built from
    /// many of these (see `icon::parse_icon`).
    Path {
        p0: (f32, f32),
        p1: (f32, f32),
        width: f32,
        color: Color,
    },
    /// A shaped run: glyph ids already positioned (by the document engine,
    /// or any shaper), rastered by the app into its atlas
    /// ([`crate::glyphs`]). `origin` is the pen's start on the baseline;
    /// absolutely positioned, layout doesn't move it.
    ///
    /// `turn`: the run drawn turned about `origin` (rotated text, Fresco's
    /// GLYPH_TURN): a point `(u, v)` from the origin of the upright run
    /// lands at `origin + (a u + c v, b u + d v)` for `[a, b, c, d]`, y
    /// down. [`turn_by`] gives a clockwise rotation. `None` is upright.
    /// Glyph offsets stay along the upright baseline; shape at the size
    /// shown and turn, do not scale with it.
    Glyphs {
        origin: crate::geom::Point,
        face: crate::glyphs::Face,
        size: f32,
        color: Color,
        glyphs: std::sync::Arc<[crate::glyphs::Glyph]>,
        turn: Option<[f32; 4]>,
    },
    /// A filled path (Fresco's FILL: curves, even-odd or non-zero, solid
    /// or gradient paint, its own affine and clip), in the node's group's
    /// logical px. Strokes are turned into fills by the caller. Absolutely
    /// positioned.
    Fill(std::sync::Arc<fresco_protocol::FillParams>),
    /// A bitmap drawn into `rect` ([`Image`]); uploaded once per window.
    Image { rect: Rect, image: Image },
    /// A bitmap drawn under a 2×3 affine transform, normalised UV sub-rect,
    /// straight-alpha opacity, and optional clip (`ATRIUM_CORE_TEXTURE_XF`).
    /// `transform = [a, b, c, d, e, f]` maps local `[0, w] × [0, h]` into the
    /// node's group's logical points: `x' = a*lx + c*ly + e`, `y' = b*lx + d*ly + f`.
    /// Absolutely positioned; layout doesn't move it.
    ImageXf {
        image: Image,
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
    /// A bitmap drawn under a 3×3 planar homography, normalised UV sub-rect,
    /// straight-alpha opacity, and optional clip (`ATRIUM_CORE_TEXTURE_PERSP`).
    /// `homography` is row-major `[h00, h01, h02, h10, h11, h12, h20, h21, h22]`
    /// mapping normalised `[0, 1]^2` into homogeneous logical points `(X, Y, W)`
    /// in the node's group (`x = X/W, y = Y/W`).
    /// Absolutely positioned; layout doesn't move it.
    ImagePersp {
        image: Image,
        homography: [f32; 9],
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
}

/// A [`Node::Glyphs`] turn rotating the run clockwise on screen by
/// `radians` about its origin.
pub fn turn_by(radians: f32) -> [f32; 4] {
    let (s, c) = radians.sin_cos();
    [c, s, -s, c]
}

/// The box around `r` turned by `t` about `o`.
fn turned_bounds(r: Rect, o: crate::geom::Point, t: &[f32; 4]) -> Rect {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    let (l, tp, rt, b) = (r.origin.x - o.x, r.origin.y - o.y, r.origin.x + r.size.w - o.x, r.origin.y + r.size.h - o.y);
    for (u, v) in [(l, tp), (rt, tp), (l, b), (rt, b)] {
        let (x, y) = (o.x + t[0] * u + t[2] * v, o.y + t[1] * u + t[3] * v);
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

/// RGBA8 (sRGB, straight alpha) pixels, named by a process-wide id so a
/// window uploads each image once.
///
/// An image has a density, pixels per point (resolution-independence.md
/// §6.4): 1 for a plain bitmap, 2 for one made for 2x displays. Its size in
/// points is its pixels over its density, so it is the same size on every
/// display. It may carry the same picture at other densities
/// ([`Image::with_alternates`]); where it is drawn, the window picks the
/// one that suits its scale ([`Image::pick`]).
#[derive(Clone)]
pub struct Image(std::sync::Arc<ImageData>);

pub struct ImageData {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Pixels per point.
    pub density: f32,
    /// The same picture at other densities.
    pub alternates: Vec<Image>,
}

static NEXT_IMAGE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

impl Image {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        assert_eq!(rgba.len(), (width * height * 4) as usize, "RGBA8 pixels");
        Image(std::sync::Arc::new(ImageData {
            id: NEXT_IMAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            width,
            height,
            rgba,
            density: 1.0,
            alternates: Vec::new(),
        }))
    }
    pub fn data(&self) -> &ImageData { &self.0 }

    fn edit(self, f: impl FnOnce(&mut ImageData)) -> Self {
        let mut d = match std::sync::Arc::try_unwrap(self.0) {
            Ok(d) => d,
            Err(a) => ImageData { id: a.id, width: a.width, height: a.height, rgba: a.rgba.clone(), density: a.density, alternates: a.alternates.clone() },
        };
        f(&mut d);
        // A changed image is a different image to a window that uploaded it.
        d.id = NEXT_IMAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Image(std::sync::Arc::new(d))
    }

    /// The same pixels at `density` pixels per point.
    pub fn with_density(self, density: f32) -> Self {
        let density = if density.is_finite() && density > 0.0 { density } else { 1.0 };
        self.edit(|d| d.density = density)
    }

    /// The same picture at other densities, to draw where they suit the
    /// scale better.
    pub fn with_alternates(self, alternates: Vec<Image>) -> Self {
        self.edit(|d| d.alternates = alternates)
    }

    /// Its size in points: its pixels over its density.
    pub fn pt_size(&self) -> crate::geom::Size {
        crate::geom::Size::new(self.0.width as f32 / self.0.density, self.0.height as f32 / self.0.density)
    }

    /// The candidate (itself or an alternate) to draw at `scale` device
    /// pixels per point: the least dense at least as dense as the scale,
    /// else the densest.
    pub fn pick(&self, scale: f32) -> &Image {
        let mut best = self;
        for c in std::iter::once(self).chain(self.0.alternates.iter()) {
            let (d, b) = (c.0.density, best.0.density);
            let better = if b >= scale { d >= scale && d < b } else { d > b };
            if better {
                best = c;
            }
        }
        best
    }

    /// The candidate to draw into `size` points at `scale`: as [`Image::pick`]
    /// for the density that fills it pixel for pixel, so an image drawn
    /// larger than its own size (a figure across a wide column, a zoomed
    /// document) gets denser pixels too.
    pub fn pick_for(&self, size: crate::geom::Size, scale: f32) -> &Image {
        let pt = self.pt_size();
        let stretch = if pt.w > 0.0 && pt.h > 0.0 { (size.w / pt.w).max(size.h / pt.h) } else { 1.0 };
        self.pick(scale * stretch.max(0.0))
    }
}

impl PartialEq for Image {
    fn eq(&self, o: &Self) -> bool { self.0.id == o.0.id }
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Image#{} {}×{}@{}x", self.0.id, self.0.width, self.0.height, self.0.density) }
}

/// The bounds of a local `[0, w] × [0, h]` quad under affine `t` and optional `clip`.
fn image_xf_bounds(t: [f32; 6], w: f32, h: f32, clip: Option<[f32; 4]>) -> Rect {
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && t.iter().all(|v| v.is_finite())) {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in [(0.0f32, 0.0f32), (w, 0.0), (0.0, h), (w, h)] {
        let (u, v) = (t[0] * x + t[2] * y + t[4], t[1] * x + t[3] * y + t[5]);
        x0 = x0.min(u); y0 = y0.min(v); x1 = x1.max(u); y1 = y1.max(v);
    }
    let r = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
    match clip {
        Some([a, b, c, d]) => {
            let (l, tp, rr, bb) = (r.x().max(a), r.y().max(b), (r.x() + r.w()).min(c), (r.y() + r.h()).min(d));
            Rect::new(l, tp, (rr - l).max(0.0), (bb - tp).max(0.0))
        }
        None => r,
    }
}

/// The bounds of a normalised `[0, 1]^2` quad under row-major 3×3 homography `h`
/// and optional `clip`. Returns an empty rect if any entry or clip coordinate is
/// non-finite or any corner lies at/behind the vanishing plane (`W < 1e-3`).
pub(crate) fn image_persp_bounds(h: [f32; 9], clip: Option<[f32; 4]>) -> Rect {
    if !h.iter().all(|v| v.is_finite()) {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    let (mut x0, mut y0, mut x1, mut y1) =
        (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (qx, qy) in [(0.0f64, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let x = f64::from(h[0]) * qx + f64::from(h[1]) * qy + f64::from(h[2]);
        let y = f64::from(h[3]) * qx + f64::from(h[4]) * qy + f64::from(h[5]);
        let w = f64::from(h[6]) * qx + f64::from(h[7]) * qy + f64::from(h[8]);
        if !w.is_finite() || w < 1e-3 {
            return Rect::new(0.0, 0.0, 0.0, 0.0);
        }
        let (u, v) = ((x / w) as f32, (y / w) as f32);
        if !u.is_finite() || !v.is_finite() {
            return Rect::new(0.0, 0.0, 0.0, 0.0);
        }
        x0 = x0.min(u);
        y0 = y0.min(v);
        x1 = x1.max(u);
        y1 = y1.max(v);
    }
    let r = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
    match clip {
        Some([a, b, c, d]) => {
            if !(a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite()) {
                return Rect::new(0.0, 0.0, 0.0, 0.0);
            }
            let (l, tp, rr, bb) = (r.x().max(a), r.y().max(b), (r.x() + r.w()).min(c), (r.y() + r.h()).min(d));
            Rect::new(l, tp, (rr - l).max(0.0), (bb - tp).max(0.0))
        }
        None => r,
    }
}

/// The bounds of `points` under `t` (`[a, b, c, d, e, f]`).
fn fill_bounds(p: &fresco_protocol::FillParams) -> Rect {
    let t = p.transform;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &[x, y] in &p.points {
        let (u, v) = (t[0] * x + t[2] * y + t[4], t[1] * x + t[3] * y + t[5]);
        x0 = x0.min(u); y0 = y0.min(v); x1 = x1.max(u); y1 = y1.max(v);
    }
    if x0 > x1 {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    let r = Rect::new(x0, y0, x1 - x0, y1 - y0);
    match p.clip {
        Some([a, b, c, d]) => {
            let (l, t, rr, bb) = (r.x().max(a), r.y().max(b), (r.x() + r.w()).min(c), (r.y() + r.h()).min(d));
            Rect::new(l, t, (rr - l).max(0.0), (bb - t).max(0.0))
        }
        None => r,
    }
}

/// `p` with `x' = (x - origin) * scale` composed after its affine.
pub fn fill_to(p: &fresco_protocol::FillParams, origin: crate::geom::Point, scale: f32) -> fresco_protocol::FillParams {
    let t = p.transform;
    let mut q = p.clone();
    q.transform = [t[0] * scale, t[1] * scale, t[2] * scale, t[3] * scale, (t[4] - origin.x) * scale, (t[5] - origin.y) * scale];
    q.clip = p.clip.map(|[a, b, c, d]| [(a - origin.x) * scale, (b - origin.y) * scale, (c - origin.x) * scale, (d - origin.y) * scale]);
    q
}

impl Node {
    /// This leaf under a uniform scale `s > 0` and a translation, the only
    /// transform a Fresco group takes (`x' = s x + tx`, `y' = s y + ty`):
    /// for a page's CSS `transform: scale(...)` or `translate(...)`.
    /// `None` for a container (`Stack`, `Scroll`), a turned glyph run, or a
    /// scale that is not finite and positive.
    pub fn mapped(&self, s: f32, tx: f32, ty: f32) -> Option<Node> {
        if !(s.is_finite() && s > 0.0 && tx.is_finite() && ty.is_finite()) {
            return None;
        }
        let rect = |r: &Rect| Rect::new(r.origin.x * s + tx, r.origin.y * s + ty, r.size.w * s, r.size.h * s);
        Some(match self {
            Node::Rect { rect: r, fill, radius } => Node::Rect { rect: rect(r), fill: *fill, radius: radius * s },
            Node::Image { rect: r, image } => Node::Image { rect: rect(r), image: image.clone() },
            Node::ImageXf { image, transform, w, h, uv_rect, opacity, clip } => {
                let [a, b, c, d, e, f] = *transform;
                Node::ImageXf {
                    image: image.clone(),
                    transform: [a, b, c, d, e * s + tx, f * s + ty],
                    w: *w * s,
                    h: *h * s,
                    uv_rect: *uv_rect,
                    opacity: *opacity,
                    clip: clip.map(|[x0, y0, x1, y1]| [x0 * s + tx, y0 * s + ty, x1 * s + tx, y1 * s + ty]),
                }
            }
            Node::ImagePersp { image, homography, uv_rect, opacity, clip } => {
                let h = homography.map(f64::from);
                let (sf, txf, tyf) = (f64::from(s), f64::from(tx), f64::from(ty));
                Node::ImagePersp {
                    image: image.clone(),
                    homography: [
                        (sf * h[0] + txf * h[6]) as f32,
                        (sf * h[1] + txf * h[7]) as f32,
                        (sf * h[2] + txf * h[8]) as f32,
                        (sf * h[3] + tyf * h[6]) as f32,
                        (sf * h[4] + tyf * h[7]) as f32,
                        (sf * h[5] + tyf * h[8]) as f32,
                        homography[6],
                        homography[7],
                        homography[8],
                    ],
                    uv_rect: *uv_rect,
                    opacity: *opacity,
                    clip: clip.map(|[x0, y0, x1, y1]| [x0 * s + tx, y0 * s + ty, x1 * s + tx, y1 * s + ty]),
                }
            }
            Node::Glyphs { origin, face, size, color, glyphs, turn: None } => Node::Glyphs {
                origin: crate::geom::Point::new(origin.x * s + tx, origin.y * s + ty),
                face: face.clone(),
                size: size * s,
                color: *color,
                glyphs: glyphs.iter().map(|g| crate::glyphs::Glyph { id: g.id, dx: g.dx * s, dy: g.dy * s }).collect(),
                turn: None,
            },
            Node::Fill(f) => {
                let [a, b, c, d, e, g] = f.transform;
                let mut f = (**f).clone();
                f.transform = [a * s, b * s, c * s, d * s, e * s + tx, g * s + ty];
                f.clip = f.clip.map(|[x0, y0, x1, y1]| [x0 * s + tx, y0 * s + ty, x1 * s + tx, y1 * s + ty]);
                Node::Fill(std::sync::Arc::new(f))
            }
            _ => return None,
        })
    }

    /// Layout-only stack (no paint).
    pub fn stack(axis: Axis, rect: Rect, spacing: f32) -> Self {
        Node::Stack { rect, axis, spacing, fill: None, radius: 0.0, opacity: 1.0, isolate: false, alpha_mask: false, clip: false }
    }

    /// A layout-only Stack drawn at `opacity`, its children cut to its box
    /// when `clip`: a layer to show, hide and animate as one
    /// (`crate::anim`), such as a slide.
    pub fn layer(rect: Rect, opacity: f32, clip: bool) -> Self {
        Node::Stack { rect, axis: Axis::Vertical, spacing: 0.0, fill: None, radius: 0.0, opacity, isolate: false, alpha_mask: false, clip }
    }

    pub fn vstack(rect: Rect, spacing: f32) -> Self {
        Self::stack(Axis::Vertical, rect, spacing)
    }

    pub fn hstack(rect: Rect, spacing: f32) -> Self {
        Self::stack(Axis::Horizontal, rect, spacing)
    }

    /// Children blend into one surface before the opacity is applied.
    pub fn isolated_layer(opacity: f32) -> Self {
        Node::Stack { rect: Rect::new(0., 0., 0., 0.), axis: Axis::Vertical, spacing: 0.,
            fill: None, radius: 0., opacity, isolate: true, alpha_mask: false, clip: false }
    }

    /// An isolated layer whose first child supplies alpha for the remaining children.
    pub fn masked_layer() -> Self {
        Node::Stack { rect: Rect::new(0., 0., 0., 0.), axis: Axis::Vertical, spacing: 0.,
            fill: None, radius: 0., opacity: 1., isolate: true, alpha_mask: true, clip: false }
    }

    /// Stack that paints a rounded rect behind its children.
    pub fn stack_filled(axis: Axis, rect: Rect, spacing: f32, fill: Color, radius: f32) -> Self {
        Node::Stack { rect, axis, spacing, fill: Some(fill), radius, opacity: 1.0, isolate: false, alpha_mask: false, clip: false }
    }

    /// Logical bounds in this node's own (parent-relative) coordinate
    /// space. Layout uses this as the *current* rect; for some node
    /// kinds (Text) it is mutated in place by the layout pass.
    pub fn rect(&self) -> Rect {
        match self {
            Node::Rect { rect, .. } | Node::Text { rect, .. } | Node::Stack { rect, .. } | Node::Scroll { rect, .. } => *rect,
            Node::Path { p0, p1, .. } => {
                let (x, y) = (p0.0.min(p1.0), p0.1.min(p1.1));
                Rect::new(x, y, (p0.0 - p1.0).abs(), (p0.1 - p1.1).abs())
            }
            // An estimate (ascent 0.8 em, descent 0.25): the pen's travel
            // plus one em for the last glyph.
            Node::Fill(p) => fill_bounds(p),
            Node::Image { rect, .. } => *rect,
            Node::ImageXf { transform, w, h, clip, .. } => image_xf_bounds(*transform, *w, *h, *clip),
            Node::ImagePersp { homography, clip, .. } => image_persp_bounds(*homography, *clip),
            Node::Glyphs { origin, size, glyphs, turn, .. } => {
                let end = glyphs.iter().map(|g| g.dx).fold(0.0f32, f32::max) + size;
                let up = Rect::new(origin.x, origin.y - 0.8 * size, end, 1.05 * size);
                match turn {
                    Some(t) => turned_bounds(up, *origin, t),
                    None => up,
                }
            }
        }
    }

    pub fn set_rect(&mut self, r: Rect) {
        match self {
            Node::Rect { rect, .. } | Node::Text { rect, .. } | Node::Stack { rect, .. } | Node::Scroll { rect, .. } => *rect = r,
            Node::Image { rect, .. } => *rect = r,
            Node::Path { .. } | Node::Glyphs { .. } | Node::Fill(_) | Node::ImageXf { .. } | Node::ImagePersp { .. } => {} // absolutely positioned — layout doesn't move it
        }
    }

    /// The node in a group's coordinates: moved by `-origin`, then
    /// multiplied by `scale` (a scroll view's zoom; 1 elsewhere).
    pub fn to_group(mut self, origin: crate::geom::Point, scale: f32) -> Self {
        let map = |x: f32, y: f32| ((x - origin.x) * scale, (y - origin.y) * scale);
        match &mut self {
            Node::Rect { rect, radius, .. } => {
                *rect = scale_rect(*rect, origin, scale);
                *radius *= scale;
            }
            Node::Text { rect, style, .. } => {
                *rect = scale_rect(*rect, origin, scale);
                style.size *= scale;
            }
            Node::Stack { rect, radius, spacing, .. } => {
                *rect = scale_rect(*rect, origin, scale);
                *radius *= scale;
                *spacing *= scale;
            }
            Node::Scroll { rect, .. } => *rect = scale_rect(*rect, origin, scale),
            Node::Path { p0, p1, width, .. } => {
                *p0 = map(p0.0, p0.1);
                *p1 = map(p1.0, p1.1);
                *width *= scale;
            }
            Node::Fill(p) => *p = std::sync::Arc::new(fill_to(p, origin, scale)),
            Node::Image { rect, .. } => *rect = scale_rect(*rect, origin, scale),
            Node::ImageXf { transform, w, h, clip, .. } => {
                transform[4] = (transform[4] - origin.x) * scale;
                transform[5] = (transform[5] - origin.y) * scale;
                *w *= scale;
                *h *= scale;
                *clip = clip.map(|[a, b, c, d]| [
                    (a - origin.x) * scale,
                    (b - origin.y) * scale,
                    (c - origin.x) * scale,
                    (d - origin.y) * scale,
                ]);
            }
            Node::ImagePersp { homography, clip, .. } => {
                let h = homography.map(f64::from);
                let (ox, oy, sc) = (f64::from(origin.x), f64::from(origin.y), f64::from(scale));
                homography[0] = ((h[0] - ox * h[6]) * sc) as f32;
                homography[1] = ((h[1] - ox * h[7]) * sc) as f32;
                homography[2] = ((h[2] - ox * h[8]) * sc) as f32;
                homography[3] = ((h[3] - oy * h[6]) * sc) as f32;
                homography[4] = ((h[4] - oy * h[7]) * sc) as f32;
                homography[5] = ((h[5] - oy * h[8]) * sc) as f32;
                *clip = clip.map(|[a, b, c, d]| [
                    (a - origin.x) * scale,
                    (b - origin.y) * scale,
                    (c - origin.x) * scale,
                    (d - origin.y) * scale,
                ]);
            }
            Node::Glyphs { origin: o, size, glyphs, .. } => {
                let (x, y) = map(o.x, o.y);
                *o = crate::geom::Point::new(x, y);
                *size *= scale;
                if scale != 1.0 {
                    *glyphs = glyphs.iter().map(|g| crate::glyphs::Glyph { dx: g.dx * scale, dy: g.dy * scale, ..*g }).collect();
                }
            }
        }
        self
    }

    /// Intrinsic size — what this node "wants" to be when given no
    /// outside constraint. Used by `layout::layout_stack` to
    /// distribute children along the axis. Stack containers report
    /// their declared size; primitives report their `rect.size`.
    pub fn intrinsic_size(&self) -> Size {
        match self {
            Node::Rect { rect, .. } | Node::Stack { rect, .. } | Node::Scroll { rect, .. } => rect.size,
            Node::Text { content, style, .. } => Self::measure_text(content, style),
            Node::Path { .. } | Node::Glyphs { .. } | Node::Fill(_) | Node::Image { .. } | Node::ImageXf { .. } | Node::ImagePersp { .. } => self.rect().size,
        }
    }

    /// Shaped text size via the installed measurer (`crate::text`);
    /// falls back to the historical 0.55·size estimate when headless.
    pub fn measure_text(content: &str, style: &TextStyle) -> Size {
        crate::text::measure(content, style)
    }
}

fn scale_rect(r: Rect, origin: crate::geom::Point, scale: f32) -> Rect {
    Rect::new((r.origin.x - origin.x) * scale, (r.origin.y - origin.y) * scale, r.size.w * scale, r.size.h * scale)
}

/// What makes a node "the same node" from one render to the next: its
/// parent's id plus either an explicit key (`Ctx::key`) or its position
/// among its parent's children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Ordinal(u32),
    Explicit(u64),
}

/// Hands out stable node ids. Persists across renders (the `App` moves it
/// from one tree to the next), so a node keeps its id while its key path
/// stays the same, however the nodes around it change. Ids are below
/// 2^30: the top two bits name the wire nodes a node derives
/// ([`DERIVED_BIT`], [`CONTENT_BIT`]).
#[derive(Debug, Default)]
pub struct KeyAlloc {
    ids: HashMap<(u32, Key), u32>,
    /// The ids in `ids`, so a counter that wraps never reuses a live one.
    live: std::collections::HashSet<u32>,
    seen: std::collections::HashSet<(u32, Key)>,
    next: u32,
}

/// Parent id of the top-level nodes in the key map.
const NO_PARENT: u32 = u32::MAX;
/// A wire id with this bit is a node's background rect (a filled
/// Stack's fill, a scroll view's backdrop).
pub const DERIVED_BIT: u32 = 1 << 31;
/// A wire id with this bit is a scroll view's content group.
pub const CONTENT_BIT: u32 = 1 << 30;
/// Node ids are below this.
pub const ID_LIMIT: u32 = 1 << 30;

impl KeyAlloc {
    fn id(&mut self, parent: Option<NodeId>, key: Key) -> NodeId {
        let k = (parent.map(|p| p.0).unwrap_or(NO_PARENT), key);
        self.seen.insert(k);
        if let Some(&id) = self.ids.get(&k) {
            return NodeId(id);
        }
        let mut id = self.next;
        while self.live.contains(&id) {
            id = (id + 1) % ID_LIMIT;
        }
        self.next = (id + 1) % ID_LIMIT;
        self.ids.insert(k, id);
        self.live.insert(id);
        NodeId(id)
    }

    /// Forget keys not used since the last sweep (after each render).
    pub fn sweep(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        let live = &mut self.live;
        self.ids.retain(|k, id| {
            let keep = seen.contains(k);
            if !keep { live.remove(id); }
            keep
        });
    }
}

/// The node tree of one render. Ids are stable across renders
/// ([`KeyAlloc`]); structure lives in `parent`/`children`, not pointers.
#[derive(Debug, Default)]
pub struct NodeTree {
    nodes: Vec<Node>,
    ids: Vec<NodeId>,
    index: HashMap<NodeId, usize>,
    parent: Vec<Option<NodeId>>,
    children: Vec<Vec<NodeId>>,
    /// Flex parameters per node (side-table — layout concerns stay
    /// out of the wire-facing `Node` payloads). Sparse: most nodes
    /// use defaults.
    styles: Vec<Option<crate::layout::FlexStyle>>,
    /// Stacks laid out as grids instead ([`crate::layout::Grid`]).
    grids: HashMap<NodeId, crate::layout::Grid>,
    /// Top-level stacks drawn in pop-up windows ([`crate::popup`]).
    popups: HashMap<NodeId, crate::popup::Spec>,
    keys: KeyAlloc,
    /// Set by `Ctx::key`: the key of the next node inserted.
    next_key: Option<u64>,
    /// Top-level nodes so far (their position key).
    root_count: u32,
    /// The stack whose natural minimum is the window's minimum size
    /// (`Ctx::min_size_from`); none: the window gives no minimum.
    min_root: Option<NodeId>,
    /// A minimum the app states outright (`Ctx::min_size`), in points.
    min_size: Option<crate::geom::Size>,
    /// Stacks that are text with inline objects ([`crate::flow`]).
    flows: HashMap<NodeId, crate::flow::Shared>,
    /// Where in the app's source each node was made (dev builds only;
    /// [`crate::inspect`]).
    #[cfg(debug_assertions)]
    sites: HashMap<NodeId, &'static std::panic::Location<'static>>,
}

impl NodeTree {
    pub fn new() -> Self { Self::default() }

    /// A tree that continues `prev`'s ids: same key path, same id.
    pub fn continuing(prev: &mut NodeTree) -> Self {
        Self { keys: std::mem::take(&mut prev.keys), ..Self::default() }
    }

    /// The stack whose natural minimum is the window's ([`crate::view::Ctx::min_size_from`]).
    pub fn min_root(&self) -> Option<NodeId> { self.min_root }
    pub fn set_min_root(&mut self, id: NodeId) { self.min_root = Some(id); }
    /// The minimum the app stated ([`crate::view::Ctx::min_size`]).
    pub fn min_size(&self) -> Option<crate::geom::Size> { self.min_size }
    pub fn set_min_size(&mut self, s: crate::geom::Size) { self.min_size = Some(s); }

    /// Lay the stack `id` out as `flow`: text and inline objects broken
    /// into lines together ([`crate::flow`]).
    pub fn set_flow(&mut self, id: NodeId, flow: crate::flow::Shared) { self.flows.insert(id, flow); }
    pub fn flow(&self, id: NodeId) -> Option<&crate::flow::Shared> { self.flows.get(&id) }

    /// Forget the keys this render did not use.
    pub fn sweep_keys(&mut self) {
        self.keys.sweep();
    }

    /// The next `insert` uses `key` instead of its position among its
    /// siblings, so it keeps its id when siblings come and go.
    pub fn key_next(&mut self, key: u64) {
        self.next_key = Some(key);
    }

    /// Insert a node under `parent`. Returns its (stable) id.
    pub fn insert(&mut self, parent: Option<NodeId>, node: Node) -> NodeId {
        let key = match self.next_key.take() {
            Some(k) => Key::Explicit(k),
            None => {
                let n = match parent {
                    Some(p) => self.index.get(&p).map(|&i| self.children[i].len()).unwrap_or(0),
                    None => self.root_count as usize,
                };
                Key::Ordinal(n as u32)
            }
        };
        let mut id = self.keys.id(parent, key);
        // Two explicit keys alike under one parent: keep the tree sound
        // with a fresh id (the second node just does not diff stably).
        while self.index.contains_key(&id) {
            id = self.keys.id(parent, Key::Ordinal(u32::MAX - self.nodes.len() as u32));
        }
        let i = self.nodes.len();
        self.nodes.push(node);
        self.ids.push(id);
        self.index.insert(id, i);
        self.parent.push(parent);
        self.children.push(Vec::new());
        self.styles.push(None);
        match parent {
            Some(p) => {
                if let Some(&pi) = self.index.get(&p) {
                    self.children[pi].push(id);
                }
            }
            None => self.root_count += 1,
        }
        id
    }

    /// Attach flex parameters to a node (grow, alignment, container
    /// padding/justify for Stacks). See `layout::FlexStyle`.
    pub fn set_style(&mut self, id: NodeId, style: crate::layout::FlexStyle) {
        if let Some(&i) = self.index.get(&id) {
            self.styles[i] = Some(style);
        }
    }

    /// Lay the stack `id` out as a grid: its children fill the cells
    /// row by row.
    pub fn set_grid(&mut self, id: NodeId, grid: crate::layout::Grid) {
        self.grids.insert(id, grid);
    }

    pub fn grid(&self, id: NodeId) -> Option<&crate::layout::Grid> {
        self.grids.get(&id)
    }

    /// Draw the top-level stack `id` in a pop-up window ([`crate::popup`]).
    pub fn set_popup(&mut self, id: NodeId, spec: crate::popup::Spec) {
        self.popups.insert(id, spec);
    }

    /// The pop-up roots and what they ask for.
    pub fn popups(&self) -> impl Iterator<Item = (NodeId, &crate::popup::Spec)> {
        self.popups.iter().map(|(id, s)| (*id, s))
    }

    /// The top-level node `id` sits under (itself if it is one).
    pub fn root_of(&self, mut id: NodeId) -> NodeId {
        while let Some(p) = self.parent_of(id) {
            id = p;
        }
        id
    }

    pub fn style(&self, id: NodeId) -> Option<&crate::layout::FlexStyle> {
        self.index.get(&id).and_then(|&i| self.styles[i].as_ref())
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.index.get(&id).map(|&i| &self.nodes[i])
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        let i = *self.index.get(&id)?;
        Some(&mut self.nodes[i])
    }

    pub fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        self.index.get(&id).and_then(|&i| self.parent[i])
    }

    pub fn children_of(&self, id: NodeId) -> &[NodeId] {
        self.index.get(&id).map(|&i| self.children[i].as_slice()).unwrap_or(&[])
    }

    /// Every node, in insertion order (parents before children).
    pub fn iter(&self) -> impl Iterator<Item = (NodeId, &Node)> {
        self.ids.iter().copied().zip(self.nodes.iter())
    }

    /// The top-level nodes. Layout is run once per root.
    pub fn roots(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.ids.iter().zip(&self.parent).filter(|(_, p)| p.is_none()).map(|(id, _)| *id)
    }

    pub fn len(&self) -> usize { self.nodes.len() }
    pub fn is_empty(&self) -> bool { self.nodes.is_empty() }

    /// Record the source line `id` was made at (dev builds).
    #[cfg(debug_assertions)]
    pub fn set_site(&mut self, id: NodeId, at: &'static std::panic::Location<'static>) {
        self.sites.insert(id, at);
    }

    /// The source line `id` was made at: always `None` in a release build.
    pub fn site(&self, id: NodeId) -> Option<&'static std::panic::Location<'static>> {
        #[cfg(debug_assertions)]
        return self.sites.get(&id).copied();
        #[cfg(not(debug_assertions))]
        { let _ = id; None }
    }

    /// The nearest Stack or Scroll strictly above `id`: the node whose
    /// group it is drawn in.
    pub fn group_of(&self, id: NodeId) -> Option<NodeId> {
        let mut p = self.parent_of(id);
        while let Some(x) = p {
            if matches!(self.get(x), Some(Node::Stack { .. } | Node::Scroll { .. })) {
                return Some(x);
            }
            p = self.parent_of(x);
        }
        None
    }

    /// Where each node sits on the wire: its group (a Stack's own id, a
    /// Scroll's content group), its paint order within that group
    /// (preorder among the group's members), and its payload in the
    /// group's coordinates, times the zoom of the scroll views it is in.
    fn placements(&self) -> HashMap<NodeId, Placement> {
        #[derive(Clone, Copy)]
        struct Frame {
            wire: Option<NodeId>,
            origin: crate::geom::Point,
            scale: f32,
        }
        let mut out = HashMap::with_capacity(self.nodes.len());
        let mut next_order: HashMap<Option<NodeId>, u32> = HashMap::new();
        let top = Frame { wire: None, origin: crate::geom::Point::new(0.0, 0.0), scale: 1.0 };
        // Preorder: roots in order, then children depth first.
        let mut stack: Vec<(NodeId, Frame)> = self.roots().collect::<Vec<_>>().into_iter().rev().map(|r| (r, top)).collect();
        while let Some((id, f)) = stack.pop() {
            let Some(node) = self.get(id) else { continue };
            // Order 0 is a group's own background, drawn first.
            let o = next_order.entry(f.wire).or_insert(1);
            let order = *o;
            *o += 1;
            out.insert(id, Placement { group: f.wire, order, node: node.clone().to_group(f.origin, f.scale) });
            let inner = match node {
                Node::Stack { rect, .. } => Frame { wire: Some(id), origin: rect.origin, scale: f.scale },
                Node::Scroll { rect, zoom, .. } => Frame {
                    wire: Some(NodeId(id.0 | CONTENT_BIT)),
                    origin: rect.origin,
                    scale: f.scale * zoom,
                },
                _ => f,
            };
            for &c in self.children_of(id).iter().rev() {
                stack.push((c, inner));
            }
        }
        out
    }

    /// Ids in preorder (parents before children, siblings in order).
    fn preorder(&self) -> Vec<NodeId> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<NodeId> = self.roots().collect::<Vec<_>>().into_iter().rev().collect();
        while let Some(id) = stack.pop() {
            out.push(id);
            for &c in self.children_of(id).iter().rev() {
                stack.push(c);
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Placement {
    group: Option<NodeId>,
    order: u32,
    node: Node,
}

/// A single change between two `NodeTree`s, as it goes on the wire: the
/// node's payload is in its group's coordinates (`group` = the nearest
/// Stack above it, `None` = the window), so moving a Stack changes only
/// the Stack. A Stack is itself a group on the wire.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeDelta {
    /// Node id was not present in the previous tree.
    Added { id: NodeId, node: Node, group: Option<NodeId>, order: u32 },
    /// Its payload, group or order changed.
    Changed { id: NodeId, node: Node, group: Option<NodeId>, order: u32 },
    /// Node id was present in the previous tree but not in the new one.
    Removed { id: NodeId },
}

/// The deltas from `prev` to `next`, matched by id (ids are stable across
/// renders, [`KeyAlloc`]). Removals first, then additions and changes in
/// preorder, so a group always exists before anything is placed in it.
pub fn diff(prev: &NodeTree, next: &NodeTree) -> Vec<NodeDelta> {
    let before = prev.placements();
    let after = next.placements();
    let mut deltas = Vec::new();
    for id in prev.preorder() {
        if after.contains_key(&id) {
            continue;
        }
        // Removing a group removes everything in it, so a node whose
        // group also goes needs no message of its own.
        if prev.group_of(id).is_some_and(|g| !after.contains_key(&g)) {
            continue;
        }
        deltas.push(NodeDelta::Removed { id });
    }
    for id in next.preorder() {
        let Some(a) = after.get(&id) else { continue };
        match before.get(&id) {
            None => deltas.push(NodeDelta::Added { id, node: a.node.clone(), group: a.group, order: a.order }),
            Some(b) if b != a => deltas.push(NodeDelta::Changed { id, node: a.node.clone(), group: a.group, order: a.order }),
            _ => {}
        }
    }
    deltas
}

#[cfg(test)]
mod diff_tests {
    use super::*;
    use crate::color::Color;
    use crate::geom::Rect;

    #[test]
    fn a_leaf_maps_under_a_uniform_scale_and_a_translation() {
        let r = Node::Rect { rect: Rect::new(10.0, 20.0, 30.0, 40.0), fill: Color::rgba(1.0, 0.0, 0.0, 1.0), radius: 2.0 };
        let Some(Node::Rect { rect, radius, .. }) = r.mapped(2.0, 5.0, -1.0) else { panic!("a rect maps") };
        assert_eq!((rect.origin.x, rect.origin.y, rect.size.w, rect.size.h, radius), (25.0, 39.0, 60.0, 80.0, 4.0));
        let fill = Node::Fill(std::sync::Arc::new(fresco_protocol::FillParams {
            rule: 0, transform: [1.0, 0.0, 0.0, 1.0, 3.0, 4.0], paint: fresco_protocol::FillPaint::Solid { r: 0.0, g: 0.0, b: 0.0, a: 1.0 },
            opacity: 1.0, clip: Some([0.0, 0.0, 10.0, 10.0]), verbs: vec![], points: vec![] }));
        let Some(Node::Fill(f)) = fill.mapped(1.5, 1.0, 2.0) else { panic!("a fill maps") };
        assert_eq!(f.transform, [1.5, 0.0, 0.0, 1.5, 5.5, 8.0]);
        assert_eq!(f.clip, Some([1.0, 2.0, 16.0, 17.0]));
        assert!(r.mapped(0.0, 0.0, 0.0).is_none(), "no collapse");
        assert!(r.mapped(f32::NAN, 0.0, 0.0).is_none());
        let stack = Node::layer(Rect::new(0.0, 0.0, 1.0, 1.0), 1.0, true);
        assert!(stack.mapped(1.0, 0.0, 0.0).is_none(), "a container is not a leaf");
    }

    #[test]
    fn empty_to_empty_is_noop() {
        let prev = NodeTree::new();
        let next = NodeTree::new();
        assert!(diff(&prev, &next).is_empty());
    }

    #[test]
    fn add_one_node() {
        let prev = NodeTree::new();
        let mut next = NodeTree::new();
        let id = next.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            fill: Color::rgba(1.0, 0.0, 0.0, 1.0),
            radius: 0.0,
        });
        let d = diff(&prev, &next);
        assert_eq!(d.len(), 1);
        match &d[0] {
            NodeDelta::Added { id: did, .. } => assert_eq!(*did, id),
            _ => panic!("expected Added"),
        }
    }

    #[test]
    fn change_one_node() {
        let mut prev = NodeTree::new();
        let id = prev.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            fill: Color::rgba(1.0, 0.0, 0.0, 1.0),
            radius: 0.0,
        });
        let mut next = NodeTree::new();
        next.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            fill: Color::rgba(0.0, 1.0, 0.0, 1.0),  // green now
            radius: 0.0,
        });
        let d = diff(&prev, &next);
        assert_eq!(d.len(), 1);
        match &d[0] {
            NodeDelta::Changed { id: did, .. } => assert_eq!(*did, id),
            _ => panic!("expected Changed"),
        }
    }

    #[test]
    fn unchanged_is_no_delta() {
        let mut a = NodeTree::new();
        a.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            fill: Color::rgba(1.0, 0.0, 0.0, 1.0),
            radius: 0.0,
        });
        let mut b = NodeTree::new();
        b.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            fill: Color::rgba(1.0, 0.0, 0.0, 1.0),
            radius: 0.0,
        });
        assert!(diff(&a, &b).is_empty());
    }

    fn rect(x: f32, y: f32) -> Node {
        Node::Rect { rect: Rect::new(x, y, 4.0, 4.0), fill: Color::rgba(1.0, 0.0, 0.0, 1.0), radius: 0.0 }
    }

    fn stack(x: f32, y: f32) -> Node {
        Node::Stack {
            rect: Rect::new(x, y, 40.0, 40.0),
            axis: crate::geom::Axis::Vertical,
            spacing: 0.0,
            fill: None,
            radius: 0.0,
            opacity: 1.0,
            isolate: false, alpha_mask: false,
            clip: false,
        }
    }

    /// A root Stack holding a keyed child per entry of `keys`.
    fn keyed(prev: &mut NodeTree, keys: &[u64]) -> (NodeTree, Vec<NodeId>) {
        let mut t = NodeTree::continuing(prev);
        let root = t.insert(None, stack(0.0, 0.0));
        let ids = keys.iter().map(|&k| {
            t.key_next(k);
            t.insert(Some(root), rect(k as f32, 0.0))
        }).collect();
        t.sweep_keys();
        (t, ids)
    }

    #[test]
    fn the_first_render_numbers_nodes_in_order() {
        let mut t = NodeTree::new();
        let a = t.insert(None, stack(0.0, 0.0));
        let b = t.insert(Some(a), rect(0.0, 0.0));
        let c = t.insert(Some(a), rect(0.0, 0.0));
        assert_eq!((a.0, b.0, c.0), (0, 1, 2));
    }

    #[test]
    fn a_keyed_node_keeps_its_id_when_a_sibling_is_inserted_before_it() {
        let mut empty = NodeTree::new();
        let (mut first, ids1) = keyed(&mut empty, &[10, 20]);
        let (second, ids2) = keyed(&mut first, &[5, 10, 20]);
        assert_eq!(&ids2[1..], &ids1[..]);
        assert!(!ids1.contains(&ids2[0]));
        // The new node is added; the others only move down one place.
        let d = diff(&first, &second);
        assert!(d.iter().any(|d| matches!(d, NodeDelta::Added { id, .. } if *id == ids2[0])));
        assert!(!d.iter().any(|d| matches!(d, NodeDelta::Removed { .. })));
    }

    #[test]
    fn a_node_not_rendered_loses_its_key() {
        let mut empty = NodeTree::new();
        let (mut first, ids1) = keyed(&mut empty, &[1, 2]);
        let (mut second, _) = keyed(&mut first, &[2]);
        let (_, ids3) = keyed(&mut second, &[1, 2]);
        assert_ne!(ids3[0], ids1[0], "key 1 was swept, so it gets a new id");
        assert_eq!(ids3[1], ids1[1]);
    }

    #[test]
    fn moving_a_stack_changes_only_the_stack() {
        let build = |prev: &mut NodeTree, x: f32| {
            let mut t = NodeTree::continuing(prev);
            let root = t.insert(None, stack(0.0, 0.0));
            let inner = t.insert(Some(root), stack(x, 10.0));
            t.insert(Some(inner), rect(x + 2.0, 12.0));
            t.sweep_keys();
            (t, inner)
        };
        let (mut a, inner) = build(&mut NodeTree::new(), 10.0);
        let (b, _) = build(&mut a, 50.0);
        let d = diff(&a, &b);
        assert_eq!(d.len(), 1, "{d:?}");
        match &d[0] {
            NodeDelta::Changed { id, group, .. } => {
                assert_eq!(*id, inner);
                assert!(group.is_some());
            }
            other => panic!("expected the Stack to change, got {other:?}"),
        }
    }

    #[test]
    fn a_leaf_is_placed_in_its_stack_coordinates() {
        let mut t = NodeTree::new();
        let root = t.insert(None, stack(0.0, 0.0));
        let inner = t.insert(Some(root), stack(10.0, 20.0));
        let leaf = t.insert(Some(inner), rect(13.0, 25.0));
        let d = diff(&NodeTree::new(), &t);
        let placed = d.iter().find_map(|d| match d {
            NodeDelta::Added { id, node, group, order } if *id == leaf => Some((node.clone(), *group, *order)),
            _ => None,
        }).unwrap();
        assert_eq!(placed.1, Some(inner));
        assert_eq!(placed.2, 1, "order 0 is the Stack's background");
        assert_eq!(placed.0.rect().origin, crate::geom::Point::new(3.0, 5.0));
    }

    #[test]
    fn removing_a_stack_sends_one_removal() {
        let mut a = NodeTree::new();
        let root = a.insert(None, stack(0.0, 0.0));
        let inner = a.insert(Some(root), stack(0.0, 0.0));
        a.insert(Some(inner), rect(0.0, 0.0));
        a.insert(Some(inner), rect(0.0, 0.0));
        let mut b = NodeTree::continuing(&mut a);
        b.insert(None, stack(0.0, 0.0));
        b.sweep_keys();
        assert_eq!(diff(&a, &b), vec![NodeDelta::Removed { id: inner }]);
    }

    #[test]
    fn a_fill_moves_into_its_group_with_its_clip() {
        let p = fresco_protocol::FillParams {
            rule: 0, transform: [2.0, 0.0, 0.0, 2.0, 10.0, 20.0],
            paint: fresco_protocol::FillPaint::Solid { r: 1.0, g: 0.0, b: 0.0, a: 1.0 }, opacity: 1.0,
            clip: Some([0.0, 0.0, 100.0, 25.0]),
            verbs: vec![0, 1, 1, 4], points: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]],
        };
        let n = Node::Fill(std::sync::Arc::new(p.clone()));
        assert_eq!(n.rect(), Rect::new(10.0, 20.0, 20.0, 5.0), "bounds under the affine, clipped");
        let Node::Fill(q) = n.to_group(crate::geom::Point::new(10.0, 20.0), 2.0) else { unreachable!() };
        assert_eq!(q.transform, [4.0, 0.0, 0.0, 4.0, 0.0, 0.0]);
        assert_eq!(q.clip, Some([-20.0, -40.0, 180.0, 10.0]));
    }
}
