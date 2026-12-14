//! Tabula — the clipboard service (docs/spec/tabula.md).
//!
//! - [`proto`]: the `CLASS_CLIPBOARD` wire.
//! - [`gate`]: proof of a user gesture. Every copy, cut and paste spends
//!   an activation token that frescod minted for a press in the caller's
//!   own focused window; Tabula checks it with frescod and never with the
//!   app. Without a reachable frescod, [`gate::DenyAll`] refuses
//!   everything: the service fails closed.
//! - [`store`]: the one entry, its limits, sensitive entries, the audit
//!   log. Content is bytes: Tabula never parses or converts it.
//! - [`personas`]: whose persona an entry is in, and whether a paste or
//!   drop may take it across (personas.md §6): off unless the person's
//!   switch for clipboard crossings is on.
//! - [`server`]: one client connection.

pub mod proto {
    use serde::{Deserialize, Serialize};

    pub use aqueduct::classes::CLASS_CLIPBOARD as CLASS;
    pub use fresco_protocol::activation::Token;

    pub mod op {
        pub const SET: u16 = 0x01;
        pub const OFFERS: u16 = 0x02;
        pub const GET: u16 = 0x03;
        pub const CLEAR: u16 = 0x04;
        /// Hold a drag's payload until a drop (§4).
        pub const DRAG_BEGIN: u16 = 0x10;
        /// Take a drop's payload, once.
        pub const DROP_GET: u16 = 0x11;
        /// The source gives up its drag.
        pub const DRAG_CANCEL: u16 = 0x12;
        /// Pushed to every client when the entry changes.
        pub const EV_CHANGED: u16 = 0x80;
    }

