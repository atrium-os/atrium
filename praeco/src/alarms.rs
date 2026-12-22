//! Alarms (docs/spec/clock.md §5): a post that sounds, stays until Stop or
//! Snooze, and passes quiet hours. Only an app holding the `alarms`
//! capability reaches the alarm socket at all; on top of that, Praeco takes
//! an alarm only in its shape, whoever sends it:
//!
//! - due within [`NEAR`] of Praeco's own clock (no alarms queued ahead);
//! - one ring per (poster, id, due);
//! - at most [`PER_HOUR`] rings an hour per poster;
//! - at most [`PENDING`] alarms waiting per poster, one sounding at a time
//!   across all posters, the rest queued behind it;
//! - a sounding alarm stops by itself after [`RING_FOR`], as missed.
//!
//! This module holds the rules and the queue; it reads no clock (the time
//! is passed in, in Unix milliseconds) and does no I/O.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// How far `due` may be from Praeco's clock.
pub const NEAR: u64 = 120_000;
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
    /// Snoozed: the app sets the alarm again itself.
    Snooze { secs: u32 },
    /// Rang for [`RING_FOR`] with no answer, or never sounded.
    Missed,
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
    /// When it began to sound, once it does.
    pub sounding_since: Option<u64>,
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
        if self.queue.iter().filter(|p| p.poster == *poster).count() >= PENDING {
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
        self.queue.push_back(Pending { token: self.next, poster: poster.clone(), id: post.id, due_ms: post.due_ms, label: clean_label(&post.label), snooze_secs: post.snooze_secs, sounding_since: None });
        Ok(self.next)
    }

    /// The alarm sounding now (the first in the queue), started at `now`
    /// if it wasn't yet. Alarms that sounded for [`RING_FOR`] are dropped
    /// first, each answered as missed.
    pub fn sounding(&mut self, now: u64) -> (Option<&Pending>, Vec<(Poster, AlarmAnswer)>) {
        let mut missed = Vec::new();
        while let Some(p) = self.queue.front() {
            match p.sounding_since {
                Some(s) if now.saturating_sub(s) >= RING_FOR => {
                    let p = self.queue.pop_front().expect("front exists");
                    missed.push((p.poster, AlarmAnswer { id: p.id, due_ms: p.due_ms, answer: Answer::Missed }));
                }
                _ => break,
            }
        }
        if let Some(p) = self.queue.front_mut() {
            p.sounding_since.get_or_insert(now);
        }
        (self.queue.front(), missed)
    }

    /// The person pressed Stop or Snooze on alarm `token`. Only the one
    /// sounding can be answered; the answer goes to its poster.
    pub fn act(&mut self, token: u64, snooze: bool) -> Option<(Poster, AlarmAnswer)> {
        if self.queue.front().map(|p| (p.token, p.sounding_since.is_some())) != Some((token, true)) {
            return None;
        }
        let p = self.queue.pop_front()?;
        let answer = if snooze { Answer::Snooze { secs: p.snooze_secs } } else { Answer::Stop };
        Some((p.poster, AlarmAnswer { id: p.id, due_ms: p.due_ms, answer }))
    }

    /// The seat changed hands or locked out: a poster not on the active
    /// seat has its alarms taken back as missed (it posts the missed
    /// alarm itself when its seat is active again).
    pub fn drop_where(&mut self, keep: impl Fn(&Poster) -> bool) -> Vec<(Poster, AlarmAnswer)> {
        let (kept, gone): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.queue).into_iter().partition(|p| keep(&p.poster));
        self.queue = kept;
        gone.into_iter().map(|p| (p.poster, AlarmAnswer { id: p.id, due_ms: p.due_ms, answer: Answer::Missed })).collect()
    }

    pub fn waiting(&self) -> usize {
        self.queue.len()
    }
}
