//! The alarm desk (clock.md §5): [`crate::alarms`]'s rules with the
//! connections around them. Each accepted alarm keeps its posting
//! connection, and its answers go to that connection only; the shelf
//! listens for the cards and answers them; a ticker brings the queue to
//! the time and to the seat.

use std::collections::HashMap;
use std::io;
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use aqueduct::{flag, Connection};

use crate::alarms::{Act, AlarmAnswer, AlarmPost, Alarms, Answer, Card, Poster, Refused, PENDING, POST_MAX, SNOOZED};
use crate::proto::{self, op, status};
use crate::server::ShelfOf;

/// The alarm socket inside a jail holding `alarms`, and on the host.
pub const SOCKET: &str = "/atrium/sockets/praeco-alarm/praeco-alarm.sock";
/// How often praecod brings the queue to the time and the seat.
pub const TICK: Duration = Duration::from_secs(1);
/// A connection must say what it wants within this long.
pub const FIRST_MESSAGE: Duration = Duration::from_secs(5);
/// Open connections one poster uid may hold: one per alarm it can have,
/// and two spare.
pub const PER_POSTER: usize = PENDING + SNOOZED + 2;
/// Open connections all posters together may hold.
pub const POSTERS: usize = 256;
/// Open connections one surface (a shelf, the lock screen) may hold; these
/// never count against the posters', so a poster can't crowd them out.
pub const PER_SURFACE: usize = 8;

/// Who is connected: bounded per uid and for all posters.
#[derive(Default)]
pub struct Slots {
    open: Mutex<(usize, HashMap<u32, usize>)>,
}

/// A connection's place in [`Slots`]; dropping it frees the place.
pub struct Slot<'a> {
    slots: &'a Slots,
    uid: u32,
    poster: bool,
}

impl Slots {
    /// A place for a connection from `uid`; `surface` for a shelf or the
    /// lock screen. None: it is turned away.
    pub fn take(&self, uid: u32, surface: bool) -> Option<Slot<'_>> {
        let mut g = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let (all, by) = &mut *g;
        let mine = by.get(&uid).copied().unwrap_or(0);
        let full = if surface { mine >= PER_SURFACE } else { mine >= PER_POSTER || *all >= POSTERS };
        if full {
            return None;
        }
        by.insert(uid, mine + 1);
        if !surface {
            *all += 1;
        }
        Some(Slot { slots: self, uid, poster: !surface })
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut g = self.slots.open.lock().unwrap_or_else(|e| e.into_inner());
        let (all, by) = &mut *g;
        if let Some(n) = by.get_mut(&self.uid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                by.remove(&self.uid);
            }
        }
        if self.poster {
            *all = all.saturating_sub(1);
        }
    }
}

#[derive(Default)]
struct Inner {
    alarms: Alarms,
    /// Each alarm's posting connection, by token.
    waiters: HashMap<u64, mpsc::Sender<AlarmAnswer>>,
    /// Bumped whenever the cards change.
    version: u64,
    cards: Vec<Card>,
    /// Alarms whose posters were told they went unheard.
    unheard: std::collections::HashSet<u64>,
}

#[derive(Default)]
pub struct Desk {
    inner: Mutex<Inner>,
    changed: Condvar,
}

fn terminal(a: &Answer) -> bool {
    !matches!(a, Answer::Snooze { .. } | Answer::Unheard)
}

impl Inner {
    /// Each answer to its own posting connection; the last one closes it.
    fn route(&mut self, answers: Vec<(u64, Poster, AlarmAnswer)>) {
        for (t, _, a) in answers {
            if let Some(tx) = self.waiters.get(&t) {
                let _ = tx.send(a);
            }
            if terminal(&a.answer) {
                self.waiters.remove(&t);
            }
        }
    }

    fn refresh(&mut self, now: u64) -> bool {
        let sounding = self.alarms.sounding().map(|p| p.token);
        let cards: Vec<Card> = self
            .alarms
            .cards(now)
            .map(|p| Card { token: p.token, owner: p.poster.owner.clone(), app: p.poster.app.clone(), label: p.label.clone(), due_ms: p.due_ms, sounding: Some(p.token) == sounding, can_snooze: p.can_snooze(), persona: Some(p.poster.persona.clone()).filter(|s| !s.is_empty()) })
            .collect();
        if cards != self.cards {
            self.cards = cards;
            self.version = self.version.wrapping_add(1);
            return true;
        }
        false
    }
}

