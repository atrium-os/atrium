//! Alarms (docs/spec/clock.md §5): a post that sounds, stays until Stop or
//! Snooze, and passes quiet hours. Only an app holding the `alarms`
//! capability reaches the alarm socket at all; on top of that, Praeco takes
//! an alarm only in its shape, whoever sends it:
//!
//! - due within [`NEAR`] of Praeco's own clock (no alarms queued ahead;
//!   the same bound as Clock's "late": later than that is missed);
//! - at most [`PER_HOUR`] fresh alarms an hour per poster, and at most
//!   [`PENDING`] waiting per poster: these are the real limits. "One ring
//!   per (poster, id, due)" only stops a repeat of the same post, since
//!   the poster picks both;
//! - Praeco owns the snooze: Snooze puts the same alarm back at now + its
//!   length, at most [`SNOOZES`] times, without a new post; snoozed alarms
//!   don't count as pending (at most [`SNOOZED`] apart);
//! - one sounds at a time, and posters take turns: when another poster's
//!   alarm is waiting, the one sounding gives way after [`TURN`] and stays
//!   as a silent card. Every card can be answered;
//! - an alarm stops by itself [`RING_FOR`] after it first sounded, as missed.
//!
//! This module holds the rules and the queue; it reads no clock (the time
//! is passed in, in Unix milliseconds) and does no I/O.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// How far `due` may be from Praeco's clock; also how late Clock still
/// rings an alarm rather than calling it missed.
pub const NEAR: u64 = 5 * 60_000;
/// How long one poster's alarm sounds while another poster's waits.
pub const TURN: u64 = 60_000;
/// Snoozes of one alarm; after that its card has no Snooze (Snooze never
/// becomes Stop: a half-asleep press must not silence it).
pub const SNOOZES: u8 = 12;
/// Snoozed alarms a poster may hold, counted apart from [`PENDING`].
pub const SNOOZED: usize = 16;
pub const PER_HOUR: usize = 6;
pub const PENDING: usize = 4;
/// How long an alarm sounds before it stops by itself.
pub const RING_FOR: u64 = 10 * 60_000;
/// The longest label, in characters; the post's largest encoding.
pub const MAX_LABEL: usize = 64;
pub const POST_MAX: usize = 512;
/// The snooze lengths an alarm may ask for, in seconds.
pub const SNOOZE_MIN: u32 = 60;
pub const SNOOZE_MAX: u32 = 60 * 60;
/// How many (poster, id, due) are remembered to refuse a second ring.
const REMEMBERED: usize = 1024;
const HOUR: u64 = 3_600_000;

/// App -> Praeco, on the alarm socket (`op::POST_ALARM`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmPost {
    /// The app's own id for the alarm.
    pub id: u32,
    pub due_ms: u64,
    pub label: String,
    pub snooze_secs: u32,
}

/// What the person did, back to the poster (`op::ALARM_ANSWER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Stop,
    /// Snoozed: Praeco brings it back after `secs`; the app does nothing.
    Snooze { secs: u32 },
    /// Rang for [`RING_FOR`] with no answer, or never sounded.
    Missed,
    /// The card shows but its sound couldn't play: the app says so loudly
    /// another way. The alarm goes on (not an ending).
    Unheard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmAnswer {
    pub id: u32,
    pub due_ms: u64,
    pub answer: Answer,
}

/// Why an alarm was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Malformed,
    /// Not due now: too far ahead or behind Praeco's clock.
    NotNow,
    /// This alarm already rang.
    Again,
    /// More than [`PER_HOUR`] this hour.
    TooOften,
    /// [`PENDING`] already waiting.
    Full,
}

/// Who posted: the owner, the app (from the launch registry) and its
/// persona. Answers go back only to the same.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Poster {
    pub owner: String,
    pub app: String,
    pub persona: String,
}

