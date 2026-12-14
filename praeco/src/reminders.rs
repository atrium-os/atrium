//! Transient reminder delivery with authoritative seat verification,
//! per-persona quiet-hours policy, and lock-screen redaction
//! (docs/spec/calendar.md §6, §7.30; docs/spec/tabula.md §5.3–5.4;
//! docs/spec/lock-screen.md).
//!
//! Only a waiting, registered shelf on the authoritative active seat in the
//! poster's own owner and persona may receive a live reminder. Ordinary
//! subscription history is independent.

use crate::proto::{
    self, op, status, Notification, ReminderPost, ReminderSnoozed, SnoozeReminder,
    MAX_SNOOZE_SECS, MIN_SNOOZE_SECS, SNOOZE_REQUEST_MAX,
};
use crate::quiet::{LocalClock, QuietPolicy};
use crate::seat::{self, SeatState};
use crate::text;
use aqueduct::{envelope, flag, Header};
use portcullis_peer::AppRegistry;
use std::collections::BTreeMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Generic title used whenever reminder details are redacted for a locked seat.
pub const REDACTED_REMINDER_TITLE: &str = "Reminder";

/// Maximum concurrent live-reminder waiters held in memory.
const MAX_WAITERS: usize = 64;

/// Maximum active delivered reminders eligible for a single-use snooze.
const MAX_ACTIVE_REMINDERS: usize = 64;

/// How long an active delivered reminder remains eligible for snooze.
const ACTIVE_REMINDER_TTL: Duration = Duration::from_secs(300);

/// Maximum wire bytes read for a single `op::REMINDER` event.
const MAX_REMINDER_EVENT_BYTES: usize = 2048;

pub fn fresh(due: u64) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|now| u64::try_from(now.as_millis()).ok())
        .and_then(|now| now.checked_sub(due))
        .is_some_and(|age| age < 5000)
}

/// Redact a notification for a locked seat: strip title, location, body, and
/// interactive actions, leaving only generic non-intrusive reminder text.
pub fn redact_for_lock_screen(mut n: Notification, count: usize) -> Notification {
    n.urgency = proto::urgency::LOW;
    n.title = if count <= 1 {
        REDACTED_REMINDER_TITLE.into()
    } else {
        format!("{count} reminders")
    };
    n.body.clear();
    n.actions.clear();
    n
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub owner: String,
    pub persona: Option<String>,
    pub app: String,
    signer: Option<[u8; 32]>,
}

fn binding(reg: &AppRegistry, uid: u32) -> Option<Binding> {
    let (owner, app) = reg.resolve(uid)?;
    if owner == proto::SYSTEM_USER || reg.is_session(uid) {
        return None;
    }
    Some(Binding {
        owner: owner.into(),
        app: app.into(),
        persona: reg.persona(uid)?.map(str::to_owned),
        signer: reg.publisher(uid)?,
    })
}

fn format_body(location: &str, body: &str) -> String {
    let loc = text::clean(location.as_bytes(), proto::LOCATION_MAX, false);
    let body = text::clean(body.as_bytes(), text::BODY_MAX, true);
    match (loc.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (false, true) => loc,
        (true, false) => body,
        (false, false) => text::clean(format!("{loc}\n{body}").as_bytes(), text::BODY_MAX, true),
    }
}

struct Waiter {
    binding: Binding,
    tx: mpsc::SyncSender<Notification>,
}

struct SnoozeWaiter {
    binding: Binding,
    tx: mpsc::SyncSender<ReminderSnoozed>,
}

struct ActiveReminder {
    poster_uid: u32,
    binding: Binding,
    delivered_at: Instant,
}

pub struct Mailbox {
    registry: String,
    seat_path: PathBuf,
    quiet_policy_path: Option<PathBuf>,
    quiet_override: Mutex<Option<QuietPolicy>>,
    clock_override: Mutex<Option<LocalClock>>,
    waiters: Mutex<BTreeMap<u32, Waiter>>,
    snooze_waiters: Mutex<BTreeMap<u32, SnoozeWaiter>>,
    active: Mutex<BTreeMap<u64, ActiveReminder>>,
    shared: Mutex<Option<Weak<crate::server::Shared>>>,
}

