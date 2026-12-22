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

use crate::alarms::{Act, AlarmAnswer, AlarmPost, Alarms, Answer, Card, Poster, Refused, POST_MAX};
use crate::proto::{self, op, status};

/// The alarm socket inside a jail holding `alarms`, and on the host.
pub const SOCKET: &str = "/atrium/sockets/praeco-alarm/praeco-alarm.sock";
/// How often praecod brings the queue to the time and the seat.
pub const TICK: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Inner {
    alarms: Alarms,
    /// Each alarm's posting connection, by token.
    waiters: HashMap<u64, mpsc::Sender<AlarmAnswer>>,
    /// Bumped whenever the cards change.
    version: u64,
    cards: Vec<Card>,
}

#[derive(Default)]
pub struct Desk {
    inner: Mutex<Inner>,
    changed: Condvar,
}

fn terminal(a: &Answer) -> bool {
    !matches!(a, Answer::Snooze { .. })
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
    /// Uids allowed to listen for the cards and answer them (Forum).
    pub shelves: &'a [u32],
    /// The poster behind a uid, from the launch registry.
    pub poster: &'a dyn Fn(u32) -> Option<Poster>,
    /// Whether that owner is on the active seat (locked or not).
    pub on_seat: &'a dyn Fn(&str) -> bool,
    pub now: &'a dyn Fn() -> u64,
    /// Spends frescod's press grant `(press, presenter uid)`.
    pub pressed: &'a dyn Fn([u8; 16], u32) -> bool,
}

/// Serve one connection on the alarm socket from `uid` (peer creds).
pub fn serve(conn: Connection, uid: u32, ctx: &Ctx) -> io::Result<()> {
    if ctx.shelves.contains(&uid) {
        serve_shelf(conn, uid, ctx)
    } else {
        serve_poster(conn, (ctx.poster)(uid), ctx.desk, ctx.on_seat, ctx.now)
    }
}

/// The shelf: `ALARM_LISTEN` turns the connection into a stream of the
/// cards; `ALARM_ACT` answers a card.
fn serve_shelf(mut conn: Connection, uid: u32, ctx: &Ctx) -> io::Result<()> {
    loop {
        let m = conn.recv_message()?;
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
                let st = if !(ctx.pressed)(a.press, uid) {
                    status::NO_PRESS
                } else if ctx.desk.act(a, (ctx.now)()) {
                    status::OK
                } else {
                    status::NOT_YOURS
                };
                reply(&mut conn, m.op, st, a.token)?;
            }
            op::ALARM_LISTEN => {
                reply(&mut conn, m.op, status::OK, 0)?;
                let mut seen = u64::MAX;
                loop {
                    let (v, cards) = ctx.desk.cards_after(seen, Duration::from_secs(30));
                    if v == seen {
                        continue;
                    }
                    seen = v;
                    let b = postcard::to_stdvec(&cards).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    conn.send_message(proto::CLASS, op::ALARM_CARDS, flag::ASYNC_EVENT, &b)?;
                }
            }
            _ => reply(&mut conn, m.op, status::MALFORMED, 0)?,
        }
    }
}

/// Serve one connection on the alarm socket. `poster` names the peer
/// from the launch registry (never from what it sends); `seat` says
/// whether that owner is on the active seat now.
fn serve_poster(mut conn: Connection, poster: Option<Poster>, desk: &Desk, seat: &dyn Fn(&str) -> bool, now: &dyn Fn() -> u64) -> io::Result<()> {
    loop {
        let m = conn.recv_message()?;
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
        let Some(p) = poster.as_ref() else {
            reply(&mut conn, m.op, status::NOT_AN_APP, 0)?;
            continue;
        };
        if !seat(&p.owner) {
            reply(&mut conn, m.op, status::NOT_ALLOWED, 0)?;
            continue;
        }
        let (token, rx) = match desk.post(p, &post, now()) {
            Ok(x) => x,
            Err(Refused::TooOften | Refused::Full) => {
                reply(&mut conn, m.op, status::RATE_LIMITED, 0)?;
                continue;
            }
            Err(_) => {
                reply(&mut conn, m.op, status::NOT_ALLOWED, 0)?;
                continue;
            }
        };
        reply(&mut conn, m.op, status::OK, token)?;
        // From here this connection carries this alarm's answers only.
        for a in rx {
            let b = postcard::to_stdvec(&a).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            conn.send_message(proto::CLASS, op::ALARM_ANSWER, flag::ASYNC_EVENT, &b)?;
            if terminal(&a.answer) {
                break;
            }
        }
        return Ok(());
    }
}