impl Desk {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take an alarm; its answers come on the receiver.
    pub fn post(&self, poster: &Poster, post: &AlarmPost, now: u64) -> Result<(u64, mpsc::Receiver<AlarmAnswer>), Refused> {
        let mut g = self.lock();
        let token = g.alarms.admit(poster, post, now)?;
        let (tx, rx) = mpsc::channel();
        g.waiters.insert(token, tx);
        drop(g);
        self.tick(now, &|_| true);
        Ok((token, rx))
    }

    /// Bring the queue to `now`. Alarms of an owner no longer on the
    /// seat (`on_seat` false) are taken back as missed; their app says so
    /// when their seat is active again.
    pub fn tick(&self, now: u64, on_seat: &dyn Fn(&str) -> bool) {
        let mut g = self.lock();
        let gone = g.alarms.drop_where(|p| on_seat(&p.owner));
        g.route(gone);
        let missed = g.alarms.step(now);
        g.route(missed);
        if g.refresh(now) {
            drop(g);
            self.changed.notify_all();
        }
    }

    /// The shelf's Stop or Snooze.
    pub fn act(&self, a: Act, now: u64) -> bool {
        let mut g = self.lock();
        let Some((_, ans)) = g.alarms.act(a.token, a.snooze, now) else { return false };
        if let Some(tx) = g.waiters.get(&a.token) {
            let _ = tx.send(ans);
        }
        if terminal(&ans.answer) {
            g.waiters.remove(&a.token);
        }
        g.refresh(now);
        drop(g);
        self.changed.notify_all();
        true
    }

    /// The shelf couldn't sound alarm `token`: tell its poster, once.
    pub fn unheard(&self, token: u64) -> bool {
        let mut g = self.lock();
        let Some(card) = g.cards.iter().find(|c| c.token == token).cloned() else { return false };
        if !g.unheard.insert(token) {
            return true;
        }
        if g.unheard.len() > 256 {
            g.unheard.clear();
            g.unheard.insert(token);
        }
        if let Some(tx) = g.waiters.get(&token) {
            let id = g.alarms.cards(u64::MAX).find(|p| p.token == token).map_or(0, |p| p.id);
            let _ = tx.send(AlarmAnswer { id, due_ms: card.due_ms, answer: Answer::Unheard });
        }
        true
    }

    /// Whose alarm `token` is.
    pub fn owner_of(&self, token: u64) -> Option<String> {
        self.lock().cards.iter().find(|c| c.token == token).map(|c| c.owner.clone())
    }

    /// The cards after version `seen`, waiting at most `wait`.
    pub fn cards_after(&self, seen: u64, wait: Duration) -> (u64, Vec<Card>) {
        let g = self.lock();
        let (g, _) = self.changed.wait_timeout_while(g, wait, |g| g.version == seen).unwrap_or_else(|e| e.into_inner());
        (g.version, g.cards.clone())
    }
}

fn reply(conn: &mut Connection, o: u16, st: u8, id: u64) -> io::Result<()> {
    let mut p = Vec::with_capacity(9);
    p.push(st);
    p.extend_from_slice(&id.to_le_bytes());
    conn.send_message(proto::CLASS, o, flag::IS_RESPONSE, &p)
}

/// What a connection on the alarm socket is served with.
pub struct Ctx<'a> {
    pub desk: &'a Desk,
    /// The shelf a uid is, which listens for the cards it shows and answers them.
    pub shelf: &'a dyn Fn(u32) -> Option<ShelfOf>,
    /// The poster behind a uid, from the launch registry.
    pub poster: &'a dyn Fn(u32) -> Option<Poster>,
    /// Whether that owner is on the active seat (locked or not).
    pub on_seat: &'a dyn Fn(&str) -> bool,
    pub now: &'a dyn Fn() -> u64,
    /// Spends frescod's press grant `(press, presenter uid)`.
    pub pressed: &'a dyn Fn([u8; 16], u32) -> bool,
    /// Whether a uid is the lock screen (Vestibulum as `_login`, from the
    /// launch registry).
    pub lock_surface: &'a dyn Fn(u32) -> bool,
    /// Whether that owner's seat is locked now.
    pub locked: &'a dyn Fn(&str) -> bool,
}

