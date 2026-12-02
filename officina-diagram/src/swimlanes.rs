//! Visio Cross-Functional Flowchart Swimlanes & Org-Chart Smart Builders
//! (`docs/spec/officina-diagram.md`).
//!
//! Provides atomic, single-undoable [`DiagramOp`] builders for:
//! - [`create_cross_functional_flowchart_ops`]: bounded Cross-Functional Pool with
//!   title header, styled swimlane bands (`StructureKind::Swimlane`), and optional
//!   phase divider strip (`StructureKind::List` + `StructureKind::Container`).
//! - [`add_swimlane_ops`]: appends a new swimlane band to an existing pool and
//!   auto-resizes the pool, lanes, and phase dividers cleanly in one transaction.
//! - [`add_org_subordinate_ops`]: 1-click Org Chart subordinate creation with
//!   `Name` & `Role` Shape Data, glued orthogonal connector `manager -> subordinate`,
//!   and compact `LayoutAlgorithm::Tree(LayoutDir::TopToBottom)` layout.

use std::f64::consts::FRAC_PI_2;

use officina_core::history::Op;

use crate::containers::{
    format_relationships_formula, layout_swimlane_pool, CELL_RELATIONSHIPS, CELL_STRUCTURE_TYPE,
    DEPENDSON_LIST_MEMBER,
};
use crate::layout::{auto_layout_ops, LayoutAlgorithm, LayoutDir, LayoutOptions};
use crate::model::{
    default_box_ports, Cell, CharStyle, Color, Connect, DashPattern, Diagram, Fill, GeomRow,
    GeomSection, HAlign, Line1D, ParaStyle, PropType, Shape, ShapeId, ShapeKind, ShapeProperty,
    ShapeStyle, ShapeText, Stroke, Structure, StructureKind, TextRun, TextTransform, VAlign,
    FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS, MAX_NAME_BYTES, MAX_SHAPES_PER_PAGE,
    TO_PART_WHOLE_SHAPE,
};
use crate::units::Unit;
use crate::ops::DiagramOp;

/// Maximum number of swimlane bands in a single Cross-Functional Pool.
pub const MAX_SWIMLANES: usize = 64;
/// Maximum number of phase dividers in a single Cross-Functional Pool.
pub const MAX_PHASES: usize = 64;

const POOL_HEADER_IN: f64 = 0.45;
const LANE_HEADER_IN: f64 = 0.38;
const PHASE_HEADER_IN: f64 = 0.36;
const DEFAULT_H_LANE_W_IN: f64 = 8.2;
const DEFAULT_H_LANE_H_IN: f64 = 1.65;
const DEFAULT_V_LANE_W_IN: f64 = 2.45;
const DEFAULT_V_LANE_H_IN: f64 = 5.4;

const CELL_PHASE_STRIP: &str = "User.AtriumPhaseStrip";

/// Orientation of a Cross-Functional Flowchart swimlane pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SwimlaneOrientation {
    /// Pool title header on the left; swimlane bands stacked top-to-bottom.
    #[default]
    Horizontal,
    /// Pool title header at the top; swimlane bands placed left-to-right.
    Vertical,
}