    /// One format of an entry: its type and the CAS hash of its bytes. On
    /// `SET` the bytes must have been uploaded on this connection first
    /// (proven possession, aqueduct.md §6.6); on `GET` Tabula uploads them
    /// to the client before replying.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Format {
        pub mime: String,
        pub hash: aqueduct::Hash,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Set {
        pub token: Token,
        pub formats: Vec<Format>,
        /// A password or other secret (Arca sets it): cleared after
        /// [`crate::store::SENSITIVE_SECS`], offered as `text/plain` only.
        pub sensitive: bool,
        /// The app the entry is copied for: Monstrator's Copy address
        /// (personas.md §6) copies for the app that asked, so the entry is
        /// in that app's persona. Taken only from a uid Tabula trusts with
        /// it ([`crate::server::Shared::for_others`]); `None` for everyone else.
        pub for_uid: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Get {
        pub token: Token,
        /// Wanted formats, most wanted first.
        pub accept: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DragBegin {
        /// The press that started the drag (purpose `DRAG`).
        pub token: Token,
        pub formats: Vec<Format>,
    }

    /// `token` is the `DROP` token frescod sent the target with `EV_DROP`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DropGet {
        pub token: Token,
        pub accept: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DragCancel {
        pub drag_id: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Clear {
        pub token: Token,
    }

    /// Why a request was refused (also what the audit log records).
    pub mod refusal {
        /// The token did not prove a gesture (frescod's reason follows
        /// in `detail`).
        pub const NO_GESTURE: u8 = 1;
        /// A format names bytes this connection never uploaded.
        pub const NOT_UPLOADED: u8 = 2;
        pub const TOO_MANY_FORMATS: u8 = 3;
        pub const BAD_MIME: u8 = 4;
        pub const TOO_BIG: u8 = 5;
        pub const MALFORMED: u8 = 6;
        pub const NO_FORMATS: u8 = 7;
        pub const DUPLICATE_MIME: u8 = 8;
        /// No such drag, or it was dropped, cancelled or timed out.
        pub const NO_DRAG: u8 = 9;
        /// The entry was copied in another persona, and the person's
        /// switch for clipboard crossings between the two is off
        /// (personas.md §6). Also: `for_uid` from a caller not trusted
        /// with it.
        pub const OTHER_PERSONA: u8 = 10;
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Reply {
        Ok,
        /// The drag's id, to hand to frescod's drag begin.
        Dragging { drag_id: u64 },
        Offers { formats: Vec<String>, generation: u64 },
        /// The format chosen from `accept`; its bytes were uploaded to the
        /// client just before this reply.
        Got { format: Format },
        /// Nothing on the clipboard in an accepted format.
        Empty,
        Refused { reason: u8, detail: u8 },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Changed {
        pub generation: u64,
    }
}

pub mod gate {
    use fresco_protocol::activation::{Consume, ConsumeResult, Note, Token};

    /// Proof of a user gesture: frescod's `ACTIVATION_CONSUME`.
    pub trait Gate: Send {
        fn consume(&mut self, c: Consume) -> ConsumeResult;
        /// A strip note over the window a paste or drop press was just
        /// spent for (frescod's `NOTE`, personas.md §6). Whether it shows.
        fn note(&mut self, _n: Note) -> bool {
            false
        }
        /// Bring forward `uid`'s top window: allowed once per `LINK` or
        /// `ACTION` press this broker spent in the last two minutes.
        fn raise(&mut self, _uid: u32) -> bool {
            false
        }
    }

    /// No frescod: refuse everything.
    pub struct DenyAll;

    impl Gate for DenyAll {
        fn consume(&mut self, _: Consume) -> ConsumeResult {
            ConsumeResult::Refused { reason: fresco_protocol::activation::refusal::NOT_ALLOWED }
        }
    }

    /// frescod's activation socket (only `_tabula` and the other
    /// allowlisted brokers can reach it). A broken connection refuses.
    pub struct Frescod {
        conn: Option<aqueduct::Connection>,
        path: std::path::PathBuf,
    }

    impl Frescod {
        pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
            Self { conn: None, path: path.into() }
        }

        fn ask<Q: serde::Serialize, A: serde::de::DeserializeOwned>(&mut self, op: u16, q: &Q) -> std::io::Result<A> {
            use aqueduct::flag;
            if self.conn.is_none() {
                self.conn = Some(aqueduct::Connection::connect(&self.path)?);
            }
            let conn = self.conn.as_mut().unwrap();
            let payload = postcard::to_stdvec(q).map_err(invalid)?;
            conn.send_message(aqueduct::classes::CLASS_DISPLAY, op, flag::RESPONSE_EXPECTED, &payload)?;
            conn.set_read_timeout(Some(std::time::Duration::from_millis(500)))?;
            let m = conn.recv_message()?;
            if m.op != op || m.flags & flag::IS_RESPONSE == 0 {
                return Err(invalid("unexpected reply"));
            }
            postcard::from_bytes(&m.payload).map_err(invalid)
        }
    }

    impl Frescod {
        /// Forum only (tabula.md §2.4): spend Forum's own press to mint a
        /// `GRANTED` press for `for_uid`, e.g. a click on a notification's
        /// action for the app that posted it.
        pub fn grant(&mut self, g: fresco_protocol::activation::Grant) -> fresco_protocol::activation::GrantResult {
            match self.ask(fresco_protocol::activation::op::GRANT, &g) {
                Ok(r) => r,
                Err(_) => {
                    self.conn = None;
                    fresco_protocol::activation::GrantResult::Refused { reason: fresco_protocol::activation::refusal::NOT_ALLOWED }
                }
            }
        }
    }

    fn invalid<E: std::fmt::Display>(e: E) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
    }

    impl Gate for Frescod {
        fn consume(&mut self, c: Consume) -> ConsumeResult {
            match self.ask(fresco_protocol::activation::op::CONSUME, &c) {
                Ok(r) => r,
                Err(_) => {
                    self.conn = None;
                    ConsumeResult::Refused { reason: fresco_protocol::activation::refusal::NOT_ALLOWED }
                }
            }
        }

        fn raise(&mut self, uid: u32) -> bool {
            match self.ask::<_, fresco_protocol::activation::RaiseResult>(fresco_protocol::activation::op::RAISE, &fresco_protocol::activation::Raise { uid }) {
                Ok(r) => matches!(r, fresco_protocol::activation::RaiseResult::Ok { .. }),
                Err(_) => {
                    self.conn = None;
                    false
                }
            }
        }

        fn note(&mut self, n: Note) -> bool {
            match self.ask::<_, fresco_protocol::activation::NoteResult>(fresco_protocol::activation::op::NOTE, &n) {
                Ok(r) => r == fresco_protocol::activation::NoteResult::Ok,
                Err(_) => {
                    self.conn = None;
                    false
                }
            }
        }
    }

    /// A stand-in for frescod in tests: mint tokens for a uid and kind,
    /// consume them with frescod's rules (one use, 1 s, same uid, kind
    /// fits the purpose). Clones share one table, so a test keeps a handle
    /// to mint with while the server holds another.
    #[derive(Clone, Default)]
    pub struct Fake(std::sync::Arc<std::sync::Mutex<FakeTable>>);

    #[derive(Default)]
    pub struct FakeTable {
        live: std::collections::HashMap<Token, (u32, u8, std::time::Instant, u64)>,
        next: u64,
        notes: Vec<Note>,
        raises: Vec<u32>,
    }

    impl Fake {
        pub fn mint(&self, uid: u32, kind: u8) -> Token {
            let mut t = self.0.lock().unwrap();
            t.next += 1;
            let mut tok = [0u8; 16];
            tok[..8].copy_from_slice(&t.next.to_le_bytes());
            tok[8] = 0xa5;
            t.live.insert(tok, (uid, kind, std::time::Instant::now(), 0));
            tok
        }

        /// What frescod does on a drop: a `DROP` token for the window's
        /// uid, bound to the drag.
        pub fn mint_drop(&self, uid: u32, drag_id: u64) -> Token {
            let tok = self.mint(uid, fresco_protocol::activation::kind::DROP);
            self.0.lock().unwrap().live.get_mut(&tok).unwrap().3 = drag_id;
            tok
        }

        /// The strip notes asked for so far.
        pub fn notes(&self) -> Vec<Note> {
            self.0.lock().unwrap().notes.clone()
        }

        /// The uids whose windows were raised so far.
        pub fn raised(&self) -> Vec<u32> {
            self.0.lock().unwrap().raises.clone()
        }

        /// Age a token past its lifetime.
        pub fn expire(&self, tok: &Token) {
            if let Some(e) = self.0.lock().unwrap().live.get_mut(tok) {
                e.2 -= std::time::Duration::from_secs(2);
            }
        }
    }

    impl Gate for Fake {
        fn consume(&mut self, c: Consume) -> ConsumeResult {
            use fresco_protocol::activation::{kind, purpose, refusal};
            // Like frescod (tabula.md §2.5): a refused consume does not
            // spend the token, so a wrong presenter cannot burn it.
            let mut t = self.0.lock().unwrap();
            let Some(&(uid, k, at, drag_id)) = t.live.get(&c.token) else {
                return ConsumeResult::Refused { reason: refusal::UNKNOWN };
            };
            if at.elapsed() > std::time::Duration::from_secs(1) {
                return ConsumeResult::Refused { reason: refusal::EXPIRED };
            }
            if uid != c.presenter_uid {
                return ConsumeResult::Refused { reason: refusal::WRONG_UID };
            }
            let fits = match c.purpose {
                purpose::COPY | purpose::PASTE => k == kind::BUTTON || k == kind::KEY || k == kind::GRANTED,
                purpose::DROP => k == kind::DROP,
                // A press Forum's trusted UI granted to the app (§2.4).
                purpose::SHARE | purpose::ACTION => k == kind::BUTTON || k == kind::GRANTED,
                _ => k == kind::BUTTON,
            };
            if !fits {
                return ConsumeResult::Refused { reason: refusal::WRONG_KIND };
            }
            t.live.remove(&c.token);
            ConsumeResult::Ok { window_id: 1, kind: k, minted_ns: 0, drag_id }
        }

        fn note(&mut self, n: Note) -> bool {
            self.0.lock().unwrap().notes.push(n);
            true
        }

        fn raise(&mut self, uid: u32) -> bool {
            self.0.lock().unwrap().raises.push(uid);
            true
        }
    }
}

pub mod personas {
    //! Whose side an entry is on. Read from the launch registry by uid,
    //! never from the app (personas.md §3, §7).

    use crate::proto::refusal;

    /// Where a uid stands.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Side {
        /// A system service, outside every persona.
        System,
        /// One of `person`'s apps (or their own login), in `persona`
        /// (`None`: Personal).
        Person { person: String, persona: Option<String> },
    }

    pub trait Personas: Send {
        fn side(&self, uid: u32) -> Side;
        /// Whether `person`'s switch lets clipboard entries cross from
        /// `from` to `to`.
        fn may_cross(&self, person: &str, from: Option<&str>, to: Option<&str>) -> bool;
    }

    /// Whether `taker` may take an entry `owner` copied: system services
    /// and the same persona always; another persona of the same person
    /// with their switch; another person never.
    pub fn may_take(p: &dyn Personas, owner: &Side, taker: &Side) -> Result<(), u8> {
        match (owner, taker) {
            (Side::System, _) | (_, Side::System) => Ok(()),
            (Side::Person { person: a, persona: f }, Side::Person { person: b, persona: t }) => {
                if a == b && (f == t || p.may_cross(a, f.as_deref(), t.as_deref())) {
                    Ok(())
                } else {
                    Err(refusal::OTHER_PERSONA)
                }
            }
        }
    }

    /// From the launch registry (`TABULA_REGISTRY`, default portcullis's)
    /// and each person's policy, read afresh on each question: a persona
    /// launched or a switch turned a moment ago counts.
    pub struct Registry {
        pub registry: String,
        /// Where a person's policy is (`None`: `/var/db/atrium/<person>/policy.toml`).
        pub policy_dir: Option<std::path::PathBuf>,
    }

    impl Default for Registry {
        fn default() -> Self {
            Registry {
                registry: std::env::var("TABULA_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into()),
                policy_dir: None,
            }
        }
    }

    impl Personas for Registry {
        fn side(&self, uid: u32) -> Side {
            if let Ok(r) = portcullis_peer::AppRegistry::load(&self.registry) {
                if let (Some((person, _)), Some(persona)) = (r.resolve(uid), r.persona(uid)) {
                    return Side::Person { person: person.into(), persona: persona.map(str::to_string) };
                }
            }
            // A person's own login (a terminal, a shell): Personal.
            match portcullis_peer::username(uid) {
                Some(u) if (1000..portcullis_peer::APP_UID_BASE).contains(&uid) => Side::Person { person: u, persona: None },
                _ => Side::System,
            }
        }

        fn may_cross(&self, person: &str, from: Option<&str>, to: Option<&str>) -> bool {
            let path = match &self.policy_dir {
                Some(d) => d.join(person).join("policy.toml"),
                None => portcullis_policy::Policy::user_path(person),
            };
            portcullis_policy::Policy::load(&path).is_ok_and(|p| p.may_cross(from, to, "clipboard"))
        }
    }

    /// For tests: sides by uid, crossings as (person, from, to).
    #[derive(Default)]
    pub struct Fixed {
        pub sides: std::collections::HashMap<u32, Side>,
        pub crossings: Vec<(String, Option<String>, Option<String>)>,
    }

    impl Personas for Fixed {
        fn side(&self, uid: u32) -> Side {
            self.sides.get(&uid).cloned().unwrap_or(Side::System)
        }
        fn may_cross(&self, person: &str, from: Option<&str>, to: Option<&str>) -> bool {
            self.crossings.iter().any(|(p, f, t)| p == person && f.as_deref() == from && t.as_deref() == to)
        }
    }
}

pub mod store {
    use std::time::{Duration, Instant};

    use crate::personas::Side;
    use crate::proto::refusal;

    pub const MAX_FORMATS: usize = 16;
    pub const MAX_MIME: usize = 127;
    /// Per format: what one aqueduct upload carries.
    pub const MAX_FORMAT_BYTES: usize = aqueduct::MAX_PAYLOAD as usize;
    /// Per entry.
    pub const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;
    pub const SENSITIVE_SECS: u64 = 60;
    pub const AUDIT_KEEP: usize = 1024;

    /// `type/subtype` in `[a-z0-9.+-]`, nothing else (no parameters): a
    /// format name is a label, never parsed further.
    pub fn valid_mime(m: &str) -> bool {
        if m.is_empty() || m.len() > MAX_MIME {
            return false;
        }
        let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '+' | '-');
        let Some((a, b)) = m.split_once('/') else { return false };
        !a.is_empty() && !b.is_empty() && a.chars().all(ok) && b.chars().all(ok)
    }

    #[derive(Debug, Clone)]
    struct Entry {
        formats: Vec<(String, Vec<u8>)>,
        owner: u32,
        side: Side,
        sensitive: bool,
        at: Instant,
    }

    /// Who did what (uids and times, never contents).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Audit {
        pub uid: u32,
        pub op: u16,
        /// 0 = done, else a `proto::refusal`.
        pub outcome: u8,
        pub at: Instant,
    }

    /// A drag not yet dropped lives this long.
    pub const DRAG_SECS: u64 = 60;

    #[derive(Debug, Clone)]
    struct Drag {
        owner: u32,
        side: Side,
        formats: Vec<(String, Vec<u8>)>,
        at: Instant,
    }

    #[derive(Debug, Default)]
    pub struct Store {
        entry: Option<Entry>,
        /// Pending drags by id; one per source uid.
        drags: std::collections::HashMap<u64, Drag>,
        next_drag: u64,
        pub generation: u64,
        audit: std::collections::VecDeque<Audit>,
    }

    impl Store {
        pub fn new() -> Self { Self::default() }

        pub fn audit(&self) -> impl Iterator<Item = &Audit> { self.audit.iter() }

        pub fn record(&mut self, uid: u32, op: u16, outcome: u8, at: Instant) {
            if self.audit.len() == AUDIT_KEEP {
                self.audit.pop_front();
            }
            self.audit.push_back(Audit { uid, op, outcome, at });
        }

        /// Check an entry before any gesture is spent on it.
        pub fn validate(formats: &[(String, usize)]) -> Result<(), u8> {
            if formats.is_empty() {
                return Err(refusal::NO_FORMATS);
            }
            if formats.len() > MAX_FORMATS {
                return Err(refusal::TOO_MANY_FORMATS);
            }
            let mut total = 0usize;
            for (i, (m, n)) in formats.iter().enumerate() {
                if !valid_mime(m) {
                    return Err(refusal::BAD_MIME);
                }
                if formats[..i].iter().any(|(o, _)| o == m) {
                    return Err(refusal::DUPLICATE_MIME);
                }
                if *n > MAX_FORMAT_BYTES {
                    return Err(refusal::TOO_BIG);
                }
                total = total.saturating_add(*n);
            }
            if total > MAX_ENTRY_BYTES {
                return Err(refusal::TOO_BIG);
            }
            Ok(())
        }

        /// Replace the entry (the caller has validated it and spent a
        /// gesture).
        pub fn set(&mut self, owner: u32, side: Side, formats: Vec<(String, Vec<u8>)>, sensitive: bool, now: Instant) {
            let formats = if sensitive {
                // A secret is offered as text only, whatever else came with it.
                formats.into_iter().filter(|(m, _)| m == "text/plain").collect()
            } else {
                formats
            };
            self.entry = Some(Entry { formats, owner, side, sensitive, at: now });
            self.generation += 1;
        }

        pub fn clear(&mut self) {
            if self.entry.take().is_some() {
                self.generation += 1;
            }
        }

        /// Drop a sensitive entry past its time. Returns whether it did.
        pub fn expire(&mut self, now: Instant) -> bool {
            let old = self.entry.as_ref().is_some_and(|e| {
                e.sensitive && now.saturating_duration_since(e.at) >= Duration::from_secs(SENSITIVE_SECS)
            });
            if old {
                self.clear();
            }
            old
        }

        /// Format names only.
        pub fn offers(&mut self, now: Instant) -> Vec<String> {
            self.expire(now);
            self.entry.as_ref().map(|e| e.formats.iter().map(|(m, _)| m.clone()).collect()).unwrap_or_default()
        }

        /// The first of `accept` the entry has.
        pub fn get(&mut self, accept: &[String], now: Instant) -> Option<(String, Vec<u8>)> {
            self.expire(now);
            let e = self.entry.as_ref()?;
            accept.iter().find_map(|a| e.formats.iter().find(|(m, _)| m == a).cloned())
        }

        /// The first of `accept` the entry has, if `may` lets the caller take
        /// it from the entry's side; expires stale sensitive entries first so an
        /// expired secret never leaks its origin via a persona refusal.
        pub fn get_for(
            &mut self,
            accept: &[String],
            now: Instant,
            may: impl FnOnce(&Side) -> Result<(), u8>,
        ) -> Result<Option<(String, Vec<u8>)>, u8> {
            self.expire(now);
            let Some(e) = self.entry.as_ref() else {
                return Ok(None);
            };
            may(&e.side)?;
            Ok(accept.iter().find_map(|a| e.formats.iter().find(|(m, _)| m == a).cloned()))
        }

        pub fn owner(&self) -> Option<u32> { self.entry.as_ref().map(|e| e.owner) }

        /// The side the entry was copied on.
        pub fn side(&self) -> Option<&Side> { self.entry.as_ref().map(|e| &e.side) }

        /// Hold a drag's payload. A source has one drag at a time: a new
        /// one replaces its old one.
        pub fn drag_begin(&mut self, owner: u32, side: Side, formats: Vec<(String, Vec<u8>)>, now: Instant) -> u64 {
            self.drags.retain(|_, d| d.owner != owner && now.saturating_duration_since(d.at) < Duration::from_secs(DRAG_SECS));
            self.next_drag += 1;
            self.drags.insert(self.next_drag, Drag { owner, side, formats, at: now });
            self.next_drag
        }

        /// Release a dropped drag's payload in the first accepted format,
        /// if `may` lets the drop take it from the drag's side; the drag is
        /// gone either way.
        pub fn drop_take(&mut self, drag_id: u64, accept: &[String], now: Instant, may: impl FnOnce(&Side) -> Result<(), u8>) -> Result<Option<(String, Vec<u8>)>, u8> {
            let d = self.drags.remove(&drag_id).ok_or(refusal::NO_DRAG)?;
            if now.saturating_duration_since(d.at) >= Duration::from_secs(DRAG_SECS) {
                return Err(refusal::NO_DRAG);
            }
            may(&d.side)?;
            Ok(accept.iter().find_map(|a| d.formats.iter().find(|(m, _)| m == a).cloned()))
        }

        /// Only its source can cancel a drag.
        pub fn drag_cancel(&mut self, owner: u32, drag_id: u64) -> bool {
            match self.drags.get(&drag_id) {
                Some(d) if d.owner == owner => self.drags.remove(&drag_id).is_some(),
                _ => false,
            }
        }

        pub fn pending_drags(&self) -> usize { self.drags.len() }
    }
}

pub mod server {
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use aqueduct::{flag, Connection, Message};
    use fresco_protocol::activation::{purpose, Consume, ConsumeResult};

