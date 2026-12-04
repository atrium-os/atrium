//! Fresco-safe vector renderer obeying all 6 userspace rules
//! (`docs/spec/officina-diagram.md` §6.2):
//!
//! 1. Full 2D group affines composed in `f64` before lowering to wire `f32`.
//! 2. Dedicated `f64` viewport camera (`10%..=800%`) with spatial frustum culling
//!    and bounded local `FillParams.points` (`|coord| <= FILL_MAX_COORD = 32,768.0`),
//!    carrying shape-to-window affines in `FillParams.transform` (activating
//!    Pergola's `ATRIUM_CORE_FILL_TRANSFORM` fast path).
//! 3. Active isolation depth tracking (`ISOLATE_DEPTH = 4` ceiling): flattens
//!    excess group opacities before depth 4 so `ALPHA_MASK` subtrees never vanish.
//! 4. Adaptively coarsened batched snap grid (`< 8 px` pitch doubles step, emitted
//!    as 1–2 `FillParams`).
//! 5. Rotated text via `Node::Glyphs { turn }` guarded by `TURN_MIN_DET = 1/4096`
//!    and skipping sub-`1 px` text.
//! 6. Viewport-capped (`<= 4096x4096`) rotated/cropped raster image cache.

use std::sync::Arc;

use fresco_protocol::{FillPaint, FillParams, TextureXfParams, FILL_MAX_COORD};
use officina_diagram::diff::{ChangeKind, DiffHighlight};
use officina_diagram::dimension::{
    format_dimension_length_for_page, measured_page_distance, page_scale_ratio, DimensionKind,
    DimensionUnit, CELL_DIM_KIND,
};
use officina_diagram::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::geom::{apply, mul, shape_to_parent, Affine2D, FillRule, PathStep};
use officina_diagram::guides::GuideLine;
use officina_diagram::model::{
    Diagram, GeomRow, GuideAxis, LineCap, LineJoin, Page, Rgba, Shape, ShapeId,
};
use officina_diagram::path_edit::{extract_editable_vertices, HandleKind};
use officina_diagram::routing;
use officina_diagram::units::PT_PER_IN;
use officina_text::layout::Fonts;
use officina_text::paint::Item as TextPaintItem;
use pergola::geom::{Axis, Point, Rect};
use pergola::glyphs::Glyph as PGlyph;
use pergola::node::{Node, TextStyle};
use pergola::shape::{Cap, Join, Paint, PathData, Shape as PShape, Stroke as PStroke};
use pergola::theme::{font, Weight};
use pergola::view::Ctx;
use pergola::Color;
use pergola_document::Faces;

/// Minimum allowed zoom (`10%`, §6.2 Rule 2).
pub const MIN_ZOOM: f64 = 0.10;
/// Maximum allowed zoom (`800%`, §6.2 Rule 2).
pub const MAX_ZOOM: f64 = 8.0;
/// Safe local coordinate ceiling before splitting/normalizing (headroom under `32,768.0`).
pub const SAFE_LOCAL_COORD: f64 = 30_000.0;
/// Safe isolated group stack depth (strictly below `fresco_compute::ISOLATE_DEPTH = 4`).
pub const MAX_SAFE_ISOLATE_DEPTH: u32 = 3;
/// Minimum absolute determinant for `ATRIUM_TEXT_GLYPH_TURN` (`fresco-compute`).
pub const TURN_MIN_DET: f32 = 1.0 / 4096.0;
/// Maximum entry magnitude for `ATRIUM_TEXT_GLYPH_TURN`.
pub const TURN_MAX: f32 = 64.0;
/// Ruler thickness in logical px.
pub const RULER_SIZE: f32 = 22.0;
/// Hard per-frame budget for canvas scene ops (leaves >= 1,000 ops headroom for UI
/// chrome so total resident Fresco ops stay strictly `< 8,000`, spec §8).
pub const MAX_CANVAS_OPS: usize = 7_000;

/// Converts sRGB `0xRRGGBBAA` to Pergola linear [`Color`].
pub fn rgba(c: Rgba) -> Color {
    let to_lin = |v: u32| {
        let f = v as f32 / 255.0;
        if f <= 0.040_45 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        }
    };
    Color::rgba(
        to_lin((c >> 24) & 0xFF),
        to_lin((c >> 16) & 0xFF),
        to_lin((c >> 8) & 0xFF),
        (c & 0xFF) as f32 / 255.0,
    )
}

/// Converts sRGB `0xRRGGBB` to opaque Pergola linear [`Color`].
pub fn rgb(c: u32) -> Color {
    rgba((c << 8) | 0xFF)
}

/// Dedicated `f64` pan/zoom camera (`10%..=800%`, §6.2 Rule 2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    /// Zoom factor (`1.0` = `100%`, where `1 pt = 1 logical px` at 72 dpi, or 96/72 = 1.333x).
    /// We use `1.0` = `96 px / in` (`4/3 px per pt`) so 100% matches standard desktop scale.
    pub zoom: f64,
    /// Page-point `(0, 0)` origin X in window logical pixels.
    pub origin_x: f64,
    /// Page-point `(0, 0)` origin Y in window logical pixels.
    pub origin_y: f64,
    /// Canvas viewport rectangle in window logical pixels (excluding rulers).
    pub viewport: Rect,
}

impl Default for Camera {
    fn default() -> Self {
        Camera {
            zoom: 1.0,
            origin_x: 60.0,
            origin_y: 40.0,
            viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
        }
    }
}

impl Camera {
    /// Pixels per point at the current zoom (`96/72 * zoom`).
    #[inline]
    pub fn px_per_pt(&self) -> f64 {
        (96.0 / PT_PER_IN) * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }

    /// Pixels per inch at the current zoom (`96 * zoom`).
    #[inline]
    pub fn px_per_in(&self) -> f64 {
        96.0 * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }

    /// Clamps and sets zoom, keeping the page point under `pivot_screen` stationary.
    pub fn zoom_at(&mut self, new_zoom: f64, pivot_screen: Point) {
        let clamped = if new_zoom.is_finite() {
            new_zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        let (pt_x, pt_y) = self.screen_to_pt(pivot_screen);
        self.zoom = clamped;
        let k = self.px_per_pt();
        self.origin_x = pivot_screen.x as f64 - pt_x * k;
        self.origin_y = pivot_screen.y as f64 - pt_y * k;
    }

    /// Fits a `(page_w_in x page_h_in)` page comfortably inside `self.viewport`.
    pub fn fit_page(&mut self, page_w_in: f64, page_h_in: f64) {
        let pw = (page_w_in * PT_PER_IN).max(1.0);
        let ph = (page_h_in * PT_PER_IN).max(1.0);
        let vw = (self.viewport.w() as f64 - 48.0).max(64.0);
        let vh = (self.viewport.h() as f64 - 48.0).max(64.0);
        let k = (vw / pw).min(vh / ph);
        self.zoom = (k * PT_PER_IN / 96.0).clamp(MIN_ZOOM, MAX_ZOOM);
        let k_eff = self.px_per_pt();
        self.origin_x = self.viewport.x() as f64 + (self.viewport.w() as f64 - pw * k_eff) * 0.5;
        self.origin_y = self.viewport.y() as f64 + (self.viewport.h() as f64 - ph * k_eff) * 0.5;
    }

    /// Centers `self.viewport` on page-inch coordinate `(x_in, y_in)` (Visio Y-up), keeping current zoom.
    pub fn center_on_in(&mut self, page_h_in: f64, x_in: f64, y_in: f64) {
        if !page_h_in.is_finite() || !x_in.is_finite() || !y_in.is_finite() {
            return;
        }
        let k = self.px_per_pt();
        let x_pt = x_in * PT_PER_IN;
        let y_pt = (page_h_in - y_in) * PT_PER_IN;
        let cx = self.viewport.x() as f64 + self.viewport.w() as f64 * 0.5;
        let cy = self.viewport.y() as f64 + self.viewport.h() as f64 * 0.5;
        self.origin_x = cx - x_pt * k;
        self.origin_y = cy - y_pt * k;
    }

    /// Maps page-space points `(x_pt, y_pt)` (top-left Y-down) to window logical pixels.
    #[inline]
    pub fn pt_to_screen(&self, x_pt: f64, y_pt: f64) -> Point {
        let k = self.px_per_pt();
        Point::new(
            (self.origin_x + x_pt * k) as f32,
            (self.origin_y + y_pt * k) as f32,
        )
    }

    /// Maps window logical pixels to page-space points (top-left Y-down).
    #[inline]
    pub fn screen_to_pt(&self, p: Point) -> (f64, f64) {
        let k = self.px_per_pt().max(1e-9);
        ((p.x as f64 - self.origin_x) / k, (p.y as f64 - self.origin_y) / k)
    }

    /// Maps Visio page inches (bottom-left Y-up) to window logical pixels.
    #[inline]
    pub fn in_to_screen(&self, page_h_in: f64, x_in: f64, y_in: f64) -> Point {
        self.pt_to_screen(x_in * PT_PER_IN, (page_h_in - y_in) * PT_PER_IN)
    }

    /// Maps window logical pixels to Visio page inches (bottom-left Y-up).
    #[inline]
    pub fn screen_to_in(&self, page_h_in: f64, p: Point) -> (f64, f64) {
        let (x_pt, y_pt) = self.screen_to_pt(p);
        (x_pt / PT_PER_IN, page_h_in - y_pt / PT_PER_IN)
    }

    /// Page-point to screen-pixel 2D affine matrix `[k, 0, 0, k, ox, oy]`.
    #[inline]
    pub fn pt_to_screen_xform(&self) -> Affine2D {
        let k = self.px_per_pt();
        [k, 0.0, 0.0, k, self.origin_x, self.origin_y]
    }

    /// Visible page-point bounds `[min_x, min_y, max_x, max_y]` expanded by `margin_px`.
    pub fn visible_pt_bounds(&self, margin_px: f64) -> [f64; 4] {
        let (x0, y0) = self.screen_to_pt(Point::new(
            (self.viewport.x() as f64 - margin_px) as f32,
            (self.viewport.y() as f64 - margin_px) as f32,
        ));
        let (x1, y1) = self.screen_to_pt(Point::new(
            (self.viewport.x() as f64 + self.viewport.w() as f64 + margin_px) as f32,
            (self.viewport.y() as f64 + self.viewport.h() as f64 + margin_px) as f32,
        ));
        [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]
    }
}

/// Telemetry collected per render pass for headless invariant verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub fills_emitted: usize,
    pub paths_culled: usize,
    pub paths_clipped: usize,
    pub max_isolate_depth: u32,
    pub flattened_groups: usize,
    pub grid_fills: usize,
    pub canvas_ops_emitted: usize,
    pub minimap_ops_emitted: usize,
    pub cache_hit: bool,
}

/// Cached `DrawItem` display list + precomputed page-point AABBs for a single page.
///
/// Reused across pure pan/zoom frames (invalidated only on `doc_key`, `page_idx`,
/// or `doc.generation` change) so 2,000-shape pan/zoom frames skip `draw_page`
/// completely and viewport-cull in sub-millisecond time.
#[derive(Default)]
pub struct DisplayListCache {
    pub valid: bool,
    pub doc_key: u64,
    pub page_idx: usize,
    pub generation: u64,
    pub items: Vec<DrawItem>,
    pub item_aabbs: Vec<Option<[f64; 4]>>,
    pub hits: u64,
    pub misses: u64,
}

impl DisplayListCache {
    /// Returns cached `(items, item_aabbs)` and whether it was a cache hit, rebuilding
    /// only when `(doc_key, page_idx, generation)` changed.
    pub fn get_or_build(
        &mut self,
        doc_key: u64,
        doc: &Diagram,
        page_idx: usize,
        generation: u64,
        fonts: &dyn Fonts,
    ) -> (&[DrawItem], &[Option<[f64; 4]>], bool) {
        if self.valid
            && self.doc_key == doc_key
            && self.page_idx == page_idx
            && self.generation == generation
        {
            self.hits = self.hits.saturating_add(1);
            return (&self.items, &self.item_aabbs, true);
        }
        let draw_opts = DrawOptions {
            page_fill: None,
            ..DrawOptions::default()
        };
        self.items = draw_page(doc, page_idx, fonts, &draw_opts);
        self.item_aabbs = self.items.iter().map(draw_item_aabb_pt).collect();
        self.valid = true;
        self.doc_key = doc_key;
        self.page_idx = page_idx;
        self.generation = generation;
        self.misses = self.misses.saturating_add(1);
        (&self.items, &self.item_aabbs, false)
    }

    pub fn invalidate(&mut self) {
        self.valid = false;
        self.generation = 0;
        self.items.clear();
        self.item_aabbs.clear();
    }
}

