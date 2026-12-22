//! One contact (contacts.md §3): the vCard 4.0 fields people use, and
//! everything else kept as parsed tokens (review L1), never raw lines.
//! Every card is checked against the bounds here before it is stored,
//! whoever sent it: the window, the decoder, a sync.

use serde::{Deserialize, Serialize};

/// A card's identity: random, never reused, never derived from content.
pub type Id = u128;

/// One value with its label ("home", "work", "mobile"; free text).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Labeled {
    #[serde(default)]
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub street: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub country: String,
}

/// A date that may lack its year (vCard `--0415`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Day {
    pub year: Option<u16>,
    pub month: u8,
    pub day: u8,
}

/// A vCard property Atrium doesn't show, as parsed: name, parameters and
/// value, each a checked token. Written back escaped on export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extra {
    pub name: String,
    #[serde(default)]
    pub params: Vec<(String, String)>,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    /// 0 for a new card: the store gives it one.
    #[serde(default)]
    pub id: Id,
    /// Bumped by the store on every change; a put naming an older one is
    /// refused (someone else changed it meanwhile).
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub given: String,
    #[serde(default)]
    pub family: String,
    /// The name as shown, if the person set one ("Dr Priya Rao").
    #[serde(default)]
    pub display: String,
    /// Honorifics before and after the name ("Dr", "Jr"): kept so a
    /// card written back (export, CardDAV) loses nothing (review C1-L3).
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub nicknames: Vec<String>,
    #[serde(default)]
    pub org: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub emails: Vec<Labeled>,
    #[serde(default)]
    pub phones: Vec<Labeled>,
    #[serde(default)]
    pub addresses: Vec<Address>,
    #[serde(default)]
    pub birthday: Option<Day>,
    #[serde(default)]
    pub anniversary: Option<Day>,
    #[serde(default)]
    pub urls: Vec<Labeled>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub extra: Vec<Extra>,
}

/// At most this many bytes of text in one card, all fields together.
pub const MAX_CARD_TEXT: usize = 64 << 10;
/// At most this many values in one list field.
pub const MAX_VALUES: usize = 32;
/// One field's value, except the note.
pub const MAX_FIELD: usize = 1024;
pub const MAX_NOTE: usize = 16 << 10;
pub const MAX_GROUP: usize = 64;
pub const MAX_EXTRA_NAME: usize = 64;

/// Whether `c` may stand in a one-line field: no controls, no line or
/// paragraph separators. Bidi controls are allowed in storage (a name
/// may need them) and removed when shown.
fn line_char(c: char) -> bool {
    !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}')
}

fn line(s: &str, max: usize, what: &'static str) -> Result<(), &'static str> {
    if s.len() > max || !s.chars().all(line_char) {
        return Err(what);
    }
    Ok(())
}

fn list<T>(v: &[T], what: &'static str) -> Result<(), &'static str> {
    if v.len() > MAX_VALUES {
        return Err(what);
    }
    Ok(())
}

impl Day {
    fn check(&self) -> Result<(), &'static str> {
        let days = match self.month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => 29,
            _ => return Err("a date's month"),
        };
        if self.day == 0 || self.day > days || self.year.is_some_and(|y| y > 9999) {
            return Err("a date's day");
        }
        Ok(())
    }
}

/// An extra property's name: a vCard name or `X-` name, letters, digits
/// and `-` only, so it can never close the card or start another line.
pub fn extra_name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= MAX_EXTRA_NAME && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !n.eq_ignore_ascii_case("BEGIN") && !n.eq_ignore_ascii_case("END") && !n.eq_ignore_ascii_case("VERSION")
}

