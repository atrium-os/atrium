//! Backend-independent display list (`docs/spec/officina-diagram.md` §6.1).
//!
//! Lowers a [`Diagram`] page into a flat list of [`DrawItem`]s in **points**
//! (`72 pt = 1 in`), **top-left `(0, 0)`**, **Y-down** coordinates. The interactive
//! Pergola/Fresco canvas, PDF export (`officina-pdf`), SVG export (`svg.rs`), and
//! PNG rasterizer (`png.rs`) all render from this same display list so on-screen
//! editing and exports match pixel-for-pixel.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use officina_text::layout::{layout_para, Fonts};
use officina_text::model::{Align, CharAttrs, LineSpacing, ParaProps, TextDoc};
use officina_text::paint::{paint_para, Item as TextPaintItem};

use crate::arrows::{build_arrow, open_path_endpoints, trim_open_steps, trim_polyline};
use crate::containers::lower_data_graphic;
use crate::geom::{
    apply, clip_hatch_to_path, det, lower_shape_geoms, mul, shape_to_parent, text_to_parent,
    unmirror_text_xform, Affine2D, FillRule, PathStep, VecPath, IDENTITY,
};
use crate::jumps::{
    apply_jumps_to_polyline, find_line_jumps_with_meta, ConnectorJumpMeta, JumpCode, JumpOptions,
    JumpStyle, LineJump,
};
use crate::model::*;
use crate::shapesheet::{
    resolve_geoms, resolve_shape_fields_in_context, resolve_style, ResolvedStyle,
};
pub use crate::spatial::PageSpatialIndex;
use crate::spatial::{
    aabbs_intersect, compute_shape_aabbs_resolved, max_linear_scale, normalize_rect,
};
use crate::units::PT_PER_IN;

/// Options controlling display-list generation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawOptions {
    /// When `true`, omits construction `InfiniteLine` guides and checks `Layer::print`
    /// instead of `Layer::visible`.
    pub for_print: bool,
    /// Composite linked background pages (bottom-left aligned, cycle-guarded).
    pub include_background: bool,
    /// Optional page background fill (defaults to opaque white).
    pub page_fill: Option<Rgba>,
}

impl Default for DrawOptions {
    fn default() -> Self {
        DrawOptions {
            for_print: false,
            include_background: true,
            page_fill: Some(rgb(255, 255, 255)),
        }
    }
}

/// Resolved paint in page-space points (top-left Y-down).
#[derive(Debug, Clone, PartialEq)]
pub enum DrawPaint {
    Solid(Rgba),
    Linear {
        stops: Vec<(f32, Rgba)>,
        from: (f64, f64),
        to: (f64, f64),
    },
    Radial {
        stops: Vec<(f32, Rgba)>,
        center: (f64, f64),
        radius: f64,
    },
}

/// Resolved stroke style in points.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawStroke {
    pub color: Rgba,
    pub width_pt: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    pub dash: DashPattern,
}

/// One lowered primitive in page-space points (top-left `(0, 0)`, Y-down).
#[derive(Debug, Clone, PartialEq)]
pub enum DrawItem {
    Path {
        shape_id: Option<ShapeId>,
        steps: Vec<PathStep>,
        fill_rule: FillRule,
        fill: Option<DrawPaint>,
        stroke: Option<DrawStroke>,
    },
    Image {
        shape_id: Option<ShapeId>,
        media: MediaId,
        /// Maps image box `(0..w_pt, 0..h_pt)` Y-down into page-space points.
        xf: Affine2D,
        w_pt: f64,
        h_pt: f64,
        crop: [f64; 4],
    },
    Text {
        shape_id: ShapeId,
        /// Maps `officina_text` layout units `(lu_x, lu_y)` Y-down into page-space points.
        xf: Affine2D,
        items: Vec<TextPaintItem>,
        plain_text: String,
    },
    PushGroup {
        shape_id: Option<ShapeId>,
        opacity: f32,
    },
    PopGroup,
}

/// Lowers `doc.pages[page_idx]` into a display list in page-space points (top-left Y-down).
pub fn draw_page(
    doc: &Diagram,
    page_idx: usize,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
) -> Vec<DrawItem> {
    draw_page_in_viewport(doc, page_idx, fonts, opts, None, None)
}