/// Who answers cards on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Surface {
    /// Forum's shelf: the cards it is for, with labels; each answer needs a press.
    Shelf(ShelfOf),
    /// The lock screen: only locked owners' cards, without labels; frescod
    /// routes input only to it while the seat is locked, so no press.
    Lock,
}

impl Surface {
    /// Whether an alarm of `owner` is any business of this surface. One that
    /// is gone has no owner, and is nobody's.
    fn may_see(&self, owner: Option<&str>) -> bool {
        match self {
            Surface::Shelf(s) => owner.is_none_or(|o| s.shows(o)),
            Surface::Lock => true,
        }
    }
}

/// Whether `uid` is a surface (a shelf or the lock screen), for [`Slots::take`].
pub fn is_surface(uid: u32, ctx: &Ctx) -> bool {
    (ctx.shelf)(uid).is_some() || (ctx.lock_surface)(uid)
}

/// Serve one connection on the alarm socket from `uid` (peer creds). The
/// caller has a [`Slot`] for it and set a read timeout of
/// [`FIRST_MESSAGE`] on the stream; the timeout is lifted once the first
/// message is in.
pub fn serve(conn: Connection, uid: u32, ctx: &Ctx) -> io::Result<()> {
    if let Some(shelf) = (ctx.shelf)(uid) {
        serve_shelf(conn, uid, Surface::Shelf(shelf), ctx)
    } else if (ctx.lock_surface)(uid) {
        serve_shelf(conn, uid, Surface::Lock, ctx)
    } else {
        serve_poster(conn, uid, (ctx.poster)(uid), ctx.desk, ctx.on_seat, ctx.now)
    }
}

/// The shelf: `ALARM_LISTEN` turns the connection into a stream of the
/// cards; `ALARM_ACT` answers a card.
fn serve_shelf(mut conn: Connection, uid: u32, surface: Surface, ctx: &Ctx) -> io::Result<()> {
    let mut first = true;
    loop {
        let m = conn.recv_message()?;
        if std::mem::take(&mut first) {
            conn.set_read_timeout(None)?;
        }
        if m.opcode_class != proto::CLASS {
            reply(&mut conn, m.op, status::MALFORMED, 0)?;
            continue;
        }
        match m.op {
            op::ALARM_ACT => {
                let Ok(a) = postcard::from_bytes::<Act>(&m.payload) else {
                    reply(&mut conn, m.op, status::MALFORMED, 0)?;
                    continue;
                };
                let owner = ctx.desk.owner_of(a.token);
                let allowed = match &surface {
                    Surface::Shelf(_) => (ctx.pressed)(a.press, uid),
                    Surface::Lock => owner.as_ref().is_some_and(|o| (ctx.locked)(o)),
                };
                let st = if !surface.may_see(owner.as_deref()) {
                    status::NOT_YOURS
                } else if !allowed {
                    status::NO_PRESS
                } else if ctx.desk.act(a, (ctx.now)()) {
                    status::OK
                } else {
                    status::NOT_YOURS
                };
                eprintln!("praecod: alarm {} {} from {surface:?} uid {uid}: status {st}", a.token, if a.snooze { "snooze" } else { "stop" });
                reply(&mut conn, m.op, st, a.token)?;
            }
            op::ALARM_UNHEARD if surface != Surface::Lock => {
                let Some(t) = m.payload.get(..8).and_then(|b| <[u8; 8]>::try_from(b).ok()).map(u64::from_le_bytes).filter(|_| m.payload.len() == 8) else {
                    reply(&mut conn, m.op, status::MALFORMED, 0)?;
                    continue;
                };
                let st = if surface.may_see(ctx.desk.owner_of(t).as_deref()) && ctx.desk.unheard(t) { status::OK } else { status::NOT_YOURS };
                eprintln!("praecod: alarm {t} unheard on the shelf: status {st}");
                reply(&mut conn, m.op, st, t)?;
            }
            op::ALARM_LISTEN => {
                eprintln!("praecod: {surface:?} uid {uid} listens for alarm cards");
                reply(&mut conn, m.op, status::OK, 0)?;
                // The seat's state isn't a card change: look again each
                // second (only a changed view is sent).
                let wait = Duration::from_secs(1);
                let (mut seen, mut sent) = (u64::MAX, None::<Vec<u8>>);
                loop {
                    let (v, mut cards) = ctx.desk.cards_after(seen, wait);
                    seen = v;
                    // Only the cards of the person at the seat; the lock
                    // screen's only while locked. Locked, no surface
                    // shows a label (the shelf still sounds the alarm).
                    cards.retain(|c| (ctx.on_seat)(&c.owner) && surface.may_see(Some(&c.owner)) && (surface != Surface::Lock || (ctx.locked)(&c.owner)));
                    for c in cards.iter_mut().filter(|c| (ctx.locked)(&c.owner)) {
                        c.label.clear();
                    }
                    let b = postcard::to_stdvec(&cards).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    if sent.as_ref() != Some(&b) {
                        conn.send_message(proto::CLASS, op::ALARM_CARDS, flag::ASYNC_EVENT, &b)?;
                        sent = Some(b);
                    }
                }
            }
            _ => reply(&mut conn, m.op, status::MALFORMED, 0)?,
        }
    }
}

