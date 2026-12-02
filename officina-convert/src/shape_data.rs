//! Bounded CSV & JSON Shape-Data export and bulk CSV data-link import/refresh
//! for Officina Diagram (`docs/spec/officina-diagram.md` §5.7, §9).
//!
//! Compiles unconditionally — even under `--no-default-features` — with zero
//! XML, JSON, or image parser dependencies so `atrium-diagram` can link
//! `officina-convert` with `default-features = false`.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use officina_diagram::model::{
    CellVal, Diagram, Page, PropType, Shape, ShapeId, ShapeProperty, MAX_FORMULA_BYTES,
    MAX_NAME_BYTES, MAX_PROPS_PER_SHAPE,
};
use officina_diagram::shapesheet;

/// Hard output ceiling for CSV and JSON Shape-Data exports (16 MiB).
pub const MAX_EXPORT_BYTES: usize = 16 << 20;
/// Hard input ceiling for bulk CSV Shape-Data imports (8 MiB).
pub const MAX_CSV_BYTES: usize = 8 << 20;
/// Hard maximum number of data rows accepted by bulk CSV import.
pub const MAX_CSV_ROWS: usize = 50_000;
/// Hard maximum number of columns accepted per CSV row.
pub const MAX_CSV_COLS: usize = 256;

/// Options controlling RFC 4180 CSV Shape-Data export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsvOptions {
    /// When `true` (the default), cells starting with `=`, `+`, `-`, `@`,
    /// `\t`, or `\r` are prefixed with `'` to neutralize spreadsheet formula
    /// injection when opened in Excel/Sheets/Calc.
    pub neutralize_formulas: bool,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self { neutralize_formulas: true }
    }
}

/// Summary statistics returned by [`import_shape_data_csv`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShapeDataImportStats {
    pub rows_read: usize,
    pub shapes_matched: usize,
    pub properties_updated: usize,
    pub properties_inserted: usize,
    pub unmatched_rows: usize,
    pub pages_recalculated: usize,
}

// ── CSV Export ───────────────────────────────────────────────────────────────

/// Exports an RFC 4180 CSV Shape-Data report across all foreground pages with
/// default formula-injection neutralization enabled (`CsvOptions::default()`).
///
/// Columns: `Page`, `ShapeID`, `ShapeName`, `Label`, `Layer`, followed by the
/// deterministic sorted union of all `ShapeProperty` columns across foreground
/// pages. Bounded to [`MAX_EXPORT_BYTES`].
pub fn export_shape_data_csv(doc: &Diagram) -> String {
    export_shape_data_csv_with(doc, CsvOptions::default())
}

/// Exports an RFC 4180 CSV Shape-Data report across all foreground pages using
/// caller-specified [`CsvOptions`]. Bounded to [`MAX_EXPORT_BYTES`].
pub fn export_shape_data_csv_with(doc: &Diagram, opts: CsvOptions) -> String {
    let fg_pages: Vec<&Page> = doc.pages.iter().filter(|p| !p.is_background).collect();

    // Deterministic sorted union of all ShapeProperty keys on foreground pages.
    let mut prop_keys_set: BTreeSet<String> = BTreeSet::new();
    for page in &fg_pages {
        for shape in &page.shapes {
            for prop in &shape.properties {
                let key = prop_column_key(prop);
                if !key.is_empty() {
                    prop_keys_set.insert(key.to_string());
                }
            }
        }
    }
    let prop_keys: Vec<String> = prop_keys_set.into_iter().collect();

    let mut out = String::new();
    let mut row_buf = String::new();

    // Header row.
    for (idx, fixed) in ["Page", "ShapeID", "ShapeName", "Label", "Layer"].iter().enumerate() {
        if idx > 0 {
            row_buf.push(',');
        }
        push_csv_cell(&mut row_buf, fixed, opts.neutralize_formulas, MAX_EXPORT_BYTES);
    }
    let mut col_buf = String::new();
    for key in &prop_keys {
        col_buf.clear();
        col_buf.push(',');
        if is_reserved_header(key) {
            let disambig = format!("Prop.{key}");
            push_csv_cell(&mut col_buf, &disambig, opts.neutralize_formulas, MAX_EXPORT_BYTES);
        } else {
            push_csv_cell(&mut col_buf, key, opts.neutralize_formulas, MAX_EXPORT_BYTES);
        }
        if row_buf.len().saturating_add(col_buf.len()).saturating_add(2) > MAX_EXPORT_BYTES {
            break;
        }
        row_buf.push_str(&col_buf);
    }
    if row_buf.len().saturating_add(2) <= MAX_EXPORT_BYTES {
        row_buf.push_str("\r\n");
    }
    if row_buf.len() > MAX_EXPORT_BYTES {
        truncate_utf8_in_place(&mut row_buf, MAX_EXPORT_BYTES);
        return row_buf;
    }
    out.push_str(&row_buf);

    // Data rows across foreground pages, sorted by ShapeId within each page.
    for page in &fg_pages {
        let layer_names: HashMap<u32, &str> = page
            .layers
            .iter()
            .map(|l| (l.id, l.name.as_str()))
            .collect();
        let mut shapes: Vec<&Shape> = page.shapes.iter().collect();
        shapes.sort_by_key(|s| s.id);

        for shape in shapes {
            let remaining = MAX_EXPORT_BYTES.saturating_sub(out.len());
            if remaining < 2 {
                return out;
            }
            row_buf.clear();

            let id_str = shape.id.to_string();
            let label = shape.text.plain_string();
            let layers = format_shape_layers(shape, &layer_names);

            push_csv_cell(&mut row_buf, &page.name, opts.neutralize_formulas, remaining);
            row_buf.push(',');
            push_csv_cell(&mut row_buf, &id_str, opts.neutralize_formulas, remaining);
            row_buf.push(',');
            push_csv_cell(&mut row_buf, &shape.name, opts.neutralize_formulas, remaining);
            row_buf.push(',');
            push_csv_cell(&mut row_buf, &label, opts.neutralize_formulas, remaining);
            row_buf.push(',');
            push_csv_cell(&mut row_buf, &layers, opts.neutralize_formulas, remaining);

            for key in &prop_keys {
                if row_buf.len() >= remaining {
                    break;
                }
                row_buf.push(',');
                if let Some(prop) = shape
                    .properties
                    .iter()
                    .find(|p| prop_column_key(p) == key.as_str())
                {
                    push_csv_cell(&mut row_buf, &prop.value, opts.neutralize_formulas, remaining);
                }
            }
            if row_buf.len().saturating_add(2) > remaining {
                return out;
            }
            row_buf.push_str("\r\n");
            out.push_str(&row_buf);
        }
    }

    out
}

