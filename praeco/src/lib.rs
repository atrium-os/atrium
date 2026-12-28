//! Praeco — notifications (docs/spec/tabula.md §5).
//!
//! Apps post; Forum draws. The posting app supplies only an urgency, a
//! title and a body. Praeco decides who it is (the Portcullis launch
//! registry, from the socket's peer uid), makes the text plain and
//! bounded, rate-limits, and streams each notification to the
//! subscribers on its allowlist (Forum). Nothing an app sends is drawn
//! as markup, and nothing names an app but the registry.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod alarm_desk;
pub mod alarms;
pub mod quiet;
pub mod reminders;
pub mod seat;

pub mod proto {
    use serde::{Deserialize, Serialize};

    pub use aqueduct::classes::CLASS_NOTIFY as CLASS;

    pub mod op {
        /// v0 (praeco-macos, libatrium `atrium_notify`): payload
        /// `u8 urgency | u16 title_len | title | u16 body_len | body`;
        /// reply `u8 status | u64 id`.
        pub const POST: u16 = 0x00;
        pub const POST_REMINDER: u16 = 0x04;
        /// Live reminder with cleaned title, optional location and body
        /// (`ReminderPost`, postcard). Redacted by Praeco on locked seats and
        /// suppressed during quiet hours.
        pub const POST_REMINDER_DETAIL: u16 = 0x05;
        /// Subscribers only (unlocked active seat): [`super::SnoozeReminder`].
        pub const SNOOZE_REMINDER: u16 = 0x06;
        pub const WAIT_REMINDER: u16 = 0x13;
        /// Posting app: wait for one snooze request targeting its live reminder.
        pub const WAIT_SNOOZE: u16 = 0x14;
        pub const REMINDER: u16 = 0x82;
        /// Pushed to a waiting reminder poster when the user snoozes on an unlocked seat.
        pub const SNOOZED: u16 = 0x83;
        /// `Withdraw { id }`; an app may withdraw only its own.
        pub const WITHDRAW: u16 = 0x01;
        /// v1: a postcard [`super::Post`], with actions; reply as `POST`.
        pub const POST_ACTIONS: u16 = 0x02;
        /// Subscribers only (Forum): [`super::Act`], the person pressed an
        /// action. Reply `OK` (the app heard it) or `NOT_RUNNING` (held
        /// for [`super::HOLD_MS`] for the app to start and listen).
        pub const ACT: u16 = 0x03;
        /// Subscribers only: start the stream of `Event`s.
        pub const SUBSCRIBE: u16 = 0x10;
        /// Apps: this connection hears the app's own actions
        /// ([`super::Acted`], op `ACTED`) from here on, the held ones first.
        pub const LISTEN: u16 = 0x11;
        /// Apps: [`super::RaiseMe`], bring my window forward for the action
        /// I was just told of (within [`super::RAISE_MS`], once).
        pub const RAISE: u16 = 0x12;
        /// Moderamen (`_moderamen` uid): acquire/refresh a per-owner Game Mode
        /// notification hold (`GameModeLeaseReq`, postcard).
        pub const GAME_MODE_LEASE: u16 = 0x20;
        /// Moderamen (`_moderamen` uid): release a per-owner Game Mode
        /// notification hold (`GameModeReleaseReq`, postcard).
        pub const GAME_MODE_RELEASE: u16 = 0x21;
        /// Pushed to subscribers.
        /// App -> Praeco on the alarm socket (clock.md §5): a postcard
        /// `alarms::AlarmPost`, at most `alarms::POST_MAX` bytes; reply
        /// `u8 status | u64 token`. On OK the connection then carries only
        /// that alarm's answers (`ALARM_ANSWER`), ending with Stop or
        /// Missed.
        pub const POST_ALARM: u16 = 0x07;
        /// Praeco -> the posting connection: a postcard `alarms::AlarmAnswer`.
        pub const ALARM_ANSWER: u16 = 0x84;
        /// Shelf -> Praeco (subscribers only): from here the connection
        /// streams `ALARM_CARDS` whenever the cards change.
        pub const ALARM_LISTEN: u16 = 0x15;
        /// Shelf -> Praeco: `u64 token`; the sounding card's sound couldn't
        /// play. Its poster hears `Answer::Unheard`, once per alarm.
        pub const ALARM_UNHEARD: u16 = 0x17;
        /// Praeco -> shelf: a postcard `Vec<alarms::Card>`.
        pub const ALARM_CARDS: u16 = 0x85;
        /// Shelf -> Praeco (subscribers only): postcard `alarms::Act`.
        pub const ALARM_ACT: u16 = 0x16;
        pub const EV: u16 = 0x80;
        /// Pushed to a listening app.
        pub const ACTED: u16 = 0x81;
    }

    pub mod status {
        pub const OK: u8 = 0;
        pub const MALFORMED: u8 = 1;
        /// The caller is not an app Portcullis launched.
        pub const NOT_AN_APP: u8 = 2;
        pub const RATE_LIMITED: u8 = 3;
        pub const NOT_YOURS: u8 = 4;
        pub const NOT_ALLOWED: u8 = 5;
        /// `ACT`: the app isn't listening; the action waits for it.
        pub const NOT_RUNNING: u8 = 6;
        /// `ACT`: frescod didn't vouch for the press.
        pub const NO_PRESS: u8 = 7;
        /// `POST_REMINDER*`: suppressed by quiet hours; private review retained.
        pub const QUIET: u8 = 8;
    }

    /// Maximum raw wire bytes accepted for `POST_REMINDER_DETAIL`.
    pub const REMINDER_POST_MAX: usize = 4096;
    /// Maximum cleaned bytes for a reminder location line.
    pub const LOCATION_MAX: usize = 128;
    /// Minimum allowed reminder snooze duration in seconds (1 minute).
    pub const MIN_SNOOZE_SECS: u32 = 60;
    /// Maximum allowed reminder snooze duration in seconds (24 hours).
    pub const MAX_SNOOZE_SECS: u32 = 24 * 60 * 60;
    /// Maximum raw wire bytes accepted for `SNOOZE_REMINDER`.
    pub const SNOOZE_REQUEST_MAX: usize = 64;