fn draw_item_aabb_pt(item: &DrawItem) -> Option<[f64; 4]> {
    match item {
        DrawItem::Path { steps, stroke, .. } => {
            let mut b = steps_aabb(steps)?;
            let pad = stroke.as_ref().map_or(2.0, |s| s.width_pt * 2.0 + 2.0);
            b[0] -= pad;
            b[1] -= pad;
            b[2] += pad;
            b[3] += pad;
            Some(b)
        }
        DrawItem::Image { xf, w_pt, h_pt, .. } => {
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            for (lx, ly) in [(0.0, 0.0), (*w_pt, 0.0), (*w_pt, *h_pt), (0.0, *h_pt)] {
                let (px, py) = apply(xf, lx, ly);
                if px.is_finite() && py.is_finite() {
                    x0 = x0.min(px);
                    y0 = y0.min(py);
                    x1 = x1.max(px);
                    y1 = y1.max(py);
                }
            }
            (x0.is_finite() && x1.is_finite()).then_some([x0, y0, x1, y1])
        }
        DrawItem::Text { xf, items, .. } => {
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            let mut push = |lx: f64, ly: f64| {
                let (px, py) = apply(xf, lx, ly);
                if px.is_finite() && py.is_finite() {
                    x0 = x0.min(px);
                    y0 = y0.min(py);
                    x1 = x1.max(px);
                    y1 = y1.max(py);
                }
            };
            for ti in items {
                match ti {
                    TextPaintItem::Glyphs(r) => {
                        let rx = r.x as f64;
                        let ry = r.y as f64;
                        let sz = (r.size as f64).max(1.0);
                        let max_dx = r
                            .glyphs
                            .iter()
                            .map(|g| g.x as f64)
                            .fold(0.0f64, f64::max)
                            + sz * 2.0;
                        push(rx, ry - sz * 1.2);
                        push(rx + max_dx, ry + sz * 0.5);
                    }
                    TextPaintItem::Rect { x, y, w, h, .. } => {
                        let (rx, ry, rw, rh) = (*x as f64, *y as f64, *w as f64, *h as f64);
                        push(rx, ry);
                        push(rx + rw, ry);
                        push(rx + rw, ry + rh);
                        push(rx, ry + rh);
                    }
                    _ => {}
                }
            }
            (x0.is_finite() && x1.is_finite()).then_some([x0 - 16.0, y0 - 16.0, x1 + 16.0, y1 + 16.0])
        }
        DrawItem::PushGroup { .. } | DrawItem::PopGroup => None,
    }
}

/// Interactive handle kind on a selected 1D connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorHandleKind {
    Begin,
    End,
    ManualWaypoint(usize),
    SegmentMidpoint(usize),
}

/// One draggable handle on a selected 1D connector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectorHandle {
    pub kind: ConnectorHandleKind,
    pub page_in: (f64, f64),
    pub screen: Point,
}

/// Overlay state passed into [`render_overlays`].
#[derive(Debug, Clone, Default)]
pub struct OverlayState {
    pub selected: Vec<ShapeId>,
    pub editing_group: Option<ShapeId>,
    pub show_ports: bool,
    pub hover_port: Option<(ShapeId, usize)>,
    pub hover_shape: Option<ShapeId>,
    pub hover_dynamic_shape: Option<ShapeId>,
    pub smart_guides: Vec<GuideLine>,
    pub marquee: Option<(Point, Point)>,
    pub live_connector_pts: Vec<(f64, f64)>,
    pub live_freehand_pts: Vec<(f64, f64)>,
    pub live_dimension: Option<((f64, f64), (f64, f64), DimensionKind)>,
    pub vertex_edit_shape: Option<ShapeId>,
    pub active_vertex: Option<(u32, usize, HandleKind)>,
    pub show_grid: bool,
    pub editing_text_shape: Option<ShapeId>,
    pub caret_screen: Option<(Point, f32)>,
    pub find_matches: Vec<ShapeId>,
    pub find_active: Option<ShapeId>,
    pub diff_highlights: Vec<DiffHighlight>,
}

struct GroupFrame {
    opacity: f32,
    wants_stack: bool,
    emitted_stack: bool,
    prev_alpha: f32,
}

fn ensure_pending_groups(
    ctx: &mut Ctx,
    viewport: Rect,
    group_stack: &mut [GroupFrame],
    isolate_depth: &mut u32,
    stats: &mut RenderStats,
) {
    for frame in group_stack.iter_mut() {
        if frame.wants_stack && !frame.emitted_stack {
            let mut stack = Node::stack(Axis::Vertical, viewport, 0.0);
            if let Node::Stack {
                opacity: ref mut st_op,
                isolate: ref mut st_iso,
                ..
            } = stack
            {
                *st_op = frame.opacity;
                *st_iso = true;
            }
            ctx.push(stack);
            frame.emitted_stack = true;
            *isolate_depth = isolate_depth.saturating_add(1);
            stats.max_isolate_depth = stats.max_isolate_depth.max(*isolate_depth);
            stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
        }
    }
}

/// Emits Pergola scene nodes for `items` into `ctx`, strictly enforcing all
/// 6 Fresco rendering rules (§6.2) and the §8 `< 8,000` resident-op budget.
pub fn render_display_list(
    ctx: &mut Ctx,
    doc: &Diagram,
    doc_key: u64,
    items: &[DrawItem],
    cam: &Camera,
) -> RenderStats {
    let aabbs: Vec<Option<[f64; 4]>> = items.iter().map(draw_item_aabb_pt).collect();
    render_display_list_cached(ctx, doc, doc_key, items, &aabbs, cam)
}

