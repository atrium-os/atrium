//! Persistent AutoCorrect replacement table and typing hook.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use officina_text::ops::{Fragment, TextOp};
use pergola_richtext::Pos;

use crate::doc::Doc;

/// Maximum AutoCorrect file size read from disk (1 MiB).
pub const MAX_AUTOCORRECT_BYTES: u64 = 1 << 20;
/// Maximum number of replacement entries kept.
pub const MAX_AUTOCORRECT_ENTRIES: usize = 5000;
/// Maximum UTF-8 byte length of a single trigger or replacement string.
pub const MAX_ENTRY_LEN: usize = 128;

const DEFAULT_PAIRS: &[(&str, &str)] = &[
    ("teh", "the"),
    ("adn", "and"),
    ("taht", "that"),
    ("hte", "the"),
    ("wtih", "with"),
    ("recieve", "receive"),
    ("seperate", "separate"),
    ("occured", "occurred"),
    ("(c)", "©"),
    ("(r)", "®"),
    ("(tm)", "™"),
    ("-->", "→"),
    ("<--", "←"),
    ("--", "—"),
    ("...", "…"),
];

/// Persistent AutoCorrect configuration + replacement pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoCorrectTable {
    pub enabled: bool,
    pub entries: Vec<(String, String)>,
}

impl Default for AutoCorrectTable {
    fn default() -> Self {
        Self {
            enabled: true,
            entries: DEFAULT_PAIRS.iter().map(|(a, b)| ((*a).to_string(), (*b).to_string())).collect(),
        }
    }
}

fn clean_token(s: &str) -> Option<String> {
    let t = s.trim();
    if !is_valid_token_bytes(t.as_bytes()) || t.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(t.to_string())
}

impl AutoCorrectTable {
    /// Loads the table from `path` (missing file returns defaults).
    pub fn load(path: &Path) -> Self {
        let Ok(f) = fs::File::open(path) else {
            return Self::default();
        };
        let mut buf = String::new();
        if f.take(MAX_AUTOCORRECT_BYTES).read_to_string(&mut buf).is_err() {
            return Self::default();
        }
        Self::parse(&buf)
    }

    pub fn parse(text: &str) -> Self {
        let mut enabled = true;
        let mut entries = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# enabled=") {
                enabled = rest.trim() != "0";
                continue;
            }
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once('\t') {
                if let (Some(from), Some(to)) = (clean_token(k), clean_token(v)) {
                    if !entries.iter().any(|(a, _)| a == &from) {
                        entries.push((from, to));
                        if entries.len() >= MAX_AUTOCORRECT_ENTRIES {
                            break;
                        }
                    }
                }
            }
        }
        if entries.is_empty() && !text.contains("# custom") {
            let mut d = Self::default();
            d.enabled = enabled;
            return d;
        }
        Self { enabled, entries }
    }

    pub fn encode(&self) -> String {
        let mut out = format!("# enabled={}\n# custom\n", if self.enabled { 1 } else { 0 });
        for (k, v) in &self.entries {
            if let (Some(a), Some(b)) = (clean_token(k), clean_token(v)) {
                out.push_str(&a);
                out.push('\t');
                out.push_str(&b);
                out.push('\n');
            }
        }
        out
    }

    /// Saves atomically to `path` via a unique temporary file + rename.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = path.with_file_name(format!(".autocorrect-{}-{stamp}.tmp", std::process::id()));
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let res = f.write_all(self.encode().as_bytes()).and_then(|_| f.sync_all());
        drop(f);
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
            return res;
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Adds or updates a replacement pair. Returns `false` if invalid or full.
    pub fn set(&mut self, from: &str, to: &str) -> bool {
        let (Some(a), Some(b)) = (clean_token(from), clean_token(to)) else {
            return false;
        };
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| *k == a) {
            slot.1 = b;
            return true;
        }
        if !can_insert_autocorrect_entry(self.entries.len(), false) {
            return false;
        }
        self.entries.push((a, b));
        true
    }

    /// Removes the entry with key `from`.
    pub fn remove(&mut self, from: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(k, _)| k != from.trim());
        self.entries.len() != before
    }

    /// Matches a trigger ending at the end of `before` (which excludes the delimiter).
    pub fn match_end(&self, before: &str) -> Option<(usize, &str)> {
        if !self.enabled || before.is_empty() {
            return None;
        }
        // Prefer longer triggers first (e.g. "-->" before "--", "..." before "..").
        let mut best: Option<(usize, &str)> = None;
        for (k, v) in &self.entries {
            if before.ends_with(k.as_str()) {
                let start = before.len() - k.len();
                let is_alpha = k.chars().all(|c| c.is_alphanumeric());
                let boundary_ok = start == 0 || {
                    let prev = before[..start].chars().next_back();
                    match prev {
                        Some(p) if is_alpha => !p.is_alphanumeric() && p != '_',
                        Some(_) => true,
                        None => true,
                    }
                };
                if boundary_ok && best.is_none_or(|(bl, _)| k.len() > bl) {
                    best = Some((k.len(), v.as_str()));
                }
            }
        }
        best
    }
}