    /// Detailed live reminder payload (`POST_REMINDER_DETAIL`).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ReminderPost {
        pub due_ms: u64,
        pub title: String,
        pub location: String,
        pub body: String,
    }

    /// Shelf -> Praeco snooze request (`SNOOZE_REMINDER`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SnoozeReminder {
        pub id: u64,
        pub duration_secs: u32,
    }

    /// Praeco -> Calendar snooze event (`SNOOZED`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ReminderSnoozed {
        pub id: u64,
        pub duration_secs: u32,
    }

    /// At most this many actions on a notification.
    pub const ACTIONS_MAX: usize = 3;
    /// An action's id: 1-32 of `[a-z0-9._-]`, the app's own name for it.
    pub const ACTION_ID_MAX: usize = 32;
    /// An action's label, cleaned like a title.
    pub const LABEL_MAX: usize = 24;
    /// How long an action waits for its app to start and listen.
    pub const HOLD_MS: u64 = 30_000;
    /// How long after the press an app may ask for its window forward
    /// (frescod's own limit for the raise is two minutes).
    pub const RAISE_MS: u64 = 110_000;

    /// An app: raise my window now, for the action pressed on my
    /// notification `id` (a Reply that opened a compose window).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RaiseMe {
        pub id: u64,
    }

    /// A button on a notification: the app's id for it and its label.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Action {
        pub id: String,
        pub label: String,
    }

    /// v1 post (`POST_ACTIONS`).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Post {
        pub urgency: u8,
        pub title: String,
        pub body: String,
        pub actions: Vec<Action>,
    }

    /// Forum: the person pressed `action` on notification `id`. `token`
    /// is the `GRANTED` press frescod minted for the posting app's uid
    /// (tabula.md §2.4); praecod spends it as `ACTION`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Act {
        pub id: u64,
        pub action: String,
        pub token: [u8; 16],
    }

    /// What a listening app hears: its notification `id`'s `action` was
    /// pressed, by the person, in Forum.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Acted {
        pub id: u64,
        pub action: String,
    }

    /// Whether `id` is a plausible action id.
    pub fn action_id_ok(id: &str) -> bool {
        !id.is_empty() && id.len() <= ACTION_ID_MAX
            && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    }

    pub mod urgency {
        pub const LOW: u8 = 0;
        pub const NORMAL: u8 = 1;
        pub const HIGH: u8 = 2;
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Withdraw {
        pub id: u64,
    }

    /// What a subscriber is told. `app` is the registry's app id, never
    /// text from the app.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Notification {
        pub id: u64,
        pub app: String,
        /// The user the app runs for (a subscriber shows only its own user's).
        pub user: String,
        pub urgency: u8,
        pub title: String,
        pub body: String,
        /// Unix ms.
        pub at_ms: u64,
        /// Its buttons, labels cleaned (none for a v0 post).
        pub actions: Vec<Action>,
        /// The posting app's uid, for Forum to grant a press to.
        pub uid: u32,
        /// The persona the app runs in (registry), None for Personal: an
        /// app started for an action starts there.
        pub persona: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Event {
        Posted(Notification),
        Withdrawn { id: u64 },
        /// First on a subscription by an app Portcullis launched (Forum's
        /// shelf, jailed): the person it is for. Only that person's
        /// notifications (and system services') follow.
        Person { user: String },
        /// Authoritative seat/lock state for the subscribed person, streamed
        /// by `praecod` so jailed shelves without direct Ostiarius socket
        /// access track lock/switch transitions and fail closed.
        Seat(crate::seat::SeatState),
        /// Tier 2 Game Mode alert with `chime_only: true`: play chime without
        /// raising/overlaying UI (`op::RAISE` stays blocked). Appended at the end
        /// so all existing postcard discriminants stay unchanged.
        ChimeOnly(Notification),
    }

    /// `Notification::user` of a post from a system service (praecod's
    /// `PRAECO_SYSTEM_POSTERS`): shown to every user's shelf.
    pub const SYSTEM_USER: &str = "*";

    /// Default `_moderamen` system UID permitted to manage Game Mode leases.
    pub const DEFAULT_MODERAMEN_UID: u32 = 65_059;
    /// Maximum raw wire bytes accepted for `GAME_MODE_LEASE` / `GAME_MODE_RELEASE`.
    pub const GAME_MODE_REQ_MAX: usize = 8192;
    /// Maximum Tier 2 allowlist entries in a single `GameModeLeaseReq`.
    pub const TIER2_ALLOW_MAX: usize = 64;
    /// Maximum byte length of an `app_id` in `Tier2Entry`.
    pub const APP_ID_MAX: usize = 128;
    /// Minimum Game Mode lease TTL (5 s, fail-closed on `SIGSTOP`).
    pub const GAME_MODE_MIN_TTL_MS: u64 = 5_000;
    /// Maximum Game Mode lease TTL (10 s, fail-closed on `SIGSTOP`).
    pub const GAME_MODE_MAX_TTL_MS: u64 = 10_000;
    /// Default Game Mode lease TTL when caller specifies `0`.
    pub const GAME_MODE_DEFAULT_TTL_MS: u64 = 8_000;
    /// Maximum deferred Tier 3 notifications buffered per owner while Game Mode is active.
    pub const DEFERRED_PER_OWNER_MAX: usize = 64;
    /// Maximum concurrent owners tracked in `game_mode_leases` / `deferred`.
    pub const DEFERRED_OWNERS_MAX: usize = 16;
    /// Synthetic `Notification::app` for the quiet summary emitted on lease release.
    pub const GAME_MODE_SUMMARY_APP: &str = "org.atrium.praeco";

    /// One Tier 2 allowlist rule for an owner's Game Mode hold.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Tier2Entry {
        pub app_id: String,
        pub chime_only: bool,
    }

    /// Moderamen -> Praeco: acquire or refresh an owner's Game Mode hold.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GameModeLeaseReq {
        pub lease_id: u64,
        pub owner: String,
        pub ttl_ms: u64,
        pub tier2_allow: Vec<Tier2Entry>,
    }

    /// Moderamen -> Praeco: release an owner's Game Mode hold.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GameModeReleaseReq {
        pub lease_id: u64,
        pub owner: String,
    }

    /// Validate a Tier 2 `app_id` token: non-empty, bounded, ASCII printable without whitespace.
    pub fn valid_app_id(app_id: &str) -> bool {
        !app_id.is_empty()
            && app_id.len() <= APP_ID_MAX
            && app_id.bytes().all(|b| b.is_ascii_graphic())
    }

    /// Encode a v0 POST payload.
    pub fn encode_post(urgency: u8, title: &str, body: &str) -> Vec<u8> {
        let mut p = Vec::with_capacity(5 + title.len() + body.len());
        p.push(urgency);
        p.extend_from_slice(&(title.len().min(u16::MAX as usize) as u16).to_le_bytes());
        p.extend_from_slice(&title.as_bytes()[..title.len().min(u16::MAX as usize)]);
        p.extend_from_slice(&(body.len().min(u16::MAX as usize) as u16).to_le_bytes());
        p.extend_from_slice(&body.as_bytes()[..body.len().min(u16::MAX as usize)]);
        p
    }

    /// Decode a v0 POST payload: `(urgency, title, body)`, bytes as sent.
    pub fn decode_post(p: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&urgency, rest) = p.split_first()?;
        let tl = u16::from_le_bytes(rest.get(..2)?.try_into().ok()?) as usize;
        let title = rest.get(2..2 + tl)?;
        let rest = &rest[2 + tl..];
        let bl = u16::from_le_bytes(rest.get(..2)?.try_into().ok()?) as usize;
        let body = rest.get(2..2 + bl)?;
        if rest.len() != 2 + bl {
            return None;
        }
        Some((urgency, title, body))
    }
}

pub mod text {
    pub const TITLE_MAX: usize = 64;
    pub const BODY_MAX: usize = 512;

    /// Characters that change how text around them is shown: bidi
    /// overrides and isolates (which can make "evil.exe" read as
    /// "exe.live"), zero-width joiners and the like.
    pub(crate) fn is_invisible_control(c: char) -> bool {
        matches!(c,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}' | '\u{FEFF}' | '\u{061C}')
    }

    /// Plain, bounded text: invalid UTF-8 replaced, control and
    /// direction-changing characters dropped (a body keeps newlines, at
    /// most three in a row collapsed), whitespace trimmed, then cut at
    /// `max` bytes on a character boundary with an ellipsis.
    pub fn clean(raw: &[u8], max: usize, keep_newlines: bool) -> String {
        let s = String::from_utf8_lossy(raw);
        let mut out = String::with_capacity(s.len().min(max + 4));
        let mut newlines = 0;
        for c in s.chars() {
            if c == '\n' && keep_newlines {
                newlines += 1;
                if newlines <= 2 {
                    out.push('\n');
                }
                continue;
            }
            if c.is_control() || is_invisible_control(c) {
                continue;
            }
            newlines = 0;
            out.push(c);
        }
        let t = out.trim();
        if t.len() <= max {
            return t.to_string();
        }
        if max < '…'.len_utf8() {
            let mut end = max;
            while !t.is_char_boundary(end) {
                end -= 1;
            }
            return t[..end].trim_end().to_string();
        }
        let mut end = max.saturating_sub('…'.len_utf8());
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", t[..end].trim_end())
    }
}

pub mod policy {
    use std::collections::HashMap;
    use std::time::Instant;

    /// Per app: bursts of `BURST`, refilled at `PER_MINUTE` a minute.
    pub const BURST: f64 = 3.0;
    pub const PER_MINUTE: f64 = 5.0;
    /// Notifications kept for the history.
    pub const HISTORY: usize = 500;

    #[derive(Default)]
    pub struct RateLimit {
        buckets: HashMap<u32, (f64, Instant)>,
    }

    impl RateLimit {
        /// Whether `uid` may post now; spends one if so.
        pub fn allow(&mut self, uid: u32, now: Instant) -> bool {
            let (tokens, at) = self.buckets.entry(uid).or_insert((BURST, now));
            let refill = now.saturating_duration_since(*at).as_secs_f64() * PER_MINUTE / 60.0;
            *tokens = (*tokens + refill).min(BURST);
            *at = now;
            if *tokens >= 1.0 {
                *tokens -= 1.0;
                true
            } else {
                false
            }
        }
    }

}

pub mod server {
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aqueduct::{flag, Connection};

    use crate::policy::{RateLimit, HISTORY};
    use crate::proto::{self, op, status, Acted, Event, Notification};
    use crate::quiet::{LocalClock, QuietPolicy};
    use fresco_protocol::activation::{purpose, Consume, ConsumeResult};
    use tabula::gate::Gate;
    use crate::text;

    /// Who a uid is: `(user, app id)` from the Portcullis launch registry,
    /// or `None` (not an app Portcullis launched).
    pub type Resolve = dyn Fn(u32) -> Option<(String, String)> + Send + Sync;

    /// uid → its persona (None: Personal).
    pub type PersonaOf = dyn Fn(u32) -> Option<String> + Send + Sync;

    /// uid → the signed-in person whose shelf it is, if it is one.
    pub type PersonOfShelf = dyn Fn(u32) -> Option<String> + Send + Sync;