/// Emits Pergola scene nodes for cached `(items, item_aabbs)`, culling off-screen
/// primitives before emitting any `Node::Fill` / `Node::Glyphs` / `Node::Image` /
/// `Node::Stack` and enforcing `MAX_CANVAS_OPS` (`< 8,000` total resident ops).
pub fn render_display_list_cached(
    ctx: &mut Ctx,
    doc: &Diagram,
    doc_key: u64,
    items: &[DrawItem],
    item_aabbs: &[Option<[f64; 4]>],
    cam: &Camera,
) -> RenderStats {
    let mut stats = RenderStats::default();
    let vis = cam.visible_pt_bounds(64.0);
    let base_xf = cam.pt_to_screen_xform();
    let k = cam.px_per_pt();
    let clip_rect = [
        cam.viewport.x(),
        cam.viewport.y(),
        cam.viewport.x() + cam.viewport.w(),
        cam.viewport.y() + cam.viewport.h(),
    ];

    let mut faces: Option<Option<&Faces>> = None;
    let mut isolate_depth: u32 = 0;
    let mut planned_isolate_depth: u32 = 0;
    let mut eff_alpha: f32 = 1.0;
    let mut group_stack: Vec<GroupFrame> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let pre_aabb = item_aabbs.get(idx).copied().flatten();
        match item {
            DrawItem::PushGroup { opacity, .. } => {
                let op = opacity.clamp(0.0, 1.0);
                // A single-image opacity group folds directly into `Node::ImageXf::opacity`
                // without allocating an isolated offscreen render target.
                let single_image_group = matches!(
                    (items.get(idx + 1), items.get(idx + 2)),
                    (Some(DrawItem::Image { .. }), Some(DrawItem::PopGroup))
                );
                if planned_isolate_depth < MAX_SAFE_ISOLATE_DEPTH && !single_image_group {
                    planned_isolate_depth = planned_isolate_depth.saturating_add(1);
                    group_stack.push(GroupFrame {
                        opacity: op,
                        wants_stack: true,
                        emitted_stack: false,
                        prev_alpha: eff_alpha,
                    });
                } else {
                    // Rule 3: Flatten excess group opacity into leaf alpha so
                    // isolated/mask depth NEVER reaches `ISOLATE_DEPTH = 4`.
                    group_stack.push(GroupFrame {
                        opacity: op,
                        wants_stack: false,
                        emitted_stack: false,
                        prev_alpha: eff_alpha,
                    });
                    eff_alpha = (eff_alpha * op).clamp(0.0, 1.0);
                    if !single_image_group {
                        stats.flattened_groups = stats.flattened_groups.saturating_add(1);
                    }
                }
            }
            DrawItem::PopGroup => {
                if let Some(frame) = group_stack.pop() {
                    if frame.wants_stack {
                        planned_isolate_depth = planned_isolate_depth.saturating_sub(1);
                    }
                    if frame.emitted_stack {
                        ctx.pop();
                        isolate_depth = isolate_depth.saturating_sub(1);
                    }
                    eff_alpha = frame.prev_alpha;
                }
            }
            DrawItem::Path {
                steps,
                fill_rule,
                fill,
                stroke,
                ..
            } => {
                if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                    stats.paths_culled = stats.paths_culled.saturating_add(1);
                    continue;
                }
                let Some(padded_bbox) = pre_aabb.or_else(|| {
                    let mut b = steps_aabb(steps)?;
                    let pad = stroke.as_ref().map_or(2.0, |s| s.width_pt * 2.0 + 2.0);
                    b[0] -= pad;
                    b[1] -= pad;
                    b[2] += pad;
                    b[3] += pad;
                    Some(b)
                }) else {
                    continue;
                };
                // Spatial frustum culling (Rule 2): off-screen shapes emit zero Fresco nodes.
                if padded_bbox[2] < vis[0]
                    || padded_bbox[0] > vis[2]
                    || padded_bbox[3] < vis[1]
                    || padded_bbox[1] > vis[3]
                {
                    stats.paths_culled = stats.paths_culled.saturating_add(1);
                    continue;
                }
                let Some(bbox) = steps_aabb(steps) else {
                    continue;
                };
                let span_x = bbox[2] - bbox[0];
                let span_y = bbox[3] - bbox[1];
                let screen_w = span_x * k;
                let screen_h = span_y * k;
                // Skip invisible sub-pixel specks when zoomed far out.
                if screen_w < 0.75 && screen_h < 0.75 {
                    stats.paths_culled = stats.paths_culled.saturating_add(1);
                    continue;
                }

                // Rule 2: keep `FillParams.points` in bounded local coordinates shifted
                // to the path's own origin (or viewport-clipped if the path span exceeds
                // `SAFE_LOCAL_COORD`), and carry the composed affine in `FillParams.transform`.
                let (work_steps, origin_x, origin_y) =
                    if span_x > SAFE_LOCAL_COORD || span_y > SAFE_LOCAL_COORD {
                        stats.paths_clipped = stats.paths_clipped.saturating_add(1);
                        let clipped = clip_steps_to_rect(steps, vis);
                        let cb = steps_aabb(&clipped).unwrap_or(vis);
                        (clipped, cb[0], cb[1])
                    } else {
                        (steps.clone(), bbox[0], bbox[1])
                    };

                let local_bbox =
                    steps_aabb(&work_steps).unwrap_or([origin_x, origin_y, origin_x, origin_y]);
                let local_max_span = (local_bbox[2] - origin_x)
                    .abs()
                    .max((local_bbox[3] - origin_y).abs())
                    .max(1.0);
                let local_scale = if local_max_span > SAFE_LOCAL_COORD {
                    SAFE_LOCAL_COORD / local_max_span
                } else {
                    1.0
                };

                let mut pd = PathData::new();
                for &st in &work_steps {
                    let map_pt = |x: f64, y: f64| -> (f32, f32) {
                        let lx = ((x - origin_x) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD);
                        let ly = ((y - origin_y) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD);
                        (lx as f32, ly as f32)
                    };
                    pd = match st {
                        PathStep::MoveTo(x, y) => {
                            let (a, b) = map_pt(x, y);
                            pd.move_to(a, b)
                        }
                        PathStep::LineTo(x, y) => {
                            let (a, b) = map_pt(x, y);
                            pd.line_to(a, b)
                        }
                        PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                            let (a, b) = map_pt(x1, y1);
                            let (c, d) = map_pt(x2, y2);
                            let (e, f) = map_pt(x3, y3);
                            pd.cubic_to(a, b, c, d, e, f)
                        }
                        PathStep::Close => pd.close(),
                    };
                }

                // Composed local-to-window affine (f64 -> f32) for `FillParams.transform`.
                let s_eff = k / local_scale;
                let tx = cam.origin_x + origin_x * k;
                let ty = cam.origin_y + origin_y * k;
                let affine: [f32; 6] = [s_eff as f32, 0.0, 0.0, s_eff as f32, tx as f32, ty as f32];

                let mut sh = PShape::new(pd).transform(affine).opacity(eff_alpha);
                if *fill_rule == FillRule::EvenOdd {
                    sh = sh.even_odd();
                }
                let has_fill = if let Some(fp) = fill {
                    if let Some(p) = convert_paint(fp, origin_x, origin_y, local_scale) {
                        sh = sh.fill(p);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                // When zoomed far out on dense diagrams (tiny filled boxes < 6 px, or nearing op cap),
                // drop redundant hairline strokes on filled shapes to keep resident ops well under 8,000.
                let drop_tiny_stroke = has_fill
                    && (screen_w.max(screen_h) < 6.0
                        || stats.canvas_ops_emitted + 2_000 >= MAX_CANVAS_OPS);
                if let Some(st) = stroke {
                    if !drop_tiny_stroke {
                        let min_local_w = (0.75 / s_eff.max(1e-6)).max(0.05);
                        let w_local = (st.width_pt * local_scale).max(min_local_w) as f32;
                        let mut pst = PStroke::new(Paint::Solid(rgba(st.color)), w_local);
                        pst.cap = match st.cap {
                            LineCap::Butt => Cap::Butt,
                            LineCap::Round => Cap::Round,
                            LineCap::Square => Cap::Square,
                        };
                        pst.join = match st.join {
                            LineJoin::Miter => Join::Miter,
                            LineJoin::Round => Join::Round,
                            LineJoin::Bevel => Join::Bevel,
                        };
                        pst.miter_limit = st.miter_limit.clamp(1.0, 32.0) as f32;
                        if let Some((lens, phase)) = dash_lengths_pt(&st.dash, st.width_pt) {
                            let scaled: Vec<f32> = lens
                                .into_iter()
                                .map(|v| ((v * local_scale) as f32).max(0.1))
                                .collect();
                            if !scaled.is_empty() {
                                pst.dash = Some((scaled, (phase * local_scale) as f32));
                            }
                        }
                        sh = sh.stroke(pst);
                    }
                }

                let fills = sh.fills();
                if !fills.is_empty() {
                    ensure_pending_groups(
                        ctx,
                        cam.viewport,
                        &mut group_stack,
                        &mut isolate_depth,
                        &mut stats,
                    );
                }
                for mut fp in fills {
                    if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                        break;
                    }
                    fp.clip = Some(clip_rect);
                    if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                        ctx.add(Node::Fill(Arc::new(fp)));
                        stats.fills_emitted = stats.fills_emitted.saturating_add(1);
                        stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                    }
                }
            }
            DrawItem::Image {
                media,
                xf,
                w_pt,
                h_pt,
                crop,
                ..
            } => {
                if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                    continue;
                }
                if let Some(b) = pre_aabb {
                    if b[2] < vis[0] || b[0] > vis[2] || b[3] < vis[1] || b[1] > vis[3] {
                        continue;
                    }
                }
                // Rule 6 + Wave 3: emit native Fresco `ATRIUM_CORE_TEXTURE_XF` (`Node::ImageXf`)
                // directly on the cached RGBA texture for rotated, flipped, UV-cropped,
                // semi-transparent, or viewport-clipped images without CPU pixel resampling.
                let screen_xf = mul(&base_xf, xf);
                match plan_image_emit(&screen_xf, *w_pt, *h_pt, *crop, eff_alpha, clip_rect) {
                    ImageEmitPlan::Skip => {}
                    ImageEmitPlan::Plain(rect) => {
                        if let Some(img) = crate::decode::decoded_image(doc, doc_key, *media) {
                            ensure_pending_groups(
                                ctx,
                                cam.viewport,
                                &mut group_stack,
                                &mut isolate_depth,
                                &mut stats,
                            );
                            ctx.add(Node::Image { rect, image: img });
                            stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                        }
                    }
                    ImageEmitPlan::TextureXf {
                        transform,
                        w,
                        h,
                        uv_rect,
                        opacity,
                        clip,
                    } => {
                        if let Some(img) = crate::decode::decoded_image(doc, doc_key, *media) {
                            ensure_pending_groups(
                                ctx,
                                cam.viewport,
                                &mut group_stack,
                                &mut isolate_depth,
                                &mut stats,
                            );
                            ctx.add(Node::ImageXf {
                                image: img,
                                transform,
                                w,
                                h,
                                uv_rect,
                                opacity,
                                clip,
                            });
                            stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                        }
                    }
                    ImageEmitPlan::FallbackClipped => {
                        if let Some((dst_rect, img)) = crate::decode::render_image_clipped(
                            doc,
                            doc_key,
                            *media,
                            &screen_xf,
                            *w_pt,
                            *h_pt,
                            *crop,
                            cam.viewport,
                            eff_alpha,
                        ) {
                            ensure_pending_groups(
                                ctx,
                                cam.viewport,
                                &mut group_stack,
                                &mut isolate_depth,
                                &mut stats,
                            );
                            ctx.add(Node::Image {
                                rect: dst_rect,
                                image: img,
                            });
                            stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                        }
                    }
                }
            }
            DrawItem::Text { xf, items: titems, .. } => {
                if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                    continue;
                }
                if let Some(b) = pre_aabb {
                    if b[2] < vis[0] || b[0] > vis[2] || b[3] < vis[1] || b[1] > vis[3] {
                        continue;
                    }
                }
                // Rule 5: composed f64 text affine, skip sub-1px text, guard `TURN_MIN_DET`.
                let m = mul(&base_xf, xf);
                let s = m[0].hypot(m[1]);
                let det = m[0] * m[3] - m[1] * m[2];
                if !s.is_finite() || s <= 0.0 {
                    continue;
                }
                let turned = det > 0.0 && (m[1].abs() > 1e-9 || m[0] < 0.0);
                let turn = if turned {
                    let t = [
                        (m[0] / s) as f32,
                        (m[1] / s) as f32,
                        (m[2] / s) as f32,
                        (m[3] / s) as f32,
                    ];
                    let t_det = t[0] * t[3] - t[1] * t[2];
                    if t.iter().all(|v| v.is_finite() && v.abs() <= TURN_MAX)
                        && t_det.abs() >= TURN_MIN_DET
                    {
                        Some(t)
                    } else {
                        None
                    }
                } else {
                    None
                };

                for ti in titems {
                    if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                        break;
                    }
                    match ti {
                        TextPaintItem::Glyphs(r) => {
                            let sz_px = (r.size as f64 * s) as f32;
                            if !sz_px.is_finite() || sz_px < 1.5 {
                                continue;
                            }
                            let (gx, gy) = apply(&m, r.x as f64, r.y as f64);
                            if gx < cam.viewport.x() as f64 - 512.0
                                || gx > (cam.viewport.x() + cam.viewport.w()) as f64 + 512.0
                                || gy < cam.viewport.y() as f64 - 512.0
                                || gy > (cam.viewport.y() + cam.viewport.h()) as f64 + 512.0
                            {
                                continue;
                            }
                            let face_opt = (*faces.get_or_insert_with(|| Faces::shared().ok()))
                                .and_then(|fs| fs.get(r.face as usize));
                            let Some(face) = face_opt else { continue };
                            let run: Vec<PGlyph> = r
                                .glyphs
                                .iter()
                                .map(|g| PGlyph {
                                    id: g.id,
                                    dx: (g.x as f64 * s) as f32,
                                    dy: (g.dy as f64 * s) as f32,
                                })
                                .collect();
                            let mut col = rgb(r.color);
                            col.a *= eff_alpha;
                            ensure_pending_groups(
                                ctx,
                                cam.viewport,
                                &mut group_stack,
                                &mut isolate_depth,
                                &mut stats,
                            );
                            ctx.add(Node::Glyphs {
                                origin: Point::new(gx as f32, gy as f32),
                                face: face.clone(),
                                size: sz_px,
                                color: col,
                                glyphs: Arc::from(run),
                                turn,
                            });
                            stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                        }
                        TextPaintItem::Rect { x, y, w, h, color } => {
                            let mut col = rgb(*color);
                            col.a *= eff_alpha;
                            ensure_pending_groups(
                                ctx,
                                cam.viewport,
                                &mut group_stack,
                                &mut isolate_depth,
                                &mut stats,
                            );
                            if turn.is_some() {
                                let pts = [
                                    apply(&m, *x as f64, *y as f64),
                                    apply(&m, (*x + *w) as f64, *y as f64),
                                    apply(&m, (*x + *w) as f64, (*y + *h) as f64),
                                    apply(&m, *x as f64, (*y + *h) as f64),
                                ];
                                let ox = pts[0].0;
                                let oy = pts[0].1;
                                let p = PathData::new()
                                    .move_to(0.0, 0.0)
                                    .line_to((pts[1].0 - ox) as f32, (pts[1].1 - oy) as f32)
                                    .line_to((pts[2].0 - ox) as f32, (pts[2].1 - oy) as f32)
                                    .line_to((pts[3].0 - ox) as f32, (pts[3].1 - oy) as f32)
                                    .close();
                                for mut fp in PShape::new(p)
                                    .fill(Paint::Solid(col))
                                    .transform([1.0, 0.0, 0.0, 1.0, ox as f32, oy as f32])
                                    .fills()
                                {
                                    if stats.canvas_ops_emitted >= MAX_CANVAS_OPS {
                                        break;
                                    }
                                    fp.clip = Some(clip_rect);
                                    if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                                        ctx.add(Node::Fill(Arc::new(fp)));
                                        stats.fills_emitted = stats.fills_emitted.saturating_add(1);
                                        stats.canvas_ops_emitted =
                                            stats.canvas_ops_emitted.saturating_add(1);
                                    }
                                }
                            } else {
                                let (px, py) = apply(&m, *x as f64, *y as f64);
                                ctx.add(Node::Rect {
                                    rect: Rect::new(
                                        px as f32,
                                        py as f32,
                                        ((*w as f64 * s) as f32).max(1.0),
                                        ((*h as f64 * s) as f32).max(1.0),
                                    ),
                                    fill: col,
                                    radius: 0.0,
                                });
                                stats.canvas_ops_emitted = stats.canvas_ops_emitted.saturating_add(1);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // Balance any unclosed groups defensively.
    while let Some(frame) = group_stack.pop() {
        if frame.emitted_stack {
            ctx.pop();
        }
    }

    stats
}

enum ImageEmitPlan {
    Skip,
    Plain(Rect),
    TextureXf {
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    },
    FallbackClipped,
}

fn plan_image_emit(
    screen_xf: &Affine2D,
    w_pt: f64,
    h_pt: f64,
    crop: [f64; 4],
    eff_alpha: f32,
    clip_rect: [f32; 4],
) -> ImageEmitPlan {
    if !(w_pt.is_finite()
        && h_pt.is_finite()
        && w_pt > 0.0
        && h_pt > 0.0
        && screen_xf.iter().all(|v| v.is_finite())
        && eff_alpha.is_finite())
    {
        return ImageEmitPlan::Skip;
    }

    let opacity = eff_alpha.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return ImageEmitPlan::Skip;
    }

    let raw_det = screen_xf[0] * screen_xf[3] - screen_xf[1] * screen_xf[2];
    let sx = screen_xf[0].hypot(screen_xf[1]);
    let sy = screen_xf[2].hypot(screen_xf[3]);
    if !(raw_det.is_finite() && sx.is_finite() && sy.is_finite() && sx > 1e-9 && sy > 1e-9) {
        return ImageEmitPlan::Skip;
    }
    let unit_det = raw_det / (sx * sy);
    if !unit_det.is_finite() || unit_det.abs() < f64::from(TextureXfParams::MIN_DET) {
        return ImageEmitPlan::Skip;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (lx, ly) in [(0.0, 0.0), (w_pt, 0.0), (w_pt, h_pt), (0.0, h_pt)] {
        let (x, y) = apply(screen_xf, lx, ly);
        if !x.is_finite() || !y.is_finite() {
            return ImageEmitPlan::Skip;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }

    let vx0 = f64::from(clip_rect[0]);
    let vy0 = f64::from(clip_rect[1]);
    let vx1 = f64::from(clip_rect[2]);
    let vy1 = f64::from(clip_rect[3]);
    if max_x <= vx0 || min_x >= vx1 || max_y <= vy0 || min_y >= vy1 {
        return ImageEmitPlan::Skip;
    }
    if (max_x - min_x) < 0.5 && (max_y - min_y) < 0.5 {
        return ImageEmitPlan::Skip;
    }

    let cl = if crop[0].is_finite() { crop[0].clamp(0.0, 0.99) } else { 0.0 };
    let ct = if crop[1].is_finite() { crop[1].clamp(0.0, 0.99) } else { 0.0 };
    let cr = if crop[2].is_finite() { crop[2].clamp(0.0, 0.99) } else { 0.0 };
    let cb = if crop[3].is_finite() { crop[3].clamp(0.0, 0.99) } else { 0.0 };
    let u1 = (1.0 - cr).max(cl + 1e-4).min(1.0);
    let u0 = cl.min(u1);
    let v1 = (1.0 - cb).max(ct + 1e-4).min(1.0);
    let v0 = ct.min(v1);
    let uv_rect = [u0 as f32, v0 as f32, u1 as f32, v1 as f32];

    let has_crop = uv_rect[0] > 1e-5
        || uv_rect[1] > 1e-5
        || uv_rect[2] < 1.0 - 1e-5
        || uv_rect[3] < 1.0 - 1e-5;
    let is_axis_aligned_unflipped = screen_xf[1].abs() <= 1e-6
        && screen_xf[2].abs() <= 1e-6
        && screen_xf[0] > 0.0
        && screen_xf[3] > 0.0;
    let is_opaque = opacity >= 0.999;
    let fully_in_viewport = min_x >= vx0 && min_y >= vy0 && max_x <= vx1 && max_y <= vy1;

    if is_axis_aligned_unflipped && !has_crop && is_opaque && fully_in_viewport {
        return ImageEmitPlan::Plain(Rect::new(
            min_x as f32,
            min_y as f32,
            (max_x - min_x) as f32,
            (max_y - min_y) as f32,
        ));
    }

    let w_screen = w_pt * sx;
    let h_screen = h_pt * sy;
    // Factor out excess scale if local quad exceeds 8192 logical px (keeping 2x HiDPI under MAX_COORD).
    let q = (w_screen.max(h_screen) / 8_192.0).max(1.0);
    let transform = [
        ((screen_xf[0] / sx) * q) as f32,
        ((screen_xf[1] / sx) * q) as f32,
        ((screen_xf[2] / sy) * q) as f32,
        ((screen_xf[3] / sy) * q) as f32,
        screen_xf[4] as f32,
        screen_xf[5] as f32,
    ];
    let w = (w_screen / q) as f32;
    let h = (h_screen / q) as f32;

    let params_1x = TextureXfParams {
        slot_id: 1,
        transform,
        w,
        h,
        uv_rect,
        opacity,
        clip: Some(clip_rect),
    };
    let params_2x = TextureXfParams {
        slot_id: 1,
        transform: [
            transform[0],
            transform[1],
            transform[2],
            transform[3],
            transform[4] * 2.0,
            transform[5] * 2.0,
        ],
        w: w * 2.0,
        h: h * 2.0,
        uv_rect,
        opacity,
        clip: Some([
            clip_rect[0] * 2.0,
            clip_rect[1] * 2.0,
            clip_rect[2] * 2.0,
            clip_rect[3] * 2.0,
        ]),
    };

    if params_1x.validate().is_ok() && params_2x.validate().is_ok() {
        ImageEmitPlan::TextureXf {
            transform,
            w,
            h,
            uv_rect,
            opacity,
            clip: Some(clip_rect),
        }
    } else {
        ImageEmitPlan::FallbackClipped
    }
}

/// Emits the white page paper rectangle clipped to `cam.viewport`, painted
/// underneath both the snap grid and diagram shapes.
pub fn render_page_paper(ctx: &mut Ctx, page: &Page, cam: &Camera) {
    let vx = cam.viewport.x();
    let vy = cam.viewport.y();
    let vx1 = vx + cam.viewport.w();
    let vy1 = vy + cam.viewport.h();
    let p_tl = cam.in_to_screen(page.height_in, 0.0, page.height_in);
    let p_br = cam.in_to_screen(page.height_in, page.width_in, 0.0);
    let x0 = p_tl.x.max(vx);
    let y0 = p_tl.y.max(vy);
    let x1 = p_br.x.min(vx1);
    let y1 = p_br.y.min(vy1);
    if x1 > x0 && y1 > y0 {
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y0, x1 - x0, y1 - y0),
            fill: Color::rgba(1.0, 1.0, 1.0, 1.0),
            radius: 0.0,
        });
    }
}