/// Creates a complete bounded Cross-Functional Flowchart Pool (title header, styled
/// swimlane bands, and optional phase dividers) on `doc.pages[page_idx]` in a single
/// atomic, undoable `Vec<DiagramOp>`.
///
/// Returns `(pool_shape_id, ops)`.
pub fn create_cross_functional_flowchart_ops(
    doc: &Diagram,
    page_idx: usize,
    title: &str,
    lanes: &[&str],
    phases: &[&str],
    orientation: SwimlaneOrientation,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;

    if lanes.is_empty() {
        return Err("cross-functional flowchart requires at least one swimlane".into());
    }
    if lanes.len() > MAX_SWIMLANES {
        return Err(format!(
            "swimlane count {} exceeds MAX_SWIMLANES ({MAX_SWIMLANES})",
            lanes.len()
        ));
    }
    if phases.len() > MAX_PHASES {
        return Err(format!(
            "phase count {} exceeds MAX_PHASES ({MAX_PHASES})",
            phases.len()
        ));
    }
    if title.len() > MAX_NAME_BYTES {
        return Err(format!(
            "pool title exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            title.len()
        ));
    }
    for &lt in lanes {
        if lt.len() > MAX_NAME_BYTES {
            return Err(format!(
                "lane title exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
                lt.len()
            ));
        }
    }
    for &pt in phases {
        if pt.len() > MAX_NAME_BYTES {
            return Err(format!(
                "phase title exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
                pt.len()
            ));
        }
    }

    let extra_shapes = 1usize
        .saturating_add(lanes.len())
        .saturating_add(if phases.is_empty() { 0 } else { 1 + phases.len() });
    if page.shapes.len().saturating_add(extra_shapes) > MAX_SHAPES_PER_PAGE {
        return Err("creating cross-functional pool would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let horizontal = orientation == SwimlaneOrientation::Horizontal;
    let margin_x = 0.5;
    let margin_top = 0.5;

    let mut next_id = doc.next_id.max(1);
    let mut alloc = || {
        let id = next_id;
        next_id = next_id.saturating_add(1);
        id
    };

    let pool_id = alloc();
    let lane_ids: Vec<ShapeId> = (0..lanes.len()).map(|_| alloc()).collect();
    let (phase_strip_id, phase_ids): (Option<ShapeId>, Vec<ShapeId>) = if phases.is_empty() {
        (None, Vec::new())
    } else {
        let sid = alloc();
        let pids = (0..phases.len()).map(|_| alloc()).collect();
        (Some(sid), pids)
    };

    let page_w = if page.width_in.is_finite() && page.width_in > 1.0 {
        page.width_in
    } else {
        11.0
    };
    let page_h = if page.height_in.is_finite() && page.height_in > 1.0 {
        page.height_in
    } else {
        8.5
    };

    let mut shapes_to_insert: Vec<Shape> = Vec::with_capacity(extra_shapes);

    if horizontal {
        let lane_w = (page_w - 2.0 * margin_x - POOL_HEADER_IN)
            .clamp(3.0, DEFAULT_H_LANE_W_IN);
        let lane_h = DEFAULT_H_LANE_H_IN;
        let total_w = POOL_HEADER_IN + lane_w;
        let total_h = lane_h * (lanes.len() as f64);
        let phase_band_h = if phases.is_empty() { 0.0 } else { PHASE_HEADER_IN };

        let pool_x0 = margin_x;
        let pool_y1 = (page_h - margin_top - phase_band_h).max(total_h + 0.4);
        let pool_y0 = pool_y1 - total_h;

        let mut pool = build_pool_shape(
            pool_id,
            title,
            pool_x0,
            pool_y0,
            total_w,
            total_h,
            true,
            lane_ids.clone(),
        );
        if let Some(strip_id) = phase_strip_id {
            pool.cells.insert(
                CELL_PHASE_STRIP.into(),
                Cell::num(strip_id as f64, Unit::Num),
            );
        }
        shapes_to_insert.push(pool);

        // Swimlane bands stacked top-to-bottom right of the pool header.
        let lane_x0 = pool_x0 + POOL_HEADER_IN;
        for (i, (&lid, &ltitle)) in lane_ids.iter().zip(lanes.iter()).enumerate() {
            let ly0 = pool_y1 - ((i + 1) as f64) * lane_h;
            let lane = build_lane_shape(
                lid,
                pool_id,
                ltitle,
                lane_x0,
                ly0,
                lane_w,
                lane_h,
                true,
                i,
            );
            shapes_to_insert.push(lane);
        }

        // Optional horizontal phase header strip along the top of the lane body.
        if let Some(strip_id) = phase_strip_id {
            let body_x0 = lane_x0 + LANE_HEADER_IN;
            let body_w = (lane_w - LANE_HEADER_IN).max(1.0);
            let phase_w = body_w / (phases.len() as f64);

            let mut strip = Shape::new_rect(strip_id, body_x0, pool_y1, body_w, PHASE_HEADER_IN);
            strip.name = format!("PhaseStrip.{strip_id}");
            strip.style = ShapeStyle {
                fill: Some(Fill::Solid(Color::rgb(0xEF, 0xF6, 0xFF))),
                stroke: Some(Stroke {
                    color: Some(Color::rgb(0x93, 0xC5, 0xFD)),
                    width_pt: 0.9,
                    ..Default::default()
                }),
                ..Default::default()
            };
            strip.structure = Structure {
                kind: StructureKind::List {
                    horizontal: true,
                    spacing_in: 0.0,
                },
                members: phase_ids.clone(),
                relationships: None,
            };
            strip
                .cells
                .insert(CELL_STRUCTURE_TYPE.into(), Cell::str("List"));
            shapes_to_insert.push(strip);

            for (i, (&pid, &ptitle)) in phase_ids.iter().zip(phases.iter()).enumerate() {
                let px0 = body_x0 + (i as f64) * phase_w;
                let phase = build_phase_shape(
                    pid,
                    strip_id,
                    ptitle,
                    px0,
                    pool_y1,
                    phase_w,
                    PHASE_HEADER_IN,
                    true,
                    total_h,
                    i + 1 < phases.len(),
                );
                shapes_to_insert.push(phase);
            }
        }
    } else {
        let lane_w = DEFAULT_V_LANE_W_IN;
        let lane_h = (page_h - 2.0 * margin_top - POOL_HEADER_IN)
            .clamp(3.0, DEFAULT_V_LANE_H_IN);
        let total_w = lane_w * (lanes.len() as f64);
        let total_h = POOL_HEADER_IN + lane_h;
        let phase_band_w = if phases.is_empty() { 0.0 } else { PHASE_HEADER_IN };

        let pool_x0 = margin_x + phase_band_w;
        let pool_y1 = (page_h - margin_top).max(total_h + 0.4);
        let pool_y0 = pool_y1 - total_h;

        let mut pool = build_pool_shape(
            pool_id,
            title,
            pool_x0,
            pool_y0,
            total_w,
            total_h,
            false,
            lane_ids.clone(),
        );
        if let Some(strip_id) = phase_strip_id {
            pool.cells.insert(
                CELL_PHASE_STRIP.into(),
                Cell::num(strip_id as f64, Unit::Num),
            );
        }
        shapes_to_insert.push(pool);

        // Swimlane bands placed left-to-right below the pool header.
        let lane_y0 = pool_y0;
        for (i, (&lid, &ltitle)) in lane_ids.iter().zip(lanes.iter()).enumerate() {
            let lx0 = pool_x0 + (i as f64) * lane_w;
            let lane = build_lane_shape(
                lid,
                pool_id,
                ltitle,
                lx0,
                lane_y0,
                lane_w,
                lane_h,
                false,
                i,
            );
            shapes_to_insert.push(lane);
        }

        // Optional vertical phase header strip along the left of the lane body.
        if let Some(strip_id) = phase_strip_id {
            let body_h = (lane_h - LANE_HEADER_IN).max(1.0);
            let body_y0 = lane_y0;
            let phase_h = body_h / (phases.len() as f64);
            let strip_x0 = pool_x0 - PHASE_HEADER_IN;

            let mut strip = Shape::new_rect(strip_id, strip_x0, body_y0, PHASE_HEADER_IN, body_h);
            strip.name = format!("PhaseStrip.{strip_id}");
            strip.style = ShapeStyle {
                fill: Some(Fill::Solid(Color::rgb(0xEF, 0xF6, 0xFF))),
                stroke: Some(Stroke {
                    color: Some(Color::rgb(0x93, 0xC5, 0xFD)),
                    width_pt: 0.9,
                    ..Default::default()
                }),
                ..Default::default()
            };
            strip.structure = Structure {
                kind: StructureKind::List {
                    horizontal: false,
                    spacing_in: 0.0,
                },
                members: phase_ids.clone(),
                relationships: None,
            };
            strip
                .cells
                .insert(CELL_STRUCTURE_TYPE.into(), Cell::str("List"));
            shapes_to_insert.push(strip);

            for (i, (&pid, &ptitle)) in phase_ids.iter().zip(phases.iter()).enumerate() {
                let py0 = body_y0 + body_h - ((i + 1) as f64) * phase_h;
                let phase = build_phase_shape(
                    pid,
                    strip_id,
                    ptitle,
                    strip_x0,
                    py0,
                    PHASE_HEADER_IN,
                    phase_h,
                    false,
                    total_w,
                    i + 1 < phases.len(),
                );
                shapes_to_insert.push(phase);
            }
        }
    }

    let mut ops = Vec::with_capacity(1 + shapes_to_insert.len());
    ops.push(DiagramOp::SetNextId { next_id });
    let mut z = page.top_level.len();
    for shape in shapes_to_insert {
        ops.push(DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(shape),
            parent: None,
            z_index: z,
        });
        z += 1;
    }

    Ok((pool_id, ops))
}

/// Appends a new swimlane band titled `lane_title` to an existing `Swimlane` pool
/// (`pool_id`) on `doc.pages[page_idx]` and auto-resizes the pool, lanes, and any
/// attached phase dividers in one atomic, undoable `Vec<DiagramOp>`.
///
/// Returns `(new_lane_id, ops)`.
pub fn add_swimlane_ops(
    doc: &Diagram,
    page_idx: usize,
    pool_id: ShapeId,
    lane_title: &str,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let orig_page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    if lane_title.len() > MAX_NAME_BYTES {
        return Err(format!(
            "lane title exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            lane_title.len()
        ));
    }
    let pool = orig_page
        .shape(pool_id)
        .ok_or_else(|| format!("pool shape {pool_id} not found"))?;
    let (horizontal, header_in) = match pool.structure.kind {
        StructureKind::Swimlane {
            horizontal,
            header_in,
        } => (horizontal, header_in.max(0.0)),
        _ => {
            return Err(format!(
                "shape {pool_id} is not a Swimlane pool container"
            ));
        }
    };
    if pool.structure.members.len() >= MAX_SWIMLANES {
        return Err(format!(
            "pool {pool_id} reached MAX_SWIMLANES ({MAX_SWIMLANES})"
        ));
    }
    if orig_page.shapes.len() >= MAX_SHAPES_PER_PAGE {
        return Err("page reached MAX_SHAPES_PER_PAGE".into());
    }

    let lane_index = pool.structure.members.len();
    let last_lane = pool
        .structure
        .members
        .last()
        .and_then(|&lid| orig_page.shape(lid));

    let (lane_w, lane_h) = match last_lane {
        Some(l) => (l.xform.width.max(0.5), l.xform.height.max(0.5)),
        None if horizontal => (
            (pool.xform.width - header_in).max(DEFAULT_H_LANE_W_IN),
            DEFAULT_H_LANE_H_IN,
        ),
        None => (
            DEFAULT_V_LANE_W_IN,
            (pool.xform.height - header_in).max(DEFAULT_V_LANE_H_IN),
        ),
    };

    let new_lane_id = doc.next_id.max(1);
    let next_id = new_lane_id.saturating_add(1);

    let pool_x0 = pool.xform.pin_x - pool.xform.loc_pin_x;
    let pool_y0 = pool.xform.pin_y - pool.xform.loc_pin_y;
    let init_x0 = if horizontal {
        pool_x0 + header_in
    } else {
        pool_x0 + pool.xform.width
    };
    let init_y0 = if horizontal {
        pool_y0 - lane_h
    } else {
        pool_y0
    };

    let new_lane = build_lane_shape(
        new_lane_id,
        pool_id,
        lane_title,
        init_x0,
        init_y0,
        lane_w,
        lane_h,
        horizontal,
        lane_index,
    );

    // Insert the new lane right after the pool/last existing lane in z-order so shapes
    // inside lanes remain visually on top of the new lane background.
    let insert_z = pool
        .structure
        .members
        .last()
        .and_then(|&lid| orig_page.top_level.iter().position(|&id| id == lid))
        .or_else(|| orig_page.top_level.iter().position(|&id| id == pool_id))
        .map_or(orig_page.top_level.len(), |pos| pos + 1);

    let mut work_page = orig_page.clone();
    match work_page
        .shapes
        .binary_search_by_key(&new_lane_id, |s| s.id)
    {
        Ok(pos) => work_page.shapes[pos] = new_lane,
        Err(pos) => work_page.shapes.insert(pos, new_lane),
    }
    work_page
        .top_level
        .insert(insert_z.min(work_page.top_level.len()), new_lane_id);

    if let Some(p) = work_page.shape_mut(pool_id) {
        p.structure.members.push(new_lane_id);
    }

    let _ = layout_swimlane_pool(&mut work_page, pool_id);

    // Refresh pool header divider & text box for the updated pool bounds.
    if let Some(p) = work_page.shape_mut(pool_id) {
        let pw = p.xform.width;
        let ph = p.xform.height;
        update_pool_header_visuals(p, pw, ph, horizontal, header_in);
    }

    // Refresh lane header divider & text box on any resized lane.
    let updated_pool_dims = work_page
        .shape(pool_id)
        .map(|p| (p.xform.width, p.xform.height, p.cells.get(CELL_PHASE_STRIP).and_then(|c| c.val.as_f64())));
    if let Some(member_ids) = work_page.shape(pool_id).map(|p| p.structure.members.clone()) {
        for lid in member_ids {
            if let Some(l) = work_page.shape_mut(lid) {
                let lw = l.xform.width;
                let lh = l.xform.height;
                let lh_in = match l.structure.kind {
                    StructureKind::Swimlane { header_in: h, .. } => h.max(0.0),
                    _ => LANE_HEADER_IN,
                };
                update_lane_header_visuals(l, lw, lh, horizontal, lh_in);
            }
        }
    }

    // Extend any attached phase divider lines across the resized pool span.
    if let Some((pool_w, pool_h, Some(strip_f))) = updated_pool_dims {
        let strip_id = strip_f.round() as ShapeId;
        if let Some(phase_ids) = work_page.shape(strip_id).map(|s| s.structure.members.clone()) {
            let span = if horizontal { pool_h } else { pool_w };
            let count = phase_ids.len();
            for (idx, pid) in phase_ids.into_iter().enumerate() {
                if let Some(ph) = work_page.shape_mut(pid) {
                    let has_div = idx + 1 < count;
                    update_phase_divider_geom(ph, horizontal, span, has_div);
                }
            }
        }
    }

    let final_new_lane = work_page
        .shape(new_lane_id)
        .cloned()
        .ok_or_else(|| "new swimlane shape missing after layout".to_string())?;

    let mut ops = Vec::new();
    ops.push(DiagramOp::SetNextId { next_id });
    ops.push(DiagramOp::InsertShape {
        page_id: orig_page.id,
        shape: Box::new(final_new_lane),
        parent: None,
        z_index: insert_z,
    });

    for orig_s in &orig_page.shapes {
        if let Some(work_s) = work_page.shape(orig_s.id) {
            if work_s != orig_s {
                ops.push(DiagramOp::SetShape {
                    page_id: orig_page.id,
                    shape: Box::new(work_s.clone()),
                });
            }
        }
    }

    Ok((new_lane_id, ops))
}

/// Visio-style 1-click Org Chart subordinate builder.
///
/// Creates a styled subordinate box (with `Name` and `Role` Shape Data), glues an
/// orthogonal connector `manager_id -> subordinate`, and runs compact
/// [`LayoutAlgorithm::Tree`]`(`[`LayoutDir::TopToBottom`]`)` in one atomic, undoable
/// `Vec<DiagramOp>` transaction.
///
/// Returns `(new_subordinate_shape_id, ops)`.
pub fn add_org_subordinate_ops(
    doc: &Diagram,
    page_idx: usize,
    manager_id: ShapeId,
    name: &str,
    role: &str,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    if name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "subordinate name exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            name.len()
        ));
    }
    if role.len() > MAX_NAME_BYTES {
        return Err(format!(
            "subordinate role exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            role.len()
        ));
    }
    let manager = page
        .shape(manager_id)
        .ok_or_else(|| format!("manager shape {manager_id} not found"))?;
    if manager.is_1d || manager.kind == ShapeKind::Guide {
        return Err(format!("shape {manager_id} cannot be an org chart manager"));
    }
    if page.shapes.len().saturating_add(2) > MAX_SHAPES_PER_PAGE {
        return Err("adding subordinate would exceed MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(2) > MAX_CONNECTS {
        return Err("adding subordinate connector would exceed MAX_CONNECTS".into());
    }

    let mut next_id = doc.next_id.max(1);
    let sub_id = next_id;
    next_id = next_id.saturating_add(1);
    let conn_id = next_id;
    next_id = next_id.saturating_add(1);

    // Place initially just below the manager so Tree layout places it cleanly as a child.
    let sub_w = 1.75;
    let sub_h = 0.82;
    let sub_x0 = manager.xform.pin_x - sub_w * 0.5;
    let sub_y0 = (manager.xform.pin_y - manager.xform.loc_pin_y - 1.35).max(0.25);

    let subordinate = build_org_person_shape(sub_id, sub_x0, sub_y0, sub_w, sub_h, name, role, false);

    let mx = manager.xform.pin_x;
    let my = manager.xform.pin_y - manager.xform.loc_pin_y;
    let sx = sub_x0 + sub_w * 0.5;
    let sy = sub_y0 + sub_h;
    let mut conn = Shape::new_connector(conn_id, mx, my, sx, sy);
    conn.name = format!("OrgLink.{conn_id}");
    conn.line_1d = Some(Line1D {
        begin_x: mx,
        begin_y: my,
        end_x: sx,
        end_y: sy,
        obj_type: 2,
        route_style: 1,
        route_ext: 1,
        ..Default::default()
    });
    conn.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x47, 0x55, 0x69)),
        width_pt: 1.1,
        end_arrow: 4,
        end_arrow_size: 1,
        ..Default::default()
    });

    let c_begin = Connect {
        from_sheet: conn_id,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: manager_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };
    let c_end = Connect {
        from_sheet: conn_id,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: sub_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };

    let base_z = page.top_level.len();
    let base_c = page.connects.len();
    let mut ops = vec![
        DiagramOp::SetNextId { next_id },
        DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(subordinate),
            parent: None,
            z_index: base_z,
        },
        DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(conn),
            parent: None,
            z_index: base_z + 1,
        },
        DiagramOp::InsertConnect {
            page_id: page.id,
            index: base_c,
            connect: c_begin,
        },
        DiagramOp::InsertConnect {
            page_id: page.id,
            index: base_c + 1,
            connect: c_end,
        },
    ];

    // Apply initial ops on a lightweight scratch clone (excluding media/opaque blobs),
    // then run compact Tree(TopToBottom) layout and append the resulting diff ops.
    let mut mid_doc = Diagram {
        title: doc.title.clone(),
        theme: doc.theme.clone(),
        palette: doc.palette.clone(),
        face_names: doc.face_names.clone(),
        style_sheets: doc.style_sheets.clone(),
        masters: doc.masters.clone(),
        pages: vec![page.clone()],
        media: Vec::new(),
        opaque_parts: Vec::new(),
        doc_cells: doc.doc_cells.clone(),
        next_id: doc.next_id,
        comment_authors: Vec::new(),
        comments: Vec::new(),
    };
    for op in ops.clone() {
        let _ = op.apply(&mut mid_doc);
    }

    let layout_opts = LayoutOptions {
        h_gap_in: 0.4,
        v_gap_in: 0.55,
        margin_in: 0.5,
        route_connectors: true,
    };
    let layout_ops = auto_layout_ops(
        &mid_doc,
        0,
        LayoutAlgorithm::Tree(LayoutDir::TopToBottom),
        layout_opts,
    )
    .map_err(|e| e.to_string())?;
    ops.extend(layout_ops);

    Ok((sub_id, ops))
}

