//! Interactive Native Vector Table Shape Engine (`docs/spec/officina-diagram.md`).
//!
//! Creates and mutates structured native vector Table groups (`ShapeKind::Group`
//! with row-major cell children) in single atomic, undoable [`DiagramOp`]
//! transactions:
//! - Tinted header row with bold typography
//! - Alternating subtle row striping across data rows
//! - Uniform cell borders
//! - Rich-text cell editing (via [`crate::richtext::parse_inline_rich_text`])
//! - Live row and column insertion with automatic page-bounds clamping

use crate::model::{
    Cell, CharStyle, Color, Diagram, Fill, HAlign, Page, ParaStyle, Shape, ShapeId, ShapeKind,
    ShapeStyle, Stroke, VAlign, Xform2D, MAX_SHAPES_PER_PAGE,
};
use crate::ops::DiagramOp;
use crate::richtext::parse_inline_rich_text;
use crate::routing::shape_page_aabb;

/// ShapeSheet `User.*` tag marking a table's role (`"table"` or `"cell"`).
pub const CELL_TABLE_ROLE: &str = "User.AtriumTableRole";

/// ShapeSheet `User.*` tag linking a table cell to its owning table root [`ShapeId`].
pub const CELL_TABLE_ID: &str = "User.AtriumTableId";

/// ShapeSheet `User.*` tag storing the table's row count (`1..=MAX_TABLE_ROWS`).
pub const CELL_TABLE_ROWS: &str = "User.AtriumTableRows";

/// ShapeSheet `User.*` tag storing the table's column count (`1..=MAX_TABLE_COLS`).
pub const CELL_TABLE_COLS: &str = "User.AtriumTableCols";

/// ShapeSheet `User.*` tag storing a cell's 0-based row index.
pub const CELL_TABLE_ROW: &str = "User.AtriumTableRow";

/// ShapeSheet `User.*` tag storing a cell's 0-based column index.
pub const CELL_TABLE_COL: &str = "User.AtriumTableCol";

/// Hard ceiling on rows in a single table.
pub const MAX_TABLE_ROWS: usize = 32;

/// Hard ceiling on columns in a single table.
pub const MAX_TABLE_COLS: usize = 16;

/// Hard ceiling on total cells (`rows * cols`) in a single table.
pub const MAX_TABLE_CELLS: usize = 256;

const ROLE_TABLE: &str = "table";
const ROLE_CELL: &str = "cell";

const DEFAULT_COL_WIDTH_IN: f64 = 1.50;
const DEFAULT_HEADER_HEIGHT_IN: f64 = 0.40;
const DEFAULT_ROW_HEIGHT_IN: f64 = 0.34;
const HEADER_HEIGHT_RATIO: f64 = DEFAULT_HEADER_HEIGHT_IN / DEFAULT_ROW_HEIGHT_IN;
const PAGE_MARGIN_IN: f64 = 0.35;
const MAX_COORD_IN: f64 = 1e9;

const HEADER_FILL: Color = Color::rgb(0xE2, 0xE8, 0xF0);
const EVEN_DATA_FILL: Color = Color::rgb(0xF8, 0xFA, 0xFC);
const ODD_DATA_FILL: Color = Color::rgb(0xFF, 0xFF, 0xFF);
const CELL_BORDER_COLOR: Color = Color::rgb(0xCB, 0xD5, 0xE1);
const CELL_BORDER_WIDTH_PT: f64 = 0.75;
const HEADER_TEXT_COLOR: Color = Color::rgb(0x0F, 0x17, 0x2A);
const BODY_TEXT_COLOR: Color = Color::rgb(0x1E, 0x29, 0x3B);

/// Returns `true` iff `shape` is a table root (`"table"`) or table cell (`"cell"`).
pub fn is_table_shape(shape: &Shape) -> bool {
    matches!(table_role(shape), Some(ROLE_TABLE | ROLE_CELL))
}