/// Emits the adaptively coarsened snap grid into 1–2 batched `FillParams`
/// (Rule 4: coarsens whenever screen pitch `< 8 px`, bounded in local viewport coords).
pub fn render_snap_grid(
    ctx: &mut Ctx,
    page: &Page,
    cam: &Camera,
    stats: &mut RenderStats,
) {
    let base_in = page.grid_spacing_in.max(0.0625);
    let px_per_in = cam.px_per_in();
    let mut step_in = base_in;
    for _ in 0..16 {
        if step_in * px_per_in >= 8.0 {
            break;
        }
        step_in *= 2.0;
    }

    let vx = cam.viewport.x() as f64;
    let vy = cam.viewport.y() as f64;
    let vw = cam.viewport.w() as f64;
    let vh = cam.viewport.h() as f64;
    if vw <= 1.0 || vh <= 1.0 {
        return;
    }

    // Intersect visible grid bounds with the page rectangle.
    let p_tl = cam.in_to_screen(page.height_in, 0.0, page.height_in);
    let p_br = cam.in_to_screen(page.height_in, page.width_in, 0.0);
    let gx0 = (p_tl.x as f64).max(vx);
    let gy0 = (p_tl.y as f64).max(vy);
    let gx1 = (p_br.x as f64).min(vx + vw);
    let gy1 = (p_br.y as f64).min(vy + vh);
    if gx1 <= gx0 + 1.0 || gy1 <= gy0 + 1.0 {
        return;
    }

    let (vis_x0_in, _) = cam.screen_to_in(page.height_in, Point::new(gx0 as f32, gy0 as f32));
    let (vis_x1_in, _) = cam.screen_to_in(page.height_in, Point::new(gx1 as f32, gy0 as f32));
    let (_, vis_y1_in) = cam.screen_to_in(page.height_in, Point::new(gx0 as f32, gy0 as f32));
    let (_, vis_y0_in) = cam.screen_to_in(page.height_in, Point::new(gx0 as f32, gy1 as f32));

    let mut pd = PathData::new();
    let mut lines = 0usize;
    const MAX_GRID_LINES: usize = 512;

    let start_ix = (vis_x0_in / step_in).floor() as i64;
    let end_ix = (vis_x1_in / step_in).ceil() as i64;
    let y0_l = (gy0 - vy).clamp(0.0, SAFE_LOCAL_COORD) as f32;
    let y1_l = (gy1 - vy).clamp(0.0, SAFE_LOCAL_COORD) as f32;
    for ix in start_ix..=end_ix {
        if lines >= MAX_GRID_LINES {
            break;
        }
        let x_in = ix as f64 * step_in;
        if x_in < 0.0 || x_in > page.width_in {
            continue;
        }
        let sx = cam.in_to_screen(page.height_in, x_in, 0.0).x as f64 - vx;
        if sx < 0.0 || sx > vw {
            continue;
        }
        let lx = sx.clamp(0.0, SAFE_LOCAL_COORD) as f32;
        pd = pd
            .move_to(lx, y0_l)
            .line_to(lx + 1.0, y0_l)
            .line_to(lx + 1.0, y1_l)
            .line_to(lx, y1_l)
            .close();
        lines += 1;
    }

    let start_iy = (vis_y0_in / step_in).floor() as i64;
    let end_iy = (vis_y1_in / step_in).ceil() as i64;
    let x0_l = (gx0 - vx).clamp(0.0, SAFE_LOCAL_COORD) as f32;
    let x1_l = (gx1 - vx).clamp(0.0, SAFE_LOCAL_COORD) as f32;
    for iy in start_iy..=end_iy {
        if lines >= MAX_GRID_LINES * 2 {
            break;
        }
        let y_in = iy as f64 * step_in;
        if y_in < 0.0 || y_in > page.height_in {
            continue;
        }
        let sy = cam.in_to_screen(page.height_in, 0.0, y_in).y as f64 - vy;
        if sy < 0.0 || sy > vh {
            continue;
        }
        let ly = sy.clamp(0.0, SAFE_LOCAL_COORD) as f32;
        pd = pd
            .move_to(x0_l, ly)
            .line_to(x1_l, ly)
            .line_to(x1_l, ly + 1.0)
            .line_to(x0_l, ly + 1.0)
            .close();
        lines += 1;
    }

    if !pd.verbs.is_empty() {
        let grid_col = Color::rgba(0.55, 0.60, 0.68, 0.22);
        let fills = PShape::new(pd)
            .fill(Paint::Solid(grid_col))
            .transform([1.0, 0.0, 0.0, 1.0, vx as f32, vy as f32])
            .fills();
        for mut fp in fills {
            fp.clip = Some([
                cam.viewport.x(),
                cam.viewport.y(),
                cam.viewport.x() + cam.viewport.w(),
                cam.viewport.y() + cam.viewport.h(),
            ]);
            if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                ctx.add(Node::Fill(Arc::new(fp)));
                stats.grid_fills = stats.grid_fills.saturating_add(1);
                stats.fills_emitted = stats.fills_emitted.saturating_add(1);
            }
        }
    }
}

/// Emits horizontal and vertical scaled rulers along the top and left of the canvas area.
pub fn render_rulers(ctx: &mut Ctx, page: &Page, cam: &Camera, outer: Rect) {
    let t = ctx.theme;
    let scale_ratio = if page.page_scale.abs() > 1e-9 {
        page.drawing_scale / page.page_scale
    } else {
        1.0
    };
    let px_per_in = cam.px_per_in();
    let mut step_in = 1.0;
    while step_in * px_per_in < 48.0 {
        step_in *= 2.0;
    }
    while step_in * px_per_in > 140.0 && step_in > 0.125 {
        step_in *= 0.5;
    }

    // Corner box + horizontal ruler + vertical ruler backgrounds.
    ctx.add(Node::Rect {
        rect: Rect::new(outer.x(), outer.y(), RULER_SIZE, RULER_SIZE),
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(outer.x() + RULER_SIZE, outer.y(), (outer.w() - RULER_SIZE).max(0.0), RULER_SIZE),
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(outer.x(), outer.y() + RULER_SIZE, RULER_SIZE, (outer.h() - RULER_SIZE).max(0.0)),
        fill: t.bg_surface(),
        radius: 0.0,
    });

    let label_style = TextStyle {
        family: font::MONO.into(),
        size: 9.0,
        weight: Weight::Regular,
        color: t.text_secondary(),
    };
    let tick_col = t.border_strong();

    // Horizontal ticks.
    let (vis_x0, _) = cam.screen_to_in(page.height_in, Point::new(cam.viewport.x(), cam.viewport.y()));
    let (vis_x1, _) = cam.screen_to_in(page.height_in, Point::new(cam.viewport.x() + cam.viewport.w(), cam.viewport.y()));
    let sx0 = (vis_x0 / step_in).floor() as i64;
    let sx1 = (vis_x1 / step_in).ceil() as i64;
    for ix in sx0..=sx1.min(sx0 + 64) {
        let x_in = ix as f64 * step_in;
        let sx = cam.in_to_screen(page.height_in, x_in, 0.0).x;
        if sx < cam.viewport.x() || sx > cam.viewport.x() + cam.viewport.w() {
            continue;
        }
        ctx.add(Node::Path {
            p0: (sx, outer.y() + RULER_SIZE - 6.0),
            p1: (sx, outer.y() + RULER_SIZE),
            width: 1.0,
            color: tick_col,
        });
        let val = x_in * scale_ratio;
        let lbl = if (val - val.round()).abs() < 1e-3 {
            format!("{}", val.round() as i64)
        } else {
            format!("{val:.1}")
        };
        ctx.add(Node::Text {
            rect: Rect::new(sx + 2.0, outer.y() + 3.0, 36.0, 12.0),
            content: lbl,
            style: label_style.clone(),
        });
    }

    // Vertical ticks.
    let (_, vis_y1) = cam.screen_to_in(page.height_in, Point::new(cam.viewport.x(), cam.viewport.y()));
    let (_, vis_y0) = cam.screen_to_in(page.height_in, Point::new(cam.viewport.x(), cam.viewport.y() + cam.viewport.h()));
    let sy0 = (vis_y0 / step_in).floor() as i64;
    let sy1 = (vis_y1 / step_in).ceil() as i64;
    for iy in sy0..=sy1.min(sy0 + 64) {
        let y_in = iy as f64 * step_in;
        let sy = cam.in_to_screen(page.height_in, 0.0, y_in).y;
        if sy < cam.viewport.y() || sy > cam.viewport.y() + cam.viewport.h() {
            continue;
        }
        ctx.add(Node::Path {
            p0: (outer.x() + RULER_SIZE - 6.0, sy),
            p1: (outer.x() + RULER_SIZE, sy),
            width: 1.0,
            color: tick_col,
        });
        let val = y_in * scale_ratio;
        let lbl = if (val - val.round()).abs() < 1e-3 {
            format!("{}", val.round() as i64)
        } else {
            format!("{val:.1}")
        };
        ctx.add(Node::Text {
            rect: Rect::new(outer.x() + 2.0, sy + 2.0, RULER_SIZE - 4.0, 12.0),
            content: lbl,
            style: label_style.clone(),
        });
    }
}

