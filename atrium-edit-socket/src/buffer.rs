//! Editable text buffer.
//!
//! Phase 1 scope: lines as `Vec<String>`, cursor in (line, col) byte
//! coordinates, append/backspace/newline. Cursor movement, undo, and
//! O(1) insert in long lines come later (gap buffer or rope when
//! patterns demand it).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Clamp `col` to `s.len()` and walk back to a valid UTF-8 char boundary.
pub(crate) fn clamp_char_boundary(s: &str, col: usize) -> usize {
    let mut c = col.min(s.len());
    while c > 0 && !s.is_char_boundary(c) {
        c -= 1;
    }
    c
}

/// Overflow-safe horizontal scroll offset keeping `cursor_cell` visible within `visible_cols`.
pub(crate) fn next_scroll_left(cursor_cell: usize, scroll_left: usize, visible_cols: usize) -> usize {
    let cols = visible_cols.max(1);
    if cursor_cell < scroll_left {
        cursor_cell
    } else if cursor_cell >= scroll_left.saturating_add(cols) {
        cursor_cell.saturating_sub(cols - 1)
    } else {
        scroll_left
    }
}

/// Overflow-safe vertical scroll offset keeping `cursor_line` visible within `visible_rows`.
pub(crate) fn next_scroll_top(cursor_line: usize, scroll_top: usize, visible_rows: usize) -> usize {
    let rows = visible_rows.max(1);
    if cursor_line < scroll_top {
        cursor_line
    } else if cursor_line >= scroll_top.saturating_add(rows.saturating_sub(1)) {
        cursor_line.saturating_sub(rows - 1)
    } else {
        scroll_top
    }
}

pub struct Buffer {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col:  usize,
    pub scroll_top:  usize,
    /// The first column shown (chars), for lines wider than the window.
    pub scroll_left: usize,
    pub modified:    bool,
    pub path:        Option<PathBuf>,
    pub status:      String,
}

impl Buffer {
    pub fn empty() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_line: 0,
            cursor_col: 0,
            scroll_top: 0,
            scroll_left: 0,
            modified: false,
            path: None,
            status: String::from("[new buffer]"),
        }
    }

    pub fn open<P: AsRef<Path>>(p: P) -> io::Result<Self> {
        let p = p.as_ref();
        let text = match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
        if lines.is_empty() { lines.push(String::new()); }
        // last "line" after a trailing \n is an empty string we want to keep.
        let n = lines.len();
        Ok(Self {
            lines,
            cursor_line: n - 1,
            cursor_col:  0,
            scroll_top:  0,
            scroll_left: 0,
            modified:    false,
            path:        Some(p.to_path_buf()),
            status:      format!("[loaded {}]", p.display()),
        })
    }

    pub fn save(&mut self) -> io::Result<()> {
        let path = match &self.path {
            Some(p) => p.clone(),
            None => return Err(io::Error::new(io::ErrorKind::Other, "no path")),
        };
        let body = self.lines.join("\n");
        fs::write(&path, body.as_bytes())?;
        self.modified = false;
        self.status = format!("[saved {}]", path.display());
        Ok(())
    }

    pub fn insert_char(&mut self, c: char) {
        let line = &mut self.lines[self.cursor_line];
        self.cursor_col = clamp_char_boundary(line, self.cursor_col);
        line.insert(self.cursor_col, c);
        self.cursor_col += c.len_utf8();
        self.modified = true;
    }

    pub fn newline(&mut self) {
        let line = &mut self.lines[self.cursor_line];
        self.cursor_col = clamp_char_boundary(line, self.cursor_col);
        let rest = line.split_off(self.cursor_col);
        self.lines.insert(self.cursor_line + 1, rest);
        self.cursor_line += 1;
        self.cursor_col = 0;
        self.modified = true;
    }

    pub fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_line];
            let col = clamp_char_boundary(line, self.cursor_col);
            if col == 0 {
                self.cursor_col = 0;
                return;
            }
            // Drop the previous char, byte-correct.
            let mut new_col = col - 1;
            while new_col > 0 && !line.is_char_boundary(new_col) { new_col -= 1; }
            line.drain(new_col..col);
            self.cursor_col = new_col;
            self.modified = true;
        } else if self.cursor_line > 0 {
            // Join with previous line.
            let cur = self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            let prev_len = self.lines[self.cursor_line].len();
            self.lines[self.cursor_line].push_str(&cur);
            self.cursor_col = prev_len;
            self.modified = true;
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            let line = &self.lines[self.cursor_line];
            let col = clamp_char_boundary(line, self.cursor_col);
            if col == 0 {
                self.cursor_col = 0;
                return;
            }
            let mut c = col - 1;
            while c > 0 && !line.is_char_boundary(c) { c -= 1; }
            self.cursor_col = c;
        } else if self.cursor_line > 0 {
            self.cursor_line -= 1;
            self.cursor_col = self.lines[self.cursor_line].len();
        }
    }
    pub fn move_right(&mut self) {
        let line = &self.lines[self.cursor_line];
        let col = clamp_char_boundary(line, self.cursor_col);
        if col < line.len() {
            let mut c = col + 1;
            while c < line.len() && !line.is_char_boundary(c) { c += 1; }
            self.cursor_col = c;
        } else if self.cursor_line + 1 < self.lines.len() {
            self.cursor_line += 1;
            self.cursor_col = 0;
        }
    }
    /// To the start of the line.
    pub fn move_home(&mut self) {
        self.cursor_col = 0;
    }
    /// To the end of the line.
    pub fn move_end(&mut self) {
        self.cursor_col = self.lines[self.cursor_line].len();
    }
    pub fn move_up(&mut self) {
        if self.cursor_line > 0 {
            self.cursor_line -= 1;
            self.cursor_col = clamp_char_boundary(&self.lines[self.cursor_line], self.cursor_col);
        }
    }
    pub fn move_down(&mut self) {
        if self.cursor_line + 1 < self.lines.len() {
            self.cursor_line += 1;
            self.cursor_col = clamp_char_boundary(&self.lines[self.cursor_line], self.cursor_col);
        }
    }

    /// The cursor's column in chars (`cursor_col` is a byte offset).
    pub fn cursor_cell(&self) -> usize {
        let line = &self.lines[self.cursor_line];
        let col = clamp_char_boundary(line, self.cursor_col);
        line[..col].chars().count()
    }

    /// Scroll sideways so the cursor's cell shows inside `visible_cols`.
    pub fn scroll_into_view_x(&mut self, visible_cols: usize) {
        let c = self.cursor_cell();
        self.scroll_left = next_scroll_left(c, self.scroll_left, visible_cols);
    }

    /// Adjust scroll so cursor is visible inside `visible_rows`.
    pub fn scroll_into_view(&mut self, visible_rows: usize) {
        self.scroll_top = next_scroll_top(self.cursor_line, self.scroll_top, visible_rows);
    }
}

