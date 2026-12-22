//! One persona's contacts on disk (contacts.md §2): a redb database in
//! the directory portcullisd made for this Album, held by one writer
//! (`flock` on `writer.lock`). Cards are checked on every put; the list
//! order, search words and duplicate keys are indexes kept in the same
//! transaction as the card, so they never disagree with it.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use redb::{Database, MultimapTableDefinition, ReadableMultimapTable, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::card::{Card, Id};

const CARDS: TableDefinition<u128, &[u8]> = TableDefinition::new("cards");
/// sort key + NUL + id (hex) -> id: the list's order.
const ORDER: TableDefinition<&str, u128> = TableDefinition::new("order");
/// `w:` word starts, `e:` emails, `p:` phone digits, `g:` groups -> ids.
const WORDS: MultimapTableDefinition<&str, u128> = MultimapTableDefinition::new("words");
/// Deleted cards: id -> (when, card), kept [`KEEP_DELETED`] seconds.
const TRASH: TableDefinition<u128, &[u8]> = TableDefinition::new("trash");

/// The most cards one persona keeps (contacts.md §3).
pub const MAX_CARDS: u64 = 1_000_000;
/// The most answers one list or search page holds.
pub const MAX_PAGE: usize = 500;
/// How long Recently deleted keeps a card.
pub const KEEP_DELETED: i64 = 30 * 24 * 3600;
/// A search looks at most this many cards for its first word.
const SEARCH_SCAN: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Error {
    /// The card is out of shape: which part.
    Refused(String),
    /// Changed by someone else since it was read: read it again.
    Stale,
    NotFound,
    /// [`MAX_CARDS`] already.
    Full,
    /// Shares an email or a number with a card already kept (import
    /// without keep-both).
    Alike,
    /// The disk said no.
    Disk(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Refused(why) => write!(f, "not kept: {why}"),
            Error::Stale => write!(f, "it changed meanwhile; look again"),
            Error::NotFound => write!(f, "there is no such card"),
            Error::Full => write!(f, "the address book is full ({MAX_CARDS} cards)"),
            Error::Alike => write!(f, "looks like a card already kept"),
            Error::Disk(e) => write!(f, "the store: {e}"),
        }
    }
}

fn disk<E: std::fmt::Display>(e: E) -> Error {
    Error::Disk(e.to_string())
}

/// One row of the list: enough to draw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: Id,
    pub name: String,
    /// The first email, else the first phone, else the organization.
    pub line: String,
}

#[derive(Serialize, Deserialize)]
struct Deleted {
    at: i64,
    card: Card,
}

pub struct Store {
    db: Database,
    _lock: File,
}

fn order_key(c: &Card) -> String {
    let mut k = c.sort_key();
    // Long names sort by their start; the id keeps keys unique.
    if k.len() > 200 {
        let mut cut = 200;
        while !k.is_char_boundary(cut) {
            cut -= 1;
        }
        k.truncate(cut);
    }
    format!("{k}\0{:032x}", c.id)
}

fn summary(c: &Card) -> Summary {
    let name = c.name();
    // The first of email, phone, organization that isn't the name itself.
    let line = c.emails.iter().chain(c.phones.iter()).map(|l| l.value.trim()).chain([c.org.trim()])
        .find(|v| !v.is_empty() && *v != name).unwrap_or("").to_string();
    Summary { id: c.id, name, line }
}

fn keys(c: &Card) -> Vec<String> {
    let mut k = c.words();
    for g in &c.groups {
        let g = format!("g:{}", g.trim());
        if !k.contains(&g) {
            k.push(g);
        }
    }
    k
}

fn fresh_id() -> Result<Id, Error> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(disk)?;
    Ok(u128::from_le_bytes(b))
}

fn decode(bytes: &[u8]) -> Result<Card, Error> {
    serde_json::from_slice(bytes).map_err(|e| Error::Disk(format!("a stored card is damaged: {e}")))
}