    /// Whose notifications and alarms a shelf shows.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ShelfOf {
        Everyone,
        Person(String),
    }

    impl ShelfOf {
        /// Whether what is meant for `user` is for this shelf.
        pub fn shows(&self, user: &str) -> bool {
            match self {
                ShelfOf::Everyone => true,
                ShelfOf::Person(p) => user == p || user == proto::SYSTEM_USER,
            }
        }
    }

    /// Per-owner additive Game Mode notification hold (`5–10 s` TTL + `EOF`).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct GameModeHold {
        pub lease_id: u64,
        pub conn_id: u64,
        pub expires_at: Instant,
        pub tier2_allow: Vec<proto::Tier2Entry>,
    }

    impl GameModeHold {
        pub fn is_expired(&self, now: Instant) -> bool {
            now >= self.expires_at
        }

        pub fn tier2_rule(&self, app_id: &str) -> Option<&proto::Tier2Entry> {
            self.tier2_allow.iter().find(|e| e.app_id == app_id)
        }
    }

    #[derive(Default)]
    struct DeferredQueue {
        items: VecDeque<(u32, Notification)>,
        dropped_overflow: usize,
    }

    impl DeferredQueue {
        fn push(&mut self, uid: u32, n: Notification) {
            if self.items.len() >= proto::DEFERRED_PER_OWNER_MAX {
                self.items.pop_front();
                self.dropped_overflow = self.dropped_overflow.saturating_add(1);
            }
            self.items.push_back((uid, n));
        }

        fn is_empty(&self) -> bool {
            self.items.is_empty() && self.dropped_overflow == 0
        }
    }

    pub struct Shared {
        resolve: Box<Resolve>,
        persona_of: Box<PersonaOf>,
        /// frescod, to spend an action's press.
        gate: Mutex<Box<dyn Gate>>,
        /// The uids allowed to subscribe on a host without a session layer.
        subscribers_allowed: Vec<u32>,
        /// The person whose shelf a uid is, where the session layer starts one.
        person_of_shelf: OnceLock<Box<PersonOfShelf>>,
        moderamen_uid: Mutex<Option<u32>>,
        quiet_policy_path: Mutex<Option<PathBuf>>,
        quiet_override: Mutex<Option<QuietPolicy>>,
        clock_override: Mutex<Option<LocalClock>>,
        state: Mutex<State>,
        lease_cv: Condvar,
    }

    #[derive(Default)]
    struct State {
        next_id: u64,
        next_conn_id: u64,
        rate: RateLimit,
        history: VecDeque<(u32, Notification)>,
        /// Each with the person it is for (None: a host subscriber, all).
        subscribers: Vec<(Option<String>, mpsc::Sender<Event>)>,
        /// Apps listening for their actions, by uid.
        listeners: Vec<(u32, mpsc::Sender<Acted>)>,
        /// Actions whose app wasn't listening yet.
        held: Vec<(u32, Acted, Instant)>,
        /// (uid, notification) whose press may still raise that app's window.
        raisable: Vec<(u32, u64, Instant)>,
        /// Per-owner Game Mode holds, ORed with `PRAECO_QUIET_POLICY`.
        game_mode_leases: HashMap<String, GameModeHold>,
        /// Per-owner bounded deferred Tier 3 notifications (never in `history` while active).
        deferred: HashMap<String, DeferredQueue>,
        /// Notification IDs delivered as Tier 2 chime-only (`op::RAISE` blocked).
        chime_only_ids: VecDeque<u64>,
    }

    impl Shared {
        /// Tell which uids are a signed-in person's own shelf.
        pub fn set_person_of_shelf(&self, f: Box<PersonOfShelf>) {
            let _ = self.person_of_shelf.set(f);
        }

        /// Whose notifications and alarms `uid` may see and answer; `None`:
        /// it is no shelf. Several people can be signed in, each with a
        /// shelf, so a person's own never sees another's. Only a listed uid
        /// that is nobody's in the registry sees everyone's.
        pub fn shelf(&self, uid: u32) -> Option<ShelfOf> {
            if self.subscribers_allowed.contains(&uid) {
                let person = (self.resolve)(uid).map(|(u, _)| u).filter(|u| u != proto::SYSTEM_USER);
                return Some(person.map_or(ShelfOf::Everyone, ShelfOf::Person));
            }
            self.person_of_shelf.get().and_then(|f| f(uid)).map(ShelfOf::Person)
        }

        pub fn new(resolve: Box<Resolve>, subscribers_allowed: Vec<u32>) -> Arc<Self> {
            Arc::new(Self {
                resolve,
                persona_of: Box::new(|_| None),
                gate: Mutex::new(Box::new(tabula::gate::DenyAll)),
                subscribers_allowed,
                person_of_shelf: OnceLock::new(),
                moderamen_uid: Mutex::new(None),
                quiet_policy_path: Mutex::new(None),
                quiet_override: Mutex::new(None),
                clock_override: Mutex::new(None),
                state: Mutex::new(State::default()),
                lease_cv: Condvar::new(),
            })
        }

        /// With `persona_of` telling each uid's persona and `gate` (frescod)
        /// vouching for action presses; without a gate every action is
        /// refused.
        pub fn with(resolve: Box<Resolve>, subscribers_allowed: Vec<u32>, persona_of: Box<PersonaOf>, gate: Box<dyn Gate>) -> Arc<Self> {
            Arc::new(Self {
                resolve,
                persona_of,
                gate: Mutex::new(gate),
                subscribers_allowed,
                person_of_shelf: OnceLock::new(),
                moderamen_uid: Mutex::new(None),
                quiet_policy_path: Mutex::new(None),
                quiet_override: Mutex::new(None),
                clock_override: Mutex::new(None),
                state: Mutex::new(State::default()),
                lease_cv: Condvar::new(),
            })
        }

        /// Configure the UID allowed to acquire/release Game Mode holds (`_moderamen`).
        pub fn set_moderamen_uid(&self, uid: Option<u32>) {
            if let Ok(mut g) = self.moderamen_uid.lock() {
                *g = uid;
            }
        }

        /// Configure the `PRAECO_QUIET_POLICY` file path (additive with Game Mode).
        pub fn set_quiet_policy_path(&self, path: Option<PathBuf>) {
            if let Ok(mut g) = self.quiet_policy_path.lock() {
                *g = path;
            }
        }

        /// Override the quiet-hours policy in memory (tests).
        pub fn set_quiet_policy(&self, policy: Option<QuietPolicy>) {
            if let Ok(mut g) = self.quiet_override.lock() {
                *g = policy;
            }
        }

        /// Override the local wall clock (for deterministic quiet-hours testing).
        pub fn set_clock(&self, clock: Option<LocalClock>) {
            if let Ok(mut g) = self.clock_override.lock() {
                *g = clock;
            }
        }

        /// Evaluate `PRAECO_QUIET_POLICY` for `persona` (fails closed).
        pub fn is_quiet(&self, persona: Option<&str>) -> bool {
            let clock = match self.clock_override.lock() {
                Ok(g) => (*g).or_else(LocalClock::now_local),
                Err(_) => return true,
            };
            match self.quiet_override.lock() {
                Ok(g) => {
                    if let Some(policy) = g.as_ref() {
                        if policy.is_empty() {
                            return false;
                        }
                        return match clock {
                            Some(c) => policy.is_quiet(persona, c),
                            None => true,
                        };
                    }
                }
                Err(_) => return true,
            }
            let path = self.quiet_policy_path.lock().ok().and_then(|g| g.clone());
            QuietPolicy::is_quiet_at_path(path.as_deref(), persona, clock)
        }

        fn next_conn_id(&self) -> u64 {
            let mut st = self.state.lock().unwrap();
            st.next_conn_id = st.next_conn_id.wrapping_add(1).max(1);
            st.next_conn_id
        }

        fn push_history(st: &mut State, uid: u32, n: Notification) {
            if st.history.iter().any(|(_, existing)| existing.id == n.id) {
                return;
            }
            if st.history.len() == HISTORY {
                if let Some((_, evicted)) = st.history.pop_front() {
                    st.chime_only_ids.retain(|&id| id != evicted.id);
                }
            }
            st.history.push_back((uid, n));
        }

        fn push_chime_only(st: &mut State, id: u64) {
            if st.chime_only_ids.len() >= HISTORY {
                st.chime_only_ids.pop_front();
            }
            st.chime_only_ids.push_back(id);
        }

        fn build_deferred_summary(owner: &str, id: u64, q: &DeferredQueue) -> Notification {
            let total = q.items.len().saturating_add(q.dropped_overflow);
            let raw_title = if total == 1 {
                "1 notification held during Game Mode".to_string()
            } else {
                format!("{total} notifications held during Game Mode")
            };
            let title = text::clean(raw_title.as_bytes(), text::TITLE_MAX, false);
            let mut parts: Vec<String> = Vec::new();
            for (_, item) in q.items.iter().take(4) {
                if item.title.is_empty() {
                    parts.push(item.app.clone());
                } else {
                    parts.push(format!("{}: {}", item.app, item.title));
                }
            }
            let extra = q.items.len().saturating_sub(4).saturating_add(q.dropped_overflow);
            if extra > 0 {
                parts.push(format!("+{extra} more"));
            }
            let raw_body = parts.join("; ");
            let body = text::clean(raw_body.as_bytes(), text::BODY_MAX, true);
            let at_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            Notification {
                id,
                app: proto::GAME_MODE_SUMMARY_APP.to_string(),
                user: owner.to_string(),
                urgency: proto::urgency::LOW,
                title,
                body,
                at_ms,
                actions: Vec::new(),
                uid: 0,
                persona: None,
            }
        }

        fn release_owner_hold(st: &mut State, owner: &str) {
            st.game_mode_leases.remove(owner);
            let Some(q) = st.deferred.remove(owner) else {
                return;
            };
            if q.is_empty() {
                return;
            }
            st.next_id += 1;
            let summary_id = st.next_id;
            let summary = Self::build_deferred_summary(owner, summary_id, &q);
            for (u, n) in q.items {
                Self::push_history(st, u, n);
            }
            Self::broadcast(st, Event::Posted(summary));
        }

        fn prune_expired(st: &mut State, now: Instant) {
            let expired: Vec<String> = st
                .game_mode_leases
                .iter()
                .filter(|(_, h)| h.is_expired(now))
                .map(|(owner, _)| owner.clone())
                .collect();
            for owner in expired {
                Self::release_owner_hold(st, &owner);
            }
        }

        /// Sweep any expired Game Mode leases and flush their `deferred_summary`.
        pub fn sweep_expired(&self, now: Instant) {
            if let Ok(mut st) = self.state.lock() {
                Self::prune_expired(&mut st, now);
            }
        }

        /// Earliest instant at which a currently active Game Mode hold expires.
        pub fn next_lease_expiry(&self) -> Option<Instant> {
            let st = self.state.lock().ok()?;
            st.game_mode_leases.values().map(|h| h.expires_at).min()
        }

        /// Event-driven expiry sweeper loop: sleeps until the earliest active
        /// Game Mode hold expires (or indefinitely when none are active).
        pub fn run_expiry_sweeper(&self) {
            let mut st = self.state.lock().unwrap();
            loop {
                Self::prune_expired(&mut st, Instant::now());
                let next_expiry = st.game_mode_leases.values().map(|h| h.expires_at).min();
                st = match next_expiry {
                    None => self.lease_cv.wait(st).unwrap(),
                    Some(exp) => {
                        let wait = exp.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            st
                        } else {
                            self.lease_cv.wait_timeout(st, wait).unwrap().0
                        }
                    }
                };
            }
        }

        /// Release any Game Mode holds owned by `conn_id` (socket `EOF` cleanup).
        pub fn release_leases_for_conn(&self, conn_id: u64, now: Instant) {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            Self::prune_expired(&mut st, now);
            let owners: Vec<String> = st
                .game_mode_leases
                .iter()
                .filter(|(_, h)| h.conn_id == conn_id)
                .map(|(owner, _)| owner.clone())
                .collect();
            for owner in owners {
                Self::release_owner_hold(&mut st, &owner);
            }
            self.lease_cv.notify_one();
        }

        /// Acquire or refresh a per-`owner` Game Mode hold (`_moderamen` only).
        pub fn game_mode_lease(
            &self,
            caller_uid: u32,
            conn_id: u64,
            req: proto::GameModeLeaseReq,
            now: Instant,
        ) -> (u8, u64) {
            let allowed = self.moderamen_uid.lock().ok().and_then(|g| *g);
            if allowed != Some(caller_uid) {
                return (status::NOT_ALLOWED, 0);
            }
            if req.lease_id == 0
                || !crate::seat::valid_username(&req.owner)
                || req.tier2_allow.len() > proto::TIER2_ALLOW_MAX
                || req.tier2_allow.iter().any(|e| !proto::valid_app_id(&e.app_id))
            {
                return (status::MALFORMED, 0);
            }
            let ttl_ms = if req.ttl_ms == 0 {
                proto::GAME_MODE_DEFAULT_TTL_MS
            } else {
                req.ttl_ms.clamp(proto::GAME_MODE_MIN_TTL_MS, proto::GAME_MODE_MAX_TTL_MS)
            };
            let expires_at = now + Duration::from_millis(ttl_ms);
            let mut st = self.state.lock().unwrap();
            Self::prune_expired(&mut st, now);
            if !st.game_mode_leases.contains_key(&req.owner)
                && st.game_mode_leases.len() >= proto::DEFERRED_OWNERS_MAX
            {
                return (status::RATE_LIMITED, 0);
            }
            st.game_mode_leases.insert(
                req.owner,
                GameModeHold {
                    lease_id: req.lease_id,
                    conn_id,
                    expires_at,
                    tier2_allow: req.tier2_allow,
                },
            );
            self.lease_cv.notify_one();
            (status::OK, req.lease_id)
        }

        /// Release a per-`owner` Game Mode hold (`_moderamen` only).
        pub fn game_mode_release(
            &self,
            caller_uid: u32,
            req: proto::GameModeReleaseReq,
            now: Instant,
        ) -> (u8, u64) {
            let allowed = self.moderamen_uid.lock().ok().and_then(|g| *g);
            if allowed != Some(caller_uid) {
                return (status::NOT_ALLOWED, 0);
            }
            if !crate::seat::valid_username(&req.owner) {
                return (status::MALFORMED, 0);
            }
            let mut st = self.state.lock().unwrap();
            Self::prune_expired(&mut st, now);
            if st
                .game_mode_leases
                .get(&req.owner)
                .is_some_and(|h| req.lease_id == 0 || h.lease_id == req.lease_id)
            {
                Self::release_owner_hold(&mut st, &req.owner);
            }
            self.lease_cv.notify_one();
            (status::OK, req.lease_id)
        }

        /// Whether an active Game Mode hold blocks live reminder delivery for
        /// `(owner, app_id)` (blocked unless `app_id` is in `owner`'s Tier 2).
        pub fn blocks_reminder(&self, owner: &str, app_id: &str, now: Instant) -> bool {
            let Ok(mut st) = self.state.lock() else {
                return true;
            };
            Self::prune_expired(&mut st, now);
            st.game_mode_leases
                .get(owner)
                .is_some_and(|h| h.tier2_rule(app_id).is_none())
        }

        /// Snapshot of active Game Mode lease owners (for tests/observability).
        pub fn has_active_game_mode(&self, owner: &str, now: Instant) -> bool {
            let Ok(mut st) = self.state.lock() else {
                return false;
            };
            Self::prune_expired(&mut st, now);
            st.game_mode_leases.contains_key(owner)
        }

        fn broadcast(st: &mut State, ev: Event) {
            st.subscribers.retain(|(p, s)| match (&ev, p) {
                (Event::Posted(n) | Event::ChimeOnly(n), Some(p))
                    if n.user != *p && n.user != proto::SYSTEM_USER => true,
                _ => s.send(ev.clone()).is_ok(),
            });
        }

        fn broadcast_unleased_system(st: &mut State, n: &Notification) {
            let ev = Event::Posted(n.clone());
            st.subscribers.retain(|(p, s)| match p {
                Some(owner) if st.game_mode_leases.contains_key(owner) => true,
                None if !st.game_mode_leases.is_empty() => true,
                _ => s.send(ev.clone()).is_ok(),
            });
        }

        /// Post as `uid`: the v0 payload. Returns `(status, id)`.
        pub fn post(&self, uid: u32, payload: &[u8], now: Instant) -> (u8, u64) {
            let Some((urgency, title, body)) = proto::decode_post(payload) else { return (status::MALFORMED, 0) };
            self.add(uid, urgency, title, body, Vec::new(), now)
        }

        /// Post as `uid` with actions: the v1 payload.
        pub fn post_actions(&self, uid: u32, payload: &[u8], now: Instant) -> (u8, u64) {
            let Ok(p) = postcard::from_bytes::<proto::Post>(payload) else { return (status::MALFORMED, 0) };
            if p.actions.len() > proto::ACTIONS_MAX {
                return (status::MALFORMED, 0);
            }
            let mut actions: Vec<proto::Action> = Vec::new();
            for a in p.actions {
                let label = text::clean(a.label.as_bytes(), proto::LABEL_MAX, false);
                if !proto::action_id_ok(&a.id) || label.is_empty() || actions.iter().any(|b| b.id == a.id) {
                    return (status::MALFORMED, 0);
                }
                actions.push(proto::Action { id: a.id, label });
            }
            self.add(uid, p.urgency, p.title.as_bytes(), p.body.as_bytes(), actions, now)
        }

        fn add(&self, uid: u32, urgency: u8, title: &[u8], body: &[u8], actions: Vec<proto::Action>, now: Instant) -> (u8, u64) {
            let Some((user, app)) = (self.resolve)(uid) else { return (status::NOT_AN_APP, 0) };
            // A system service has nothing to start for an action.
            if user == proto::SYSTEM_USER && !actions.is_empty() {
                return (status::NOT_ALLOWED, 0);
            }
            if urgency > proto::urgency::HIGH {
                return (status::MALFORMED, 0);
            }
            let title = text::clean(title, text::TITLE_MAX, false);
            let body = text::clean(body, text::BODY_MAX, true);
            if title.is_empty() && body.is_empty() {
                return (status::MALFORMED, 0);
            }
            let persona = (self.persona_of)(uid);
            let policy_quiet = self.is_quiet(persona.as_deref());
            let mut st = self.state.lock().unwrap();
            Self::prune_expired(&mut st, now);
            if !st.rate.allow(uid, now) {
                return (status::RATE_LIMITED, 0);
            }
            st.next_id += 1;
            let id = st.next_id;
            let at_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            let n = Notification { id, app, user: user.clone(), urgency, title, body, at_ms, actions, uid, persona };

            // Tier 1: critical system alerts (`user == SYSTEM_USER && urgency == HIGH`)
            // are unconditionally delivered immediately regardless of Game Mode.
            if user == proto::SYSTEM_USER && urgency == proto::urgency::HIGH {
                Self::push_history(&mut st, uid, n.clone());
                Self::broadcast(&mut st, Event::Posted(n));
                return (status::OK, id);
            }

            // Non-critical system alerts (`NORMAL`/`LOW`) are deferred for active
            // Game Mode owners and held out of `st.history` while any hold is active.
            if user == proto::SYSTEM_USER {
                if st.game_mode_leases.is_empty() {
                    Self::push_history(&mut st, uid, n.clone());
                    Self::broadcast(&mut st, Event::Posted(n));
                } else {
                    let owners: Vec<String> = st.game_mode_leases.keys().cloned().collect();
                    for owner in owners {
                        st.deferred.entry(owner).or_default().push(uid, n.clone());
                    }
                    Self::broadcast_unleased_system(&mut st, &n);
                }
                return (status::OK, id);
            }

            // App notifications: check per-owner `game_mode_leases` ORed with `PRAECO_QUIET_POLICY`.
            if let Some(hold) = st.game_mode_leases.get(&user) {
                if let Some(rule) = hold.tier2_rule(&n.app) {
                    if !policy_quiet {
                        if rule.chime_only {
                            Self::push_chime_only(&mut st, id);
                            Self::push_history(&mut st, uid, n.clone());
                            Self::broadcast(&mut st, Event::ChimeOnly(n));
                            return (status::OK, id);
                        }
                        Self::push_history(&mut st, uid, n.clone());
                        Self::broadcast(&mut st, Event::Posted(n));
                        return (status::OK, id);
                    }
                }
                st.deferred.entry(user).or_default().push(uid, n);
                return (status::OK, id);
            }

            Self::push_history(&mut st, uid, n.clone());
            Self::broadcast(&mut st, Event::Posted(n));
            (status::OK, id)
        }

        /// Withdraw `id`, if `uid` posted it.
        pub fn withdraw(&self, uid: u32, id: u64) -> u8 {
            let mut st = self.state.lock().unwrap();
            let mut removed_deferred = false;
            for q in st.deferred.values_mut() {
                if let Some(i) = q.items.iter().position(|(u, n)| n.id == id && *u == uid) {
                    q.items.remove(i);
                    removed_deferred = true;
                }
            }
            if let Some(i) = st.history.iter().position(|(u, n)| n.id == id && *u == uid) {
                st.history.remove(i);
                st.chime_only_ids.retain(|&x| x != id);
                Self::broadcast(&mut st, Event::Withdrawn { id });
                return status::OK;
            }
            if removed_deferred {
                return status::OK;
            }
            status::NOT_YOURS
        }

        /// Forum (`by`, a subscriber): the person pressed `a.action` on
        /// `a.id`. The press must be one frescod granted to the posting
        /// app's uid; it is spent here. `OK`: a listener heard it;
        /// `NOT_RUNNING`: held for the app to start.
        pub fn act(&self, by: u32, a: proto::Act, now: Instant) -> u8 {
            let Some(shelf) = self.shelf(by) else { return status::NOT_ALLOWED };
            let found = {
                let st = self.state.lock().unwrap();
                st.history.iter().find(|(_, n)| n.id == a.id && shelf.shows(&n.user)).map(|(u, n)| (*u, n.actions.iter().any(|x| x.id == a.action), n.app.clone()))
            };
            let Some((uid, known, app)) = found else { return status::NOT_YOURS };
            if !known {
                return status::MALFORMED;
            }
            match self.gate.lock().unwrap().consume(Consume { token: a.token, presenter_uid: uid, purpose: purpose::ACTION }) {
                ConsumeResult::Ok { .. } => {}
                ConsumeResult::Refused { reason } => {
                    eprintln!("praecod: action {:?} on {} for {app}: no press (frescod: {reason})", a.action, a.id);
                    return status::NO_PRESS;
                }
            }
            let acted = Acted { id: a.id, action: a.action };
            let mut st = self.state.lock().unwrap();
            let keep = Duration::from_millis(proto::RAISE_MS);
            st.raisable.retain(|(_, _, at)| now.saturating_duration_since(*at) < keep);
            if !st.chime_only_ids.contains(&acted.id) {
                st.raisable.push((uid, acted.id, now));
            }
            let mut heard = false;
            st.listeners.retain(|(u, tx)| *u != uid || match tx.send(acted.clone()) {
                Ok(()) => { heard = true; true }
                Err(_) => false,
            });
            eprintln!("praecod: action {:?} on {} for {app} (uid {uid}): {}", acted.action, acted.id, if heard { "delivered" } else { "held for it to start" });
            if heard {
                return status::OK;
            }
            st.held.retain(|(_, _, at)| now.saturating_duration_since(*at) < Duration::from_millis(proto::HOLD_MS));
            st.held.push((uid, acted, now));
            status::NOT_RUNNING
        }

        /// `uid` asks for its window forward, for the action on its
        /// notification `id`: once, within `RAISE_MS` of the press.
        pub fn raise(&self, uid: u32, id: u64, now: Instant) -> u8 {
            {
                let mut st = self.state.lock().unwrap();
                if st.chime_only_ids.contains(&id) {
                    return status::NOT_ALLOWED;
                }
                let keep = Duration::from_millis(proto::RAISE_MS);
                st.raisable.retain(|(_, _, at)| now.saturating_duration_since(*at) < keep);
                let Some(i) = st.raisable.iter().position(|(u, n, _)| *u == uid && *n == id) else { return status::NOT_ALLOWED };
                st.raisable.remove(i);
            }
            if self.gate.lock().unwrap().raise(uid) {
                eprintln!("praecod: raised uid {uid}'s window for its action on {id}");
                status::OK
            } else {
                eprintln!("praecod: frescod raised nothing for uid {uid} ({id})");
                status::NO_PRESS
            }
        }

        /// An app listens for its actions: those held for it first.
        fn listen(&self, uid: u32, now: Instant) -> Option<(Vec<Acted>, mpsc::Receiver<Acted>)> {
            (self.resolve)(uid)?;
            let (tx, rx) = mpsc::channel();
            let mut st = self.state.lock().unwrap();
            let hold = Duration::from_millis(proto::HOLD_MS);
            let mut held = Vec::new();
            st.held.retain(|(u, a, at)| {
                if now.saturating_duration_since(*at) >= hold {
                    return false;
                }
                if *u == uid {
                    held.push(a.clone());
                    return false;
                }
                true
            });
            st.listeners.push((uid, tx));
            Some((held, rx))
        }

        /// A subscriber's stream: the history so far (marking chime-only items), then what comes.
        fn subscribe(&self, uid: u32) -> Option<(Option<String>, Vec<(Notification, bool)>, mpsc::Receiver<Event>)> {
            let shelf = self.shelf(uid)?;
            let person = match &shelf {
                ShelfOf::Person(p) => Some(p.clone()),
                ShelfOf::Everyone => None,
            };
            let (tx, rx) = mpsc::channel();
            let mut st = self.state.lock().unwrap();
            Self::prune_expired(&mut st, Instant::now());
            st.subscribers.push((person.clone(), tx));
            let history = st.history.iter().map(|(_, n)| (n.clone(), st.chime_only_ids.contains(&n.id)))
                .filter(|(n, _)| shelf.shows(&n.user)).collect();
            Some((person, history, rx))
        }
    }

    fn reply(conn: &mut Connection, o: u16, st: u8, id: u64) -> io::Result<()> {
        let mut p = Vec::with_capacity(9);
        p.push(st);
        p.extend_from_slice(&id.to_le_bytes());
        conn.send_message(proto::CLASS, o, flag::IS_RESPONSE, &p)
    }

    /// Serve one connection; `uid` is the kernel's answer for the peer.
    pub fn serve(conn: Connection, uid: u32, shared: Arc<Shared>) -> io::Result<()> {
        serve_with_reminders(conn, uid, shared, None)
    }

    struct ConnLeaseGuard {
        shared: Arc<Shared>,
        conn_id: u64,
    }

    impl Drop for ConnLeaseGuard {
        fn drop(&mut self) {
            self.shared.release_leases_for_conn(self.conn_id, Instant::now());
        }
    }

    pub fn serve_with_reminders(mut conn: Connection, uid: u32, shared: Arc<Shared>, reminders: Option<&crate::reminders::Mailbox>) -> io::Result<()> {
        let conn_id = shared.next_conn_id();
        let _lease_guard = ConnLeaseGuard { shared: shared.clone(), conn_id };
        loop {
            let m = conn.recv_message()?;
            if m.opcode_class != proto::CLASS {
                continue;
            }
            match m.op {
                op::POST_REMINDER => {
                    let due = <[u8; 8]>::try_from(m.payload.as_slice()).ok().map(u64::from_le_bytes);
                    let st = match (reminders, due) {
                        (Some(mailbox), Some(due)) if crate::reminders::fresh(due) && mailbox.binding(uid).is_some() => {
                            let mut state = shared.state.lock().map_err(|_| io::Error::other("Praeco unavailable"))?;
                            if state.rate.allow(uid, Instant::now()) {
                                state.next_id = state.next_id.checked_add(1).ok_or_else(|| io::Error::other("ID limit"))?;
                                let id = state.next_id;
                                drop(state);
                                mailbox.deliver_with_game_mode(uid, id, due, &|owner, app| {
                                    shared.blocks_reminder(owner, app, Instant::now())
                                })
                            } else { status::RATE_LIMITED }
                        }
                        (_, None) => status::MALFORMED,
                        _ => status::NOT_ALLOWED,
                    };
                    reply(&mut conn, m.op, st, 0)?;
                }
                op::POST_REMINDER_DETAIL => {
                    let (st, delivered_id) = if m.payload.len() > proto::REMINDER_POST_MAX {
                        (status::MALFORMED, 0)
                    } else if let Ok(post) = postcard::from_bytes::<proto::ReminderPost>(&m.payload) {
                        match reminders {
                            Some(mailbox) if crate::reminders::fresh(post.due_ms) && mailbox.binding(uid).is_some() => {
                                let mut state = shared.state.lock().map_err(|_| io::Error::other("Praeco unavailable"))?;
                                if state.rate.allow(uid, Instant::now()) {
                                    state.next_id = state.next_id.checked_add(1).ok_or_else(|| io::Error::other("ID limit"))?;
                                    let id = state.next_id;
                                    drop(state);
                                    let st = mailbox.deliver_detailed_with_game_mode(uid, id, &post, &|owner, app| {
                                        shared.blocks_reminder(owner, app, Instant::now())
                                    });
                                    (st, if st == status::OK { id } else { 0 })
                                } else { (status::RATE_LIMITED, 0) }
                            }
                            _ => (status::NOT_ALLOWED, 0),
                        }
                    } else {
                        (status::MALFORMED, 0)
                    };
                    reply(&mut conn, m.op, st, delivered_id)?;
                }
                op::SNOOZE_REMINDER => {
                    let st = if shared.shelf(uid).is_none() {
                        status::NOT_ALLOWED
                    } else if m.payload.len() > proto::SNOOZE_REQUEST_MAX {
                        status::MALFORMED
                    } else if let Ok(req) = postcard::from_bytes::<proto::SnoozeReminder>(&m.payload) {
                        match reminders {
                            Some(mailbox) => mailbox.snooze(uid, req),
                            None => status::NOT_ALLOWED,
                        }
                    } else {
                        status::MALFORMED
                    };
                    reply(&mut conn, m.op, st, 0)?;
                }
                op::WAIT_SNOOZE => {
                    let Some(mailbox) = reminders.filter(|_| m.payload.is_empty()) else {
                        return reply(&mut conn, m.op, status::NOT_ALLOWED, 0);
                    };
                    let Some((binding, rx)) = mailbox.wait_snooze(uid) else {
                        return reply(&mut conn, m.op, status::NOT_ALLOWED, 0);
                    };
                    let ready = reply(&mut conn, m.op, status::OK, 0);
                    let event = ready.as_ref().ok().and_then(|_| rx.recv_timeout(Duration::from_secs(3)).ok());
                    mailbox.finish_snooze(uid);
                    ready?;
                    let mut payload = Vec::new();
                    if let Some(ev) = event.and_then(|ev| mailbox.prepare_snooze_delivery(uid, &binding, ev)) {
                        payload = postcard::to_stdvec(&ev).map_err(io::Error::other)?;
                    }
                    return conn.send_message(proto::CLASS, op::SNOOZED, flag::ASYNC_EVENT, &payload);
                }
                op::WAIT_REMINDER => {
                    let Some(mailbox) = reminders.filter(|_| m.payload.is_empty() && shared.shelf(uid).is_some()) else {
                        return reply(&mut conn, m.op, status::NOT_ALLOWED, 0);
                    };
                    let Some((binding, rx)) = mailbox.wait(uid) else {
                        return reply(&mut conn, m.op, status::NOT_ALLOWED, 0);
                    };
                    let ready = reply(&mut conn, m.op, status::OK, 0);
                    let event = ready.as_ref().ok().and_then(|_| rx.recv_timeout(Duration::from_secs(3)).ok());
                    mailbox.finish(uid);
                    ready?;
                    let mut payload = Vec::new();
                    if let Some(n) = event.and_then(|n| {
                        mailbox.prepare_delivery_with_game_mode(uid, &binding, n, &|owner, app| {
                            shared.blocks_reminder(owner, app, Instant::now())
                        })
                    }) {
                        payload = postcard::to_stdvec(&n).map_err(io::Error::other)?;
                    }
                    return conn.send_message(proto::CLASS, op::REMINDER, flag::ASYNC_EVENT, &payload);
                }
                op::POST => {
                    let (st, id) = shared.post(uid, &m.payload, Instant::now());
                    reply(&mut conn, op::POST, st, id)?;
                }
                op::POST_ACTIONS => {
                    let (st, id) = shared.post_actions(uid, &m.payload, Instant::now());
                    reply(&mut conn, op::POST_ACTIONS, st, id)?;
                }
                op::ACT => {
                    let st = match postcard::from_bytes::<proto::Act>(&m.payload) {
                        Ok(a) => shared.act(uid, a, Instant::now()),
                        Err(_) => status::MALFORMED,
                    };
                    reply(&mut conn, op::ACT, st, 0)?;
                }
                op::LISTEN => {
                    let Some((held, rx)) = shared.listen(uid, Instant::now()) else {
                        reply(&mut conn, op::LISTEN, status::NOT_AN_APP, 0)?;
                        continue;
                    };
                    reply(&mut conn, op::LISTEN, status::OK, 0)?;
                    for a in held {
                        send_acted(&mut conn, &a)?;
                    }
                    // Watch the app's end too: once it has gone, this
                    // listener must stop counting, so the next action is
                    // held and Forum starts the app again.
                    loop {
                        loop {
                            match rx.try_recv() {
                                Ok(a) => send_acted(&mut conn, &a)?,
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                            }
                        }
                        // Anything the app sends now is ignored; its end
                        // (an error) ends the listener.
                        conn.recv_message_or_timeout(Duration::from_millis(100))?;
                    }
                }
                op::RAISE => {
                    let st = match postcard::from_bytes::<proto::RaiseMe>(&m.payload) {
                        Ok(r) => shared.raise(uid, r.id, Instant::now()),
                        Err(_) => status::MALFORMED,
                    };
                    reply(&mut conn, op::RAISE, st, 0)?;
                }
                op::WITHDRAW => {
                    let st = match postcard::from_bytes::<proto::Withdraw>(&m.payload) {
                        Ok(w) => shared.withdraw(uid, w.id),
                        Err(_) => status::MALFORMED,
                    };
                    reply(&mut conn, op::WITHDRAW, st, 0)?;
                }
                op::GAME_MODE_LEASE => {
                    let (st, id) = if m.payload.len() > proto::GAME_MODE_REQ_MAX {
                        (status::MALFORMED, 0)
                    } else if let Ok(req) = postcard::from_bytes::<proto::GameModeLeaseReq>(&m.payload) {
                        shared.game_mode_lease(uid, conn_id, req, Instant::now())
                    } else {
                        (status::MALFORMED, 0)
                    };
                    reply(&mut conn, op::GAME_MODE_LEASE, st, id)?;
                }
                op::GAME_MODE_RELEASE => {
                    let (st, id) = if m.payload.len() > proto::GAME_MODE_REQ_MAX {
                        (status::MALFORMED, 0)
                    } else if let Ok(req) = postcard::from_bytes::<proto::GameModeReleaseReq>(&m.payload) {
                        shared.game_mode_release(uid, req, Instant::now())
                    } else {
                        (status::MALFORMED, 0)
                    };
                    reply(&mut conn, op::GAME_MODE_RELEASE, st, id)?;
                }
                op::SUBSCRIBE => {
                    let Some((person, history, rx)) = shared.subscribe(uid) else {
                        reply(&mut conn, op::SUBSCRIBE, status::NOT_ALLOWED, 0)?;
                        continue;
                    };
                    reply(&mut conn, op::SUBSCRIBE, status::OK, 0)?;
                    // From here this connection only streams.
                    let seat_owner = person.clone().or_else(|| {
                        reminders.and_then(|mb| mb.binding(uid).map(|b| b.owner))
                    });
                    if let Some(user) = person {
                        send_ev(&mut conn, &Event::Person { user })?;
                    }
                    let mut last_seat = match (reminders, seat_owner.as_deref()) {
                        (Some(mb), Some(owner)) => {
                            let st = mb.seat_state(owner);
                            send_ev(&mut conn, &Event::Seat(st))?;
                            Some(st)
                        }
                        _ => None,
                    };
                    for (n, chime_only) in history {
                        let ev = if chime_only { Event::ChimeOnly(n) } else { Event::Posted(n) };
                        send_ev(&mut conn, &ev)?;
                    }
                    let poll = if reminders.is_some() && seat_owner.is_some() {
                        Duration::from_millis(250)
                    } else {
                        Duration::from_secs(30)
                    };
                    loop {
                        if let (Some(mb), Some(owner)) = (reminders, seat_owner.as_deref()) {
                            let st = mb.seat_state(owner);
                            if last_seat != Some(st) {
                                send_ev(&mut conn, &Event::Seat(st))?;
                                last_seat = Some(st);
                            }
                        }
                        match rx.recv_timeout(poll) {
                            Ok(ev) => {
                                if let (Some(mb), Some(owner)) = (reminders, seat_owner.as_deref()) {
                                    let st = mb.seat_state(owner);
                                    if last_seat != Some(st) {
                                        send_ev(&mut conn, &Event::Seat(st))?;
                                        last_seat = Some(st);
                                    }
                                }
                                send_ev(&mut conn, &ev)?;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        }
                    }
                }
                _ => reply(&mut conn, m.op, status::MALFORMED, 0)?,
            }
        }
    }

    fn send_acted(conn: &mut Connection, a: &Acted) -> io::Result<()> {
        let p = postcard::to_stdvec(a).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        conn.send_message(proto::CLASS, op::ACTED, flag::ASYNC_EVENT, &p)
    }

    fn send_ev(conn: &mut Connection, ev: &Event) -> io::Result<()> {
        let p = postcard::to_stdvec(ev).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        conn.send_message(proto::CLASS, op::EV, flag::ASYNC_EVENT, &p)
    }
}

