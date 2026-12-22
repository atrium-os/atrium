//! Clock's model (clock.md §4–§6): alarms and when they are next due in a
//! time zone, across daylight-saving changes and wall-clock jumps; timers
//! and the stopwatch on monotonic time; the cities of the world clock.
//! Nothing here sleeps or reads a clock: the caller passes the time.

use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Duration as Span, LocalResult, NaiveDate, NaiveTime, Offset, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

pub const MAX_ALARMS: usize = 64;
pub const MAX_TIMERS: usize = 16;
pub const MAX_CITIES: usize = 32;
pub const MAX_LABEL: usize = 64;
pub const MAX_LAPS: usize = 999;
/// The longest timer: 99 h 59 min.
pub const MAX_TIMER: Duration = Duration::from_secs(99 * 3600 + 59 * 60);
/// A due time found later than this rings no more: it is missed. The
/// same bound as Praeco's (`praeco::alarms::NEAR`), so an alarm Clock
/// rings is one Praeco takes.
pub const LATE: Span = Span::milliseconds(praeco::alarms::NEAR as i64);

/// Days an alarm repeats on: bit 0 Monday … bit 6 Sunday; none = once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Days(pub u8);

impl Days {
    pub const WEEKDAYS: Days = Days(0b001_1111);
    pub const EVERY: Days = Days(0b111_1111);
    pub fn once(self) -> bool {
        self.0 & 0x7f == 0
    }
    pub fn has(self, d: NaiveDate) -> bool {
        self.0 & (1 << d.weekday().num_days_from_monday()) != 0
    }
    /// "mon-fri", "sat,sun", "every", "once"; also "weekdays", "weekends".
    pub fn parse(s: &str) -> Option<Days> {
        const N: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
        let day = |w: &str| N.iter().position(|n| w.eq_ignore_ascii_case(n));
        match s.to_ascii_lowercase().as_str() {
            "once" => return Some(Days(0)),
            "every" | "daily" => return Some(Days::EVERY),
            "weekdays" => return Some(Days::WEEKDAYS),
            "weekends" => return Some(Days(0b110_0000)),
            _ => {}
        }
        let mut bits = 0u8;
        for part in s.split(',') {
            match part.split_once('-') {
                Some((a, b)) => {
                    let (a, b) = (day(a.trim())?, day(b.trim())?);
                    if a > b {
                        return None;
                    }
                    for i in a..=b {
                        bits |= 1 << i;
                    }
                }
                None => bits |= 1 << day(part.trim())?,
            }
        }
        Some(Days(bits))
    }
    pub fn words(self) -> String {
        const N: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        match self.0 & 0x7f {
            0 => "Once".into(),
            0x7f => "Every day".into(),
            0b001_1111 => "Weekdays".into(),
            0b110_0000 => "Weekends".into(),
            b => (0..7).filter(|i| b & (1 << i) != 0).map(|i| N[i]).collect::<Vec<_>>().join(" "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    pub id: u32,
    pub hour: u8,
    pub minute: u8,
    pub days: Days,
    pub label: String,
    pub on: bool,
    /// Snooze length in minutes: 5, 10 or 15.
    pub snooze: u8,
    /// The local date it last rang (or was missed) on: it never rings twice
    /// on one date, whatever the wall clock does.
    #[serde(default)]
    pub rang_on: Option<NaiveDate>,
    /// Snoozed until (Unix seconds), if snoozed.
    #[serde(default)]
    pub snoozed_until: Option<i64>,
    /// A once alarm's own instant (Unix seconds), fixed when it is made or
    /// turned on: it rings then, or is missed, never on a later day.
    #[serde(default)]
    pub once_at: Option<i64>,
    /// When it was last made, changed or turned on (Unix seconds): it is
    /// never due at or before this, so a change never reopens time that
    /// has passed (a restart after an edit doesn't ring again).
    #[serde(default)]
    pub armed_at: Option<i64>,
}

/// Why a change was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    TooMany(&'static str, usize),
    BadTime,
    TooLong,
    NoSuch,
}

impl Refused {
    pub fn words(&self) -> String {
        match self {
            Refused::TooMany(what, n) => format!("Clock keeps at most {n} {what}"),
            Refused::BadTime => "That isn't a time of day (00:00 to 23:59)".into(),
            Refused::TooLong => "A timer can be at most 99 h 59 min".into(),
            Refused::NoSuch => "There's no such item".into(),
        }
    }
}

/// Text from the person: controls and bidi out, at most [`MAX_LABEL`].
pub fn clean(s: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    s.chars().filter(|&c| !c.is_control() && !bidi(c)).take(MAX_LABEL).collect::<String>().trim().to_string()
}

/// `06:30`, `6:30`, `0630` → (6, 30).
pub fn parse_time(s: &str) -> Option<(u8, u8)> {
    let (h, m) = match s.split_once(':') {
        Some(p) => p,
        None if s.len() == 4 => s.split_at(2),
        None => return None,
    };
    let (h, m): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && !s.starts_with('+')).then_some((h, m))
}

/// The instant `hour:minute` on `date` in `tz`. In a repeated hour, the
/// first; in a skipped one, the first instant after the gap (when the
/// clock jumps, the alarm rings as the new time starts).
pub fn local_instant(tz: Tz, date: NaiveDate, hour: u8, minute: u8) -> Option<DateTime<Utc>> {
    let t = NaiveTime::from_hms_opt(u32::from(hour), u32::from(minute), 0)?;
    let at = date.and_time(t);
    match tz.from_local_datetime(&at) {
        LocalResult::Single(x) => Some(x.with_timezone(&Utc)),
        LocalResult::Ambiguous(a, _) => Some(a.with_timezone(&Utc)),
        LocalResult::None => {
            // Gaps are at most a few hours; step a minute at a time.
            (1..=24 * 60).find_map(|m| match tz.from_local_datetime(&(at + Span::minutes(m))) {
                // The first minute that exists is where the clock jumped to.
                LocalResult::Single(x) | LocalResult::Ambiguous(x, _) => Some(x.with_timezone(&Utc)),
                LocalResult::None => None,
            })
        }
    }
}

impl Alarm {
    /// The first time this alarm is due strictly after `after`, in `tz`,
    /// not on a date it already rang on. Looks 8 days ahead.
    pub fn next_after(&self, after: DateTime<Utc>, tz: Tz) -> Option<DateTime<Utc>> {
        // A snooze stands even for a once alarm that has rung (and so is off).
        if let Some(s) = self.snoozed_until {
            let s = DateTime::from_timestamp(s, 0)?;
            if s > after {
                return Some(s);
            }
        }
        if !self.on {
            return None;
        }
        let after = match self.armed_at.and_then(|a| DateTime::from_timestamp(a, 0)) {
            Some(a) if a > after => a,
            _ => after,
        };
        if self.days.once() {
            if let Some(at) = self.once_at {
                return DateTime::from_timestamp(at, 0).filter(|&t| t > after);
            }
        }
        let today = after.with_timezone(&tz).date_naive();
        for d in 0..=8 {
            let date = today.checked_add_days(chrono::Days::new(d))?;
            if self.rang_on == Some(date) || (!self.days.once() && !self.days.has(date)) {
                continue;
            }
            if let Some(t) = local_instant(tz, date, self.hour, self.minute) {
                if t > after {
                    return Some(t);
                }
            }
        }
        None
    }
}

/// What happened when the time was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fired {
    /// Due now: ring.
    Ring { id: u32, due: DateTime<Utc> },
    /// Due more than [`LATE`] ago: say it was missed, silently.
    Missed { id: u32, due: DateTime<Utc> },
}

