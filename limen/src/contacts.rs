//! The `contact-picker` and `contact-field` roles (contacts.md §4, §10,
//! §14): drawn by Contacts for the parent's person and persona. The parent
//! says what it wants; only what the person picks or commits reaches it.
//!
//! - **Picker**: [`ToChild::Pick`] once; [`ToParent::Picked`] with at most
//!   [`MAX_PEOPLE`] people, each a name and at most [`MAX_VALUES`] values
//!   of the asked fields, or [`ToParent::Cancelled`]. Never a photo or a
//!   note: [`Field`] has neither.
//! - **Field**: [`ToChild::Field`] first, then any number of
//!   [`ToChild::Candidates`] (the parent's own history, shown with the
//!   book's) and [`ToChild::Clear`]. The person types in the slot;
//!   suggestions stay in it. The parent gets [`ToParent::Chosen`] only when
//!   a value is committed (Enter, comma, Tab, a click on a suggestion),
//!   [`ToParent::Height`] and [`ToParent::Left`]; nothing else.

use serde::{Deserialize, Serialize};

pub const MAX_PEOPLE: usize = 64;
pub const MAX_VALUES: usize = 8;
/// A name, label or value, at most.
pub const MAX_TEXT: usize = 1024;
pub const MAX_TITLE: usize = 80;
pub const MAX_CANDIDATES: usize = 200;
pub const MAX_LINES: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Field {
    Name,
    Email,
    Phone,
    Address,
}