impl Store {
    /// Open (or make) the store in `dir`; fails if another writer holds it.
    pub fn open(dir: &Path) -> Result<Store, Error> {
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW).open(dir.join("writer.lock")).map_err(disk)?;
        // SAFETY: flock on a descriptor we own; no memory is involved.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::Disk("another Album holds this store".into()));
        }
        let db = Database::create(dir.join("contacts.redb")).map_err(disk)?;
        let w = db.begin_write().map_err(disk)?;
        {
            w.open_table(CARDS).map_err(disk)?;
            w.open_table(ORDER).map_err(disk)?;
            w.open_multimap_table(WORDS).map_err(disk)?;
            w.open_table(TRASH).map_err(disk)?;
        }
        w.commit().map_err(disk)?;
        Ok(Store { db, _lock: lock })
    }

    pub fn count(&self) -> Result<u64, Error> {
        let r = self.db.begin_read().map_err(disk)?;
        r.open_table(CARDS).map_err(disk)?.len().map_err(disk)
    }

    pub fn get(&self, id: Id) -> Result<Card, Error> {
        let r = self.db.begin_read().map_err(disk)?;
        let t = r.open_table(CARDS).map_err(disk)?;
        let v = t.get(id).map_err(disk)?.ok_or(Error::NotFound)?;
        decode(v.value())
    }

    /// Keep `card`: new when its id is 0, else in place of the card with
    /// that id and revision. Returns it as stored (id and rev set).
    pub fn put(&mut self, mut card: Card) -> Result<Card, Error> {
        card.check().map_err(|w| Error::Refused(w.into()))?;
        let w = self.db.begin_write().map_err(disk)?;
        {
            let mut cards = w.open_table(CARDS).map_err(disk)?;
            let mut order = w.open_table(ORDER).map_err(disk)?;
            let mut words = w.open_multimap_table(WORDS).map_err(disk)?;
            if card.id == 0 {
                if cards.len().map_err(disk)? >= MAX_CARDS {
                    return Err(Error::Full);
                }
                loop {
                    card.id = fresh_id()?;
                    if card.id != 0 && cards.get(card.id).map_err(disk)?.is_none() {
                        break;
                    }
                }
                card.rev = 1;
            } else {
                let old = match cards.get(card.id).map_err(disk)? {
                    Some(v) => decode(v.value())?,
                    None => return Err(Error::NotFound),
                };
                if old.rev != card.rev {
                    return Err(Error::Stale);
                }
                order.remove(order_key(&old).as_str()).map_err(disk)?;
                for k in keys(&old) {
                    words.remove(k.as_str(), old.id).map_err(disk)?;
                }
                card.rev += 1;
            }
            let bytes = serde_json::to_vec(&card).map_err(disk)?;
            cards.insert(card.id, bytes.as_slice()).map_err(disk)?;
            order.insert(order_key(&card).as_str(), card.id).map_err(disk)?;
            for k in keys(&card) {
                words.insert(k.as_str(), card.id).map_err(disk)?;
            }
        }
        w.commit().map_err(disk)?;
        Ok(card)
    }

    /// Up to two cards whose id, as 32 hex digits, starts with `hex` (4
    /// to 32 digits): one means it names a card, two that it's ambiguous.
    pub fn with_prefix(&self, hex: &str) -> Result<Vec<Id>, Error> {
        let k = hex.len();
        if !(4..=32).contains(&k) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Refused("an id is 4 to 32 hex digits".into()));
        }
        let p = u128::from_str_radix(hex, 16).map_err(|_| Error::Refused("an id is 4 to 32 hex digits".into()))?;
        let shift = 4 * u32::try_from(32 - k).unwrap_or(0);
        let lo = p.checked_shl(shift).unwrap_or(0);
        let hi = lo | (u128::MAX.checked_shr(4 * u32::try_from(k).unwrap_or(32)).unwrap_or(0));
        let r = self.db.begin_read().map_err(disk)?;
        let mut out = Vec::new();
        for t in [CARDS, TRASH] {
            for e in r.open_table(t).map_err(disk)?.range(lo..=hi).map_err(disk)? {
                out.push(e.map_err(disk)?.0.value());
                if out.len() == 2 {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    /// Keep several new cards (ids 0) in one transaction: each gets its own
    /// answer, a refused card doesn't stop the others (review C1-L2).
    /// Unless `keep_both`, a card sharing an email or a number with one
    /// kept (or one earlier in `cards`) is [`Error::Alike`] and not kept.
    pub fn put_new(&mut self, cards: Vec<Card>, keep_both: bool) -> Result<Vec<Result<Id, Error>>, Error> {
        let w = self.db.begin_write().map_err(disk)?;
        let mut out = Vec::with_capacity(cards.len());
        {
            let mut table = w.open_table(CARDS).map_err(disk)?;
            let mut order = w.open_table(ORDER).map_err(disk)?;
            let mut words = w.open_multimap_table(WORDS).map_err(disk)?;
            let mut count = table.len().map_err(disk)?;
            for mut card in cards {
                if card.id != 0 {
                    out.push(Err(Error::Refused("only new cards come in together".into())));
                    continue;
                }
                if let Err(why) = card.check() {
                    out.push(Err(Error::Refused(why.into())));
                    continue;
                }
                if count >= MAX_CARDS {
                    out.push(Err(Error::Full));
                    continue;
                }
                if !keep_both {
                    let mut alike = false;
                    for k in card.words().into_iter().filter(|k| k.starts_with("e:") || k.starts_with("p:")) {
                        if words.get(k.as_str()).map_err(disk)?.next().is_some() {
                            alike = true;
                            break;
                        }
                    }
                    if alike {
                        out.push(Err(Error::Alike));
                        continue;
                    }
                }
                loop {
                    card.id = fresh_id()?;
                    if card.id != 0 && table.get(card.id).map_err(disk)?.is_none() {
                        break;
                    }
                }
                card.rev = 1;
                let bytes = serde_json::to_vec(&card).map_err(disk)?;
                table.insert(card.id, bytes.as_slice()).map_err(disk)?;
                order.insert(order_key(&card).as_str(), card.id).map_err(disk)?;
                for k in keys(&card) {
                    words.insert(k.as_str(), card.id).map_err(disk)?;
                }
                count += 1;
                out.push(Ok(card.id));
            }
        }
        w.commit().map_err(disk)?;
        Ok(out)
    }

    /// A page of the list in name order, after the row `after` (a
    /// previous page's last id); and the id to ask after for the next.
    pub fn list(&self, after: Option<Id>, n: usize) -> Result<(Vec<Summary>, Option<Id>), Error> {
        let n = n.clamp(1, MAX_PAGE);
        let r = self.db.begin_read().map_err(disk)?;
        let cards = r.open_table(CARDS).map_err(disk)?;
        let order = r.open_table(ORDER).map_err(disk)?;
        let from = match after {
            Some(id) => {
                let v = cards.get(id).map_err(disk)?.ok_or(Error::NotFound)?;
                Some(order_key(&decode(v.value())?))
            }
            None => None,
        };
        let mut out = Vec::new();
        let range = match &from {
            Some(k) => order.range::<&str>((std::ops::Bound::Excluded(k.as_str()), std::ops::Bound::Unbounded)).map_err(disk)?,
            None => order.range::<&str>(..).map_err(disk)?,
        };
        for e in range {
            let (_, id) = e.map_err(disk)?;
            if out.len() == n {
                let last = out.last().map(|s: &Summary| s.id);
                return Ok((out, last));
            }
            if let Some(v) = cards.get(id.value()).map_err(disk)? {
                out.push(summary(&decode(v.value())?));
            }
        }
        Ok((out, None))
    }

    /// Cards whose words start with every word of `text`, in name order,
    /// at most `n`.
    pub fn find(&self, text: &str, n: usize) -> Result<Vec<Summary>, Error> {
        let n = n.clamp(1, MAX_PAGE);
        let wanted: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
            .take(8).map(|w| w.to_lowercase().chars().take(32).collect()).collect();
        let Some(first) = wanted.first() else { return Ok(Vec::new()) };
        let r = self.db.begin_read().map_err(disk)?;
        let cards = r.open_table(CARDS).map_err(disk)?;
        let words = r.open_multimap_table(WORDS).map_err(disk)?;
        let lo = format!("w:{first}");
        let hi = format!("w:{first}\u{10FFFF}");
        let mut ids = std::collections::BTreeSet::new();
        'scan: for e in words.range::<&str>(lo.as_str()..hi.as_str()).map_err(disk)? {
            let (_, vals) = e.map_err(disk)?;
            for v in vals {
                ids.insert(v.map_err(disk)?.value());
                if ids.len() >= SEARCH_SCAN {
                    break 'scan;
                }
            }
        }
        let mut out: Vec<(String, Summary)> = Vec::new();
        for id in ids {
            let Some(v) = cards.get(id).map_err(disk)? else { continue };
            let c = decode(v.value())?;
            let cw = c.words();
            if wanted[1..].iter().all(|w| cw.iter().any(|x| x.strip_prefix("w:").is_some_and(|x| x.starts_with(w.as_str())))) {
                out.push((order_key(&c), summary(&c)));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out.into_iter().take(n).map(|(_, s)| s).collect())
    }

    /// Cards that share an email or a phone number with `card` (not
    /// itself): for import's "looks like one you have" (review L3).
    pub fn same_person(&self, card: &Card) -> Result<Vec<Id>, Error> {
        let r = self.db.begin_read().map_err(disk)?;
        let words = r.open_multimap_table(WORDS).map_err(disk)?;
        let mut out = Vec::new();
        for k in card.words().into_iter().filter(|k| k.starts_with("e:") || k.starts_with("p:")) {
            for v in words.get(k.as_str()).map_err(disk)? {
                let id = v.map_err(disk)?.value();
                if id != card.id && !out.contains(&id) {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }

    /// The groups and how many cards each holds.
    pub fn groups(&self) -> Result<Vec<(String, u64)>, Error> {
        let r = self.db.begin_read().map_err(disk)?;
        let words = r.open_multimap_table(WORDS).map_err(disk)?;
        let mut out = Vec::new();
        for e in words.range::<&str>("g:".."g:\u{10FFFF}").map_err(disk)? {
            let (k, vals) = e.map_err(disk)?;
            let name = k.value().trim_start_matches("g:").to_string();
            out.push((name, vals.len()));
            if out.len() >= MAX_PAGE {
                break;
            }
        }
        Ok(out)
    }

    /// Move a card to Recently deleted, at `now` (Unix seconds).
    pub fn delete(&mut self, id: Id, rev: u64, now: i64) -> Result<(), Error> {
        let w = self.db.begin_write().map_err(disk)?;
        {
            let mut cards = w.open_table(CARDS).map_err(disk)?;
            let mut order = w.open_table(ORDER).map_err(disk)?;
            let mut words = w.open_multimap_table(WORDS).map_err(disk)?;
            let mut trash = w.open_table(TRASH).map_err(disk)?;
            let old = match cards.remove(id).map_err(disk)? {
                Some(v) => decode(v.value())?,
                None => return Err(Error::NotFound),
            };
            if old.rev != rev {
                return Err(Error::Stale);
            }
            order.remove(order_key(&old).as_str()).map_err(disk)?;
            for k in keys(&old) {
                words.remove(k.as_str(), id).map_err(disk)?;
            }
            let bytes = serde_json::to_vec(&Deleted { at: now, card: old }).map_err(disk)?;
            trash.insert(id, bytes.as_slice()).map_err(disk)?;
        }
        w.commit().map_err(disk)
    }

    /// Recently deleted, newest first: (when, summary).
    pub fn deleted(&self) -> Result<Vec<(i64, Summary)>, Error> {
        let r = self.db.begin_read().map_err(disk)?;
        let trash = r.open_table(TRASH).map_err(disk)?;
        let mut out = Vec::new();
        for e in trash.iter().map_err(disk)? {
            let (_, v) = e.map_err(disk)?;
            let d: Deleted = serde_json::from_slice(v.value()).map_err(disk)?;
            out.push((d.at, summary(&d.card)));
        }
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.truncate(MAX_PAGE);
        Ok(out)
    }

    /// Put a deleted card back, as it was, in one transaction.
    pub fn restore(&mut self, id: Id) -> Result<Card, Error> {
        let w = self.db.begin_write().map_err(disk)?;
        let c = {
            let mut trash = w.open_table(TRASH).map_err(disk)?;
            let mut cards = w.open_table(CARDS).map_err(disk)?;
            let mut order = w.open_table(ORDER).map_err(disk)?;
            let mut words = w.open_multimap_table(WORDS).map_err(disk)?;
            if cards.len().map_err(disk)? >= MAX_CARDS {
                return Err(Error::Full);
            }
            let d: Deleted = {
                let v = trash.remove(id).map_err(disk)?.ok_or(Error::NotFound)?;
                serde_json::from_slice(v.value()).map_err(disk)?
            };
            let mut c = d.card;
            c.check().map_err(|w| Error::Refused(w.into()))?;
            c.rev += 1;
            let bytes = serde_json::to_vec(&c).map_err(disk)?;
            cards.insert(c.id, bytes.as_slice()).map_err(disk)?;
            order.insert(order_key(&c).as_str(), c.id).map_err(disk)?;
            for k in keys(&c) {
                words.insert(k.as_str(), c.id).map_err(disk)?;
            }
            c
        };
        w.commit().map_err(disk)?;
        Ok(c)
    }

    /// Forget cards deleted more than [`KEEP_DELETED`] before `now`.
    pub fn purge(&mut self, now: i64) -> Result<usize, Error> {
        let w = self.db.begin_write().map_err(disk)?;
        let n = {
            let mut trash = w.open_table(TRASH).map_err(disk)?;
            let mut old = Vec::new();
            for e in trash.iter().map_err(disk)? {
                let (k, v) = e.map_err(disk)?;
                let d: Deleted = serde_json::from_slice(v.value()).map_err(disk)?;
                if now - d.at > KEEP_DELETED {
                    old.push(k.value());
                }
            }
            for id in &old {
                trash.remove(*id).map_err(disk)?;
            }
            old.len()
        };
        w.commit().map_err(disk)?;
        Ok(n)
    }
}
