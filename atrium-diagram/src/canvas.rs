//! Vector canvas tool state, hit-testing, `LivePreview` drag/resize/rotate,
//! smart alignment/distribution guides, live connector routing, and in-group
//! editing (`docs/spec/officina-diagram.md` §5.4, §5.7, §6.4).

use std::time::Instant;

use officina_core::history::Op;
use officina_diagram::containers;
use officina_diagram::dimension::{DimensionKind, DimensionUnit};
use officina_diagram::geom::{apply, hit_test_page, shape_to_parent};
use officina_diagram::guides::{compute_smart_guides, GuideLine};
use officina_diagram::model::{
    Color, Connect, Fill, GeomRow, GeomSection, GuideAxis, Shape, ShapeId, ShapeKind, ShapeText,
    Stroke, Xform2D, FROM_PART_BEGIN, FROM_PART_END, TO_PART_CONNECTION_BASE, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::path_edit::{
    delete_vertex_ops, extract_editable_vertices, insert_vertex_ops, move_vertex_ops, HandleKind,
    MAX_FREEHAND_POINTS,
};
use officina_diagram::routing::{self, LineRouteExt, RouteOptions, RouteStyle};
use pergola::event::Modifiers;
use pergola::geom::{Point, Rect};
use pergola::interaction::DragPhase;

use crate::doc::Doc;
use crate::frame::FrameEdit;
use crate::render::{
    composed_shape_xform, connector_waypoint_handles, resize_handle_centers, rotate_handle_center,
    selection_screen_aabb, shape_screen_aabb, Camera, ConnectorHandleKind, OverlayState,
};

/// Active canvas tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tool {
    #[default]
    Select,
    Connector {
        style: RouteStyle,
        ext: LineRouteExt,
    },
    QuickShape(QuickShapeKind),
    Text,
    Pan,
    Pen,
    VertexEdit,
    Dimension,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickShapeKind {
    Rectangle,
    RoundedRect,
    Ellipse,
    Diamond,
}

/// Active interactive drag gesture.
#[derive(Debug, Clone)]
enum DragMode {
    Move {
        start_in: (f64, f64),
        orig_pins: Vec<(ShapeId, f64, f64)>,
        orig_bbox: Option<[f64; 4]>,
        moved: bool,
    },
    Resize {
        handle: usize,
        shape_id: ShapeId,
        orig_xform: Xform2D,
        start_in: (f64, f64),
    },
    Rotate {
        shape_id: ShapeId,
        center_in: (f64, f64),
        start_angle: f64,
        orig_angle: f64,
        rotated: bool,
    },
    Control {
        shape_id: ShapeId,
        ctrl_idx: usize,
        orig_xy: (f64, f64),
    },
    ConnectorWaypoint {
        shape_id: ShapeId,
        wp_idx: usize,
        orig_waypoints: Vec<(f64, f64)>,
        waypoints: Vec<(f64, f64)>,
        moved: bool,
    },
    ConnectorEndpoint {
        shape_id: ShapeId,
        is_begin: bool,
        orig_connects: Vec<Connect>,
        cur_in: (f64, f64),
        cur_glue: Option<(ShapeId, i32)>,
        moved: bool,
    },
    Marquee {
        start: Point,
        cur: Point,
    },
    Pan {
        start: Point,
        orig_origin: (f64, f64),
    },
    Connector {
        start_in: (f64, f64),
        cur_in: (f64, f64),
        start_glue: Option<(ShapeId, i32)>,
        end_glue: Option<(ShapeId, i32)>,
        style: RouteStyle,
        ext: LineRouteExt,
        preview_pts: Vec<(f64, f64)>,
        from_select_port: Option<ShapeId>,
    },
    Freehand {
        pts: Vec<(f64, f64)>,
    },
    Vertex {
        shape_id: ShapeId,
        sec_ix: u32,
        row_ix: usize,
        handle: HandleKind,
        moved: bool,
    },
    Dimension {
        start_in: (f64, f64),
        cur_in: (f64, f64),
        kind: DimensionKind,
        offset_in: f64,
    },
}

/// Outcome of a canvas interaction that the top-level app should act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasOutcome {
    None,
    Changed,
    OpenUri(String),
    JumpToPage(usize),
}

/// Mutable state of the vector canvas.
pub struct CanvasState {
    pub camera: Camera,
    pub tool: Tool,
    pub selected: Vec<ShapeId>,
    pub editing_group: Option<ShapeId>,
    pub text_edit: Option<FrameEdit>,
    pub show_grid: bool,
    pub snap_to_grid: bool,
    pub cursor_in: (f64, f64),
    pub hover_port: Option<(ShapeId, usize)>,
    pub hover_shape: Option<ShapeId>,
    pub hover_dynamic_shape: Option<ShapeId>,
    pub smart_guides: Vec<GuideLine>,
    pub active_vertex: Option<(u32, usize, HandleKind)>,
    drag: Option<DragMode>,
    last_press: Option<(Instant, Point, Option<ShapeId>)>,
}

impl Default for CanvasState {
    fn default() -> Self {
        CanvasState {
            camera: Camera::default(),
            tool: Tool::Select,
            selected: Vec::new(),
            editing_group: None,
            text_edit: None,
            show_grid: true,
            snap_to_grid: true,
            cursor_in: (0.0, 0.0),
            hover_port: None,
            hover_shape: None,
            hover_dynamic_shape: None,
            smart_guides: Vec::new(),
            active_vertex: None,
            drag: None,
            last_press: None,
        }
    }
}

impl CanvasState {
    pub fn overlay_state(&self, caret_screen: Option<(Point, f32)>) -> OverlayState {
        let marquee = match &self.drag {
            Some(DragMode::Marquee { start, cur }) => Some((*start, *cur)),
            _ => None,
        };
        let live_connector_pts = match &self.drag {
            Some(DragMode::Connector { preview_pts, .. }) => preview_pts.clone(),
            _ => Vec::new(),
        };
        let live_freehand_pts = match &self.drag {
            Some(DragMode::Freehand { pts }) => pts.clone(),
            _ => Vec::new(),
        };
        let live_dimension = match &self.drag {
            Some(DragMode::Dimension {
                start_in,
                cur_in,
                kind,
                ..
            }) => Some((*start_in, *cur_in, *kind)),
            _ => None,
        };
        let vertex_edit_shape = if self.tool == Tool::VertexEdit && self.selected.len() == 1 {
            self.selected.first().copied()
        } else {
            None
        };
        OverlayState {
            selected: self.selected.clone(),
            editing_group: self.editing_group,
            show_ports: matches!(self.tool, Tool::Connector { .. })
                || matches!(
                    self.drag,
                    Some(DragMode::Connector { .. }) | Some(DragMode::ConnectorEndpoint { .. })
                ),
            hover_port: self.hover_port,
            hover_shape: self.hover_shape,
            hover_dynamic_shape: self.hover_dynamic_shape,
            smart_guides: self.smart_guides.clone(),
            marquee,
            live_connector_pts,
            live_freehand_pts,
            live_dimension,
            vertex_edit_shape,
            active_vertex: self.active_vertex,
            show_grid: self.show_grid,
            editing_text_shape: self.text_edit.as_ref().map(|e| e.shape_id),
            caret_screen,
            find_matches: Vec::new(),
            find_active: None,
            diff_highlights: Vec::new(),
        }
    }