impl Mailbox {
    /// Construct a mailbox using the default authoritative seat path
    /// (`PRAECO_SEAT` or Ostiarius's `ACTIVE_SESSION`) and optional
    /// `PRAECO_QUIET_POLICY`.
    pub fn new(registry: String) -> Self {
        Self::with_policy(
            registry,
            seat::default_path(),
            crate::quiet::path_from_env(crate::quiet::ENV_QUIET_POLICY),
        )
    }

    /// Construct a mailbox with explicit authoritative seat and quiet-hours
    /// policy paths.
    pub fn with_policy(
        registry: String,
        seat_path: PathBuf,
        quiet_policy_path: Option<PathBuf>,
    ) -> Self {
        Self {
            registry,
            seat_path,
            quiet_policy_path,
            quiet_override: Mutex::new(None),
            clock_override: Mutex::new(None),
            waiters: Mutex::new(BTreeMap::new()),
            snooze_waiters: Mutex::new(BTreeMap::new()),
            active: Mutex::new(BTreeMap::new()),
            shared: Mutex::new(None),
        }
    }

    /// Link the shared `praeco::server::Shared` state so live reminders obey
    /// additive `game_mode_leases` (ORed with `PRAECO_QUIET_POLICY`).
    pub fn attach_shared(&self, shared: &std::sync::Arc<crate::server::Shared>) {
        if let Ok(mut g) = self.shared.lock() {
            *g = Some(std::sync::Arc::downgrade(shared));
        }
    }

