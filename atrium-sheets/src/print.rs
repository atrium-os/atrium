//! Printing (printing.md §5.1): the sheet on screen as a PDF for the print
//! sheet. Each cell is taken as the grid draws it ([`SheetSource`]'s
//! cells: number formats, conditional formats, pivots), so the page shows
//! what the screen does; officina-pdf lays out the pages.

use std::cell::RefCell;
use std::rc::Rc;

use officina_grid::CellAddr;
use officina_pdf::sheet::{
    Align, Cell, Comment, CommentMessage, Comments, Drawing, DrawingContent, IconPart,
    Pattern, PrintRegion, Setup, Sheet, VAlign, MAX_CELLS, MAX_COMMENT_BYTES,
};
use pergola::inline::Emphasis;
use pergola::widgets::{CellAlign, CellVAlign, CellView, GridSource};
use pergola::Color;

use crate::doc::Doc;
use crate::source::SheetSource;

/// The sheet's printable part, taken on the window's thread and printed on
/// another.
pub struct Snapshot {
    pub name: String,
    pub drawings: Vec<Drawing>,
    links: Vec<(usize, std::sync::Arc<str>)>,
    pub cols: Vec<f64>,
    pub rows: Vec<f64>,
    /// Row by row.
    pub cells: Vec<Option<Cell>>,
    /// Merged areas, `[r0, c0, r1, c1]` inclusive, cut to the snapshot.
    pub merges: Vec<[u32; 4]>,
    /// Center Across Selection runs, `[row, c0, c1]` inclusive.
    pub across: Vec<[u32; 3]>,
    /// Title bands, explicit print settings or frozen panes.
    pub title_rows: (u32, u32),
    pub title_cols: (u32, u32),
    region: PrintRegion,
    comments: Comments,
}

fn srgb(c: Color) -> u32 {
    let e = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (s * 255.0).round() as u32
    };
    (e(c.r) << 16) | (e(c.g) << 8) | e(c.b)
}

/// A cell as the grid draws it, for the page.
pub fn cell_of(v: CellView) -> Cell {
    Cell {
        text: v.text,
        align: match v.align {
            CellAlign::Left => Align::Left,
            CellAlign::Center | CellAlign::Across => Align::Center,
            CellAlign::Right => Align::Right,
        },
        bold: v.bold,
        italic: v.marks & Emphasis::Italic as u8 != 0,
        underline: v.marks & Emphasis::Underline as u8 != 0,
        strike: v.marks & Emphasis::Strike as u8 != 0,
        size: v.size,
        wrap: v.wrap,
        shrink_to_fit: v.shrink_to_fit,
        rotation: v.rotation,
        valign: match v.valign {
            CellVAlign::Top => VAlign::Top,
            CellVAlign::Center => VAlign::Center,
            CellVAlign::Bottom => VAlign::Bottom,
        },
        pattern: v.pattern.map(|(kind, ink, paper)| Pattern {
            rows: pergola::widgets::grid_view::cell_pattern(kind), ink: srgb(ink), paper: srgb(paper),
        }),
        gradient: v.gradient,
        diagonals: v.diagonals.map(|b| b.map(|(w, c)| (w, srgb(c)))),
        numeric: v.numeric,
        color: v.color.map(srgb),
        fill: v.fill.map(srgb),
        borders: v.borders.map(|b| b.map(|(w, c)| (w, srgb(c)))),
        bar: v.bar.map(|(s, c)| (s, srgb(c))),
        indent: v.indent,
        ..Cell::default()
    }
}