/// The alarms, the cities and the zone they are in.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Book {
    #[serde(default)]
    pub alarms: Vec<Alarm>,
    #[serde(default)]
    pub cities: Vec<String>,
    /// Timer lengths last started, newest first (at most 4), in seconds.
    #[serde(default)]
    pub recent: Vec<u64>,
    /// Up to when alarms were looked at (Unix seconds): after a restart,
    /// what fell due while Clock was away is rung or missed, once.
    #[serde(default)]
    pub seen_until: Option<i64>,
    #[serde(default = "one")]
    pub next_id: u32,
    /// Timers the `clock` command asked for; the running Clock starts
    /// them and empties this.
    #[serde(default)]
    pub asked: Vec<TimerAsk>,
    /// The running Clock's timers as it last wrote them, for `clock
    /// timers` (timers live in Clock, on monotonic time).
    #[serde(default)]
    pub timers: Vec<TimerShown>,
}

/// A timer the command asked for at `at` (Unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimerAsk {
    pub name: String,
    pub secs: u64,
    pub at: i64,
}

/// One of Clock's timers as written for the command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimerShown {
    pub name: String,
    /// "running", "paused" or "done".
    pub state: String,
    /// Running: when it ends (Unix seconds). Paused: seconds left.
    pub ends: i64,
}