fn prop_column_key(prop: &ShapeProperty) -> &str {
    let n = prop.name.trim();
    if !n.is_empty() {
        n
    } else {
        prop.label.trim()
    }
}

fn is_reserved_header(col: &str) -> bool {
    matches!(
        col.trim().to_ascii_lowercase().as_str(),
        "page" | "shapeid" | "shape_id" | "id" | "shapename" | "shape_name" | "name" | "label" | "layer"
    )
}

fn needs_formula_neutralization(val: &str) -> bool {
    val.starts_with(['=', '+', '-', '@', '\t', '\r'])
}

fn push_csv_cell(out: &mut String, raw: &str, neutralize_formulas: bool, limit: usize) {
    let neutralize = neutralize_formulas && needs_formula_neutralization(raw);
    let needs_quotes = raw.bytes().any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'));

    if !needs_quotes {
        if neutralize {
            push_str_capped(out, "'", limit);
        }
        push_str_capped(out, raw, limit);
        return;
    }

    push_str_capped(out, "\"", limit);
    if neutralize {
        push_str_capped(out, "'", limit);
    }
    for ch in raw.chars() {
        if out.len() >= limit {
            break;
        }
        if ch == '"' {
            push_str_capped(out, "\"\"", limit);
        } else {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            push_str_capped(out, s, limit);
        }
    }
    push_str_capped(out, "\"", limit);
}