    /// Deletes the currently active vertex anchor while in `Tool::VertexEdit`.
    /// Returns `Ok(true)` if deleted, `Ok(false)` if not in vertex-edit or no active vertex,
    /// or `Err(msg)` if `officina_diagram::path_edit::delete_vertex_ops` refused (e.g. minimum vertices).
    pub fn delete_active_vertex(&mut self, doc: &mut Doc) -> Result<bool, String> {
        if self.tool != Tool::VertexEdit || self.selected.len() != 1 {
            return Ok(false);
        }
        let Some((sec_ix, row_ix, handle)) = self.active_vertex else {
            return Ok(false);
        };
        if handle != HandleKind::Anchor {
            return Err("select a vertex anchor (diamond) to delete".into());
        }
        let sid = self.selected[0];
        let ops = delete_vertex_ops(&doc.diagram, doc.page_idx, sid, sec_ix, row_ix)
            .map_err(|e| e.to_string())?;
        doc.run("Delete Vertex", ops);
        self.active_vertex = None;
        Ok(true)
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Cancels an active drag preview or inline edit on `Escape` without disturbing redo.
    pub fn cancel_active(&mut self, doc: &mut Doc) -> bool {
        self.last_press = None;
        if let Some(drag) = self.drag.take() {
            self.smart_guides.clear();
            self.hover_port = None;
            self.hover_shape = None;
            self.hover_dynamic_shape = None;
            match drag {
                DragMode::Move { .. }
                | DragMode::Resize { .. }
                | DragMode::Rotate { .. }
                | DragMode::Vertex { .. } => {
                    doc.cancel_preview();
                }
                DragMode::ConnectorWaypoint {
                    shape_id,
                    orig_waypoints,
                    ..
                } => {
                    if let Some(sh) = doc.current_page_mut().and_then(|p| p.shape_mut(shape_id)) {
                        routing::set_manual_waypoints(sh, &orig_waypoints);
                    }
                    doc.cancel_preview();
                }
                DragMode::ConnectorEndpoint { orig_connects, .. } => {
                    if let Some(page) = doc.current_page_mut() {
                        page.connects = orig_connects;
                    }
                    doc.cancel_preview();
                }
                DragMode::Control {
                    shape_id,
                    ctrl_idx,
                    orig_xy,
                } => {
                    if let Some(page) = doc.current_page_mut() {
                        if let Some(sh) = page.shape_mut(shape_id) {
                            if let Some(c) = sh.controls.get_mut(ctrl_idx) {
                                c.x = orig_xy.0;
                                c.y = orig_xy.1;
                            }
                        }
                    }
                    doc.generation = doc.generation.saturating_add(1);
                }
                DragMode::Marquee { .. }
                | DragMode::Pan { .. }
                | DragMode::Connector { .. }
                | DragMode::Freehand { .. }
                | DragMode::Dimension { .. } => {}
            }
            return true;
        }
        if let Some(edit) = self.text_edit.take() {
            edit.cancel(doc);
            return true;
        }
        if self.editing_group.take().is_some() {
            self.selected.clear();
            return true;
        }
        if self.tool != Tool::Select {
            self.tool = Tool::Select;
            self.active_vertex = None;
            return true;
        }
        false
    }

    pub fn on_hover(&mut self, doc: &Doc, pt: Option<Point>) -> bool {
        let prev = (self.hover_port, self.hover_shape, self.hover_dynamic_shape);
        let Some(p) = pt else {
            self.hover_port = None;
            self.hover_shape = None;
            self.hover_dynamic_shape = None;
            return prev != (self.hover_port, self.hover_shape, self.hover_dynamic_shape);
        };
        let Some(page) = doc.current_page() else {
            return false;
        };
        self.cursor_in = self.camera.screen_to_in(page.height_in, p);
        let exclude = match self.drag {
            Some(DragMode::ConnectorEndpoint { shape_id, .. }) => Some(shape_id),
            _ => None,
        };
        if matches!(self.tool, Tool::Connector { .. })
            || matches!(
                self.drag,
                Some(DragMode::Connector { .. }) | Some(DragMode::ConnectorEndpoint { .. })
            )
        {
            let (hp, hd) = detect_magnetic_snap(page, &self.camera, p, self.cursor_in, exclude);
            self.hover_port = hp;
            self.hover_shape = hp.map(|(sid, _)| sid).or(hd);
            self.hover_dynamic_shape = hd;
        } else if self.tool == Tool::Select && self.drag.is_none() && self.editing_group.is_none() {
            // In Select mode, highlight connection-point port rings on hover so users can
            // seamlessly drag-to-connect from any port ring without switching tools.
            let single_selected = if self.selected.len() == 1 {
                self.selected.first().copied()
            } else {
                None
            };
            let mut found_port = None;
            if let Some((sid, idx, _)) = hit_port(page, &self.camera, p, 12.0) {
                let on_selected_resize = single_selected == Some(sid)
                    && selection_screen_aabb(page, &self.selected, &self.camera).is_some_and(|r| {
                        resize_handle_centers(r)
                            .iter()
                            .any(|hc| (p.x - hc.x).abs() <= 7.0 && (p.y - hc.y).abs() <= 7.0)
                    });
                if !on_selected_resize {
                    found_port = Some((sid, idx));
                }
            }
            self.hover_port = found_port;
            self.hover_dynamic_shape = None;
            self.hover_shape = found_port.map(|(sid, _)| sid).or_else(|| {
                hit_test_page(page, self.cursor_in.0, self.cursor_in.1, self.camera.px_per_in())
                    .map(|h| h.shape_id)
                    .filter(|&sid| {
                        page.shape(sid).is_some_and(|sh| {
                            !sh.is_1d
                                && !sh.connection_points.is_empty()
                                && page.effective_layer_state(&sh.layer_members).3
                        })
                    })
            });
        } else {
            self.hover_port = None;
            self.hover_shape = None;
            self.hover_dynamic_shape = None;
        }
        prev != (self.hover_port, self.hover_shape, self.hover_dynamic_shape)
    }

    /// Single-click hyperlink hit-test used in Presentation Mode (no Ctrl/Cmd modifier required).
    pub fn click_presentation_hyperlink(&self, doc: &Doc, pt: Point) -> CanvasOutcome {
        let Some(page) = doc.current_page() else {
            return CanvasOutcome::None;
        };
        let pt_in = self.camera.screen_to_in(page.height_in, pt);
        let Some(hit) = hit_test_page(page, pt_in.0, pt_in.1, self.camera.px_per_in()) else {
            return CanvasOutcome::None;
        };
        let Some(sh) = page.shape(hit.shape_id) else {
            return CanvasOutcome::None;
        };
        for link in &sh.hyperlinks {
            if let Some(target) =
                officina_diagram::hyperlinks::resolve_hyperlink(&doc.diagram, link)
            {
                return match target {
                    officina_diagram::hyperlinks::HyperlinkTarget::InternalPage {
                        page_idx, ..
                    } => CanvasOutcome::JumpToPage(page_idx),
                    officina_diagram::hyperlinks::HyperlinkTarget::ExternalUrl(url) => {
                        CanvasOutcome::OpenUri(url)
                    }
                };
            }
        }
        CanvasOutcome::None
    }

    /// Handles pointer drag (`Start` / `Move` / `End`) on the vector canvas.
    pub fn on_drag(
        &mut self,
        doc: &mut Doc,
        phase: DragPhase,
        pt: Point,
        mods: Modifiers,
    ) -> CanvasOutcome {
        let Some(page_h_in) = doc.current_page().map(|p| p.height_in) else {
            return CanvasOutcome::None;
        };
        self.cursor_in = self.camera.screen_to_in(page_h_in, pt);

        match phase {
            DragPhase::Start => self.drag_start(doc, pt, mods),
            DragPhase::Move => self.drag_move(doc, pt, mods),
            DragPhase::End => self.drag_end(doc, pt),
        }
    }

    fn drag_start(&mut self, doc: &mut Doc, pt: Point, mods: Modifiers) -> CanvasOutcome {
        // Commit any open inline text editor on canvas click outside it.
        if let Some(edit) = self.text_edit.take() {
            edit.finish(doc);
        }

        let Some(page_h_in) = doc.current_page().map(|p| p.height_in) else {
            return CanvasOutcome::None;
        };
        let pt_in = self.camera.screen_to_in(page_h_in, pt);

        // 1. Pan tool.
        if self.tool == Tool::Pan {
            self.drag = Some(DragMode::Pan {
                start: pt,
                orig_origin: (self.camera.origin_x, self.camera.origin_y),
            });
            return CanvasOutcome::Changed;
        }

        // 2. QuickShape or Text creation click.
        if let Tool::QuickShape(kind) = self.tool {
            let sid = insert_quick_shape(doc, kind, pt_in);
            if let Some(id) = sid {
                self.selected = vec![id];
                self.tool = Tool::Select;
                return CanvasOutcome::Changed;
            }
        }
        if self.tool == Tool::Text {
            let sid = insert_text_shape(doc, pt_in);
            if let Some(id) = sid {
                self.selected = vec![id];
                self.tool = Tool::Select;
                if let Some(pid) = doc.current_page_id() {
                    self.text_edit = Some(FrameEdit::begin(doc, pid, id));
                }
                return CanvasOutcome::Changed;
            }
        }

        let Some(page) = doc.current_page() else {
            return CanvasOutcome::None;
        };

        // 2b. Freehand Pen tool: start recording raw page-inch drag stroke.
        if self.tool == Tool::Pen {
            self.active_vertex = None;
            self.drag = Some(DragMode::Freehand { pts: vec![pt_in] });
            return CanvasOutcome::Changed;
        }

        // 2c. Live Architectural Dimension Line tool: drag between two measured points.
        if self.tool == Tool::Dimension {
            self.active_vertex = None;
            let grid_step = page.grid_spacing_in.max(0.0625);
            let snap_grid = self.snap_to_grid && !mods.alt;
            let start_in = if let Some((_, _, pos)) = hit_port(page, &self.camera, pt, 12.0) {
                pos
            } else if snap_grid {
                (
                    (pt_in.0 / grid_step).round() * grid_step,
                    (pt_in.1 / grid_step).round() * grid_step,
                )
            } else {
                pt_in
            };
            self.drag = Some(DragMode::Dimension {
                start_in,
                cur_in: start_in,
                kind: DimensionKind::Horizontal,
                offset_in: 0.35,
            });
            return CanvasOutcome::Changed;
        }

        // 2d. Interactive Vertex / Point-Edit mode on the selected shape.
        if self.tool == Tool::VertexEdit {
            if self.selected.len() == 1 {
                let sid = self.selected[0];
                let locked = page
                    .shape(sid)
                    .is_some_and(|s| page.effective_layer_state(&s.layer_members).4);
                if !locked {
                    let verts = extract_editable_vertices(page, sid);
                    let mut best: Option<(f32, officina_diagram::path_edit::PathVertex)> = None;
                    for v in &verts {
                        let sp = self.camera.in_to_screen(page.height_in, v.page_pos.0, v.page_pos.1);
                        let d = (pt.x - sp.x).hypot(pt.y - sp.y);
                        if d <= 10.0 {
                            // Slight tie-break preference for Bézier control handles if stacked on an anchor.
                            let score = if v.is_control() { d - 0.5 } else { d };
                            if best.as_ref().is_none_or(|(bd, _)| score < *bd) {
                                best = Some((score, *v));
                            }
                        }
                    }
                    if let Some((_, v)) = best {
                        self.active_vertex = Some((v.sec_ix, v.row_ix, v.handle));
                        doc.begin_preview(&[sid]);
                        self.drag = Some(DragMode::Vertex {
                            shape_id: sid,
                            sec_ix: v.sec_ix,
                            row_ix: v.row_ix,
                            handle: v.handle,
                            moved: false,
                        });
                        return CanvasOutcome::Changed;
                    }
                    // Shift+Click near an edge segment inserts a new vertex cleanly.
                    if mods.shift {
                        if let Some((sec_ix, after_row_ix)) =
                            hit_vertex_edge(&verts, page.height_in, &self.camera, pt, 10.0)
                        {
                            if let Ok(ops) = insert_vertex_ops(
                                &doc.diagram,
                                doc.page_idx,
                                sid,
                                sec_ix,
                                after_row_ix,
                                pt_in,
                            ) {
                                doc.run("Insert Vertex", ops);
                                self.active_vertex =
                                    Some((sec_ix, after_row_ix + 1, HandleKind::Anchor));
                                return CanvasOutcome::Changed;
                            }
                        }
                    }
                }
            }
            // Clicking another shape switches the vertex-edit target; clicking empty space exits VertexEdit.
            let hit_id =
                hit_test_page(page, pt_in.0, pt_in.1, self.camera.px_per_in()).map(|h| h.shape_id);
            if let Some(next_sid) = hit_id {
                let locked = page
                    .shape(next_sid)
                    .is_some_and(|s| page.effective_layer_state(&s.layer_members).4);
                if !locked {
                    self.selected = vec![next_sid];
                    self.active_vertex = None;
                    return CanvasOutcome::Changed;
                }
            } else {
                self.tool = Tool::Select;
                self.active_vertex = None;
                return CanvasOutcome::Changed;
            }
        }

        // 3. Connector tool: snap start to port or shape body (dynamic glue).
        if let Tool::Connector { style, ext } = self.tool {
            let (start_in, start_glue) = snap_connector_endpoint(page, &self.camera, pt, pt_in);
            let (hp, hd) = detect_magnetic_snap(page, &self.camera, pt, pt_in, None);
            self.hover_port = hp;
            self.hover_dynamic_shape = hd;
            self.drag = Some(DragMode::Connector {
                start_in,
                cur_in: start_in,
                start_glue,
                end_glue: None,
                style,
                ext,
                preview_pts: vec![start_in, start_in],
                from_select_port: None,
            });
            return CanvasOutcome::Changed;
        }

        // 4. Select tool: highest priority = active selection handles
        //    (1D connector endpoint/waypoint handles, or 2D rotate / 8 resize / yellow control).
        //    Double-clicking a selected 1D connector takes priority over its midpoint handle so
        //    inline connector halo labeling always triggers cleanly.
        let now = Instant::now();
        if !self.selected.is_empty() {
            if self.selected.len() == 1 {
                let sid = self.selected[0];
                if page.shape(sid).is_some_and(|s| s.is_1d && s.line_1d.is_some()) {
                    let is_double_on_conn = self.last_press.is_some_and(|(t, p, prev_id)| {
                        now.duration_since(t).as_millis() <= 450
                            && (p.x - pt.x).hypot(p.y - pt.y) <= 6.0
                            && prev_id == Some(sid)
                    });
                    let locked = page
                        .shape(sid)
                        .is_some_and(|s| page.effective_layer_state(&s.layer_members).4);
                    if is_double_on_conn && !locked {
                        if let Some(pid) = doc.current_page_id() {
                            self.last_press = None;
                            self.text_edit = Some(FrameEdit::begin(doc, pid, sid));
                            return CanvasOutcome::Changed;
                        }
                    }

                    let handles = connector_waypoint_handles(page, sid, &self.camera);
                    for h in handles {
                        if (pt.x - h.screen.x).hypot(pt.y - h.screen.y) <= 9.0 {
                            match h.kind {
                                ConnectorHandleKind::Begin | ConnectorHandleKind::End => {
                                    let is_begin = matches!(h.kind, ConnectorHandleKind::Begin);
                                    let orig_connects = page.connects.clone();
                                    doc.begin_preview(&[sid]);
                                    self.drag = Some(DragMode::ConnectorEndpoint {
                                        shape_id: sid,
                                        is_begin,
                                        orig_connects,
                                        cur_in: h.page_in,
                                        cur_glue: None,
                                        moved: false,
                                    });
                                    return CanvasOutcome::Changed;
                                }
                                ConnectorHandleKind::ManualWaypoint(wi) => {
                                    if let Some(sh) = page.shape(sid) {
                                        let waypoints = routing::manual_waypoints(sh);
                                        if wi < waypoints.len() {
                                            let orig_waypoints = waypoints.clone();
                                            doc.begin_preview(&[sid]);
                                            self.drag = Some(DragMode::ConnectorWaypoint {
                                                shape_id: sid,
                                                wp_idx: wi,
                                                orig_waypoints,
                                                waypoints,
                                                moved: false,
                                            });
                                            return CanvasOutcome::Changed;
                                        }
                                    }
                                }
                                ConnectorHandleKind::SegmentMidpoint(seg_idx) => {
                                    if let Some(sh) = page.shape(sid) {
                                        let orig_waypoints = routing::manual_waypoints(sh);
                                        let mut waypoints = orig_waypoints.clone();
                                        let insert_idx = seg_idx.min(waypoints.len());
                                        waypoints.insert(insert_idx, h.page_in);
                                        self.last_press = Some((now, pt, Some(sid)));
                                        doc.begin_preview(&[sid]);
                                        self.drag = Some(DragMode::ConnectorWaypoint {
                                            shape_id: sid,
                                            wp_idx: insert_idx,
                                            orig_waypoints,
                                            waypoints,
                                            moved: false,
                                        });
                                        return CanvasOutcome::Changed;
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(sel_rect) = selection_screen_aabb(page, &self.selected, &self.camera) {
                    // Rotate handle check.
                    let rot_c = rotate_handle_center(sel_rect);
                    if (pt.x - rot_c.x).hypot(pt.y - rot_c.y) <= 9.0 {
                        if let Some(sh) = page.shape(sid) {
                            let xf = composed_shape_xform(page, sid);
                            let center_in = apply(&xf, sh.xform.loc_pin_x, sh.xform.loc_pin_y);
                            let start_angle = (pt_in.1 - center_in.1).atan2(pt_in.0 - center_in.0);
                            let orig_angle = sh.xform.angle;
                            doc.begin_preview(&[sid]);
                            self.drag = Some(DragMode::Rotate {
                                shape_id: sid,
                                center_in,
                                start_angle,
                                orig_angle,
                                rotated: false,
                            });
                            return CanvasOutcome::Changed;
                        }
                    }
                    // Yellow control handle check.
                    if let Some(sh) = page.shape(sid) {
                        let xf = shape_to_parent(&sh.xform);
                        for (ci, ctrl) in sh.controls.iter().enumerate() {
                            let (cx, cy) = apply(&xf, ctrl.x, ctrl.y);
                            let sp = self.camera.in_to_screen(page_h_in, cx, cy);
                            if (pt.x - sp.x).hypot(pt.y - sp.y) <= 8.0 {
                                self.drag = Some(DragMode::Control {
                                    shape_id: sid,
                                    ctrl_idx: ci,
                                    orig_xy: (ctrl.x, ctrl.y),
                                });
                                return CanvasOutcome::Changed;
                            }
                        }
                    }
                    // 8 resize handles check.
                    let handles = resize_handle_centers(sel_rect);
                    for (hi, hc) in handles.iter().enumerate() {
                        if (pt.x - hc.x).abs() <= 7.0 && (pt.y - hc.y).abs() <= 7.0 {
                            if let Some(sh) = page.shape(sid) {
                                let orig_xform = sh.xform;
                                doc.begin_preview(&[sid]);
                                self.drag = Some(DragMode::Resize {
                                    handle: hi,
                                    shape_id: sid,
                                    orig_xform,
                                    start_in: pt_in,
                                });
                                return CanvasOutcome::Changed;
                            }
                        }
                    }
                }
            }
        }

        // 4b. Select tool port-ring drag-to-connect: clicking/dragging any visible
        //     connection-point port ring seamlessly begins a new 1D orthogonal connector
        //     glued to that source port without leaving Select mode.
        if self.editing_group.is_none() && !(mods.ctrl || mods.meta) {
            if let Some((psid, pidx, pos)) = hit_port(page, &self.camera, pt, 10.0) {
                let locked = page
                    .shape(psid)
                    .is_some_and(|s| page.effective_layer_state(&s.layer_members).4);
                if !locked {
                    let start_glue = Some((psid, TO_PART_CONNECTION_BASE + pidx as i32));
                    self.hover_port = Some((psid, pidx));
                    self.hover_shape = Some(psid);
                    self.hover_dynamic_shape = None;
                    self.drag = Some(DragMode::Connector {
                        start_in: pos,
                        cur_in: pos,
                        start_glue,
                        end_glue: None,
                        style: RouteStyle::RightAngle,
                        ext: LineRouteExt::Straight,
                        preview_pts: vec![pos, pos],
                        from_select_port: Some(psid),
                    });
                    return CanvasOutcome::Changed;
                }
            }
        }

        // 5. Hit-test shapes (respecting in-group editing, layers, NoFill, 1D hit slop).
        let hit_id = if let Some(gid) = self.editing_group {
            hit_group_child(page, gid, &self.camera, pt)
        } else {
            hit_test_page(page, pt_in.0, pt_in.1, self.camera.px_per_in()).map(|h| h.shape_id)
        };

        // Check double-click for inline text edit or in-group editing.
        let is_double = self.last_press.is_some_and(|(t, p, prev_id)| {
            now.duration_since(t).as_millis() <= 450
                && (p.x - pt.x).hypot(p.y - pt.y) <= 6.0
                && prev_id == hit_id
        });
        self.last_press = Some((now, pt, hit_id));

        let Some(sid) = hit_id else {
            if !mods.shift {
                self.selected.clear();
                self.editing_group = None;
            }
            self.drag = Some(DragMode::Marquee { start: pt, cur: pt });
            return CanvasOutcome::Changed;
        };

        // Ctrl+Click or Cmd+Click on a shape with a valid hyperlink jumps internally
        // to the target foreground page or opens safe external URLs via Monstrator.
        if (mods.ctrl || mods.meta) && !mods.shift {
            if let Some(sh) = page.shape(sid) {
                for link in &sh.hyperlinks {
                    if let Some(target) =
                        officina_diagram::hyperlinks::resolve_hyperlink(&doc.diagram, link)
                    {
                        return match target {
                            officina_diagram::hyperlinks::HyperlinkTarget::InternalPage {
                                page_idx,
                                ..
                            } => CanvasOutcome::JumpToPage(page_idx),
                            officina_diagram::hyperlinks::HyperlinkTarget::ExternalUrl(url) => {
                                CanvasOutcome::OpenUri(url)
                            }
                        };
                    }
                }
            }
        }

        // Skip locked shapes.
        if let Some(sh) = page.shape(sid) {
            let (_, _, _, _, locked, _) = page.effective_layer_state(&sh.layer_members);
            if locked {
                return CanvasOutcome::None;
            }
        }

        if is_double {
            let is_group = page.shape(sid).is_some_and(|s| s.kind == ShapeKind::Group);
            if is_group && self.editing_group != Some(sid) {
                self.editing_group = Some(sid);
                self.selected.clear();
                return CanvasOutcome::Changed;
            } else if let Some(pid) = doc.current_page_id() {
                self.selected = vec![sid];
                self.text_edit = Some(FrameEdit::begin(doc, pid, sid));
                return CanvasOutcome::Changed;
            }
        }

        if mods.shift {
            if let Some(pos) = self.selected.iter().position(|&id| id == sid) {
                self.selected.remove(pos);
            } else {
                self.selected.push(sid);
            }
        } else if !self.selected.contains(&sid) {
            self.selected = vec![sid];
        }

        // Start LivePreview move drag on all selected unlocked shapes.
        let mut orig_pins = Vec::new();
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &id in &self.selected {
            if let Some(sh) = page.shape(id) {
                let (_, _, _, _, locked, _) = page.effective_layer_state(&sh.layer_members);
                if !locked {
                    orig_pins.push((id, sh.xform.pin_x, sh.xform.pin_y));
                    if !sh.is_1d {
                        if let Some(b) = routing::shape_page_aabb(page, id) {
                            min_x = min_x.min(b[0].min(b[2]));
                            min_y = min_y.min(b[1].min(b[3]));
                            max_x = max_x.max(b[0].max(b[2]));
                            max_y = max_y.max(b[1].max(b[3]));
                        }
                    }
                }
            }
        }
        let orig_bbox = (min_x.is_finite()
            && min_y.is_finite()
            && max_x.is_finite()
            && max_y.is_finite())
        .then_some([min_x, min_y, max_x, max_y]);
        if !orig_pins.is_empty() {
            let ids: Vec<ShapeId> = orig_pins.iter().map(|&(id, _, _)| id).collect();
            doc.begin_preview(&ids);
            self.drag = Some(DragMode::Move {
                start_in: pt_in,
                orig_pins,
                orig_bbox,
                moved: false,
            });
        }
        CanvasOutcome::Changed
    }

    fn drag_move(&mut self, doc: &mut Doc, pt: Point, mods: Modifiers) -> CanvasOutcome {
        let Some(page_h_in) = doc.current_page().map(|p| p.height_in) else {
            return CanvasOutcome::None;
        };
        let pt_in = self.camera.screen_to_in(page_h_in, pt);
        let grid_step = doc
            .current_page()
            .map_or(0.25, |p| p.grid_spacing_in.max(0.0625));
        let snap_grid = self.snap_to_grid && !mods.alt;

        let Some(drag) = self.drag.as_mut() else {
            return CanvasOutcome::None;
        };

        match drag {
            DragMode::Pan { start, orig_origin } => {
                self.camera.origin_x = orig_origin.0 + (pt.x - start.x) as f64;
                self.camera.origin_y = orig_origin.1 + (pt.y - start.y) as f64;
                CanvasOutcome::Changed
            }
            DragMode::Marquee { cur, .. } => {
                *cur = pt;
                CanvasOutcome::Changed
            }
            DragMode::Move {
                start_in,
                orig_pins,
                orig_bbox,
                moved,
            } => {
                let mut dx = pt_in.0 - start_in.0;
                let mut dy = pt_in.1 - start_in.1;
                if dx.hypot(dy) < 1e-4 {
                    return CanvasOutcome::None;
                }
                *moved = true;
                self.last_press = None;

                // Dynamic smart alignment & equal-spacing snap against sibling 2D shapes and page guides.
                let mut guides = Vec::new();
                if !mods.alt {
                    if let (Some(&(_, ox, oy)), Some(page)) = (orig_pins.first(), doc.current_page()) {
                        let tol_in = 8.0 / self.camera.px_per_in().max(1.0);
                        let moving_ids: Vec<ShapeId> =
                            orig_pins.iter().map(|&(id, _, _)| id).collect();
                        let (snapped_x, snapped_y) = if let Some(ob) = *orig_bbox {
                            let cand = [ob[0] + dx, ob[1] + dy, ob[2] + dx, ob[3] + dy];
                            let res = compute_smart_guides(page, &moving_ids, cand, tol_in);
                            let sx = res.dx_in.abs() > 0.0
                                || res.guides.iter().any(|g| {
                                    matches!(
                                        g,
                                        GuideLine::Align { axis: GuideAxis::Vertical, .. }
                                            | GuideLine::EqualSpacing {
                                                axis: GuideAxis::Horizontal,
                                                ..
                                            }
                                    )
                                });
                            let sy = res.dy_in.abs() > 0.0
                                || res.guides.iter().any(|g| {
                                    matches!(
                                        g,
                                        GuideLine::Align { axis: GuideAxis::Horizontal, .. }
                                            | GuideLine::EqualSpacing {
                                                axis: GuideAxis::Vertical,
                                                ..
                                            }
                                    )
                                });
                            dx += res.dx_in;
                            dy += res.dy_in;
                            guides = res.guides;
                            (sx, sy)
                        } else {
                            (false, false)
                        };
                        if !snapped_x && snap_grid {
                            let nx = ((ox + dx) / grid_step).round() * grid_step;
                            dx = nx - ox;
                        }
                        if !snapped_y && snap_grid {
                            let ny = ((oy + dy) / grid_step).round() * grid_step;
                            dy = ny - oy;
                        }
                    }
                }
                self.smart_guides = guides;

                let mut moved_ids = Vec::with_capacity(orig_pins.len());
                if let Some(page) = doc.current_page_mut() {
                    for &(sid, ox, oy) in orig_pins.iter() {
                        if let Some(sh) = page.shape_mut(sid) {
                            let step_dx = (ox + dx) - sh.xform.pin_x;
                            let step_dy = (oy + dy) - sh.xform.pin_y;
                            sh.xform.pin_x = ox + dx;
                            sh.xform.pin_y = oy + dy;
                            if let Some(l) = sh.line_1d.as_mut() {
                                l.begin_x += step_dx;
                                l.begin_y += step_dy;
                                l.end_x += step_dx;
                                l.end_y += step_dy;
                            }
                            moved_ids.push(sid);
                        }
                    }
                    // Auto-expand any containing Container shape.
                    let container_ids: Vec<(ShapeId, f64)> = page
                        .shapes
                        .iter()
                        .filter_map(|s| match s.structure.kind {
                            officina_diagram::model::StructureKind::Container { margin_in, .. }
                                if s.structure.members.iter().any(|m| moved_ids.contains(m)) =>
                            {
                                Some((s.id, margin_in))
                            }
                            _ => None,
                        })
                        .collect();
                    for (cid, margin) in container_ids {
                        containers::update_container_bounds(page, cid, margin);
                    }
                }
                doc.update_preview_reroute(&moved_ids);
                CanvasOutcome::Changed
            }
            DragMode::Resize {
                handle,
                shape_id,
                orig_xform,
                start_in,
            } => {
                let sid = *shape_id;
                let h = *handle;
                let orig = *orig_xform;
                let mut dx = pt_in.0 - start_in.0;
                let mut dy = pt_in.1 - start_in.1;
                if snap_grid {
                    dx = (dx / grid_step).round() * grid_step;
                    dy = (dy / grid_step).round() * grid_step;
                }
                let mut nx = orig;
                let min_s = 0.15;
                // Handle order clockwise from top-left: 0=NW, 1=N, 2=NE, 3=E, 4=SE, 5=S, 6=SW, 7=W.
                let mut dw = 0.0;
                let mut dh = 0.0;
                let mut shift_x = 0.0;
                let mut shift_y = 0.0;
                match h {
                    0 => { dw = -dx; dh = dy; shift_x = dx * 0.5; shift_y = dy * 0.5; }
                    1 => { dh = dy; shift_y = dy * 0.5; }
                    2 => { dw = dx; dh = dy; shift_x = dx * 0.5; shift_y = dy * 0.5; }
                    3 => { dw = dx; shift_x = dx * 0.5; }
                    4 => { dw = dx; dh = -dy; shift_x = dx * 0.5; shift_y = dy * 0.5; }
                    5 => { dh = -dy; shift_y = dy * 0.5; }
                    6 => { dw = -dx; dh = -dy; shift_x = dx * 0.5; shift_y = dy * 0.5; }
                    7 => { dw = -dx; shift_x = dx * 0.5; }
                    _ => {}
                }
                let mut new_w = (orig.width + dw).max(min_s);
                let mut new_h = (orig.height + dh).max(min_s);
                if mods.shift && orig.height > 1e-6 {
                    let aspect = orig.width / orig.height;
                    if dw.abs() >= dh.abs() {
                        new_h = (new_w / aspect).max(min_s);
                    } else {
                        new_w = (new_h * aspect).max(min_s);
                    }
                }
                nx.width = new_w;
                nx.height = new_h;
                nx.loc_pin_x = new_w * 0.5;
                nx.loc_pin_y = new_h * 0.5;
                nx.pin_x = orig.pin_x + shift_x;
                nx.pin_y = orig.pin_y + shift_y;
                if let Some(page) = doc.current_page_mut() {
                    if let Some(sh) = page.shape_mut(sid) {
                        sh.xform = nx;
                    }
                }
                doc.update_preview_reroute(&[sid]);
                CanvasOutcome::Changed
            }
            DragMode::Rotate {
                shape_id,
                center_in,
                start_angle,
                orig_angle,
                rotated,
            } => {
                let sid = *shape_id;
                let cur_angle = (pt_in.1 - center_in.1).atan2(pt_in.0 - center_in.0);
                let mut angle = *orig_angle + (cur_angle - *start_angle);
                if mods.shift {
                    let step = 15.0_f64.to_radians();
                    angle = (angle / step).round() * step;
                }
                if (angle - *orig_angle).abs() > 1e-5 {
                    *rotated = true;
                }
                if let Some(page) = doc.current_page_mut() {
                    if let Some(sh) = page.shape_mut(sid) {
                        sh.xform.angle = angle;
                    }
                }
                doc.update_preview_reroute(&[sid]);
                CanvasOutcome::Changed
            }
            DragMode::Control {
                shape_id,
                ctrl_idx,
                ..
            } => {
                let sid = *shape_id;
                let ci = *ctrl_idx;
                if let Some(page) = doc.current_page_mut() {
                    if let Some(sh) = page.shape_mut(sid) {
                        let lx = (pt_in.0 - (sh.xform.pin_x - sh.xform.loc_pin_x)).clamp(0.0, sh.xform.width);
                        let ly = (pt_in.1 - (sh.xform.pin_y - sh.xform.loc_pin_y)).clamp(0.0, sh.xform.height);
                        if let Some(c) = sh.controls.get_mut(ci) {
                            c.x = lx;
                            c.y = ly;
                        }
                    }
                }
                doc.generation = doc.generation.saturating_add(1);
                CanvasOutcome::Changed
            }
            DragMode::ConnectorWaypoint {
                shape_id,
                wp_idx,
                waypoints,
                moved,
                ..
            } => {
                let sid = *shape_id;
                let wi = *wp_idx;
                let nx = if snap_grid {
                    (pt_in.0 / grid_step).round() * grid_step
                } else {
                    pt_in.0
                };
                let ny = if snap_grid {
                    (pt_in.1 / grid_step).round() * grid_step
                } else {
                    pt_in.1
                };
                if let Some(slot) = waypoints.get_mut(wi) {
                    *slot = (nx, ny);
                }
                *moved = true;
                self.last_press = None;
                let wps_snapshot = waypoints.clone();
                if let Some(page) = doc.current_page_mut() {
                    if let Some(sh) = page.shape_mut(sid) {
                        routing::set_manual_waypoints(sh, &wps_snapshot);
                    }
                }
                doc.update_preview_reroute(&[sid]);
                CanvasOutcome::Changed
            }
            DragMode::ConnectorEndpoint {
                shape_id,
                is_begin,
                cur_in,
                cur_glue,
                moved,
                ..
            } => {
                let sid = *shape_id;
                let begin = *is_begin;
                let (snapped, glue, hp, hd) = match doc.current_page() {
                    Some(page) => {
                        let (s, g) =
                            snap_connector_endpoint_excluding(page, &self.camera, pt, pt_in, Some(sid));
                        let (p, d) = detect_magnetic_snap(page, &self.camera, pt, pt_in, Some(sid));
                        (s, g, p, d)
                    }
                    None => (pt_in, None, None, None),
                };
                *cur_in = snapped;
                *cur_glue = glue;
                *moved = true;
                self.hover_port = hp;
                self.hover_dynamic_shape = hd;
                if let Some(page) = doc.current_page_mut() {
                    let from_part = if begin { FROM_PART_BEGIN } else { FROM_PART_END };
                    page.connects
                        .retain(|c| !(c.from_sheet == sid && c.from_part == from_part));
                    if let Some((to_sheet, to_part)) = glue {
                        page.connects.push(make_connect(sid, begin, to_sheet, to_part));
                    }
                    if let Some(sh) = page.shape_mut(sid) {
                        if let Some(l) = sh.line_1d.as_mut() {
                            if begin {
                                l.begin_x = snapped.0;
                                l.begin_y = snapped.1;
                            } else {
                                l.end_x = snapped.0;
                                l.end_y = snapped.1;
                            }
                        }
                    }
                }
                doc.update_preview_reroute(&[sid]);
                CanvasOutcome::Changed
            }
            DragMode::Connector {
                start_in,
                cur_in,
                end_glue,
                style,
                preview_pts,
                ..
            } => {
                let (snapped, glue, hp, hd) = match doc.current_page() {
                    Some(page) => {
                        let (s, g) = snap_connector_endpoint(page, &self.camera, pt, pt_in);
                        let (p, d) = detect_magnetic_snap(page, &self.camera, pt, pt_in, None);
                        (s, g, p, d)
                    }
                    None => (pt_in, None, None, None),
                };
                *cur_in = snapped;
                *end_glue = glue;
                self.hover_port = hp;
                self.hover_dynamic_shape = hd;
                *preview_pts = compute_preview_polyline(*start_in, snapped, *style);
                CanvasOutcome::Changed
            }
            DragMode::Freehand { pts } => {
                if pts.len() < MAX_FREEHAND_POINTS
                    && pts
                        .last()
                        .is_none_or(|prev| (pt_in.0 - prev.0).hypot(pt_in.1 - prev.1) >= 0.015)
                {
                    pts.push(pt_in);
                }
                CanvasOutcome::Changed
            }
            DragMode::Vertex {
                shape_id,
                sec_ix,
                row_ix,
                handle,
                moved,
            } => {
                let sid = *shape_id;
                let target_in = if snap_grid && *handle == HandleKind::Anchor {
                    (
                        (pt_in.0 / grid_step).round() * grid_step,
                        (pt_in.1 / grid_step).round() * grid_step,
                    )
                } else {
                    pt_in
                };
                if let Ok(ops) = move_vertex_ops(
                    &doc.diagram,
                    doc.page_idx,
                    sid,
                    *sec_ix,
                    *row_ix,
                    *handle,
                    target_in,
                ) {
                    for op in ops {
                        let _ = Op::apply(op, &mut doc.diagram);
                    }
                    *moved = true;
                    doc.update_preview_reroute(&[sid]);
                }
                CanvasOutcome::Changed
            }
            DragMode::Dimension {
                start_in,
                cur_in,
                kind,
                ..
            } => {
                let target_in = if let Some(pos) = doc
                    .current_page()
                    .and_then(|p| hit_port(p, &self.camera, pt, 12.0))
                    .map(|(_, _, pos)| pos)
                {
                    pos
                } else if snap_grid {
                    (
                        (pt_in.0 / grid_step).round() * grid_step,
                        (pt_in.1 / grid_step).round() * grid_step,
                    )
                } else {
                    pt_in
                };
                *cur_in = target_in;
                let dx = (target_in.0 - start_in.0).abs();
                let dy = (target_in.1 - start_in.1).abs();
                *kind = if dx >= 0.05 && dy <= dx * 0.15 {
                    DimensionKind::Horizontal
                } else if dy >= 0.05 && dx <= dy * 0.15 {
                    DimensionKind::Vertical
                } else {
                    DimensionKind::Aligned
                };
                CanvasOutcome::Changed
            }
        }
    }

    fn drag_end(&mut self, doc: &mut Doc, pt: Point) -> CanvasOutcome {
        self.smart_guides.clear();
        let Some(drag) = self.drag.take() else {
            return CanvasOutcome::None;
        };
        match drag {
            DragMode::Pan { .. } => CanvasOutcome::Changed,
            DragMode::Marquee { start, cur } => {
                let rx = start.x.min(cur.x);
                let ry = start.y.min(cur.y);
                let rw = (start.x - cur.x).abs();
                let rh = (start.y - cur.y).abs();
                if rw >= 4.0 && rh >= 4.0 {
                    let mrect = Rect::new(rx, ry, rw, rh);
                    if let Some(page) = doc.current_page() {
                        let mut picked = Vec::new();
                        for &sid in &page.top_level {
                            let Some(sh) = page.shape(sid) else { continue };
                            let (vis, _, _, _, locked, _) = page.effective_layer_state(&sh.layer_members);
                            if !vis || locked {
                                continue;
                            }
                            if let Some(sb) = shape_screen_aabb(page, sid, &self.camera) {
                                if rects_intersect(mrect, sb) {
                                    picked.push(sid);
                                }
                            }
                        }
                        self.selected = picked;
                    }
                }
                let _ = pt;
                CanvasOutcome::Changed
            }
            DragMode::Move {
                orig_pins, moved, ..
            } => {
                if moved {
                    let dropped = if orig_pins.len() == 1 {
                        Some(orig_pins[0].0)
                    } else {
                        None
                    };
                    doc.commit_preview_with_split_insert("Move", dropped);
                } else {
                    doc.cancel_preview();
                }
                CanvasOutcome::Changed
            }
            DragMode::Resize { .. } => {
                doc.commit_preview("Resize");
                CanvasOutcome::Changed
            }
            DragMode::Rotate { rotated, .. } => {
                if rotated {
                    doc.commit_preview("Rotate");
                } else {
                    doc.cancel_preview();
                }
                CanvasOutcome::Changed
            }
            DragMode::ConnectorWaypoint {
                shape_id,
                orig_waypoints,
                waypoints,
                moved,
                ..
            } => {
                // Restore pre-drag waypoints + geometry before committing atomically so
                // Undo/Redo restores BOTH `User.AtriumManualWaypoints` AND routed geoms!
                if let Some(sh) = doc.current_page_mut().and_then(|p| p.shape_mut(shape_id)) {
                    routing::set_manual_waypoints(sh, &orig_waypoints);
                }
                doc.cancel_preview();
                if moved {
                    if let (Some(page_id), Some(mut cloned)) = (
                        doc.current_page_id(),
                        doc.current_page().and_then(|p| p.shape(shape_id)).cloned(),
                    ) {
                        routing::set_manual_waypoints(&mut cloned, &waypoints);
                        let new_cell = cloned.cells.get(routing::MANUAL_WAYPOINTS_CELL).cloned();
                        doc.run_with_reroute(
                            "Move Waypoint",
                            vec![DiagramOp::SetShapeCell {
                                page_id,
                                shape_id,
                                name: routing::MANUAL_WAYPOINTS_CELL.to_string(),
                                cell: new_cell,
                            }],
                            &[shape_id],
                        );
                    }
                }
                CanvasOutcome::Changed
            }
            DragMode::ConnectorEndpoint {
                shape_id,
                is_begin,
                orig_connects,
                cur_in,
                cur_glue,
                moved,
            } => {
                self.hover_port = None;
                self.hover_dynamic_shape = None;
                if let Some(page) = doc.current_page_mut() {
                    page.connects = orig_connects;
                }
                doc.cancel_preview();
                if moved {
                    if let (Some(page_id), Some(page)) =
                        (doc.current_page_id(), doc.current_page().cloned())
                    {
                        let from_part = if is_begin {
                            FROM_PART_BEGIN
                        } else {
                            FROM_PART_END
                        };
                        let mut ops = Vec::new();
                        // Remove existing connect(s) for this endpoint in reverse index order.
                        let mut remove_idxs: Vec<usize> = page
                            .connects
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.from_sheet == shape_id && c.from_part == from_part)
                            .map(|(i, _)| i)
                            .collect();
                        remove_idxs.sort_unstable();
                        for idx in remove_idxs.iter().copied().rev() {
                            ops.push(DiagramOp::RemoveConnect { page_id, index: idx });
                        }
                        if let Some((to_sheet, to_part)) = cur_glue {
                            let new_idx = page.connects.len().saturating_sub(remove_idxs.len());
                            ops.push(DiagramOp::InsertConnect {
                                page_id,
                                index: new_idx,
                                connect: make_connect(shape_id, is_begin, to_sheet, to_part),
                            });
                        }
                        if let Some(mut line) = page.shape(shape_id).and_then(|s| s.line_1d) {
                            if is_begin {
                                line.begin_x = cur_in.0;
                                line.begin_y = cur_in.1;
                            } else {
                                line.end_x = cur_in.0;
                                line.end_y = cur_in.1;
                            }
                            ops.push(DiagramOp::SetShapeLine1D {
                                page_id,
                                shape_id,
                                line_1d: Some(line),
                            });
                        }
                        doc.run_with_reroute("Reconnect", ops, &[shape_id]);
                    }
                }
                CanvasOutcome::Changed
            }
            DragMode::Control {
                shape_id,
                ctrl_idx,
                orig_xy,
            } => {
                if let Some(page_id) = doc.current_page_id() {
                    if let Some(cur_shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() {
                        let changed = cur_shape
                            .controls
                            .get(ctrl_idx)
                            .is_some_and(|c| (c.x - orig_xy.0).abs() > 1e-6 || (c.y - orig_xy.1).abs() > 1e-6);
                        if changed {
                            // Restore orig briefly so `doc.run` records the exact inverse.
                            if let Some(sh) = doc.current_page_mut().and_then(|p| p.shape_mut(shape_id)) {
                                if let Some(c) = sh.controls.get_mut(ctrl_idx) {
                                    c.x = orig_xy.0;
                                    c.y = orig_xy.1;
                                }
                            }
                            doc.run(
                                "Adjust Control",
                                vec![DiagramOp::SetShape {
                                    page_id,
                                    shape: Box::new(cur_shape),
                                }],
                            );
                        }
                    }
                }
                CanvasOutcome::Changed
            }
            DragMode::Connector {
                start_in,
                cur_in,
                start_glue,
                end_glue,
                style,
                ext,
                from_select_port,
                ..
            } => {
                let dragged_far = (cur_in.0 - start_in.0).hypot(cur_in.1 - start_in.1) >= 0.05;
                let distinct_glue = start_glue.is_some()
                    && end_glue.is_some()
                    && start_glue != end_glue;
                if dragged_far || distinct_glue {
                    if let Some(cid) =
                        create_connector(doc, start_in, cur_in, start_glue, end_glue, style, ext)
                    {
                        self.selected = vec![cid];
                    }
                } else if let Some(src_sid) = from_select_port {
                    // Clicking a port ring in Select mode without dragging falls back to selecting the shape.
                    self.selected = vec![src_sid];
                }
                self.hover_port = None;
                self.hover_shape = None;
                self.hover_dynamic_shape = None;
                CanvasOutcome::Changed
            }
            DragMode::Freehand { mut pts } => {
                if let Some(page_h_in) = doc.current_page().map(|p| p.height_in) {
                    let end_in = self.camera.screen_to_in(page_h_in, pt);
                    if pts.len() < MAX_FREEHAND_POINTS
                        && pts
                            .last()
                            .is_none_or(|prev| (end_in.0 - prev.0).hypot(end_in.1 - prev.1) > 1e-4)
                    {
                        pts.push(end_in);
                    }
                }
                let closed = should_close_freehand(&pts);
                let stroke = Stroke {
                    color: Some(Color::rgb(0x1E, 0x29, 0x3B)),
                    width_pt: 1.5,
                    ..Default::default()
                };
                let fill = if closed {
                    Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))
                } else {
                    Fill::None
                };
                match doc.fit_freehand_shape(&pts, closed, stroke, fill) {
                    Ok(sid) => {
                        self.selected = vec![sid];
                    }
                    Err(e) => {
                        doc.status = format!("Freehand stroke skipped: {e}");
                    }
                }
                CanvasOutcome::Changed
            }
            DragMode::Vertex { moved, .. } => {
                if moved {
                    doc.commit_preview("Move Vertex");
                } else {
                    doc.cancel_preview();
                }
                CanvasOutcome::Changed
            }
            DragMode::Dimension {
                start_in,
                cur_in,
                kind,
                offset_in,
            } => {
                if (cur_in.0 - start_in.0).hypot(cur_in.1 - start_in.1) >= 0.05 {
                    match doc.create_dimension_line(
                        start_in,
                        cur_in,
                        offset_in,
                        kind,
                        DimensionUnit::AutoPageScale,
                    ) {
                        Ok(sid) => {
                            self.selected = vec![sid];
                        }
                        Err(e) => {
                            doc.status = format!("Dimension line failed: {e}");
                        }
                    }
                }
                CanvasOutcome::Changed
            }
        }
    }
}

/// Inserts a quick shape centered at `pt_in` as an undoable transaction.
pub fn insert_quick_shape(doc: &mut Doc, kind: QuickShapeKind, pt_in: (f64, f64)) -> Option<ShapeId> {
    let page_id = doc.current_page_id()?;
    let sid = doc.diagram.next_id.max(1);
    let w = 1.5;
    let h = 1.0;
    let mut s = Shape::new_rect(sid, pt_in.0 - w * 0.5, pt_in.1 - h * 0.5, w, h);
    match kind {
        QuickShapeKind::Rectangle => {
            s.name = format!("Rectangle.{sid}");
        }
        QuickShapeKind::RoundedRect => {
            s.name = format!("RoundedRect.{sid}");
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![GeomRow::Preset {
                    name: "roundRect".into(),
                    adj: vec![("adj".into(), 16_667)],
                }],
                ..Default::default()
            }];
        }
        QuickShapeKind::Ellipse => {
            s.name = format!("Ellipse.{sid}");
            s.geoms = vec![GeomSection::unit_ellipse(w, h)];
        }
        QuickShapeKind::Diamond => {
            s.name = format!("Diamond.{sid}");
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![
                    GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 0.0 },
                ],
                ..Default::default()
            }];
        }
    }
    let z = doc.current_page().map_or(0, |p| p.top_level.len());
    let _ = doc.run_with_split_insert(
        "Insert Shape",
        vec![
            DiagramOp::SetNextId {
                next_id: sid.saturating_add(1),
            },
            DiagramOp::InsertShape {
                page_id,
                shape: Box::new(s),
                parent: None,
                z_index: z,
            },
        ],
        sid,
    );
    Some(sid)
}