/// Emits interactive canvas overlays (smart guides, selection box, 8 resize handles,
/// rotate handle, yellow control handles, connection-point port rings, rubber-band
/// marquee, live connector routing preview, and inline text caret).
pub fn render_overlays(
    ctx: &mut Ctx,
    page: &Page,
    cam: &Camera,
    ov: &OverlayState,
) {
    let accent = ctx.theme.accent_bg();
    let white = Color::rgba(1.0, 1.0, 1.0, 1.0);
    let guide_col = rgb(0xDB2777);
    let port_col = rgb(0x0284C7);
    let yellow_ctrl = rgb(0xF59E0B);

    // 1. Smart alignment & equal-spacing guides (magenta hairlines + spacing ticks).
    for g in &ov.smart_guides {
        match g {
            GuideLine::Align {
                axis,
                pos_in,
                start_in,
                end_in,
            } => {
                let (p0, p1) = match axis {
                    GuideAxis::Vertical => (
                        cam.in_to_screen(page.height_in, *pos_in, *start_in),
                        cam.in_to_screen(page.height_in, *pos_in, *end_in),
                    ),
                    GuideAxis::Horizontal => (
                        cam.in_to_screen(page.height_in, *start_in, *pos_in),
                        cam.in_to_screen(page.height_in, *end_in, *pos_in),
                    ),
                };
                ctx.add(Node::Path {
                    p0: (p0.x, p0.y),
                    p1: (p1.x, p1.y),
                    width: 1.0,
                    color: guide_col,
                });
            }
            GuideLine::EqualSpacing { axis, gap_in, spans } => {
                for &(s0, s1, cross) in spans.iter().take(16) {
                    let (p0, p1) = match axis {
                        GuideAxis::Horizontal => (
                            cam.in_to_screen(page.height_in, s0, cross),
                            cam.in_to_screen(page.height_in, s1, cross),
                        ),
                        GuideAxis::Vertical => (
                            cam.in_to_screen(page.height_in, cross, s0),
                            cam.in_to_screen(page.height_in, cross, s1),
                        ),
                    };
                    ctx.add(Node::Path {
                        p0: (p0.x, p0.y),
                        p1: (p1.x, p1.y),
                        width: 1.0,
                        color: guide_col,
                    });
                    // Perpendicular end-ticks (`4 px` each side).
                    match axis {
                        GuideAxis::Horizontal => {
                            ctx.add(Node::Path {
                                p0: (p0.x, p0.y - 4.0),
                                p1: (p0.x, p0.y + 4.0),
                                width: 1.0,
                                color: guide_col,
                            });
                            ctx.add(Node::Path {
                                p0: (p1.x, p1.y - 4.0),
                                p1: (p1.x, p1.y + 4.0),
                                width: 1.0,
                                color: guide_col,
                            });
                        }
                        GuideAxis::Vertical => {
                            ctx.add(Node::Path {
                                p0: (p0.x - 4.0, p0.y),
                                p1: (p0.x + 4.0, p0.y),
                                width: 1.0,
                                color: guide_col,
                            });
                            ctx.add(Node::Path {
                                p0: (p1.x - 4.0, p1.y),
                                p1: (p1.x + 4.0, p1.y),
                                width: 1.0,
                                color: guide_col,
                            });
                        }
                    }
                    let span_px = (p1.x - p0.x).hypot(p1.y - p0.y);
                    if span_px >= 28.0 && gap_in.is_finite() {
                        let mx = (p0.x + p1.x) * 0.5;
                        let my = (p0.y + p1.y) * 0.5;
                        ctx.add(Node::Text {
                            rect: Rect::new(mx - 18.0, my - 13.0, 36.0, 12.0),
                            content: format!("{gap_in:.2}\""),
                            style: TextStyle {
                                family: font::MONO.into(),
                                size: 9.0,
                                weight: Weight::Semibold,
                                color: guide_col,
                            },
                        });
                    }
                }
            }
        }
    }

    // 1b. Smart Find & Replace match highlights (bounded to visible viewport).
    if !ov.find_matches.is_empty() {
        let mut match_fill = rgb(0xF59E0B);
        match_fill.a = 0.16;
        let match_border = rgb(0xD97706);
        let mut active_fill = rgb(0xEA580C);
        active_fill.a = 0.22;
        let active_border = rgb(0xEA580C);
        for &sid in ov.find_matches.iter().take(256) {
            let Some(sb) = shape_screen_aabb(page, sid, cam) else {
                continue;
            };
            if sb.x() + sb.w() < cam.viewport.x()
                || sb.x() > cam.viewport.x() + cam.viewport.w()
                || sb.y() + sb.h() < cam.viewport.y()
                || sb.y() > cam.viewport.y() + cam.viewport.h()
            {
                continue;
            }
            let is_active = ov.find_active == Some(sid);
            let pad = if is_active { 4.0 } else { 2.5 };
            let x0 = (sb.x() - pad).max(cam.viewport.x());
            let y0 = (sb.y() - pad).max(cam.viewport.y());
            let x1 = (sb.x() + sb.w() + pad).min(cam.viewport.x() + cam.viewport.w());
            let y1 = (sb.y() + sb.h() + pad).min(cam.viewport.y() + cam.viewport.h());
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let hl = Rect::new(x0, y0, x1 - x0, y1 - y0);
            ctx.add(Node::Rect {
                rect: hl,
                fill: if is_active { active_fill } else { match_fill },
                radius: 3.0,
            });
            stroke_rect_lines(
                ctx,
                hl,
                if is_active { 2.5 } else { 1.5 },
                if is_active { active_border } else { match_border },
            );
        }
    }

    // 1c. Visual Diagram Diff overlay boxes (green Added, amber Modified, red ghost Removed).
    if !ov.diff_highlights.is_empty() {
        let added_border = rgb(0x16A34A);
        let mut added_fill = rgb(0x16A34A);
        added_fill.a = 0.16;

        let mod_border = rgb(0xD97706);
        let mut mod_fill = rgb(0xD97706);
        mod_fill.a = 0.16;

        let rem_border = rgb(0xDC2626);
        let mut rem_fill = rgb(0xDC2626);
        rem_fill.a = 0.18;

        for h in ov.diff_highlights.iter().take(512) {
            if !h.bbox_in.iter().all(|v| v.is_finite()) {
                continue;
            }
            let p_tl = cam.in_to_screen(page.height_in, h.bbox_in[0], h.bbox_in[3]);
            let p_br = cam.in_to_screen(page.height_in, h.bbox_in[2], h.bbox_in[1]);
            let raw_x0 = p_tl.x.min(p_br.x);
            let raw_y0 = p_tl.y.min(p_br.y);
            let raw_x1 = p_tl.x.max(p_br.x);
            let raw_y1 = p_tl.y.max(p_br.y);
            if !raw_x0.is_finite() || !raw_y0.is_finite() || !raw_x1.is_finite() || !raw_y1.is_finite() {
                continue;
            }
            let pad = 3.0_f32;
            let mut sx0 = raw_x0 - pad;
            let mut sy0 = raw_y0 - pad;
            let mut sx1 = raw_x1 + pad;
            let mut sy1 = raw_y1 + pad;
            if sx1 - sx0 < 10.0 {
                let cx = (sx0 + sx1) * 0.5;
                sx0 = cx - 5.0;
                sx1 = cx + 5.0;
            }
            if sy1 - sy0 < 10.0 {
                let cy = (sy0 + sy1) * 0.5;
                sy0 = cy - 5.0;
                sy1 = cy + 5.0;
            }
            let vx0 = cam.viewport.x();
            let vy0 = cam.viewport.y();
            let vx1 = vx0 + cam.viewport.w();
            let vy1 = vy0 + cam.viewport.h();
            if sx1 < vx0 || sx0 > vx1 || sy1 < vy0 || sy0 > vy1 {
                continue;
            }
            let cx0 = sx0.max(vx0);
            let cy0 = sy0.max(vy0);
            let cx1 = sx1.min(vx1);
            let cy1 = sy1.min(vy1);
            if cx1 <= cx0 || cy1 <= cy0 {
                continue;
            }
            let hl = Rect::new(cx0, cy0, cx1 - cx0, cy1 - cy0);
            let (fill, border, badge_txt) = match h.kind {
                ChangeKind::Added => (added_fill, added_border, "+"),
                ChangeKind::Modified => (mod_fill, mod_border, "~"),
                ChangeKind::Removed => (rem_fill, rem_border, "-"),
            };
            ctx.add(Node::Rect {
                rect: hl,
                fill,
                radius: 3.0,
            });
            stroke_rect_lines(ctx, hl, 2.0, border);
            // Red ghost boxes for removed shapes draw a subtle diagonal ghost cross so
            // missing geometry stands out even when overlapping a moved shape.
            if h.kind == ChangeKind::Removed && hl.w() >= 14.0 && hl.h() >= 14.0 {
                let mut ghost_line = rem_border;
                ghost_line.a = 0.55;
                ctx.add(Node::Path {
                    p0: (hl.x() + 2.0, hl.y() + 2.0),
                    p1: (hl.x() + hl.w() - 2.0, hl.y() + hl.h() - 2.0),
                    width: 1.0,
                    color: ghost_line,
                });
                ctx.add(Node::Path {
                    p0: (hl.x() + hl.w() - 2.0, hl.y() + 2.0),
                    p1: (hl.x() + 2.0, hl.y() + hl.h() - 2.0),
                    width: 1.0,
                    color: ghost_line,
                });
            }
            // Small high-contrast corner change badge (`+` / `~` / `-`).
            let badge_r = Rect::new(hl.x(), (hl.y() - 13.0).max(vy0), 14.0, 13.0);
            ctx.add(Node::Rect {
                rect: badge_r,
                fill: border,
                radius: 2.0,
            });
            ctx.add(Node::Text {
                rect: Rect::new(badge_r.x() + 3.0, badge_r.y() + 1.0, 10.0, 11.0),
                content: badge_txt.into(),
                style: TextStyle {
                    family: font::MONO.into(),
                    size: 9.0,
                    weight: Weight::Semibold,
                    color: white,
                },
            });
        }
    }

    // 2. Connection-point port rings & magnetic glow rings when drawing/reconnecting connectors,
    //    or hovering a shape/port in Select mode for port-ring drag-to-connect.
    if ov.show_ports || ov.hover_port.is_some() || ov.hover_shape.is_some() {
        let mut glow_col = port_col;
        glow_col.a = 0.28;
        let mut hot_glow = guide_col;
        hot_glow.a = 0.30;

        // Magnetic dynamic-glue boundary glow when hovering a target shape body.
        if ov.show_ports {
            if let Some(dsid) = ov.hover_dynamic_shape {
                if let Some(sb) = shape_screen_aabb(page, dsid, cam) {
                    let outer = Rect::new(sb.x() - 4.0, sb.y() - 4.0, sb.w() + 8.0, sb.h() + 8.0);
                    stroke_rect_lines(ctx, outer, 4.0, glow_col);
                    stroke_rect_lines(ctx, sb, 1.5, port_col);
                }
            }
        }

        let target_shapes: Vec<ShapeId> = if ov.show_ports {
            page.top_level.clone()
        } else {
            let mut ids = Vec::new();
            if let Some((psid, _)) = ov.hover_port {
                ids.push(psid);
            }
            if let Some(hsid) = ov.hover_shape {
                if !ids.contains(&hsid) {
                    ids.push(hsid);
                }
            }
            ids
        };

        for sid in target_shapes {
            let Some(sh) = page.shape(sid) else { continue };
            if sh.is_1d {
                continue;
            }
            let xf = shape_to_parent(&sh.xform);
            for (idx, cp) in sh.connection_points.iter().enumerate() {
                if cp.del {
                    continue;
                }
                let (px_in, py_in) = apply(&xf, cp.x, cp.y);
                let sp = cam.in_to_screen(page.height_in, px_in, py_in);
                if !cam.viewport.contains(sp) {
                    continue;
                }
                let active = ov.hover_port == Some((sid, idx));
                if active {
                    // Magnetic outer glow ring.
                    let gr = 11.0;
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - gr, sp.y - gr, gr * 2.0, gr * 2.0),
                        fill: hot_glow,
                        radius: gr,
                    });
                } else if ov.hover_dynamic_shape == Some(sid) {
                    let gr = 7.5;
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - gr, sp.y - gr, gr * 2.0, gr * 2.0),
                        fill: glow_col,
                        radius: gr,
                    });
                }
                let r = if active { 5.5 } else { 3.5 };
                ctx.add(Node::Rect {
                    rect: Rect::new(sp.x - r, sp.y - r, r * 2.0, r * 2.0),
                    fill: if active { guide_col } else { port_col },
                    radius: r,
                });
                ctx.add(Node::Rect {
                    rect: Rect::new(sp.x - r + 1.5, sp.y - r + 1.5, (r - 1.5) * 2.0, (r - 1.5) * 2.0),
                    fill: white,
                    radius: (r - 1.5).max(0.0),
                });
            }
        }
    }

    // 3. In-group editing dimmed backdrop overlay outside the active group + crisp border.
    if let Some(gid) = ov.editing_group {
        if let Some(b) = shape_screen_aabb(page, gid, cam) {
            let vp = cam.viewport;
            let dim = Color::rgba(0.05, 0.07, 0.12, 0.32);
            let vx0 = vp.x();
            let vy0 = vp.y();
            let vx1 = vp.x() + vp.w();
            let vy1 = vp.y() + vp.h();
            let gx0 = b.x().clamp(vx0, vx1);
            let gy0 = b.y().clamp(vy0, vy1);
            let gx1 = (b.x() + b.w()).clamp(vx0, vx1);
            let gy1 = (b.y() + b.h()).clamp(vy0, vy1);

            if gy0 > vy0 {
                ctx.add(Node::Rect {
                    rect: Rect::new(vx0, vy0, vx1 - vx0, gy0 - vy0),
                    fill: dim,
                    radius: 0.0,
                });
            }
            if vy1 > gy1 {
                ctx.add(Node::Rect {
                    rect: Rect::new(vx0, gy1, vx1 - vx0, vy1 - gy1),
                    fill: dim,
                    radius: 0.0,
                });
            }
            if gx0 > vx0 && gy1 > gy0 {
                ctx.add(Node::Rect {
                    rect: Rect::new(vx0, gy0, gx0 - vx0, gy1 - gy0),
                    fill: dim,
                    radius: 0.0,
                });
            }
            if vx1 > gx1 && gy1 > gy0 {
                ctx.add(Node::Rect {
                    rect: Rect::new(gx1, gy0, vx1 - gx1, gy1 - gy0),
                    fill: dim,
                    radius: 0.0,
                });
            }

            let col = rgb(0x7C3AED);
            stroke_rect_lines(ctx, b, 2.0, col);
        }
    }

    // 4. Selection overlays: vertex-edit diamonds & Bézier handle circles, connector
    //    waypoint/endpoint handles for single 1D connector, or bounding box + 8 resize
    //    handles + rotate handle + yellow control handles for 2D shapes.
    let single_1d = ov.vertex_edit_shape.is_none()
        && ov.selected.len() == 1
        && page
            .shape(ov.selected[0])
            .is_some_and(|s| s.is_1d && s.line_1d.is_some());

    if let Some(vsid) = ov.vertex_edit_shape {
        if let Some(sel_rect) = shape_screen_aabb(page, vsid, cam) {
            let mut faint = rgb(0x7C3AED);
            faint.a = 0.45;
            stroke_rect_lines(ctx, sel_rect, 1.0, faint);
        }
        let verts = extract_editable_vertices(page, vsid);
        let vert_stroke = rgb(0x7C3AED);
        let ctrl_col = rgb(0x0EA5E9);
        let arm_col = rgb(0x94A3B8);
        let clip_rect = [
            cam.viewport.x(),
            cam.viewport.y(),
            cam.viewport.x() + cam.viewport.w(),
            cam.viewport.y() + cam.viewport.h(),
        ];

        // First draw Bézier tangent arms connecting Ctrl1/Ctrl2 handles to their anchors.
        for v in &verts {
            if !v.is_control() {
                continue;
            }
            let anchor_opt = match v.handle {
                HandleKind::Ctrl1 => verts
                    .iter()
                    .rev()
                    .find(|a| {
                        a.sec_ix == v.sec_ix
                            && a.handle == HandleKind::Anchor
                            && a.row_ix < v.row_ix
                    })
                    .or_else(|| {
                        verts.iter().find(|a| {
                            a.sec_ix == v.sec_ix
                                && a.handle == HandleKind::Anchor
                                && a.row_ix == v.row_ix
                        })
                    }),
                HandleKind::Ctrl2 => verts.iter().find(|a| {
                    a.sec_ix == v.sec_ix
                        && a.handle == HandleKind::Anchor
                        && a.row_ix == v.row_ix
                }),
                HandleKind::Anchor => None,
            };
            if let Some(anchor) = anchor_opt {
                let p0 = cam.in_to_screen(page.height_in, anchor.page_pos.0, anchor.page_pos.1);
                let p1 = cam.in_to_screen(page.height_in, v.page_pos.0, v.page_pos.1);
                ctx.add(Node::Path {
                    p0: (p0.x, p0.y),
                    p1: (p1.x, p1.y),
                    width: 1.0,
                    color: arm_col,
                });
            }
        }

        // Draw draggable anchor diamonds and Bézier handle circles (capped for Fresco budget).
        for v in verts.iter().take(256) {
            let sp = cam.in_to_screen(page.height_in, v.page_pos.0, v.page_pos.1);
            if !cam.viewport.contains(sp) {
                continue;
            }
            let is_active = ov.active_vertex == Some((v.sec_ix, v.row_ix, v.handle));
            match v.handle {
                HandleKind::Anchor => {
                    let r = if is_active { 6.0_f32 } else { 4.8_f32 };
                    let dp = PathData::new()
                        .move_to(0.0, -r)
                        .line_to(r, 0.0)
                        .line_to(0.0, r)
                        .line_to(-r, 0.0)
                        .close();
                    let fill_c = if is_active { vert_stroke } else { white };
                    let stroke_c = if is_active { white } else { vert_stroke };
                    let sh = PShape::new(dp)
                        .fill(Paint::Solid(fill_c))
                        .stroke(PStroke::new(Paint::Solid(stroke_c), 1.5))
                        .transform([1.0, 0.0, 0.0, 1.0, sp.x, sp.y]);
                    for mut fp in sh.fills() {
                        fp.clip = Some(clip_rect);
                        if normalize_fill_bounds(&mut fp) && fp.validate().is_ok() {
                            ctx.add(Node::Fill(Arc::new(fp)));
                        }
                    }
                }
                HandleKind::Ctrl1 | HandleKind::Ctrl2 => {
                    let r = if is_active { 5.0_f32 } else { 4.0_f32 };
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - r, sp.y - r, r * 2.0, r * 2.0),
                        fill: if is_active { yellow_ctrl } else { ctrl_col },
                        radius: r,
                    });
                    let ir = (r - 1.75).max(1.0);
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - ir, sp.y - ir, ir * 2.0, ir * 2.0),
                        fill: white,
                        radius: ir,
                    });
                }
            }
        }
    } else if single_1d {
        let cid = ov.selected[0];
        for h in connector_waypoint_handles(page, cid, cam) {
            let sp = h.screen;
            match h.kind {
                ConnectorHandleKind::Begin | ConnectorHandleKind::End => {
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 5.5, sp.y - 5.5, 11.0, 11.0),
                        fill: accent,
                        radius: 5.5,
                    });
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 3.0, sp.y - 3.0, 6.0, 6.0),
                        fill: white,
                        radius: 3.0,
                    });
                }
                ConnectorHandleKind::ManualWaypoint(_) => {
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 5.0, sp.y - 5.0, 10.0, 10.0),
                        fill: yellow_ctrl,
                        radius: 2.0,
                    });
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 2.5, sp.y - 2.5, 5.0, 5.0),
                        fill: white,
                        radius: 1.0,
                    });
                }
                ConnectorHandleKind::SegmentMidpoint(_) => {
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 4.0, sp.y - 4.0, 8.0, 8.0),
                        fill: port_col,
                        radius: 4.0,
                    });
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 2.5, sp.y - 2.5, 5.0, 5.0),
                        fill: white,
                        radius: 2.5,
                    });
                }
            }
        }
    } else if let Some(sel_rect) = selection_screen_aabb(page, &ov.selected, cam) {
        stroke_rect_lines(ctx, sel_rect, 1.5, accent);
        let handles = resize_handle_centers(sel_rect);
        for hc in handles {
            ctx.add(Node::Rect {
                rect: Rect::new(hc.x - 4.0, hc.y - 4.0, 8.0, 8.0),
                fill: accent,
                radius: 1.5,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(hc.x - 2.5, hc.y - 2.5, 5.0, 5.0),
                fill: white,
                radius: 1.0,
            });
        }
        // Top rotate handle stem + circle.
        let rot_c = rotate_handle_center(sel_rect);
        let top_mid = Point::new(sel_rect.x() + sel_rect.w() * 0.5, sel_rect.y());
        ctx.add(Node::Path {
            p0: (top_mid.x, top_mid.y),
            p1: (rot_c.x, rot_c.y),
            width: 1.0,
            color: accent,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(rot_c.x - 5.0, rot_c.y - 5.0, 10.0, 10.0),
            fill: accent,
            radius: 5.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(rot_c.x - 3.0, rot_c.y - 3.0, 6.0, 6.0),
            fill: white,
            radius: 3.0,
        });

        // Yellow adjust/control handles on single selected shape.
        if ov.selected.len() == 1 {
            if let Some(sh) = page.shape(ov.selected[0]) {
                let xf = shape_to_parent(&sh.xform);
                for ctrl in &sh.controls {
                    let (cx_in, cy_in) = apply(&xf, ctrl.x, ctrl.y);
                    let sp = cam.in_to_screen(page.height_in, cx_in, cy_in);
                    ctx.add(Node::Rect {
                        rect: Rect::new(sp.x - 4.5, sp.y - 4.5, 9.0, 9.0),
                        fill: yellow_ctrl,
                        radius: 1.0,
                    });
                }
            }
        }
    }

    // 5. Live connector routing preview polyline.
    if ov.live_connector_pts.len() >= 2 {
        for seg in ov.live_connector_pts.windows(2) {
            let p0 = cam.in_to_screen(page.height_in, seg[0].0, seg[0].1);
            let p1 = cam.in_to_screen(page.height_in, seg[1].0, seg[1].1);
            ctx.add(Node::Path {
                p0: (p0.x, p0.y),
                p1: (p1.x, p1.y),
                width: 2.0,
                color: port_col,
            });
        }
    }

    // 5b. Live freehand Pen tool stroke polyline preview (bounded to <= 512 segments).
    if ov.live_freehand_pts.len() >= 2 {
        let pen_col = rgb(0x4F46E5);
        let n = ov.live_freehand_pts.len();
        let stride = if n > 512 { (n + 511) / 512 } else { 1 };
        let mut prev = ov.live_freehand_pts[0];
        let mut idx = stride;
        while idx < n {
            let cur = ov.live_freehand_pts[idx];
            let p0 = cam.in_to_screen(page.height_in, prev.0, prev.1);
            let p1 = cam.in_to_screen(page.height_in, cur.0, cur.1);
            ctx.add(Node::Path {
                p0: (p0.x, p0.y),
                p1: (p1.x, p1.y),
                width: 2.0,
                color: pen_col,
            });
            prev = cur;
            idx = idx.saturating_add(stride);
        }
        if let Some(&last) = ov.live_freehand_pts.last() {
            if (last.0 - prev.0).hypot(last.1 - prev.1) > 1e-6 {
                let p0 = cam.in_to_screen(page.height_in, prev.0, prev.1);
                let p1 = cam.in_to_screen(page.height_in, last.0, last.1);
                ctx.add(Node::Path {
                    p0: (p0.x, p0.y),
                    p1: (p1.x, p1.y),
                    width: 2.0,
                    color: pen_col,
                });
            }
        }
    }

    // 5c. Live architectural Dimension Line drag preview + scaled readout.
    if let Some((p0_in, p1_in, kind)) = ov.live_dimension {
        let s0 = cam.in_to_screen(page.height_in, p0_in.0, p0_in.1);
        let s1 = cam.in_to_screen(page.height_in, p1_in.0, p1_in.1);
        ctx.add(Node::Path {
            p0: (s0.x, s0.y),
            p1: (s1.x, s1.y),
            width: 1.5,
            color: accent,
        });
        for sp in [s0, s1] {
            ctx.add(Node::Rect {
                rect: Rect::new(sp.x - 3.5, sp.y - 3.5, 7.0, 7.0),
                fill: accent,
                radius: 3.5,
            });
        }
        let phys = measured_page_distance(p0_in, p1_in, kind);
        let real_len = phys * page_scale_ratio(page);
        let label = format_dimension_length_for_page(real_len, DimensionUnit::AutoPageScale, page);
        if !label.is_empty() {
            let mx = (s0.x + s1.x) * 0.5;
            let my = (s0.y + s1.y) * 0.5 - 14.0;
            let bw = (label.len() as f32 * 6.8 + 12.0).clamp(48.0, 140.0);
            ctx.add(Node::Rect {
                rect: Rect::new(mx - bw * 0.5, my - 9.0, bw, 18.0),
                fill: white,
                radius: 3.0,
            });
            ctx.add(Node::Text {
                rect: Rect::new(mx - bw * 0.5 + 4.0, my - 7.0, bw - 8.0, 14.0),
                content: label,
                style: TextStyle {
                    family: font::MONO.into(),
                    size: 10.0,
                    weight: Weight::Semibold,
                    color: rgb(0x0F172A),
                },
            });
        }
    }

    // 6. Rubber-band marquee selection box.
    if let Some((a, b)) = ov.marquee {
        let rx = a.x.min(b.x);
        let ry = a.y.min(b.y);
        let rw = (a.x - b.x).abs();
        let rh = (a.y - b.y).abs();
        let mr = Rect::new(rx, ry, rw, rh);
        let mut fill_col = accent;
        fill_col.a = 0.12;
        ctx.add(Node::Rect {
            rect: mr,
            fill: fill_col,
            radius: 0.0,
        });
        stroke_rect_lines(ctx, mr, 1.0, accent);
    }

    // 7. Inline text edit caret.
    if let Some((cp, h)) = ov.caret_screen {
        ctx.add(Node::Rect {
            rect: Rect::new(cp.x, cp.y, 1.5, h.max(12.0)),
            fill: accent,
            radius: 0.0,
        });
    }
}