/// Lowers `doc.pages[page_idx]` into a display list in page-space points (top-left Y-down),
/// optionally culling shapes and connectors outside `viewport_in = Some([min_x, min_y, max_x, max_y])`
/// (in Visio page-space inches, bottom-left Y-up).
///
/// When `index` is supplied alongside `viewport_in`, foreground visibility and line-jump
/// culling run in O(log N + k) via the prebuilt [`PageSpatialIndex`] instead of scanning
/// all N shapes on the page. Background pages (when `opts.include_background` is `true`)
/// and connectors crossing the viewport remain accurate.
pub fn draw_page_in_viewport(
    doc: &Diagram,
    page_idx: usize,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    viewport_in: Option<[f64; 4]>,
    index: Option<&PageSpatialIndex>,
) -> Vec<DrawItem> {
    let Some(fg) = doc.pages.get(page_idx) else {
        return Vec::new();
    };
    let fg_w_pt = fg.width_in.max(0.0) * PT_PER_IN;
    let fg_h_pt = fg.height_in.max(0.0) * PT_PER_IN;
    let mut out = Vec::new();

    if let Some(bg_col) = opts.page_fill {
        out.push(DrawItem::Path {
            shape_id: None,
            steps: rect_steps_pt(0.0, 0.0, fg_w_pt, fg_h_pt),
            fill_rule: FillRule::EvenOdd,
            fill: Some(DrawPaint::Solid(bg_col)),
            stroke: None,
        });
    }

    let vp = match viewport_in {
        Some(raw) => match normalize_rect(raw) {
            Some(norm) => Some(norm),
            None => return out,
        },
        None => None,
    };

    // Visio bottom-left Y-up inches → page-space top-left Y-down points.
    let page_to_pt: Affine2D = [PT_PER_IN, 0.0, 0.0, -PT_PER_IN, 0.0, fg_h_pt];

    // Global visit budgets shared across background chains and the foreground page so a
    // 32-level doubling group DAG (`2^32` virtual paths) cannot hang any caller.
    let mut remaining_visits = MAX_SHAPES_PER_PAGE;
    let mut remaining_jump_visits = MAX_SHAPES_PER_PAGE;

    // Collect background page chain (cycle-guarded, deepest background first),
    // all aligned at the foreground page's bottom-left origin (0, 0).
    if opts.include_background {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(fg.id);
        let mut cur = fg.back_page;
        while let Some(bid) = cur {
            if chain.len() >= MAX_INHERIT_DEPTH || !seen.insert(bid) {
                break;
            }
            if let Some((bp_idx, bp)) = doc.pages.iter().enumerate().find(|(_, p)| p.id == bid) {
                chain.push((bp_idx, bp));
                cur = bp.back_page;
            } else {
                break;
            }
        }
        for (bp_idx, bp) in chain.into_iter().rev() {
            if remaining_visits == 0 {
                break;
            }
            draw_page_shapes(
                doc,
                bp,
                bp_idx,
                page_idx,
                &page_to_pt,
                fonts,
                opts,
                vp,
                None,
                &mut remaining_visits,
                &mut remaining_jump_visits,
                &mut out,
            );
        }
    }

    draw_page_shapes(
        doc,
        fg,
        page_idx,
        page_idx,
        &page_to_pt,
        fonts,
        opts,
        vp,
        index,
        &mut remaining_visits,
        &mut remaining_jump_visits,
        &mut out,
    );

    if !opts.for_print && !fg.guides.is_empty() {
        crate::guides::lower_page_guides(fg, &page_to_pt, vp, &mut out);
    }

    if !opts.for_print && !doc.comments.is_empty() {
        crate::comments::lower_page_comment_pins(doc, fg, &page_to_pt, vp, fonts, &mut out);
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn draw_page_shapes(
    doc: &Diagram,
    page: &Page,
    shape_page_idx: usize,
    display_page_idx: usize,
    page_to_pt: &Affine2D,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    viewport_in: Option<[f64; 4]>,
    index: Option<&PageSpatialIndex>,
    remaining_visits: &mut usize,
    remaining_jump_visits: &mut usize,
    out: &mut Vec<DrawItem>,
) {
    if *remaining_visits == 0 {
        return;
    }
    let (jump_map, jump_opts) =
        compute_page_line_jumps(doc, page, opts, viewport_in, index, remaining_jump_visits);
    let mut visited = HashSet::new();
    if let (Some(vp), Some(idx)) = (viewport_in, index) {
        let (mut vis_tl, vis_shapes) = idx.query_visible_for_draw(vp);
        let unresolved = idx.unresolved_inherited_top_levels();
        if !unresolved.is_empty() {
            vis_tl.extend_from_slice(unresolved);
            vis_tl.sort_unstable();
            vis_tl.dedup();
        }
        for tl_order in vis_tl {
            if *remaining_visits == 0 {
                break;
            }
            let Some(&sid) = page.top_level.get(tl_order as usize) else {
                continue;
            };
            let is_unresolved = !unresolved.is_empty() && unresolved.binary_search(&tl_order).is_ok();
            draw_shape(
                doc,
                page,
                shape_page_idx,
                display_page_idx,
                sid,
                &IDENTITY,
                page_to_pt,
                &[],
                None,
                &jump_map,
                &jump_opts,
                fonts,
                opts,
                if is_unresolved { None } else { Some(&vis_shapes) },
                if is_unresolved { Some(vp) } else { None },
                0,
                remaining_visits,
                &mut visited,
                out,
            );
        }
        return;
    }

    for &sid in &page.top_level {
        if *remaining_visits == 0 {
            break;
        }
        draw_shape(
            doc,
            page,
            shape_page_idx,
            display_page_idx,
            sid,
            &IDENTITY,
            page_to_pt,
            &[],
            None,
            &jump_map,
            &jump_opts,
            fonts,
            opts,
            None,
            viewport_in,
            0,
            remaining_visits,
            &mut visited,
            out,
        );
    }
}

fn compute_page_line_jumps(
    doc: &Diagram,
    page: &Page,
    opts: &DrawOptions,
    viewport_in: Option<[f64; 4]>,
    index: Option<&PageSpatialIndex>,
    remaining_visits: &mut usize,
) -> (HashMap<ShapeId, Vec<LineJump>>, JumpOptions) {
    let jump_opts = JumpOptions {
        code: JumpCode::from_u8(page.routing.line_jump_code),
        style: JumpStyle::from_u8(page.routing.line_jump_style),
        radius_in: (0.06 * page.routing.line_jump_factor_x.max(0.1)).clamp(0.02, 0.25),
    };
    if *remaining_visits == 0 {
        return (HashMap::new(), jump_opts);
    }

    let mut visited = HashSet::new();
    if let (Some(vp), Some(idx)) = (viewport_in, index) {
        let pad = jump_opts.radius_in;
        let expanded = [vp[0] - pad, vp[1] - pad, vp[2] + pad, vp[3] + pad];
        let (mut vis_tl, vis_1d) = idx.query_visible_1d_top_level(expanded);
        let unresolved = idx.unresolved_inherited_top_levels();
        if !unresolved.is_empty() {
            vis_tl.extend_from_slice(unresolved);
            vis_tl.sort_unstable();
            vis_tl.dedup();
        }
        if vis_1d.len() + unresolved.len() < 2 {
            return (HashMap::new(), jump_opts);
        }
        let any_override = jump_opts.code != JumpCode::None
            || !unresolved.is_empty()
            || vis_1d.iter().any(|&sid| {
                page.shape(sid)
                    .and_then(|s| s.line_1d)
                    .and_then(|l| l.line_jump_code)
                    .is_some_and(|c| c != 0)
            });
        if !any_override {
            return (HashMap::new(), jump_opts);
        }
        let mut entries: Vec<(ShapeId, Vec<(f64, f64)>, ConnectorJumpMeta)> = Vec::new();
        for tl_order in vis_tl {
            if *remaining_visits == 0 {
                break;
            }
            let Some(&sid) = page.top_level.get(tl_order as usize) else { continue };
            let is_unresolved = !unresolved.is_empty() && unresolved.binary_search(&tl_order).is_ok();
            collect_connector_polylines(
                doc,
                page,
                sid,
                &IDENTITY,
                &[],
                None,
                opts,
                if is_unresolved { None } else { Some(&vis_1d) },
                if is_unresolved { Some(expanded) } else { None },
                0,
                remaining_visits,
                &mut visited,
                &mut entries,
            );
        }
        return finish_line_jumps(entries, jump_opts);
    }

    let mut has_1d = false;
    let mut any_override = false;
    for s in &page.shapes {
        if s.is_1d {
            has_1d = true;
            if s.line_1d
                .and_then(|l| l.line_jump_code)
                .is_some_and(|c| c != 0)
            {
                any_override = true;
            }
        }
    }
    if !has_1d || (jump_opts.code == JumpCode::None && !any_override) {
        return (HashMap::new(), jump_opts);
    }

    let expanded_vp = viewport_in.map(|vp| {
        let pad = jump_opts.radius_in;
        [vp[0] - pad, vp[1] - pad, vp[2] + pad, vp[3] + pad]
    });
    let mut entries: Vec<(ShapeId, Vec<(f64, f64)>, ConnectorJumpMeta)> = Vec::new();
    for &sid in &page.top_level {
        if *remaining_visits == 0 {
            break;
        }
        collect_connector_polylines(
            doc,
            page,
            sid,
            &IDENTITY,
            &[],
            None,
            opts,
            None,
            expanded_vp,
            0,
            remaining_visits,
            &mut visited,
            &mut entries,
        );
    }
    finish_line_jumps(entries, jump_opts)
}

fn finish_line_jumps(
    entries: Vec<(ShapeId, Vec<(f64, f64)>, ConnectorJumpMeta)>,
    jump_opts: JumpOptions,
) -> (HashMap<ShapeId, Vec<LineJump>>, JumpOptions) {
    if entries.len() < 2 {
        return (HashMap::new(), jump_opts);
    }
    let poly_refs: Vec<&[(f64, f64)]> = entries.iter().map(|e| e.1.as_slice()).collect();
    let metas: Vec<ConnectorJumpMeta> = entries.iter().map(|e| e.2).collect();
    let jumps = find_line_jumps_with_meta(&poly_refs, &metas, &jump_opts);

    let mut map: HashMap<ShapeId, Vec<LineJump>> = HashMap::new();
    for j in jumps {
        if let Some((sid, _, _)) = entries.get(j.connector_idx) {
            map.entry(*sid).or_default().push(j);
        }
    }
    (map, jump_opts)
}

#[allow(clippy::too_many_arguments)]
fn collect_connector_polylines(
    doc: &Diagram,
    page: &Page,
    sid: ShapeId,
    parent_visio: &Affine2D,
    inherited_layers: &[LayerId],
    inherited_master: Option<MasterId>,
    opts: &DrawOptions,
    visible_filter: Option<&HashSet<ShapeId>>,
    raw_vp: Option<[f64; 4]>,
    depth: usize,
    remaining_visits: &mut usize,
    visited: &mut HashSet<ShapeId>,
    out: &mut Vec<(ShapeId, Vec<(f64, f64)>, ConnectorJumpMeta)>,
) {
    if depth > MAX_GROUP_DEPTH || *remaining_visits == 0 || !visited.insert(sid) {
        return;
    }
    *remaining_visits -= 1;
    let Some(shape) = page.shape(sid) else { return };
    if shape.kind == ShapeKind::Guide && opts.for_print {
        return;
    }
    if !shape.is_1d && shape.kind != ShapeKind::Group {
        return;
    }
    if let Some(vis) = visible_filter {
        if shape.kind != ShapeKind::Group && !vis.contains(&sid) {
            return;
        }
    }
    let eff_layers = if shape.layer_members.is_empty() {
        inherited_layers
    } else {
        &shape.layer_members
    };
    let (visible, print, ..) = page.effective_layer_state(eff_layers);
    if opts.for_print {
        if !print {
            return;
        }
    } else if !visible {
        return;
    }

    let eff_master = shape.master_id.or(inherited_master);
    let m_visio = mul(parent_visio, &shape_to_parent(&shape.xform));

    let own_visible = match (visible_filter, raw_vp) {
        (Some(vis), _) => vis.contains(&sid),
        (None, Some(vp)) => {
            let (bb, _, unb) = compute_shape_aabbs_resolved(
                Some(doc),
                eff_master,
                shape,
                &m_visio,
                max_linear_scale(&m_visio),
            );
            unb || aabbs_intersect(bb, vp)
        }
        (None, None) => true,
    };

    if shape.is_1d && own_visible {
        let geoms = resolve_geoms_cow(doc, shape, eff_master);
        let local_paths = lower_shape_geoms(&geoms, shape.xform.width, shape.xform.height);
        if let Some(vp) = local_paths.iter().find(|p| p.stroked && is_open_polyline(p)) {
            if let Some(local_poly) = extract_polyline(vp) {
                if local_poly.len() >= 2 {
                    let page_poly: Vec<(f64, f64)> =
                        local_poly.into_iter().map(|(x, y)| apply(&m_visio, x, y)).collect();
                    let line = shape.line_1d.unwrap_or_default();
                    let route_order = out.len();
                    out.push((
                        sid,
                        page_poly,
                        ConnectorJumpMeta {
                            code_override: line.line_jump_code,
                            route_order,
                            allow_jump: true,
                            allow_be_jumped: line.shape_splittable,
                        },
                    ));
                }
            }
        }
    }

    if shape.kind == ShapeKind::Group {
        for &cid in &shape.children {
            if *remaining_visits == 0 {
                break;
            }
            collect_connector_polylines(
                doc,
                page,
                cid,
                &m_visio,
                eff_layers,
                eff_master,
                opts,
                visible_filter,
                raw_vp,
                depth + 1,
                remaining_visits,
                visited,
                out,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_shape(
    doc: &Diagram,
    page: &Page,
    shape_page_idx: usize,
    display_page_idx: usize,
    sid: ShapeId,
    parent_visio: &Affine2D,
    page_to_pt: &Affine2D,
    inherited_layers: &[LayerId],
    inherited_master: Option<MasterId>,
    jump_map: &HashMap<ShapeId, Vec<LineJump>>,
    jump_opts: &JumpOptions,
    fonts: &dyn Fonts,
    opts: &DrawOptions,
    visible_filter: Option<&HashSet<ShapeId>>,
    raw_vp: Option<[f64; 4]>,
    depth: usize,
    remaining_visits: &mut usize,
    visited: &mut HashSet<ShapeId>,
    out: &mut Vec<DrawItem>,
) {
    if depth > MAX_GROUP_DEPTH || *remaining_visits == 0 || !visited.insert(sid) {
        return;
    }
    *remaining_visits -= 1;
    let Some(shape) = page.shape(sid) else { return };
    if shape.kind == ShapeKind::Guide && opts.for_print {
        return;
    }

    let eff_layers = if shape.layer_members.is_empty() {
        inherited_layers
    } else {
        &shape.layer_members
    };
    let (visible, print, _, _, _, layer_color) = page.effective_layer_state(eff_layers);
    if opts.for_print {
        if !print {
            return;
        }
    } else if !visible {
        return;
    }

    let eff_master = shape.master_id.or(inherited_master);
    let m_visio = mul(parent_visio, &shape_to_parent(&shape.xform));

    // Fast path for pure structural container groups (no own geometry, text, data graphic,
    // master, or group opacity): avoids redundant style/geometry allocations during deep traversal.
    if shape.kind == ShapeKind::Group
        && shape.geoms.is_empty()
        && shape.text.is_empty()
        && shape.data_graphic.is_none()
        && eff_master.is_none()
        && shape.style.opacity.is_none()
        && shape.style.fill_style.is_none()
    {
        for &cid in &shape.children {
            if *remaining_visits == 0 {
                break;
            }
            draw_shape(
                doc,
                page,
                shape_page_idx,
                display_page_idx,
                cid,
                &m_visio,
                page_to_pt,
                eff_layers,
                eff_master,
                jump_map,
                jump_opts,
                fonts,
                opts,
                visible_filter,
                raw_vp,
                depth + 1,
                remaining_visits,
                visited,
                out,
            );
        }
        return;
    }

    let own_visible = match (visible_filter, raw_vp) {
        (Some(vis), _) => vis.contains(&sid),
        (None, Some(vp)) => {
            let (bb, _, unb) = compute_shape_aabbs_resolved(
                Some(doc),
                eff_master,
                shape,
                &m_visio,
                max_linear_scale(&m_visio),
            );
            unb || aabbs_intersect(bb, vp)
        }
        (None, None) => true,
    };
    if !own_visible && shape.kind != ShapeKind::Group {
        return;
    }

    let mut style = resolve_style(doc, shape, eff_master);
    let opacity = style.opacity.clamp(0.0, 1.0);
    let pushed_group = opacity < 0.999;
    let group_start_len = out.len();
    if pushed_group {
        out.push(DrawItem::PushGroup { shape_id: Some(sid), opacity });
    }

    let m_pt = mul(page_to_pt, &m_visio);

    let dg_lowered = if own_visible {
        let dg = lower_data_graphic(doc, shape, &m_pt, fonts);
        if let Some(fill_col) = dg.fill_override {
            style.fill = Fill::Solid(fill_col);
        }
        dg
    } else {
        crate::containers::DataGraphicLowered::default()
    };

    if own_visible {
        // 1. Foreign embedded image shape.
        if let ShapeKind::Foreign { media: Some(media) } = shape.kind {
            let w_pt = shape.xform.width.max(0.0) * PT_PER_IN;
            let h_pt = shape.xform.height.max(0.0) * PT_PER_IN;
            if w_pt > 0.0 && h_pt > 0.0 {
                // Map image box (0..w_pt, 0..h_pt) Y-down into shape local inches (0..w, h..0) Y-up.
                let local_to_in: Affine2D = [
                    1.0 / PT_PER_IN,
                    0.0,
                    0.0,
                    -1.0 / PT_PER_IN,
                    0.0,
                    shape.xform.height,
                ];
                out.push(DrawItem::Image {
                    shape_id: Some(sid),
                    media,
                    xf: mul(&m_pt, &local_to_in),
                    w_pt,
                    h_pt,
                    crop: [0.0; 4],
                });
            }
        }

        // 2. Shape geometry paths, hatches, shadows, line jumps, and arrowheads.
        let geoms = resolve_geoms_cow(doc, shape, eff_master);
        let local_paths = lower_shape_geoms(&geoms, shape.xform.width, shape.xform.height);
        let layer_rgba = layer_color.map(|rgb24| (rgb24 << 8) | 0xFF);
        let shape_jumps = jump_map.get(&sid).map(|v| v.as_slice()).unwrap_or(&[]);

        let resolved_stroke = {
            let st = &style.stroke;
            if st.width_pt > 0.0 {
                layer_rgba
                    .or_else(|| st.color.map(|c| c.resolve(&doc.theme, &doc.palette)))
                    .map(|col| {
                        (
                            DrawStroke {
                                color: col,
                                width_pt: st.width_pt,
                                cap: st.cap,
                                join: st.join,
                                miter_limit: st.miter_limit.max(1.0),
                                dash: st.dash.clone(),
                            },
                            st,
                        )
                    })
            } else {
                None
            }
        };

        // Optional drop shadow behind filled/stroked paths.
        if let Some(sh) = style.shadow {
            let sh_col = with_alpha(sh.color.resolve(&doc.theme, &doc.palette), sh.opacity);
            let shift: Affine2D = [1.0, 0.0, 0.0, 1.0, sh.offset_x_in * PT_PER_IN, -sh.offset_y_in * PT_PER_IN];
            let sh_xf = mul(&shift, &m_pt);
            for vp in &local_paths {
                if vp.filled && !matches!(style.fill, Fill::None) {
                    out.push(DrawItem::Path {
                        shape_id: Some(sid),
                        steps: transform_steps(&vp.steps, &sh_xf),
                        fill_rule: vp.fill_rule,
                        fill: Some(DrawPaint::Solid(sh_col)),
                        stroke: None,
                    });
                }
            }
        }

        let mut applied_jumps_once = false;
        for vp in &local_paths {
            // Handle picture fill inside shape bounding box.
            if vp.filled {
                if let Fill::Picture { media, crop } = style.fill {
                    let w_pt = shape.xform.width.max(0.0) * PT_PER_IN;
                    let h_pt = shape.xform.height.max(0.0) * PT_PER_IN;
                    if w_pt > 0.0 && h_pt > 0.0 {
                        let local_to_in: Affine2D = [
                            1.0 / PT_PER_IN,
                            0.0,
                            0.0,
                            -1.0 / PT_PER_IN,
                            0.0,
                            shape.xform.height,
                        ];
                        out.push(DrawItem::Image {
                            shape_id: Some(sid),
                            media,
                            xf: mul(&m_pt, &local_to_in),
                            w_pt,
                            h_pt,
                            crop,
                        });
                    }
                }
            }

            // Fill paint (or hatch background).
            let fill_paint = if vp.filled {
                resolve_draw_paint(
                    doc,
                    &style.fill,
                    layer_rgba,
                    shape.xform.width,
                    shape.xform.height,
                    &m_pt,
                )
            } else {
                None
            };

            // Handle arrowheads (on open polylines AND curved cubic paths) + line jumps.
            let mut emitted_special_stroke = false;
            if vp.stroked {
                if let Some((ref dstroke, raw_stroke)) = resolved_stroke {
                    let has_arrows = raw_stroke.begin_arrow > 0 || raw_stroke.end_arrow > 0;
                    let has_jumps = !shape_jumps.is_empty() && !applied_jumps_once && is_open_polyline(vp);

                    if is_open_polyline(vp) && (has_arrows || has_jumps) {
                        if let Some(poly) = extract_polyline(vp) {
                            if poly.len() >= 2 {
                                let sw_in = (raw_stroke.width_pt / PT_PER_IN).max(1.0 / 72.0);
                                let begin_dir = (poly[0].0 - poly[1].0, poly[0].1 - poly[1].1);
                                let n = poly.len();
                                let end_dir = (poly[n - 1].0 - poly[n - 2].0, poly[n - 1].1 - poly[n - 2].1);
                                let b_arrow = build_arrow(
                                    raw_stroke.begin_arrow,
                                    raw_stroke.begin_arrow_size,
                                    poly[0],
                                    begin_dir,
                                    sw_in,
                                );
                                let e_arrow = build_arrow(
                                    raw_stroke.end_arrow,
                                    raw_stroke.end_arrow_size,
                                    poly[n - 1],
                                    end_dir,
                                    sw_in,
                                );
                                let t_start = b_arrow.as_ref().map_or(0.0, |a| a.trim_in);
                                let t_end = e_arrow.as_ref().map_or(0.0, |a| a.trim_in);
                                let trimmed = trim_polyline(&poly, t_start, t_end);
                                if trimmed.len() >= 2 {
                                    let shaft_steps_pt = if has_jumps {
                                        applied_jumps_once = true;
                                        let page_trimmed: Vec<(f64, f64)> = trimmed
                                            .iter()
                                            .map(|&(x, y)| apply(&m_visio, x, y))
                                            .collect();
                                        let jumped_page = apply_jumps_to_polyline(
                                            &page_trimmed,
                                            shape_jumps,
                                            jump_opts.style,
                                            jump_opts.radius_in,
                                        );
                                        transform_steps(&jumped_page, page_to_pt)
                                    } else {
                                        let mut shaft = Vec::with_capacity(trimmed.len());
                                        for (i, &(x, y)) in trimmed.iter().enumerate() {
                                            if i == 0 {
                                                shaft.push(PathStep::MoveTo(x, y));
                                            } else {
                                                shaft.push(PathStep::LineTo(x, y));
                                            }
                                        }
                                        transform_steps(&shaft, &m_pt)
                                    };
                                    out.push(DrawItem::Path {
                                        shape_id: Some(sid),
                                        steps: shaft_steps_pt,
                                        fill_rule: vp.fill_rule,
                                        fill: fill_paint.clone(),
                                        stroke: Some(dstroke.clone()),
                                    });
                                }
                                emit_arrows(sid, b_arrow, e_arrow, dstroke, &m_pt, out);
                                emitted_special_stroke = true;
                            }
                        }
                    } else if has_arrows {
                        // Curved open connector paths (MoveTo + CubicTo/LineTo).
                        if let Some((s_tip, s_dir, e_tip, e_dir)) = open_path_endpoints(&vp.steps) {
                            let sw_in = (raw_stroke.width_pt / PT_PER_IN).max(1.0 / 72.0);
                            let b_arrow = build_arrow(
                                raw_stroke.begin_arrow,
                                raw_stroke.begin_arrow_size,
                                s_tip,
                                s_dir,
                                sw_in,
                            );
                            let e_arrow = build_arrow(
                                raw_stroke.end_arrow,
                                raw_stroke.end_arrow_size,
                                e_tip,
                                e_dir,
                                sw_in,
                            );
                            let t_start = b_arrow.as_ref().map_or(0.0, |a| a.trim_in);
                            let t_end = e_arrow.as_ref().map_or(0.0, |a| a.trim_in);
                            let trimmed_steps = trim_open_steps(&vp.steps, t_start, t_end);
                            if trimmed_steps.len() >= 2 {
                                out.push(DrawItem::Path {
                                    shape_id: Some(sid),
                                    steps: transform_steps(&trimmed_steps, &m_pt),
                                    fill_rule: vp.fill_rule,
                                    fill: fill_paint.clone(),
                                    stroke: Some(dstroke.clone()),
                                });
                            }
                            emit_arrows(sid, b_arrow, e_arrow, dstroke, &m_pt, out);
                            emitted_special_stroke = true;
                        }
                    }
                }
            }

            if !emitted_special_stroke {
                let stroke_opt = if vp.stroked {
                    resolved_stroke.as_ref().map(|(ds, _)| ds.clone())
                } else {
                    None
                };
                if fill_paint.is_some() || stroke_opt.is_some() {
                    out.push(DrawItem::Path {
                        shape_id: Some(sid),
                        steps: transform_steps(&vp.steps, &m_pt),
                        fill_rule: vp.fill_rule,
                        fill: fill_paint,
                        stroke: stroke_opt,
                    });
                }
            }

            // Analytical hatch fill strokes clipped to shape interior (§6.2 Rule 3).
            if vp.filled {
                if let Fill::Hatch { pattern, fg, spacing_in, .. } = style.fill {
                    let segs = clip_hatch_to_path(vp, pattern, spacing_in.max(0.02), 2_048);
                    if !segs.is_empty() {
                        let mut steps = Vec::with_capacity(segs.len() * 2);
                        for (p0, p1) in segs {
                            steps.push(PathStep::MoveTo(p0.0, p0.1));
                            steps.push(PathStep::LineTo(p1.0, p1.1));
                        }
                        let fg_col = layer_rgba.unwrap_or_else(|| fg.resolve(&doc.theme, &doc.palette));
                        out.push(DrawItem::Path {
                            shape_id: Some(sid),
                            steps: transform_steps(&steps, &m_pt),
                            fill_rule: FillRule::EvenOdd,
                            fill: None,
                            stroke: Some(DrawStroke {
                                color: fg_col,
                                width_pt: 0.75,
                                cap: LineCap::Butt,
                                join: LineJoin::Miter,
                                miter_limit: 4.0,
                                dash: DashPattern::Solid,
                            }),
                        });
                    }
                }
            }
        }
    }

    // 3. Group children in z-order.
    if shape.kind == ShapeKind::Group {
        for &cid in &shape.children {
            if *remaining_visits == 0 {
                break;
            }
            draw_shape(
                doc,
                page,
                shape_page_idx,
                display_page_idx,
                cid,
                &m_visio,
                page_to_pt,
                eff_layers,
                eff_master,
                jump_map,
                jump_opts,
                fonts,
                opts,
                visible_filter,
                raw_vp,
                depth + 1,
                remaining_visits,
                visited,
                out,
            );
        }
    }

    // 4. Shape text block (un-mirrored M_text, live `<fld>` evaluation, shaped via officina-text).
    if own_visible && !shape.text.is_empty() {
        emit_shape_text(
            doc,
            shape_page_idx,
            display_page_idx,
            shape,
            &style,
            &m_visio,
            page_to_pt,
            fonts,
            out,
        );
    }

    // 5. Data Graphic visual overlays (`TextCallout`, `DataBar`, `IconSet`).
    if own_visible && !dg_lowered.overlays.is_empty() {
        out.extend(dg_lowered.overlays);
    }

    if pushed_group {
        if out.len() == group_start_len + 1 {
            out.pop();
        } else {
            out.push(DrawItem::PopGroup);
        }
    }
}

fn resolve_geoms_cow<'a>(
    doc: &Diagram,
    shape: &'a Shape,
    eff_master: Option<MasterId>,
) -> Cow<'a, [GeomSection]> {
    if eff_master.is_none()
        && shape.geoms.iter().all(|g| !g.del)
        && shape.geoms.windows(2).all(|w| w[0].ix < w[1].ix)
    {
        Cow::Borrowed(&shape.geoms)
    } else {
        Cow::Owned(resolve_geoms(doc, shape, eff_master))
    }
}

fn emit_arrows(
    sid: ShapeId,
    b_arrow: Option<crate::arrows::ArrowGeometry>,
    e_arrow: Option<crate::arrows::ArrowGeometry>,
    dstroke: &DrawStroke,
    m_pt: &Affine2D,
    out: &mut Vec<DrawItem>,
) {
    for arrow in b_arrow.into_iter().chain(e_arrow) {
        if let Some(fp) = arrow.fill {
            out.push(DrawItem::Path {
                shape_id: Some(sid),
                steps: transform_steps(&fp.steps, m_pt),
                fill_rule: fp.fill_rule,
                fill: Some(DrawPaint::Solid(dstroke.color)),
                stroke: None,
            });
        }
        if let Some(sp) = arrow.stroke {
            out.push(DrawItem::Path {
                shape_id: Some(sid),
                steps: transform_steps(&sp.steps, m_pt),
                fill_rule: sp.fill_rule,
                fill: None,
                stroke: Some(DrawStroke {
                    dash: DashPattern::Solid,
                    ..dstroke.clone()
                }),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_shape_text(
    doc: &Diagram,
    shape_page_idx: usize,
    display_page_idx: usize,
    shape: &Shape,
    style: &ResolvedStyle,
    m_shape_visio: &Affine2D,
    page_to_pt: &Affine2D,
    fonts: &dyn Fonts,
    out: &mut Vec<DrawItem>,
) {
    let shape_text: Cow<'_, ShapeText> = if shape.text.fields.is_empty() {
        Cow::Borrowed(&shape.text)
    } else {
        Cow::Owned(resolve_shape_fields_in_context(
            doc,
            shape_page_idx,
            display_page_idx,
            shape,
        ))
    };

    let txt_w_in = shape_text
        .xform
        .map_or(shape.xform.width, |t| t.width)
        .abs()
        .max(0.25);
    let txt_h_in = shape_text
        .xform
        .map_or(shape.xform.height, |t| t.height)
        .abs()
        .max(0.15);

    let m_txt_raw = match shape_text.xform.as_ref() {
        Some(t) => text_to_parent(m_shape_visio, t),
        None => *m_shape_visio,
    };
    let m_txt_visio = if det(&m_txt_raw) < 0.0 {
        unmirror_text_xform(m_txt_raw, txt_w_in, txt_h_in)
    } else {
        m_txt_raw
    };
    let m_txt_pt = mul(page_to_pt, &m_txt_visio);

    let [ml, mt, mr, mb] = style.text_margin_in;
    let inner_w_in = (txt_w_in - ml - mr).max(0.1);
    let inner_h_in = (txt_h_in - mt - mb).max(0.1);

    // Optional text halo background (Visio `TextBkgnd`).
    if let Some(bg) = style.text_bkgnd {
        let bg_col = bg.resolve(&doc.theme, &doc.palette);
        let box_steps = vec![
            PathStep::MoveTo(0.0, 0.0),
            PathStep::LineTo(txt_w_in, 0.0),
            PathStep::LineTo(txt_w_in, txt_h_in),
            PathStep::LineTo(0.0, txt_h_in),
            PathStep::Close,
        ];
        out.push(DrawItem::Path {
            shape_id: Some(shape.id),
            steps: transform_steps(&box_steps, &m_txt_pt),
            fill_rule: FillRule::EvenOdd,
            fill: Some(DrawPaint::Solid(bg_col)),
            stroke: None,
        });
    }

    // Build temporary `officina_text::model::TextDoc` from `ShapeText`.
    let mut tdoc = TextDoc::new();
    let mut paragraphs: Vec<(String, Vec<(u32, u32)>, u32)> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_runs: Vec<(u32, u32)> = Vec::new();
    let mut cur_para_ix = shape_text.runs.first().map_or(0, |r| r.para_ix);

    for run in &shape_text.runs {
        let chunk = if let Some(fix) = run.field_ix {
            shape_text
                .fields
                .iter()
                .find(|f| f.ix == fix)
                .map(|f| f.cached.as_str())
                .unwrap_or(run.text.as_str())
        } else {
            run.text.as_str()
        };
        let cs = shape_text
            .char_styles
            .iter()
            .find(|c| c.ix == run.char_ix)
            .cloned()
            .unwrap_or_default();
        let col_rgba = cs.color.resolve(&doc.theme, &doc.palette);
        let attr_id = tdoc.attrs.intern(CharAttrs {
            bold: Some(cs.bold),
            italic: Some(cs.italic),
            underline: Some(cs.underline),
            strike: Some(cs.strike),
            size: Some((cs.size_pt * 2.0).round().clamp(2.0, 2000.0) as u16),
            color: Some(col_rgba >> 8),
            family: Some(Arc::from(cs.font.as_str())),
            ..CharAttrs::default()
        });

        for (li, seg) in chunk.split('\n').enumerate() {
            if li > 0 {
                paragraphs.push((
                    std::mem::take(&mut cur_text),
                    std::mem::take(&mut cur_runs),
                    cur_para_ix,
                ));
                cur_para_ix = run.para_ix;
            }
            if !seg.is_empty() {
                let start = cur_text.len() as u32;
                cur_text.push_str(seg);
                cur_runs.push((start, attr_id));
            }
        }
    }
    paragraphs.push((cur_text, cur_runs, cur_para_ix));

    for (text, runs, para_ix) in paragraphs {
        let bi = tdoc.push_para(&text, 0, runs);
        let ps = shape_text
            .para_styles
            .iter()
            .find(|p| p.ix == para_ix)
            .cloned()
            .unwrap_or_default();
        let align = match ps.align {
            HAlign::Left => Align::Start,
            HAlign::Center => Align::Center,
            HAlign::Right => Align::End,
            HAlign::Justify => Align::Justify,
        };
        let mult = (ps.line_spacing * 100.0).round().clamp(50.0, 500.0) as u16;
        tdoc.blocks.update(bi, |b| {
            if let Some(p) = b.as_para_mut() {
                p.props = ParaProps {
                    align: Some(align),
                    space_before: Some((ps.space_before_pt * 20.0).round() as i32),
                    space_after: Some((ps.space_after_pt * 20.0).round() as i32),
                    line_spacing: Some(LineSpacing::Multiple(mult)),
                    ..ParaProps::default()
                };
            }
        });
    }

    let width_lu = (inner_w_in * PT_PER_IN * officina_text::LU as f64).round().max(officina_text::LU as f64) as i64;
    let avail_h_lu = (inner_h_in * PT_PER_IN * officina_text::LU as f64).round().max(officina_text::LU as f64) as i64;

    let mut layouts = Vec::new();
    let mut total_h_lu = 0i64;
    let n = tdoc.blocks.len();
    for i in 0..n {
        let Some(p) = tdoc.para(i) else { continue };
        let pl = layout_para(&tdoc, p, width_lu, fonts);
        if i > 0 {
            total_h_lu += pl.space_before;
        }
        let top = total_h_lu;
        total_h_lu += pl.height;
        if i + 1 < n {
            total_h_lu += pl.space_after;
        }
        layouts.push((i, pl, top));
    }

    let v_align = style.v_align;
    let dy_lu = match v_align {
        VAlign::Top => 0,
        VAlign::Middle => (avail_h_lu - total_h_lu) / 2,
        VAlign::Bottom => avail_h_lu - total_h_lu,
    };

    let mut items = Vec::new();
    for (bi, pl, top) in &layouts {
        let Some(p) = tdoc.para(*bi) else { continue };
        paint_para(&mut items, &tdoc, fonts, pl, &p.text, 0, *top + dy_lu, None);
    }
    if items.is_empty() {
        return;
    }

    // Map layout units `(lu_x, lu_y)` (top-left of inner box, Y-down) into shape-local
    // Visio inches `(in_x, in_y)` (bottom-left of text box, Y-up):
    //   in_x = ml + lu_x / (72 * LU)
    //   in_y = (txt_h_in - mt) - lu_y / (72 * LU)
    let lu_to_in = 1.0 / (PT_PER_IN * officina_text::LU as f64);
    let lu_to_visio: Affine2D = [lu_to_in, 0.0, 0.0, -lu_to_in, ml, txt_h_in - mt];
    let text_xf = mul(&m_txt_pt, &lu_to_visio);

    out.push(DrawItem::Text {
        shape_id: shape.id,
        xf: text_xf,
        items,
        plain_text: shape_text.plain_string(),
    });
}

fn resolve_draw_paint(
    doc: &Diagram,
    fill: &Fill,
    layer_rgba: Option<Rgba>,
    w_in: f64,
    h_in: f64,
    m_pt: &Affine2D,
) -> Option<DrawPaint> {
    match fill {
        Fill::None | Fill::Picture { .. } => None,
        Fill::Solid(c) => Some(DrawPaint::Solid(
            layer_rgba.unwrap_or_else(|| c.resolve(&doc.theme, &doc.palette)),
        )),
        Fill::Hatch { bg, .. } => bg.map(|c| DrawPaint::Solid(c.resolve(&doc.theme, &doc.palette))),
        Fill::Linear { stops, angle_deg } => {
            if stops.is_empty() {
                return None;
            }
            let rad = angle_deg.to_radians();
            let (dx, dy) = (rad.cos(), rad.sin());
            let cx = w_in * 0.5;
            let cy = h_in * 0.5;
            let half = ((w_in * dx).abs() + (h_in * dy).abs()) * 0.5;
            let p0 = apply(m_pt, cx - dx * half, cy - dy * half);
            let p1 = apply(m_pt, cx + dx * half, cy + dy * half);
            let st = stops
                .iter()
                .map(|s| (s.pos.clamp(0.0, 1.0), s.color.resolve(&doc.theme, &doc.palette)))
                .collect();
            Some(DrawPaint::Linear { stops: st, from: p0, to: p1 })
        }
        Fill::Radial { stops, cx, cy, radius } => {
            if stops.is_empty() {
                return None;
            }
            let c_pt = apply(m_pt, cx * w_in, cy * h_in);
            let edge_pt = apply(m_pt, (cx + radius) * w_in, cy * h_in);
            let r_pt = (edge_pt.0 - c_pt.0).hypot(edge_pt.1 - c_pt.1).max(1.0);
            let st = stops
                .iter()
                .map(|s| (s.pos.clamp(0.0, 1.0), s.color.resolve(&doc.theme, &doc.palette)))
                .collect();
            Some(DrawPaint::Radial { stops: st, center: c_pt, radius: r_pt })
        }
    }
}

fn transform_steps(steps: &[PathStep], m: &Affine2D) -> Vec<PathStep> {
    steps
        .iter()
        .map(|&s| match s {
            PathStep::MoveTo(x, y) => {
                let (nx, ny) = apply(m, x, y);
                PathStep::MoveTo(nx, ny)
            }
            PathStep::LineTo(x, y) => {
                let (nx, ny) = apply(m, x, y);
                PathStep::LineTo(nx, ny)
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let (nx1, ny1) = apply(m, x1, y1);
                let (nx2, ny2) = apply(m, x2, y2);
                let (nx3, ny3) = apply(m, x3, y3);
                PathStep::CubicTo(nx1, ny1, nx2, ny2, nx3, ny3)
            }
            PathStep::Close => PathStep::Close,
        })
        .collect()
}

fn rect_steps_pt(x: f64, y: f64, w: f64, h: f64) -> Vec<PathStep> {
    vec![
        PathStep::MoveTo(x, y),
        PathStep::LineTo(x + w, y),
        PathStep::LineTo(x + w, y + h),
        PathStep::LineTo(x, y + h),
        PathStep::Close,
    ]
}

fn is_open_polyline(vp: &VecPath) -> bool {
    vp.steps.len() >= 2
        && matches!(vp.steps.first(), Some(PathStep::MoveTo(..)))
        && vp.steps[1..].iter().all(|s| matches!(s, PathStep::LineTo(..)))
}

fn extract_polyline(vp: &VecPath) -> Option<Vec<(f64, f64)>> {
    let mut pts = Vec::with_capacity(vp.steps.len());
    for &st in &vp.steps {
        match st {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => pts.push((x, y)),
            _ => return None,
        }
    }
    Some(pts)
}

fn with_alpha(c: Rgba, opacity: f32) -> Rgba {
    let a = ((c & 0xFF) as f32 * opacity.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u32;
    (c & 0xFFFF_FF00) | a
}

/// Converts a [`DashPattern`] + line width (pt) to concrete dash/gap lengths in points.
pub fn dash_lengths_pt(dash: &DashPattern, width_pt: f64) -> Option<(Vec<f64>, f64)> {
    let w = width_pt.max(0.75);
    match dash {
        DashPattern::Solid => None,
        DashPattern::Dash => Some((vec![w * 4.0, w * 3.0], 0.0)),
        DashPattern::Dot => Some((vec![w, w * 2.0], 0.0)),
        DashPattern::DashDot => Some((vec![w * 4.0, w * 2.0, w, w * 2.0], 0.0)),
        DashPattern::DashDotDot => Some((vec![w * 4.0, w * 2.0, w, w * 2.0, w, w * 2.0], 0.0)),
        DashPattern::LongDash => Some((vec![w * 8.0, w * 3.0], 0.0)),
        DashPattern::Custom(v, phase) => (!v.is_empty()).then(|| (v.clone(), *phase)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_text::layout::FixedFonts;
    use std::time::{Duration, Instant};

    fn build_doubling_group_dag_page(page_id: PageId, name: &str, levels: usize) -> Page {
        let mut page = Page::new(page_id, name);
        // Enable line jumps to exercise `collect_connector_polylines` budget too.
        page.routing.line_jump_code = 1;
        let leaf = Shape::new_rect(1, 1.0, 1.0, 1.0, 1.0);
        page.shapes.push(leaf);
        for lvl in 1..=levels {
            let sid = (lvl + 1) as ShapeId;
            let child_id = lvl as ShapeId;
            let mut grp = Shape::new_rect(sid, 0.0, 0.0, 2.0, 2.0);
            grp.kind = ShapeKind::Group;
            grp.name = format!("G{lvl}");
            grp.geoms.clear();
            grp.children = vec![child_id, child_id];
            page.shapes.push(grp);
        }
        page.top_level.push((levels + 1) as ShapeId);
        page
    }

    #[test]
    fn doubling_32_level_group_dag_terminates_under_budget() {
        let mut doc = Diagram::new();
        let mut bg = build_doubling_group_dag_page(2, "BgDag", MAX_GROUP_DEPTH);
        bg.is_background = true;
        let mut fg = build_doubling_group_dag_page(1, "FgDag", MAX_GROUP_DEPTH);
        fg.back_page = Some(2);
        doc.pages = vec![fg, bg];

        let t0 = Instant::now();
        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "32-level doubling group DAG took {elapsed:?}, expected < 50 ms"
        );
        // Shared budget across background + foreground caps emitted items to <= MAX_SHAPES_PER_PAGE + page_fill.
        assert!(
            items.len() <= MAX_SHAPES_PER_PAGE + 2,
            "emitted {} items, exceeding visit cap",
            items.len()
        );
        assert!(
            !items.is_empty(),
            "expected at least page fill / bounded shapes to be emitted"
        );
    }
}