    fn gm_blocks_from_shared(&self, owner: &str, app_id: &str) -> bool {
        let shared = self
            .shared
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(Weak::upgrade));
        shared.is_some_and(|s| s.blocks_reminder(owner, app_id, Instant::now()))
    }

    /// Override the quiet-hours policy in memory (used by tests and callers
    /// managing policy programmatically).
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

    /// Query authoritative seat state for `owner` (fails closed).
    pub fn seat_state(&self, owner: &str) -> SeatState {
        seat::state_for(&self.seat_path, owner)
    }

    /// Evaluate quiet hours for `persona` (fails closed on unreadable/corrupt
    /// policy or unavailable clock).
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
        QuietPolicy::is_quiet_at_path(self.quiet_policy_path.as_deref(), persona, clock)
    }

    pub(crate) fn binding(&self, uid: u32) -> Option<Binding> {
        binding(&AppRegistry::load(&self.registry).ok()?, uid)
    }

    /// Register one bounded live-reminder wait for `uid`.
    /// Fails closed if `uid` is unresolved or its owner is not on the
    /// authoritative active seat.
    pub(crate) fn wait(&self, uid: u32) -> Option<(Binding, mpsc::Receiver<Notification>)> {
        let who = self.binding(uid)?;
        if !self.seat_state(&who.owner).is_active_owner() {
            return None;
        }
        let mut waiters = self.waiters.lock().ok()?;
        if waiters.contains_key(&uid) || waiters.len() >= MAX_WAITERS {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        waiters.insert(
            uid,
            Waiter {
                binding: who.clone(),
                tx,
            },
        );
        Some((who, rx))
    }

    pub(crate) fn finish(&self, uid: u32) {
        if let Ok(mut w) = self.waiters.lock() {
            w.remove(&uid);
        }
    }

    /// Deliver a bare (generic) live reminder for `uid` with due timestamp.
    pub fn deliver(&self, uid: u32, id: u64, due: u64) -> u8 {
        self.deliver_inner(uid, id, due, None, &|_, _| false)
    }

    pub(crate) fn deliver_with_game_mode(
        &self,
        uid: u32,
        id: u64,
        due: u64,
        gm_blocks: &dyn Fn(&str, &str) -> bool,
    ) -> u8 {
        self.deliver_inner(uid, id, due, None, gm_blocks)
    }

    /// Deliver a detailed live reminder for `uid`, enforcing authoritative
    /// seat presence, quiet-hours suppression, persona isolation, and
    /// lock-screen redaction before dispatching to any waiting receiver.
    pub fn deliver_detailed(&self, uid: u32, id: u64, post: &ReminderPost) -> u8 {
        self.deliver_inner(uid, id, post.due_ms, Some(post), &|_, _| false)
    }

    pub(crate) fn deliver_detailed_with_game_mode(
        &self,
        uid: u32,
        id: u64,
        post: &ReminderPost,
        gm_blocks: &dyn Fn(&str, &str) -> bool,
    ) -> u8 {
        self.deliver_inner(uid, id, post.due_ms, Some(post), gm_blocks)
    }

    fn deliver_inner(
        &self,
        uid: u32,
        id: u64,
        due: u64,
        detail: Option<&ReminderPost>,
        gm_blocks: &dyn Fn(&str, &str) -> bool,
    ) -> u8 {
        let Ok(reg) = AppRegistry::load(&self.registry) else {
            return status::NOT_ALLOWED;
        };
        let Some(poster) = binding(&reg, uid) else {
            return status::NOT_ALLOWED;
        };
        let seat = self.seat_state(&poster.owner);
        if !seat.is_active_owner() {
            return status::NOT_ALLOWED;
        }
        if self.is_quiet(poster.persona.as_deref())
            || self.gm_blocks_from_shared(&poster.owner, &poster.app)
            || gm_blocks(&poster.owner, &poster.app)
        {
            return status::QUIET;
        }

        let (urgency, title, body) = match (detail, seat) {
            (Some(post), SeatState::ActiveUnlocked) => {
                let cleaned_title = text::clean(post.title.as_bytes(), text::TITLE_MAX, false);
                let title = if cleaned_title.is_empty() {
                    REDACTED_REMINDER_TITLE.into()
                } else {
                    cleaned_title
                };
                let body = format_body(&post.location, &post.body);
                (proto::urgency::NORMAL, title, body)
            }
            _ => (
                proto::urgency::LOW,
                REDACTED_REMINDER_TITLE.into(),
                String::new(),
            ),
        };

        let mut notice = Notification {
            id,
            uid,
            at_ms: due,
            app: poster.app.clone(),
            user: poster.owner.clone(),
            persona: poster.persona.clone(),
            urgency,
            title,
            body,
            actions: vec![],
        };
        if seat.is_locked() {
            notice = redact_for_lock_screen(notice, 1);
        }

        let Ok(waiters) = self.waiters.lock() else {
            return status::NOT_ALLOWED;
        };
        for (&receiver, w) in waiters.iter() {
            if w.binding.owner != poster.owner
                || w.binding.persona != poster.persona
                || binding(&reg, receiver).as_ref() != Some(&w.binding)
            {
                continue;
            }
            let receiver_seat = self.seat_state(&w.binding.owner);
            if !receiver_seat.is_active_owner() {
                continue;
            }
            let outbound = if receiver_seat.is_locked() {
                redact_for_lock_screen(notice.clone(), 1)
            } else {
                notice.clone()
            };
            if w.tx.try_send(outbound).is_ok() {
                drop(waiters);
                self.record_active(id, uid, poster);
                return status::OK;
            }
        }
        status::NOT_RUNNING
    }

    fn record_active(&self, id: u64, poster_uid: u32, binding: Binding) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        let now = Instant::now();
        active.retain(|_, v| now.saturating_duration_since(v.delivered_at) < ACTIVE_REMINDER_TTL);
        while active.len() >= MAX_ACTIVE_REMINDERS {
            let Some(&oldest) = active.keys().next() else {
                break;
            };
            active.remove(&oldest);
        }
        active.insert(
            id,
            ActiveReminder {
                poster_uid,
                binding,
                delivered_at: now,
            },
        );
    }

    /// Register one bounded wait for snooze requests targeting `uid`'s own reminders.
    pub(crate) fn wait_snooze(
        &self,
        uid: u32,
    ) -> Option<(Binding, mpsc::Receiver<ReminderSnoozed>)> {
        let who = self.binding(uid)?;
        if !self.seat_state(&who.owner).is_active_owner() {
            return None;
        }
        let mut waiters = self.snooze_waiters.lock().ok()?;
        if waiters.contains_key(&uid) || waiters.len() >= MAX_WAITERS {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        waiters.insert(
            uid,
            SnoozeWaiter {
                binding: who.clone(),
                tx,
            },
        );
        Some((who, rx))
    }

    pub(crate) fn finish_snooze(&self, uid: u32) {
        if let Ok(mut w) = self.snooze_waiters.lock() {
            w.remove(&uid);
        }
    }

    /// Handle a subscriber's snooze request for an active reminder `req.id`.
    /// Enforces bounded duration, unlocked authoritative seat (fail closed on
    /// locked/corrupt/inactive/missing seat), same owner & persona isolation,
    /// and single-use consumption (no stale replay).
    pub(crate) fn snooze(&self, by_uid: u32, req: SnoozeReminder) -> u8 {
        if !(MIN_SNOOZE_SECS..=MAX_SNOOZE_SECS).contains(&req.duration_secs) {
            return status::MALFORMED;
        }
        let Ok(reg) = AppRegistry::load(&self.registry) else {
            return status::NOT_ALLOWED;
        };
        let Some(caller) = binding(&reg, by_uid) else {
            return status::NOT_ALLOWED;
        };
        if !self.seat_state(&caller.owner).is_unlocked() {
            return status::NOT_ALLOWED;
        }
        let target = {
            let Ok(mut active) = self.active.lock() else {
                return status::NOT_ALLOWED;
            };
            let now = Instant::now();
            active
                .retain(|_, v| now.saturating_duration_since(v.delivered_at) < ACTIVE_REMINDER_TTL);
            let Some(found) = active.get(&req.id) else {
                return status::NOT_YOURS;
            };
            if found.binding.owner != caller.owner || found.binding.persona != caller.persona {
                return status::NOT_ALLOWED;
            }
            let Some(entry) = active.remove(&req.id) else {
                return status::NOT_YOURS;
            };
            entry
        };

        let Ok(waiters) = self.snooze_waiters.lock() else {
            return status::NOT_ALLOWED;
        };
        if let Some(w) = waiters.get(&target.poster_uid) {
            if w.binding == target.binding
                && binding(&reg, target.poster_uid).as_ref() == Some(&target.binding)
                && w.tx
                    .try_send(ReminderSnoozed {
                        id: req.id,
                        duration_secs: req.duration_secs,
                    })
                    .is_ok()
            {
                return status::OK;
            }
        }
        status::NOT_RUNNING
    }

    /// Re-verify binding and unlocked authoritative seat before delivering
    /// `op::SNOOZED` to the posting app.
    pub(crate) fn prepare_snooze_delivery(
        &self,
        uid: u32,
        expected: &Binding,
        ev: ReminderSnoozed,
    ) -> Option<ReminderSnoozed> {
        if self.binding(uid).as_ref() != Some(expected) {
            return None;
        }
        if !self.seat_state(&expected.owner).is_unlocked() {
            return None;
        }
        Some(ev)
    }

    /// Re-verify freshness, binding, authoritative seat, lock state, and quiet
    /// hours immediately before transmitting `op::REMINDER` on the wire so a
    /// lock or user switch during the wait cannot leak private details.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn prepare_delivery(
        &self,
        uid: u32,
        expected: &Binding,
        n: Notification,
    ) -> Option<Notification> {
        self.prepare_delivery_with_game_mode(uid, expected, n, &|_, _| false)
    }

    pub(crate) fn prepare_delivery_with_game_mode(
        &self,
        uid: u32,
        expected: &Binding,
        n: Notification,
        gm_blocks: &dyn Fn(&str, &str) -> bool,
    ) -> Option<Notification> {
        if !fresh(n.at_ms) || self.binding(uid).as_ref() != Some(expected) {
            return None;
        }
        let seat = self.seat_state(&expected.owner);
        if !seat.is_active_owner()
            || self.is_quiet(expected.persona.as_deref())
            || self.gm_blocks_from_shared(&expected.owner, &n.app)
            || gm_blocks(&expected.owner, &n.app)
        {
            return None;
        }
        if seat.is_locked() {
            Some(redact_for_lock_screen(n, 1))
        } else {
            Some(n)
        }
    }
}