fn push_str_capped(out: &mut String, s: &str, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let avail = limit - out.len();
    if s.len() <= avail {
        out.push_str(s);
    } else {
        let mut end = avail;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

fn format_shape_layers(shape: &Shape, layer_names: &HashMap<u32, &str>) -> String {
    let mut names = Vec::with_capacity(shape.layer_members.len());
    for &lid in &shape.layer_members {
        if let Some(&name) = layer_names.get(&lid) {
            if !name.is_empty() {
                names.push(name.to_string());
                continue;
            }
        }
        names.push(lid.to_string());
    }
    names.join("; ")
}

// ── JSON Export ──────────────────────────────────────────────────────────────

/// Exports a deterministic, RFC 8259 JSON Shape-Data report across all
/// foreground pages with typed `ShapeProperty` records.
///
/// Zero external JSON serializer dependency (compiles cleanly under
/// `--no-default-features`). Strictly bounded to [`MAX_EXPORT_BYTES`] while
/// always emitting syntactically valid, closed JSON.
pub fn export_shape_data_json(doc: &Diagram) -> String {
    // Reserve enough bytes to close open arrays/objects plus `"truncated":true}`.
    const CLOSE_RESERVE: usize = 64;

    let mut out = String::new();
    out.push_str("{\"title\":");
    push_json_string_capped(&mut out, &doc.title, MAX_EXPORT_BYTES.saturating_sub(CLOSE_RESERVE));
    out.push_str(",\"pages\":[");

    let fg_pages: Vec<&Page> = doc.pages.iter().filter(|p| !p.is_background).collect();
    let mut truncated = false;
    let mut page_buf = String::new();
    let mut shape_buf = String::new();

    for (p_idx, page) in fg_pages.iter().enumerate() {
        let layer_names: HashMap<u32, &str> = page
            .layers
            .iter()
            .map(|l| (l.id, l.name.as_str()))
            .collect();

        page_buf.clear();
        if p_idx > 0 {
            page_buf.push(',');
        }
        let _ = write!(page_buf, "{{\"id\":{},\"name\":", page.id);
        push_json_string_capped(&mut page_buf, &page.name, MAX_EXPORT_BYTES);
        page_buf.push_str(",\"shapes\":[");

        // Ensure we have budget to open AND close this page object.
        if out.len().saturating_add(page_buf.len()).saturating_add(CLOSE_RESERVE) > MAX_EXPORT_BYTES {
            truncated = true;
            break;
        }
        out.push_str(&page_buf);

        let mut shapes: Vec<&Shape> = page.shapes.iter().collect();
        shapes.sort_by_key(|s| s.id);

        for (s_idx, shape) in shapes.iter().enumerate() {
            let max_shape_len = MAX_EXPORT_BYTES
                .saturating_sub(out.len())
                .saturating_sub(CLOSE_RESERVE);
            if max_shape_len < 2 {
                truncated = true;
                break;
            }
            shape_buf.clear();
            if s_idx > 0 {
                shape_buf.push(',');
            }
            if !write_shape_json(&mut shape_buf, shape, &layer_names, max_shape_len) {
                truncated = true;
                break;
            }
            if out.len().saturating_add(shape_buf.len()).saturating_add(CLOSE_RESERVE) > MAX_EXPORT_BYTES {
                truncated = true;
                break;
            }
            out.push_str(&shape_buf);
        }

        out.push_str("]}");
        if truncated {
            break;
        }
    }

    out.push_str(if truncated {
        "],\"truncated\":true}"
    } else {
        "],\"truncated\":false}"
    });
    out
}

fn write_shape_json(
    buf: &mut String,
    shape: &Shape,
    layer_names: &HashMap<u32, &str>,
    limit: usize,
) -> bool {
    let _ = write!(buf, "{{\"id\":{},\"name\":", shape.id);
    if !push_json_string_checked(buf, &shape.name, limit) {
        return false;
    }
    if !push_checked(buf, ",\"label\":", limit) {
        return false;
    }
    let label = shape.text.plain_string();
    if !push_json_string_checked(buf, &label, limit) {
        return false;
    }
    if !push_checked(buf, ",\"layers\":[", limit) {
        return false;
    }
    for (i, &lid) in shape.layer_members.iter().enumerate() {
        if i > 0 && !push_checked(buf, ",", limit) {
            return false;
        }
        let lname = layer_names
            .get(&lid)
            .copied()
            .filter(|n| !n.is_empty());
        match lname {
            Some(name) => {
                if !push_json_string_checked(buf, name, limit) {
                    return false;
                }
            }
            None => {
                let s = lid.to_string();
                if !push_json_string_checked(buf, &s, limit) {
                    return false;
                }
            }
        }
    }
    if !push_checked(buf, "],\"properties\":[", limit) {
        return false;
    }

    let mut props: Vec<&ShapeProperty> = shape.properties.iter().collect();
    props.sort_by(|a, b| {
        (&a.sort_key, &a.name, &a.label).cmp(&(&b.sort_key, &b.name, &b.label))
    });

    for (i, prop) in props.iter().enumerate() {
        if i > 0 && !push_checked(buf, ",", limit) {
            return false;
        }
        if !push_checked(buf, "{\"name\":", limit)
            || !push_json_string_checked(buf, &prop.name, limit)
            || !push_checked(buf, ",\"label\":", limit)
            || !push_json_string_checked(buf, &prop.label, limit)
            || !push_checked(buf, ",\"type\":", limit)
            || !push_json_string_checked(buf, prop_type_str(prop.prop_type), limit)
            || !push_checked(buf, ",\"value\":", limit)
            || !push_json_string_checked(buf, &prop.value, limit)
            || !push_checked(buf, ",\"format\":", limit)
            || !push_json_string_checked(buf, &prop.format, limit)
            || !push_checked(buf, ",\"prompt\":", limit)
            || !push_json_string_checked(buf, &prop.prompt, limit)
            || !push_checked(buf, ",\"invisible\":", limit)
            || !push_checked(buf, if prop.invisible { "true" } else { "false" }, limit)
        {
            return false;
        }
        match prop.prop_type {
            PropType::Number | PropType::Currency | PropType::Duration => {
                if let Ok(n) = prop.value.trim().parse::<f64>() {
                    if n.is_finite() {
                        let norm = if n == 0.0 { 0.0 } else { n };
                        let num_str = format!(",\"numeric\":{norm}");
                        if !push_checked(buf, &num_str, limit) {
                            return false;
                        }
                    }
                }
            }
            PropType::Boolean => {
                if let Some(b) = parse_bool_str(&prop.value) {
                    if !push_checked(buf, if b { ",\"boolean\":true" } else { ",\"boolean\":false" }, limit) {
                        return false;
                    }
                }
            }
            _ => {}
        }
        if !push_checked(buf, "}", limit) {
            return false;
        }
    }

    push_checked(buf, "]}", limit)
}

fn prop_type_str(t: PropType) -> &'static str {
    match t {
        PropType::String => "string",
        PropType::FixedList => "fixed_list",
        PropType::Number => "number",
        PropType::Boolean => "boolean",
        PropType::VariableList => "variable_list",
        PropType::Date => "date",
        PropType::Duration => "duration",
        PropType::Currency => "currency",
    }
}

fn parse_bool_str(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn push_checked(buf: &mut String, s: &str, limit: usize) -> bool {
    if buf.len().saturating_add(s.len()) > limit {
        return false;
    }
    buf.push_str(s);
    true
}

fn push_json_string_checked(buf: &mut String, s: &str, limit: usize) -> bool {
    if !push_checked(buf, "\"", limit) {
        return false;
    }
    for ch in s.chars() {
        let ok = match ch {
            '"' => push_checked(buf, "\\\"", limit),
            '\\' => push_checked(buf, "\\\\", limit),
            '\x08' => push_checked(buf, "\\b", limit),
            '\x0C' => push_checked(buf, "\\f", limit),
            '\n' => push_checked(buf, "\\n", limit),
            '\r' => push_checked(buf, "\\r", limit),
            '\t' => push_checked(buf, "\\t", limit),
            c if (c as u32) < 0x20 => {
                let esc = format!("\\u{:04x}", c as u32);
                push_checked(buf, &esc, limit)
            }
            c => {
                let mut enc = [0u8; 4];
                push_checked(buf, c.encode_utf8(&mut enc), limit)
            }
        };
        if !ok {
            return false;
        }
    }
    push_checked(buf, "\"", limit)
}

fn push_json_string_capped(buf: &mut String, s: &str, limit: usize) {
    let start = buf.len();
    if !push_json_string_checked(buf, s, limit) {
        buf.truncate(start);
        // Fallback to empty string if even truncated string couldn't fit.
        if buf.len().saturating_add(2) <= limit {
            buf.push_str("\"\"");
        }
    }
}

// ── Bulk Shape-Data CSV Import / Refresh ─────────────────────────────────────

/// Bulk-imports and refreshes Shape Data (`ShapeProperty`) from an RFC 4180
/// CSV payload, then triggers `officina_diagram::shapesheet::recalc_page` on
/// every modified page so live `<fld>` fields and Data Graphics (`DataBar`,
/// `IconSet`, `TextCallout`, `ColorByValue`) refresh immediately.
///
/// Strictly bounded:
/// - Input size `<= MAX_CSV_BYTES` (8 MiB), valid UTF-8
/// - Data rows `<= MAX_CSV_ROWS` (50,000), columns `<= MAX_CSV_COLS` (256)
/// - Header names `<= MAX_NAME_BYTES` (1,024 B), cell values `<= MAX_FORMULA_BYTES` (4,096 B)
/// - Strict RFC 4180 quoting (unclosed quotes and stray quotes are rejected).
pub fn import_shape_data_csv(
    doc: &mut Diagram,
    csv_bytes: &[u8],
) -> Result<ShapeDataImportStats, String> {
    if csv_bytes.len() > MAX_CSV_BYTES {
        return Err(format!(
            "CSV payload exceeds MAX_CSV_BYTES ({} > {})",
            csv_bytes.len(),
            MAX_CSV_BYTES
        ));
    }
    let text = std::str::from_utf8(csv_bytes)
        .map_err(|e| format!("CSV is not valid UTF-8: {e}"))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut parser = CsvParser::new(text);
    let Some(header_row) = parser.next_row(MAX_NAME_BYTES)? else {
        return Err("CSV has no header row".into());
    };
    if header_row.is_empty() || header_row.iter().all(|c| c.trim().is_empty()) {
        return Err("CSV header row is empty".into());
    }

    let mut page_col: Option<usize> = None;
    let mut shape_id_col: Option<usize> = None;
    let mut shape_name_col: Option<usize> = None;
    let mut label_col: Option<usize> = None;
    let mut prop_cols: Vec<(usize, String)> = Vec::new();

    for (idx, raw_col) in header_row.iter().enumerate() {
        let trimmed = raw_col.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "page" => {
                if page_col.is_none() {
                    page_col = Some(idx);
                }
            }
            "shapeid" | "shape_id" | "id" => {
                if shape_id_col.is_none() {
                    shape_id_col = Some(idx);
                }
            }
            "shapename" | "shape_name" | "name" => {
                if shape_name_col.is_none() {
                    shape_name_col = Some(idx);
                }
            }
            "label" => {
                if label_col.is_none() {
                    label_col = Some(idx);
                }
            }
            "layer" => {}
            _ => {
                let prop_name = strip_prop_prefix(trimmed);
                if prop_name.is_empty() {
                    continue;
                }
                if prop_name.len() > MAX_NAME_BYTES {
                    return Err(format!(
                        "CSV property column name exceeds MAX_NAME_BYTES ({MAX_NAME_BYTES})"
                    ));
                }
                prop_cols.push((idx, prop_name.to_string()));
            }
        }
    }

    if shape_id_col.is_none() && shape_name_col.is_none() && label_col.is_none() {
        return Err(
            "CSV header must include at least one shape key column (ShapeID, ShapeName, or Label)"
                .into(),
        );
    }

    let mut stats = ShapeDataImportStats::default();
    let mut dirty_pages: BTreeSet<usize> = BTreeSet::new();
    let mut physical_rows: usize = 0;

    while let Some(row) = parser.next_row(MAX_FORMULA_BYTES)? {
        physical_rows += 1;
        if physical_rows > MAX_CSV_ROWS {
            return Err(format!("CSV exceeds MAX_CSV_ROWS ({MAX_CSV_ROWS})"));
        }
        // Ignore blank lines (single empty cell with no commas).
        if row.len() == 1 && row[0].is_empty() {
            continue;
        }
        stats.rows_read += 1;

        let page_key = page_col.and_then(|i| row.get(i)).map(|s| s.trim()).unwrap_or("");
        let shape_id_key = shape_id_col
            .and_then(|i| row.get(i))
            .map(|s| s.trim())
            .unwrap_or("");
        let shape_name_key = shape_name_col
            .and_then(|i| row.get(i))
            .map(|s| s.trim())
            .unwrap_or("");
        let label_key = label_col
            .and_then(|i| row.get(i))
            .map(|s| s.trim())
            .unwrap_or("");

        let matched = find_target_shape(doc, page_key, shape_id_key, shape_name_key, label_key);
        let Some((page_idx, shape_id)) = matched else {
            stats.unmatched_rows += 1;
            continue;
        };

        let Some(page) = doc.pages.get_mut(page_idx) else {
            stats.unmatched_rows += 1;
            continue;
        };
        let Some(shape) = page.shape_mut(shape_id) else {
            stats.unmatched_rows += 1;
            continue;
        };

        stats.shapes_matched += 1;
        dirty_pages.insert(page_idx);

        for (col_idx, prop_name) in &prop_cols {
            let Some(val) = row.get(*col_idx) else {
                continue;
            };
            apply_property_value(shape, prop_name, val, &mut stats);
        }
    }

    for page_idx in dirty_pages {
        let _ = shapesheet::recalc_page(doc, page_idx);
        stats.pages_recalculated += 1;
    }

    Ok(stats)
}

fn strip_prop_prefix(s: &str) -> &str {
    if s.as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"prop."))
    {
        s.get(5..).unwrap_or(s).trim()
    } else {
        s
    }
}