/// Inserts a text block at `pt_in` as an undoable transaction.
pub fn insert_text_shape(doc: &mut Doc, pt_in: (f64, f64)) -> Option<ShapeId> {
    let page_id = doc.current_page_id()?;
    let sid = doc.diagram.next_id.max(1);
    let mut s = Shape::new_rect(sid, pt_in.0 - 0.9, pt_in.1 - 0.3, 1.8, 0.6);
    s.name = format!("Text.{sid}");
    s.style.fill = Some(officina_diagram::model::Fill::None);
    s.style.stroke = Some(officina_diagram::model::Stroke::none());
    s.text = ShapeText::plain("Text");
    let z = doc.current_page().map_or(0, |p| p.top_level.len());
    doc.run(
        "Insert Text",
        vec![
            DiagramOp::SetNextId {
                next_id: sid.saturating_add(1),
            },
            DiagramOp::InsertShape {
                page_id,
                shape: Box::new(s),
                parent: None,
                z_index: z,
            },
        ],
    );
    Some(sid)
}

/// Creates a routed 1D connector between `start_in` and `end_in` with optional
/// static/dynamic glue `<Connect>` entries, committed as a single undoable transaction.
pub fn create_connector(
    doc: &mut Doc,
    start_in: (f64, f64),
    end_in: (f64, f64),
    start_glue: Option<(ShapeId, i32)>,
    end_glue: Option<(ShapeId, i32)>,
    style: RouteStyle,
    ext: LineRouteExt,
) -> Option<ShapeId> {
    let page_id = doc.current_page_id()?;
    let cid = doc.diagram.next_id.max(1);
    let mut conn = Shape::new_connector(cid, start_in.0, start_in.1, end_in.0, end_in.1);
    if let Some(l) = conn.line_1d.as_mut() {
        l.route_style = style as u8;
        l.route_ext = ext as u8;
    }
    let pts = compute_preview_polyline(start_in, end_in, style);
    let p0 = pts.first().copied().unwrap_or(start_in);
    let rows: Vec<GeomRow> = pts
        .iter()
        .enumerate()
        .map(|(i, &(x, y))| {
            if i == 0 {
                GeomRow::MoveTo {
                    x: x - p0.0,
                    y: y - p0.1,
                }
            } else {
                GeomRow::LineTo {
                    x: x - p0.0,
                    y: y - p0.1,
                }
            }
        })
        .collect();
    conn.xform.pin_x = p0.0;
    conn.xform.pin_y = p0.1;
    conn.xform.loc_pin_x = 0.0;
    conn.xform.loc_pin_y = 0.0;
    conn.xform.angle = 0.0;
    conn.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows,
        ..Default::default()
    }];

    let z = doc.current_page().map_or(0, |p| p.top_level.len());
    let mut conn_idx = doc.current_page().map_or(0, |p| p.connects.len());
    let mut ops = vec![
        DiagramOp::SetNextId {
            next_id: cid.saturating_add(1),
        },
        DiagramOp::InsertShape {
            page_id,
            shape: Box::new(conn),
            parent: None,
            z_index: z,
        },
    ];
    if let Some((to_sheet, to_part)) = start_glue {
        ops.push(DiagramOp::InsertConnect {
            page_id,
            index: conn_idx,
            connect: Connect {
                from_sheet: cid,
                from_cell: "BeginX".into(),
                from_part: FROM_PART_BEGIN,
                to_sheet,
                to_cell: if to_part >= TO_PART_CONNECTION_BASE {
                    format!("Connections.X{}", to_part - TO_PART_CONNECTION_BASE + 1)
                } else {
                    "PinX".into()
                },
                to_part,
            },
        });
        conn_idx += 1;
    }
    if let Some((to_sheet, to_part)) = end_glue {
        ops.push(DiagramOp::InsertConnect {
            page_id,
            index: conn_idx,
            connect: Connect {
                from_sheet: cid,
                from_cell: "EndX".into(),
                from_part: FROM_PART_END,
                to_sheet,
                to_cell: if to_part >= TO_PART_CONNECTION_BASE {
                    format!("Connections.X{}", to_part - TO_PART_CONNECTION_BASE + 1)
                } else {
                    "PinX".into()
                },
                to_part,
            },
        });
    }
    doc.run_with_reroute("Add Connector", ops, &[cid]);
    Some(cid)
}