/// Computes the 8 resize handle centers clockwise starting from top-left (NW, N, NE, E, SE, S, SW, W).
pub fn resize_handle_centers(r: Rect) -> [Point; 8] {
    let x0 = r.x();
    let x1 = r.x() + r.w();
    let xm = r.x() + r.w() * 0.5;
    let y0 = r.y();
    let y1 = r.y() + r.h();
    let ym = r.y() + r.h() * 0.5;
    [
        Point::new(x0, y0),
        Point::new(xm, y0),
        Point::new(x1, y0),
        Point::new(x1, ym),
        Point::new(x1, y1),
        Point::new(xm, y1),
        Point::new(x0, y1),
        Point::new(x0, ym),
    ]
}

/// Center of the top rotate handle above `r`.
pub fn rotate_handle_center(r: Rect) -> Point {
    Point::new(r.x() + r.w() * 0.5, r.y() - 22.0)
}

/// Extracts the page-space polyline vertices (in inches) of a 1D connector shape.
pub fn connector_polyline_in(sh: &Shape) -> Vec<(f64, f64)> {
    let mut pts = Vec::new();
    let xf = shape_to_parent(&sh.xform);
    if let Some(sec) = sh.geoms.first() {
        for row in &sec.rows {
            match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                    let p = apply(&xf, x, y);
                    if p.0.is_finite() && p.1.is_finite() {
                        pts.push(p);
                    }
                }
                GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => {
                    let p = apply(&xf, x * sh.xform.width, y * sh.xform.height);
                    if p.0.is_finite() && p.1.is_finite() {
                        pts.push(p);
                    }
                }
                GeomRow::RelCubBezTo { x, y, .. } => {
                    let p = apply(&xf, x * sh.xform.width, y * sh.xform.height);
                    if p.0.is_finite() && p.1.is_finite() {
                        pts.push(p);
                    }
                }
                _ => {}
            }
        }
    }
    if pts.len() >= 2 {
        return pts;
    }
    if let Some(l) = sh.line_1d {
        return vec![(l.begin_x, l.begin_y), (l.end_x, l.end_y)];
    }
    pts
}