fn exchange_reply(sock: &Path, operation: u16, payload: &[u8]) -> io::Result<(UnixStream, u8, u64)> {
    let mut s = UnixStream::connect(sock)?;
    s.set_write_timeout(Some(Duration::from_secs(1)))?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let len = u32::try_from(payload.len()).map_err(io::Error::other)?;
    envelope::write_message(
        &mut s,
        Header::new(proto::CLASS, operation, flag::RESPONSE_EXPECTED, len),
        payload,
    )?;
    let mut buffer = [0; 9];
    let (h, p) = envelope::read_message(&mut s, &mut buffer)?;
    if h.opcode_class != proto::CLASS
        || h.op != operation
        || h.flags != flag::IS_RESPONSE
        || p.len() != 9
    {
        return Err(io::Error::other("Invalid live reminder reply"));
    }
    let Some(&st) = p.first() else {
        return Err(io::Error::other("Short live reminder reply"));
    };
    let id_bytes: [u8; 8] = p
        .get(1..9)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| io::Error::other("Short live reminder reply"))?;
    Ok((s, st, u64::from_le_bytes(id_bytes)))
}

fn request(sock: &Path, operation: u16, payload: &[u8]) -> io::Result<UnixStream> {
    let (s, st, _) = exchange_reply(sock, operation, payload)?;
    if st != status::OK {
        return Err(io::Error::other("Live reminder unavailable"));
    }
    Ok(s)
}