fn make_connect(from_sheet: ShapeId, is_begin: bool, to_sheet: ShapeId, to_part: i32) -> Connect {
    Connect {
        from_sheet,
        from_cell: if is_begin { "BeginX" } else { "EndX" }.into(),
        from_part: if is_begin {
            FROM_PART_BEGIN
        } else {
            FROM_PART_END
        },
        to_sheet,
        to_cell: if to_part >= TO_PART_CONNECTION_BASE {
            format!("Connections.X{}", to_part - TO_PART_CONNECTION_BASE + 1)
        } else {
            "PinX".into()
        },
        to_part,
    }
}

fn hit_port(
    page: &officina_diagram::model::Page,
    cam: &Camera,
    pt: Point,
    radius_px: f32,
) -> Option<(ShapeId, usize, (f64, f64))> {
    for &sid in page.top_level.iter().rev() {
        let Some(sh) = page.shape(sid) else { continue };
        if sh.is_1d {
            continue;
        }
        let (vis, _, _, glue, _, _) = page.effective_layer_state(&sh.layer_members);
        if !vis || !glue {
            continue;
        }
        let xf = shape_to_parent(&sh.xform);
        for (idx, cp) in sh.connection_points.iter().enumerate() {
            if cp.del {
                continue;
            }
            let (px_in, py_in) = apply(&xf, cp.x, cp.y);
            let sp = cam.in_to_screen(page.height_in, px_in, py_in);
            if (pt.x - sp.x).hypot(pt.y - sp.y) <= radius_px {
                return Some((sid, idx, (px_in, py_in)));
            }
        }
    }
    None
}