impl Card {
    /// Refuse anything out of bounds or out of shape, saying which.
    pub fn check(&self) -> Result<(), &'static str> {
        for (s, what) in [(&self.given, "the given name"), (&self.family, "the family name"), (&self.display, "the shown name"), (&self.prefix, "the name's prefix"), (&self.suffix, "the name's suffix"), (&self.org, "the organization"), (&self.title, "the title")] {
            line(s, MAX_FIELD, what)?;
        }
        list(&self.nicknames, "too many nicknames")?;
        for n in &self.nicknames {
            line(n, MAX_FIELD, "a nickname")?;
        }
        for (v, what) in [(&self.emails, "emails"), (&self.phones, "phones"), (&self.urls, "links")] {
            list(v, what)?;
            for l in v {
                line(&l.label, MAX_GROUP, what)?;
                line(&l.value, MAX_FIELD, what)?;
                if l.value.is_empty() {
                    return Err(what);
                }
            }
        }
        list(&self.addresses, "too many addresses")?;
        for a in &self.addresses {
            line(&a.label, MAX_GROUP, "an address")?;
            for p in [&a.street, &a.city, &a.region, &a.code, &a.country] {
                // A street may run over lines.
                if p.len() > MAX_FIELD || !p.chars().all(|c| c == '\n' || line_char(c)) {
                    return Err("an address");
                }
            }
        }
        for d in [self.birthday, self.anniversary].into_iter().flatten() {
            d.check()?;
        }
        if self.note.len() > MAX_NOTE || !self.note.chars().all(|c| c == '\n' || c == '\t' || line_char(c)) {
            return Err("the note");
        }
        list(&self.groups, "too many groups")?;
        for g in &self.groups {
            line(g, MAX_GROUP, "a group")?;
            if g.trim().is_empty() {
                return Err("a group");
            }
        }
        list(&self.extra, "too many other properties")?;
        for x in &self.extra {
            if !extra_name_ok(&x.name) || x.params.len() > 8 {
                return Err("another property");
            }
            for (k, v) in &x.params {
                if !extra_name_ok(k) {
                    return Err("another property");
                }
                line(v, MAX_FIELD, "another property")?;
            }
            line(&x.value, MAX_FIELD, "another property")?;
        }
        if self.text_len() > MAX_CARD_TEXT {
            return Err("the card is too long");
        }
        if self.name().is_empty() {
            return Err("the card has no name, organization, email or phone");
        }
        Ok(())
    }

    fn text_len(&self) -> usize {
        let l = |v: &[Labeled]| v.iter().map(|l| l.label.len() + l.value.len()).sum::<usize>();
        self.given.len() + self.family.len() + self.display.len() + self.prefix.len() + self.suffix.len() + self.org.len() + self.title.len() + self.note.len()
            + self.nicknames.iter().map(String::len).sum::<usize>()
            + l(&self.emails) + l(&self.phones) + l(&self.urls)
            + self.addresses.iter().map(|a| a.label.len() + a.street.len() + a.city.len() + a.region.len() + a.code.len() + a.country.len()).sum::<usize>()
            + self.groups.iter().map(String::len).sum::<usize>()
            + self.extra.iter().map(|x| x.name.len() + x.value.len() + x.params.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()).sum::<usize>()
    }

    /// The name to show and sort by: the shown name, else given and
    /// family, else the organization, else the first email or phone.
    pub fn name(&self) -> String {
        if !self.display.trim().is_empty() {
            return self.display.trim().to_string();
        }
        let gf = format!("{} {}", self.given.trim(), self.family.trim());
        let gf = gf.trim();
        if !gf.is_empty() {
            return gf.to_string();
        }
        [&self.org].into_iter().chain(self.emails.iter().map(|e| &e.value)).chain(self.phones.iter().map(|p| &p.value))
            .map(|s| s.trim()).find(|s| !s.is_empty()).unwrap_or("").to_string()
    }

    /// The key the list is sorted by: family name first where there is
    /// one, case folded.
    pub fn sort_key(&self) -> String {
        let k = if !self.family.trim().is_empty() && self.display.trim().is_empty() {
            format!("{} {}", self.family.trim(), self.given.trim())
        } else {
            self.name()
        };
        k.to_lowercase()
    }

    /// Words a search finds this card by (word starts, case folded), and
    /// keys for finding the same person twice (`e:` email, `p:` digits).
    pub fn words(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |s: &str| {
            for w in s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
                let w = w.to_lowercase();
                let mut w: String = w.chars().take(32).collect();
                w.insert_str(0, "w:");
                if !out.contains(&w) {
                    out.push(w);
                }
            }
        };
        for s in [&self.given, &self.family, &self.display, &self.org] {
            add(s);
        }
        for n in &self.nicknames {
            add(n);
        }
        for e in &self.emails {
            add(&e.value);
        }
        let mut keys: Vec<String> = Vec::new();
        for e in &self.emails {
            keys.push(format!("e:{}", e.value.trim().to_lowercase()));
        }
        for p in &self.phones {
            let digits: String = p.value.chars().filter(char::is_ascii_digit).collect();
            // The last 9 digits: the same number with or without its
            // country code.
            if digits.len() >= 6 {
                keys.push(format!("p:{}", &digits[digits.len().saturating_sub(9)..]));
            }
        }
        for k in keys {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priya() -> Card {
        Card { given: "Priya".into(), family: "Rao".into(), emails: vec![Labeled { label: "work".into(), value: "Priya@Example.com".into() }], phones: vec![Labeled { label: String::new(), value: "+91 98450 12345".into() }], ..Card::default() }
    }

    #[test]
    fn a_card_is_named_sorted_and_found_by_word_starts() {
        let c = priya();
        assert_eq!(c.check(), Ok(()));
        assert_eq!(c.name(), "Priya Rao");
        assert_eq!(c.sort_key(), "rao priya");
        let w = c.words();
        for want in ["w:priya", "w:rao", "w:example", "e:priya@example.com", "p:845012345"] {
            assert!(w.iter().any(|x| x == want), "{want} in {w:?}");
        }
        let org = Card { org: "Acme".into(), ..Card::default() };
        assert_eq!(org.name(), "Acme");
    }

    #[test]
    fn out_of_shape_cards_are_refused() {
        let ok = priya();
        let cases: Vec<(Card, &str)> = vec![
            (Card { given: "a\nb".into(), ..ok.clone() }, "the given name"),
            (Card { given: "x".repeat(MAX_FIELD + 1), ..ok.clone() }, "the given name"),
            (Card { emails: vec![Labeled::default(); 1], ..ok.clone() }, "emails"),
            (Card { emails: vec![Labeled { label: String::new(), value: "a@b".into() }; MAX_VALUES + 1], ..ok.clone() }, "emails"),
            (Card { birthday: Some(Day { year: None, month: 2, day: 30 }), ..ok.clone() }, "a date's day"),
            (Card { extra: vec![Extra { name: "END".into(), params: vec![], value: "VCARD".into() }], ..ok.clone() }, "another property"),
            (Card { extra: vec![Extra { name: "X-A".into(), params: vec![], value: "x\r\nEND:VCARD".into() }], ..ok.clone() }, "another property"),
            (Card { note: "x".repeat(MAX_NOTE + 1), ..ok.clone() }, "the note"),
            (Card::default(), "the card has no name, organization, email or phone"),
        ];
        for (c, why) in cases {
            assert_eq!(c.check(), Err(why));
        }
    }
}