fn find_target_shape(
    doc: &Diagram,
    page_key: &str,
    shape_id_key: &str,
    shape_name_key: &str,
    label_key: &str,
) -> Option<(usize, ShapeId)> {
    let candidate_pages: Vec<usize> = if !page_key.is_empty() {
        let p_idx = resolve_page_index(doc, page_key)?;
        vec![p_idx]
    } else {
        doc.pages
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.is_background)
            .map(|(i, _)| i)
            .collect()
    };

    // 1. Exact `(Page, ShapeID)` lookup.
    if let Ok(sid) = shape_id_key.parse::<ShapeId>() {
        for &p_idx in &candidate_pages {
            if doc.pages[p_idx].shape(sid).is_some() {
                return Some((p_idx, sid));
            }
        }
    }

    // 2. `ShapeName` lookup (exact, then ASCII case-insensitive).
    if !shape_name_key.is_empty() {
        for &p_idx in &candidate_pages {
            if let Some(s) = doc.pages[p_idx].shapes.iter().find(|s| s.name == shape_name_key) {
                return Some((p_idx, s.id));
            }
        }
        for &p_idx in &candidate_pages {
            if let Some(s) = doc.pages[p_idx]
                .shapes
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(shape_name_key))
            {
                return Some((p_idx, s.id));
            }
        }
    }

    // 3. `Label` lookup (trimmed plain text).
    if !label_key.is_empty() {
        for &p_idx in &candidate_pages {
            if let Some(s) = doc.pages[p_idx]
                .shapes
                .iter()
                .find(|s| s.text.plain_string().trim() == label_key)
            {
                return Some((p_idx, s.id));
            }
        }
    }

    None
}