fn detect_magnetic_snap(
    page: &officina_diagram::model::Page,
    cam: &Camera,
    pt: Point,
    pt_in: (f64, f64),
    exclude_id: Option<ShapeId>,
) -> (Option<(ShapeId, usize)>, Option<ShapeId>) {
    if let Some((sid, idx, _)) = hit_port(page, cam, pt, 14.0) {
        if exclude_id != Some(sid) {
            return (Some((sid, idx)), None);
        }
    }
    if let Some(hit) = hit_test_page(page, pt_in.0, pt_in.1, cam.px_per_in()) {
        if exclude_id != Some(hit.shape_id) {
            if let Some(sh) = page.shape(hit.shape_id) {
                if !sh.is_1d {
                    let (vis, _, _, glue, _, _) = page.effective_layer_state(&sh.layer_members);
                    if vis && glue {
                        return (None, Some(sh.id));
                    }
                }
            }
        }
    }
    (None, None)
}

fn snap_connector_endpoint(
    page: &officina_diagram::model::Page,
    cam: &Camera,
    pt: Point,
    pt_in: (f64, f64),
) -> ((f64, f64), Option<(ShapeId, i32)>) {
    snap_connector_endpoint_excluding(page, cam, pt, pt_in, None)
}

fn snap_connector_endpoint_excluding(
    page: &officina_diagram::model::Page,
    cam: &Camera,
    pt: Point,
    pt_in: (f64, f64),
    exclude_id: Option<ShapeId>,
) -> ((f64, f64), Option<(ShapeId, i32)>) {
    if let Some((sid, idx, pos)) = hit_port(page, cam, pt, 14.0) {
        if exclude_id != Some(sid) {
            return (pos, Some((sid, TO_PART_CONNECTION_BASE + idx as i32)));
        }
    }
    if let Some(hit) = hit_test_page(page, pt_in.0, pt_in.1, cam.px_per_in()) {
        if exclude_id != Some(hit.shape_id) {
            if let Some(sh) = page.shape(hit.shape_id) {
                if !sh.is_1d {
                    let (vis, _, _, glue, _, _) = page.effective_layer_state(&sh.layer_members);
                    if vis && glue {
                        let xf = shape_to_parent(&sh.xform);
                        let center = apply(&xf, sh.xform.width * 0.5, sh.xform.height * 0.5);
                        return (center, Some((sh.id, TO_PART_WHOLE_SHAPE)));
                    }
                }
            }
        }
    }
    (pt_in, None)
}