/// The original due time is the only caller-supplied field.
pub fn post(sock: &Path, due_ms: u64) -> io::Result<()> {
    request(sock, op::POST_REMINDER, &due_ms.to_le_bytes()).map(drop)
}

/// Post a detailed live reminder. Returns the Praeco status code (`OK`,
/// `QUIET`, `NOT_RUNNING`, `NOT_ALLOWED`, `RATE_LIMITED`, or `MALFORMED`).
pub fn post_detail(sock: &Path, post: &ReminderPost) -> io::Result<u8> {
    post_detail_with_id(sock, post).map(|(st, _)| st)
}

/// Post a detailed live reminder, returning `(status, delivered_id)`.
/// `delivered_id` is non-zero when `status == OK` and can be matched against
/// a subsequent `watch_snooze` event.
pub fn post_detail_with_id(sock: &Path, post: &ReminderPost) -> io::Result<(u8, u64)> {
    let payload = postcard::to_stdvec(post)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if payload.len() > proto::REMINDER_POST_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Reminder post exceeds maximum size",
        ));
    }
    let (_, st, id) = exchange_reply(sock, op::POST_REMINDER_DETAIL, &payload)?;
    Ok((st, id))
}

/// Shelf: request a bounded snooze on delivered reminder `id`.
/// Returns the Praeco status (`OK`, `NOT_RUNNING`, `NOT_ALLOWED`, `NOT_YOURS`,
/// or `MALFORMED`). Always refused on a locked or inactive seat.
pub fn snooze(sock: &Path, id: u64, duration_secs: u32) -> io::Result<u8> {
    if !(MIN_SNOOZE_SECS..=MAX_SNOOZE_SECS).contains(&duration_secs) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Snooze duration out of range",
        ));
    }
    let req = SnoozeReminder { id, duration_secs };
    let payload = postcard::to_stdvec(&req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if payload.len() > SNOOZE_REQUEST_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Snooze request exceeds maximum size",
        ));
    }
    let (_, st, _) = exchange_reply(sock, op::SNOOZE_REMINDER, &payload)?;
    Ok(st)
}