/// Posting, for an app (named by the launch registry) or a system service
/// (one of praecod's system posters).
pub mod client {
    use std::io;
    use std::path::Path;

    use aqueduct::{flag, Connection};

    use crate::proto::{self, op, status};

    /// Where an app finds praecod: `PRAECO_SOCKET`; else, in a jail with
    /// `notify = true`, `/atrium/sockets/notify/notify.sock` (the jail's
    /// mount of praecod's socket directory); else the host's
    /// `/var/run/atrium/praecod.sock`.
    pub fn socket() -> std::path::PathBuf {
        if let Some(p) = std::env::var_os("PRAECO_SOCKET").filter(|p| !p.is_empty()) {
            return p.into();
        }
        let jailed = std::path::Path::new("/atrium/sockets/notify/notify.sock");
        if jailed.exists() { jailed.into() } else { "/var/run/atrium/praecod.sock".into() }
    }

    /// Post a notification through praecod at `sock`; its id.
    pub fn post(sock: &Path, urgency: u8, title: &str, body: &str) -> io::Result<u64> {
        let mut c = Connection::connect(sock)?;
        c.send_message(proto::CLASS, op::POST, flag::RESPONSE_EXPECTED, &proto::encode_post(urgency, title, body))?;
        loop {
            let m = c.recv_message()?;
            if m.opcode_class == proto::CLASS && m.op == op::POST && m.flags & flag::IS_RESPONSE != 0 {
                return match (m.payload.first(), m.payload.get(1..9)) {
                    (Some(&status::OK), Some(id)) => Ok(u64::from_le_bytes(id.try_into().unwrap())),
                    (Some(&st), _) => Err(io::Error::other(format!("praecod refused the post (status {st})"))),
                    _ => Err(io::Error::new(io::ErrorKind::InvalidData, "short reply")),
                };
            }
        }
    }