/// What a field takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Email,
    Phone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Value {
    pub field: Field,
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToChild {
    /// Picker: show the sheet. Sent once, first.
    Pick { fields: Vec<Field>, multiple: bool, title: String },
    /// Field: what it takes. Sent once, first.
    Field { kind: Kind, placeholder: String },
    /// Field: the parent's own suggestions, replacing any before.
    Candidates { list: Vec<Candidate> },
    /// Field: empty what is typed (the parent sent its message).
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToParent {
    Picked { people: Vec<Person> },
    Cancelled,
    /// A value the person committed, with the name it was shown under
    /// (empty for one typed by hand).
    Chosen { name: String, value: String },
    /// Lines the field wants, 1 to [`MAX_LINES`].
    Height { lines: u8 },
    /// Focus left the field: forwards with Tab, back with Shift+Tab.
    Left { back: bool },
}

/// A one-line text: bounded, no controls, no bidi controls.
fn line(s: &str, max: usize) -> bool {
    s.len() <= max && s.chars().all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
}

/// An address may run over lines; nothing else may.
fn value_ok(v: &Value) -> bool {
    let multi = v.field == Field::Address;
    line(&v.label, MAX_TITLE) && !v.value.is_empty() && v.value.len() <= MAX_TEXT
        && v.value.split('\n').all(|l| line(l, MAX_TEXT)) && (multi || !v.value.contains('\n'))
}

impl ToChild {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let m: Self = postcard::from_bytes(b).ok()?;
        let ok = match &m {
            ToChild::Pick { fields, title, .. } => {
                !fields.is_empty() && fields.len() <= 4 && line(title, MAX_TITLE)
                    && fields.iter().enumerate().all(|(i, f)| !fields[..i].contains(f))
            }
            ToChild::Field { placeholder, .. } => line(placeholder, MAX_TITLE),
            ToChild::Candidates { list } => {
                list.len() <= MAX_CANDIDATES && list.iter().all(|c| line(&c.name, MAX_TEXT) && !c.value.is_empty() && line(&c.value, MAX_TEXT))
            }
            ToChild::Clear => true,
        };
        ok.then_some(m)
    }
}

impl ToParent {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let m: Self = postcard::from_bytes(b).ok()?;
        let ok = match &m {
            ToParent::Picked { people } => {
                !people.is_empty() && people.len() <= MAX_PEOPLE
                    && people.iter().all(|p| line(&p.name, MAX_TEXT) && p.values.len() <= MAX_VALUES && p.values.iter().all(value_ok))
            }
            ToParent::Cancelled => true,
            ToParent::Chosen { name, value } => line(name, MAX_TEXT) && !value.is_empty() && line(value, MAX_TEXT),
            ToParent::Height { lines } => (1..=MAX_LINES).contains(lines),
            ToParent::Left { .. } => true,
        };
        ok.then_some(m)
    }

    /// Whether this answer may go to a parent that asked `asked` (the
    /// first [`ToChild`] of the embed): a picker's parent gets only
    /// Picked (of the fields it asked) or Cancelled, a field's parent
    /// only Chosen, Height and Left. limend drops anything else.
    pub fn fits(&self, asked: &ToChild) -> bool {
        match (asked, self) {
            (ToChild::Pick { fields, multiple, .. }, ToParent::Picked { people }) => {
                (*multiple || people.len() == 1) && people.iter().all(|p| p.values.iter().all(|v| fields.contains(&v.field)))
            }
            (ToChild::Pick { .. }, ToParent::Cancelled) => true,
            (ToChild::Field { .. }, ToParent::Chosen { .. } | ToParent::Height { .. } | ToParent::Left { .. }) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(fields: &[Field], multiple: bool) -> ToChild {
        ToChild::Pick { fields: fields.to_vec(), multiple, title: "Add people".into() }
    }

    fn person(field: Field, v: &str) -> Person {
        Person { name: "Ada".into(), values: vec![Value { field, label: "work".into(), value: v.into() }] }
    }

    #[test]
    fn messages_round_trip_and_odd_ones_are_refused() {
        for m in [pick(&[Field::Email], false), ToChild::Clear, ToChild::Field { kind: Kind::Email, placeholder: "To".into() }] {
            assert_eq!(ToChild::decode(&m.encode()), Some(m));
        }
        assert_eq!(ToChild::decode(&pick(&[], false).encode()), None, "nothing asked");
        assert_eq!(ToChild::decode(&pick(&[Field::Email, Field::Email], false).encode()), None, "twice");
        let many = ToChild::Candidates { list: vec![Candidate { name: "a".into(), value: "a@b".into() }; MAX_CANDIDATES + 1] };
        assert_eq!(ToChild::decode(&many.encode()), None);
        let p = ToParent::Picked { people: vec![person(Field::Email, "ada@example.org")] };
        assert_eq!(ToParent::decode(&p.encode()), Some(p));
        for bad in [
            ToParent::Picked { people: vec![] },
            ToParent::Picked { people: vec![person(Field::Email, "a\nb")] },
            ToParent::Picked { people: vec![person(Field::Email, "evil\u{202E}")] },
            ToParent::Picked { people: vec![person(Field::Email, "x"); MAX_PEOPLE + 1] },
            ToParent::Chosen { name: String::new(), value: String::new() },
            ToParent::Height { lines: 0 },
            ToParent::Height { lines: MAX_LINES + 1 },
        ] {
            assert_eq!(ToParent::decode(&bad.encode()), None, "{bad:?}");
        }
        let addr = ToParent::Picked { people: vec![person(Field::Address, "12 St James's\nLondon")] };
        assert!(ToParent::decode(&addr.encode()).is_some(), "an address may run over lines");
    }

    #[test]
    fn a_parent_gets_only_what_its_role_and_request_allow() {
        let p = pick(&[Field::Email], false);
        assert!(ToParent::Picked { people: vec![person(Field::Email, "a@b")] }.fits(&p));
        assert!(!ToParent::Picked { people: vec![person(Field::Phone, "+1")] }.fits(&p), "a field it didn't ask for");
        assert!(!ToParent::Picked { people: vec![person(Field::Email, "a@b"), person(Field::Email, "c@d")] }.fits(&p), "two for one");
        assert!(!ToParent::Chosen { name: "a".into(), value: "a@b".into() }.fits(&p), "a field's answer to a picker");
        let f = ToChild::Field { kind: Kind::Email, placeholder: String::new() };
        assert!(ToParent::Chosen { name: "a".into(), value: "a@b".into() }.fits(&f));
        assert!(!ToParent::Picked { people: vec![person(Field::Email, "a@b")] }.fits(&f), "the book through a field");
        assert!(!ToParent::Cancelled.fits(&f));
    }
}