/// An alarm taken, waiting or sounding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub token: u64,
    pub poster: Poster,
    pub id: u32,
    pub due_ms: u64,
    pub label: String,
    pub snooze_secs: u32,
    /// When it first sounded, once it has.
    pub first_sounded: Option<u64>,
    /// When its current turn of sounding began; `None` while silent.
    pub sounding_since: Option<u64>,
    pub snoozes: u8,
}

impl Pending {
    /// Shown as a card: due, and not snoozed past now.
    pub fn shown(&self, now: u64) -> bool {
        self.due_ms <= now
    }

    pub fn can_snooze(&self) -> bool {
        self.snoozes < SNOOZES
    }
}

/// Text from the app: controls and bidi out, at most [`MAX_LABEL`].
pub fn clean_label(s: &str) -> String {
    crate::text::clean(s.as_bytes(), MAX_LABEL * 4, false).chars().take(MAX_LABEL).collect()
}

#[derive(Default)]
pub struct Alarms {
    queue: VecDeque<Pending>,
    rang: VecDeque<(Poster, u32, u64)>,
    hour: HashMap<Poster, VecDeque<u64>>,
    next: u64,
}

impl Alarms {
    /// Take `post` from `poster` at `now`, or say why not. On success the
    /// alarm is queued; [`Alarms::sounding`] says which one sounds.
    pub fn admit(&mut self, poster: &Poster, post: &AlarmPost, now: u64) -> Result<u64, Refused> {
        if !(SNOOZE_MIN..=SNOOZE_MAX).contains(&post.snooze_secs) {
            return Err(Refused::Malformed);
        }
        if post.due_ms.abs_diff(now) > NEAR {
            return Err(Refused::NotNow);
        }
        let key = (poster.clone(), post.id, post.due_ms);
        if self.rang.contains(&key) {
            return Err(Refused::Again);
        }
        let times = self.hour.entry(poster.clone()).or_default();
        while times.front().is_some_and(|&t| now.saturating_sub(t) >= HOUR) {
            times.pop_front();
        }
        if times.len() >= PER_HOUR {
            return Err(Refused::TooOften);
        }
        if self.queue.iter().filter(|p| p.poster == *poster && p.snoozes == 0).count() >= PENDING {
            return Err(Refused::Full);
        }
        times.push_back(now);
        self.rang.push_back(key);
        if self.rang.len() > REMEMBERED {
            self.rang.pop_front();
        }
        // The map holds only posters that rang this hour.
        self.hour.retain(|_, t| t.back().is_some_and(|&b| now.saturating_sub(b) < HOUR));
        self.next = self.next.wrapping_add(1).max(1);
        self.queue.push_back(Pending { token: self.next, poster: poster.clone(), id: post.id, due_ms: post.due_ms, label: clean_label(&post.label), snooze_secs: post.snooze_secs, first_sounded: None, sounding_since: None, snoozes: 0 });
        Ok(self.next)
    }

    /// Bring the queue to `now`: alarms that sounded for [`RING_FOR`] go,
    /// each answered as missed; then pick the one alarm that sounds. The
    /// one sounding keeps its turn unless another poster's alarm is
    /// waiting and it has had [`TURN`]; then the longest-waiting of another
    /// poster sounds and it goes silent (still a card).
    pub fn step(&mut self, now: u64) -> Vec<(u64, Poster, AlarmAnswer)> {
        let mut missed = Vec::new();
        self.queue.retain(|p| match p.first_sounded {
            Some(f) if now.saturating_sub(f) >= RING_FOR => {
                missed.push((p.token, p.poster.clone(), AlarmAnswer { id: p.id, due_ms: p.due_ms, answer: Answer::Missed }));
                false
            }
            _ => true,
        });
        let current = self.queue.iter().position(|p| p.sounding_since.is_some());
        let keep = current.is_some_and(|i| {
            let c = &self.queue[i];
            let others_wait = self.queue.iter().any(|p| p.poster != c.poster && p.shown(now) && p.sounding_since.is_none());
            !others_wait || now.saturating_sub(c.sounding_since.unwrap_or(now)) < TURN
        });
        if keep {
            return missed;
        }
        let cur_poster = current.map(|i| self.queue[i].poster.clone());
        // Next: another poster's alarm that has waited longest (never
        // sounded first, then by due), else any shown one.
        let pick = |q: &VecDeque<Pending>, other_only: bool| {
            q.iter()
                .enumerate()
                .filter(|(_, p)| p.shown(now) && (!other_only || Some(&p.poster) != cur_poster.as_ref()))
                .min_by_key(|(_, p)| (p.first_sounded.is_some(), p.due_ms))
                .map(|(i, _)| i)
        };
        let next = pick(&self.queue, true).or_else(|| pick(&self.queue, false));
        if let Some(i) = current {
            self.queue[i].sounding_since = None;
        }
        if let Some(i) = next {
            let p = &mut self.queue[i];
            p.sounding_since = Some(now);
            p.first_sounded.get_or_insert(now);
        }
        missed
    }