/// Applies AutoCorrect right after `delim` (space/punctuation/enter) was typed,
/// as its own undoable step so one Undo restores the pre-AutoCorrect spelling.
pub fn apply_at_caret(doc: &mut Doc, table: &AutoCorrectTable, delim: char) -> Option<(String, String)> {
    if !table.enabled || !is_delimiter(delim) {
        return None;
    }
    let (block, at, end_byte, attr, triggered) = {
        let e = doc.ed.borrow();
        if e.has_selection() {
            return None;
        }
        let b = e.caret.block;
        let at = e.caret.at as usize;
        let p = e.doc.para(b)?;
        let slice = p.text.get(..at)?;
        let before_delim = slice.strip_suffix(delim).unwrap_or(slice);
        let (match_len, rep) = table.match_end(before_delim)?;
        let start = before_delim.len() - match_len;
        let orig = before_delim[start..].to_string();
        let attr = p.attr_at(start as u32);
        (b, start as u32, before_delim.len() as u32, attr, (orig, rep.to_string()))
    };
    let (orig, rep) = triggered;
    let ops = vec![TextOp::Splice {
        block: block as u32,
        at,
        del: end_byte - at,
        ins: Fragment { text: rep.clone(), runs: vec![(0, attr)] },
    }];
    if doc.apply_ops("AutoCorrect", ops, Vec::new(), Vec::new()) {
        let new_caret = at + rep.len() as u32 + delim.len_utf8() as u32;
        let mut e = doc.ed.borrow_mut();
        let clamped = new_caret.min(e.doc.para(block).map_or(0, |p| p.text.len() as u32));
        e.set_caret(Pos::new(block, clamped), false);
        Some((orig, rep))
    } else {
        None
    }
}

pub fn is_delimiter(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']')
}

/// Checks if a typed `hid_usage` / modifier pair in `fresco_client` inserted a delimiter.
pub fn typed_delimiter(hid_usage: u16, modifiers: u8) -> Option<char> {
    if modifiers & 0b1101_1101 != 0 {
        return None;
    }
    let shift = modifiers & 0b0010_0010 != 0;
    match (hid_usage, shift) {
        (0x2C, _) => Some(' '),
        (0x28, _) => Some('\n'),
        (0x2B, _) => Some('\t'),
        (0x37, false) => Some('.'),
        (0x36, false) => Some(','),
        (0x33, false) => Some(';'),
        (0x33, true) => Some(':'),
        (0x1E, true) => Some('!'),
        (0x38, true) => Some('?'),
        (0x27, true) => Some(')'),
        (0x30, false) => Some(']'),
        _ => None,
    }
}

/// Validates a non-empty autocorrect token within [`MAX_ENTRY_LEN`] with no ASCII control bytes.
#[inline]
pub(crate) const fn is_valid_token_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_ENTRY_LEN {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        let byte = b[i];
        if byte < 0x20 || byte == 0x7f {
            return false;
        }
        i += 1;
    }
    true
}

/// Whether setting an autocorrect mapping stays within [`MAX_AUTOCORRECT_ENTRIES`].
#[inline]
pub(crate) const fn can_insert_autocorrect_entry(current: usize, exists: bool) -> bool {
    exists || current < MAX_AUTOCORRECT_ENTRIES
}

/// Whether an autocorrect table file size fits within [`MAX_AUTOCORRECT_BYTES`].
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) const fn is_within_autocorrect_file_cap(len: u64) -> bool {
    len <= MAX_AUTOCORRECT_BYTES
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn token_capacity_and_delimiter_invariants() {
        assert!(is_valid_token_bytes(b"teh"));
        assert!(!is_valid_token_bytes(b""));
        assert!(!is_valid_token_bytes(&[b'a'; MAX_ENTRY_LEN + 1]));
        assert!(!is_valid_token_bytes(b"a\x00b"));
        assert!(!is_valid_token_bytes(b"a\x7fb"));
        assert!(can_insert_autocorrect_entry(MAX_AUTOCORRECT_ENTRIES, true));
        assert!(!can_insert_autocorrect_entry(MAX_AUTOCORRECT_ENTRIES, false));
        assert!(is_within_autocorrect_file_cap(MAX_AUTOCORRECT_BYTES));
        assert!(!is_within_autocorrect_file_cap(MAX_AUTOCORRECT_BYTES + 1));
        let usage_max = if cfg!(miri) { 0x40u16 } else { 0xffu16 };
        for usage in 0..=usage_max {
            for mods in 0..=0xffu8 {
                if let Some(ch) = typed_delimiter(usage, mods) {
                    assert!(is_delimiter(ch));
                }
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn verify_is_valid_token_bytes() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let ok = is_valid_token_bytes(&buf[..len]);
        if len == 0 {
            assert!(!ok);
        }
        if ok {
            let idx: usize = kani::any();
            kani::assume(idx < len);
            assert!(buf[idx] >= 0x20 && buf[idx] != 0x7f);
        }
    }

    #[kani::proof]
    fn verify_autocorrect_capacity_and_file_cap() {
        let current: usize = kani::any();
        let exists: bool = kani::any();
        assert_eq!(can_insert_autocorrect_entry(current, exists), exists || current < MAX_AUTOCORRECT_ENTRIES);
        let file_len: u64 = kani::any();
        assert_eq!(is_within_autocorrect_file_cap(file_len), file_len <= MAX_AUTOCORRECT_BYTES);
    }

    #[kani::proof]
    fn verify_typed_delimiter_implies_is_delimiter() {
        let usage: u16 = kani::any();
        let mods: u8 = kani::any();
        if let Some(ch) = typed_delimiter(usage, mods) {
            assert!(is_delimiter(ch));
        }
    }
}
