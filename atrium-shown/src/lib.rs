//! Text from files (a picture's name, a song's tags) is attacker text: a
//! download names itself (photos.md PH-L2, music.md MT-L1). One rule for
//! all of it, so the places that show it can't drift apart.
#![forbid(unsafe_code)]

/// The most bytes of a name shown.
pub const MAX_NAME: usize = 255;

/// `name` as it may be shown, cut to [`MAX_NAME`] bytes.
pub fn shown(name: &str) -> String {
    shown_within(name, MAX_NAME)
}

/// `text` with control, bidirectional, separator and other invisible
/// characters removed, cut on a character boundary to `max` bytes.
pub fn shown_within(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| !hidden(*c)) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// Controls, and the characters that reorder or hide text: bidi embeddings,
/// overrides and isolates, marks, zero-width characters, the BOM.
pub fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}'
            | '\u{feff}' | '\u{00ad}' | '\u{fff9}'..='\u{fffb}' | '\u{e0001}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_bidi_go_and_long_names_are_cut() {
        assert_eq!(shown("beach\u{202e}gpj.exe"), "beachgpj.exe");
        assert_eq!(shown("a\u{0}b\nc\u{2066}d\u{200b}e"), "abcde");
        let long = "é".repeat(200);
        let s = shown(&long);
        assert!(s.len() <= MAX_NAME && s.chars().all(|c| c == 'é'));
        assert_eq!(s.len(), 254);
        // Line and paragraph separators, interlinear annotation, tags.
        assert_eq!(shown("a\u{2028}b\u{2029}c\u{fff9}d\u{e0041}e\u{e007f}"), "abcde");
    }
}
