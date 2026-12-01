//! Connector routing & glue resolution (`docs/spec/officina-diagram.md` §5.3, D2).
//!
//! Provides the stable routing API and straight/orthogonal baseline used by D1
//! and extended with full visibility-graph A* obstacle avoidance in D2.

use crate::geom::{apply, shape_to_parent};
use crate::model::{
    Connect, GeomRow, GeomSection, Page, ShapeId, FROM_PART_BEGIN, FROM_PART_END,
    MAX_REROUTES_PER_FRAME, MAX_ROUTE_EXPANSIONS, TO_PART_CONNECTION_BASE,
};

/// Connector routing style (`RouteStyle` / `ShapeRouteStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RouteStyle {
    #[default]
    RightAngle = 1,
    Straight = 2,
    Flowchart = 3,
    Tree = 4,
    Network = 5,
    CenterToCenter = 16,
}

impl RouteStyle {
    pub fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::Straight,
            3 => Self::Flowchart,
            4..=15 => Self::Tree,
            16 => Self::CenterToCenter,
            17..=22 => Self::Network,
            _ => Self::RightAngle,
        }
    }
}

/// Connector segment appearance (`LineRouteExt` / `ConLineRouteExt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum LineRouteExt {
    #[default]
    Straight = 1,
    Curved = 2,
}

impl LineRouteExt {
    pub fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::Curved,
            _ => Self::Straight,
        }
    }
}

/// Routing configuration for a single connector pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteOptions {
    pub style: RouteStyle,
    pub ext: LineRouteExt,
    pub max_expansions: usize,
    pub clearance_in: f64,
}

impl Default for RouteOptions {
    fn default() -> Self {
        RouteOptions {
            style: RouteStyle::RightAngle,
            ext: LineRouteExt::Straight,
            max_expansions: MAX_ROUTE_EXPANSIONS,
            clearance_in: 0.15,
        }
    }
}

/// Resolves the page-space endpoint position for a glue connection `conn`.
pub fn resolve_connect_point(page: &Page, conn: &Connect) -> Option<(f64, f64)> {
    let target = page.shape(conn.to_sheet)?;
    let xf = shape_to_parent(&target.xform);
    if conn.to_part >= TO_PART_CONNECTION_BASE {
        let idx = (conn.to_part - TO_PART_CONNECTION_BASE) as usize;
        if let Some(cp) = target.connection_points.get(idx) {
            return Some(apply(&xf, cp.x, cp.y));
        }
    }
    Some(apply(&xf, target.xform.width * 0.5, target.xform.height * 0.5))
}

/// Computes a routed polyline (in page inches) for connector `connector_id`.
///
/// Updates endpoint coordinates from active `<Connects>` glue first, then builds
/// a straight or right-angle orthogonal path between `begin` and `end`.
/// D2 upgrades `RouteStyle::RightAngle` to full visibility-graph A* obstacle avoidance.
pub fn route_connector(page: &Page, connector_id: ShapeId, opts: &RouteOptions) -> Option<Vec<(f64, f64)>> {
    let shape = page.shape(connector_id)?;
    let line = shape.line_1d?;
    let mut start = (line.begin_x, line.begin_y);
    let mut end = (line.end_x, line.end_y);
    for c in &page.connects {
        if c.from_sheet != connector_id {
            continue;
        }
        if let Some(pt) = resolve_connect_point(page, c) {
            if c.from_part == FROM_PART_BEGIN {
                start = pt;
            } else if c.from_part == FROM_PART_END {
                end = pt;
            }
        }
    }
    if !start.0.is_finite() || !start.1.is_finite() || !end.0.is_finite() || !end.1.is_finite() {
        return None;
    }
    let style = if line.route_style != 0 { RouteStyle::from_u8(line.route_style) } else { opts.style };
    let pts = match style {
        RouteStyle::Straight => vec![start, end],
        RouteStyle::RightAngle | RouteStyle::Flowchart | RouteStyle::Tree | RouteStyle::Network | RouteStyle::CenterToCenter => {
            if (start.0 - end.0).abs() < 1e-6 || (start.1 - end.1).abs() < 1e-6 {
                vec![start, end]
            } else if (end.0 - start.0).abs() >= (end.1 - start.1).abs() {
                let mx = (start.0 + end.0) * 0.5;
                vec![start, (mx, start.1), (mx, end.1), end]
            } else {
                let my = (start.1 + end.1) * 0.5;
                vec![start, (start.0, my), (end.0, my), end]
            }
        }
    };
    Some(pts)
}

/// Reroutes up to `MAX_REROUTES_PER_FRAME` connectors affected by `moved` shapes,
/// writing their `Line1D` endpoints and local `GeomSection` rows in place.
/// Returns the number of connectors rerouted.
pub fn reroute_affected(page: &mut Page, moved: &[ShapeId]) -> usize {
    if moved.is_empty() {
        return 0;
    }
    let opts = RouteOptions {
        style: RouteStyle::from_u8(page.routing.route_style),
        ext: LineRouteExt::from_u8(page.routing.route_ext),
        ..Default::default()
    };
    let mut affected: Vec<ShapeId> = page
        .connects
        .iter()
        .filter(|c| moved.contains(&c.to_sheet) || moved.contains(&c.from_sheet))
        .map(|c| c.from_sheet)
        .collect();
    affected.sort_unstable();
    affected.dedup();
    affected.truncate(MAX_REROUTES_PER_FRAME);

    let mut count = 0usize;
    for cid in affected {
        let is_conn = page.shape(cid).is_some_and(|s| s.is_1d && s.line_1d.is_some());
        if !is_conn {
            continue;
        }
        let Some(pts) = route_connector(page, cid, &opts) else { continue };
        if pts.len() < 2 {
            continue;
        }
        let p0 = pts[0];
        let Some(&p1) = pts.last() else { continue };
        let dx = p1.0 - p0.0;
        let dy = p1.1 - p0.1;
        let len = dx.hypot(dy).max(1e-6);
        let rows: Vec<GeomRow> = pts
            .iter()
            .enumerate()
            .map(|(idx, &(x, y))| {
                let lx = x - p0.0;
                let ly = y - p0.1;
                if idx == 0 {
                    GeomRow::MoveTo { x: lx, y: ly }
                } else {
                    GeomRow::LineTo { x: lx, y: ly }
                }
            })
            .collect();
        if let Some(s) = page.shape_mut(cid) {
            if let Some(l) = s.line_1d.as_mut() {
                l.begin_x = p0.0;
                l.begin_y = p0.1;
                l.end_x = p1.0;
                l.end_y = p1.1;
            }
            s.xform.pin_x = p0.0;
            s.xform.pin_y = p0.1;
            s.xform.loc_pin_x = 0.0;
            s.xform.loc_pin_y = 0.0;
            s.xform.width = len;
            s.xform.height = 0.0;
            s.xform.angle = 0.0;
            s.geoms = vec![GeomSection { ix: 0, no_fill: true, rows, ..Default::default() }];
            count += 1;
        }
    }
    count
}