fn one() -> u32 {
    1
}

impl Book {
    pub fn add_alarm(&mut self, hour: u8, minute: u8, days: Days, label: &str, now: DateTime<Utc>, tz: Tz) -> Result<u32, Refused> {
        if hour > 23 || minute > 59 {
            return Err(Refused::BadTime);
        }
        if self.alarms.len() >= MAX_ALARMS {
            return Err(Refused::TooMany("alarms", MAX_ALARMS));
        }
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        self.alarms.push(Alarm { id, hour, minute, days: Days(days.0 & 0x7f), label: clean(label), on: true, snooze: 10, rang_on: None, snoozed_until: None, once_at: None, armed_at: None });
        self.arm(id, now, tz)?;
        Ok(id)
    }

    /// Ready an alarm that was just made, changed or turned on: forget
    /// where it last rang and any snooze, and fix a once alarm's instant
    /// as the next time it reads.
    pub fn arm(&mut self, id: u32, now: DateTime<Utc>, tz: Tz) -> Result<(), Refused> {
        let a = self.alarm_mut(id)?;
        a.rang_on = None;
        a.snoozed_until = None;
        a.once_at = None;
        a.armed_at = Some(now.timestamp());
        if a.days.once() {
            let mut every = a.clone();
            every.days = Days::EVERY;
            every.armed_at = None;
            a.once_at = every.next_after(now, tz).map(|t| t.timestamp());
        }
        Ok(())
    }

    pub fn alarm_mut(&mut self, id: u32) -> Result<&mut Alarm, Refused> {
        self.alarms.iter_mut().find(|a| a.id == id).ok_or(Refused::NoSuch)
    }