fn resolve_page_index(doc: &Diagram, page_key: &str) -> Option<usize> {
    if let Some(idx) = doc
        .pages
        .iter()
        .position(|p| !p.is_background && p.name == page_key)
    {
        return Some(idx);
    }
    if let Some(idx) = doc
        .pages
        .iter()
        .position(|p| !p.is_background && p.name.eq_ignore_ascii_case(page_key))
    {
        return Some(idx);
    }
    if let Some(idx) = doc.pages.iter().position(|p| p.name == page_key) {
        return Some(idx);
    }
    if let Some(idx) = doc
        .pages
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(page_key))
    {
        return Some(idx);
    }
    if let Ok(pid) = page_key.parse::<u32>() {
        if let Some(idx) = doc.pages.iter().position(|p| p.id == pid) {
            return Some(idx);
        }
    }
    None
}

fn apply_property_value(
    shape: &mut Shape,
    prop_name: &str,
    val: &str,
    stats: &mut ShapeDataImportStats,
) {
    let existing_idx = shape
        .properties
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(prop_name))
        .or_else(|| {
            shape
                .properties
                .iter()
                .position(|p| !p.label.is_empty() && p.label.eq_ignore_ascii_case(prop_name))
        });

    let canonical_name: String;
    if let Some(idx) = existing_idx {
        shape.properties[idx].value = val.to_string();
        canonical_name = shape.properties[idx].name.clone();
        stats.properties_updated += 1;
    } else {
        // Do not insert spurious empty properties from sparse union CSVs.
        if val.is_empty() || shape.properties.len() >= MAX_PROPS_PER_SHAPE {
            return;
        }
        let prop_type = infer_prop_type(val);
        shape.properties.push(ShapeProperty {
            name: prop_name.to_string(),
            label: prop_name.to_string(),
            prop_type,
            value: val.to_string(),
            ..Default::default()
        });
        canonical_name = prop_name.to_string();
        stats.properties_inserted += 1;
    }

    // Keep any explicit `Prop.<name>` cell override in sync so ShapeSheet
    // formulas never observe a stale cached cell value.
    let target_cell = format!("Prop.{canonical_name}");
    let alt_cell = format!("Prop.{prop_name}");
    for (k, cell) in shape.cells.iter_mut() {
        if k.eq_ignore_ascii_case(&target_cell) || k.eq_ignore_ascii_case(&alt_cell) {
            cell.val = match val.trim().parse::<f64>() {
                Ok(n) if n.is_finite() => CellVal::Num(n),
                _ => CellVal::Str(val.to_string()),
            };
        }
    }
}