    use crate::gate::Gate;
    use crate::personas::{may_take, Personas, Registry, Side};
    use crate::proto::{self, op, refusal, Format, Reply};
    use crate::store::{self, Store};

    /// Shared by every connection.
    pub struct Shared {
        pub store: Mutex<Store>,
        pub gate: Mutex<Box<dyn Gate>>,
        pub personas: Mutex<Box<dyn Personas>>,
        /// The uids that may copy for another app (`Set::for_uid`):
        /// monstratord, for Copy address (`TABULA_FOR_OTHERS`, default
        /// `_monstrator`, 65038).
        pub for_others: Vec<u32>,
    }

    impl Shared {
        pub fn new(gate: Box<dyn Gate>) -> Arc<Self> {
            let for_others = std::env::var("TABULA_FOR_OTHERS").unwrap_or_else(|_| "65038".into())
                .split(',').filter_map(|u| u.trim().parse().ok()).collect();
            Self::with_personas(gate, Box::new(Registry::default()), for_others)
        }

        pub fn with_personas(gate: Box<dyn Gate>, personas: Box<dyn Personas>, for_others: Vec<u32>) -> Arc<Self> {
            Arc::new(Self { store: Mutex::new(Store::new()), gate: Mutex::new(gate), personas: Mutex::new(personas), for_others })
        }