    /// Turn an alarm on (forgetting where it last rang, so a once alarm
    /// can ring again) or off.
    pub fn set_on(&mut self, id: u32, on: bool, now: DateTime<Utc>, tz: Tz) -> Result<(), Refused> {
        let a = self.alarm_mut(id)?;
        a.on = on;
        a.snoozed_until = None;
        if on {
            self.arm(id, now, tz)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> Result<Alarm, Refused> {
        let i = self.alarms.iter().position(|a| a.id == id).ok_or(Refused::NoSuch)?;
        Ok(self.alarms.remove(i))
    }

    pub fn snooze(&mut self, id: u32, now: DateTime<Utc>) -> Result<DateTime<Utc>, Refused> {
        let a = self.alarm_mut(id)?;
        let until = now + Span::minutes(i64::from(a.snooze.clamp(1, 60)));
        a.snoozed_until = Some(until.timestamp());
        Ok(until)
    }

    /// The next alarm due after `now`: (id, when).
    pub fn next(&self, now: DateTime<Utc>, tz: Tz) -> Option<(u32, DateTime<Utc>)> {
        self.alarms.iter().filter_map(|a| a.next_after(now, tz).map(|t| (a.id, t))).min_by_key(|&(_, t)| t)
    }

    /// Look at the time: every alarm due in `(since, now]` rings (or is
    /// missed, if more than [`LATE`] ago) once, and is marked so it won't
    /// again on that date. `since` is where the last look ended; a wall
    /// clock that went back gives `since > now`, and nothing rings twice.
    pub fn check(&mut self, now: DateTime<Utc>, tz: Tz) -> Vec<Fired> {
        let since = self.seen_until.and_then(|s| DateTime::from_timestamp(s, 0)).unwrap_or(now);
        // A clock that went back: look from now, the dates already rung
        // keep it from ringing again.
        let since = since.min(now);
        // After a long absence, nothing older than a day.
        let since = since.max(now - Span::days(1));
        let mut out = Vec::new();
        for a in &mut self.alarms {
            // A once alarm: its own instant, however long ago (more than
            // LATE is missed), then off.
            let once_due = (a.on && a.days.once()).then_some(a.once_at).flatten().and_then(|t| DateTime::from_timestamp(t, 0)).filter(|&t| t <= now);
            // Every due in the window, oldest first (a spring-forward day can
            // hold two in one day's window); the latest rings, the rest are
            // one missed.
            let mut dues = Vec::new();
            let mut from = since - Span::seconds(1);
            while let Some(d) = a.next_after(from, tz).filter(|&d| d <= now) {
                if dues.len() >= 16 || Some(d) == once_due {
                    break;
                }
                dues.push(d);
                from = d;
            }
            if let Some(d) = once_due {
                dues.push(d);
            }
            let Some(&due) = dues.last() else { continue };
            if dues.len() > 1 {
                out.push(Fired::Missed { id: a.id, due: dues[0] });
            }
            let snoozed = a.snoozed_until == Some(due.timestamp());
            a.snoozed_until = None;
            if !snoozed {
                a.rang_on = Some(due.with_timezone(&tz).date_naive());
            }
            if a.days.once() && !snoozed {
                a.on = false;
                a.once_at = None;
            }
            out.push(if now - due > LATE { Fired::Missed { id: a.id, due } } else { Fired::Ring { id: a.id, due } });
        }
        self.seen_until = Some(now.timestamp());
        out
    }

    pub fn add_city(&mut self, zone: &str) -> Result<Tz, Refused> {
        let tz: Tz = zone.parse().map_err(|_| Refused::NoSuch)?;
        if self.cities.iter().any(|c| c == tz.name()) {
            return Ok(tz);
        }
        if self.cities.len() >= MAX_CITIES {
            return Err(Refused::TooMany("cities", MAX_CITIES));
        }
        self.cities.push(tz.name().to_string());
        Ok(tz)
    }

    /// The command asks Clock to start a timer.
    pub fn ask_timer(&mut self, name: &str, len: Duration, now: DateTime<Utc>) -> Result<(), Refused> {
        if len.is_zero() || len > MAX_TIMER {
            return Err(Refused::TooLong);
        }
        if self.asked.len() >= MAX_TIMERS {
            return Err(Refused::TooMany("timers", MAX_TIMERS));
        }
        self.asked.push(TimerAsk { name: clean(name), secs: len.as_secs(), at: now.timestamp() });
        Ok(())
    }

    pub fn started_timer(&mut self, len: Duration) {
        let s = len.as_secs();
        self.recent.retain(|&r| r != s);
        self.recent.insert(0, s);
        self.recent.truncate(4);
    }

    /// The book with every value brought within bounds: what a hand-edited
    /// or damaged file gives is never trusted as it stands.
    pub fn bounded(mut self) -> Book {
        self.alarms.retain(|a| a.hour < 24 && a.minute < 60);
        self.alarms.truncate(MAX_ALARMS);
        for a in &mut self.alarms {
            a.label = clean(&a.label);
            a.days = Days(a.days.0 & 0x7f);
            if ![5, 10, 15].contains(&a.snooze) {
                a.snooze = 10;
            }
        }
        let mut seen = std::collections::HashSet::new();
        self.alarms.retain(|a| seen.insert(a.id));
        self.next_id = self.next_id.max(self.alarms.iter().map(|a| a.id).max().unwrap_or(0).wrapping_add(1)).max(1);
        self.cities.retain(|c| c.parse::<Tz>().is_ok());
        self.cities.truncate(MAX_CITIES);
        self.recent.retain(|&r| r > 0 && r <= MAX_TIMER.as_secs());
        self.recent.truncate(4);
        self.asked.retain(|a| a.secs > 0 && a.secs <= MAX_TIMER.as_secs());
        self.asked.truncate(MAX_TIMERS);
        self.timers.truncate(MAX_TIMERS);
        for t in &mut self.timers {
            t.name = clean(&t.name);
            if !["running", "paused", "done"].contains(&t.state.as_str()) {
                t.state = "done".into();
            }
        }
        for a in &mut self.asked {
            a.name = clean(&a.name);
        }
        self
    }
}

/// A city of the world clock: its zone's last part, readable.
pub fn city_name(tz: Tz) -> String {
    tz.name().rsplit('/').next().unwrap_or(tz.name()).replace('_', " ")
}

/// Zones whose name or city contains `q` (case folded), at most `max`.
pub fn find_zones(q: &str, max: usize) -> Vec<Tz> {
    let q = q.trim().to_lowercase().replace(' ', "_");
    if q.is_empty() {
        return Vec::new();
    }
    chrono_tz::TZ_VARIANTS.iter().copied().filter(|t| t.name().to_lowercase().contains(&q)).take(max).collect()
}

/// "+5:30", "−4", "same time" from `here` to `there` at `now`.
pub fn offset_words(now: DateTime<Utc>, here: Tz, there: Tz) -> String {
    let o = |tz: Tz| tz.offset_from_utc_datetime(&now.naive_utc()).fix().local_minus_utc();
    let d = (o(there) - o(here)) / 60;
    if d == 0 {
        return "same time".into();
    }
    let (sign, d) = if d < 0 { ('−', -d) } else { ('+', d) };
    if d % 60 == 0 { format!("{sign}{} h", d / 60) } else { format!("{sign}{}:{:02} h", d / 60, d % 60) }
}

/// A countdown on monotonic time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timer {
    pub id: u32,
    pub name: String,
    pub length: Duration,
    pub state: TimerState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerState {
    Running { ends: Instant },
    Paused { left: Duration },
    Done,
}

impl Timer {
    pub fn left(&self, now: Instant) -> Duration {
        match self.state {
            TimerState::Running { ends } => ends.saturating_duration_since(now),
            TimerState::Paused { left } => left,
            TimerState::Done => Duration::ZERO,
        }
    }
    pub fn pause(&mut self, now: Instant) {
        if let TimerState::Running { .. } = self.state {
            self.state = TimerState::Paused { left: self.left(now) };
        }
    }
    pub fn resume(&mut self, now: Instant) {
        if let TimerState::Paused { left } = self.state {
            self.state = TimerState::Running { ends: now + left };
        }
    }
    /// One more minute, up to the longest timer.
    pub fn add_minute(&mut self, now: Instant) {
        let left = (self.left(now) + Duration::from_secs(60)).min(MAX_TIMER);
        self.state = match self.state {
            TimerState::Paused { .. } => TimerState::Paused { left },
            _ => TimerState::Running { ends: now + left },
        };
    }
}

#[derive(Debug, Default)]
pub struct Timers {
    pub list: Vec<Timer>,
    next: u32,
}

impl Timers {
    pub fn start(&mut self, name: &str, length: Duration, now: Instant) -> Result<u32, Refused> {
        if length.is_zero() || length > MAX_TIMER {
            return Err(Refused::TooLong);
        }
        // A finished timer makes room.
        if self.list.len() >= MAX_TIMERS {
            match self.list.iter().position(|t| t.state == TimerState::Done) {
                Some(i) => {
                    self.list.remove(i);
                }
                None => return Err(Refused::TooMany("timers", MAX_TIMERS)),
            }
        }
        self.next = self.next.wrapping_add(1).max(1);
        self.list.push(Timer { id: self.next, name: clean(name), length, state: TimerState::Running { ends: now + length } });
        Ok(self.next)
    }

    /// Timers that ran out by `now`, marked done: each is said once.
    pub fn check(&mut self, now: Instant) -> Vec<u32> {
        let mut out = Vec::new();
        for t in &mut self.list {
            if let TimerState::Running { ends } = t.state {
                if ends <= now {
                    t.state = TimerState::Done;
                    out.push(t.id);
                }
            }
        }
        out
    }

    pub fn get_mut(&mut self, id: u32) -> Result<&mut Timer, Refused> {
        self.list.iter_mut().find(|t| t.id == id).ok_or(Refused::NoSuch)
    }

    pub fn remove(&mut self, id: u32) -> Result<(), Refused> {
        let i = self.list.iter().position(|t| t.id == id).ok_or(Refused::NoSuch)?;
        self.list.remove(i);
        Ok(())
    }

    /// When the next running timer ends.
    pub fn next_end(&self) -> Option<Instant> {
        self.list.iter().filter_map(|t| if let TimerState::Running { ends } = t.state { Some(ends) } else { None }).min()
    }
}

/// The stopwatch, on monotonic time.
#[derive(Debug, Default, Clone)]
pub struct Stopwatch {
    started: Option<Instant>,
    before: Duration,
    /// Each lap's own length.
    pub laps: Vec<Duration>,
    lap_from: Duration,
}

impl Stopwatch {
    pub fn running(&self) -> bool {
        self.started.is_some()
    }
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.before + self.started.map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }
    pub fn start(&mut self, now: Instant) {
        if self.started.is_none() {
            self.started = Some(now);
        }
    }
    pub fn stop(&mut self, now: Instant) {
        self.before = self.elapsed(now);
        self.started = None;
    }
    /// A lap ends now; past [`MAX_LAPS`], the oldest is dropped.
    pub fn lap(&mut self, now: Instant) {
        if !self.running() {
            return;
        }
        let e = self.elapsed(now);
        self.laps.push(e.saturating_sub(self.lap_from));
        self.lap_from = e;
        if self.laps.len() > MAX_LAPS {
            self.laps.remove(0);
        }
    }
    pub fn reset(&mut self) {
        *self = Stopwatch::default();
    }
    /// The fastest and slowest laps (indexes), when there are two or more.
    pub fn marks(&self) -> Option<(usize, usize)> {
        if self.laps.len() < 2 {
            return None;
        }
        let fast = self.laps.iter().enumerate().min_by_key(|(_, l)| **l)?.0;
        let slow = self.laps.iter().enumerate().max_by_key(|(_, l)| **l)?.0;
        Some((fast, slow))
    }
}

/// `1:02:03`, `2:03`, `0:05.4` (tenths when under an hour and asked).
pub fn hms(d: Duration, tenths: bool) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    let t = if tenths { format!(".{}", d.subsec_millis() / 100) } else { String::new() };
    if h > 0 { format!("{h}:{m:02}:{s:02}{t}") } else { format!("{m}:{s:02}{t}") }
}

/// `25m`, `1h30m`, `90s`, `1:30:00`, `5` (minutes) → a timer length.
pub fn parse_length(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.contains(':') {
        let parts: Vec<u64> = s.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
        let secs = match parts.as_slice() {
            [m, s] if *s < 60 => m.checked_mul(60)?.checked_add(*s)?,
            [h, m, s] if *m < 60 && *s < 60 => h.checked_mul(3600)?.checked_add(m * 60 + s)?,
            _ => return None,
        };
        return Some(Duration::from_secs(secs));
    }
    if let Ok(m) = s.parse::<u64>() {
        return Some(Duration::from_secs(m.checked_mul(60)?));
    }
    let (mut total, mut num) = (0u64, String::new());
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(unit)?)?;
    }
    num.is_empty().then_some(Duration::from_secs(total))
}