fn icon_parts(icon: pergola::widgets::CellIcon, color: u32) -> std::sync::Arc<[IconPart]> {
    use pergola::Node;
    let mut parts = Vec::new();
    let off = crate::source::rgb(0xD4D8DE);
    pergola::widgets::grid_view::icon_shapes(icon, crate::source::rgb(color), off, 0.0, 0.0, 14.0, |node| {
        match node {
            Node::Rect { rect, fill, radius } => parts.push(IconPart::Rect {
                rect: [rect.x(), rect.y(), rect.w(), rect.h()], radius, color: srgb(fill),
            }),
            Node::Path { p0, p1, width, color } => parts.push(IconPart::Line {
                from: [p0.0, p0.1], to: [p1.0, p1.1], width, color: srgb(color),
            }),
            Node::Fill(fill) => {
                if let fresco_protocol::FillPaint::Solid { r, g, b, a } = fill.paint {
                    parts.push(IconPart::Polygon { points: fill.points.clone(), clip: fill.clip, color: srgb(Color::rgba(r, g, b, a)) });
                }
            }
            _ => unreachable!("spreadsheet icon geometry"),
        }
    });
    parts.into()
}

/// The imported print area, when the current sheet has one.
fn print_area(d: &Doc) -> Result<Option<[u32; 4]>, String> {
    use officina_grid::{formula::ast::Expr, print};
    let Some(name) = d.wb.names().get(d.sheet, print::AREA) else { return Ok(None) };
    let sheet = match name.expr.as_ref() {
        Expr::Ref(r) => r.sheet,
        Expr::Range(r) => r.sheet,
        _ => None,
    };
    if name.scope.is_none() && sheet.is_some_and(|sheet| sheet != d.sheet) {
        return Ok(None);
    }
    print::area(&name.expr, d.sheet).map(Some)
        .ok_or_else(|| "The print area must be one absolute cell or rectangular range on this sheet".into())
}

/// The current sheet's print area or its used range, captured at print time.
pub fn snapshot(doc: &Rc<RefCell<Doc>>) -> Result<Snapshot, String> {
    snapshot_with_comments(doc, false)
}