/// Builds a styled Org Chart person shape with `Name` and `Role` Shape Data.
pub(crate) fn build_org_person_shape(
    id: ShapeId,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    name: &str,
    role: &str,
    is_executive: bool,
) -> Shape {
    let mut s = Shape::new_rect(id, x0, y0, w, h);
    s.name = if name.trim().is_empty() {
        format!("OrgPerson.{id}")
    } else {
        name.trim().to_string()
    };
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: rounded_rect_rows(0.06, 0.14),
        ..Default::default()
    }];
    if is_executive {
        s.style = ShapeStyle {
            fill: Some(Fill::Solid(Color::ThemeSlot {
                slot: 4, // accent1
                tint: 0,
                shade: 75_000,
                alpha: 0xFF,
            })),
            stroke: Some(Stroke {
                color: Some(Color::ThemeSlot {
                    slot: 4,
                    tint: 0,
                    shade: 55_000,
                    alpha: 0xFF,
                }),
                width_pt: 1.25,
                ..Default::default()
            }),
            v_align: Some(VAlign::Middle),
            ..Default::default()
        };
    } else {
        s.style = ShapeStyle {
            fill: Some(Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF))),
            stroke: Some(Stroke {
                color: Some(Color::ThemeSlot {
                    slot: 4, // accent1
                    tint: 0,
                    shade: 0,
                    alpha: 0xFF,
                }),
                width_pt: 1.1,
                ..Default::default()
            }),
            v_align: Some(VAlign::Middle),
            ..Default::default()
        };
        // Subtle top accent band divider line.
        s.geoms.push(GeomSection {
            ix: 1,
            no_fill: true,
            rows: vec![
                GeomRow::RelMoveTo { x: 0.0, y: 0.72 },
                GeomRow::RelLineTo { x: 1.0, y: 0.72 },
            ],
            ..Default::default()
        });
    }

    let name_col = if is_executive {
        Color::rgb(0xFF, 0xFF, 0xFF)
    } else {
        Color::ThemeSlot {
            slot: 0, // dk1
            tint: 0,
            shade: 0,
            alpha: 0xFF,
        }
    };
    let role_col = if is_executive {
        Color::rgb(0xDB, 0xEA, 0xFE)
    } else {
        Color::ThemeSlot {
            slot: 2, // dk2
            tint: 0,
            shade: 0,
            alpha: 0xFF,
        }
    };

    let mut runs = vec![TextRun {
        text: name.to_string(),
        char_ix: 0,
        para_ix: 0,
        field_ix: None,
    }];
    if !role.is_empty() {
        runs.push(TextRun {
            text: format!("\n{role}"),
            char_ix: 1,
            para_ix: 0,
            field_ix: None,
        });
    }
    s.text = ShapeText {
        runs,
        char_styles: vec![
            CharStyle {
                ix: 0,
                size_pt: 9.5,
                color: name_col,
                bold: true,
                ..Default::default()
            },
            CharStyle {
                ix: 1,
                size_pt: 8.0,
                color: role_col,
                ..Default::default()
            },
        ],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            line_spacing: 1.15,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: None,
    };

    s.properties = vec![
        ShapeProperty {
            name: "Name".into(),
            label: "Name".into(),
            prop_type: PropType::String,
            value: name.to_string(),
            ..Default::default()
        },
        ShapeProperty {
            name: "Role".into(),
            label: "Role".into(),
            prop_type: PropType::String,
            value: role.to_string(),
            ..Default::default()
        },
    ];
    s.connection_points = default_box_ports(w, h);
    s
}