    /// The alarm sounding now, if any.
    pub fn sounding(&self) -> Option<&Pending> {
        self.queue.iter().find(|p| p.sounding_since.is_some())
    }

    /// The cards to show at `now`, oldest first.
    pub fn cards(&self, now: u64) -> impl Iterator<Item = &Pending> {
        self.queue.iter().filter(move |p| p.shown(now))
    }

    /// The person pressed Stop or Snooze on the card of alarm `token`.
    /// Stop ends it; Snooze puts it back at now + its length. A Snooze it
    /// can't take (snoozed [`SNOOZES`] times, or its poster holds
    /// [`SNOOZED`]) does nothing and it keeps ringing. The answer goes to
    /// its poster.
    pub fn act(&mut self, token: u64, snooze: bool, now: u64) -> Option<(Poster, AlarmAnswer)> {
        let i = self.queue.iter().position(|p| p.token == token && p.shown(now))?;
        let poster = self.queue[i].poster.clone();
        let held = self.queue.iter().filter(|q| q.poster == poster && q.snoozes > 0 && q.token != token).count();
        let p = &mut self.queue[i];
        let ans = AlarmAnswer { id: p.id, due_ms: p.due_ms, answer: Answer::Stop };
        if snooze && (!p.can_snooze() || held >= SNOOZED) {
            return None;
        }
        if snooze {
            p.snoozes += 1;
            p.due_ms = now.saturating_add(u64::from(p.snooze_secs) * 1000);
            p.sounding_since = None;
            p.first_sounded = None;
            return Some((p.poster.clone(), AlarmAnswer { answer: Answer::Snooze { secs: p.snooze_secs }, ..ans }));
        }
        let p = self.queue.remove(i)?;
        Some((p.poster, ans))
    }

    /// The seat changed hands or locked out: a poster not on the active
    /// seat has its alarms taken back as missed (it posts the missed
    /// alarm itself when its seat is active again).
    pub fn drop_where(&mut self, keep: impl Fn(&Poster) -> bool) -> Vec<(u64, Poster, AlarmAnswer)> {
        let (kept, gone): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.queue).into_iter().partition(|p| keep(&p.poster));
        self.queue = kept;
        gone.into_iter().map(|p| (p.token, p.poster, AlarmAnswer { id: p.id, due_ms: p.due_ms, answer: Answer::Missed })).collect()
    }

    pub fn waiting(&self) -> usize {
        self.queue.len()
    }
}

/// One card as the shelf draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub token: u64,
    /// Whose it is: the shelf shows only its own person's cards.
    pub owner: String,
    pub app: String,
    pub label: String,
    pub due_ms: u64,
    /// This one sounds; the others are silent.
    pub sounding: bool,
    /// Whether the card shows Snooze.
    pub can_snooze: bool,
    /// The poster's persona (None: Personal), for a persona's shelf.
    pub persona: Option<String>,
}

/// Shelf -> Praeco: Stop or Snooze on a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Act {
    pub token: u64,
    pub snooze: bool,
    /// frescod's grant of the click, for the shelf's own uid
    /// (`purpose::ACTION`): the shelf can't answer an alarm unpressed.
    pub press: [u8; 16],
}
