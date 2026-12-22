//! What Contacts draws for other apps (contacts.md §14): the contact picker
//! and the completion field, as models with no window, so the rules about
//! what may leave are tested on their own.
//!
//! - A picked person leaves as a name and only the asked fields' values,
//!   never a photo, note, birthday or anything else of the card
//!   ([`project`]).
//! - The field tells its parent nothing until the person commits a value:
//!   no typing, no suggestion, no count. It completes inline, in its own
//!   line, so its size never changes with what is typed.
//! - Album is asked from the field at most every [`ASK_EVERY`], never
//!   because the parent said something.

use std::time::{Duration, Instant};

use album::card::{Card, Id};
use album::store::Summary;
use album::wire::{Reply, Request};
use limen::contacts::{Candidate, Field, Kind, Person, ToChild, ToParent, Value, MAX_PEOPLE, MAX_TEXT, MAX_TITLE, MAX_VALUES};

/// Album's read-only socket in the provider's jail.
pub const READ_SOCKET: &str = "/atrium/sockets/contacts-read/contacts-read.sock";
/// The field asks Album at most this often.
pub const ASK_EVERY: Duration = Duration::from_millis(100);
/// Book answers to a field's prefix.
pub const FIELD_ANSWERS: u32 = 8;
/// Rows the picker shows for a search.
pub const PICKER_ROWS: u32 = 200;
/// Longest text the field takes.
pub const MAX_TYPED: usize = 320;

/// Text that may leave: no controls, no bidi controls, not empty, not over
/// `max`. Anything else is left out, never mended into another value.
pub fn clean(s: &str, max: usize) -> Option<String> {
    let t = s.trim();
    let ok = !t.is_empty() && t.len() <= max
        && t.chars().all(|c| !c.is_control() && !atrium_chrome::is_bidi_control(c) && !matches!(c, '\u{2028}' | '\u{2029}'));
    ok.then(|| t.to_string())
}

fn address(a: &album::card::Address) -> Option<String> {
    let line = |parts: &[&str]| parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(", ");
    let city = line(&[&a.city, &a.region, &a.code]);
    let text: Vec<String> = [a.street.trim().to_string(), city, a.country.trim().to_string()]
        .into_iter().filter(|l| !l.is_empty()).collect();
    let lines: Option<Vec<String>> = text.iter().map(|l| clean(l, MAX_TEXT)).collect();
    let v = lines?.join("\n");
    (!v.is_empty() && v.len() <= MAX_TEXT).then_some(v)
}

/// `card` as the parent may see it: its name and at most [`MAX_VALUES`]
/// values of `fields`. `None` when it has nothing asked for (a name alone
/// counts only when Name is asked).
pub fn project(card: &Card, fields: &[Field]) -> Option<Person> {
    let name = clean(&card.name(), MAX_TEXT).unwrap_or_default();
    let label = |l: &str| clean(l, MAX_TITLE).unwrap_or_default();
    let mut values = Vec::new();
    for f in fields {
        let mine: Vec<Value> = match f {
            Field::Name => Vec::new(),
            Field::Email => card.emails.iter().filter_map(|e| Some(Value { field: *f, label: label(&e.label), value: clean(&e.value, MAX_TEXT)? })).collect(),
            Field::Phone => card.phones.iter().filter_map(|e| Some(Value { field: *f, label: label(&e.label), value: clean(&e.value, MAX_TEXT)? })).collect(),
            Field::Address => card.addresses.iter().filter_map(|a| Some(Value { field: *f, label: label(&a.label), value: address(a)? })).collect(),
        };
        values.extend(mine);
    }
    values.truncate(MAX_VALUES);
    let named = fields.contains(&Field::Name) && !name.is_empty();
    (named || !values.is_empty()).then_some(Person { name, values })
}

/// What a model asks of the program around it.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Ask Album (on [`READ_SOCKET`]); the answer comes back to `answer`.
    Album(Request),
    /// Tell the parent.
    Emit(ToParent),
    /// Done: the program ends its embed.
    Close,
}

// ── The picker ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct Picker {
    pub fields: Vec<Field>,
    pub multiple: bool,
    pub title: String,
    pub query: String,
    pub rows: Vec<Summary>,
    pub chosen: Vec<Id>,
    /// The row the keyboard is on.
    pub at: usize,
    /// Asked Album for the chosen cards; nothing more is sent.
    pub finishing: bool,
    pub said: Option<String>,
}