/// Computes the interactive endpoint, manual-waypoint, and mid-segment handles for
/// a selected 1D connector in screen coordinates.
pub fn connector_waypoint_handles(
    page: &Page,
    sid: ShapeId,
    cam: &Camera,
) -> Vec<ConnectorHandle> {
    let Some(sh) = page.shape(sid) else {
        return Vec::new();
    };
    if !sh.is_1d {
        return Vec::new();
    }
    // Live architectural dimension lines expose exact measured Begin/End anchors (no midpoint waypoints).
    if sh.cells.contains_key(CELL_DIM_KIND) {
        if let Some(l) = sh.line_1d {
            return vec![
                ConnectorHandle {
                    kind: ConnectorHandleKind::Begin,
                    page_in: (l.begin_x, l.begin_y),
                    screen: cam.in_to_screen(page.height_in, l.begin_x, l.begin_y),
                },
                ConnectorHandle {
                    kind: ConnectorHandleKind::End,
                    page_in: (l.end_x, l.end_y),
                    screen: cam.in_to_screen(page.height_in, l.end_x, l.end_y),
                },
            ];
        }
    }
    let poly = connector_polyline_in(sh);
    if poly.len() < 2 {
        return Vec::new();
    }
    let mut handles = Vec::new();
    let p_begin = poly[0];
    let p_end = poly[poly.len() - 1];
    handles.push(ConnectorHandle {
        kind: ConnectorHandleKind::Begin,
        page_in: p_begin,
        screen: cam.in_to_screen(page.height_in, p_begin.0, p_begin.1),
    });
    handles.push(ConnectorHandle {
        kind: ConnectorHandleKind::End,
        page_in: p_end,
        screen: cam.in_to_screen(page.height_in, p_end.0, p_end.1),
    });

    let manual = routing::manual_waypoints(sh);
    let mut manual_screens = Vec::with_capacity(manual.len());
    for (wi, &wp) in manual.iter().enumerate() {
        let sp = cam.in_to_screen(page.height_in, wp.0, wp.1);
        manual_screens.push(sp);
        handles.push(ConnectorHandle {
            kind: ConnectorHandleKind::ManualWaypoint(wi),
            page_in: wp,
            screen: sp,
        });
    }

    for (seg_idx, seg) in poly.windows(2).enumerate() {
        let a = cam.in_to_screen(page.height_in, seg[0].0, seg[0].1);
        let b = cam.in_to_screen(page.height_in, seg[1].0, seg[1].1);
        if (b.x - a.x).hypot(b.y - a.y) < 18.0 {
            continue;
        }
        let mid_in = ((seg[0].0 + seg[1].0) * 0.5, (seg[0].1 + seg[1].1) * 0.5);
        let mid_sp = cam.in_to_screen(page.height_in, mid_in.0, mid_in.1);
        if manual_screens
            .iter()
            .any(|ms| (ms.x - mid_sp.x).hypot(ms.y - mid_sp.y) < 10.0)
        {
            continue;
        }
        handles.push(ConnectorHandle {
            kind: ConnectorHandleKind::SegmentMidpoint(seg_idx),
            page_in: mid_in,
            screen: mid_sp,
        });
    }

    handles
}

/// Computes the screen-space AABB of shape `sid` (accounting for parent group transforms).
pub fn shape_screen_aabb(page: &Page, sid: ShapeId, cam: &Camera) -> Option<Rect> {
    let sh = page.shape(sid)?;
    let xf = composed_shape_xform(page, sid);
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    if sh.is_1d {
        if let Some(l) = sh.line_1d {
            for (ix, iy) in [(l.begin_x, l.begin_y), (l.end_x, l.end_y)] {
                let sp = cam.in_to_screen(page.height_in, ix, iy);
                x0 = x0.min(sp.x);
                y0 = y0.min(sp.y);
                x1 = x1.max(sp.x);
                y1 = y1.max(sp.y);
            }
        }
    }
    let corners = [
        (0.0, 0.0),
        (sh.xform.width, 0.0),
        (sh.xform.width, sh.xform.height),
        (0.0, sh.xform.height),
    ];
    for (lx, ly) in corners {
        let (gx, gy) = apply(&xf, lx, ly);
        let sp = cam.in_to_screen(page.height_in, gx, gy);
        x0 = x0.min(sp.x);
        y0 = y0.min(sp.y);
        x1 = x1.max(sp.x);
        y1 = y1.max(sp.y);
    }
    if x0.is_finite() && x1.is_finite() {
        Some(Rect::new(x0, y0, (x1 - x0).max(4.0), (y1 - y0).max(4.0)))
    } else {
        None
    }
}

/// Union screen-space AABB of all `selected` shapes.
pub fn selection_screen_aabb(page: &Page, selected: &[ShapeId], cam: &Camera) -> Option<Rect> {
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for &sid in selected {
        if let Some(r) = shape_screen_aabb(page, sid, cam) {
            x0 = x0.min(r.x());
            y0 = y0.min(r.y());
            x1 = x1.max(r.x() + r.w());
            y1 = y1.max(r.y() + r.h());
        }
    }
    if x0.is_finite() && x1.is_finite() {
        Some(Rect::new(x0, y0, (x1 - x0).max(4.0), (y1 - y0).max(4.0)))
    } else {
        None
    }
}

/// Computes the visual center of `sid` in Visio page inches (bottom-left Y-up).
pub fn shape_center_in(page: &Page, sid: ShapeId) -> Option<(f64, f64)> {
    let sh = page.shape(sid)?;
    if sh.is_1d {
        let poly = connector_polyline_in(sh);
        if !poly.is_empty() {
            return Some(crate::frame::polyline_midpoint(&poly));
        }
        if let Some(l) = sh.line_1d {
            return Some(((l.begin_x + l.end_x) * 0.5, (l.begin_y + l.end_y) * 0.5));
        }
    }
    let xf = composed_shape_xform(page, sid);
    let c = apply(&xf, sh.xform.width * 0.5, sh.xform.height * 0.5);
    (c.0.is_finite() && c.1.is_finite()).then_some(c)
}

/// Hard cap on simplified shape rectangles emitted inside the Canvas Mini-map,
/// keeping total mini-map scene ops strictly `< 120` even on 2,000+ shape diagrams.
pub const MINIMAP_MAX_SHAPES: usize = 96;

/// Computed screen geometry and coordinate mapping for the Canvas Mini-map overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinimapLayout {
    pub box_rect: Rect,
    pub paper_rect: Rect,
    pub page_w_in: f64,
    pub page_h_in: f64,
    pub scale_px_per_in: f64,
}

impl MinimapLayout {
    /// Maps a Visio page-inch coordinate `(x_in, y_in)` (bottom-left Y-up) to screen pixels
    /// clamped inside `self.box_rect` (non-finite inputs map safely to `box_rect` origin).
    pub fn in_to_screen(&self, x_in: f64, y_in: f64) -> Point {
        if !x_in.is_finite() || !y_in.is_finite() {
            return Point::new(self.box_rect.x(), self.box_rect.y());
        }
        let sx = self.paper_rect.x() as f64 + x_in * self.scale_px_per_in;
        let sy = self.paper_rect.y() as f64 + (self.page_h_in - y_in) * self.scale_px_per_in;
        let cx = if sx.is_finite() {
            sx.clamp(
                self.box_rect.x() as f64,
                (self.box_rect.x() + self.box_rect.w()) as f64,
            )
        } else {
            self.box_rect.x() as f64
        };
        let cy = if sy.is_finite() {
            sy.clamp(
                self.box_rect.y() as f64,
                (self.box_rect.y() + self.box_rect.h()) as f64,
            )
        } else {
            self.box_rect.y() as f64
        };
        Point::new(cx as f32, cy as f32)
    }

    /// Maps a screen pixel inside `self.box_rect` to Visio page inches `(x_in, y_in)`
    /// clamped within `[0, page_w_in] x [0, page_h_in]`.
    pub fn screen_to_in(&self, pt: Point) -> (f64, f64) {
        let s = self.scale_px_per_in.max(1e-6);
        let x_in = ((pt.x as f64 - self.paper_rect.x() as f64) / s).clamp(0.0, self.page_w_in);
        let y_in =
            (self.page_h_in - (pt.y as f64 - self.paper_rect.y() as f64) / s).clamp(0.0, self.page_h_in);
        (x_in, y_in)
    }
}

/// Computes the mini-map layout placed in the bottom-right corner of `viewport`.
/// Returns `None` if the viewport is too small to host the overview cleanly.
pub fn compute_minimap_layout(viewport: Rect, page: &Page) -> Option<MinimapLayout> {
    if viewport.w() < 220.0 || viewport.h() < 160.0 {
        return None;
    }
    let page_w_in = if page.width_in.is_finite() {
        page.width_in.max(0.5)
    } else {
        11.0
    };
    let page_h_in = if page.height_in.is_finite() {
        page.height_in.max(0.5)
    } else {
        8.5
    };
    let box_w = 168.0_f32.min((viewport.w() - 24.0).max(80.0));
    let box_h = 116.0_f32.min((viewport.h() - 24.0).max(64.0));
    let box_rect = Rect::new(
        viewport.x() + viewport.w() - box_w - 12.0,
        viewport.y() + viewport.h() - box_h - 12.0,
        box_w,
        box_h,
    );
    let pad = 8.0;
    let inner_w = (box_w - pad * 2.0).max(16.0) as f64;
    let inner_h = (box_h - pad * 2.0).max(16.0) as f64;
    let scale = (inner_w / page_w_in).min(inner_h / page_h_in).max(1e-4);
    let pw = (page_w_in * scale) as f32;
    let ph = (page_h_in * scale) as f32;
    let paper_rect = Rect::new(
        box_rect.x() + (box_w - pw) * 0.5,
        box_rect.y() + (box_h - ph) * 0.5,
        pw,
        ph,
    );
    Some(MinimapLayout {
        box_rect,
        paper_rect,
        page_w_in,
        page_h_in,
        scale_px_per_in: scale,
    })
}

