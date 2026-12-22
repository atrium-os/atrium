//! The vCard reader (vCard 2.1, 3.0 and 4.0, the parts people's address
//! books write), and the worker's session. Everything is bounded: the
//! file ([`MAX_FILE`]), the cards ([`MAX_CARDS`]), a logical line
//! ([`MAX_LINE`]), properties a card ([`MAX_PROPS`]); a card that doesn't
//! fit [`Card::check`] is left out and counted, never cut and kept.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;

use album::card::{Address, Card, Day, Extra, Labeled, MAX_FIELD, MAX_VALUES};

use crate::{Answer, Ask, Note, MAX_CARDS, MAX_FILE, PAGE_BYTES};

/// A logical (unfolded) line, at most.
pub const MAX_LINE: usize = 256 << 10;
/// Properties in one card, at most.
pub const MAX_PROPS: usize = 1024;

/// What was read, and what was left out (what -> times).
#[derive(Debug, Default)]
pub struct Read {
    pub cards: Vec<Card>,
    pub left_out: BTreeMap<&'static str, u32>,
}

impl Read {
    fn note(&mut self, what: &'static str) {
        *self.left_out.entry(what).or_insert(0) += 1;
    }
}

/// One content line: group, name (upper case), parameters, raw value.
struct Line {
    group: String,
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

/// Unfolded logical lines. A line starting with a space or tab continues
/// the one before; vCard 2.1's quoted-printable values ending in `=`
/// continue on the next line too.
fn lines(text: &str) -> impl Iterator<Item = Result<String, &'static str>> + '_ {
    let mut raw = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).peekable();
    std::iter::from_fn(move || {
        let mut line = raw.next()?.to_string();
        // Whether the value is quoted-printable is the head's, read once
        // as the line starts (review C1-L4: never again as it grows).
        let qp = line.split_once(':').is_some_and(|(h, _)| h.to_ascii_uppercase().contains("QUOTED-PRINTABLE"));
        loop {
            let qp_soft = qp && line.ends_with('=');
            match raw.peek() {
                // A soft break comes first: its next line is taken whole.
                Some(n) if qp_soft && !n.is_empty() => {
                    line.push_str(n);
                    raw.next();
                }
                Some(n) if n.starts_with([' ', '\t']) => {
                    line.push_str(&n[1..]);
                    raw.next();
                }
                _ => break,
            }
            if line.len() > MAX_LINE {
                // Skip the rest of this logical line.
                while raw.peek().is_some_and(|n| n.starts_with([' ', '\t'])) {
                    raw.next();
                }
                return Some(Err("a line too long"));
            }
        }
        if line.len() > MAX_LINE {
            return Some(Err("a line too long"));
        }
        Some(Ok(line))
    })
}

/// Split at the first `:` outside a quoted parameter value.
fn parse_line(l: &str) -> Option<Line> {
    let mut quoted = false;
    let mut colon = None;
    for (i, c) in l.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&l[..colon], &l[colon + 1..]);
    let mut parts = split_unquoted(head, ';').into_iter();
    let full = parts.next()?;
    let (group, name) = match full.rsplit_once('.') {
        Some((g, n)) => (g.to_string(), n.to_ascii_uppercase()),
        None => (String::new(), full.to_ascii_uppercase()),
    };
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    let mut params = Vec::new();
    for p in parts.take(32) {
        match p.split_once('=') {
            Some((k, v)) => {
                for v in split_unquoted(v, ',') {
                    params.push((k.trim().to_ascii_uppercase(), v.trim().trim_matches('"').to_string()));
                }
            }
            // vCard 2.1 writes bare types: TEL;HOME;VOICE.
            None => params.push(("TYPE".into(), p.trim().to_string())),
        }
    }
    Some(Line { group, name, params, value: value.to_string() })
}

fn split_unquoted(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if c == sep && !quoted {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
        }
    }
    out.push(&s[start..]);
    out
}

/// Split a value on unescaped `sep` (`;` between components, `,` between
/// values), keeping escapes for [`unescape`].
fn split_value(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if esc {
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == sep {
            out.push(&s[start..i]);
            start = i + 1;
        }
    }
    out.push(&s[start..]);
    out
}

fn unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n' | 'N') => o.push('\n'),
                Some(c) => o.push(c),
                None => {}
            }
        } else {
            o.push(c);
        }
    }
    o
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// vCard 2.1 quoted-printable, soft breaks already joined.
fn quoted_printable(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'=' {
            match (b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
                (Some(h), Some(l)) => {
                    o.push(h << 4 | l);
                    i += 3;
                }
                // A soft break's `=` at the end of a folded piece.
                _ => i += 1,
            }
        } else {
            o.push(b[i]);
            i += 1;
        }
    }
    o
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&b| char::from(b)).collect()
}