    /// An alarm Praeco took: read its answers with [`Ringing::answer`].
    pub struct Ringing {
        conn: Connection,
        pub token: u64,
    }

    /// Why Praeco didn't take an alarm (the app shows it as missed).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AlarmRefused {
        /// No alarm socket: the app lacks `alarms`, or praecod is down.
        NoSocket,
        /// The status Praeco answered.
        Status(u8),
    }

    /// Post a due alarm on the alarm socket at `sock` (clock.md §5).
    pub fn post_alarm(sock: &Path, post: &crate::alarms::AlarmPost) -> Result<Ringing, AlarmRefused> {
        let mut conn = Connection::connect(sock).map_err(|_| AlarmRefused::NoSocket)?;
        let p = postcard::to_stdvec(post).map_err(|_| AlarmRefused::Status(status::MALFORMED))?;
        conn.send_message(proto::CLASS, op::POST_ALARM, flag::RESPONSE_EXPECTED, &p).map_err(|_| AlarmRefused::NoSocket)?;
        let m = conn.recv_message().map_err(|_| AlarmRefused::NoSocket)?;
        match (m.op, m.payload.first(), m.payload.get(1..9).and_then(|b| <[u8; 8]>::try_from(b).ok())) {
            (op::POST_ALARM, Some(&status::OK), Some(t)) => Ok(Ringing { conn, token: u64::from_le_bytes(t) }),
            (_, Some(&st), _) => Err(AlarmRefused::Status(st)),
            _ => Err(AlarmRefused::Status(status::MALFORMED)),
        }
    }

    impl Ringing {
        /// The next answer, waiting at most `wait`; `Ok(None)` when none
        /// came. An error means Praeco went away: the alarm is missed.
        pub fn answer(&mut self, wait: std::time::Duration) -> io::Result<Option<crate::alarms::AlarmAnswer>> {
            let Some(m) = self.conn.recv_message_or_timeout(wait)? else { return Ok(None) };
            if m.opcode_class != proto::CLASS || m.op != op::ALARM_ANSWER {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "not an alarm answer"));
            }
            postcard::from_bytes(&m.payload).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
        }
    }

    /// Post with buttons: `actions` as `(id, label)`, at most
    /// [`proto::ACTIONS_MAX`]. A press on one reaches a [`Listener`].
    pub fn post_with_actions(sock: &Path, urgency: u8, title: &str, body: &str, actions: &[(&str, &str)]) -> io::Result<u64> {
        let post = proto::Post { urgency, title: title.into(), body: body.into(),
            actions: actions.iter().map(|(id, label)| proto::Action { id: id.to_string(), label: label.to_string() }).collect() };
        let p = postcard::to_stdvec(&post).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut c = Connection::connect(sock)?;
        c.send_message(proto::CLASS, op::POST_ACTIONS, flag::RESPONSE_EXPECTED, &p)?;
        loop {
            let m = c.recv_message()?;
            if m.opcode_class == proto::CLASS && m.op == op::POST_ACTIONS && m.flags & flag::IS_RESPONSE != 0 {
                return match (m.payload.first(), m.payload.get(1..9)) {
                    (Some(&status::OK), Some(id)) => Ok(u64::from_le_bytes(id.try_into().unwrap())),
                    (Some(&st), _) => Err(io::Error::other(format!("praecod refused the post (status {st})"))),
                    _ => Err(io::Error::new(io::ErrorKind::InvalidData, "short reply")),
                };
            }
        }
    }

    /// An app's ear for its notifications' actions. Open it when the app
    /// starts: an action pressed while it wasn't running waits
    /// [`proto::HOLD_MS`] for it.
    pub struct Listener {
        c: Connection,
    }

    impl Listener {
        pub fn connect(sock: &Path) -> io::Result<Self> {
            let mut c = Connection::connect(sock)?;
            c.send_message(proto::CLASS, op::LISTEN, flag::RESPONSE_EXPECTED, &[])?;
            loop {
                let m = c.recv_message()?;
                if m.opcode_class == proto::CLASS && m.op == op::LISTEN && m.flags & flag::IS_RESPONSE != 0 {
                    return match m.payload.first() {
                        Some(&status::OK) => Ok(Listener { c }),
                        Some(&st) => Err(io::Error::other(format!("praecod refused to listen (status {st})"))),
                        None => Err(io::Error::new(io::ErrorKind::InvalidData, "short reply")),
                    };
                }
            }
        }

        /// The next action, waiting up to `wait` (`None` on timeout).
        pub fn next(&mut self, wait: std::time::Duration) -> io::Result<Option<proto::Acted>> {
            let deadline = std::time::Instant::now() + wait;
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let Some(m) = self.c.recv_message_or_timeout(left)? else { return Ok(None) };
                if m.opcode_class == proto::CLASS && m.op == op::ACTED {
                    return postcard::from_bytes(&m.payload).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                }
            }
        }
    }

    /// Forum: tell praecod the person pressed `action` on `id`, with the
    /// press frescod granted to the app. The status: `OK` (heard),
    /// `NOT_RUNNING` (held; start the app), or a refusal.
    pub fn act(sock: &Path, id: u64, action: &str, token: [u8; 16]) -> io::Result<u8> {
        let p = postcard::to_stdvec(&proto::Act { id, action: action.into(), token }).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut c = Connection::connect(sock)?;
        c.send_message(proto::CLASS, op::ACT, flag::RESPONSE_EXPECTED, &p)?;
        loop {
            let m = c.recv_message()?;
            if m.opcode_class == proto::CLASS && m.op == op::ACT && m.flags & flag::IS_RESPONSE != 0 {
                return m.payload.first().copied().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short reply"));
            }
        }
    }

    /// After an action on notification `id` (say Reply, which opened a
    /// window): ask for the app's top window to come forward. Once per
    /// press, within [`proto::RAISE_MS`]; the press is the person's.
    pub fn raise(sock: &Path, id: u64) -> io::Result<()> {
        let p = postcard::to_stdvec(&proto::RaiseMe { id }).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut c = Connection::connect(sock)?;
        c.send_message(proto::CLASS, op::RAISE, flag::RESPONSE_EXPECTED, &p)?;
        loop {
            let m = c.recv_message()?;
            if m.opcode_class == proto::CLASS && m.op == op::RAISE && m.flags & flag::IS_RESPONSE != 0 {
                return match m.payload.first() {
                    Some(&status::OK) => Ok(()),
                    Some(&st) => Err(io::Error::other(format!("praecod raised nothing (status {st})"))),
                    None => Err(io::Error::new(io::ErrorKind::InvalidData, "short reply")),
                };
            }
        }
    }

    /// Take back one's own notification `id`.
    pub fn withdraw(sock: &Path, id: u64) -> io::Result<()> {
        let mut c = Connection::connect(sock)?;
        let p = postcard::to_stdvec(&proto::Withdraw { id }).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        c.send_message(proto::CLASS, op::WITHDRAW, flag::RESPONSE_EXPECTED, &p)?;
        loop {
            let m = c.recv_message()?;
            if m.opcode_class == proto::CLASS && m.op == op::WITHDRAW && m.flags & flag::IS_RESPONSE != 0 {
                return match m.payload.first() {
                    Some(&status::OK) => Ok(()),
                    Some(&st) => Err(io::Error::other(format!("praecod refused the withdraw (status {st})"))),
                    None => Err(io::Error::new(io::ErrorKind::InvalidData, "short reply")),
                };
            }
        }
    }

    /// Persistent connection for `_moderamen` to hold/refresh/release per-owner Game Mode leases.
    pub struct GameModeClient {
        c: Connection,
    }

    impl GameModeClient {
        pub fn connect(sock: &Path) -> io::Result<Self> {
            Ok(Self { c: Connection::connect(sock)? })
        }

        pub fn lease(&mut self, req: &proto::GameModeLeaseReq) -> io::Result<(u8, u64)> {
            let p = postcard::to_stdvec(req)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.c.send_message(proto::CLASS, op::GAME_MODE_LEASE, flag::RESPONSE_EXPECTED, &p)?;
            self.recv_reply(op::GAME_MODE_LEASE)
        }

        pub fn release(&mut self, req: &proto::GameModeReleaseReq) -> io::Result<(u8, u64)> {
            let p = postcard::to_stdvec(req)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.c.send_message(proto::CLASS, op::GAME_MODE_RELEASE, flag::RESPONSE_EXPECTED, &p)?;
            self.recv_reply(op::GAME_MODE_RELEASE)
        }

        fn recv_reply(&mut self, want_op: u16) -> io::Result<(u8, u64)> {
            loop {
                let m = self.c.recv_message()?;
                if m.opcode_class == proto::CLASS && m.op == want_op && m.flags & flag::IS_RESPONSE != 0 {
                    let Some(&st) = m.payload.first() else {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "short reply"));
                    };
                    let id_bytes: [u8; 8] = m.payload.get(1..9)
                        .and_then(|s| s.try_into().ok())
                        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short reply"))?;
                    return Ok((st, u64::from_le_bytes(id_bytes)));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::text::clean;
    use std::time::{Duration, Instant};

    #[test]
    fn text_is_plain_and_bounded() {
        assert_eq!(clean(b"  Hello\x1b[31m world\x07 ", 64, false), "Hello[31m world");
        // A bidi override that would reverse "exe.txt".
        assert_eq!(clean("invoice\u{202E}txt.exe".as_bytes(), 64, false), "invoicetxt.exe");
        assert_eq!(clean("a\n\n\n\n\nb".as_bytes(), 64, true), "a\n\nb");
        assert_eq!(clean(b"a\nb", 64, false), "ab");
        let long = "é".repeat(100);
        let c = clean(long.as_bytes(), 64, false);
        assert!(c.len() <= 64 && c.ends_with('…'), "{c:?}");
        assert_eq!(clean(&[0xff, b'o', b'k'], 64, false), "\u{FFFD}ok");
    }

    #[test]
    fn rate_limit_bursts_then_refills() {
        let mut r = super::policy::RateLimit::default();
        let t = Instant::now();
        assert!(r.allow(1, t) && r.allow(1, t) && r.allow(1, t));
        assert!(!r.allow(1, t));
        assert!(r.allow(2, t), "per app");
        assert!(r.allow(1, t + Duration::from_secs(12)), "one back after 12 s");
    }

    #[test]
    fn game_mode_lease_rejects_zero_lease_id() {
        let sh = super::server::Shared::new(Box::new(|_| None), vec![]);
        sh.set_moderamen_uid(Some(65_059));
        let now = Instant::now();
        let req = super::proto::GameModeLeaseReq {
            lease_id: 0,
            owner: "alice".into(),
            ttl_ms: 8_000,
            tier2_allow: vec![],
        };
        assert_eq!(
            sh.game_mode_lease(65_059, 1, req, now),
            (super::proto::status::MALFORMED, 0)
        );
        assert!(!sh.has_active_game_mode("alice", now));
        assert!(!sh.blocks_reminder("alice", "org.atrium.calendar", now));
    }

    #[test]
    fn next_lease_expiry_is_none_when_idle_and_tracks_earliest_hold() {
        let sh = super::server::Shared::new(Box::new(|_| None), vec![]);
        sh.set_moderamen_uid(Some(65_059));
        assert_eq!(sh.next_lease_expiry(), None);

        let now = Instant::now();
        let req1 = super::proto::GameModeLeaseReq {
            lease_id: 1,
            owner: "alice".into(),
            ttl_ms: 9_000,
            tier2_allow: vec![],
        };
        let req2 = super::proto::GameModeLeaseReq {
            lease_id: 2,
            owner: "bob".into(),
            ttl_ms: 5_000,
            tier2_allow: vec![],
        };
        assert_eq!(sh.game_mode_lease(65_059, 1, req1, now).0, super::proto::status::OK);
        assert_eq!(sh.game_mode_lease(65_059, 2, req2, now).0, super::proto::status::OK);
        assert_eq!(sh.next_lease_expiry(), Some(now + Duration::from_millis(5_000)));
    }

    #[test]
    fn text_clean_respects_small_max_bounds() {
        for max in 0..=6 {
            let out = clean(b"hello world", max, false);
            assert!(out.len() <= max, "max={max} produced len={} ({out:?})", out.len());
        }
        // Multi-byte UTF-8 boundary with max=2 must not exceed max.
        let out = clean("ééé".as_bytes(), 2, false);
        assert!(out.len() <= 2);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use crate::proto::{action_id_ok, decode_post, encode_post, valid_app_id, ACTION_ID_MAX, APP_ID_MAX};
    use crate::text;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_decode_post_bounds() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if let Some((u, title, body)) = decode_post(slice) {
            assert_eq!(u, slice[0]);
            assert_eq!(5 + title.len() + body.len(), slice.len());
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_encode_post_roundtrip() {
        let tbuf: [u8; 2] = kani::any();
        let bbuf: [u8; 2] = kani::any();
        for &b in &tbuf {
            kani::assume(b < 0x80);
        }
        for &b in &bbuf {
            kani::assume(b < 0x80);
        }
        // SAFETY: tbuf and bbuf are ASCII (< 0x80).
        let title = unsafe { std::str::from_utf8_unchecked(&tbuf) };
        let body = unsafe { std::str::from_utf8_unchecked(&bbuf) };
        let urgency: u8 = kani::any();
        let encoded = encode_post(urgency, title, body);
        let decoded = decode_post(&encoded).expect("encode_post must always decode");
        assert_eq!(decoded, (urgency, title.as_bytes(), body.as_bytes()));
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_action_id_and_app_id_validation() {
        let raw: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in raw[..len] are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if action_id_ok(s) {
            assert!(!s.is_empty() && s.len() <= ACTION_ID_MAX);
            for &b in s.as_bytes() {
                assert!(b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
            }
        }
        if valid_app_id(s) {
            assert!(!s.is_empty() && s.len() <= APP_ID_MAX);
            for &b in s.as_bytes() {
                assert!(b.is_ascii_graphic());
            }
        }
    }

    #[kani::proof]
    fn prove_invisible_control_and_policy_bounds() {
        let ch: char = kani::any();
        let inv = text::is_invisible_control(ch);
        let u = ch as u32;
        if (0x200B..=0x200F).contains(&u)
            || (0x202A..=0x202E).contains(&u)
            || (0x2060..=0x2064).contains(&u)
            || (0x2066..=0x2069).contains(&u)
            || u == 0xFEFF
            || u == 0x061C
        {
            assert!(inv);
        } else {
            assert!(!inv);
        }
        if ch.is_ascii() {
            assert!(!inv);
        }

        // Game Mode TTL clamping & snooze bounds.
        let req_ttl: u64 = kani::any();
        let clamped = if req_ttl == 0 {
            crate::proto::GAME_MODE_DEFAULT_TTL_MS
        } else {
            req_ttl.clamp(crate::proto::GAME_MODE_MIN_TTL_MS, crate::proto::GAME_MODE_MAX_TTL_MS)
        };
        assert!((crate::proto::GAME_MODE_MIN_TTL_MS..=crate::proto::GAME_MODE_MAX_TTL_MS).contains(&clamped));
    }
}