/// Serve one connection on the alarm socket. `poster` names the peer
/// from the launch registry (never from what it sends); `seat` says
/// whether that owner is on the active seat now.
fn serve_poster(mut conn: Connection, uid: u32, poster: Option<Poster>, desk: &Desk, seat: &dyn Fn(&str) -> bool, now: &dyn Fn() -> u64) -> io::Result<()> {
    let mut first = true;
    loop {
        let m = conn.recv_message()?;
        if std::mem::take(&mut first) {
            conn.set_read_timeout(None)?;
        }
        if m.opcode_class != proto::CLASS || m.op != op::POST_ALARM {
            reply(&mut conn, m.op, status::MALFORMED, 0)?;
            continue;
        }
        // Bounded before it is decoded.
        if m.payload.len() > POST_MAX {
            reply(&mut conn, m.op, status::MALFORMED, 0)?;
            continue;
        }
        let Ok(post) = postcard::from_bytes::<AlarmPost>(&m.payload) else {
            reply(&mut conn, m.op, status::MALFORMED, 0)?;
            continue;
        };
        // Every answer is logged: a refused alarm is one a person won't hear.
        let Some(p) = poster.as_ref() else {
            eprintln!("praecod: alarm from uid {uid} refused: not an app that holds `alarms` for an installed manifest");
            reply(&mut conn, m.op, status::NOT_AN_APP, 0)?;
            continue;
        };
        if !seat(&p.owner) {
            eprintln!("praecod: alarm from {} refused: {} is not on the seat", p.app, p.owner);
            reply(&mut conn, m.op, status::NOT_ALLOWED, 0)?;
            continue;
        }
        let (token, rx) = match desk.post(p, &post, now()) {
            Ok(x) => x,
            Err(e @ (Refused::TooOften | Refused::Full)) => {
                eprintln!("praecod: alarm from {} refused: {e:?}", p.app);
                reply(&mut conn, m.op, status::RATE_LIMITED, 0)?;
                continue;
            }
            Err(e) => {
                eprintln!("praecod: alarm from {} refused: {e:?}", p.app);
                reply(&mut conn, m.op, status::NOT_ALLOWED, 0)?;
                continue;
            }
        };
        eprintln!("praecod: alarm {token} from {} for {} taken", p.app, p.owner);
        reply(&mut conn, m.op, status::OK, token)?;
        // From here this connection carries this alarm's answers only.
        for a in rx {
            eprintln!("praecod: alarm {token}: {:?}", a.answer);
            let b = postcard::to_stdvec(&a).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            conn.send_message(proto::CLASS, op::ALARM_ANSWER, flag::ASYNC_EVENT, &b)?;
            if terminal(&a.answer) {
                break;
            }
        }
        return Ok(());
    }
}
