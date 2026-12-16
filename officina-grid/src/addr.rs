//! Cell addresses and A1 notation.

/// Rows a sheet may have (0-based rows `0..MAX_ROWS`). docs/spec/officina.md §8.1.
pub const MAX_ROWS: u32 = (1 << 31) - 1;
/// Columns a sheet may have.
pub const MAX_COLS: u32 = 1 << 20;

/// One cell: 0-based row and column on a sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellAddr {
    pub sheet: u16,
    pub row: u32,
    pub col: u32,
}

impl CellAddr {
    pub fn new(sheet: u16, row: u32, col: u32) -> Self {
        CellAddr { sheet, row, col }
    }
}

/// A rectangle of cells, inclusive bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    pub sheet: u16,
    pub r0: u32,
    pub c0: u32,
    pub r1: u32,
    pub c1: u32,
}

#[inline]
pub(crate) fn checked_span(lo: u32, hi: u32) -> u64 {
    if lo > hi {
        0
    } else {
        (hi as u64 - lo as u64) + 1
    }
}

impl Rect {
    pub fn cell(a: CellAddr) -> Self {
        Rect { sheet: a.sheet, r0: a.row, c0: a.col, r1: a.row, c1: a.col }
    }
    pub fn rows(&self) -> u64 {
        checked_span(self.r0, self.r1)
    }
    pub fn cols(&self) -> u64 {
        checked_span(self.c0, self.c1)
    }
    pub fn cells(&self) -> u64 {
        self.rows().saturating_mul(self.cols())
    }
    pub fn contains(&self, a: CellAddr) -> bool {
        a.sheet == self.sheet && (self.r0..=self.r1).contains(&a.row) && (self.c0..=self.c1).contains(&a.col)
    }
    /// Whether all of `o` is inside this one.
    pub fn contains_rect(&self, o: &Rect) -> bool {
        self.sheet == o.sheet && self.r0 <= o.r0 && o.r1 <= self.r1 && self.c0 <= o.c0 && o.c1 <= self.c1
    }
    pub fn intersects(&self, o: &Rect) -> bool {
        self.sheet == o.sheet && self.r0 <= o.r1 && o.r0 <= self.r1 && self.c0 <= o.c1 && o.c0 <= self.c1
    }
}

/// Column letters for a 0-based column: 0 -> "A", 25 -> "Z", 26 -> "AA".
pub fn col_name(mut c: u32) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

/// The 0-based column for letters (case-insensitive), within [`MAX_COLS`].
#[inline]
pub(crate) fn parse_col_bytes(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 5 {
        return None;
    }
    let mut c: u64 = 0;
    for &b in bytes {
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            _ => return None,
        } as u64;
        c = c * 26 + d + 1;
    }
    let c = c - 1;
    (c < MAX_COLS as u64).then_some(c as u32)
}

/// The 0-based column for letters (case-insensitive), within [`MAX_COLS`].
pub fn parse_col(s: &str) -> Option<u32> {
    parse_col_bytes(s.as_bytes())
}

/// The 0-based row for a 1-based row number in ASCII digits, within [`MAX_ROWS`].
#[inline]
pub(crate) fn parse_row_bytes(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 10 || bytes[0] == b'0' {
        return None;
    }
    let mut n: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (b - b'0') as u64;
    }
    (n >= 1 && n <= MAX_ROWS as u64).then_some((n - 1) as u32)
}

/// The 0-based row for a 1-based row number in text, within [`MAX_ROWS`].
pub fn parse_row(s: &str) -> Option<u32> {
    parse_row_bytes(s.as_bytes())
}

/// "B7" -> (row 6, col 1). No `$` handling (that is the formula lexer's).
pub fn parse_a1(s: &str) -> Option<(u32, u32)> {
    let split = s.find(|ch: char| ch.is_ascii_digit())?;
    Some((parse_row(&s[split..])?, parse_col(&s[..split])?))
}

pub fn a1(row: u32, col: u32) -> String {
    format!("{}{}", col_name(col), row as u64 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns() {
        for (c, n) in [(0, "A"), (25, "Z"), (26, "AA"), (701, "ZZ"), (702, "AAA"), (16383, "XFD")] {
            assert_eq!(col_name(c), n);
            assert_eq!(parse_col(n), Some(c));
        }
        for c in 0..20000 {
            assert_eq!(parse_col(&col_name(c)), Some(c));
        }
        assert_eq!(parse_col(&col_name(MAX_COLS - 1)), Some(MAX_COLS - 1));
        assert_eq!(parse_col(&col_name(MAX_COLS)), None);
        assert_eq!(parse_a1("b7"), Some((6, 1)));
        assert_eq!(parse_a1("A0"), None);
        assert_eq!(parse_a1("A01"), None);
        assert_eq!(parse_row("2147483647"), Some(MAX_ROWS - 1));
        assert_eq!(parse_row("2147483648"), None);
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn inverted_and_extreme_rect_spans_do_not_panic() {
        let inv = Rect { sheet: 0, r0: 10, c0: 5, r1: 3, c1: 2 };
        assert_eq!(inv.rows(), 0);
        assert_eq!(inv.cols(), 0);
        assert_eq!(inv.cells(), 0);

        let huge = Rect { sheet: 0, r0: 0, c0: 0, r1: u32::MAX, c1: u32::MAX };
        assert_eq!(huge.rows(), u32::MAX as u64 + 1);
        assert_eq!(huge.cells(), u64::MAX);

        assert_eq!(parse_col_bytes(b"AAAAAA"), None);
        assert_eq!(parse_col_bytes(b"ZZZZZ"), None);
        assert_eq!(parse_row_bytes(b"01"), None);
        assert_eq!(parse_row_bytes(b"2147483647"), Some(MAX_ROWS - 1));
        assert_eq!(parse_row_bytes(b"2147483648"), None);
        assert_eq!(parse_row_bytes(b"99999999999"), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn checked_span_and_rect_cells_never_panic() {
        let r0: u32 = kani::any();
        let r1: u32 = kani::any();
        let c0: u32 = kani::any();
        let c1: u32 = kani::any();
        let rc = Rect { sheet: 0, r0, c0, r1, c1 };
        let rows = rc.rows();
        let cols = rc.cols();
        let cells = rc.cells();
        if r0 > r1 {
            assert_eq!(rows, 0);
            assert_eq!(cells, 0);
        } else {
            assert!(rows >= 1);
        }
        if c0 > c1 {
            assert_eq!(cols, 0);
            assert_eq!(cells, 0);
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn parse_col_bytes_always_within_max_cols() {
        let bytes: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 3);
        if let Some(c) = parse_col_bytes(&bytes[..len]) {
            assert!((1..=3).contains(&len));
            assert!(c < MAX_COLS);
        }
        assert_eq!(parse_col_bytes(b"AAAAAA"), None);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn parse_row_bytes_always_within_max_rows() {
        let bytes: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 3);
        if let Some(r) = parse_row_bytes(&bytes[..len]) {
            assert!((1..=3).contains(&len));
            assert!(bytes[0] != b'0');
            assert!(r < MAX_ROWS);
        }
        assert_eq!(parse_row_bytes(b"11111111111"), None);
    }
}
