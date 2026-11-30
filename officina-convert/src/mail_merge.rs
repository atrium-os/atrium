//! Load mail merge sources from CSV or Sheets workbooks (`.osheet`, `.xlsx`, `.xlsm`, `.ods`, `.xls`).

use officina_grid::Workbook;
use officina_text::mail_merge::{MergeSource, MAX_MERGE_COLS, MAX_MERGE_ROWS};

/// Extracts a mail merge [`MergeSource`] from a loaded [`Workbook`]'s first sheet.
pub fn source_from_workbook(wb: &Workbook, label: &str) -> Result<MergeSource, String> {
    let (rows_used, cols_used) = wb.extent(0);
    if rows_used < 2 || cols_used == 0 {
        return Err("workbook first sheet needs a header row and at least one data row".into());
    }
    let ncols = (cols_used as usize).min(MAX_MERGE_COLS);
    let mut headers = Vec::with_capacity(ncols);
    for c in 0..ncols {
        headers.push(wb.value(0, 0, c as u32).display());
    }
    let nrows = (rows_used as usize).min(MAX_MERGE_ROWS + 1);
    let mut rows = Vec::new();
    for r in 1..nrows {
        let mut row = Vec::with_capacity(ncols);
        let mut any = false;
        for c in 0..ncols {
            let v = wb.value(0, r as u32, c as u32).display();
            if !v.is_empty() {
                any = true;
            }
            row.push(v);
        }
        if any {
            rows.push(row);
        }
    }
    if rows.is_empty() {
        return Err("workbook first sheet has no data rows".into());
    }
    while headers.last().is_some_and(|h| h.trim().is_empty())
        && rows.iter().all(|r| r.get(headers.len() - 1).is_none_or(|v| v.trim().is_empty()))
    {
        headers.pop();
        for r in &mut rows {
            r.truncate(headers.len());
        }
    }
    MergeSource::from_rows(label, headers, rows).map_err(|e| e.to_string())
}

/// Loads a mail merge source from bytes according to extension (`csv`, `tsv`, `osheet`, `xlsx`, `xlsm`, `ods`, `xls`).
/// Spreadsheet formats run through the sandboxed `officina-convert` worker when not already native `.osheet`.
pub fn load_merge_source_bytes(ext: &str, bytes: &[u8], label: &str, password: Option<&str>) -> Result<MergeSource, String> {
    match ext.to_ascii_lowercase().as_str() {
        "csv" | "tsv" | "txt" => MergeSource::from_csv_bytes(bytes, label).map_err(|e| e.to_string()),
        "osheet" => {
            let loaded = officina_grid::native::load(bytes).map_err(|e| e.to_string())?;
            source_from_workbook(&loaded, label)
        }
        kind @ ("xlsx" | "xlsm" | "ods" | "xls") => {
            let (native, _) = crate::launch::convert(kind, bytes, password).map_err(|e| e.to_string())?;
            let loaded = officina_grid::native::load(&native).map_err(|e| e.to_string())?;
            source_from_workbook(&loaded, label)
        }
        other => Err(format!("unsupported mail merge data source .{other}")),
    }
}