        fn side(&self, uid: u32) -> Side {
            self.personas.lock().unwrap().side(uid)
        }

        /// Whether `taker` may take what was copied on `owner`'s side.
        fn may_take(&self, owner: &Side, taker: u32) -> Result<(), u8> {
            let p = self.personas.lock().unwrap();
            let t = p.side(taker);
            may_take(p.as_ref(), owner, &t)
        }

        /// A paste or drop of `owner`'s entry was refused to `taker`: the
        /// strip over `window` notes the persona it was copied in, when
        /// it is the same person's (another person's is never named).
        fn note_refused(&self, owner: &Side, taker: u32, window: u32) {
            let t = self.personas.lock().unwrap().side(taker);
            if let (Side::Person { person: a, persona }, Side::Person { person: b, .. }) = (owner, &t) {
                if a == b {
                    let persona = persona.clone().unwrap_or_else(|| "personal".into());
                    let n = fresco_protocol::activation::Note { window_id: window, kind: fresco_protocol::activation::note::COPIED_IN, persona };
                    if !self.gate.lock().unwrap().note(n) {
                        eprintln!("tabulad: frescod did not show the strip note");
                    }
                }
            }
        }
    }

    /// Serve one client until it hangs up. `uid` is the kernel's answer
    /// for the peer (`portcullis_peer::uid_gid`), never the client's claim.
    pub fn serve(mut conn: Connection, uid: u32, shared: Arc<Shared>) -> io::Result<()> {
        // Room for one entry's uploads.
        conn.set_cache_cap(store::MAX_ENTRY_BYTES + store::MAX_FORMAT_BYTES);
        let mut seen = shared.store.lock().unwrap().generation;
        loop {
            // Wake now and then to tell this client the entry changed:
            // events go out on this thread, so they never interleave with
            // a reply.
            let m = conn.recv_message_or_timeout(Duration::from_millis(100))?;
            let now_gen = {
                let mut s = shared.store.lock().unwrap();
                s.expire(Instant::now());
                s.generation
            };
            if now_gen != seen {
                seen = now_gen;
                let ev = postcard::to_stdvec(&proto::Changed { generation: now_gen }).unwrap();
                conn.send_message(proto::CLASS, op::EV_CHANGED, flag::ASYNC_EVENT, &ev)?;
            }
            let Some(m) = m else { continue };
            if m.opcode_class != proto::CLASS {
                continue;
            }
            let reply = handle(&mut conn, uid, &shared, &m);
            let gen_after = shared.store.lock().unwrap().generation;
            // The caller learns of its own change from the reply.
            seen = gen_after;
            let payload = postcard::to_stdvec(&reply).unwrap();
            conn.send_message(proto::CLASS, m.op, flag::IS_RESPONSE, &payload)?;
        }
    }