pub fn snapshot_with_comments(doc: &Rc<RefCell<Doc>>, include_comments: bool) -> Result<Snapshot, String> {
    let (top, left, rows, cols, name, col_px, row_px, title_rows, title_cols, explicit_rows, explicit_cols, body, merges, drawings, links, object_rows, object_cols) = {
        let d = doc.borrow();
        let area = print_area(&d)?;
        let (repeat_rows, repeat_cols) = officina_grid::print::titles(&d.wb, d.sheet);
        let (r, c) = d.wb.extent(d.sheet);
        let (mut bottom, mut right) = (r, c);
        let all_merges = d.wb.merges(d.sheet);
        if area.is_none() {
            for m in all_merges.iter().filter(|m| m.r0 < r && m.c0 < c) {
                bottom = bottom.max(m.r1 + 1);
                right = right.max(m.c1 + 1);
            }
        }
        let sh = d.wb.sheet(d.sheet);
        let rs = sh.view_row_sizes();
        let cs = sh.view_col_sizes();
        if area.is_none() && include_comments {
            for &(r, c) in d.wb.comments(d.sheet).keys() {
                if !d.wb.hides_value(CellAddr::new(d.sheet, r, c)) && rs.size(r) > 0.0 && cs.size(c) > 0.0 {
                    bottom = bottom.max(r + 1);
                    right = right.max(c + 1);
                }
            }
        }
        let [area_top, area_left, _, _] = area.unwrap_or([0; 4]);
        let top = repeat_rows.map_or(area_top, |b| area_top.min(b.0));
        let left = repeat_cols.map_or(area_left, |b| area_left.min(b.0));
        let (ox, oy) = (cs.offset(left), rs.offset(top));
        let bounds = |a: officina_grid::charts::Anchor| {
            let point = |(r, c, x, y): (u32, u32, f32, f32)| {
                (cs.offset(c) + f64::from(x) / officina_pdf::sheet::PT_PER_PX,
                 rs.offset(r) + f64::from(y) / officina_pdf::sheet::PT_PER_PX)
            };
            let (x0, y0) = point(a.from);
            let (x1, y1) = point(a.to);
            [x0 - ox, y0 - oy, x1 - x0, y1 - y0]
        };
        let mut drawings = Vec::new();
        let mut links = Vec::new();
        let (mut object_rows, mut object_cols) = (0, 0);
        let past = |sizes: &officina_grid::column::Sizes, end: f64, max: u32| {
            let i = sizes.index_at(end).min(max);
            (i + u32::from(sizes.offset(i) < end)).min(max)
        };
        let mut include = |[x, y, w, h]: [f64; 4]| {
            if w < 4.0 || h < 4.0 || x + w <= 0.0 || y + h <= 0.0 {
                return false;
            }
            if let Some([r0, c0, r1, c1]) = area {
                return x + w > cs.offset(c0) - ox && y + h > rs.offset(r0) - oy
                    && x < cs.offset(c1) - ox && y < rs.offset(r1) - oy;
            }
            object_rows = object_rows.max(past(&rs, y + h, officina_grid::addr::MAX_ROWS));
            object_cols = object_cols.max(past(&cs, x + w, officina_grid::addr::MAX_COLS));
            true
        };
        for picture in d.wb.pictures().iter().filter(|p| p.anchor.sheet == d.sheet) {
            let drawing = Drawing {
                bounds: bounds(picture.anchor),
                content: DrawingContent::Picture {
                    bytes: picture.bytes.clone(), crop: picture.crop, rotation: picture.rotation,
                },
            };
            if include(drawing.paint_bounds()) {
                if let Some(link) = picture.link.as_ref().filter(|_| picture.bytes.is_empty()) {
                    links.push((drawings.len(), link.clone()));
                }
                drawings.push(drawing);
            }
        }
        for chart in d.wb.charts().iter().filter(|c| c.anchor.sheet == d.sheet) {
            let [x, y, w, h] = bounds(chart.anchor);
            let (w, h) = (w.min(8000.0), h.min(8000.0));
            let bounds = [x, y, w, h];
            if include(bounds) {
                let data = chart.data(&d.wb, 1_000_000);
                let title = chart.title.as_ref().map(|t| officina_grid::charts::Chart::text(&d.wb, t));
                let measure = |text: &str, size| {
                    let style = pergola::TextStyle { family: pergola::theme::font::SANS.into(), size, weight: pergola::theme::Weight::Regular, color: Color::TRANSPARENT };
                    pergola::text::measure_chars(text, &style)
                };
                let prims = officina_draw::chart::layout(chart, &data, title.as_deref(), w as f32, h as f32, &Default::default(), &measure);
                drawings.push(Drawing { bounds, content: DrawingContent::Chart(prims) });
            }
        }
        for diagram in d.wb.diagrams().iter().filter(|dg| dg.anchor.sheet == d.sheet) {
            let [x, y, w, h] = bounds(diagram.anchor);
            let (w, h) = (w.min(8000.0), h.min(8000.0));
            let bounds = [x, y, w, h];
            if include(bounds) {
                drawings.push(Drawing {
                    bounds,
                    content: DrawingContent::Diagram {
                        bytes: diagram.data.bytes_arc(),
                        page_index: diagram.data.page_index(),
                    },
                });
            }
        }
        let body = area.map(|[r0, c0, r1, c1]| [r0 - top, c0 - left, r1 - top, c1 - left]);
        let [_, _, bottom, right] = area.unwrap_or([0, 0, bottom.max(object_rows), right.max(object_cols)]);
        let bottom = repeat_rows.map_or(bottom, |b| bottom.max(b.1));
        let right = repeat_cols.map_or(right, |b| right.max(b.1));
        let (rows, cols) = (bottom - top, right - left);
        if u64::from(rows.max(1)) * u64::from(cols.max(1)) > MAX_CELLS {
            return Err(format!("the print area has more than {MAX_CELLS} cells"));
        }
        let col_px = (left..right).map(|i| cs.offset(i + 1) - cs.offset(i)).collect::<Vec<_>>();
        let row_px = (top..bottom).map(|i| rs.offset(i + 1) - rs.offset(i)).collect::<Vec<_>>();
        let merges = all_merges.iter()
            .filter(|m| (top..bottom).contains(&m.r0) && (left..right).contains(&m.c0))
            .map(|m| [m.r0 - top, m.c0 - left, m.r1.min(bottom - 1) - top, m.c1.min(right - 1) - left])
            .collect::<Vec<_>>();
        let titles = |band: Option<(u32, u32)>, start: u32, end: u32, offset: u32| {
            let (a, b) = band.unwrap_or((start, end));
            (a.saturating_sub(offset), b.saturating_sub(offset))
        };
        let title_rows = titles(repeat_rows, sh.freeze_from.0, sh.freeze.0, top);
        let title_cols = titles(repeat_cols, sh.freeze_from.1, sh.freeze.1, left);
        (top, left, rows, cols, sh.name.clone(), col_px, row_px, title_rows, title_cols,
            repeat_rows.is_some(), repeat_cols.is_some(), body, merges, drawings, links, object_rows, object_cols)
    };
    let src = SheetSource::new(doc.clone());
    let mut cells = Vec::with_capacity((rows * cols) as usize);
    let (mut last_r, mut last_c) = (object_rows, object_cols);
    let mut across = Vec::new();
    let mut comments = Comments::new();
    let mut icons = std::collections::HashMap::new();
    let mut comment_bytes = 0usize;
    let d = doc.borrow();
    let sheet = d.sheet;
    for r in 0..rows {
        for c in 0..cols {
            let v = src.cell(top + r, left + c);
            // A run, as the grid draws it: the empty cells after this one
            // that centre across too.
            if v.as_ref().is_some_and(|v| v.align == CellAlign::Across && !v.text.is_empty() && !v.text.contains(['\r', '\n'])
                && !v.wrap && !v.shrink_to_fit && v.rotation == 0 && v.icon.is_none()) {
                let mut b = c;
                while b + 1 < cols && b - c < pergola::widgets::grid_view::SPILL_COLS && src.merge_at(top + r, left + b + 1).is_none() && src.cell(top + r, left + b + 1).is_some_and(|w| w.text.is_empty() && w.align == CellAlign::Across) {
                    b += 1;
                }
                if b > c {
                    across.push([r, c, b]);
                    last_c = last_c.max(b + 1);
                }
            }
            let icon = v.as_ref().and_then(|view| view.icon).map(|(kind, color)| {
                let color = srgb(color);
                icons.entry((kind, color)).or_insert_with(|| icon_parts(kind, color)).clone()
            });
            let mut cell = v.filter(|v| !v.text.is_empty() || v.fill.is_some() || v.pattern.is_some()
                || v.gradient.is_some() || v.borders.iter().chain(&v.diagonals).any(Option::is_some)
                || v.bar.is_some() || icon.is_some()).map(cell_of);
            let addr = CellAddr::new(sheet, top + r, left + c);
            let visible = row_px[r as usize] > 0.0 && col_px[c as usize] > 0.0 && !d.wb.hides_value(addr);
            if let Some(cell) = &mut cell {
                cell.icon = icon;
                let font = &d.wb.style(addr).font;
                cell.italic = font.italic;
                cell.underline = font.underline;
                cell.strike = font.strike;
                cell.underline |= visible && !cell.text.is_empty() && d.wb.link_at(addr).is_some();
            }
            if include_comments && visible && in_print_region(body, title_rows, title_cols, explicit_rows, explicit_cols, r, c)
                && d.wb.merge_at(addr).is_none_or(|rect| rect.r0 == addr.row && rect.c0 == addr.col)
            {
                if let Some(note) = d.wb.comment(sheet, addr.row, addr.col) {
                    let comment = comment_of(addr, note);
                    comment_bytes += comment.address.len() + comment.messages.iter().map(|m| m.heading.len() + m.text.len()).sum::<usize>();
                    if comment_bytes > MAX_COMMENT_BYTES { return Err("The printed comments exceed 2 MiB".into()); }
                    comments.insert((r, c), comment);
                    cell.get_or_insert_with(Cell::default);
                }
            }
            if cell.is_some() {
                last_r = last_r.max(r + 1);
                last_c = last_c.max(c + 1);
            }
            cells.push(cell);
        }
    }
    // A merged area whose first cell shows something is printed whole.
    for &[r0, c0, r1, c1] in &merges {
        if cells[(r0 * cols + c0) as usize].is_some() {
            last_r = last_r.max(r1 + 1);
            last_c = last_c.max(c1 + 1);
        }
    }
    let region = PrintRegion {
        body: body.unwrap_or([0, 0, last_r, last_c]),
        explicit_rows,
        explicit_cols,
    };
    if body.is_some() {
        (last_r, last_c) = (rows, cols);
    } else {
        if explicit_rows { last_r = last_r.max(title_rows.1); }
        if explicit_cols { last_c = last_c.max(title_cols.1); }
    }
    let merges = merges.into_iter()
        .filter(|m| m[0] < last_r && m[1] < last_c)
        .map(|m| [m[0], m[1], m[2].min(last_r - 1), m[3].min(last_c - 1)])
        .collect();
    let across: Vec<[u32; 3]> = across.into_iter().filter(|a| a[0] < last_r).collect();
    // Only up to the last cell that shows anything.
    let mut kept = Vec::with_capacity((last_r * last_c) as usize);
    for r in 0..last_r {
        let at = (r * cols) as usize;
        kept.extend(cells[at..at + last_c as usize].iter().cloned());
    }
    Ok(Snapshot { name, drawings, links, comments, cols: col_px[..last_c as usize].to_vec(), rows: row_px[..last_r as usize].to_vec(), cells: kept, merges, across, title_rows: (title_rows.0, title_rows.1.min(last_r)), title_cols: (title_cols.0, title_cols.1.min(last_c)), region })
}