fn hit_group_child(
    page: &officina_diagram::model::Page,
    gid: ShapeId,
    cam: &Camera,
    pt: Point,
) -> Option<ShapeId> {
    let group = page.shape(gid)?;
    for &cid in group.children.iter().rev() {
        if let Some(r) = shape_screen_aabb(page, cid, cam) {
            if r.contains(pt) {
                return Some(cid);
            }
        }
    }
    None
}

fn compute_preview_polyline(start: (f64, f64), end: (f64, f64), style: RouteStyle) -> Vec<(f64, f64)> {
    match style {
        RouteStyle::Straight => vec![start, end],
        _ => {
            let _ = RouteOptions::default();
            if (start.0 - end.0).abs() < 1e-4 || (start.1 - end.1).abs() < 1e-4 {
                vec![start, end]
            } else if (end.0 - start.0).abs() >= (end.1 - start.1).abs() {
                let mx = (start.0 + end.0) * 0.5;
                vec![start, (mx, start.1), (mx, end.1), end]
            } else {
                let my = (start.1 + end.1) * 0.5;
                vec![start, (start.0, my), (end.0, my), end]
            }
        }
    }
}

fn should_close_freehand(pts: &[(f64, f64)]) -> bool {
    if pts.len() < 6 {
        return false;
    }
    let Some(&first) = pts.first() else {
        return false;
    };
    let Some(&last) = pts.last() else {
        return false;
    };
    if (last.0 - first.0).hypot(last.1 - first.1) > 0.25 {
        return false;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in pts {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    (max_x - min_x).hypot(max_y - min_y) >= 0.35
}

fn hit_vertex_edge(
    verts: &[officina_diagram::path_edit::PathVertex],
    page_h_in: f64,
    cam: &Camera,
    pt: Point,
    tol_px: f32,
) -> Option<(u32, usize)> {
    let anchors: Vec<&officina_diagram::path_edit::PathVertex> = verts
        .iter()
        .filter(|v| v.handle == HandleKind::Anchor)
        .collect();
    let mut best: Option<(f32, u32, usize)> = None;
    for pair in anchors.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if a.sec_ix != b.sec_ix {
            continue;
        }
        let sa = cam.in_to_screen(page_h_in, a.page_pos.0, a.page_pos.1);
        let sb = cam.in_to_screen(page_h_in, b.page_pos.0, b.page_pos.1);
        let dx = sb.x - sa.x;
        let dy = sb.y - sa.y;
        let len2 = dx * dx + dy * dy;
        if len2 < 1.0 {
            continue;
        }
        let t = (((pt.x - sa.x) * dx + (pt.y - sa.y) * dy) / len2).clamp(0.0, 1.0);
        let qx = sa.x + t * dx;
        let qy = sa.y + t * dy;
        let d = (pt.x - qx).hypot(pt.y - qy);
        if d <= tol_px && best.is_none_or(|(bd, _, _)| d < bd) {
            best = Some((d, a.sec_ix, a.row_ix));
        }
    }
    best.map(|(_, sec_ix, row_ix)| (sec_ix, row_ix))
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.x() < b.x() + b.w()
        && a.x() + a.w() > b.x()
        && a.y() < b.y() + b.h()
        && a.y() + a.h() > b.y()
}