impl Line {
    fn param<'a>(&'a self, k: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.params.iter().filter(move |(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    /// The value as text: quoted-printable and charset undone, still
    /// escaped.
    fn raw_text(&self) -> String {
        let qp = self.param("ENCODING").any(|e| e.eq_ignore_ascii_case("QUOTED-PRINTABLE"));
        if !qp {
            return self.value.clone();
        }
        let bytes = quoted_printable(&self.value);
        let latin = self.param("CHARSET").any(|c| {
            let c = c.to_ascii_uppercase();
            c == "ISO-8859-1" || c == "LATIN1" || c == "WINDOWS-1252"
        });
        if latin {
            latin1(&bytes)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    /// The first TYPE that names a kind of value, as a label.
    fn label(&self) -> String {
        for t in self.param("TYPE") {
            let t = t.to_ascii_lowercase();
            let l = match t.as_str() {
                "pref" | "internet" | "voice" | "x400" | "msg" | "text" | "uri" => continue,
                "cell" | "mobile" | "iphone" => "mobile",
                "home" | "work" | "fax" | "pager" | "main" | "other" | "school" => &t,
                _ if t.starts_with("x-") => continue,
                _ => continue,
            };
            return l.to_string();
        }
        String::new()
    }
}

/// One line of text from a value: controls gone, newlines kept only
/// where `multi`, cut to `max` bytes on a character boundary.
fn clean(s: &str, multi: bool, max: usize) -> String {
    let mut o: String = s
        .chars()
        .filter_map(|c| match c {
            '\n' if multi => Some('\n'),
            '\n' | '\t' => Some(' '),
            '\r' => None,
            '\u{2028}' | '\u{2029}' => Some(if multi { '\n' } else { ' ' }),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let t = o.trim();
    if t.len() != o.len() {
        o = t.to_string();
    }
    if o.len() > max {
        let mut cut = max;
        while !o.is_char_boundary(cut) {
            cut -= 1;
        }
        o.truncate(cut);
    }
    o
}

fn day(v: &str, no_year: bool) -> Option<Day> {
    // 19901231, 1990-12-31, --1231, --12-31, 1990-12-31T..., 19901231T...
    let v = v.split(['T', 't']).next()?.trim();
    let digits: String = v.chars().filter(char::is_ascii_digit).collect();
    let n = |s: &str| s.parse::<u16>().ok();
    let (year, md) = if v.starts_with("--") {
        (None, digits.as_str())
    } else if digits.len() == 8 {
        (Some(n(&digits[..4])?), &digits[4..])
    } else {
        return None;
    };
    if md.len() != 4 {
        return None;
    }
    let d = Day {
        // Apple writes 1604 for "no year" with X-APPLE-OMIT-YEAR.
        year: year.filter(|_| !no_year),
        month: u8::try_from(n(&md[..2])?).ok()?,
        day: u8::try_from(n(&md[2..])?).ok()?,
    };
    Some(d)
}

/// Apple's labels: `_$!<Mobile>!$_` -> "mobile", other text as written.
fn apple_label(s: &str) -> String {
    let s = s.trim();
    let inner = s.strip_prefix("_$!<").and_then(|s| s.strip_suffix(">!$_")).unwrap_or(s);
    clean(inner, false, album::card::MAX_GROUP).to_lowercase()
}

/// Build one card from its lines.
fn card(props: &[Line], read: &mut Read) -> Option<Card> {
    let mut c = Card::default();
    let labels: BTreeMap<&str, String> = props
        .iter()
        .filter(|p| p.name == "X-ABLABEL" && !p.group.is_empty())
        .map(|p| (p.group.as_str(), apple_label(&unescape(&p.raw_text()))))
        .collect();
    let label_of = |p: &Line| labels.get(p.group.as_str()).cloned().filter(|l| !l.is_empty()).unwrap_or_else(|| p.label());
    let push = |list: &mut Vec<Labeled>, p: &Line, value: String, read: &mut Read| {
        if value.is_empty() {
            return;
        }
        if list.len() >= MAX_VALUES {
            read.note("values past 32 in one field");
            return;
        }
        list.push(Labeled { label: label_of(p), value });
    };
    for p in props {
        let text = p.raw_text();
        let one = |s: &str| clean(&unescape(s), false, MAX_FIELD);
        match p.name.as_str() {
            "BEGIN" | "END" | "VERSION" | "X-ABLABEL" | "PRODID" => {}
            "FN" => c.display = one(&text),
            "N" => {
                let parts = split_value(&text, ';');
                c.family = one(parts.first().copied().unwrap_or(""));
                let given = one(parts.get(1).copied().unwrap_or(""));
                let more = one(parts.get(2).copied().unwrap_or(""));
                c.given = clean(&format!("{given} {more}"), false, MAX_FIELD);
                c.prefix = one(parts.get(3).copied().unwrap_or(""));
                c.suffix = one(parts.get(4).copied().unwrap_or(""));
            }
            "NICKNAME" => {
                for n in split_value(&text, ',') {
                    let n = one(n);
                    if !n.is_empty() && c.nicknames.len() < MAX_VALUES {
                        c.nicknames.push(n);
                    }
                }
            }
            "ORG" => {
                let parts: Vec<String> = split_value(&text, ';').into_iter().map(one).filter(|s| !s.is_empty()).collect();
                c.org = clean(&parts.join(", "), false, MAX_FIELD);
            }
            "TITLE" => c.title = one(&text),
            "EMAIL" => push(&mut c.emails, p, one(&text), read),
            "TEL" => {
                let v = one(&text);
                let v = v.strip_prefix("tel:").map(str::to_string).unwrap_or(v);
                push(&mut c.phones, p, v, read);
            }
            "URL" => push(&mut c.urls, p, one(&text), read),
            "ADR" => {
                let f: Vec<String> = split_value(&text, ';').into_iter().map(|s| clean(&unescape(s), true, MAX_FIELD)).collect();
                let get = |i: usize| f.get(i).cloned().unwrap_or_default();
                let street = [get(0), get(1), get(2)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
                let a = Address {
                    label: label_of(p),
                    street: clean(&street, true, MAX_FIELD),
                    city: clean(&get(3), false, MAX_FIELD),
                    region: clean(&get(4), false, MAX_FIELD),
                    code: clean(&get(5), false, MAX_FIELD),
                    country: clean(&get(6), false, MAX_FIELD),
                };
                if [&a.street, &a.city, &a.region, &a.code, &a.country].iter().any(|s| !s.is_empty()) {
                    if c.addresses.len() < MAX_VALUES {
                        c.addresses.push(a);
                    } else {
                        read.note("values past 32 in one field");
                    }
                }
            }
            "BDAY" | "ANNIVERSARY" | "X-ANNIVERSARY" => {
                let no_year = p.param("X-APPLE-OMIT-YEAR").next().is_some();
                match day(&text, no_year) {
                    Some(d) if p.name == "BDAY" => c.birthday = Some(d),
                    Some(d) => c.anniversary = Some(d),
                    None => read.note("dates not understood"),
                }
            }
            "NOTE" => c.note = clean(&unescape(&text), true, album::card::MAX_NOTE),
            "CATEGORIES" => {
                for g in split_value(&text, ',') {
                    let g = clean(&unescape(g), false, album::card::MAX_GROUP);
                    if !g.is_empty() && !c.groups.contains(&g) && c.groups.len() < MAX_VALUES {
                        c.groups.push(g);
                    }
                }
            }
            "PHOTO" | "LOGO" | "SOUND" | "KEY" => read.note("photos, logos, sounds and keys (not kept yet)"),
            _ => {
                // Kept as it came (still escaped), inert (review L1), when
                // it is a token with a one-line value that fits.
                let params: Vec<(String, String)> = p
                    .params
                    .iter()
                    .filter(|(k, _)| k != "ENCODING" && k != "CHARSET")
                    .map(|(k, v)| (k.clone(), clean(v, false, MAX_FIELD)))
                    .collect();
                // Stored as vCard 4.0 text, still escaped: a 2.1
                // quoted-printable value, decoded above, is escaped again
                // (review C1-L1).
                let qp = p.param("ENCODING").any(|e| e.eq_ignore_ascii_case("QUOTED-PRINTABLE"));
                let text = if qp { text.replace('\\', "\\\\").replace('\n', "\\n").replace(',', "\\,").replace(';', "\\;") } else { text };
                let value = clean(&text, false, MAX_FIELD + 1);
                let x = Extra { name: p.name.clone(), params, value };
                let fits = album::card::extra_name_ok(&x.name)
                    && x.params.len() <= 8
                    && x.params.iter().all(|(k, _)| album::card::extra_name_ok(k))
                    && x.value.len() <= MAX_FIELD
                    && c.extra.len() < MAX_VALUES;
                if fits {
                    c.extra.push(x);
                } else {
                    read.note("other properties too long or too many");
                }
            }
        }
    }
    match c.check() {
        Ok(()) => Some(c),
        Err("the card is too long") => {
            read.note("cards too long");
            None
        }
        Err("the card has no name, organization, email or phone") => {
            read.note("cards with no name, organization, email or phone");
            None
        }
        Err(_) => {
            read.note("cards out of shape");
            None
        }
    }
}

/// Read the cards in `text`.
pub fn read(text: &str) -> Read {
    let mut r = Read::default();
    let mut props: Option<Vec<Line>> = None;
    let mut depth = 0u32;
    for l in lines(text) {
        let l = match l {
            Ok(l) => l,
            Err(what) => {
                r.note(what);
                continue;
            }
        };
        if l.trim().is_empty() {
            continue;
        }
        let Some(line) = parse_line(&l) else {
            if props.is_some() {
                r.note("lines not understood");
            }
            continue;
        };
        let is = |n: &str| line.name == n && line.value.trim().eq_ignore_ascii_case("VCARD");
        if is("BEGIN") {
            depth += 1;
            if depth == 1 {
                props = Some(Vec::new());
            } else {
                // vCard 2.1's AGENT holds a card inside a card: skipped.
                r.note("cards inside cards");
            }
            continue;
        }
        if is("END") {
            if depth == 1 {
                if let Some(p) = props.take() {
                    if r.cards.len() >= MAX_CARDS {
                        r.note("cards past 100,000");
                    } else if let Some(c) = card(&p, &mut r) {
                        r.cards.push(c);
                    }
                }
            }
            depth = depth.saturating_sub(1);
            continue;
        }
        if depth != 1 {
            continue;
        }
        if let Some(p) = props.as_mut() {
            if p.len() < MAX_PROPS {
                p.push(line);
            } else {
                r.note("properties past 1,024 in one card");
            }
        }
    }
    if props.is_some() {
        r.note("a card cut off at the end");
    }
    r
}

/// A session: one file.
#[derive(Default)]
pub struct Decoder {
    cards: Option<Vec<Card>>,
}

impl Decoder {
    /// One call (the worker's handler).
    pub fn call(&mut self, ask: Ask, file: Option<File>) -> Result<Answer, String> {
        match ask {
            Ask::Open => {
                if self.cards.is_some() {
                    return Err("this session already has a file".into());
                }
                let file = file.ok_or("no file came with the call")?;
                let len = file.metadata().map_err(|e| format!("reading the file: {e}"))?.len();
                if len > MAX_FILE {
                    return Err("the file is larger than 64 MiB".into());
                }
                let n = usize::try_from(len).map_err(|_| "the file is too large")?;
                let mut bytes = vec![0; n];
                let mut at = 0;
                while at < n {
                    match file.read_at(&mut bytes[at..], u64::try_from(at).unwrap_or(u64::MAX)) {
                        Ok(0) => break,
                        Ok(k) => at += k,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(format!("reading the file: {e}")),
                    }
                }
                bytes.truncate(at);
                let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
                drop(bytes);
                let r = read(&text);
                let notes = r
                    .left_out
                    .iter()
                    .take(16)
                    .map(|(what, times)| Note { what: (*what).to_string(), times: *times })
                    .collect();
                let cards = u32::try_from(r.cards.len()).map_err(|_| "too many cards")?;
                self.cards = Some(r.cards);
                Ok(Answer::Opened { cards, notes })
            }
            Ask::Page { from } => {
                let all = self.cards.as_ref().ok_or("no file is open")?;
                let from = usize::try_from(from).map_err(|_| "past the cards")?;
                if from > all.len() {
                    return Err("past the cards".into());
                }
                let mut out = b"[".to_vec();
                let mut i = from;
                while i < all.len() {
                    let one = serde_json::to_vec(&all[i]).map_err(|e| e.to_string())?;
                    // One card always fits: 64 KiB of text escapes to well
                    // under PAGE_BYTES.
                    if i > from && out.len() + one.len() + 2 > PAGE_BYTES {
                        break;
                    }
                    if i > from {
                        out.push(b',');
                    }
                    out.extend_from_slice(&one);
                    i += 1;
                }
                out.push(b']');
                let next = if i < all.len() { Some(u32::try_from(i).map_err(|_| "past the cards")?) } else { None };
                Ok(Answer::Page { cards: out, next })
            }
        }
    }
}