fn in_print_region(body: Option<[u32; 4]>, rows: (u32, u32), cols: (u32, u32), explicit_rows: bool, explicit_cols: bool, r: u32, c: u32) -> bool {
    body.is_none_or(|[r0, c0, r1, c1]| {
        ((r0..r1).contains(&r) || explicit_rows && (rows.0..rows.1).contains(&r))
            && ((c0..c1).contains(&c) || explicit_cols && (cols.0..cols.1).contains(&c))
    })
}

fn comment_of(addr: CellAddr, note: &officina_grid::comments::Comment) -> Comment {
    let address = officina_grid::addr::a1(addr.row, addr.col);
    let messages = if note.thread().is_empty() {
        let heading = note.author.to_string();
        let runs = note.runs().iter().map(|run| {
            let style = run.style;
            (run.start..run.end, officina_pdf::sheet::CommentStyle { bold: style.bold, italic: style.italic, underline: style.underline, strike: style.strike })
        }).collect();
        vec![CommentMessage { heading, text: note.text.clone(), runs }]
    } else {
        note.thread().iter().map(|m| CommentMessage {
            heading: if m.done { format!("{} (resolved)", m.author.name) } else { m.author.name.to_string() },
            text: m.text.clone(), runs: Vec::new(),
        }).collect()
    };
    Comment { address, messages }
}