/// Calendar app: register a bounded wait for one snooze request on its own
/// delivered reminder.
pub fn watch_snooze(sock: &Path, ready: impl FnOnce()) -> io::Result<Option<ReminderSnoozed>> {
    let mut s = request(sock, op::WAIT_SNOOZE, &[])?;
    ready();
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buffer = [0; SNOOZE_REQUEST_MAX];
    let (h, p) = envelope::read_message(&mut s, &mut buffer)?;
    if h.opcode_class != proto::CLASS || h.op != op::SNOOZED || h.flags != flag::ASYNC_EVENT {
        return Err(io::Error::other("Invalid snooze event"));
    }
    if p.is_empty() {
        return Ok(None);
    }
    let ev: ReminderSnoozed = postcard::from_bytes(p).map_err(io::Error::other)?;
    if !(MIN_SNOOZE_SECS..=MAX_SNOOZE_SECS).contains(&ev.duration_secs) {
        return Err(io::Error::other("Invalid snooze duration"));
    }
    Ok(Some(ev))
}

/// Register a single bounded wait. An empty result lets the shelf reconnect.
pub fn watch(sock: &Path, ready: impl FnOnce()) -> io::Result<Option<Notification>> {
    let mut s = request(sock, op::WAIT_REMINDER, &[])?;
    ready();
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buffer = [0; MAX_REMINDER_EVENT_BYTES];
    let (h, p) = envelope::read_message(&mut s, &mut buffer)?;
    if h.opcode_class != proto::CLASS || h.op != op::REMINDER || h.flags != flag::ASYNC_EVENT {
        return Err(io::Error::other("Invalid private reminder event"));
    }
    if p.is_empty() {
        return Ok(None);
    }
    let n: Notification = postcard::from_bytes(p).map_err(io::Error::other)?;
    Ok(fresh(n.at_ms).then_some(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quiet::QuietWindow;
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, Write};
    use std::os::unix::fs::OpenOptionsExt;

    fn now_ms() -> u64 {
        u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    fn temp_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "praeco-reminders-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("registry");
        let seat = dir.join("active-session");
        (dir, reg, seat)
    }

    #[test]
    fn a_waiter_rebound_to_another_persona_cannot_receive_the_original_offer() {
        let (dir, path, seat_path) = temp_fixture("rebound");
        fs::write(&seat_path, "alice\n").unwrap();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let calendar = "501 alice org.atrium.calendar persona=work";
        writeln!(file, "{calendar}\n502 alice org.atrium.forum persona=work").unwrap();
        let mailbox = Mailbox::with_policy(path.to_str().unwrap().to_owned(), seat_path, None);
        let (_, rx) = mailbox.wait(502).unwrap();
        assert!(mailbox.wait(503).is_none());
        assert!(mailbox.wait(502).is_none());

        file.rewind().unwrap();
        file.set_len(0).unwrap();
        writeln!(file, "{calendar}\n502 alice org.atrium.forum").unwrap();
        assert_eq!(mailbox.deliver(501, 1, 10), status::NOT_RUNNING);
        assert!(rx.try_recv().is_err());
        mailbox.finish(502);

        file.rewind().unwrap();
        file.set_len(0).unwrap();
        writeln!(file, "{calendar}\n502 alice org.atrium.forum persona=work").unwrap();
        let (_, rx) = mailbox.wait(502).unwrap();
        assert_eq!(mailbox.deliver(501, 2, 20), status::OK);
        let n = rx.try_recv().unwrap();
        assert_eq!(
            (n.id, n.at_ms, n.user.as_str(), n.persona.as_deref()),
            (2, 20, "alice", Some("work"))
        );
        assert!(n.body.is_empty() && n.actions.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_inactive_or_wrong_user_seat_fails_closed() {
        let (dir, reg, seat_path) = temp_fixture("seat-closed");
        fs::write(
            &reg,
            "501 alice org.atrium.calendar persona=work\n\
             502 alice org.atrium.forum persona=work\n",
        )
        .unwrap();
        let mailbox = Mailbox::with_policy(reg.to_str().unwrap().to_owned(), seat_path.clone(), None);

        // Missing seat file: wait and delivery both fail closed.
        assert!(mailbox.wait(502).is_none());
        assert_eq!(mailbox.deliver(501, 1, now_ms()), status::NOT_ALLOWED);

        // Another user on the seat: fail closed.
        fs::write(&seat_path, "bob\n").unwrap();
        assert!(mailbox.wait(502).is_none());
        assert_eq!(mailbox.deliver(501, 2, now_ms()), status::NOT_ALLOWED);

        // Active seat lets waiter register; switching away afterwards blocks delivery
        // and prepare_delivery drops any in-flight offer.
        fs::write(&seat_path, "alice\n").unwrap();
        let (binding, rx) = mailbox.wait(502).unwrap();
        fs::write(&seat_path, "bob\n").unwrap();
        assert_eq!(mailbox.deliver(501, 3, now_ms()), status::NOT_ALLOWED);
        assert!(rx.try_recv().is_err());

        // Seat becomes active, offer is enqueued, then seat file disappears before send.
        fs::write(&seat_path, "alice\n").unwrap();
        let due = now_ms();
        let post = ReminderPost {
            due_ms: due,
            title: "Private 1:1".into(),
            location: "Room 9".into(),
            body: "Confidential notes".into(),
        };
        assert_eq!(mailbox.deliver_detailed(501, 4, &post), status::OK);
        let queued = rx.try_recv().unwrap();
        assert_eq!(queued.title, "Private 1:1");
        fs::remove_file(&seat_path).unwrap();
        assert!(mailbox.prepare_delivery(502, &binding, queued).is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn locked_seat_redacts_title_location_and_body_and_toctou_lock_redacts_in_flight() {
        let (dir, reg, seat_path) = temp_fixture("locked");
        let lock_path = seat::locked_path(&seat_path);
        fs::write(
            &reg,
            "501 alice org.atrium.calendar persona=work\n\
             502 alice org.atrium.forum persona=work\n",
        )
        .unwrap();
        fs::write(&seat_path, "alice\n").unwrap();
        let mailbox = Mailbox::with_policy(reg.to_str().unwrap().to_owned(), seat_path.clone(), None);
        let (binding, rx) = mailbox.wait(502).unwrap();

        let post = ReminderPost {
            due_ms: now_ms(),
            title: "Board Acquisition Call".into(),
            location: "Executive Suite 12".into(),
            body: "Bring Q4 acquisition numbers".into(),
        };

        // Unlocked: full cleaned details delivered.
        assert_eq!(mailbox.deliver_detailed(501, 10, &post), status::OK);
        let unlocked = rx.try_recv().unwrap();
        assert_eq!(unlocked.title, "Board Acquisition Call");
        assert!(unlocked.body.contains("Executive Suite 12"));
        assert!(unlocked.body.contains("Bring Q4 acquisition numbers"));
        assert_eq!(unlocked.urgency, proto::urgency::NORMAL);

        // If the seat locks before wire transmission, prepare_delivery redacts in flight.
        fs::write(&lock_path, "alice\n").unwrap();
        let in_flight_redacted = mailbox.prepare_delivery(502, &binding, unlocked).unwrap();
        assert_eq!(in_flight_redacted.title, REDACTED_REMINDER_TITLE);
        assert!(in_flight_redacted.body.is_empty());
        assert!(in_flight_redacted.actions.is_empty());
        assert_eq!(in_flight_redacted.urgency, proto::urgency::LOW);

        // Deliver while locked: redacted before entering the waiter channel.
        assert_eq!(mailbox.deliver_detailed(501, 11, &post), status::OK);
        let locked = rx.try_recv().unwrap();
        assert_eq!(locked.title, REDACTED_REMINDER_TITLE);
        assert!(locked.body.is_empty());
        assert!(locked.actions.is_empty());
        assert_eq!(locked.urgency, proto::urgency::LOW);
        assert!(!locked.title.contains("Board") && !locked.body.contains("Suite"));

        // Corrupt lock file fails closed to redacted.
        fs::write(&lock_path, [0xff, 0xfe]).unwrap();
        assert_eq!(mailbox.deliver_detailed(501, 12, &post), status::OK);
        let corrupt = rx.try_recv().unwrap();
        assert_eq!(corrupt.title, REDACTED_REMINDER_TITLE);
        assert!(corrupt.body.is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quiet_hours_suppress_only_matching_persona_and_system_suppresses_all() {
        let (dir, reg, seat_path) = temp_fixture("quiet");
        fs::write(
            &reg,
            "501 alice org.atrium.calendar persona=work\n\
             502 alice org.atrium.forum persona=work\n\
             503 alice org.atrium.calendar\n\
             504 alice org.atrium.forum\n",
        )
        .unwrap();
        fs::write(&seat_path, "alice\n").unwrap();
        let mailbox = Mailbox::with_policy(reg.to_str().unwrap().to_owned(), seat_path, None);
        let (_, rx_work) = mailbox.wait(502).unwrap();
        let (_, rx_personal) = mailbox.wait(504).unwrap();

        let mut policy = QuietPolicy::default();
        policy.set_persona(
            Some("work".into()),
            QuietWindow {
                dnd: false,
                window: Some((19 * 60, 7 * 60)),
                weekends: true,
            },
        );
        mailbox.set_quiet_policy(Some(policy.clone()));
        // Monday 20:30: Work is quiet, Personal is not.
        mailbox.set_clock(LocalClock::new(0, 20, 30));

        let post = ReminderPost {
            due_ms: now_ms(),
            title: "Standup".into(),
            location: "Room A".into(),
            body: String::new(),
        };
        assert_eq!(mailbox.deliver_detailed(501, 1, &post), status::QUIET);
        assert!(rx_work.try_recv().is_err());

        // Personal is unaffected by Work quiet hours.
        assert_eq!(mailbox.deliver_detailed(503, 2, &post), status::OK);
        let personal = rx_personal.try_recv().unwrap();
        assert_eq!(personal.persona, None);
        assert_eq!(personal.title, "Standup");

        // Outside Work quiet hours (Tuesday 09:00): Work delivers.
        mailbox.set_clock(LocalClock::new(1, 9, 0));
        assert_eq!(mailbox.deliver_detailed(501, 3, &post), status::OK);
        let work = rx_work.try_recv().unwrap();
        assert_eq!(work.persona.as_deref(), Some("work"));
        assert_eq!(work.title, "Standup");

        // System-wide DND suppresses both Work and Personal.
        policy.system.dnd = true;
        mailbox.set_quiet_policy(Some(policy));
        assert_eq!(mailbox.deliver_detailed(501, 4, &post), status::QUIET);
        assert_eq!(mailbox.deliver_detailed(503, 5, &post), status::QUIET);
        assert!(rx_work.try_recv().is_err() && rx_personal.try_recv().is_err());

        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(16)]
    fn prove_redact_for_lock_screen_strips_sensitive_fields() {
        let urgency: u8 = kani::any();
        let count: usize = if kani::any() { 0 } else { 1 };
        let make = || Notification {
            id: kani::any(),
            app: String::from("a"),
            user: String::from("u"),
            urgency,
            title: String::from("Secret"),
            body: String::from("Body"),
            at_ms: kani::any(),
            actions: vec![proto::Action {
                id: String::from("s"),
                label: String::from("S"),
            }],
            uid: kani::any(),
            persona: Some(String::from("work")),
        };
        let redacted = redact_for_lock_screen(make(), count);
        assert_eq!(redacted.urgency, proto::urgency::LOW);
        assert!(redacted.body.is_empty());
        assert!(redacted.actions.is_empty());
        assert_eq!(redacted.title, REDACTED_REMINDER_TITLE);

        let multi = redact_for_lock_screen(make(), 3);
        assert_eq!(multi.urgency, proto::urgency::LOW);
        assert!(multi.body.is_empty());
        assert!(multi.actions.is_empty());
        assert_eq!(multi.title, "3 reminders");
    }
}
