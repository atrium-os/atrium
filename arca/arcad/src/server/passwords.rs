//! Passwords' ops (passwords.md §3, `crate::proto::pw_op`): the person's
//! saved sign-ins and passkeys, listed, shown, changed, deleted to Recently
//! deleted and put back, for [`Label::Passwords`] only.

use sha2::{Digest, Sha256};

use super::*;
use crate::proto::pw_op;

/// A new sign-in's Arca persona, by what it is for: web sign-ins are the
/// web couriers' (`broker_op::WEB_PERSONA`), app sign-ins the main persona's.
fn persona_of(r: &Recipient) -> Option<&'static str> {
    match r {
        Recipient::Endpoint { scheme: Scheme::Https, .. } => Some(broker_op::WEB_PERSONA),
        Recipient::App { .. } => Some(PERSONA),
        _ => None,
    }
}

/// An app's own Arca persona (`courier::app_persona`): `app-` and 32 hex.
fn is_app_persona(p: &str) -> bool {
    p.len() == 36 && p.strip_prefix("app-").is_some_and(|h| h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Whether a password for `r` in Arca persona `p` is one Passwords shows:
/// a sign-in, or one an app keeps for one of its servers.
fn shown_in(p: &str, r: &Recipient) -> bool {
    match r {
        Recipient::Endpoint { .. } if is_app_persona(p) => true,
        _ => persona_of(r) == Some(p),
    }
}

/// Text from the store, as it goes on Sigillum's sheet: no control or
/// direction-changing characters, so the words read as written.
pub(crate) fn sheet_text(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

/// The recipient as the wire and the window show it.
pub fn recipient_text(r: &Recipient) -> Option<String> {
    match r {
        Recipient::Endpoint { scheme: Scheme::Https, host, port: 443, .. } => Some(format!("https://{host}")),
        Recipient::Endpoint { scheme: Scheme::Https, host, port, .. } => Some(format!("https://{host}:{port}")),
        Recipient::App { publisher, app_id } => Some(format!("app:{}/{app_id}", publisher.iter().map(|b| format!("{b:02x}")).collect::<String>())),
        Recipient::Endpoint { scheme, host, port, .. } => Some(format!("{}://{host}:{port}", scheme.name())),
        _ => None,
    }
}

/// A recipient a sign-in may be for, as for saving (arca-autofill.md §5):
/// an `https` site that is no public suffix, or an app by its key and id.
pub fn parse_recipient(s: &str) -> Option<Recipient> {
    if let Some(rest) = s.strip_prefix("https://") {
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse::<u16>().ok()?),
            _ => (rest, 443),
        };
        if host.is_empty() || host != host.to_ascii_lowercase() || host.contains(['/', '?', '#', '@']) || crate::cookie::is_public_suffix(host) {
            return None;
        }
        return Recipient::endpoint(Scheme::Https, host, port, None).ok();
    }
    let rest = s.strip_prefix("app:")?;
    let (hex, app_id) = rest.split_once('/')?;
    if hex.len() != 64 {
        return None;
    }
    let mut publisher = [0u8; 32];
    for (i, b) in publisher.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Recipient::app(publisher, app_id).ok()
}

fn is_sign_in(m: &ItemMeta) -> bool {
    m.kind == Kind::Password && shown_in(&m.persona, &m.recipient)
}

fn deleted_recipient() -> Recipient {
    // DELETED is a valid service name, checked by the test below.
    Recipient::service(pw_op::DELETED).unwrap_or(Recipient::User)
}

const DELETED_MAGIC: &[u8; 4] = b"ADL1";

/// The most bytes of rows one list reply carries (one frame, with room).
const PAGE_BYTES: usize = crate::proto::MAX_FRAME - 64;

/// How long a listing's reused answer serves its later pages.
const REUSED_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// What a Recently deleted item's scope keeps: when, where from, the
/// scope it had, and for a previous password the item it was replaced in.
fn deleted_scope(at: u64, from: &Recipient, scope: &[u8], prev_of: Option<&ItemId>) -> Vec<u8> {
    let mut w = Writer::new();
    w.raw(DELETED_MAGIC);
    w.u64(at);
    from.encode(&mut w);
    w.bytes(scope);
    if let Some(id) = prev_of {
        w.raw(&id.0);
    }
    w.buf
}

fn read_deleted(scope: &[u8]) -> Option<(u64, Recipient, Vec<u8>, Option<ItemId>)> {
    let mut r = Reader::new(scope);
    if r.raw(4).ok()? != DELETED_MAGIC {
        return None;
    }
    let at = r.u64().ok()?;
    let from = Recipient::decode(&mut r).ok()?;
    let scope = r.bytes(caps::SCOPE).ok()?.to_vec();
    let prev_of = if r.remaining() == 0 { None } else { Some(ItemId(r.array::<16>().ok()?)) };
    r.end().ok()?;
    Some((at, from, scope, prev_of))
}

use arca_store::ItemMeta;

/// A Recently deleted item, found.
struct Deleted {
    meta: ItemMeta,
    at: u64,
    from: Recipient,
    scope: Vec<u8>,
    prev_of: Option<ItemId>,
}

/// What a `PW_SET` on an existing item would do to Recently deleted.
#[derive(PartialEq)]
enum Keeps {
    /// Nothing: no new value, or a previous one is kept already.
    Nothing,
    /// The old value goes there.
    Old,
    /// The old value goes there and the oldest item there goes for good.
    OldAndEvicts,
}

impl State {
    /// A `WS_ASK` envelope: the workspace's label, and the op it asks.
    pub(super) fn read_ws_ask(body: &[u8]) -> Option<(Label, u16, &[u8])> {
        let mut r = Reader::new(body);
        let user = r.str(caps::USER).ok()?.to_string();
        let persona = r.str(caps::PERSONA).ok()?.to_string();
        let workspace = r.str(64).ok()?.to_string();
        let op = r.u16().ok()?;
        if !arca_store::model::valid_user(&user) || persona.is_empty() || !crate::ssh::valid_workspace_bytes(workspace.as_bytes()) {
            return None;
        }
        let rest = &body[body.len() - r.remaining()..];
        Some((Label::Workspace { user, persona, workspace }, op, rest))
    }

    /// What a workspace may ask of Passwords' ops: the list, a new
    /// sign-in with a password Arca makes, and a delete after the sheet.
    pub(super) fn workspace_pw(&mut self, user: &str, persona: &str, _workspace: &str, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        let allowed = match op {
            pw_op::PW_LIST | pw_op::PW_DELETE => true,
            // `u8 new = 1 | str site | str account | u8 value = 2`.
            pw_op::PW_SET => {
                let mut r = Reader::new(body);
                r.u8().ok() == Some(1) && r.str(caps::HOST + 128).is_ok() && r.str(caps::ACCOUNT).is_ok() && r.u8().ok() == Some(2) && r.end().is_ok()
            }
            _ => false,
        };
        if !allowed {
            return reply(status::DENIED);
        }
        self.passwords_op(user, Some(persona), op, body, item)
    }

    pub(super) fn passwords_op(&mut self, user: &str, persona: Option<&str>, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        // Sign-ins aren't kept per Atrium persona yet: they are all Personal's.
        if persona.is_some_and(|p| !p.eq_ignore_ascii_case("personal")) {
            return reply(status::UNSUPPORTED);
        }
        let verified = std::mem::take(&mut self.verified);
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        tri!(self.purge_deleted(user));
        let mut r = Reader::new(body);
        match op {
            pw_op::PW_LIST | pw_op::PW_DELETED | pw_op::PW_PASSKEYS => {
                // Empty, or the last row of the page before: `u64 key | id[16]`.
                let after = if r.remaining() == 0 {
                    None
                } else {
                    match (r.u64(), r.array::<16>()) {
                        (Ok(k), Ok(id)) => Some((k, id)),
                        _ => return malformed(),
                    }
                };
                if r.end().is_err() {
                    return malformed();
                }
                match op {
                    pw_op::PW_LIST => self.pw_list(user, after),
                    pw_op::PW_DELETED => self.pw_deleted(user, after),
                    _ => self.pw_passkeys(user, after),
                }
            }
            pw_op::PW_REVEAL | pw_op::PW_DELETE | pw_op::PW_RESTORE | pw_op::PW_DELETE_PASSKEY => {
                let (Ok(id), true) = (r.array::<16>(), r.remaining() == 0) else { return malformed() };
                let id = ItemId(id);
                *item = Some(id);
                // Nothing happens before the person said yes to this request.
                let found = match op {
                    pw_op::PW_RESTORE => self.find_deleted(user, &id).map(|d| d.meta),
                    pw_op::PW_DELETE_PASSKEY => self.find_passkey(user, &id),
                    _ => self.find_sign_in(user, &id),
                };
                let Some(m) = found else { return reply(status::DENIED) };
                if !verified {
                    return reply(status::NEEDS_VERIFICATION);
                }
                let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
                match op {
                    pw_op::PW_REVEAL => {
                        let who = Access { persona: &m.persona, recipient: &m.recipient };
                        let uv = (m.class == Class::VerifyEachUse).then(arca_store::UserVerified::vouched_by_vestibulum);
                        let (_, v) = tri!(store.release(&id, &who, uv));
                        Reply { status: status::OK, body: Body::Secret(v) }
                    }
                    pw_op::PW_DELETE => {
                        tri!(self.make_room(user, &m.persona, m.class));
                        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
                        let who = Access { persona: &m.persona, recipient: &m.recipient };
                        let scope = deleted_scope((self.clock)(), &m.recipient, &m.scope, None);
                        tri!(store.rehome(&id, &who, &deleted_recipient(), &scope));
                        self.handles.drop_item(&id);
                        ok(Vec::new())
                    }
                    pw_op::PW_RESTORE => {
                        let Some(d) = self.find_deleted(user, &id) else { return reply(status::DENIED) };
                        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
                        let trash = deleted_recipient();
                        let who = Access { persona: &d.meta.persona, recipient: &trash };
                        tri!(store.rehome(&id, &who, &d.from, &d.scope));
                        ok(Vec::new())
                    }
                    _ => {
                        let who = Access { persona: &m.persona, recipient: &m.recipient };
                        tri!(store.delete(&id, &who));
                        self.handles.drop_item(&id);
                        ok(Vec::new())
                    }
                }
            }
            pw_op::PW_SET => self.pw_set(user, &mut r, verified, item),
            _ => reply(status::DENIED),
        }
    }

    /// What Sigillum's sheet says for a Passwords request that answered
    /// `NEEDS_VERIFICATION`, written here from the store, never the request.
    pub(super) fn passwords_prompt(&self, user: &str, op: u16, body: &[u8]) -> Option<String> {
        let mut r = Reader::new(body);
        let q = |s: &str| format!("\u{201c}{}\u{201d}", sheet_text(s));
        let site = |m: &ItemMeta| sheet_text(&recipient_text(&m.recipient).unwrap_or_default());
        match op {
            pw_op::PW_SET => {
                let (id, to, new_value) = Self::read_set_move(&mut r)?;
                let m = self.find_sign_in(user, &id)?;
                let now = recipient_text(&m.recipient)?;
                let evicts = if self.keeps(user, &m, new_value) == Keeps::OldAndEvicts {
                    ". Recently deleted is full, so the oldest item in it is erased"
                } else {
                    ""
                };
                if to == now {
                    return Some(format!("Change the sign-in {} for {}{evicts}", q(&m.account), site(&m)));
                }
                // The new site in arcad's own spelling, or no sheet at all.
                let to = sheet_text(&recipient_text(&parse_recipient(&to)?)?);
                Some(format!("Use the password of {} for {} instead of {}{evicts}", q(&m.account), to, site(&m)))
            }
            _ => {
                let id = ItemId(r.array::<16>().ok()?);
                r.end().ok()?;
                match op {
                    pw_op::PW_REVEAL => self.find_sign_in(user, &id).map(|m| format!("Show the password of {} for {}", q(&m.account), site(&m))),
                    pw_op::PW_DELETE => self.find_sign_in(user, &id).map(|m| format!("Delete the sign-in {} for {}", q(&m.account), site(&m))),
                    pw_op::PW_RESTORE => self.find_deleted(user, &id).map(|d| format!("Put back the sign-in {} for {}", q(&d.meta.account), sheet_text(&recipient_text(&d.from).unwrap_or_default()))),
                    pw_op::PW_DELETE_PASSKEY => self.find_passkey(user, &id).map(|m| {
                        let rp = match &m.recipient { Recipient::RpId(rp) => sheet_text(rp), _ => String::new() };
                        format!("Delete the passkey {} for {}", q(&m.account), rp)
                    }),
                    _ => None,
                }
            }
        }
    }

    /// A `PW_SET` on an existing item: its id, the recipient's text, and
    /// whether it sets a new value.
    fn read_set_move(r: &mut Reader<'_>) -> Option<(ItemId, String, bool)> {
        if r.u8().ok()? != 0 {
            return None;
        }
        let id = ItemId(r.array::<16>().ok()?);
        let to = r.str(caps::HOST + 128).ok()?.to_string();
        r.str(caps::ACCOUNT).ok()?;
        let new_value = r.u8().ok()? != 0;
        Some((id, to, new_value))
    }

    /// The Arca personas that hold passwords Passwords shows.
    fn personas(&self, user: &str) -> Vec<String> {
        let mut out = vec![broker_op::WEB_PERSONA.to_string(), PERSONA.to_string()];
        if let Some(store) = self.stores.get(user) {
            out.extend(store.recipients().unwrap_or_default().into_iter().map(|(p, _)| p).filter(|p| is_app_persona(p)));
        }
        out.sort();
        out.dedup();
        out
    }

    fn sign_ins(&self, user: &str) -> Vec<ItemMeta> {
        let Some(store) = self.stores.get(user) else { return Vec::new() };
        let mut out = Vec::new();
        for p in self.personas(user) {
            if let Ok(v) = store.list_persona(&p, &|r| shown_in(&p, r)) {
                out.extend(v.into_iter().filter(is_sign_in));
            }
        }
        out
    }

    fn find_sign_in(&self, user: &str, id: &ItemId) -> Option<ItemMeta> {
        self.sign_ins(user).into_iter().find(|m| m.id == *id)
    }

    fn deleted_items(&self, user: &str) -> Vec<Deleted> {
        let Some(store) = self.stores.get(user) else { return Vec::new() };
        let trash = deleted_recipient();
        let mut out = Vec::new();
        for p in self.personas(user) {
            let Ok(v) = store.list_persona(&p, &|r| *r == trash) else { continue };
            for meta in v {
                if let Some((at, from, scope, prev_of)) = read_deleted(&meta.scope) {
                    if meta.kind == Kind::Password && shown_in(&p, &from) {
                        out.push(Deleted { meta, at, from, scope, prev_of });
                    }
                }
            }
        }
        out
    }

    fn find_deleted(&self, user: &str, id: &ItemId) -> Option<Deleted> {
        self.deleted_items(user).into_iter().find(|d| d.meta.id == *id)
    }

    fn find_passkey(&self, user: &str, id: &ItemId) -> Option<ItemMeta> {
        let store = self.stores.get(user)?;
        store
            .list_persona(PERSONA, &|r| matches!(r, Recipient::RpId(_)))
            .ok()?
            .into_iter()
            .find(|m| m.id == *id && matches!(m.kind, Kind::P256 | Kind::DeviceBoundP256))
    }

    /// Drop Recently deleted items older than [`pw_op::KEEP_DELETED`]: the
    /// store deletes the sealed record from its group file.
    pub(super) fn purge_deleted(&mut self, user: &str) -> Result<(), Error> {
        let now = (self.clock)();
        let old: Vec<(String, ItemId)> = self
            .deleted_items(user)
            .into_iter()
            .filter(|d| now.saturating_sub(d.at) >= pw_op::KEEP_DELETED)
            .map(|d| (d.meta.persona, d.meta.id))
            .collect();
        let trash = deleted_recipient();
        let Some(store) = self.stores.get_mut(user) else { return Ok(()) };
        for (persona, id) in old {
            store.delete(&id, &Access { persona: &persona, recipient: &trash })?;
        }
        Ok(())
    }

    /// Recently deleted keeps one group's worth for a persona and class:
    /// the oldest goes for good to make room for one more.
    fn trash_of(&self, user: &str, persona: &str, class: Class) -> Vec<(u64, ItemId)> {
        self.deleted_items(user)
            .into_iter()
            .filter(|d| d.meta.persona == persona && d.meta.class == class)
            .map(|d| (d.at, d.meta.id))
            .collect()
    }

    fn trash_max(&self) -> usize {
        self.keep_deleted_max.clamp(1, caps::ITEMS_PER_GROUP)
    }

    /// Only after the person's yes (a delete, or a change whose sheet said
    /// so): an unverified op never erases anything.
    fn make_room(&mut self, user: &str, persona: &str, class: Class) -> Result<(), Error> {
        let mut here = self.trash_of(user, persona, class);
        let max = self.trash_max();
        if here.len() < max {
            return Ok(());
        }
        here.sort();
        let trash = deleted_recipient();
        let Some(store) = self.stores.get_mut(user) else { return Err(Error::Locked) };
        for (_, id) in &here[..=here.len() - max] {
            store.delete(id, &Access { persona, recipient: &trash })?;
        }
        Ok(())
    }

    /// A new value for `m` keeps the old one in Recently deleted, once in
    /// 30 days: the first previous value is the one kept.
    fn keeps(&self, user: &str, m: &ItemMeta, new_value: bool) -> Keeps {
        if !new_value {
            return Keeps::Nothing;
        }
        let trash = self.deleted_items(user);
        if trash.iter().any(|d| d.prev_of == Some(m.id)) {
            return Keeps::Nothing;
        }
        let here = trash.iter().filter(|d| d.meta.persona == m.persona && d.meta.class == m.class).count();
        if here >= self.trash_max() { Keeps::OldAndEvicts } else { Keeps::Old }
    }

    /// One page of rows, in `(key, id)` order: those after `after`, as many
    /// as fit in one reply frame. `more` says ask again after the last one;
    /// a row deleted or added between pages moves no other row.
    fn write_page<T>(rows: &mut Vec<T>, after: Option<(u64, [u8; 16])>, key: impl Fn(&T) -> (u64, [u8; 16]), row: impl Fn(&mut Writer, &T)) -> Vec<u8> {
        rows.sort_by_key(&key);
        let from = after.map_or(0, |a| rows.partition_point(|t| key(t) <= a));
        let mut body = Writer::new();
        let mut n = 0usize;
        for t in &rows[from..] {
            let mut one = Writer::new();
            row(&mut one, t);
            if n == pw_op::MAX_LIST || 5 + body.buf.len() + one.buf.len() > PAGE_BYTES {
                break;
            }
            body.raw(&one.buf);
            n += 1;
        }
        let more = from + n < rows.len();
        let mut w = Writer::new();
        w.u32(n as u32);
        w.u8(u8::from(more));
        w.raw(&body.buf);
        w.buf
    }

    fn list_row(w: &mut Writer, (id, rcp, account, created, updated, flags): &(ItemId, String, String, u64, u64, u8)) {
        w.raw(&id.0);
        w.str(rcp);
        w.str(account);
        w.u64(*created);
        w.u64(*updated);
        w.u8(*flags);
    }

    /// Which sign-ins share a value with another: worked out at a listing's
    /// first page, kept for its later pages ([`REUSED_FOR`]).
    fn reused(&mut self, user: &str, items: &[ItemMeta], first_page: bool) -> Result<std::collections::HashSet<ItemId>, Error> {
        if !first_page {
            if let Some((at, ids)) = self.pw_reused.get(user) {
                if at.elapsed() < REUSED_FOR {
                    return Ok(ids.clone());
                }
            }
        }
        let Some(store) = self.stores.get(user) else { return Err(Error::Locked) };
        // Equal values, compared by a hash under a key made for this
        // listing only; values are dropped (and zeroed) as soon as hashed.
        let key = LockedBuf::random(32).map_err(Error::Io)?;
        let mut hashes: Vec<(ItemId, [u8; 32])> = Vec::with_capacity(items.len());
        for m in items {
            if m.class == Class::VerifyEachUse {
                continue;
            }
            let who = Access { persona: &m.persona, recipient: &m.recipient };
            if let Ok((_, v)) = store.release(&m.id, &who, None) {
                let mut h = Sha256::new();
                h.update(key.as_ref());
                h.update(v.as_ref());
                hashes.push((m.id, h.finalize().into()));
            }
        }
        let ids: std::collections::HashSet<ItemId> =
            hashes.iter().filter(|(_, h)| hashes.iter().filter(|(_, o)| o == h).count() > 1).map(|(id, _)| *id).collect();
        self.pw_reused.insert(user.to_string(), (std::time::Instant::now(), ids.clone()));
        Ok(ids)
    }

    fn pw_list(&mut self, user: &str, after: Option<(u64, [u8; 16])>) -> Reply {
        if !self.stores.contains_key(user) {
            return reply(status::LOCKED);
        }
        let items = self.sign_ins(user);
        let reused = tri!(self.reused(user, &items, after.is_none()));
        let mut rows: Vec<_> = items.iter().filter_map(|m| {
            let flags = if reused.contains(&m.id) { pw_op::REUSED } else { 0 }
                | if m.class == Class::VerifyEachUse { pw_op::VERIFY_EACH_USE } else { 0 }
                | if is_app_persona(&m.persona) { pw_op::APP_SERVER } else { 0 };
            Some((m.id, recipient_text(&m.recipient)?, m.account.clone(), m.created, m.updated, flags))
        }).collect();
        ok(Self::write_page(&mut rows, after, |r| (r.3, r.0 .0), Self::list_row))
    }

    fn pw_deleted(&self, user: &str, after: Option<(u64, [u8; 16])>) -> Reply {
        let items = self.deleted_items(user);
        let mut rows: Vec<_> = items.iter().filter_map(|d| {
            let flags = if is_app_persona(&d.meta.persona) { pw_op::APP_SERVER } else { 0 };
            Some((d.meta.id, recipient_text(&d.from)?, d.meta.account.clone(), d.meta.created, d.at, flags))
        }).collect();
        ok(Self::write_page(&mut rows, after, |r| (r.4, r.0 .0), Self::list_row))
    }

    fn pw_passkeys(&self, user: &str, after: Option<(u64, [u8; 16])>) -> Reply {
        let Some(store) = self.stores.get(user) else { return reply(status::LOCKED) };
        let mut keys: Vec<(ItemMeta, String)> = tri!(store.list_persona(PERSONA, &|r| matches!(r, Recipient::RpId(_))))
            .into_iter()
            .filter(|m| matches!(m.kind, Kind::P256 | Kind::DeviceBoundP256))
            .filter_map(|m| match &m.recipient {
                Recipient::RpId(rp) => {
                    let rp = rp.clone();
                    Some((m, rp))
                }
                _ => None,
            })
            .collect();
        ok(Self::write_page(&mut keys, after, |(m, _)| (m.created, m.id.0), |w, (m, rp)| {
            w.raw(&m.id.0);
            w.str(rp);
            w.str(&m.account);
            w.u64(m.created);
        }))
    }

    fn pw_set(&mut self, user: &str, r: &mut Reader<'_>, verified: bool, item: &mut Option<ItemId>) -> Reply {
        let parsed = (|| {
            let new = match r.u8()? {
                0 => false,
                1 => true,
                _ => return Err(Error::BadInput("new")),
            };
            let id = if new { None } else { Some(ItemId(r.array::<16>()?)) };
            let to = r.str(caps::HOST + 128)?.to_string();
            let account = r.str(caps::ACCOUNT)?.to_string();
            let value = match r.u8()? {
                0 if !new => None,
                1 => Some(Some(LockedBuf::from_slice(r.bytes(pw_op::MAX_VALUE)?).map_err(Error::Io)?)),
                2 => Some(None),
                _ => return Err(Error::BadInput("value")),
            };
            r.end()?;
            Ok::<_, Error>((id, to, account, value))
        })();
        let Ok((id, to_text, account, value)) = parsed else { return malformed() };
        if account.is_empty() || account.chars().any(char::is_control) {
            return malformed();
        }
        if let Some(Some(v)) = &value {
            if v.as_ref().is_empty() || v.as_ref().iter().any(u8::is_ascii_control) {
                return malformed();
            }
        }
        let value = match value {
            Some(None) => Some(tri!(generate_password())),
            Some(Some(v)) => Some(v),
            None => None,
        };
        let Some(id) = id else {
            let Some(to) = parse_recipient(&to_text) else { return malformed() };
            let Some(persona) = persona_of(&to) else { return malformed() };
            let Some(v) = value else { return malformed() };
            tri!(self.ensure_persona_secret(user, persona));
            let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
            let m = tri!(store.add(NewItem {
                persona, recipient: to, class: Class::WhileUnlocked, kind: Kind::Password,
                provenance: Provenance::UserTyped, account: &account, scope: b"", value: v.as_ref(),
            }));
            *item = Some(m.id);
            return ok(m.id.0.to_vec());
        };
        *item = Some(id);
        let Some(m) = self.find_sign_in(user, &id) else { return reply(status::DENIED) };
        // The same text keeps the recipient; anything else is a new site,
        // which is a way to fill the password somewhere else.
        let to = if recipient_text(&m.recipient).as_deref() == Some(to_text.as_str()) {
            m.recipient.clone()
        } else {
            match parse_recipient(&to_text) {
                // A site's sign-in can't become an app's, or an app server's
                // anything else.
                Some(to) if persona_of(&to) == Some(m.persona.as_str()) => to,
                _ => return malformed(),
            }
        };
        let moving = m.recipient != to;
        if value.is_none() && !moving && account == m.account {
            return ok(id.0.to_vec());
        }
        let keeps = self.keeps(user, &m, value.is_some());
        if (moving || m.class == Class::VerifyEachUse || keeps == Keeps::OldAndEvicts) && !verified {
            return reply(status::NEEDS_VERIFICATION);
        }
        let who = Access { persona: &m.persona, recipient: &m.recipient };
        if keeps != Keeps::Nothing {
            // The old password goes to Recently deleted, not away.
            tri!(self.make_room(user, &m.persona, m.class));
            let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
            let uv = (m.class == Class::VerifyEachUse).then(arca_store::UserVerified::vouched_by_vestibulum);
            let (_, old) = tri!(store.release(&id, &who, uv));
            let scope = deleted_scope((self.clock)(), &m.recipient, &m.scope, Some(&id));
            tri!(store.add(NewItem {
                persona: &m.persona, recipient: deleted_recipient(), class: m.class, kind: Kind::Password,
                provenance: m.provenance, account: &m.account, scope: &scope, value: old.as_ref(),
            }));
        }
        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
        if moving {
            tri!(store.rehome_with(&id, &who, &to, &m.scope, Some(&account), value.as_ref().map(|v| v.as_ref())));
            self.handles.drop_item(&id);
        } else {
            match value {
                Some(v) => {
                    tri!(store.update(&id, &who, v.as_ref(), Some(&account)));
                }
                None => {
                    let uv = (m.class == Class::VerifyEachUse).then(arca_store::UserVerified::vouched_by_vestibulum);
                    let (_, v) = tri!(store.release(&id, &who, uv));
                    tri!(store.update(&id, &who, v.as_ref(), Some(&account)));
                }
            }
        }
        ok(id.0.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_as_text_and_back() {
        let site = parse_recipient("https://mail.example.com").unwrap();
        assert_eq!(recipient_text(&site).as_deref(), Some("https://mail.example.com"));
        assert_eq!(recipient_text(&parse_recipient("https://h.example:8443").unwrap()).as_deref(), Some("https://h.example:8443"));
        let app = format!("app:{}/org.example.mail", "07".repeat(32));
        assert_eq!(recipient_text(&parse_recipient(&app).unwrap()), Some(app));
        for bad in ["http://mail.example.com", "https://com", "https://co.uk", "https://Mail.example", "https://a.example/x", "app:07/x", "https://"] {
            assert!(parse_recipient(bad).is_none(), "{bad}");
        }
        assert!(Recipient::service(pw_op::DELETED).is_ok(), "Recently deleted's recipient is a valid service name");
        let s = deleted_scope(5, &site, b"sc", None);
        assert_eq!(read_deleted(&s), Some((5, site.clone(), b"sc".to_vec(), None)));
        let s = deleted_scope(5, &site, b"sc", Some(&ItemId([3; 16])));
        assert_eq!(read_deleted(&s), Some((5, site, b"sc".to_vec(), Some(ItemId([3; 16])))));
        assert_eq!(read_deleted(b"scope"), None);
    }
}