/// Resolves the owning table [`ShapeId`] (and optional `(row, col)` coordinates
/// when a cell is selected) for `shape_id` on `page`.
///
/// - Returns `Some((table_id, None))` when `shape_id` is a table root group.
/// - Returns `Some((table_id, Some((row, col))))` when `shape_id` is a valid cell
///   belonging to an existing table on `page`.
/// - Returns `None` for non-table shapes or orphaned/corrupted metadata.
pub fn find_table_for_shape(
    page: &Page,
    shape_id: ShapeId,
) -> Option<(ShapeId, Option<(usize, usize)>)> {
    let shape = page.shape(shape_id)?;
    match table_role(shape)? {
        ROLE_TABLE => {
            let _ = read_table_dims(shape)?;
            Some((shape_id, None))
        }
        ROLE_CELL => {
            let table_id = parse_u32_cell(shape, CELL_TABLE_ID)?;
            let table = page.shape(table_id)?;
            if table_role(table) != Some(ROLE_TABLE) {
                return None;
            }
            let (rows, cols) = read_table_dims(table)?;
            let row = parse_usize_cell(shape, CELL_TABLE_ROW)?;
            let col = parse_usize_cell(shape, CELL_TABLE_COL)?;
            if row < rows && col < cols {
                Some((table_id, Some((row, col))))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Reads a table's `(rows, cols, grid)` plain-text contents in row-major order.
///
/// Returns `None` if `table_id` is missing, not a valid table root, or carries
/// out-of-bounds dimensions.
pub fn read_table_grid(page: &Page, table_id: ShapeId) -> Option<(usize, usize, Vec<Vec<String>>)> {
    let table = page.shape(table_id)?;
    if table_role(table) != Some(ROLE_TABLE) {
        return None;
    }
    let (rows, cols) = read_table_dims(table)?;
    let mut grid = vec![vec![String::new(); cols]; rows];

    for &cid in table.children.iter().take(MAX_TABLE_CELLS) {
        let Some(cell) = page.shape(cid) else {
            continue;
        };
        if table_role(cell) != Some(ROLE_CELL) {
            continue;
        }
        if parse_u32_cell(cell, CELL_TABLE_ID) != Some(table_id) {
            continue;
        }
        let Some(r) = parse_usize_cell(cell, CELL_TABLE_ROW) else {
            continue;
        };
        let Some(c) = parse_usize_cell(cell, CELL_TABLE_COL) else {
            continue;
        };
        if r < rows && c < cols {
            grid[r][c] = cell.text.plain_string();
        }
    }

    Some((rows, cols, grid))
}

/// Builds an atomic, undoable transaction creating a native vector Table group
/// with `rows × cols` cells cleanly clamped inside `doc.pages[page_idx]` bounds.
///
/// - Enforces `1..=MAX_TABLE_ROWS`, `1..=MAX_TABLE_COLS`, and `rows * cols <= MAX_TABLE_CELLS`.
/// - Row `0` is styled as a tinted bold header row populated from `headers`
///   (defaulting missing columns to `"Column N"`, supporting inline rich-text markup).
/// - Data rows (`1..rows`) alternate subtle white / slate-50 striping with uniform borders.
pub fn create_table_ops(
    doc: &Diagram,
    page_idx: usize,
    rows: usize,
    cols: usize,
    headers: &[&str],
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;

    validate_table_dims(rows, cols)?;

    let cell_count = rows
        .checked_mul(cols)
        .ok_or_else(|| "table dimensions overflow".to_string())?;
    let needed_shapes = cell_count.saturating_add(1);
    if page.shapes.len().saturating_add(needed_shapes) > MAX_SHAPES_PER_PAGE {
        return Err("adding table would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let (page_w, page_h) = safe_page_dims(page);
    let margin_x = PAGE_MARGIN_IN.min(page_w * 0.06);
    let margin_y = PAGE_MARGIN_IN.min(page_h * 0.06);
    let max_w = (page_w - 2.0 * margin_x).max(page_w * 0.90).min(page_w);
    let max_h = (page_h - 2.0 * margin_y).max(page_h * 0.90).min(page_h);

    let natural_w = (cols as f64) * DEFAULT_COL_WIDTH_IN;
    let natural_h = DEFAULT_HEADER_HEIGHT_IN + ((rows.saturating_sub(1)) as f64) * DEFAULT_ROW_HEIGHT_IN;

    let table_w = natural_w.min(max_w).max(0.25_f64.min(page_w));
    let table_h = natural_h.min(max_h).max(0.25_f64.min(page_h));
    let (origin_x, origin_y) = place_table_on_page(page, page_w, page_h, table_w, table_h);

    let mut id_alloc = IdAlloc::new(doc, page);
    let table_id = id_alloc.next()?;

    let mut group = make_table_group(table_id, origin_x, origin_y, table_w, table_h, rows, cols);
    group.name = format!("Table.{table_id}");

    let font_pt = scaled_cell_font_pt(table_w / (cols as f64), row_height_for(0, rows, table_h));

    let mut children = Vec::with_capacity(cell_count);
    for r in 0..rows {
        for c in 0..cols {
            let cell_id = id_alloc.next()?;
            let (cx, cy, cw, ch) = cell_rect(r, c, rows, cols, table_w, table_h);
            let default_hdr;
            let text = if r == 0 {
                if let Some(&h) = headers.get(c) {
                    h
                } else {
                    default_hdr = format!("Column {}", c + 1);
                    default_hdr.as_str()
                }
            } else {
                ""
            };
            children.push(make_cell_shape(
                cell_id, table_id, r, c, cx, cy, cw, ch, text, font_pt,
            ));
        }
    }

    let mut ops = Vec::with_capacity(2 + children.len());
    ops.push(DiagramOp::SetNextId {
        next_id: id_alloc.next_id(),
    });
    ops.push(DiagramOp::InsertShape {
        page_id: page.id,
        shape: Box::new(group),
        parent: None,
        z_index: page.top_level.len(),
    });
    for (zi, child) in children.into_iter().enumerate() {
        ops.push(DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(child),
            parent: Some(table_id),
            z_index: zi,
        });
    }

    Ok((table_id, ops))
}

/// Updates the text of a single table cell `(row, col)` (supporting lightweight
/// inline rich-text markup) in one atomic, undoable [`DiagramOp::SetShapeText`]
/// transaction without disturbing sibling cells.
pub fn set_table_cell_ops(
    doc: &Diagram,
    page_idx: usize,
    table_id: ShapeId,
    row: usize,
    col: usize,
    text: &str,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let table = page
        .shape(table_id)
        .ok_or_else(|| format!("table shape {table_id} not found on page {page_idx}"))?;
    if table_role(table) != Some(ROLE_TABLE) {
        return Err(format!("shape {table_id} is not a table"));
    }
    let (rows, cols) =
        read_table_dims(table).ok_or_else(|| format!("table {table_id} has invalid dimensions"))?;
    if row >= rows || col >= cols {
        return Err(format!(
            "cell ({row}, {col}) out of bounds for {rows}x{cols} table"
        ));
    }

    let cell = find_cell_shape(page, table, row, col).ok_or_else(|| {
        format!("cell ({row}, {col}) not found in table {table_id}")
    })?;

    let base_char = cell
        .text
        .char_styles
        .iter()
        .find(|c| c.ix == 0)
        .or_else(|| cell.text.char_styles.first())
        .cloned()
        .unwrap_or_else(|| default_cell_char_style(row == 0, 9.0));
    let base_para = cell
        .text
        .para_styles
        .iter()
        .find(|p| p.ix == 0)
        .or_else(|| cell.text.para_styles.first())
        .cloned()
        .unwrap_or_else(default_cell_para_style);

    let mut next_text = parse_inline_rich_text(text, &base_char, &base_para);
    next_text.tabs = cell.text.tabs.clone();
    next_text.xform = cell.text.xform;

    Ok(vec![DiagramOp::SetShapeText {
        page_id: page.id,
        shape_id: cell.id,
        text: Box::new(next_text),
    }])
}

/// Appends one data row to `table_id`, resizing the table frame and existing
/// cells cleanly inside page bounds in a single atomic, undoable transaction.
///
/// Enforces [`MAX_TABLE_ROWS`], [`MAX_TABLE_CELLS`], and [`MAX_SHAPES_PER_PAGE`].
pub fn add_table_row_ops(
    doc: &Diagram,
    page_idx: usize,
    table_id: ShapeId,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let table = page
        .shape(table_id)
        .ok_or_else(|| format!("table shape {table_id} not found on page {page_idx}"))?;
    if table_role(table) != Some(ROLE_TABLE) {
        return Err(format!("shape {table_id} is not a table"));
    }
    let (rows, cols) =
        read_table_dims(table).ok_or_else(|| format!("table {table_id} has invalid dimensions"))?;
    let new_rows = rows
        .checked_add(1)
        .ok_or_else(|| "table row count overflow".to_string())?;
    validate_table_dims(new_rows, cols)?;

    if page.shapes.len().saturating_add(cols) > MAX_SHAPES_PER_PAGE {
        return Err("adding table row would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let (page_w, page_h) = safe_page_dims(page);
    let (cur_x, cur_y, cur_w, cur_h) = table_origin_size(table, page_w, page_h)?;
    let cur_top = cur_y + cur_h;

    let add_h = if rows > 1 {
        let cur_row_h = row_height_for(1, rows, cur_h);
        cur_row_h.clamp(0.18, 1.5)
    } else {
        DEFAULT_ROW_HEIGHT_IN
    };
    let new_w = cur_w.clamp(0.25_f64.min(page_w), page_w);
    let new_h = (cur_h + add_h).clamp(0.25_f64.min(page_h), page_h);
    let new_x = cur_x.clamp(0.0, (page_w - new_w).max(0.0));
    let new_y = (cur_top - new_h).clamp(0.0, (page_h - new_h).max(0.0));

    let mut id_alloc = IdAlloc::new(doc, page);
    let font_pt = scaled_cell_font_pt(new_w / (cols as f64), row_height_for(rows, new_rows, new_h));

    let mut new_cells = Vec::with_capacity(cols);
    for c in 0..cols {
        let cid = id_alloc.next()?;
        let (cx, cy, cw, ch) = cell_rect(rows, c, new_rows, cols, new_w, new_h);
        new_cells.push(make_cell_shape(
            cid, table_id, rows, c, cx, cy, cw, ch, "", font_pt,
        ));
    }

    let mut ops = Vec::with_capacity(3 + table.children.len() + new_cells.len());
    ops.push(DiagramOp::SetNextId {
        next_id: id_alloc.next_id(),
    });
    ops.push(DiagramOp::SetShapeXform {
        page_id: page.id,
        shape_id: table_id,
        xform: Xform2D::rect(new_x, new_y, new_w, new_h),
    });
    ops.push(DiagramOp::SetShapeCell {
        page_id: page.id,
        shape_id: table_id,
        name: CELL_TABLE_ROWS.into(),
        cell: Some(Cell::str(new_rows.to_string())),
    });

    push_existing_cell_xform_ops(page, table, new_rows, cols, new_w, new_h, &mut ops);

    let base_z = table.children.len();
    for (i, cell) in new_cells.into_iter().enumerate() {
        ops.push(DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(cell),
            parent: Some(table_id),
            z_index: base_z + i,
        });
    }

    Ok(ops)
}

/// Appends one column to `table_id`, resizing the table frame and existing
/// cells cleanly inside page bounds in a single atomic, undoable transaction.
///
/// Enforces [`MAX_TABLE_COLS`], [`MAX_TABLE_CELLS`], and [`MAX_SHAPES_PER_PAGE`].
pub fn add_table_col_ops(
    doc: &Diagram,
    page_idx: usize,
    table_id: ShapeId,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let table = page
        .shape(table_id)
        .ok_or_else(|| format!("table shape {table_id} not found on page {page_idx}"))?;
    if table_role(table) != Some(ROLE_TABLE) {
        return Err(format!("shape {table_id} is not a table"));
    }
    let (rows, cols) =
        read_table_dims(table).ok_or_else(|| format!("table {table_id} has invalid dimensions"))?;
    let new_cols = cols
        .checked_add(1)
        .ok_or_else(|| "table column count overflow".to_string())?;
    validate_table_dims(rows, new_cols)?;

    if page.shapes.len().saturating_add(rows) > MAX_SHAPES_PER_PAGE {
        return Err("adding table column would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let (page_w, page_h) = safe_page_dims(page);
    let (cur_x, cur_y, cur_w, cur_h) = table_origin_size(table, page_w, page_h)?;

    let add_w = (cur_w / (cols as f64)).clamp(0.40, 2.50);
    let new_w = (cur_w + add_w).clamp(0.25_f64.min(page_w), page_w);
    let new_h = cur_h.clamp(0.25_f64.min(page_h), page_h);
    let new_x = cur_x.clamp(0.0, (page_w - new_w).max(0.0));
    let new_y = cur_y.clamp(0.0, (page_h - new_h).max(0.0));

    let mut id_alloc = IdAlloc::new(doc, page);
    let font_pt = scaled_cell_font_pt(new_w / (new_cols as f64), row_height_for(0, rows, new_h));

    let mut new_cells = Vec::with_capacity(rows);
    for r in 0..rows {
        let cid = id_alloc.next()?;
        let (cx, cy, cw, ch) = cell_rect(r, cols, rows, new_cols, new_w, new_h);
        let default_hdr;
        let text = if r == 0 {
            default_hdr = format!("Column {}", cols + 1);
            default_hdr.as_str()
        } else {
            ""
        };
        new_cells.push(make_cell_shape(
            cid, table_id, r, cols, cx, cy, cw, ch, text, font_pt,
        ));
    }

    let mut ops = Vec::with_capacity(3 + table.children.len() + new_cells.len());
    ops.push(DiagramOp::SetNextId {
        next_id: id_alloc.next_id(),
    });
    ops.push(DiagramOp::SetShapeXform {
        page_id: page.id,
        shape_id: table_id,
        xform: Xform2D::rect(new_x, new_y, new_w, new_h),
    });
    ops.push(DiagramOp::SetShapeCell {
        page_id: page.id,
        shape_id: table_id,
        name: CELL_TABLE_COLS.into(),
        cell: Some(Cell::str(new_cols.to_string())),
    });

    push_existing_cell_xform_ops(page, table, rows, new_cols, new_w, new_h, &mut ops);

    let base_z = table.children.len();
    for (i, cell) in new_cells.into_iter().enumerate() {
        ops.push(DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(cell),
            parent: Some(table_id),
            z_index: base_z + i,
        });
    }

    Ok(ops)
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn validate_table_dims(rows: usize, cols: usize) -> Result<(), String> {
    if rows == 0 || cols == 0 {
        return Err("table must have at least 1 row and 1 column".into());
    }
    if rows > MAX_TABLE_ROWS {
        return Err(format!(
            "table rows ({rows}) exceed MAX_TABLE_ROWS ({MAX_TABLE_ROWS})"
        ));
    }
    if cols > MAX_TABLE_COLS {
        return Err(format!(
            "table columns ({cols}) exceed MAX_TABLE_COLS ({MAX_TABLE_COLS})"
        ));
    }
    let cells = rows
        .checked_mul(cols)
        .ok_or_else(|| "table cell count overflow".to_string())?;
    if cells > MAX_TABLE_CELLS {
        return Err(format!(
            "table cell count ({cells}) exceeds MAX_TABLE_CELLS ({MAX_TABLE_CELLS})"
        ));
    }
    Ok(())
}

fn table_role(shape: &Shape) -> Option<&str> {
    shape
        .cells
        .get(CELL_TABLE_ROLE)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
}

fn read_table_dims(table: &Shape) -> Option<(usize, usize)> {
    let rows = parse_usize_cell(table, CELL_TABLE_ROWS)?;
    let cols = parse_usize_cell(table, CELL_TABLE_COLS)?;
    if validate_table_dims(rows, cols).is_ok() {
        Some((rows, cols))
    } else {
        None
    }
}

fn parse_u32_cell(shape: &Shape, name: &str) -> Option<u32> {
    let cell = shape.cells.get(name)?;
    if let Some(s) = cell.val.as_str() {
        return s.trim().parse::<u32>().ok();
    }
    if let Some(v) = cell.val.as_f64() {
        if v >= 0.0 && v <= (u32::MAX as f64) && v.fract() == 0.0 {
            return Some(v as u32);
        }
    }
    None
}

fn parse_usize_cell(shape: &Shape, name: &str) -> Option<usize> {
    let cell = shape.cells.get(name)?;
    if let Some(s) = cell.val.as_str() {
        return s.trim().parse::<usize>().ok();
    }
    if let Some(v) = cell.val.as_f64() {
        if v >= 0.0 && v <= (u32::MAX as f64) && v.fract() == 0.0 {
            return Some(v as usize);
        }
    }
    None
}

fn find_cell_shape<'a>(
    page: &'a Page,
    table: &Shape,
    row: usize,
    col: usize,
) -> Option<&'a Shape> {
    for &cid in table.children.iter().take(MAX_TABLE_CELLS) {
        let Some(cell) = page.shape(cid) else {
            continue;
        };
        if table_role(cell) == Some(ROLE_CELL)
            && parse_u32_cell(cell, CELL_TABLE_ID) == Some(table.id)
            && parse_usize_cell(cell, CELL_TABLE_ROW) == Some(row)
            && parse_usize_cell(cell, CELL_TABLE_COL) == Some(col)
        {
            return Some(cell);
        }
    }
    None
}

fn push_existing_cell_xform_ops(
    page: &Page,
    table: &Shape,
    rows: usize,
    cols: usize,
    table_w: f64,
    table_h: f64,
    ops: &mut Vec<DiagramOp>,
) {
    for &cid in table.children.iter().take(MAX_TABLE_CELLS) {
        let Some(cell) = page.shape(cid) else {
            continue;
        };
        if table_role(cell) != Some(ROLE_CELL)
            || parse_u32_cell(cell, CELL_TABLE_ID) != Some(table.id)
        {
            continue;
        }
        let Some(r) = parse_usize_cell(cell, CELL_TABLE_ROW) else {
            continue;
        };
        let Some(c) = parse_usize_cell(cell, CELL_TABLE_COL) else {
            continue;
        };
        if r >= rows || c >= cols {
            continue;
        }
        let (cx, cy, cw, ch) = cell_rect(r, c, rows, cols, table_w, table_h);
        let next_xf = Xform2D::rect(cx, cy, cw, ch);
        if cell.xform != next_xf {
            ops.push(DiagramOp::SetShapeXform {
                page_id: page.id,
                shape_id: cid,
                xform: next_xf,
            });
        }
    }
}

fn row_height_for(row: usize, rows: usize, table_h: f64) -> f64 {
    if rows <= 1 {
        return table_h;
    }
    let total_weight = HEADER_HEIGHT_RATIO + ((rows - 1) as f64);
    let header_h = table_h * (HEADER_HEIGHT_RATIO / total_weight);
    if row == 0 {
        header_h
    } else {
        (table_h - header_h) / ((rows - 1) as f64)
    }
}

/// Computes local `(x, y, w, h)` in group coordinates (Visio Y-up: row 0 is at
/// the top edge `table_h - header_h`, bottom row rests on `y = 0.0`).
fn cell_rect(
    row: usize,
    col: usize,
    rows: usize,
    cols: usize,
    table_w: f64,
    table_h: f64,
) -> (f64, f64, f64, f64) {
    let col_w = table_w / (cols as f64);
    let x = (col as f64) * col_w;
    if rows <= 1 {
        return (x, 0.0, col_w, table_h);
    }
    let header_h = row_height_for(0, rows, table_h);
    let data_h = row_height_for(1, rows, table_h);
    if row == 0 {
        (x, (table_h - header_h).max(0.0), col_w, header_h)
    } else {
        let y = (table_h - header_h - (row as f64) * data_h).max(0.0);
        (x, y, col_w, data_h)
    }
}

fn scaled_cell_font_pt(col_w: f64, row_h: f64) -> f64 {
    let by_h = (row_h * 26.0).clamp(5.5, 9.5);
    let by_w = (col_w * 10.0).clamp(5.5, 9.5);
    by_h.min(by_w)
}

fn default_cell_char_style(is_header: bool, size_pt: f64) -> CharStyle {
    CharStyle {
        ix: 0,
        size_pt: size_pt.clamp(4.0, 144.0),
        color: if is_header {
            HEADER_TEXT_COLOR
        } else {
            BODY_TEXT_COLOR
        },
        bold: is_header,
        ..CharStyle::default()
    }
}

fn default_cell_para_style() -> ParaStyle {
    ParaStyle {
        ix: 0,
        align: HAlign::Left,
        ..ParaStyle::default()
    }
}

fn make_table_group(
    id: ShapeId,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rows: usize,
    cols: usize,
) -> Shape {
    let mut g = Shape::new_rect(id, x, y, w, h);
    g.kind = ShapeKind::Group;
    g.geoms.clear();
    g.style = ShapeStyle::default();
    g.connection_points.clear();
    g.children.clear();
    g.cells.insert(CELL_TABLE_ROLE.into(), Cell::str(ROLE_TABLE));
    g.cells
        .insert(CELL_TABLE_ROWS.into(), Cell::str(rows.to_string()));
    g.cells
        .insert(CELL_TABLE_COLS.into(), Cell::str(cols.to_string()));
    g
}

#[allow(clippy::too_many_arguments)]
fn make_cell_shape(
    id: ShapeId,
    table_id: ShapeId,
    row: usize,
    col: usize,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text: &str,
    font_pt: f64,
) -> Shape {
    let is_header = row == 0;
    let fill_color = if is_header {
        HEADER_FILL
    } else if row % 2 == 1 {
        ODD_DATA_FILL
    } else {
        EVEN_DATA_FILL
    };

    let mut cell = Shape::new_rect(id, x, y, w, h);
    cell.name = format!("Table.{table_id}.R{row}C{col}");
    cell.connection_points.clear();
    cell.style.fill = Some(Fill::Solid(fill_color));
    cell.style.stroke = Some(Stroke {
        color: Some(CELL_BORDER_COLOR),
        width_pt: CELL_BORDER_WIDTH_PT,
        ..Default::default()
    });
    cell.style.v_align = Some(VAlign::Middle);
    cell.style.text_margin_in = Some([0.07, 0.02, 0.07, 0.02]);

    let base_char = default_cell_char_style(is_header, font_pt);
    let base_para = default_cell_para_style();
    cell.text = parse_inline_rich_text(text, &base_char, &base_para);

    cell.cells
        .insert(CELL_TABLE_ROLE.into(), Cell::str(ROLE_CELL));
    cell.cells
        .insert(CELL_TABLE_ID.into(), Cell::str(table_id.to_string()));
    cell.cells
        .insert(CELL_TABLE_ROW.into(), Cell::str(row.to_string()));
    cell.cells
        .insert(CELL_TABLE_COL.into(), Cell::str(col.to_string()));
    cell
}

fn table_origin_size(
    table: &Shape,
    page_w: f64,
    page_h: f64,
) -> Result<(f64, f64, f64, f64), String> {
    if !table.xform.is_finite() {
        return Err(format!("table {} has non-finite transform", table.id));
    }
    let w = table.xform.width.abs();
    let h = table.xform.height.abs();
    if w <= 1e-6 || h <= 1e-6 {
        return Err(format!("table {} has degenerate dimensions", table.id));
    }
    let x = (table.xform.pin_x - table.xform.loc_pin_x).clamp(-MAX_COORD_IN, MAX_COORD_IN);
    let y = (table.xform.pin_y - table.xform.loc_pin_y).clamp(-MAX_COORD_IN, MAX_COORD_IN);
    Ok((x.clamp(0.0, page_w), y.clamp(0.0, page_h), w.min(page_w), h.min(page_h)))
}

fn safe_page_dims(page: &Page) -> (f64, f64) {
    let w = if page.width_in.is_finite() && page.width_in > 0.25 {
        page.width_in.min(1_000.0)
    } else {
        11.0
    };
    let h = if page.height_in.is_finite() && page.height_in > 0.25 {
        page.height_in.min(1_000.0)
    } else {
        8.5
    };
    (w, h)
}

fn place_table_on_page(
    page: &Page,
    pw: f64,
    ph: f64,
    table_w: f64,
    table_h: f64,
) -> (f64, f64) {
    let max_x = (pw - table_w).max(0.0);
    let max_y = (ph - table_h).max(0.0);
    let margin = PAGE_MARGIN_IN.min(pw * 0.06).min(ph * 0.06);

    let center_x = ((pw - table_w) * 0.5).clamp(0.0, max_x);
    let center_y = ((ph - table_h) * 0.5).clamp(0.0, max_y);

    let mut obstacles: Vec<[f64; 4]> = Vec::new();
    for &sid in page.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if s.kind == ShapeKind::Guide {
            continue;
        }
        let (vis, ..) = page.effective_layer_state(&s.layer_members);
        if !vis {
            continue;
        }
        if let Some(bb) = shape_page_aabb(page, sid) {
            if bb.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD_IN) {
                obstacles.push(bb);
            }
        }
    }

    if obstacles.is_empty() {
        return (center_x, center_y);
    }

    let left_x = margin.min(max_x);
    let right_x = (pw - margin - table_w).clamp(0.0, max_x);
    let bottom_y = margin.min(max_y);
    let top_y = (ph - margin - table_h).clamp(0.0, max_y);

    let candidates = [
        (center_x, center_y),
        (left_x, top_y),
        (left_x, bottom_y),
        (right_x, top_y),
        (right_x, bottom_y),
    ];

    let mut best = (center_x, center_y);
    let mut best_overlap = f64::INFINITY;
    for (cx, cy) in candidates {
        let x = cx.clamp(0.0, max_x);
        let y = cy.clamp(0.0, max_y);
        let box_bb = [x, y, x + table_w, y + table_h];
        let mut overlap = 0.0;
        for &obs in &obstacles {
            overlap += rect_overlap_area(box_bb, obs);
            if overlap >= best_overlap {
                break;
            }
        }
        if overlap < best_overlap {
            best_overlap = overlap;
            best = (x, y);
            if overlap <= 1e-9 {
                break;
            }
        }
    }

    (best.0.clamp(0.0, max_x), best.1.clamp(0.0, max_y))
}

fn rect_overlap_area(a: [f64; 4], b: [f64; 4]) -> f64 {
    let ix = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let iy = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    ix * iy
}

struct IdAlloc {
    next: u32,
}

impl IdAlloc {
    fn new(doc: &Diagram, page: &Page) -> Self {
        let max_page_id = page.shapes.iter().map(|s| s.id).max().unwrap_or(0);
        let start = doc.next_id.max(1).max(max_page_id.saturating_add(1));
        IdAlloc { next: start }
    }

    fn next(&mut self) -> Result<ShapeId, String> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or_else(|| "shape ID space exhausted".to_string())?;
        Ok(id)
    }

    fn next_id(&self) -> u32 {
        self.next
    }
}