// ── Internal pool / lane / phase geometry helpers ────────────────────────────

#[allow(clippy::too_many_arguments)]
fn build_pool_shape(
    id: ShapeId,
    title: &str,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    horizontal: bool,
    lane_ids: Vec<ShapeId>,
) -> Shape {
    let mut pool = Shape::new_rect(id, x0, y0, w, h);
    pool.name = if title.trim().is_empty() {
        format!("SwimlanePool.{id}")
    } else {
        title.trim().to_string()
    };
    pool.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x33, 0x41, 0x55)),
            width_pt: 1.35,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };
    pool.structure = Structure {
        kind: StructureKind::Swimlane {
            horizontal,
            header_in: POOL_HEADER_IN,
        },
        members: lane_ids,
        relationships: None,
    };
    pool.cells
        .insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Swimlane"));

    pool.text = ShapeText {
        runs: vec![TextRun {
            text: title.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 11.0,
            color: Color::rgb(0x0F, 0x17, 0x2A),
            bold: true,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: None,
    };

    update_pool_header_visuals(&mut pool, w, h, horizontal, POOL_HEADER_IN);
    pool
}

fn update_pool_header_visuals(
    pool: &mut Shape,
    w: f64,
    h: f64,
    horizontal: bool,
    header_in: f64,
) {
    let divider_rows = if horizontal {
        vec![
            GeomRow::MoveTo { x: header_in, y: 0.0 },
            GeomRow::LineTo { x: header_in, y: h },
        ]
    } else {
        vec![
            GeomRow::MoveTo { x: 0.0, y: (h - header_in).max(0.0) },
            GeomRow::LineTo { x: w, y: (h - header_in).max(0.0) },
        ]
    };
    pool.geoms = vec![
        GeomSection::unit_rect(),
        GeomSection {
            ix: 1,
            no_fill: true,
            rows: divider_rows,
            ..Default::default()
        },
    ];
    pool.text.xform = Some(header_text_xform(w, h, horizontal, header_in));
    pool.connection_points = default_box_ports(w, h);
}

#[allow(clippy::too_many_arguments)]
fn build_lane_shape(
    id: ShapeId,
    pool_id: ShapeId,
    title: &str,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    horizontal: bool,
    index: usize,
) -> Shape {
    let mut lane = Shape::new_rect(id, x0, y0, w, h);
    lane.name = if title.trim().is_empty() {
        format!("Lane.{}", index + 1)
    } else {
        title.trim().to_string()
    };
    let bg = if index % 2 == 0 {
        Color::rgb(0xFF, 0xFF, 0xFF)
    } else {
        Color::rgb(0xF8, 0xFA, 0xFC)
    };
    lane.style = ShapeStyle {
        fill: Some(Fill::Solid(bg)),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x94, 0xA3, 0xB8)),
            width_pt: 0.9,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };

    let rel = format_relationships_formula(DEPENDSON_LIST_MEMBER, pool_id);
    lane.structure = Structure {
        kind: StructureKind::Swimlane {
            horizontal,
            header_in: LANE_HEADER_IN,
        },
        members: Vec::new(),
        relationships: Some(rel.clone()),
    };
    lane.cells
        .insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Swimlane"));
    lane.cells
        .insert(CELL_RELATIONSHIPS.into(), Cell::str(rel));

    lane.text = ShapeText {
        runs: vec![TextRun {
            text: title.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 9.5,
            color: Color::rgb(0x1E, 0x29, 0x3B),
            bold: true,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: None,
    };

    update_lane_header_visuals(&mut lane, w, h, horizontal, LANE_HEADER_IN);
    lane
}

fn update_lane_header_visuals(
    lane: &mut Shape,
    w: f64,
    h: f64,
    horizontal: bool,
    header_in: f64,
) {
    let divider_rows = if horizontal {
        vec![
            GeomRow::MoveTo { x: header_in, y: 0.0 },
            GeomRow::LineTo { x: header_in, y: h },
        ]
    } else {
        vec![
            GeomRow::MoveTo { x: 0.0, y: (h - header_in).max(0.0) },
            GeomRow::LineTo { x: w, y: (h - header_in).max(0.0) },
        ]
    };
    lane.geoms = vec![
        GeomSection::unit_rect(),
        GeomSection {
            ix: 1,
            no_fill: true,
            rows: divider_rows,
            ..Default::default()
        },
    ];
    lane.text.xform = Some(header_text_xform(w, h, horizontal, header_in));
    lane.connection_points = default_box_ports(w, h);
}

#[allow(clippy::too_many_arguments)]
fn build_phase_shape(
    id: ShapeId,
    strip_id: ShapeId,
    title: &str,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    horizontal_pool: bool,
    pool_span: f64,
    has_divider: bool,
) -> Shape {
    let mut ph = Shape::new_rect(id, x0, y0, w, h);
    ph.name = if title.trim().is_empty() {
        format!("Phase.{id}")
    } else {
        title.trim().to_string()
    };
    ph.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0xEB, 0xF5, 0xFF))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x93, 0xC5, 0xFD)),
            width_pt: 0.85,
            dash: DashPattern::Solid,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };
    let rel = format_relationships_formula(DEPENDSON_LIST_MEMBER, strip_id);
    ph.structure = Structure {
        kind: StructureKind::Container {
            margin_in: 0.0,
            lock_membership: true,
        },
        members: Vec::new(),
        relationships: Some(rel.clone()),
    };
    ph.cells
        .insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Container"));
    ph.cells
        .insert(CELL_RELATIONSHIPS.into(), Cell::str(rel));

    ph.text = ShapeText {
        runs: vec![TextRun {
            text: title.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 8.5,
            color: Color::rgb(0x1E, 0x3A, 0x8A),
            bold: true,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: if horizontal_pool {
            None
        } else {
            Some(TextTransform {
                pin_x: w * 0.5,
                pin_y: h * 0.5,
                loc_pin_x: h * 0.5,
                loc_pin_y: w * 0.5,
                width: h.max(0.25),
                height: w.max(0.2),
                angle: FRAC_PI_2,
            })
        },
    };
    update_phase_divider_geom(&mut ph, horizontal_pool, pool_span, has_divider);
    ph
}

fn update_phase_divider_geom(
    ph: &mut Shape,
    horizontal_pool: bool,
    pool_span: f64,
    has_divider: bool,
) {
    let w = ph.xform.width;
    ph.geoms = vec![GeomSection::unit_rect()];
    if has_divider && pool_span.is_finite() && pool_span > 0.0 {
        let rows = if horizontal_pool {
            vec![
                GeomRow::MoveTo { x: w, y: 0.0 },
                GeomRow::LineTo { x: w, y: -pool_span },
            ]
        } else {
            vec![
                GeomRow::MoveTo { x: w, y: 0.0 },
                GeomRow::LineTo { x: w + pool_span, y: 0.0 },
            ]
        };
        ph.geoms.push(GeomSection {
            ix: 1,
            no_fill: true,
            rows,
            ..Default::default()
        });
    }
}

fn header_text_xform(w: f64, h: f64, horizontal: bool, header_in: f64) -> TextTransform {
    let hh = header_in.max(0.2);
    if horizontal {
        TextTransform {
            pin_x: hh * 0.5,
            pin_y: h * 0.5,
            loc_pin_x: h * 0.5,
            loc_pin_y: hh * 0.5,
            width: h.max(0.25),
            height: hh,
            angle: FRAC_PI_2,
        }
    } else {
        TextTransform {
            pin_x: w * 0.5,
            pin_y: (h - hh * 0.5).max(0.0),
            loc_pin_x: w * 0.5,
            loc_pin_y: hh * 0.5,
            width: w.max(0.25),
            height: hh,
            angle: 0.0,
        }
    }
}

fn rounded_rect_rows(rx: f64, ry: f64) -> Vec<GeomRow> {
    let k = 0.552_284_749_830_793_6;
    let kx = rx * k;
    let ky = ry * k;
    vec![
        GeomRow::RelMoveTo { x: rx, y: 0.0 },
        GeomRow::RelLineTo { x: 1.0 - rx, y: 0.0 },
        GeomRow::RelCubBezTo {
            x: 1.0,
            y: ry,
            a: 1.0 - rx + kx,
            b: 0.0,
            c: 1.0,
            d: ry - ky,
        },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo {
            x: 1.0 - rx,
            y: 1.0,
            a: 1.0,
            b: 1.0 - ry + ky,
            c: 1.0 - rx + kx,
            d: 1.0,
        },
        GeomRow::RelLineTo { x: rx, y: 1.0 },
        GeomRow::RelCubBezTo {
            x: 0.0,
            y: 1.0 - ry,
            a: rx - kx,
            b: 1.0,
            c: 0.0,
            d: 1.0 - ry + ky,
        },
        GeomRow::RelLineTo { x: 0.0, y: ry },
        GeomRow::RelCubBezTo {
            x: rx,
            y: 0.0,
            a: 0.0,
            b: ry - ky,
            c: rx - kx,
            d: 0.0,
        },
    ]
}
