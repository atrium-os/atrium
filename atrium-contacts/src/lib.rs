//! Contacts (contacts.md): the person's address book for one persona,
//! kept by that persona's Album. C0 is the `contacts` command; the window
//! comes in C2.

pub mod cli;
pub mod edit;
pub mod pick;
pub mod provide;
pub mod ui;

/// A file name for one card's export: its name with nothing a place
/// could take as a path or a control, at most 60 characters, and `.vcf`.
pub fn export_name(name: &str) -> String {
    let t: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == ':' || c.is_control() || atrium_chrome::is_bidi_control(c) { '-' } else { c })
        .take(60)
        .collect();
    let t = t.trim().trim_start_matches('.').trim();
    if t.is_empty() { "Contact.vcf".into() } else { format!("{t}.vcf") }
}

/// Where Contacts (and its console) reach the persona's Album.
pub const SOCKET: &str = "/atrium/sockets/contacts/contacts.sock";

use atrium_contacts_decode::{Answer, Ask};

/// Cards in groups Album takes in one PutMany: at most
/// `album::wire::MAX_PUT_MANY`, and under its request bound in JSON.
pub fn batches(cards: Vec<album::card::Card>) -> Vec<Vec<album::card::Card>> {
    const ROOM: usize = album::wire::MAX_REQUEST - 16 * 1024;
    let mut out: Vec<Vec<album::card::Card>> = Vec::new();
    let mut size = 0;
    for c in cards {
        // Ids and revisions are Album's to give.
        let c = album::card::Card { id: 0, rev: 0, ..c };
        let n = serde_json::to_vec(&c).map_or(ROOM, |v| v.len() + 1);
        match out.last_mut() {
            Some(b) if b.len() < album::wire::MAX_PUT_MANY && size + n <= ROOM => b.push(c),
            _ => {
                out.push(vec![c]);
                size = 0;
            }
        }
        size += n;
    }
    out
}

/// Read a vCard file through a decoder session `start` opens: the file
/// goes over as a descriptor, the cards come back in pages, each page's
/// JSON bounded by the decoder's frame limit.
pub fn decode_with<S, C>(start: S, file: std::fs::File) -> Result<cli::Decoded, String>
where
    S: FnOnce() -> Result<C, String>,
    C: FnMut(&Ask, Option<std::fs::File>) -> Result<Answer, String>,
{
    let mut call = start()?;
    let (count, notes) = match call(&Ask::Open, Some(file))? {
        Answer::Opened { cards, notes } => (cards, notes),
        _ => return Err("the vCard decoder answered something else".into()),
    };
    let mut cards: Vec<album::card::Card> = Vec::new();
    let mut from = 0u32;
    loop {
        let (page, next) = match call(&Ask::Page { from }, None)? {
            Answer::Page { cards, next } => (cards, next),
            _ => return Err("the vCard decoder answered something else".into()),
        };
        let page: Vec<album::card::Card> = serde_json::from_slice(&page).map_err(|e| format!("the vCard decoder's answer: {e}"))?;
        cards.extend(page);
        // The decoder said how many; more than that, or a page that
        // doesn't move on, is a broken decoder.
        if cards.len() > usize::try_from(count).unwrap_or(usize::MAX) {
            return Err("the vCard decoder sent more cards than it read".into());
        }
        match next {
            Some(n) if n > from => from = n,
            Some(_) => return Err("the vCard decoder went back".into()),
            None => break,
        }
    }
    Ok(cli::Decoded { cards, notes: notes.into_iter().map(|n| (n.what, n.times)).collect() })
}
