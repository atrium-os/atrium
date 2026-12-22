//! A card as the editor shows it: one `Field (label): value` line each,
//! the note last and running to the end. Typed back, it becomes the card
//! again; a line Contacts can't read is named by its number and nothing
//! is saved. Album checks the result again on every put.

use album::card::{Address, Card, Day, Labeled};

/// The fields, as the editor names them.
pub const FIELDS: &[&str] = &[
    "Name", "Prefix", "Given", "Family", "Suffix", "Nickname", "Organization", "Title", "Email", "Phone", "Link", "Address", "Birthday",
    "Anniversary", "Groups", "Note",
];

fn day(d: &Day) -> String {
    match d.year {
        Some(y) => format!("{y:04}-{:02}-{:02}", d.month, d.day),
        None => format!("{:02}-{:02}", d.month, d.day),
    }
}

/// `YYYY-MM-DD` or `MM-DD`.
pub fn parse_day(v: &str) -> Option<Day> {
    let parts: Vec<&str> = v.trim().split('-').collect();
    let n = |s: &str| s.trim().parse::<u16>().ok();
    let (year, month, d) = match parts.as_slice() {
        [y, m, d] if y.trim().len() == 4 => (Some(n(y)?), n(m)?, n(d)?),
        [m, d] => (None, n(m)?, n(d)?),
        _ => return None,
    };
    Some(Day { year, month: u8::try_from(month).ok()?, day: u8::try_from(d).ok()? })
}

fn labeled(out: &mut String, key: &str, v: &[Labeled]) {
    for l in v {
        if l.label.is_empty() {
            out.push_str(&format!("{key}: {}\n", l.value));
        } else {
            out.push_str(&format!("{key} ({}): {}\n", l.label, l.value));
        }
    }
}

/// The editor's text for `c`. A new card gets the usual fields, empty.
pub fn text(c: &Card) -> String {
    let mut o = String::new();
    let mut one = |k: &str, v: &str, always: bool| {
        if always || !v.is_empty() {
            o.push_str(&format!("{k}: {v}\n"));
        }
    };
    let new = c.id == 0;
    one("Name", &c.display, false);
    one("Prefix", &c.prefix, false);
    one("Given", &c.given, true);
    one("Family", &c.family, true);
    one("Suffix", &c.suffix, false);
    for n in &c.nicknames {
        one("Nickname", n, true);
    }
    one("Organization", &c.org, new);
    one("Title", &c.title, false);
    if new && c.emails.is_empty() {
        o.push_str("Email: \n");
    }
    labeled(&mut o, "Email", &c.emails);
    if new && c.phones.is_empty() {
        o.push_str("Phone (mobile): \n");
    }
    labeled(&mut o, "Phone", &c.phones);
    labeled(&mut o, "Link", &c.urls);
    for a in &c.addresses {
        // A street's lines are kept apart by " / " on the one line.
        let v = format!("{}; {}; {}; {}; {}", a.street.replace('\n', " / "), a.city, a.region, a.code, a.country);
        if a.label.is_empty() {
            o.push_str(&format!("Address: {v}\n"));
        } else {
            o.push_str(&format!("Address ({}): {v}\n", a.label));
        }
    }
    if let Some(d) = &c.birthday {
        o.push_str(&format!("Birthday: {}\n", day(d)));
    }
    if let Some(d) = &c.anniversary {
        o.push_str(&format!("Anniversary: {}\n", day(d)));
    }
    if !c.groups.is_empty() {
        o.push_str(&format!("Groups: {}\n", c.groups.join(", ")));
    }
    o.push_str("Note: ");
    o.push_str(&c.note);
    if !c.note.is_empty() {
        o.push('\n');
    }
    o
}

/// Why a line can't be read: its number (from 1) and what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad {
    pub line: usize,
    pub why: &'static str,
}