impl Picker {
    pub fn open(fields: Vec<Field>, multiple: bool, title: String) -> (Picker, Vec<Effect>) {
        let p = Picker { fields, multiple, title, ..Picker::default() };
        (p, vec![Effect::Album(Request::List { after: None, n: PICKER_ROWS })])
    }

    pub fn search(&mut self, q: &str) -> Vec<Effect> {
        self.query = q.chars().take(MAX_TYPED).collect();
        self.at = 0;
        let t = self.query.trim();
        vec![Effect::Album(if t.is_empty() { Request::List { after: None, n: PICKER_ROWS } } else { Request::Find { text: t.to_string(), n: PICKER_ROWS } })]
    }

    /// The person chose (or unchose) a row; with one person asked, that
    /// is the answer.
    pub fn toggle(&mut self, id: Id) -> Vec<Effect> {
        if self.finishing { return Vec::new() }
        if let Some(i) = self.chosen.iter().position(|c| *c == id) {
            self.chosen.remove(i);
            return Vec::new();
        }
        if !self.multiple {
            self.chosen = vec![id];
            return self.done();
        }
        if self.chosen.len() < MAX_PEOPLE {
            self.chosen.push(id);
        } else {
            self.said = Some(format!("At most {MAX_PEOPLE} people at once."));
        }
        Vec::new()
    }

    pub fn done(&mut self) -> Vec<Effect> {
        if self.finishing || self.chosen.is_empty() { return Vec::new() }
        self.finishing = true;
        vec![Effect::Album(Request::GetMany { ids: self.chosen.clone() })]
    }

    pub fn cancel(&mut self) -> Vec<Effect> {
        if self.finishing { return Vec::new() }
        self.finishing = true;
        vec![Effect::Emit(ToParent::Cancelled), Effect::Close]
    }

    pub fn answer(&mut self, got: Result<Reply, String>) -> Vec<Effect> {
        match got {
            Ok(Reply::Page { rows, .. }) | Ok(Reply::Rows(rows)) if !self.finishing => {
                self.rows = rows;
                self.at = self.at.min(self.rows.len().saturating_sub(1));
                Vec::new()
            }
            Ok(Reply::Cards { cards, .. }) if self.finishing => {
                // In the order chosen; a card deleted meanwhile is left out.
                let people: Vec<Person> = self.chosen.iter()
                    .filter_map(|id| cards.iter().find(|c| c.id == *id))
                    .filter_map(|c| project(c, &self.fields)).collect();
                if people.is_empty() {
                    self.finishing = false;
                    self.chosen.clear();
                    self.said = Some("None of them has what this app asked for.".into());
                    return Vec::new();
                }
                vec![Effect::Emit(ToParent::Picked { people }), Effect::Close]
            }
            Ok(Reply::Failed(e)) => { self.finishing = false; self.said = Some(e.to_string()); Vec::new() }
            Err(e) => { self.finishing = false; self.said = Some(e); Vec::new() }
            Ok(_) => Vec::new(),
        }
    }
}

// ── The field ───────────────────────────────────────────────────────────

/// One suggestion: whose, and the value that would be committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct FieldModel {
    pub kind: Kind,
    pub placeholder: String,
    pub typed: String,
    /// The parent's own history, never echoed back.
    candidates: Vec<Candidate>,
    /// Album's answers for `book_for`.
    book: Vec<Suggestion>,
    book_for: String,
    /// Shown now: matches of `typed`, the book's first.
    pub suggestions: Vec<Suggestion>,
    pub at: usize,
    last_ask: Option<Instant>,
    asking: bool,
}

/// What a key does in the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    Type(String),
    Backspace,
    Up,
    Down,
    /// Enter or a comma.
    Commit,
    Tab { back: bool },
    Escape,
    /// A click on a suggestion.
    Pick(usize),
}

/// Whether text typed by hand can be committed as a value of `kind`: an
/// address with one `@` and a dot after it, or a number of 3 to 20 digits
/// in phone punctuation. Anything else stays in the field (C3c-L3).
pub fn plausible(kind: Kind, t: &str) -> bool {
    match kind {
        Kind::Email => match t.split_once('@') {
            Some((local, domain)) => !local.is_empty() && !domain.contains('@') && !t.contains(char::is_whitespace)
                && domain.split('.').count() >= 2 && domain.split('.').all(|p| !p.is_empty()),
            None => false,
        },
        Kind::Phone => {
            let digits = t.chars().filter(char::is_ascii_digit).count();
            (3..=20).contains(&digits) && t.chars().all(|c| c.is_ascii_digit() || " +-().".contains(c))
        }
    }
}

