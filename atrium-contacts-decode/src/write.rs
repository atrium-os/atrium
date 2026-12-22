//! vCard 4.0 out (RFC 6350): what Export writes. Every value is escaped,
//! every line folded at 75 bytes; kept unknown properties go back out as
//! they came, since their names are tokens and their values one line
//! (album::card::Card::check), so none of them can end the card or start
//! another property (review L1).

use album::card::{Card, Day, Labeled};

/// Escape a text value: backslash, newline, comma and semicolon.
fn text(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => {}
            ',' => o.push_str("\\,"),
            ';' => o.push_str("\\;"),
            c => o.push(c),
        }
    }
    o
}

/// A parameter value: quoted when it holds `,`, `;` or `:`; characters
/// a quoted value can't hold (`"`, controls) are left out.
fn param(s: &str) -> String {
    let v: String = s.chars().filter(|c| *c != '"' && !c.is_control()).collect();
    if v.contains([',', ';', ':']) {
        format!("\"{v}\"")
    } else {
        v
    }
}

/// Fold one logical line into lines of at most 75 bytes (and CRLF), on
/// character boundaries, continuations starting with a space.
fn fold(out: &mut String, line: &str) {
    let mut rest = line;
    let mut first = true;
    loop {
        let room = if first { 75 } else { 74 };
        if rest.len() <= room {
            if !first {
                out.push(' ');
            }
            out.push_str(rest);
            out.push_str("\r\n");
            return;
        }
        let mut cut = room;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if !first {
            out.push(' ');
        }
        out.push_str(&rest[..cut]);
        out.push_str("\r\n");
        rest = &rest[cut..];
        first = false;
    }
}

fn typed(name: &str, l: &Labeled) -> String {
    if l.label.is_empty() {
        format!("{name}:{}", text(&l.value))
    } else {
        format!("{name};TYPE={}:{}", param(&l.label.to_lowercase()), text(&l.value))
    }
}

fn day(d: &Day) -> String {
    match d.year {
        Some(y) => format!("{y:04}{:02}{:02}", d.month, d.day),
        None => format!("--{:02}{:02}", d.month, d.day),
    }
}

/// One card as vCard 4.0.
pub fn card(c: &Card, out: &mut String) {
    let mut l = |s: String| fold(out, &s);
    l("BEGIN:VCARD".into());
    l("VERSION:4.0".into());
    l(format!("FN:{}", text(&c.name())));
    if !c.given.is_empty() || !c.family.is_empty() || !c.prefix.is_empty() || !c.suffix.is_empty() {
        l(format!("N:{};{};;{};{}", text(&c.family), text(&c.given), text(&c.prefix), text(&c.suffix)));
    }
    if !c.nicknames.is_empty() {
        l(format!("NICKNAME:{}", c.nicknames.iter().map(|n| text(n)).collect::<Vec<_>>().join(",")));
    }
    if !c.org.is_empty() {
        l(format!("ORG:{}", text(&c.org)));
    }
    if !c.title.is_empty() {
        l(format!("TITLE:{}", text(&c.title)));
    }
    for e in &c.emails {
        l(typed("EMAIL", e));
    }
    for p in &c.phones {
        l(typed("TEL", p));
    }
    for u in &c.urls {
        l(typed("URL", u));
    }
    for a in &c.addresses {
        let v = format!(";;{};{};{};{};{}", text(&a.street), text(&a.city), text(&a.region), text(&a.code), text(&a.country));
        if a.label.is_empty() {
            l(format!("ADR:{v}"));
        } else {
            l(format!("ADR;TYPE={}:{v}", param(&a.label.to_lowercase())));
        }
    }
    if let Some(d) = &c.birthday {
        l(format!("BDAY:{}", day(d)));
    }
    if let Some(d) = &c.anniversary {
        l(format!("ANNIVERSARY:{}", day(d)));
    }
    if !c.note.is_empty() {
        l(format!("NOTE:{}", text(&c.note)));
    }
    if !c.groups.is_empty() {
        l(format!("CATEGORIES:{}", c.groups.iter().map(|g| text(g)).collect::<Vec<_>>().join(",")));
    }
    let has_uid = c.extra.iter().any(|x| x.name.eq_ignore_ascii_case("UID"));
    if !has_uid && c.id != 0 {
        let h = format!("{:032x}", c.id);
        l(format!("UID:urn:uuid:{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]));
    }
    for x in &c.extra {
        // Name and parameter names are tokens and the value one line,
        // kept as it was read (still escaped): checked again here so a
        // card that didn't pass check() can't break the file.
        if !album::card::extra_name_ok(&x.name) || x.value.chars().any(|c| c.is_control()) {
            continue;
        }
        let mut s = x.name.to_uppercase();
        for (k, v) in &x.params {
            if album::card::extra_name_ok(k) {
                s.push(';');
                s.push_str(&k.to_uppercase());
                s.push('=');
                s.push_str(&param(v));
            }
        }
        s.push(':');
        s.push_str(&x.value);
        l(s);
    }
    l("END:VCARD".into());
}

/// Cards as one vCard file.
pub fn cards<'a>(all: impl IntoIterator<Item = &'a Card>) -> String {
    let mut out = String::new();
    for c in all {
        card(c, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_escaped_and_lines_folded() {
        let c = Card { given: "A;B".into(), note: "one, two\nthree\\".into(), org: "é".repeat(60), ..Card::default() };
        let s = cards([&c]);
        assert!(s.contains("N:;A\\;B;;;\r\n"));
        assert!(s.contains("NOTE:one\\, two\\nthree\\\\\r\n"));
        for line in s.split("\r\n") {
            assert!(line.len() <= 75, "{line:?}");
        }
        assert!(s.contains("\r\n é"), "an ORG of 120 bytes folds into a continuation");
        assert!(s.starts_with("BEGIN:VCARD\r\nVERSION:4.0\r\n") && s.ends_with("END:VCARD\r\n"));
    }

    #[test]
    fn a_kept_property_cannot_end_the_card() {
        let mut c = Card { given: "A".into(), ..Card::default() };
        c.extra.push(album::card::Extra { name: "END".into(), params: vec![], value: "VCARD".into() });
        c.extra.push(album::card::Extra { name: "X-OK".into(), params: vec![("TYPE".into(), "a\"b;c".into())], value: "v\r\nBEGIN:VCARD".into() });
        c.extra.push(album::card::Extra { name: "X-FINE".into(), params: vec![("TYPE".into(), "a\"b;c".into())], value: "v".into() });
        let s = cards([&c]);
        assert_eq!(s.matches("END:VCARD").count(), 1);
        assert_eq!(s.matches("BEGIN:VCARD").count(), 1);
        assert!(s.contains("X-FINE;TYPE=\"ab;c\":v\r\n"), "{s}");
    }
}