impl Snapshot {
    pub fn next_link(&self) -> Option<&str> {
        self.links.first().map(|(_, link)| link.as_ref())
    }

    /// Supply a picture explicitly selected for the next unresolved link.
    pub fn supply_link(&mut self, file: std::fs::File) -> Result<(), String> {
        use std::io::Read;
        use officina_grid::charts::{Picture, MAX_PICTURE_BYTES};
        let Some((_, link)) = self.links.first() else { return Err("No linked picture is pending".into()) };
        let mut bytes = Vec::new();
        file.take(MAX_PICTURE_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_PICTURE_BYTES || Picture::extension(&bytes).is_none() {
            return Err("Choose a PNG or JPEG no larger than 16 MiB".into());
        }
        let used = self.drawings.iter().filter_map(|drawing| match &drawing.content {
            DrawingContent::Picture { bytes, .. } => Some(bytes.len()),
            _ => None,
        }).sum::<usize>();
        let placements = self.links.iter().filter(|(_, target)| target == link).count();
        if used + bytes.len() * placements > 64 * 1024 * 1024 {
            return Err("Linked pictures exceed the print picture budget".into());
        }
        let bytes = std::sync::Arc::from(bytes);
        for (i, target) in &self.links {
            if target == link {
                if let DrawingContent::Picture { bytes: image, .. } = &mut self.drawings[*i].content {
                    *image = std::sync::Arc::clone(&bytes);
                }
            }
        }
        let link = std::sync::Arc::clone(link);
        self.links.retain(|(_, target)| *target != link);
        Ok(())
    }
}

/// The snapshot as PDF on paper `w` × `h` points.
pub fn pdf(s: &Snapshot, w: f64, h: f64, title: &str) -> Result<Vec<u8>, String> {
    if s.next_link().is_some() { return Err("Choose the linked pictures before printing".into()); }
    let n = s.cols.len();
    let get = |r: u32, c: u32| s.cells.get(r as usize * n + c as usize).cloned().flatten();
    let sheet = Sheet { name: &s.name, cols: s.cols.clone(), rows: s.rows.clone(), cell: &get, gridlines: true, merges: s.merges.clone(), across: s.across.clone(), title_rows: s.title_rows, title_cols: s.title_cols };
    officina_pdf::sheet::print_with_comments(&sheet, &s.drawings, Some(s.region), &s.comments, &Setup::paper(w, h), title).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snapshot_is_what_the_grid_shows_up_to_the_last_cell() {
        let doc = Rc::new(RefCell::new(Doc::new("Q3")));
        {
            let mut d = doc.borrow_mut();
            d.type_into(0, 0, "Item");
            d.type_into(2, 1, "0.25");
        }
        let s = snapshot(&doc).unwrap();
        assert_eq!((s.rows.len(), s.cols.len()), (3, 2));
        assert_eq!(s.cells[0].as_ref().unwrap().text, "Item");
        let v = s.cells[2 * 2 + 1].as_ref().unwrap();
        assert_eq!((v.text.as_str(), v.numeric, v.align), ("0.25", true, Align::Right));
        assert_eq!(s.cols[0], 64.0);
        let pdf = pdf(&s, 595.0, 842.0, "Q3").unwrap();
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[test]
    fn snapshot_prints_appearance_links_and_only_opted_in_visible_comments() {
        use officina_grid::{comments::Comment as Note, links::Link as CellLink, style::{Style, VAlign as CellVAlign}, Rect};
        let doc = Rc::new(RefCell::new(Doc::new("Report")));
        {
            let mut d = doc.borrow_mut();
            let at = CellAddr::new(0, 2, 1);
            d.wb.set_input(at, "A long cell\nSecond line").unwrap();
            let mut style = Style { wrap: true, rotation: 30, v_align: CellVAlign::Top, ..Default::default() };
            style.font.italic = true;
            d.wb.set_style(&Rect::cell(at), style);
            d.wb.set_links(0, vec![(2, 1, CellLink::new("#B5"))]);
            d.wb.set_comments(0, vec![
                (2, 1, Some(Note::new("Ana", "Printed note"))),
                (3, 1, Some(Note::new("Ana", "Hidden note"))),
                (8, 1, Some(Note::new("Ana", "Outside note"))),
            ]);
            d.wb.define_name(officina_grid::print::AREA, Some(0), "=$B$3:$D$6").unwrap();
            d.wb.sheet_mut(0).hidden = vec![(3, 3)];
        }
        let plain = snapshot(&doc).unwrap();
        let cell = plain.cells[0].as_ref().unwrap();
        assert!(cell.wrap && cell.italic && cell.underline);
        assert_eq!((cell.rotation, cell.valign), (30, VAlign::Top));
        assert!(plain.comments.is_empty());
        let with_notes = snapshot_with_comments(&doc, true).unwrap();
        assert_eq!(with_notes.comments.len(), 1);
        assert_eq!(with_notes.comments[&(0, 0)].messages[0].text.as_ref(), "Printed note");
    }

    #[test]
    fn imported_print_area_limits_the_snapshot() {
        let doc = Rc::new(RefCell::new(Doc::new("Report")));
        {
            let mut d = doc.borrow_mut();
            d.type_into(0, 0, "Outside");
            d.type_into(2, 3, "Inside");
            d.wb.define_name("_xlnm.Print_Area", Some(0), "=$D$3:$E$5").unwrap();
        }
        let s = snapshot(&doc).unwrap();
        assert_eq!((s.rows.len(), s.cols.len()), (3, 2));
        assert_eq!(s.cells[0].as_ref().unwrap().text, "Inside");
        assert_eq!(s.cells.iter().flatten().count(), 1);
    }

    #[test]
    fn pictures_survive_conversion_and_extend_the_used_range() {
        use officina_grid::{charts::{Anchor, Picture}, native};
        use std::sync::Arc;

        let doc = Rc::new(RefCell::new(Doc::new("Proof")));
        let anchor = Anchor { sheet: 0, from: (8, 4, 0.0, 0.0), to: (8, 4, 48.0, 30.0) };
        let bytes: Arc<[u8]> = Arc::from(&b"\x89PNG\r\n\x1a\n"[..]);
        {
            let mut d = doc.borrow_mut();
            d.wb.add_picture(Picture { anchor, bytes: bytes.clone(), link: Some("https://example.invalid/plot.png".into()), crop: [25_000, 0, 0, 0], rotation: 5_400_000, alt: None }).unwrap();
            let package = officina_convert::xlsx::write(&d.wb, Vec::new()).unwrap();
            let (imported, _) = officina_convert::xlsx::read(&package).unwrap();
            d.wb = native::load(&native::save_to_vec(&imported)).unwrap();
            assert_eq!(d.wb.pictures()[0].anchor, anchor);
            assert_eq!(d.wb.pictures()[0].bytes, bytes);
            assert_eq!(d.wb.pictures()[0].crop, [25_000, 0, 0, 0]);
            assert_eq!(d.wb.pictures()[0].rotation, 5_400_000);
            assert_eq!(d.wb.pictures()[0].link.as_deref(), Some("https://example.invalid/plot.png"));
        }
        let page = snapshot(&doc).unwrap();
        assert!(page.cells.iter().all(Option::is_none));
        assert!(page.next_link().is_none());
        assert_eq!(page.cols.len(), 5);
        assert_eq!(page.drawings[0].bounds[2..], [64.0, 40.0]);
        assert_eq!(page.drawings[0].paint_bounds()[2..], [40.0, 64.0]);

        // Only the part swung above the original anchor enters this area.
        doc.borrow_mut().wb.define_name("_xlnm.Print_Area", Some(0), "=$A$8:$J$8").unwrap();
        assert_eq!(snapshot(&doc).unwrap().drawings.len(), 1);

        doc.borrow_mut().wb.define_name("_xlnm.Print_Area", Some(0), "=$A$1:$B$3").unwrap();
        assert!(snapshot(&doc).unwrap().drawings.is_empty());

        use officina_core::history::Op;
        use officina_grid::ops::GridOp;
        let mut d = doc.borrow_mut();
        d.wb.add_sheet("Other").unwrap();
        let remove = officina_grid::sheetops::delete_sheet_op(&d.wb, 0).unwrap();
        let inverse = GridOp::decode(&remove.encode()).unwrap().apply(&mut d.wb);
        assert!(d.wb.pictures().is_empty());
        GridOp::decode(&inverse.encode()).unwrap().apply(&mut d.wb);
        assert_eq!(d.wb.pictures()[0].anchor, anchor);
        assert_eq!(d.wb.pictures()[0].bytes, bytes);
        assert_eq!(d.wb.pictures()[0].crop, [25_000, 0, 0, 0]);
        assert_eq!(d.wb.pictures()[0].rotation, 5_400_000);
    }

    #[test]
    fn uncached_links_survive_conversion_and_require_a_picked_picture() {
        use officina_grid::{charts::{Anchor, Picture}, native};
        let doc = Rc::new(RefCell::new(Doc::new("Proof")));
        let anchor = Anchor { sheet: 0, from: (0, 0, 0.0, 0.0), to: (4, 4, 0.0, 0.0) };
        let target = "https://example.invalid/linked.png?x=1&y=2";
        {
            let mut d = doc.borrow_mut();
            d.wb.add_picture(Picture { anchor, bytes: [].into(), link: Some(target.into()), crop: [0; 4], rotation: 0, alt: None }).unwrap();
            let package = officina_convert::xlsx::write(&d.wb, Vec::new()).unwrap();
            let (imported, _) = officina_convert::xlsx::read(&package).unwrap();
            d.wb = native::load(&native::save_to_vec(&imported)).unwrap();
        }
        let mut pending = snapshot(&doc).unwrap();
        assert_eq!(pending.next_link(), Some(target));
        assert!(pdf(&pending, 595.0, 842.0, "Proof").is_err());
        let path = std::env::temp_dir().join(format!("sheets-linked-picture-{}", std::process::id()));
        let path = path.with_extension("png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        pending.supply_link(file).unwrap();
        assert!(pending.next_link().is_none());
        assert!(matches!(&pending.drawings[0].content, DrawingContent::Picture { bytes, .. } if !bytes.is_empty()));
        assert_eq!(snapshot(&doc).unwrap().next_link(), Some(target));
    }

    #[test]
    fn a_merged_title_is_printed_whole() {
        use officina_grid::addr::Rect;
        use officina_grid::ops::GridOp;
        let doc = Rc::new(RefCell::new(Doc::new("Q3")));
        {
            let mut d = doc.borrow_mut();
            d.type_into(0, 0, "Quarter");
            d.type_into(2, 1, "5");
            d.run("Merge Cells", vec![GridOp::Merges { sheet: 0, list: vec![Rect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 3 }] }]);
        }
        let s = snapshot(&doc).unwrap();
        // The title reaches D, past the last value (B3).
        assert_eq!((s.rows.len(), s.cols.len()), (3, 4));
        assert_eq!(s.merges, vec![[0, 0, 0, 3]]);
        assert!(pdf(&s, 595.0, 842.0, "Q3").unwrap().starts_with(b"%PDF"));
    }

    #[test]
    fn a_title_centred_across_prints_across_its_run() {
        use officina_grid::addr::Rect;
        use officina_grid::ops::GridOp;
        use officina_grid::style::{HAlign, Style};
        let doc = Rc::new(RefCell::new(Doc::new("Q3")));
        {
            let mut d = doc.borrow_mut();
            d.type_into(0, 0, "Quarter");
            d.type_into(1, 3, "5");
            let r = Rect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 3 };
            let op = GridOp::restyle(&d.wb, r, |st| Style { h_align: HAlign::CenterAcross, ..st.clone() });
            d.run("Center Across Selection", vec![op]);
        }
        let s = snapshot(&doc).unwrap();
        assert_eq!(s.across, vec![[0, 0, 3]]);
        assert!(pdf(&s, 595.0, 842.0, "Q3").unwrap().starts_with(b"%PDF"));
    }

    #[test]
    fn frozen_rows_are_the_print_titles() {
        let doc = Rc::new(RefCell::new(Doc::new("Q3")));
        {
            let mut d = doc.borrow_mut();
            for r in 0..5 {
                d.type_into(r, 0, "x");
            }
            d.type_into(0, 1, "y");
            d.run("Freeze Panes", vec![officina_grid::ops::GridOp::Freeze { sheet: 0, rows: 2, cols: 1, from: (0, 0) }]);
        }
        let s = snapshot(&doc).unwrap();
        assert_eq!((s.title_rows, s.title_cols), ((0, 2), (0, 1)));
    }

    #[test]
    fn italic_underline_strike_and_size_reach_the_page() {
        let v = CellView { marks: Emphasis::Italic as u8 | Emphasis::Strike as u8, size: Some(20.0), ..CellView::text("x") };
        let c = cell_of(v);
        assert_eq!((c.italic, c.underline, c.strike, c.size), (true, false, true, Some(20.0)));
    }

    #[test]
    fn colours_go_back_to_srgb() {
        assert_eq!(srgb(Color::from_srgb8(0x12, 0x80, 0xFE)), 0x1280FE);
    }
}