#[cfg(test)]
mod tests {
    use super::Buffer;

    /// A line wider than the window scrolls sideways with the cursor,
    /// and back.
    #[test]
    fn a_long_line_scrolls_sideways_with_the_cursor() {
        let mut b = Buffer::empty();
        for c in "é".chars().chain(std::iter::repeat('x').take(99)) {
            b.insert_char(c);
        }
        assert_eq!(b.cursor_cell(), 100, "chars, not bytes");
        b.scroll_into_view_x(40);
        assert_eq!(b.scroll_left, 61, "the cursor's cell is the last shown");
        for _ in 0..100 {
            b.move_left();
        }
        b.scroll_into_view_x(40);
        assert_eq!(b.scroll_left, 0);
    }

    /// End jumps to the end of a long line and scrolls there; Home comes
    /// back to its start and scrolls back.
    #[test]
    fn end_and_home_scroll_with_the_cursor() {
        let mut b = Buffer::empty();
        for c in "é".chars().chain(std::iter::repeat('x').take(99)) {
            b.insert_char(c);
        }
        b.newline();
        b.move_up();
        b.move_home();
        b.scroll_into_view_x(40);
        assert_eq!((b.cursor_line, b.cursor_cell(), b.scroll_left), (0, 0, 0));
        b.move_end();
        b.scroll_into_view_x(40);
        assert_eq!((b.cursor_line, b.cursor_cell(), b.scroll_left), (0, 100, 61), "at the end, its cell the last shown");
        b.move_home();
        b.scroll_into_view_x(40);
        assert_eq!((b.cursor_cell(), b.scroll_left), (0, 0));
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn move_across_multibyte_utf8_and_overflow_safe_scroll() {
        let mut b = Buffer::empty();
        // Line 0: "éx" (3 bytes); Line 1: "abc" (3 bytes), cursor at byte col 1 then move_up.
        b.insert_char('é');
        b.insert_char('x');
        b.newline();
        b.insert_char('a');
        b.insert_char('b');
        b.move_home();
        b.move_right(); // byte offset 1 on ASCII line -> middle of 'é' on line 0!
        b.move_up();
        assert!(b.lines[0].is_char_boundary(b.cursor_col));
        assert_eq!(b.cursor_cell(), 0);
        b.insert_char('z');
        assert_eq!(b.lines[0], "zéx");

        assert_eq!(next_scroll_left(5, usize::MAX, 10), 5);
        assert_eq!(next_scroll_left(usize::MAX, 0, 0), usize::MAX);
        assert_eq!(next_scroll_top(3, usize::MAX, 0), 3);
        assert_eq!(next_scroll_top(usize::MAX, 0, 0), usize::MAX);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_next_scroll_left_bounds() {
        let c: usize = kani::any();
        let left: usize = kani::any();
        let vis: usize = kani::any();
        let next = next_scroll_left(c, left, vis);
        assert!(next <= c || (c >= left && left.saturating_add(vis.max(1)) > c));
    }

    #[kani::proof]
    fn verify_next_scroll_top_bounds() {
        let line: usize = kani::any();
        let top: usize = kani::any();
        let vis: usize = kani::any();
        let next = next_scroll_top(line, top, vis);
        let rows = vis.max(1);
        assert!(next <= line || (line >= top && top.saturating_add(rows.saturating_sub(1)) > line));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_clamp_char_boundary_utf8() {
        let pick: u8 = kani::any();
        let s = match pick & 3 {
            0 => "a",
            1 => "\u{00e9}x",
            2 => "\u{20ac}a",
            _ => "\u{1f600}",
        };
        let col: usize = kani::any();
        let c = clamp_char_boundary(s, col);
        assert!(c <= s.len());
        assert!(s.is_char_boundary(c));
    }
}