    /// The press spent; its window.
    fn gesture(shared: &Shared, uid: u32, token: proto::Token, p: u8) -> Result<u32, Reply> {
        let r = shared.gate.lock().unwrap().consume(Consume { token, presenter_uid: uid, purpose: p });
        match r {
            ConsumeResult::Ok { window_id, .. } => Ok(window_id),
            ConsumeResult::Refused { reason } => Err(Reply::Refused { reason: refusal::NO_GESTURE, detail: reason }),
        }
    }

    fn handle(conn: &mut Connection, uid: u32, shared: &Shared, m: &Message) -> Reply {
        let now = Instant::now();
        let reply = handle_inner(conn, uid, shared, m, now);
        let outcome = match &reply {
            Reply::Refused { reason, .. } => *reason,
            _ => 0,
        };
        if m.op != op::OFFERS {
            shared.store.lock().unwrap().record(uid, m.op, outcome, now);
        }
        reply
    }

    /// The bytes of `formats`, all of which must have been uploaded on
    /// this connection (no naming content by hash, aqueduct.md §6.6),
    /// checked against the limits.
    fn uploaded(conn: &mut Connection, formats: &[Format]) -> Result<Vec<(String, Vec<u8>)>, Reply> {
        if formats.is_empty() {
            return Err(Reply::Refused { reason: refusal::NO_FORMATS, detail: 0 });
        }
        if formats.len() > store::MAX_FORMATS {
            return Err(Reply::Refused { reason: refusal::TOO_MANY_FORMATS, detail: 0 });
        }
        let mut out = Vec::with_capacity(formats.len());
        for f in formats {
            match conn.cache_get(&f.hash) {
                Some(b) => out.push((f.mime.clone(), b)),
                None => return Err(Reply::Refused { reason: refusal::NOT_UPLOADED, detail: 0 }),
            }
        }
        let sizes: Vec<(String, usize)> = out.iter().map(|(m, b)| (m.clone(), b.len())).collect();
        Store::validate(&sizes).map_err(|r| Reply::Refused { reason: r, detail: 0 })?;
        Ok(out)
    }