/// `base` with the fields of `text` in place of its own (its id, revision
/// and kept unknown properties stay).
pub fn parse(text: &str, base: &Card) -> Result<Card, Bad> {
    let mut c = Card { id: base.id, rev: base.rev, extra: base.extra.clone(), ..Card::default() };
    let mut lines = text.lines().enumerate();
    while let Some((i, raw)) = lines.next() {
        let line = i + 1;
        let l = raw.trim_start();
        if l.trim().is_empty() {
            continue;
        }
        let Some((head, value)) = l.split_once(':') else {
            return Err(Bad { line, why: "a line is “Field: value”" });
        };
        let (key, label) = match head.split_once('(') {
            Some((k, rest)) => {
                let Some(label) = rest.trim_end().strip_suffix(')') else {
                    return Err(Bad { line, why: "a label goes in ( )" });
                };
                (k.trim(), label.trim().to_string())
            }
            None => (head.trim(), String::new()),
        };
        let v = value.trim().to_string();
        let lab = |v: String| Labeled { label: label.clone(), value: v };
        match key.to_ascii_lowercase().as_str() {
            "name" => c.display = v,
            "given" => c.given = v,
            "prefix" => c.prefix = v,
            "suffix" => c.suffix = v,
            "family" => c.family = v,
            "nickname" if !v.is_empty() => c.nicknames.push(v),
            "organization" | "org" => c.org = v,
            "title" => c.title = v,
            "email" if !v.is_empty() => c.emails.push(lab(v)),
            "phone" if !v.is_empty() => c.phones.push(lab(v)),
            "link" if !v.is_empty() => c.urls.push(lab(v)),
            "nickname" | "email" | "phone" | "link" => {}
            "address" => {
                let p: Vec<&str> = v.split(';').map(str::trim).collect();
                if p.len() > 5 {
                    return Err(Bad { line, why: "an address is street; city; region; code; country" });
                }
                let get = |n: usize| p.get(n).map(|s| s.to_string()).unwrap_or_default();
                let a = Address {
                    label: label.clone(),
                    street: get(0).split(" / ").map(str::trim).collect::<Vec<_>>().join("\n"),
                    city: get(1),
                    region: get(2),
                    code: get(3),
                    country: get(4),
                };
                if [&a.street, &a.city, &a.region, &a.code, &a.country].iter().any(|s| !s.is_empty()) {
                    c.addresses.push(a);
                }
            }
            "birthday" | "anniversary" => {
                let d = if v.is_empty() {
                    None
                } else {
                    Some(parse_day(&v).ok_or(Bad { line, why: "a date is YYYY-MM-DD or MM-DD" })?)
                };
                if key.eq_ignore_ascii_case("birthday") {
                    c.birthday = d;
                } else {
                    c.anniversary = d;
                }
            }
            "groups" | "group" => {
                for g in v.split(',').map(str::trim).filter(|g| !g.is_empty()) {
                    if !c.groups.iter().any(|x| x == g) {
                        c.groups.push(g.to_string());
                    }
                }
            }
            "note" => {
                // The note runs to the end, its own line breaks kept.
                let mut note = value.strip_prefix(' ').unwrap_or(value).to_string();
                for (_, more) in lines.by_ref() {
                    note.push('\n');
                    note.push_str(more);
                }
                c.note = note.trim_end().to_string();
            }
            _ => return Err(Bad { line, why: "not a field Contacts knows" }),
        }
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_goes_round_the_editor_unchanged() {
        let c = Card {
            id: 9,
            rev: 3,
            given: "Ada".into(),
            family: "Lovelace".into(),
            display: "Lady Lovelace".into(),
            prefix: "Dr".into(),
            suffix: "Jr".into(),
            nicknames: vec!["Ada".into()],
            org: "Analytical".into(),
            title: "Countess".into(),
            emails: vec![Labeled { label: "work".into(), value: "ada@example.org".into() }],
            phones: vec![Labeled { label: String::new(), value: "+44 1".into() }],
            urls: vec![Labeled { label: "home".into(), value: "https://example.org/".into() }],
            addresses: vec![Address { label: "home".into(), street: "12 St James's\nSquare".into(), city: "London".into(), region: String::new(), code: "SW1Y".into(), country: "UK".into() }],
            birthday: Some(Day { year: Some(1815), month: 12, day: 10 }),
            anniversary: Some(Day { year: None, month: 7, day: 8 }),
            note: "First line: with a colon\n\nThird".into(),
            groups: vec!["Friends".into(), "Math".into()],
            extra: vec![album::card::Extra { name: "X-KEEP".into(), params: vec![], value: "v".into() }],
        };
        assert_eq!(parse(&text(&c), &c).unwrap(), c);
    }

    #[test]
    fn a_new_card_offers_the_usual_fields_and_mistakes_name_their_line() {
        let t = text(&Card::default());
        assert!(t.starts_with("Given: \nFamily: \nOrganization: \nEmail: \nPhone (mobile): \nNote: "), "{t:?}");
        assert_eq!(parse(&t, &Card::default()).unwrap(), Card::default());
        assert_eq!(parse("Given: A\nColour: red\n", &Card::default()), Err(Bad { line: 2, why: "not a field Contacts knows" }));
        assert_eq!(parse("Given: A\nBirthday: 10 Dec\n", &Card::default()).unwrap_err().line, 2);
        assert_eq!(parse("just words", &Card::default()).unwrap_err().line, 1);
    }
}