fn starts(hay: &str, needle: &str) -> bool {
    let n = needle.to_lowercase();
    !n.is_empty() && (hay.to_lowercase().starts_with(&n) || hay.split_whitespace().any(|w| w.to_lowercase().starts_with(&n)))
}

impl FieldModel {
    pub fn new(kind: Kind, placeholder: String) -> FieldModel {
        FieldModel { kind, placeholder, typed: String::new(), candidates: Vec::new(), book: Vec::new(), book_for: String::new(),
                     suggestions: Vec::new(), at: 0, last_ask: None, asking: false }
    }

    /// A message from the parent: suggestions and Clear only.
    pub fn parent(&mut self, m: ToChild) {
        match m {
            ToChild::Candidates { list } => { self.candidates = list; self.refresh() }
            ToChild::Clear => { self.typed.clear(); self.refresh() }
            ToChild::Pick { .. } | ToChild::Field { .. } => {}
        }
    }

    fn refresh(&mut self) {
        let t = self.typed.trim().to_string();
        let mut out: Vec<Suggestion> = Vec::new();
        if !t.is_empty() {
            let book = self.book.iter().filter(|s| self.book_for.len() <= t.len() && (starts(&s.name, &t) || starts(&s.value, &t))).cloned();
            let mine = self.candidates.iter().filter(|c| starts(&c.name, &t) || starts(&c.value, &t))
                .map(|c| Suggestion { name: c.name.clone(), value: c.value.clone() });
            for s in book.chain(mine) {
                if out.len() < FIELD_ANSWERS as usize && !out.iter().any(|o| o.value.eq_ignore_ascii_case(&s.value)) {
                    out.push(s);
                }
            }
        }
        self.suggestions = out;
        self.at = self.at.min(self.suggestions.len().saturating_sub(1));
    }

    fn commit(&mut self, s: Suggestion) -> Vec<Effect> {
        self.typed.clear();
        self.at = 0;
        self.refresh();
        match (clean(&s.name, MAX_TEXT).or(Some(String::new())), clean(&s.value, MAX_TEXT)) {
            (Some(name), Some(value)) => vec![Effect::Emit(ToParent::Chosen { name, value })],
            _ => Vec::new(),
        }
    }

    pub fn press(&mut self, p: Press) -> Vec<Effect> {
        match p {
            Press::Type(s) => {
                for c in s.chars().filter(|c| !c.is_control()) {
                    if c == ',' || c == ';' {
                        let mut out = self.press(Press::Commit);
                        if !out.is_empty() { return std::mem::take(&mut out) }
                        continue;
                    }
                    if self.typed.len() + c.len_utf8() <= MAX_TYPED {
                        self.typed.push(c);
                    }
                }
                self.at = 0;
                self.refresh();
                Vec::new()
            }
            Press::Backspace => { self.typed.pop(); self.refresh(); Vec::new() }
            Press::Up => { self.at = self.at.saturating_sub(1); Vec::new() }
            Press::Down => { if self.at + 1 < self.suggestions.len() { self.at += 1 } Vec::new() }
            Press::Escape => { self.suggestions.clear(); Vec::new() }
            Press::Pick(i) => match self.suggestions.get(i).cloned() { Some(s) => self.commit(s), None => Vec::new() },
            Press::Commit => {
                if let Some(s) = self.suggestions.get(self.at).cloned() {
                    return self.commit(s);
                }
                let t = self.typed.trim().to_string();
                if !plausible(self.kind, &t) { return Vec::new() }
                self.commit(Suggestion { name: String::new(), value: t })
            }
            Press::Tab { back } => {
                // A suggestion or a whole value goes in; half-typed text
                // stays here (it is no recipient) and focus moves on.
                let mut out = if back { Vec::new() } else { self.press(Press::Commit) };
                if out.is_empty() {
                    out.push(Effect::Emit(ToParent::Left { back }));
                }
                out
            }
        }
    }

    /// Called often: asks Album for the typed prefix, at most every
    /// [`ASK_EVERY`] and one ask at a time.
    pub fn tick(&mut self, now: Instant) -> Option<Effect> {
        let t = self.typed.trim();
        if self.asking || t.is_empty() || t == self.book_for || self.last_ask.is_some_and(|l| now.duration_since(l) < ASK_EVERY) {
            return None;
        }
        self.asking = true;
        self.last_ask = Some(now);
        Some(Effect::Album(Request::Find { text: t.to_string(), n: FIELD_ANSWERS }))
    }

    /// Album's answer to the last `tick`, already made into suggestions of
    /// this field's kind by [`suggestions_from`].
    pub fn book(&mut self, asked: &str, found: Vec<Suggestion>) {
        self.asking = false;
        self.book_for = asked.to_string();
        self.book = found;
        self.refresh();
    }
}