/// Renders the Canvas Mini-map / Overview Navigator overlay in the bottom-right corner
/// of `cam.viewport`, emitting strictly `< 120` lightweight primitives with all coordinates
/// clamped inside `layout.box_rect` (far under `FILL_MAX_COORD`).
pub fn render_minimap(
    ctx: &mut Ctx,
    doc: &Diagram,
    page: &Page,
    cam: &Camera,
    selected: &[ShapeId],
    layout: &MinimapLayout,
) -> usize {
    let t = ctx.theme;
    let accent = t.accent_bg();
    let mut ops = 0usize;

    // 1. Mini-map container frame + background (2 ops).
    ctx.add(Node::Rect {
        rect: layout.box_rect,
        fill: t.border_strong(),
        radius: 6.0,
    });
    let inner_bg = Rect::new(
        layout.box_rect.x() + 1.0,
        layout.box_rect.y() + 1.0,
        (layout.box_rect.w() - 2.0).max(1.0),
        (layout.box_rect.h() - 2.0).max(1.0),
    );
    let mut panel_col = t.bg_elevated();
    panel_col.a = 0.94;
    ctx.add(Node::Rect {
        rect: inner_bg,
        fill: panel_col,
        radius: 5.0,
    });
    ops += 2;

    // 2. Page paper rectangle + border (5 ops).
    ctx.add(Node::Rect {
        rect: layout.paper_rect,
        fill: Color::rgba(1.0, 1.0, 1.0, 1.0),
        radius: 1.0,
    });
    stroke_rect_lines(ctx, layout.paper_rect, 1.0, t.border_default());
    ops += 5;

    // 3. Simplified colored rects for shapes (capped strictly to `MINIMAP_MAX_SHAPES = 96` ops).
    let total = page.top_level.len();
    let stride = if total > MINIMAP_MAX_SHAPES {
        (total + MINIMAP_MAX_SHAPES - 1) / MINIMAP_MAX_SHAPES
    } else {
        1
    };
    let bx0 = layout.box_rect.x() + 2.0;
    let by0 = layout.box_rect.y() + 2.0;
    let bx1 = layout.box_rect.x() + layout.box_rect.w() - 2.0;
    let by1 = layout.box_rect.y() + layout.box_rect.h() - 2.0;

    let mut drawn_shapes = 0usize;
    let mut idx = 0usize;
    while idx < total && drawn_shapes < MINIMAP_MAX_SHAPES {
        let sid = page.top_level[idx];
        idx = idx.saturating_add(stride);
        let Some(sh) = page.shape(sid) else { continue };
        let (vis, _, _, _, _, _) = page.effective_layer_state(&sh.layer_members);
        if !vis {
            continue;
        }
        let (min_x, min_y, max_x, max_y) = if sh.is_1d {
            let Some(l) = sh.line_1d else { continue };
            if !l.is_finite() {
                continue;
            }
            (
                l.begin_x.min(l.end_x),
                l.begin_y.min(l.end_y),
                l.begin_x.max(l.end_x),
                l.begin_y.max(l.end_y),
            )
        } else {
            let xf = shape_to_parent(&sh.xform);
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            for (lx, ly) in [
                (0.0, 0.0),
                (sh.xform.width, 0.0),
                (sh.xform.width, sh.xform.height),
                (0.0, sh.xform.height),
            ] {
                let (gx, gy) = apply(&xf, lx, ly);
                if gx.is_finite() && gy.is_finite() {
                    x0 = x0.min(gx);
                    y0 = y0.min(gy);
                    x1 = x1.max(gx);
                    y1 = y1.max(gy);
                }
            }
            if !x0.is_finite() || !x1.is_finite() {
                continue;
            }
            (x0, y0, x1, y1)
        };
        let p_tl = layout.in_to_screen(min_x, max_y);
        let p_br = layout.in_to_screen(max_x, min_y);
        let rx0 = p_tl.x.clamp(bx0, bx1);
        let ry0 = p_tl.y.clamp(by0, by1);
        let rx1 = p_br.x.clamp(bx0, bx1);
        let ry1 = p_br.y.clamp(by0, by1);
        let rw = (rx1 - rx0).max(2.0).min((bx1 - rx0).max(0.0));
        let rh = (ry1 - ry0).max(2.0).min((by1 - ry0).max(0.0));
        if rw <= 0.5 || rh <= 0.5 {
            continue;
        }
        let col = if selected.contains(&sid) {
            accent
        } else if sh.is_1d {
            rgb(0x64748B)
        } else {
            match &sh.style.fill {
                Some(officina_diagram::model::Fill::Solid(c)) => {
                    let resolved = c.resolve(&doc.theme, &doc.palette);
                    // Avoid invisible white-on-white boxes on the white mini-map paper.
                    if (resolved >> 8) == 0xFFFFFF {
                        rgb(0xCBD5E1)
                    } else {
                        rgba(resolved)
                    }
                }
                Some(officina_diagram::model::Fill::Linear { stops, .. })
                | Some(officina_diagram::model::Fill::Radial { stops, .. }) => stops
                    .first()
                    .map(|s| rgba(s.color.resolve(&doc.theme, &doc.palette)))
                    .unwrap_or_else(|| rgb(0x94A3B8)),
                _ => rgb(0x94A3B8),
            }
        };
        ctx.add(Node::Rect {
            rect: Rect::new(rx0, ry0, rw, rh),
            fill: col,
            radius: 1.0,
        });
        drawn_shapes += 1;
        ops += 1;
    }

    // 4. Live highlighted viewport rectangle (5 ops).
    let (vx0_in, vy1_in) = cam.screen_to_in(
        page.height_in,
        Point::new(cam.viewport.x(), cam.viewport.y()),
    );
    let (vx1_in, vy0_in) = cam.screen_to_in(
        page.height_in,
        Point::new(
            cam.viewport.x() + cam.viewport.w(),
            cam.viewport.y() + cam.viewport.h(),
        ),
    );
    let vp_tl = layout.in_to_screen(vx0_in.min(vx1_in), vy0_in.max(vy1_in));
    let vp_br = layout.in_to_screen(vx0_in.max(vx1_in), vy0_in.min(vy1_in));
    let vrx0 = vp_tl.x.clamp(bx0, bx1);
    let vry0 = vp_tl.y.clamp(by0, by1);
    let vrx1 = vp_br.x.clamp(bx0, bx1);
    let vry1 = vp_br.y.clamp(by0, by1);
    let vr = Rect::new(
        vrx0,
        vry0,
        (vrx1 - vrx0).max(6.0).min((bx1 - vrx0).max(2.0)),
        (vry1 - vry0).max(6.0).min((by1 - vry0).max(2.0)),
    );
    let mut vp_fill = accent;
    vp_fill.a = 0.16;
    ctx.add(Node::Rect {
        rect: vr,
        fill: vp_fill,
        radius: 1.0,
    });
    stroke_rect_lines(ctx, vr, 1.5, accent);
    ops += 5;

    ops
}

/// Composes parent-group affines down to `sid` in Visio page inches.
pub fn composed_shape_xform(page: &Page, sid: ShapeId) -> Affine2D {
    let mut chain = Vec::new();
    let mut cur = sid;
    for _ in 0..32 {
        let Some(sh) = page.shape(cur) else { break };
        chain.push(shape_to_parent(&sh.xform));
        if let Some(parent) = page.shapes.iter().find(|p| p.children.contains(&cur)) {
            cur = parent.id;
        } else {
            break;
        }
    }
    let mut acc = officina_diagram::geom::IDENTITY;
    for xf in chain.into_iter().rev() {
        acc = mul(&acc, &xf);
    }
    acc
}

fn stroke_rect_lines(ctx: &mut Ctx, r: Rect, width: f32, color: Color) {
    let x0 = r.x();
    let y0 = r.y();
    let x1 = r.x() + r.w();
    let y1 = r.y() + r.h();
    ctx.add(Node::Path { p0: (x0, y0), p1: (x1, y0), width, color });
    ctx.add(Node::Path { p0: (x1, y0), p1: (x1, y1), width, color });
    ctx.add(Node::Path { p0: (x1, y1), p1: (x0, y1), width, color });
    ctx.add(Node::Path { p0: (x0, y1), p1: (x0, y0), width, color });
}

fn convert_paint(p: &DrawPaint, origin_x: f64, origin_y: f64, local_scale: f64) -> Option<Paint> {
    let map_pt = |x: f64, y: f64| {
        Point::new(
            ((x - origin_x) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD) as f32,
            ((y - origin_y) * local_scale).clamp(-SAFE_LOCAL_COORD, SAFE_LOCAL_COORD) as f32,
        )
    };
    Some(match p {
        DrawPaint::Solid(c) => Paint::Solid(rgba(*c)),
        DrawPaint::Linear { stops, from, to } => {
            let st: Vec<(f32, Color)> = stops.iter().take(16).map(|&(o, c)| (o, rgba(c))).collect();
            if st.is_empty() {
                return None;
            }
            Paint::Linear {
                from: map_pt(from.0, from.1),
                to: map_pt(to.0, to.1),
                stops: st,
            }
        }
        DrawPaint::Radial { stops, center, radius } => {
            let st: Vec<(f32, Color)> = stops.iter().take(16).map(|&(o, c)| (o, rgba(c))).collect();
            if st.is_empty() {
                return None;
            }
            Paint::Radial {
                center: map_pt(center.0, center.1),
                radius: ((*radius * local_scale) as f32).clamp(0.5, SAFE_LOCAL_COORD as f32),
                stops: st,
            }
        }
    })
}

fn steps_aabb(steps: &[PathStep]) -> Option<[f64; 4]> {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut push = |x: f64, y: f64| {
        if x.is_finite() && y.is_finite() {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    };
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => push(x, y),
            PathStep::CubicTo(a, b, c, d, e, f) => {
                push(a, b);
                push(c, d);
                push(e, f);
            }
            PathStep::Close => {}
        }
    }
    (x0.is_finite() && x1.is_finite()).then_some([x0, y0, x1, y1])
}

/// Clips/clamps a giant path's coordinates to an expanded viewport rect in page points.
fn clip_steps_to_rect(steps: &[PathStep], rect: [f64; 4]) -> Vec<PathStep> {
    let pad = 256.0;
    let rx0 = rect[0] - pad;
    let ry0 = rect[1] - pad;
    let rx1 = rect[2] + pad;
    let ry1 = rect[3] + pad;
    let clamp = |x: f64, y: f64| (x.clamp(rx0, rx1), y.clamp(ry0, ry1));
    steps
        .iter()
        .map(|&st| match st {
            PathStep::MoveTo(x, y) => {
                let (nx, ny) = clamp(x, y);
                PathStep::MoveTo(nx, ny)
            }
            PathStep::LineTo(x, y) => {
                let (nx, ny) = clamp(x, y);
                PathStep::LineTo(nx, ny)
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let (a, b) = clamp(x1, y1);
                let (c, d) = clamp(x2, y2);
                let (e, f) = clamp(x3, y3);
                PathStep::CubicTo(a, b, c, d, e, f)
            }
            PathStep::Close => PathStep::Close,
        })
        .collect()
}

/// Ensures every coordinate in `fp.points` satisfies `|coord| <= FILL_MAX_COORD`,
/// absorbing any scale adjustment into `fp.transform` and gradient coordinates.
fn normalize_fill_bounds(fp: &mut FillParams) -> bool {
    if fp.points.is_empty() || fp.verbs.is_empty() {
        return false;
    }
    let mut max_abs = 0.0f32;
    for &[x, y] in &fp.points {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        max_abs = max_abs.max(x.abs()).max(y.abs());
    }
    if max_abs > FILL_MAX_COORD - 1.0 {
        let factor = (SAFE_LOCAL_COORD as f32) / max_abs;
        let inv = 1.0 / factor;
        for pt in &mut fp.points {
            pt[0] *= factor;
            pt[1] *= factor;
        }
        fp.transform[0] *= inv;
        fp.transform[1] *= inv;
        fp.transform[2] *= inv;
        fp.transform[3] *= inv;
        match &mut fp.paint {
            FillPaint::Solid { .. } => {}
            FillPaint::Linear { x0, y0, x1, y1, .. } => {
                *x0 *= factor;
                *y0 *= factor;
                *x1 *= factor;
                *y1 *= factor;
            }
            FillPaint::Radial { cx, cy, radius, .. } => {
                *cx *= factor;
                *cy *= factor;
                *radius *= factor;
            }
        }
    }
    fp.transform.iter().all(|v| v.is_finite())
}