    fn malformed() -> Reply { Reply::Refused { reason: refusal::MALFORMED, detail: 0 } }

    /// For the log: which side, never what.
    fn say(s: &Side) -> String {
        match s {
            Side::System => "outside the personas".into(),
            Side::Person { person, persona } => format!("in {} for {person}", persona.as_deref().unwrap_or("personal")),
        }
    }

    fn handle_inner(conn: &mut Connection, uid: u32, shared: &Shared, m: &Message, now: Instant) -> Reply {
        match m.op {
            op::SET => {
                let Ok(req) = postcard::from_bytes::<proto::Set>(&m.payload) else { return malformed() };
                let formats = match uploaded(conn, &req.formats) {
                    Ok(f) => f,
                    Err(r) => return r,
                };
                if req.sensitive && !formats.iter().any(|(m, _)| m == "text/plain") {
                    // A secret is kept as text only; nothing would be left.
                    return Reply::Refused { reason: refusal::NO_FORMATS, detail: 0 };
                }
                // Copied for another app: only by a uid trusted with it,
                // and then on that app's side.
                let side = match req.for_uid {
                    None => shared.side(uid),
                    Some(f) if shared.for_others.contains(&uid) => shared.side(f),
                    Some(_) => return Reply::Refused { reason: refusal::OTHER_PERSONA, detail: 0 },
                };
                if let Err(r) = gesture(shared, uid, req.token, purpose::COPY) {
                    return r;
                }
                if let Some(f) = req.for_uid {
                    eprintln!("tabulad: uid {uid} copied for uid {f}, {}", say(&side));
                }
                shared.store.lock().unwrap().set(uid, side, formats, req.sensitive, now);
                Reply::Ok
            }
            op::OFFERS => {
                let mut s = shared.store.lock().unwrap();
                let formats = s.offers(now);
                Reply::Offers { formats, generation: s.generation }
            }
            op::GET => {
                let Ok(req) = postcard::from_bytes::<proto::Get>(&m.payload) else { return malformed() };
                if req.accept.len() > store::MAX_FORMATS || req.accept.iter().any(|a| !store::valid_mime(a)) {
                    return malformed();
                }
                let window = match gesture(shared, uid, req.token, purpose::PASTE) {
                    Ok(w) => w,
                    Err(r) => return r,
                };
                // Copied in another persona: expire sensitive entries and check
                // policy atomically under the store lock.
                let mut refused = None;
                let got = shared.store.lock().unwrap().get_for(&req.accept, now, |o| {
                    let r = shared.may_take(o, uid);
                    if r.is_err() {
                        refused = Some(o.clone());
                    }
                    r
                });
                if let Some(o) = refused {
                    eprintln!("tabulad: a paste by uid {uid} refused: copied {}", say(&o));
                    shared.note_refused(&o, uid, window);
                }
                match got {
                    Err(r) => Reply::Refused { reason: r, detail: 0 },
                    Ok(None) => Reply::Empty,
                    Ok(Some((mime, bytes))) => match conn.upload_blob(&bytes) {
                        Ok(hash) => Reply::Got { format: Format { mime, hash } },
                        Err(_) => malformed(),
                    },
                }
            }
            op::DRAG_BEGIN => {
                let Ok(req) = postcard::from_bytes::<proto::DragBegin>(&m.payload) else { return malformed() };
                let formats = match uploaded(conn, &req.formats) {
                    Ok(f) => f,
                    Err(r) => return r,
                };
                if let Err(r) = gesture(shared, uid, req.token, purpose::DRAG) {
                    return r;
                }
                let side = shared.side(uid);
                let drag_id = shared.store.lock().unwrap().drag_begin(uid, side, formats, now);
                Reply::Dragging { drag_id }
            }
            op::DROP_GET => {
                let Ok(req) = postcard::from_bytes::<proto::DropGet>(&m.payload) else { return malformed() };
                if req.accept.len() > store::MAX_FORMATS || req.accept.iter().any(|a| !store::valid_mime(a)) {
                    return malformed();
                }
                // frescod bound the token to this window's uid and to the
                // drag that was dropped there: the target cannot name
                // another drag.
                let r = shared.gate.lock().unwrap().consume(Consume { token: req.token, presenter_uid: uid, purpose: purpose::DROP });
                let (drag_id, window) = match r {
                    ConsumeResult::Ok { drag_id, window_id, .. } => (drag_id, window_id),
                    ConsumeResult::Refused { reason } => return Reply::Refused { reason: refusal::NO_GESTURE, detail: reason },
                };
                let mut refused = None;
                let got = shared.store.lock().unwrap().drop_take(drag_id, &req.accept, now, |s| {
                    let r = shared.may_take(s, uid);
                    if r.is_err() {
                        refused = Some(s.clone());
                    }
                    r
                });
                if let Some(o) = refused {
                    shared.note_refused(&o, uid, window);
                }
                match got {
                    Err(r) => Reply::Refused { reason: r, detail: 0 },
                    Ok(None) => Reply::Empty,
                    Ok(Some((mime, bytes))) => match conn.upload_blob(&bytes) {
                        Ok(hash) => Reply::Got { format: Format { mime, hash } },
                        Err(_) => malformed(),
                    },
                }
            }
            op::DRAG_CANCEL => {
                let Ok(req) = postcard::from_bytes::<proto::DragCancel>(&m.payload) else { return malformed() };
                if shared.store.lock().unwrap().drag_cancel(uid, req.drag_id) {
                    Reply::Ok
                } else {
                    Reply::Refused { reason: refusal::NO_DRAG, detail: 0 }
                }
            }
            op::CLEAR => {
                let Ok(req) = postcard::from_bytes::<proto::Clear>(&m.payload) else { return malformed() };
                if let Err(r) = gesture(shared, uid, req.token, purpose::COPY) {
                    return r;
                }
                shared.store.lock().unwrap().clear();
                Reply::Ok
            }
            _ => malformed(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::store::*;
    use std::time::{Duration, Instant};

    #[test]
    fn mime_names_are_labels_only() {
        assert!(valid_mime("text/plain"));
        assert!(valid_mime("image/svg+xml"));
        assert!(valid_mime("application/vnd.atrium.offer-1"));
        for bad in ["text", "/plain", "text/", "Text/plain", "text/plain; charset=utf-8", "text/pl ain", "a/b/c\0"] {
            assert!(!valid_mime(bad), "{bad:?}");
        }
        assert!(!valid_mime(&format!("text/{}", "a".repeat(200))));
    }

    #[test]
    fn limits() {
        let f = |m: &str, n| (m.to_string(), n);
        assert_eq!(Store::validate(&[]), Err(crate::proto::refusal::NO_FORMATS));
        assert_eq!(Store::validate(&[f("text/plain", 1), f("text/plain", 1)]), Err(crate::proto::refusal::DUPLICATE_MIME));
        assert_eq!(Store::validate(&[f("text/plain", MAX_FORMAT_BYTES + 1)]), Err(crate::proto::refusal::TOO_BIG));
        let many: Vec<_> = (0..17).map(|i| f(&format!("text/x{i}"), 1)).collect();
        assert_eq!(Store::validate(&many), Err(crate::proto::refusal::TOO_MANY_FORMATS));
        let big: Vec<_> = (0..5).map(|i| f(&format!("image/x{i}"), MAX_FORMAT_BYTES)).collect();
        assert_eq!(Store::validate(&big), Err(crate::proto::refusal::TOO_BIG));
    }

    #[test]
    fn a_secret_is_text_only_and_expires() {
        let mut s = Store::new();
        let t0 = Instant::now();
        s.set(7, crate::personas::Side::System, vec![("text/html".into(), b"<b>x</b>".to_vec()), ("text/plain".into(), b"x".to_vec())], true, t0);
        assert_eq!(s.offers(t0), vec!["text/plain".to_string()]);
        assert!(s.get(&["text/html".into()], t0).is_none());
        let later = t0 + Duration::from_secs(SENSITIVE_SECS);
        assert!(s.offers(later).is_empty());
    }

    #[test]
    fn get_takes_the_first_accepted_format() {
        let mut s = Store::new();
        let t = Instant::now();
        s.set(7, crate::personas::Side::System, vec![("text/plain".into(), b"a".to_vec()), ("text/html".into(), b"<i>a</i>".to_vec())], false, t);
        let (m, _) = s.get(&["image/png".into(), "text/html".into(), "text/plain".into()], t).unwrap();
        assert_eq!(m, "text/html");
    }

    #[test]
    fn expired_sensitive_entry_returns_empty_without_leaking_origin_persona() {
        let mut s = Store::new();
        let t0 = Instant::now();
        let work = crate::personas::Side::Person {
            person: "ana".into(),
            persona: Some("work".into()),
        };
        s.set(7, work, vec![("text/plain".into(), b"pw".to_vec())], true, t0);
        let expired = t0 + Duration::from_secs(SENSITIVE_SECS);
        let mut may_called = false;
        let res = s.get_for(&["text/plain".into()], expired, |_| {
            may_called = true;
            Err(crate::proto::refusal::OTHER_PERSONA)
        });
        assert_eq!(res, Ok(None));
        assert!(!may_called, "expired secret must not invoke cross-persona policy or leak origin");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use crate::personas::{may_take, Personas, Side};
    use crate::proto::refusal;
    use crate::store::{valid_mime, Store, MAX_ENTRY_BYTES, MAX_FORMATS, MAX_FORMAT_BYTES, MAX_MIME};

    struct SymbolicPersonas {
        allow_cross: bool,
    }

    impl Personas for SymbolicPersonas {
        fn side(&self, _uid: u32) -> Side {
            Side::System
        }

        fn may_cross(&self, _person: &str, _from: Option<&str>, _to: Option<&str>) -> bool {
            self.allow_cross
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_mime_bounds_and_syntax() {
        let raw: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in raw[..len] are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        let ok = valid_mime(s);
        if ok {
            assert!(!s.is_empty() && s.len() <= MAX_MIME);
            let mut slashes = 0usize;
            for &b in s.as_bytes() {
                if b == b'/' {
                    slashes += 1;
                } else {
                    assert!(
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'+' | b'-')
                    );
                }
            }
            assert_eq!(slashes, 1);
            assert!(s.as_bytes()[0] != b'/');
            assert!(s.as_bytes()[s.len() - 1] != b'/');
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_valid_mime_rejects_overlong() {
        let mut raw = [b'a'; MAX_MIME + 1];
        raw[1] = b'/';
        // SAFETY: all bytes in raw are ASCII ('a' or '/').
        let s = unsafe { std::str::from_utf8_unchecked(&raw) };
        assert!(!valid_mime(s));
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_store_validate_limits_and_duplicates() {
        assert_eq!(Store::validate(&[]), Err(refusal::NO_FORMATS));

        let n1: usize = kani::any();
        let n2: usize = kani::any();
        let same_mime: bool = kani::any();
        let m1 = String::from("a/b");
        let m2 = if same_mime {
            String::from("a/b")
        } else {
            String::from("c/d")
        };
        let res = Store::validate(&[(m1, n1), (m2, n2)]);
        if n1 > MAX_FORMAT_BYTES {
            assert_eq!(res, Err(refusal::TOO_BIG));
        } else if same_mime {
            assert_eq!(res, Err(refusal::DUPLICATE_MIME));
        } else if n2 > MAX_FORMAT_BYTES || n1 + n2 > MAX_ENTRY_BYTES {
            assert_eq!(res, Err(refusal::TOO_BIG));
        } else {
            assert_eq!(res, Ok(()));
        }

        let bad_mime_res = Store::validate(&[(String::from("A/b"), 1)]);
        assert_eq!(bad_mime_res, Err(refusal::BAD_MIME));
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn prove_store_validate_max_formats_and_entry_cap() {
        let many = vec![(String::new(), 0); MAX_FORMATS + 1];
        assert_eq!(Store::validate(&many), Err(refusal::TOO_MANY_FORMATS));

        // 5 formats of MAX_FORMAT_BYTES (16 MiB) = 80 MiB > 64 MiB MAX_ENTRY_BYTES.
        let big = vec![
            (String::from("i/a"), MAX_FORMAT_BYTES),
            (String::from("i/b"), MAX_FORMAT_BYTES),
            (String::from("i/c"), MAX_FORMAT_BYTES),
            (String::from("i/d"), MAX_FORMAT_BYTES),
            (String::from("i/e"), MAX_FORMAT_BYTES),
        ];
        assert_eq!(Store::validate(&big), Err(refusal::TOO_BIG));
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn prove_proto_clear_cancel_changed_roundtrip_and_refusals() {
        let token: [u8; 16] = kani::any();
        let clear = crate::proto::Clear { token };
        let bytes = postcard::to_stdvec(&clear).expect("Clear encodes");
        let (decoded, rest): (crate::proto::Clear, &[u8]) =
            postcard::take_from_bytes(&bytes).expect("Clear decodes");
        assert!(rest.is_empty());
        assert_eq!(decoded, clear);

        let drag_id: u64 = kani::any();
        let cancel = crate::proto::DragCancel { drag_id };
        let cbytes = postcard::to_stdvec(&cancel).expect("DragCancel encodes");
        let (cdec, crest): (crate::proto::DragCancel, &[u8]) =
            postcard::take_from_bytes(&cbytes).expect("DragCancel decodes");
        assert!(crest.is_empty());
        assert_eq!(cdec, cancel);

        let generation: u64 = kani::any();
        let changed = crate::proto::Changed { generation };
        let chbytes = postcard::to_stdvec(&changed).expect("Changed encodes");
        let (chdec, chrest): (crate::proto::Changed, &[u8]) =
            postcard::take_from_bytes(&chbytes).expect("Changed decodes");
        assert!(chrest.is_empty());
        assert_eq!(chdec, changed);

        let codes = [
            refusal::NO_GESTURE,
            refusal::NOT_UPLOADED,
            refusal::TOO_MANY_FORMATS,
            refusal::BAD_MIME,
            refusal::TOO_BIG,
            refusal::MALFORMED,
            refusal::NO_FORMATS,
            refusal::DUPLICATE_MIME,
            refusal::NO_DRAG,
            refusal::OTHER_PERSONA,
        ];
        let i: usize = kani::any();
        let j: usize = kani::any();
        kani::assume(i < codes.len() && j < codes.len());
        assert_ne!(codes[i], 0);
        if i != j {
            assert_ne!(codes[i], codes[j]);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_may_take_persona_isolation() {
        let pick_side = |kind: u8, p: u8, per: u8| -> Side {
            match kind % 2 {
                0 => Side::System,
                _ => Side::Person {
                    person: if p % 2 == 0 { String::from("ana") } else { String::from("bob") },
                    persona: match per % 3 {
                        0 => None,
                        1 => Some(String::from("work")),
                        _ => Some(String::from("home")),
                    },
                },
            }
        };

        let owner = pick_side(kani::any(), kani::any(), kani::any());
        let taker = pick_side(kani::any(), kani::any(), kani::any());
        let allow_cross: bool = kani::any();
        let policy = SymbolicPersonas { allow_cross };

        let res = may_take(&policy, &owner, &taker);
        match (&owner, &taker) {
            (Side::System, _) | (_, Side::System) => assert_eq!(res, Ok(())),
            (
                Side::Person { person: pa, persona: fa },
                Side::Person { person: pb, persona: tb },
            ) => {
                if pa != pb {
                    assert_eq!(res, Err(refusal::OTHER_PERSONA));
                } else if fa == tb {
                    assert_eq!(res, Ok(()));
                } else if allow_cross {
                    assert_eq!(res, Ok(()));
                } else {
                    assert_eq!(res, Err(refusal::OTHER_PERSONA));
                }
            }
        }
    }
}