fn infer_prop_type(val: &str) -> PropType {
    let t = val.trim();
    if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        PropType::Boolean
    } else if let Ok(n) = t.parse::<f64>() {
        if n.is_finite() {
            PropType::Number
        } else {
            PropType::String
        }
    } else {
        PropType::String
    }
}

// ── Strict Bounded Pure-Rust RFC 4180 CSV Parser ─────────────────────────────

struct CsvParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CsvParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { bytes: input.as_bytes(), pos: 0 }
    }

    fn next_row(&mut self, max_cell_bytes: usize) -> Result<Option<Vec<String>>, String> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }

        let mut row: Vec<String> = Vec::new();
        loop {
            if row.len() >= MAX_CSV_COLS {
                return Err(format!("CSV row exceeds MAX_CSV_COLS ({MAX_CSV_COLS})"));
            }
            let cell = self.parse_field(max_cell_bytes)?;
            row.push(cell);

            if self.pos >= self.bytes.len() {
                break;
            }
            match self.bytes[self.pos] {
                b',' => {
                    self.pos += 1;
                    // Trailing comma at EOF produces a final empty field.
                    if self.pos >= self.bytes.len() {
                        if row.len() >= MAX_CSV_COLS {
                            return Err(format!("CSV row exceeds MAX_CSV_COLS ({MAX_CSV_COLS})"));
                        }
                        row.push(String::new());
                        break;
                    }
                }
                b'\r' => {
                    self.pos += 1;
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                        self.pos += 1;
                    }
                    break;
                }
                b'\n' => {
                    self.pos += 1;
                    break;
                }
                other => {
                    return Err(format!(
                        "unexpected byte 0x{other:02X} after CSV field at offset {}",
                        self.pos
                    ));
                }
            }
        }
        Ok(Some(row))
    }

    fn parse_field(&mut self, max_cell_bytes: usize) -> Result<String, String> {
        if self.pos >= self.bytes.len() {
            return Ok(String::new());
        }
        if self.bytes[self.pos] == b'"' {
            self.parse_quoted_field(max_cell_bytes)
        } else {
            self.parse_unquoted_field(max_cell_bytes)
        }
    }

    fn parse_quoted_field(&mut self, max_cell_bytes: usize) -> Result<String, String> {
        // Consume opening quote.
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'"' {
                    // Escaped double quote `""` -> `"`.
                    if out.len() >= max_cell_bytes {
                        return Err(format!(
                            "CSV cell exceeds byte ceiling ({max_cell_bytes} B)"
                        ));
                    }
                    out.push(b'"');
                    self.pos += 1;
                } else {
                    // Closing quote: next byte must be delimiter, line end, or EOF.
                    if self.pos < self.bytes.len()
                        && !matches!(self.bytes[self.pos], b',' | b'\r' | b'\n')
                    {
                        return Err(format!(
                            "unexpected character after closing quote in CSV at offset {}",
                            self.pos
                        ));
                    }
                    return String::from_utf8(out)
                        .map_err(|e| format!("CSV quoted field UTF-8 error: {e}"));
                }
            } else {
                if out.len() >= max_cell_bytes {
                    return Err(format!(
                        "CSV cell exceeds byte ceiling ({max_cell_bytes} B)"
                    ));
                }
                out.push(b);
                self.pos += 1;
            }
        }
        Err("unclosed quoted field in CSV".into())
    }

    fn parse_unquoted_field(&mut self, max_cell_bytes: usize) -> Result<String, String> {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b',' | b'\r' | b'\n' => break,
                b'"' => {
                    return Err(format!(
                        "unexpected quote inside unquoted CSV field at offset {}",
                        self.pos
                    ));
                }
                _ => {
                    self.pos += 1;
                    if self.pos - start > max_cell_bytes {
                        return Err(format!(
                            "CSV cell exceeds byte ceiling ({max_cell_bytes} B)"
                        ));
                    }
                }
            }
        }
        let slice = &self.bytes[start..self.pos];
        std::str::from_utf8(slice)
            .map(str::to_string)
            .map_err(|e| format!("CSV field UTF-8 error: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::containers::lower_data_graphic;
    use officina_diagram::geom::IDENTITY;
    use officina_diagram::model::{
        Color, DataGraphic, DataGraphicRule, Layer, Page, Shape, ShapeText, TextField, TextRun,
    };
    use officina_text::layout::{Fonts, Glyph};
    use officina_text::model::CharFormat;

    struct DummyFonts;
    impl Fonts for DummyFonts {
        fn shape(&self, text: &str, f: &CharFormat) -> Vec<Glyph> {
            let adv = (officina_text::layout::size_lu(f) * 6 / 10).max(1);
            text.char_indices()
                .map(|(i, _)| Glyph { face: 0, id: 1, adv, dx: 0, dy: 0, cluster: i as u32, fmt: 0 })
                .collect()
        }
        fn metrics(&self, f: &CharFormat) -> (i64, i64, i64) {
            let sz = officina_text::layout::size_lu(f).max(1);
            (sz * 8 / 10, sz * 2 / 10, sz * 12 / 10)
        }
    }

    #[test]
    fn csv_export_neutralizes_formula_injection_and_sorts_columns() {
        let mut doc = Diagram::new();
        doc.pages[0].name = "Main".into();
        doc.pages[0].layers.push(Layer { id: 1, name: "Infra".into(), ..Default::default() });

        let mut s = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        s.name = "Srv-1".into();
        s.text = ShapeText::plain("API \"Core\", Node");
        s.layer_members = vec![1];
        s.properties = vec![
            ShapeProperty { name: "Formula".into(), label: "Formula".into(), value: "=CMD|' /C calc'!A0".into(), ..Default::default() },
            ShapeProperty { name: "Plus".into(), label: "Plus".into(), value: "+1+1".into(), ..Default::default() },
            ShapeProperty { name: "Minus".into(), label: "Minus".into(), value: "-2+3".into(), ..Default::default() },
            ShapeProperty { name: "At".into(), label: "At".into(), value: "@SUM(1,2)".into(), ..Default::default() },
            ShapeProperty { name: "Tab".into(), label: "Tab".into(), value: "\t=1".into(), ..Default::default() },
            ShapeProperty { name: "Cr".into(), label: "Cr".into(), value: "\r=1".into(), ..Default::default() },
        ];
        doc.pages[0].add_shape(s);

        // Background page must be excluded from CSV/JSON reports.
        let mut bg = Page::new(2, "BG");
        bg.is_background = true;
        bg.add_shape(Shape::new_rect(99, 0.0, 0.0, 1.0, 1.0));
        doc.pages.push(bg);

        let csv = export_shape_data_csv(&doc);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "Page,ShapeID,ShapeName,Label,Layer,At,Cr,Formula,Minus,Plus,Tab");
        assert!(csv.contains("'=CMD|' /C calc'!A0"));
        assert!(csv.contains("'+1+1"));
        assert!(csv.contains("'-2+3"));
        assert!(csv.contains("\"'@SUM(1,2)\""));
        assert!(csv.contains("'\t=1"));
        assert!(csv.contains("\"'\r=1\""));
        assert!(csv.contains("\"API \"\"Core\"\", Node\""));
        assert!(!csv.contains(",99,"));

        let raw_csv = export_shape_data_csv_with(&doc, CsvOptions { neutralize_formulas: false });
        assert!(raw_csv.contains(",=CMD|' /C calc'!A0,"));
        assert!(!raw_csv.contains("'=CMD"));
    }

    #[test]
    fn json_export_escapes_controls_and_types_properties() {
        let mut doc = Diagram::new();
        doc.title = "Ops \"Q4\"\nReport\\1".into();
        let mut s = Shape::new_rect(5, 0.0, 0.0, 2.0, 1.0);
        s.text = ShapeText::plain("Line1\tLine2\x07");
        s.properties = vec![
            ShapeProperty { name: "Load".into(), label: "CPU Load".into(), prop_type: PropType::Number, value: "72.5".into(), ..Default::default() },
            ShapeProperty { name: "Active".into(), label: "Active".into(), prop_type: PropType::Boolean, value: "true".into(), ..Default::default() },
        ];
        doc.pages[0].add_shape(s);

        let json = export_shape_data_json(&doc);
        assert!(json.contains("\"title\":\"Ops \\\"Q4\\\"\\nReport\\\\1\""));
        assert!(json.contains("\"label\":\"Line1\\tLine2\\u0007\""));
        assert!(json.contains("\"numeric\":72.5"));
        assert!(json.contains("\"boolean\":true"));
        assert!(json.ends_with("\"truncated\":false}"));
    }

    #[test]
    fn csv_import_updates_props_and_refreshes_fields_and_data_graphics() {
        let mut doc = Diagram::new();
        doc.pages[0].name = "Arch".into();
        let mut s = Shape::new_rect(10, 1.0, 1.0, 3.0, 1.5);
        s.name = "Gateway".into();
        s.properties = vec![
            ShapeProperty { name: "Status".into(), label: "Status".into(), value: "Down".into(), ..Default::default() },
            ShapeProperty { name: "Load".into(), label: "Load".into(), prop_type: PropType::Number, value: "15".into(), ..Default::default() },
        ];
        s.text = ShapeText {
            runs: vec![
                TextRun { text: "GW: ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: String::new(), char_ix: 0, para_ix: 0, field_ix: Some(0) },
            ],
            fields: vec![TextField {
                ix: 0,
                formula: "Prop.Status".into(),
                format: String::new(),
                cached: "Down".into(),
            }],
            ..Default::default()
        };
        s.data_graphic = Some(DataGraphic {
            master_id: None,
            rules: vec![
                DataGraphicRule::ColorByValue {
                    prop: "Status".into(),
                    rules: vec![
                        ("Down".into(), Color::rgb(0xDC, 0x26, 0x26)),
                        ("Healthy".into(), Color::rgb(0x16, 0xA3, 0x4A)),
                    ],
                },
                DataGraphicRule::DataBar {
                    prop: "Load".into(),
                    min: 0.0,
                    max: 100.0,
                    color: Color::rgb(0x25, 0x63, 0xEB),
                },
            ],
        });
        doc.pages[0].add_shape(s);

        let csv = b"Page,ShapeID,Status,Load,Owner\r\nArch,10,Healthy,88,SRE\r\nArch,999,Down,0,Nobody\r\n";
        let st = import_shape_data_csv(&mut doc, csv).unwrap();
        assert_eq!(st.rows_read, 2);
        assert_eq!(st.shapes_matched, 1);
        assert_eq!(st.unmatched_rows, 1);
        assert_eq!(st.properties_updated, 2);
        assert_eq!(st.properties_inserted, 1);
        assert_eq!(st.pages_recalculated, 1);

        let updated = doc.pages[0].shape(10).unwrap();
        assert_eq!(updated.text.fields[0].cached, "Healthy");
        assert_eq!(updated.text.plain_string(), "GW: Healthy");
        assert_eq!(updated.properties.iter().find(|p| p.name == "Owner").unwrap().value, "SRE");
        let dg = lower_data_graphic(&doc, updated, &IDENTITY, &DummyFonts);
        assert_eq!(dg.fill_override, Some(Color::rgb(0x16, 0xA3, 0x4A)));
    }

    #[test]
    fn csv_import_rejects_adversarial_inputs() {
        let mut doc = Diagram::new();
        // Invalid UTF-8.
        assert!(import_shape_data_csv(&mut doc, &[0xFF, 0xFE, 0x00]).is_err());
        // Unclosed quote.
        assert!(import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,\"unclosed").is_err());
        // Stray character after closing quote.
        assert!(import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,\"ok\"junk\n").is_err());
        // Huge cell (> MAX_FORMULA_BYTES).
        let mut huge = b"ShapeID,Status\n1,".to_vec();
        huge.resize(huge.len() + MAX_FORMULA_BYTES + 10, b'A');
        assert!(import_shape_data_csv(&mut doc, &huge).is_err());
        // Too many columns (> MAX_CSV_COLS).
        let cols = (0..=MAX_CSV_COLS).map(|i| format!("C{i}")).collect::<Vec<_>>().join(",");
        assert!(import_shape_data_csv(&mut doc, cols.as_bytes()).is_err());
        // Blank-line flood (> MAX_CSV_ROWS empty lines).
        let mut blanks = String::from("ShapeID,Status\n");
        blanks.push_str(&"\n".repeat(MAX_CSV_ROWS + 2));
        assert!(import_shape_data_csv(&mut doc, blanks.as_bytes()).is_err());
    }

    #[test]
    fn csv_import_handles_multibyte_utf8_headers_without_panic() {
        let mut doc = Diagram::new();
        doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0));
        // Multi-byte UTF-8 headers where byte index 5 falls inside a codepoint (`ééé`, `日本語`).
        let csv = "ShapeID,ééé,日本語,Prop.Status\n1,val1,値2,Active\n";
        let st = import_shape_data_csv(&mut doc, csv.as_bytes()).unwrap();
        assert_eq!(st.shapes_matched, 1);
        assert_eq!(st.properties_inserted, 3);
        let s = doc.pages[0].shape(1).unwrap();
        assert_eq!(s.properties.iter().find(|p| p.name == "ééé").unwrap().value, "val1");
        assert_eq!(s.properties.iter().find(|p| p.name == "日本語").unwrap().value, "値2");
        assert_eq!(s.properties.iter().find(|p| p.name == "Status").unwrap().value, "Active");
    }
}