/// A field's suggestions from the cards Album found: each email (or
/// phone) with the card's name.
pub fn suggestions_from(cards: &[Card], kind: Kind) -> Vec<Suggestion> {
    let field = match kind { Kind::Email => Field::Email, Kind::Phone => Field::Phone };
    cards.iter().filter_map(|c| project(c, &[field]))
        .flat_map(|p| { let name = p.name; p.values.into_iter().map(move |v| Suggestion { name: name.clone(), value: v.value }) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use album::card::{Address, Labeled};

    fn card(id: Id, given: &str, emails: &[&str]) -> Card {
        Card {
            id, given: given.into(), family: "Lovelace".into(), note: "secret note".into(),
            emails: emails.iter().map(|e| Labeled { label: "work".into(), value: (*e).into() }).collect(),
            phones: vec![Labeled { label: "mobile".into(), value: "+44 20 7946 0000".into() }],
            addresses: vec![Address { label: "home".into(), street: "12 St James's Square".into(), city: "London".into(), country: "UK".into(), ..Address::default() }],
            ..Card::default()
        }
    }

    #[test]
    fn a_picked_person_carries_only_the_asked_fields() {
        let c = card(1, "Ada", &["ada@example.org", "evil\u{202E}gro.elpmaxe@ada"]);
        let p = project(&c, &[Field::Email]).unwrap();
        assert_eq!(p.name, "Ada Lovelace");
        assert_eq!(p.values.iter().map(|v| v.value.as_str()).collect::<Vec<_>>(), ["ada@example.org"], "a bidi trick is left out");
        assert!(p.values.iter().all(|v| v.field == Field::Email));
        let text = format!("{p:?}");
        assert!(!text.contains("secret") && !text.contains("+44") && !text.contains("London"));
        let a = project(&c, &[Field::Address]).unwrap();
        assert_eq!(a.values[0].value, "12 St James's Square\nLondon\nUK");
        assert!(project(&card(2, "Bo", &[]), &[Field::Email]).is_none(), "nothing asked for");
        assert!(project(&card(2, "Bo", &[]), &[Field::Name, Field::Email]).is_some(), "a name, when asked");
        let many: Vec<String> = (0..20).map(|i| format!("a{i}@example.org")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(project(&card(3, "Cy", &refs), &[Field::Email, Field::Phone]).unwrap().values.len(), MAX_VALUES);
        // Whatever it makes, limend would pass on.
        let picked = ToParent::Picked { people: vec![p, a] };
        assert!(ToParent::decode(&picked.encode()).is_some());
    }

    #[test]
    fn the_picker_answers_once_with_the_people_chosen() {
        let (mut p, first) = Picker::open(vec![Field::Email], true, "Add people".into());
        assert!(matches!(first[..], [Effect::Album(Request::List { .. })]));
        assert!(p.toggle(1).is_empty() && p.toggle(2).is_empty() && p.toggle(2).is_empty(), "the second press unchooses");
        assert_eq!(p.done(), vec![Effect::Album(Request::GetMany { ids: vec![1] })]);
        assert!(p.done().is_empty() && p.cancel().is_empty(), "nothing after Done");
        let out = p.answer(Ok(Reply::Cards { cards: vec![card(1, "Ada", &["ada@example.org"])], next: None }));
        assert!(matches!(&out[..], [Effect::Emit(ToParent::Picked { people }), Effect::Close] if people.len() == 1));
        // One person asked: the press is the answer.
        let (mut one, _) = Picker::open(vec![Field::Email], false, String::new());
        assert_eq!(one.toggle(7), vec![Effect::Album(Request::GetMany { ids: vec![7] })]);
        // Album failed; the next choice is the one person, not a second.
        assert!(one.answer(Ok(Reply::Failed(album::store::Error::NotFound))).is_empty() && one.said.is_some());
        assert_eq!(one.toggle(8), vec![Effect::Album(Request::GetMany { ids: vec![8] })]);
        let (mut many, _) = Picker::open(vec![Field::Email], true, String::new());
        for id in 0..70 { many.toggle(id); }
        assert_eq!(many.chosen.len(), MAX_PEOPLE);
        let (mut c, _) = Picker::open(vec![Field::Email], true, String::new());
        assert_eq!(c.cancel(), vec![Effect::Emit(ToParent::Cancelled), Effect::Close]);
    }

    fn typed(f: &mut FieldModel, s: &str) -> Vec<Effect> { f.press(Press::Type(s.into())) }

    #[test]
    fn the_field_tells_the_parent_only_what_is_committed() {
        let mut f = FieldModel::new(Kind::Email, "To".into());
        f.parent(ToChild::Candidates { list: vec![Candidate { name: "Grace Hopper".into(), value: "grace@navy.mil".into() }] });
        // Typing, suggestions and moving among them say nothing.
        for p in [Press::Type("gr".into()), Press::Down, Press::Up, Press::Backspace, Press::Type("r".into()), Press::Escape] {
            assert!(f.press(p).is_empty());
        }
        assert!(typed(&mut f, "a").is_empty());
        assert_eq!(f.suggestions[0].value, "grace@navy.mil");
        // Enter commits the suggestion; the field empties.
        assert_eq!(f.press(Press::Commit), vec![Effect::Emit(ToParent::Chosen { name: "Grace Hopper".into(), value: "grace@navy.mil".into() })]);
        assert!(f.typed.is_empty() && f.suggestions.is_empty());
        // A comma commits what is typed, by hand.
        assert_eq!(typed(&mut f, "x@y.org,"), vec![Effect::Emit(ToParent::Chosen { name: String::new(), value: "x@y.org".into() })]);
        // Tab: commits when there is text, else leaves.
        assert_eq!(f.press(Press::Tab { back: false }), vec![Effect::Emit(ToParent::Left { back: false })]);
        // Half-typed text is no recipient: Tab leaves and keeps it here;
        // Enter and a comma keep it too.
        assert_eq!(typed(&mut f, "jo"), vec![]);
        assert_eq!(f.press(Press::Tab { back: false }), vec![Effect::Emit(ToParent::Left { back: false })]);
        assert!(f.press(Press::Commit).is_empty() && typed(&mut f, ",").is_empty());
        assert_eq!(f.typed, "jo");
        f.parent(ToChild::Clear);
        assert_eq!(f.press(Press::Tab { back: true }), vec![Effect::Emit(ToParent::Left { back: true })]);
        // Every message a field makes is one limend lets through.
        let asked = ToChild::Field { kind: Kind::Email, placeholder: String::new() };
        typed(&mut f, "q@r.s");
        for e in f.press(Press::Tab { back: false }) {
            let Effect::Emit(m) = e else { panic!() };
            assert!(m.fits(&asked));
        }
    }

    #[test]
    fn only_a_whole_value_typed_by_hand_is_committed() {
        for ok in ["a@b.org", "ada.lovelace@example.co.uk"] { assert!(plausible(Kind::Email, ok), "{ok}") }
        for no in ["jo", "a@b", "@b.org", "a@@b.org", "a b@c.org", "a@b..org", "a@.org"] { assert!(!plausible(Kind::Email, no), "{no}") }
        for ok in ["+44 20 7946 0000", "(555) 010-1234", "112"] { assert!(plausible(Kind::Phone, ok), "{ok}") }
        for no in ["12", "call me", "+1 555 0100 ext 2"] { assert!(!plausible(Kind::Phone, no), "{no}") }
    }

    #[test]
    fn the_field_asks_the_book_itself_and_not_too_often() {
        let mut f = FieldModel::new(Kind::Email, String::new());
        let t0 = Instant::now();
        assert_eq!(f.tick(t0), None, "nothing typed");
        typed(&mut f, "ad");
        assert_eq!(f.tick(t0), Some(Effect::Album(Request::Find { text: "ad".into(), n: FIELD_ANSWERS })));
        typed(&mut f, "a");
        assert_eq!(f.tick(t0 + Duration::from_millis(500)), None, "one ask at a time");
        f.book("ad", suggestions_from(&[card(1, "Ada", &["ada@example.org"])], Kind::Email));
        assert_eq!(f.tick(t0 + Duration::from_millis(50)), None, "not within ASK_EVERY");
        assert!(matches!(f.tick(t0 + ASK_EVERY), Some(Effect::Album(Request::Find { text, .. })) if text == "ada"));
        assert_eq!(f.suggestions, vec![Suggestion { name: "Ada Lovelace".into(), value: "ada@example.org".into() }]);
        // Suggestions from the parent never go back to it, and change no
        // message it gets: only the committed one.
        f.parent(ToChild::Candidates { list: vec![Candidate { name: "Ada Two".into(), value: "ada2@example.org".into() }] });
        assert_eq!(f.suggestions.len(), 2);
        assert_eq!(f.press(Press::Pick(1)), vec![Effect::Emit(ToParent::Chosen { name: "Ada Two".into(), value: "ada2@example.org".into() })]);
    }
}
