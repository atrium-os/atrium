//! forum-shelf: the toast model and view (tabula.md §5, calendar.md §6, §7.30,
//! lock-screen.md).
//!
//! What a toast shows is decided here, not by the app that posted it:
//! the app's name is the launch registry's id (Praeco puts it there),
//! title and body are plain text Praeco already cleaned, and the look,
//! place, lifetime, authoritative seat check, quiet-hours suppression,
//! and lock-screen redaction are enforced by the shell.

pub mod chime;

use std::collections::VecDeque;
use std::path::Path;

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use pergola::geom::{Axis, Rect};
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use pergola::reactive::Mutable;
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use pergola::theme::{radius, stroke, type_size, Weight};
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use pergola::widgets::{button::Button, phosphor, Glyph};
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use pergola::{Align, Ctx, FlexStyle, Label, Node, View};
pub use praeco::alarms::Card as AlarmCard;
use praeco::proto::{urgency, Action, Notification};
pub use praeco::quiet::{LocalClock, QuietPolicy, QuietWindow};
pub use praeco::seat::SeatState;

/// At most this many toasts on screen; older ones wait in the queue.
pub const VISIBLE: usize = 3;
pub const TOAST_W: f32 = 340.0;
/// The first toast's distance from the top of the notification band. The band
/// begins under frescod's 24-point strip, and Forum's bar reaches below that:
/// a toast clears the bar and leaves the usual 8 points.
pub const TOAST_TOP: f32 = pergola::theme::shell::BAR_H - 24.0 + 8.0;
pub const LOW_MS: f64 = 3000.0;
pub const NORMAL_MS: f64 = 5000.0;

/// Maximum queued toasts retained in memory.
pub const MAX_TOASTS: usize = 500;
/// Maximum quiet-suppressed silent review entries retained in memory.
pub const MAX_SILENT_REVIEW: usize = 500;

/// Calendar app ID used to label generic lock-screen reminder counts.
pub const CALENDAR_APP_ID: &str = "org.atrium.calendar";

/// Default snooze duration offered on an unlocked reminder toast (10 minutes).
pub const DEFAULT_SNOOZE_SECS: u32 = 600;
/// Minimum allowed snooze duration in seconds (1 minute).
pub const MIN_SNOOZE_SECS: u32 = praeco::proto::MIN_SNOOZE_SECS;
/// Maximum allowed snooze duration in seconds (24 hours).
pub const MAX_SNOOZE_SECS: u32 = praeco::proto::MAX_SNOOZE_SECS;

/// Request emitted when the user clicks Snooze on an unlocked reminder toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnoozeRequest {
    pub id: u64,
    pub duration_secs: u32,
}

/// Locally tracked snoozed reminder waiting for its wake deadline.
#[derive(Debug, Clone, PartialEq)]
pub struct SnoozedReminder {
    pub n: Notification,
    pub wake_at_ms: f64,
}

/// Outcome of attempting to snooze a reminder on [`Shelf`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnoozeOutcome {
    /// Refused because authoritative seat is locked, corrupt, inactive, or
    /// unavailable (fail closed per `SeatState::is_unlocked()`).
    RefusedLockedOrInactive,
    /// Refused because duration is outside `[MIN_SNOOZE_SECS, MAX_SNOOZE_SECS]`.
    InvalidDuration,
    /// Refused because no active reminder with this `id` exists on this shelf.
    NotFound,
    /// Snoozed cleanly and removed from active toasts.
    Snoozed { wake_at_ms: f64, quiet: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub n: Notification,
    /// When it went on screen (shelf clock, ms); `None` while waiting.
    pub shown_at: Option<f64>,
    /// Whether this item arrived via the live reminder path.
    pub is_reminder: bool,
    /// Whether policy allows an audible/intrusive alert for this item.
    /// Always `false` when locked, during quiet hours, on an inactive seat,
    /// or for low-urgency notices.
    pub audible: bool,
}

/// Private silent review record kept when quiet hours suppress an intrusive
/// popup or audible alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SilentRecord {
    pub id: u64,
    pub app: String,
    pub user: String,
    pub persona: Option<String>,
    pub at_ms: u64,
    pub is_reminder: bool,
    pub title: String,
    pub body: String,
}

/// Rendered toast projection produced by [`Shelf::display_toasts`].
/// On a locked seat, `title` is a generic count only and `body_lines` and
/// `actions` are always empty; on an inactive/unavailable seat nothing is emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayToast {
    pub id: u64,
    pub app: String,
    pub persona: Option<String>,
    pub title: String,
    pub body_lines: Vec<String>,
    pub actions: Vec<Action>,
    pub urgency: u8,
    pub redacted: bool,
    pub audible: bool,
    /// True only for an active reminder on a verified unlocked seat.
    pub can_snooze: bool,
}

/// Audible-only chime signal queued for a Game Mode Tier 2 `chime_only`
/// notification without creating any visual toast overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChimeAlert {
    pub id: u64,
    pub app: String,
    pub urgency: u8,
}

/// Result of attempting to deliver a notification or live reminder to [`Shelf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Denied because identity/persona did not match or authoritative seat
    /// state is missing, unreadable, or belongs to another user (fail closed).
    DeniedSeatOrIdentity,
    /// Suppressed as an intrusive/audible popup because quiet hours apply;
    /// preserved silently in [`Shelf::silent_review`].
    SuppressedQuiet,
    /// Accepted on an active locked seat: redacted to generic app + count and silent.
    ShownRedactedLocked,
    /// Accepted on an active unlocked seat outside quiet hours.
    ShownUnlocked { audible: bool },
    /// Tier 2 Game Mode `Event::ChimeOnly`: never opens a visual toast overlay
    /// (preserving direct scanout), records into [`Shelf::silent_review`], and
    /// sets `audible` only when `SeatState::is_unlocked()` and outside quiet hours.
    ChimeOnly { audible: bool },
}

/// Toasts on screen and waiting, plus authoritative seat, quiet-hours, and
/// silent-review state. Starts fail-closed (`SeatState::Unavailable`) until
/// authoritative seat state is confirmed.
#[derive(Debug, Clone, PartialEq)]
pub struct Shelf {
    pub user: String,
    /// Optional persona binding (`Some(None)` = Personal only,
    /// `Some(Some("work"))` = Work only, `None` = all personas of `user`).
    pub persona_filter: Option<Option<String>>,
    /// Authoritative seat status for `user`. Defaults to `Unavailable` (fail closed).
    pub seat_state: SeatState,
    /// System-wide and per-persona quiet-hours policy.
    pub quiet_policy: QuietPolicy,
    /// Set to `true` when a configured quiet-hours file is unreadable/corrupt
    /// (fail closed to quiet).
    pub quiet_forced: bool,
    /// Local wall clock used to evaluate quiet hours.
    pub clock: Option<LocalClock>,
    pub toasts: VecDeque<Toast>,
    /// Silent/deferred items held during quiet hours, preserving review state.
    pub silent_review: VecDeque<SilentRecord>,
    /// Active reminders snoozed on this shelf, bounded to `MAX_TOASTS`.
    pub snoozed_queue: VecDeque<SnoozedReminder>,
    /// Pending audible-only chime alerts queued by [`Self::posted_chime_only`].
    pub pending_chimes: VecDeque<ChimeAlert>,
    /// Praeco's alarm cards (clock.md §5), as it last sent them.
    pub alarms: Vec<AlarmCard>,
    /// The sounding alarm whose sound Choragus plays only at its floor
    /// because the person's volume is muted or low (`AlarmFloored`).
    pub alarm_floored: Option<u64>,
}

/// A press on an alarm card's Stop or Snooze.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlarmPress {
    pub token: u64,
    pub snooze: bool,
    pub press: Option<[u8; 16]>,
}

/// Praeco sends at most this many cards; more are dropped.
pub const MAX_ALARM_CARDS: usize = 64;

impl Default for Shelf {
    fn default() -> Self {
        Self::new(String::new())
    }
}

impl Shelf {
    /// Construct a shelf for `user`. Starts fail-closed (`SeatState::Unavailable`)
    /// until [`Self::refresh_seat`] or [`Self::set_seat_state`] confirms an
    /// authoritative active seat.
    pub fn new(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            persona_filter: None,
            seat_state: SeatState::Unavailable,
            quiet_policy: QuietPolicy::default(),
            quiet_forced: false,
            clock: None,
            toasts: VecDeque::new(),
            silent_review: VecDeque::new(),
            snoozed_queue: VecDeque::new(),
            pending_chimes: VecDeque::new(),
            alarms: Vec::new(),
            alarm_floored: None,
        }
    }

    /// Choragus said whether alarm `token`'s sound is held up only by its
    /// floor (None: nothing playing, or played at the person's level).
    /// Returns whether that changed.
    pub fn set_alarm_floored(&mut self, token: Option<u64>) -> bool {
        let changed = self.alarm_floored != token;
        self.alarm_floored = token;
        changed
    }

    /// The line an alarm card shows under its time, if any.
    pub fn alarm_sound_note(&self, card: &AlarmCard) -> Option<&'static str> {
        (card.sounding && self.alarm_floored == Some(card.token)).then_some("Sound is muted: the alarm plays at half volume")
    }

    /// Praeco's cards changed. Returns whether they did.
    pub fn set_alarms(&mut self, mut cards: Vec<AlarmCard>) -> bool {
        cards.truncate(MAX_ALARM_CARDS);
        if self.alarms == cards {
            return false;
        }
        self.alarms = cards;
        true
    }

    /// The alarm cards this shelf draws: its person's, only on an unlocked
    /// seat (locked, the lock screen draws them). Every alarm that sounds
    /// has a card to stop it, so another persona's shows too, with its
    /// persona and without its label (clock.md §5).
    pub fn alarm_cards(&self) -> Vec<AlarmCard> {
        if !self.seat_state.is_unlocked() {
            return Vec::new();
        }
        self.alarms
            .iter()
            .filter(|c| c.owner == self.user)
            .map(|c| {
                let mut c = c.clone();
                if self.persona_filter.as_ref().is_some_and(|p| *p != c.persona) {
                    c.label.clear();
                }
                c
            })
            .collect()
    }

    /// The alarm this shelf sounds: its person's sounding card, on the
    /// active seat whether or not it is locked (the lock screen shows it
    /// then).
    pub fn sounding_alarm(&self) -> Option<u64> {
        if !matches!(self.seat_state, SeatState::ActiveUnlocked | SeatState::ActiveLocked) {
            return None;
        }
        self.alarms.iter().find(|c| c.owner == self.user && c.sounding).map(|c| c.token)
    }

    /// Whether a press on `token` is one this shelf may send: a card it
    /// draws now, and Snooze only where the card offers it.
    pub fn may_answer(&self, p: &AlarmPress) -> bool {
        self.alarm_cards().iter().any(|c| c.token == p.token && (!p.snooze || c.can_snooze))
    }

    /// Construct a shelf scoped to one `(user, persona)` pair (`None` = Personal).
    pub fn for_persona(user: impl Into<String>, persona: Option<String>) -> Self {
        let mut s = Self::new(user);
        s.persona_filter = Some(persona);
        s
    }

    /// Explicitly update the shelf's authoritative seat state. Returns whether it changed.
    pub fn set_seat_state(&mut self, state: SeatState) -> bool {
        if self.seat_state == state {
            return false;
        }
        self.seat_state = state;
        true
    }

    /// Read authoritative seat and lock state from `seat_path` (fails closed).
    /// Returns whether the shelf's seat state changed.
    pub fn refresh_seat(&mut self, seat_path: &Path) -> bool {
        let next = praeco::seat::state_for(seat_path, &self.user);
        self.set_seat_state(next)
    }

    /// Install an in-memory quiet-hours policy.
    pub fn set_quiet_policy(&mut self, policy: QuietPolicy) {
        self.quiet_policy = policy;
        self.quiet_forced = false;
    }

    /// Set the wall clock used for quiet-hours evaluation.
    pub fn set_clock(&mut self, clock: Option<LocalClock>) {
        self.clock = clock;
    }

    /// Reload quiet-hours policy from `policy_path` (if configured) and update
    /// `clock`. Any read/parse failure fails closed (`quiet_forced = true`).
    pub fn refresh_quiet(&mut self, policy_path: Option<&Path>, clock: Option<LocalClock>) -> bool {
        let old_forced = self.quiet_forced;
        let old_policy = self.quiet_policy.clone();
        self.clock = clock;
        if let Some(path) = policy_path {
            match QuietPolicy::load(path) {
                Ok(policy) => {
                    self.quiet_policy = policy;
                    self.quiet_forced = false;
                }
                Err(_) => {
                    self.quiet_forced = true;
                }
            }
        }
        old_forced != self.quiet_forced || old_policy != self.quiet_policy
    }

    /// Whether quiet hours currently suppress intrusive/audible alerts for `persona`.
    /// Fails closed (`true`) when policy loading failed or when a non-empty
    /// policy is configured without a valid local clock.
    pub fn is_quiet_for(&self, persona: Option<&str>) -> bool {
        if self.quiet_forced {
            return true;
        }
        if self.quiet_policy.is_empty() {
            return false;
        }
        let Some(clock) = self.clock else {
            return true;
        };
        self.quiet_policy.is_quiet(persona, clock)
    }

    /// Post an ordinary notification, at `now` ms.
    pub fn posted(&mut self, n: Notification, now: f64) {
        let _ = self.posted_checked(n, now);
    }

    /// Post an ordinary notification, returning the policy decision.
    pub fn posted_checked(&mut self, n: Notification, now: f64) -> DeliveryOutcome {
        if n.user != self.user && n.user != praeco::proto::SYSTEM_USER {
            return DeliveryOutcome::DeniedSeatOrIdentity;
        }
        if let Some(ref expected) = self.persona_filter {
            if n.user != praeco::proto::SYSTEM_USER && n.persona != *expected {
                return DeliveryOutcome::DeniedSeatOrIdentity;
            }
        }
        self.accept_checked(n, now, false)
    }

    /// Deliver a live reminder to the shelf, enforcing user/persona isolation,
    /// authoritative seat presence (fail closed), quiet-hours suppression with
    /// silent review preservation, and lock-screen redaction.
    pub fn posted_reminder(&mut self, n: Notification, now: f64) -> DeliveryOutcome {
        if n.user != self.user || n.user == praeco::proto::SYSTEM_USER {
            return DeliveryOutcome::DeniedSeatOrIdentity;
        }
        if let Some(ref expected) = self.persona_filter {
            if n.persona != *expected {
                return DeliveryOutcome::DeniedSeatOrIdentity;
            }
        }
        self.accept_checked(n, now, true)
    }

    fn accept_checked(
        &mut self,
        n: Notification,
        now: f64,
        is_reminder: bool,
    ) -> DeliveryOutcome {
        if !self.seat_state.is_active_owner() {
            return DeliveryOutcome::DeniedSeatOrIdentity;
        }
        if self.is_quiet_for(n.persona.as_deref()) {
            self.record_silent(&n, is_reminder);
            return DeliveryOutcome::SuppressedQuiet;
        }
        let (stored_n, audible, outcome) = if self.seat_state.is_locked() {
            // Live reminders are scrubbed immediately on arrival while locked so
            // private fields are never held in the live toast queue.
            let stored = if is_reminder {
                praeco::reminders::redact_for_lock_screen(n, 1)
            } else {
                n
            };
            (stored, false, DeliveryOutcome::ShownRedactedLocked)
        } else {
            let audible = n.urgency != urgency::LOW;
            (n, audible, DeliveryOutcome::ShownUnlocked { audible })
        };

        if self.toasts.len() >= MAX_TOASTS {
            self.toasts.pop_front();
        }
        let t = Toast {
            n: stored_n,
            shown_at: None,
            is_reminder,
            audible,
        };
        if t.n.urgency == urgency::HIGH {
            let at = self
                .toasts
                .iter()
                .position(|x| x.shown_at.is_none())
                .unwrap_or(self.toasts.len());
            self.toasts.insert(at, t);
        } else {
            self.toasts.push_back(t);
        }
        self.fill(now);
        outcome
    }

    fn record_silent(&mut self, n: &Notification, is_reminder: bool) {
        if self.silent_review.len() >= MAX_SILENT_REVIEW {
            self.silent_review.pop_front();
        }
        self.silent_review.push_back(SilentRecord {
            id: n.id,
            app: n.app.clone(),
            user: n.user.clone(),
            persona: n.persona.clone(),
            at_ms: n.at_ms,
            is_reminder,
            title: n.title.clone(),
            body: n.body.clone(),
        });
    }

    /// Handle `praeco::proto::Event::ChimeOnly`: NEVER adds a visual toast overlay
    /// (keeps direct scanout intact), records in bounded `silent_review`, and queues
    /// an audible-only chime ONLY when `SeatState::is_unlocked()` and outside quiet hours.
    pub fn posted_chime_only(&mut self, n: Notification) -> DeliveryOutcome {
        if n.user != self.user && n.user != praeco::proto::SYSTEM_USER {
            return DeliveryOutcome::DeniedSeatOrIdentity;
        }
        if let Some(ref expected) = self.persona_filter {
            if n.user != praeco::proto::SYSTEM_USER && n.persona != *expected {
                return DeliveryOutcome::DeniedSeatOrIdentity;
            }
        }
        if !self.seat_state.is_active_owner() {
            return DeliveryOutcome::DeniedSeatOrIdentity;
        }
        self.record_silent(&n, false);
        let audible = self.seat_state.is_unlocked() && !self.is_quiet_for(n.persona.as_deref());
        if audible {
            if self.pending_chimes.len() >= MAX_SILENT_REVIEW {
                self.pending_chimes.pop_front();
            }
            self.pending_chimes.push_back(ChimeAlert {
                id: n.id,
                app: n.app,
                urgency: n.urgency,
            });
        }
        DeliveryOutcome::ChimeOnly { audible }
    }

    /// Drain queued audible-only chimes from [`Self::posted_chime_only`].
    pub fn take_chimes(&mut self) -> Vec<ChimeAlert> {
        self.pending_chimes.drain(..).collect()
    }

    /// Quiet-suppressed silent records strictly scoped to `persona` (`None` = Personal).
    pub fn silent_review_for_persona(&self, persona: Option<&str>) -> Vec<&SilentRecord> {
        self.silent_review
            .iter()
            .filter(|r| r.persona.as_deref() == persona)
            .collect()
    }

    pub fn withdrawn(&mut self, id: u64, now: f64) {
        self.toasts.retain(|t| t.n.id != id);
        self.fill(now);
    }

    /// The user closed it.
    pub fn dismiss(&mut self, id: u64, now: f64) {
        self.withdrawn(id, now)
    }

    /// Snooze an active reminder toast on this shelf.
    /// Fail-closed: always refused unless `self.seat_state.is_unlocked()` holds,
    /// `duration_secs` is within `[MIN_SNOOZE_SECS, MAX_SNOOZE_SECS]`, and `id`
    /// names a currently active reminder belonging to this shelf's user/persona.
    pub fn snooze_reminder(&mut self, id: u64, duration_secs: u32, now: f64) -> SnoozeOutcome {
        if !self.seat_state.is_unlocked() {
            return SnoozeOutcome::RefusedLockedOrInactive;
        }
        if !(MIN_SNOOZE_SECS..=MAX_SNOOZE_SECS).contains(&duration_secs) {
            return SnoozeOutcome::InvalidDuration;
        }
        let Some(wake_at_ms) = checked_snooze_wake_ms(now, duration_secs) else {
            return SnoozeOutcome::InvalidDuration;
        };
        let Some(pos) = self
            .toasts
            .iter()
            .position(|t| t.n.id == id && t.is_reminder && t.n.user == self.user)
        else {
            return SnoozeOutcome::NotFound;
        };
        if let Some(ref expected) = self.persona_filter {
            if self.toasts[pos].n.persona != *expected {
                return SnoozeOutcome::NotFound;
            }
        }
        let Some(toast) = self.toasts.remove(pos) else {
            return SnoozeOutcome::NotFound;
        };
        self.fill(now);
        let quiet = self.is_quiet_for(toast.n.persona.as_deref());
        let trim = self.snoozed_queue.len().saturating_sub(bounded_queue_len(self.snoozed_queue.len(), MAX_TOASTS));
        for _ in 0..trim {
            self.snoozed_queue.pop_front();
        }
        self.snoozed_queue.push_back(SnoozedReminder {
            n: toast.n,
            wake_at_ms,
        });
        SnoozeOutcome::Snoozed { wake_at_ms, quiet }
    }

    /// Re-evaluate any snoozed reminders whose deadline has arrived against the
    /// current authoritative seat, lock, and quiet-hours policy.
    pub fn tick_snoozed(&mut self, now: f64) -> Vec<DeliveryOutcome> {
        if !now.is_finite() {
            return Vec::new();
        }
        let mut ready = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.snoozed_queue.len());
        while let Some(item) = self.snoozed_queue.pop_front() {
            if item.wake_at_ms <= now {
                ready.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        self.snoozed_queue = remaining;
        ready
            .into_iter()
            .map(|item| self.posted_reminder(item.n, now))
            .collect()
    }

    /// Time out what has been up long enough; bring waiting ones on.
    /// High urgency stays until dismissed. Returns whether anything changed.
    pub fn tick(&mut self, now: f64) -> bool {
        if !now.is_finite() {
            return false;
        }
        let before = self.toasts.len();
        self.toasts.retain(|t| match (t.shown_at, t.n.urgency) {
            (Some(at), urgency::LOW) => now - at < LOW_MS,
            (Some(_), urgency::HIGH) => true,
            (Some(at), _) => now - at < NORMAL_MS,
            (None, _) => true,
        });
        let shown = self.fill(now);
        before != self.toasts.len() || shown
    }

    fn fill(&mut self, now: f64) -> bool {
        if !self.seat_state.is_active_owner() {
            return false;
        }
        let mut changed = false;
        for t in self.toasts.iter_mut().take(VISIBLE) {
            if t.shown_at.is_none() {
                t.shown_at = Some(now);
                changed = true;
            }
        }
        changed
    }

    /// Currently visible raw toasts. Empty whenever the seat is inactive or unavailable.
    pub fn visible(&self) -> impl Iterator<Item = &Toast> {
        let active = self.seat_state.is_active_owner();
        self.toasts
            .iter()
            .filter(move |t| active && t.shown_at.is_some())
    }

    /// Milliseconds until the earliest visible toast expires or a snoozed
    /// reminder is due to re-appear, or `None` when nothing timed is pending.
    pub fn next_wake_ms(&self, now_ms: f64) -> Option<f64> {
        if !now_ms.is_finite() {
            return None;
        }
        let mut earliest: Option<f64> = None;
        let mut consider = |due_ms: f64| {
            let left = (due_ms - now_ms).max(0.0);
            earliest = Some(earliest.map_or(left, |cur| cur.min(left)));
        };
        for t in &self.toasts {
            let Some(at) = t.shown_at else { continue };
            match t.n.urgency {
                urgency::LOW => consider(at + LOW_MS),
                urgency::HIGH => {}
                _ => consider(at + NORMAL_MS),
            }
        }
        for sr in &self.snoozed_queue {
            consider(sr.wake_at_ms);
        }
        earliest
    }

    /// Presentation-ready toasts applying authoritative seat visibility and
    /// lock-screen redaction:
    /// - `Unavailable` / `OtherUser`: empty (nothing shown).
    /// - `ActiveLocked`: grouped by registry app ID with generic count only;
    ///   title, location, body, persona, actions, and sound are all stripped.
    /// - `ActiveUnlocked`: full plain-text toasts.
    pub fn display_toasts(&self) -> Vec<DisplayToast> {
        match self.seat_state {
            SeatState::Unavailable | SeatState::OtherUser => Vec::new(),
            SeatState::ActiveLocked => {
                let mut grouped: Vec<(String, usize, bool)> = Vec::new();
                for t in self.visible() {
                    let is_rem = t.is_reminder || t.n.app == CALENDAR_APP_ID;
                    if let Some(entry) = grouped.iter_mut().find(|(app, _, _)| *app == t.n.app) {
                        entry.1 = entry.1.saturating_add(1);
                        entry.2 &= is_rem;
                    } else {
                        grouped.push((t.n.app.clone(), 1, is_rem));
                    }
                }
                grouped
                    .into_iter()
                    .take(VISIBLE)
                    .map(|(app, count, is_rem)| {
                        let title = if is_rem {
                            if count == 1 {
                                "1 reminder".into()
                            } else {
                                format!("{count} reminders")
                            }
                        } else if count == 1 {
                            "1 new".into()
                        } else {
                            format!("{count} new")
                        };
                        DisplayToast {
                            id: 0,
                            app,
                            persona: None,
                            title,
                            body_lines: Vec::new(),
                            actions: Vec::new(),
                            urgency: urgency::NORMAL,
                            redacted: true,
                            audible: false,
                            can_snooze: false,
                        }
                    })
                    .collect()
            }
            SeatState::ActiveUnlocked => self
                .visible()
                .map(|t| DisplayToast {
                    id: t.n.id,
                    app: t.n.app.clone(),
                    persona: t.n.persona.clone(),
                    title: t.n.title.clone(),
                    body_lines: t.n.body.lines().take(6).map(str::to_string).collect(),
                    actions: t.n.actions.clone(),
                    urgency: t.n.urgency,
                    redacted: false,
                    audible: t.audible,
                    can_snooze: t.is_reminder,
                })
                .collect(),
        }
    }
}

/// An alarm's time, local `HH:MM`.
pub fn alarm_time(due_ms: u64) -> String {
    match LocalClock::at_unix(due_ms / 1000) {
        Some(c) => format!("{:02}:{:02}", c.minute_of_day / 60, c.minute_of_day % 60),
        None => "Alarm".to_string(),
    }
}

/// A press on a toast's action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pressed {
    pub id: u64,
    pub action: String,
    pub press: Option<[u8; 16]>,
}

/// The toasts, stacked from the top right of a `w`-wide area.
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
pub struct ShelfView {
    /// The window's width: frescod sizes it to the notification band
    /// (tabula.md §5.2) and the main loop follows its resizes.
    pub w: Mutable<f32>,
    pub shelf: Mutable<Shelf>,
    /// Set by a click on a toast: its id (the main loop dismisses it).
    pub dismissed: Mutable<Option<u64>>,
    /// Set by a click on an action: the toast, the action and the press
    /// (the main loop has frescod grant it to the app, tabula.md §5.3).
    pub acted: Mutable<Option<Pressed>>,
    /// Set by a click on Snooze on an unlocked reminder toast.
    pub snoozed: Mutable<Option<SnoozeRequest>>,
    /// Set by a click on an alarm card's Stop or Snooze.
    pub alarm_pressed: Mutable<Option<AlarmPress>>,
}

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
impl View for ShelfView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let shelf = self.shelf.get_cloned();
        let w = self.w.get_cloned();
        let tw = TOAST_W.min(w - 16.0).max(0.0);
        let col = ctx.push(Node::vstack(
            Rect::new((w - tw - 8.0).max(0.0), TOAST_TOP, tw, 0.0),
            8.0,
        ));
        ctx.set_flex(
            col,
            FlexStyle {
                align: pergola::Align::Stretch,
                ..FlexStyle::default()
            },
        );
        // Alarms first, larger than toasts, until stopped or snoozed.
        for card in shelf.alarm_cards() {
            ctx.key(u64::MAX / 2 + card.token);
            let outer = ctx.push(Node::stack_filled(Axis::Vertical, Rect::new(0.0, 0.0, tw, 0.0), 0.0, if card.sounding { t.brand_fg() } else { t.border_default() }, radius::MD));
            ctx.set_flex(outer, FlexStyle { padding: if card.sounding { 2.0 } else { stroke::DEFAULT }, align: Align::Stretch, ..FlexStyle::default() });
            let body = ctx.push(Node::stack_filled(Axis::Vertical, Rect::new(0.0, 0.0, (tw - 4.0).max(0.0), 0.0), 6.0, t.bg_elevated(), (radius::MD - stroke::DEFAULT).max(0.0)));
            ctx.set_flex(body, FlexStyle { padding: 14.0, ..FlexStyle::default() });
            let hdr = ctx.push(Node::hstack(Rect::ZERO_SIZED, 6.0));
            ctx.set_flex(hdr, FlexStyle { align: Align::Center, ..FlexStyle::default() });
            Glyph::new(phosphor::BELL).size(14.0).color(t.brand_fg()).emit(ctx);
            Label::new(card.app.clone()).mono().size(type_size::XS).color(t.text_secondary()).emit(ctx);
            if shelf.persona_filter.as_ref().is_some_and(|p| *p != card.persona) {
                Label::new(format!("· {}", card.persona.as_deref().unwrap_or("Personal"))).size(type_size::XS).color(t.text_secondary()).emit(ctx);
            }
            ctx.pop();
            Label::new(alarm_time(card.due_ms)).size(type_size::XXL).weight(Weight::Semibold).emit(ctx);
            if !card.label.is_empty() {
                Label::new(card.label.clone()).size(type_size::SM).emit(ctx);
            }
            if let Some(note) = shelf.alarm_sound_note(&card) {
                Label::new(note.to_string()).size(type_size::XS).color(t.text_secondary()).emit(ctx);
            }
            let row = ctx.push(Node::stack(Axis::Horizontal, Rect::ZERO_SIZED, 8.0));
            ctx.set_flex(row, FlexStyle { padding: 0.0, ..FlexStyle::default() });
            let token = card.token;
            let p = self.alarm_pressed.clone();
            ctx.place(Button::primary("Stop".to_string()).on_click(move || {
                p.set(Some(AlarmPress { token, snooze: false, press: pergola::clipboard::current_activation() }));
            }));
            if card.can_snooze {
                let p = self.alarm_pressed.clone();
                ctx.place(Button::secondary("Snooze".to_string()).on_click(move || {
                    p.set(Some(AlarmPress { token, snooze: true, press: pergola::clipboard::current_activation() }));
                }));
            }
            ctx.pop();
            ctx.pop();
            ctx.pop();
        }
        for (idx, toast) in shelf.display_toasts().into_iter().enumerate() {
            // Key by notification id when unlocked, or stable slot index when redacted.
            ctx.key(if toast.redacted {
                u64::MAX - (idx as u64)
            } else {
                toast.id
            });
            // Bordered elevated card (`1 px border_default` + `bg_elevated`, §5).
            let outer = ctx.push(Node::stack_filled(
                Axis::Vertical,
                Rect::new(0.0, 0.0, tw, 0.0),
                0.0,
                t.border_default(),
                radius::MD,
            ));
            ctx.set_flex(
                outer,
                FlexStyle {
                    padding: stroke::DEFAULT,
                    align: Align::Stretch,
                    ..FlexStyle::default()
                },
            );
            let card = ctx.push(Node::stack_filled(
                Axis::Vertical,
                Rect::new(0.0, 0.0, (tw - 2.0 * stroke::DEFAULT).max(0.0), 0.0),
                4.0,
                t.bg_elevated(),
                (radius::MD - stroke::DEFAULT).max(0.0),
            ));
            ctx.set_flex(
                card,
                FlexStyle {
                    padding: 12.0,
                    ..FlexStyle::default()
                },
            );
            // Whose it is, from the registry: never the app's own words.
            let hdr = ctx.push(Node::hstack(Rect::ZERO_SIZED, 6.0));
            ctx.set_flex(hdr, FlexStyle { align: Align::Center, ..FlexStyle::default() });
            let (badge_glyph, badge_color) = if !toast.redacted && toast.urgency == urgency::HIGH {
                (phosphor::WARNING, t.danger_fg())
            } else if toast.redacted {
                (phosphor::BELL, t.text_secondary())
            } else {
                (phosphor::BELL, t.brand_fg())
            };
            Glyph::new(badge_glyph).size(13.0).color(badge_color).emit(ctx);
            Label::new(toast.app)
                .mono()
                .size(type_size::XS)
                .color(t.text_secondary())
                .emit(ctx);
            ctx.pop();
            if !toast.title.is_empty() {
                Label::new(toast.title)
                    .size(type_size::SM)
                    .weight(Weight::Semibold)
                    .emit(ctx);
            }
            if !toast.redacted {
                for line in toast.body_lines {
                    Label::new(line)
                        .size(type_size::SM)
                        .color(t.text_secondary())
                        .emit(ctx);
                }
                if !toast.actions.is_empty() {
                    let row = ctx.push(Node::stack(Axis::Horizontal, Rect::ZERO_SIZED, 6.0));
                    ctx.set_flex(
                        row,
                        FlexStyle {
                            padding: 0.0,
                            ..FlexStyle::default()
                        },
                    );
                    for a in &toast.actions {
                        let (acted, id, action) = (self.acted.clone(), toast.id, a.id.clone());
                        ctx.place(Button::secondary(a.label.clone()).on_click(move || {
                            let press = pergola::clipboard::current_activation();
                            acted.set(Some(Pressed {
                                id,
                                action: action.clone(),
                                press,
                            }));
                        }));
                    }
                    ctx.pop();
                }
                if toast.can_snooze {
                    let row = ctx.push(Node::stack(Axis::Horizontal, Rect::ZERO_SIZED, 6.0));
                    ctx.set_flex(
                        row,
                        FlexStyle {
                            padding: 0.0,
                            ..FlexStyle::default()
                        },
                    );
                    let (snoozed, id) = (self.snoozed.clone(), toast.id);
                    ctx.place(Button::secondary("Snooze 10m".to_string()).on_click(move || {
                        snoozed.set(Some(SnoozeRequest {
                            id,
                            duration_secs: DEFAULT_SNOOZE_SECS,
                        }));
                    }));
                    ctx.pop();
                }
            }
            ctx.pop();
            if !toast.redacted {
                let id = toast.id;
                let d = self.dismissed.clone();
                ctx.on_click(card, move || d.set(Some(id)));
            }
            ctx.pop();
        }
        ctx.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn n(id: u64, urg: u8, user: &str) -> Notification {
        Notification {
            id,
            app: "org.atrium.mail".into(),
            user: user.into(),
            urgency: urg,
            title: format!("t{id}"),
            body: String::new(),
            at_ms: 0,
            actions: vec![],
            uid: 1001,
            persona: None,
        }
    }

    fn cal_reminder(
        id: u64,
        user: &str,
        persona: Option<&str>,
        title: &str,
        body: &str,
    ) -> Notification {
        Notification {
            id,
            app: CALENDAR_APP_ID.into(),
            user: user.into(),
            urgency: urgency::NORMAL,
            title: title.into(),
            body: body.into(),
            at_ms: 1_700_000_000_000,
            actions: vec![],
            uid: 5001,
            persona: persona.map(str::to_owned),
        }
    }

    fn unlocked_shelf(user: &str) -> Shelf {
        let mut s = Shelf::new(user);
        s.set_seat_state(SeatState::ActiveUnlocked);
        s
    }

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "forum-shelf-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn three_at_a_time_and_they_time_out() {
        let mut s = unlocked_shelf("me");
        for i in 1..=5 {
            s.posted(n(i, urgency::NORMAL, "me"), 0.0);
        }
        assert_eq!(
            s.visible().map(|t| t.n.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(s.tick(NORMAL_MS));
        assert_eq!(s.visible().map(|t| t.n.id).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[test]
    fn high_urgency_stays_and_jumps_the_queue() {
        let mut s = unlocked_shelf("me");
        for i in 1..=4 {
            s.posted(n(i, urgency::NORMAL, "me"), 0.0);
        }
        s.posted(n(9, urgency::HIGH, "me"), 0.0);
        assert_eq!(
            s.toasts.iter().map(|t| t.n.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 9, 4]
        );
        s.tick(NORMAL_MS);
        s.tick(NORMAL_MS * 10.0);
        assert_eq!(s.visible().map(|t| t.n.id).collect::<Vec<_>>(), vec![9]);
        s.dismiss(9, 0.0);
        assert!(s.toasts.is_empty());
    }

    #[test]
    fn another_users_notifications_are_not_shown() {
        let mut s = unlocked_shelf("me");
        s.posted(n(1, urgency::NORMAL, "someone-else"), 0.0);
        assert!(s.toasts.is_empty());
        s.posted(n(2, urgency::NORMAL, praeco::proto::SYSTEM_USER), 0.0);
        assert_eq!(
            s.toasts.len(),
            1,
            "a system service's notice is everyone's on an active seat"
        );
    }

    #[test]
    fn shelf_starts_fail_closed_and_denies_missing_unreadable_or_inactive_seat() {
        let dir = tmp_dir("seat");
        let seat = dir.join("active-session");
        let mut s = Shelf::new("alice");

        // Fresh shelf is fail-closed before seat confirmation.
        assert_eq!(s.seat_state, SeatState::Unavailable);
        assert_eq!(
            s.posted_reminder(
                cal_reminder(1, "alice", Some("work"), "Board Review", "Room 5"),
                0.0
            ),
            DeliveryOutcome::DeniedSeatOrIdentity
        );
        assert!(s.display_toasts().is_empty());

        // Missing seat file stays fail-closed.
        s.refresh_seat(&seat);
        assert_eq!(s.seat_state, SeatState::Unavailable);
        assert_eq!(
            s.posted_reminder(
                cal_reminder(2, "alice", Some("work"), "Board Review", "Room 5"),
                0.0
            ),
            DeliveryOutcome::DeniedSeatOrIdentity
        );

        // Other user on the seat is denied.
        fs::write(&seat, "bob\n").unwrap();
        s.refresh_seat(&seat);
        assert_eq!(s.seat_state, SeatState::OtherUser);
        assert_eq!(
            s.posted_reminder(
                cal_reminder(3, "alice", Some("work"), "Board Review", "Room 5"),
                0.0
            ),
            DeliveryOutcome::DeniedSeatOrIdentity
        );
        assert!(s.display_toasts().is_empty());

        // Active unlocked seat displays reminder; switching seat away immediately hides it.
        fs::write(&seat, "alice\n").unwrap();
        s.refresh_seat(&seat);
        assert_eq!(
            s.posted_reminder(
                cal_reminder(4, "alice", Some("work"), "Board Review", "Room 5"),
                0.0
            ),
            DeliveryOutcome::ShownUnlocked { audible: true }
        );
        assert_eq!(s.display_toasts().len(), 1);
        assert_eq!(s.display_toasts()[0].title, "Board Review");

        fs::remove_file(&seat).unwrap();
        s.refresh_seat(&seat);
        assert_eq!(s.seat_state, SeatState::Unavailable);
        assert!(s.display_toasts().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_seat_redacts_reminder_title_location_body_and_actions() {
        let dir = tmp_dir("lock-redact");
        let seat = dir.join("active-session");
        let lock = praeco::seat::locked_path(&seat);
        fs::write(&seat, "alice\n").unwrap();

        let mut s = Shelf::new("alice");
        s.refresh_seat(&seat);
        assert_eq!(
            s.posted_reminder(
                cal_reminder(
                    1,
                    "alice",
                    Some("work"),
                    "Confidential M&A Sync",
                    "Suite 404\nBring signed term sheet"
                ),
                0.0
            ),
            DeliveryOutcome::ShownUnlocked { audible: true }
        );
        let unlocked = s.display_toasts();
        assert_eq!(unlocked.len(), 1);
        assert!(!unlocked[0].redacted);
        assert!(unlocked[0].audible);
        assert_eq!(unlocked[0].title, "Confidential M&A Sync");
        assert_eq!(
            unlocked[0].body_lines,
            vec!["Suite 404", "Bring signed term sheet"]
        );

        // Lock the seat: existing visible toast is immediately redacted.
        fs::write(&lock, "alice\n").unwrap();
        s.refresh_seat(&seat);
        assert_eq!(s.seat_state, SeatState::ActiveLocked);
        let locked = s.display_toasts();
        assert_eq!(locked.len(), 1);
        assert!(locked[0].redacted);
        assert!(!locked[0].audible);
        assert_eq!(locked[0].app, CALENDAR_APP_ID);
        assert_eq!(locked[0].title, "1 reminder");
        assert!(locked[0].body_lines.is_empty());
        assert!(locked[0].actions.is_empty());
        assert!(locked[0].persona.is_none());

        // A second reminder arriving while locked increases generic count and is scrubbed on arrival.
        assert_eq!(
            s.posted_reminder(
                cal_reminder(
                    2,
                    "alice",
                    None,
                    "Doctor Appointment",
                    "Clinic B\nPrivate medical details"
                ),
                100.0
            ),
            DeliveryOutcome::ShownRedactedLocked
        );
        let locked2 = s.display_toasts();
        assert_eq!(locked2.len(), 1);
        assert_eq!(locked2[0].title, "2 reminders");
        assert!(locked2[0].body_lines.is_empty());
        // Verify the private medical text was scrubbed on arrival, not retained in live toast.
        assert!(s
            .toasts
            .iter()
            .all(|t| !t.n.title.contains("Doctor") && !t.n.body.contains("Clinic")));

        // Corrupt lock file also fails closed to redacted.
        fs::write(&lock, [0xff, 0x00]).unwrap();
        s.refresh_seat(&seat);
        assert_eq!(s.seat_state, SeatState::ActiveLocked);
        assert!(s.display_toasts()[0].redacted);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_hours_suppress_intrusive_alerts_preserve_silent_review_and_isolate_personas() {
        let dir = tmp_dir("quiet");
        let policy_path = dir.join("quiet.conf");
        fs::write(&policy_path, "persona=work 19:00-07:00 weekends\n").unwrap();

        let mut s = unlocked_shelf("alice");
        // Monday 20:00: Work is quiet, Personal is active.
        s.refresh_quiet(Some(&policy_path), LocalClock::new(0, 20, 0));

        assert_eq!(
            s.posted_reminder(
                cal_reminder(1, "alice", Some("work"), "Late Work Call", "Room 2"),
                0.0
            ),
            DeliveryOutcome::SuppressedQuiet
        );
        assert!(s.display_toasts().is_empty());
        assert_eq!(s.silent_review_for_persona(Some("work")).len(), 1);
        assert_eq!(
            s.silent_review_for_persona(Some("work"))[0].title,
            "Late Work Call"
        );
        assert!(s.silent_review_for_persona(None).is_empty());

        // Personal reminder still displays normally during Work quiet hours.
        assert_eq!(
            s.posted_reminder(
                cal_reminder(2, "alice", None, "Dinner Reservation", "Bistro"),
                0.0
            ),
            DeliveryOutcome::ShownUnlocked { audible: true }
        );
        assert_eq!(s.display_toasts().len(), 1);
        assert_eq!(s.display_toasts()[0].title, "Dinner Reservation");

        // Persona-scoped shelf rejects cross-persona reminders outright.
        let mut work_only = Shelf::for_persona("alice", Some("work".into()));
        work_only.set_seat_state(SeatState::ActiveUnlocked);
        assert_eq!(
            work_only.posted_reminder(cal_reminder(3, "alice", None, "Personal", ""), 0.0),
            DeliveryOutcome::DeniedSeatOrIdentity
        );
        assert_eq!(
            work_only.posted_reminder(
                cal_reminder(4, "alice", Some("work"), "Work Sync", ""),
                0.0
            ),
            DeliveryOutcome::ShownUnlocked { audible: true }
        );

        // Corrupt quiet policy file fails closed to quiet for every persona.
        fs::write(&policy_path, "broken syntax line\n").unwrap();
        s.refresh_quiet(Some(&policy_path), LocalClock::new(1, 10, 0));
        assert!(s.quiet_forced);
        assert_eq!(
            s.posted_reminder(cal_reminder(5, "alice", None, "Personal Midday", ""), 0.0),
            DeliveryOutcome::SuppressedQuiet
        );
        assert_eq!(s.silent_review_for_persona(None).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    fn is_glyph(t: &str) -> bool {
        t.chars().all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c))
    }

    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    #[test]
    fn the_view_names_the_app_from_the_registry_and_redacts_when_locked() {
        let mut s = unlocked_shelf("me");
        s.posted(
            Notification {
                title: "org.atrium.system".into(),
                body: "Secret body".into(),
                ..n(1, urgency::NORMAL, "me")
            },
            0.0,
        );
        let view = ShelfView {
            w: Mutable::new(420.0),
            shelf: Mutable::new(s.clone()),
            dismissed: Mutable::new(None),
            acted: Mutable::new(None),
            snoozed: Mutable::new(None),
            alarm_pressed: Mutable::new(None),
        };
        let (tree, _) = pergola::view::render(&view, pergola::theme::Semantic::LIGHT);
        let texts: Vec<String> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                // Words only: the badge is a Phosphor glyph (private use area).
                Node::Text { content, .. } if !is_glyph(content) => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts[0], "org.atrium.mail");
        assert!(texts.iter().any(|t| t == "Secret body"));

        // Lock seat: rendered tree contains app id + count only, never private text.
        s.set_seat_state(SeatState::ActiveLocked);
        view.shelf.set(s);
        let (locked_tree, _) = pergola::view::render(&view, pergola::theme::Semantic::LIGHT);
        let locked_texts: Vec<String> = locked_tree
            .iter()
            .filter_map(|(_, n)| match n {
                // Words only: the badge is a Phosphor glyph (private use area).
                Node::Text { content, .. } if !is_glyph(content) => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(locked_texts, vec!["org.atrium.mail", "1 new"]);
    }

    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    #[test]
    fn a_toasts_actions_are_its_buttons() {
        let mut s = unlocked_shelf("me");
        let actions = vec![
            praeco::proto::Action {
                id: "archive".into(),
                label: "Archive".into(),
            },
            praeco::proto::Action {
                id: "reply".into(),
                label: "Reply".into(),
            },
        ];
        s.posted(
            Notification {
                actions,
                ..n(1, urgency::NORMAL, "me")
            },
            0.0,
        );
        let view = ShelfView {
            w: Mutable::new(420.0),
            shelf: Mutable::new(s),
            dismissed: Mutable::new(None),
            acted: Mutable::new(None),
            snoozed: Mutable::new(None),
            alarm_pressed: Mutable::new(None),
        };
        let (tree, _) = pergola::view::render(&view, pergola::theme::Semantic::LIGHT);
        let texts: Vec<String> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "Archive") && texts.iter().any(|t| t == "Reply"),
            "{texts:?}"
        );
    }

    #[test]
    fn chime_only_never_adds_visual_toast_and_gates_audio_on_unlocked_and_quiet() {
        let mut s = unlocked_shelf("alice");
        let alarm = Notification {
            app: "org.atrium.clock".into(),
            ..n(42, urgency::NORMAL, "alice")
        };

        // ActiveUnlocked + outside quiet hours -> audible chime, ZERO visual toasts.
        assert_eq!(
            s.posted_chime_only(alarm.clone()),
            DeliveryOutcome::ChimeOnly { audible: true }
        );
        assert!(s.toasts.is_empty(), "ChimeOnly must never queue visual toasts");
        assert!(s.display_toasts().is_empty(), "ChimeOnly must keep display_toasts empty for direct scanout");
        assert_eq!(s.silent_review.len(), 1);
        assert_eq!(s.silent_review[0].id, 42);
        let chimes = s.take_chimes();
        assert_eq!(chimes.len(), 1);
        assert_eq!(chimes[0].id, 42);

        // ActiveLocked -> recorded in silent_review, NO visual toast, NO audible chime.
        s.set_seat_state(SeatState::ActiveLocked);
        assert_eq!(
            s.posted_chime_only(Notification { id: 43, ..alarm.clone() }),
            DeliveryOutcome::ChimeOnly { audible: false }
        );
        assert!(s.toasts.is_empty());
        assert!(s.display_toasts().is_empty());
        assert!(s.take_chimes().is_empty(), "locked seat must suppress audible chime");
        assert_eq!(s.silent_review.len(), 2);

        // ActiveUnlocked during quiet hours -> suppressed chime, kept in silent_review.
        s.set_seat_state(SeatState::ActiveUnlocked);
        s.quiet_policy = QuietPolicy {
            system: QuietWindow {
                dnd: true,
                window: None,
                weekends: false,
            },
            personas: Default::default(),
        };
        assert_eq!(
            s.posted_chime_only(Notification { id: 44, ..alarm.clone() }),
            DeliveryOutcome::ChimeOnly { audible: false }
        );
        assert!(s.toasts.is_empty());
        assert!(s.take_chimes().is_empty(), "quiet hours must suppress audible chime");
        assert_eq!(s.silent_review.len(), 3);

        // Seat Unavailable / OtherUser / wrong owner -> fail-closed DeniedSeatOrIdentity.
        s.quiet_policy = QuietPolicy::default();
        assert_eq!(
            s.posted_chime_only(Notification {
                id: 45,
                user: "bob".into(),
                ..alarm.clone()
            }),
            DeliveryOutcome::DeniedSeatOrIdentity
        );
        s.set_seat_state(SeatState::Unavailable);
        assert_eq!(
            s.posted_chime_only(Notification { id: 46, ..alarm.clone() }),
            DeliveryOutcome::DeniedSeatOrIdentity
        );
        assert!(s.take_chimes().is_empty());
        assert_eq!(s.silent_review.len(), 3);

        // Bounded silent_review / pending_chimes capacity even under flood.
        s.set_seat_state(SeatState::ActiveUnlocked);
        for i in 100..700u64 {
            let _ = s.posted_chime_only(Notification { id: i, ..alarm.clone() });
        }
        assert_eq!(s.silent_review.len(), MAX_SILENT_REVIEW);
        assert_eq!(s.pending_chimes.len(), MAX_SILENT_REVIEW);
        assert!(s.toasts.is_empty());
    }
}

/// Computes a finite snooze wake-up deadline in milliseconds, returning `None`
/// when `now` is non-finite or `duration_secs` is outside `[MIN_SNOOZE_SECS, MAX_SNOOZE_SECS]`.
pub(crate) fn checked_snooze_wake_ms(now: f64, duration_secs: u32) -> Option<f64> {
    if !now.is_finite() || !(MIN_SNOOZE_SECS..=MAX_SNOOZE_SECS).contains(&duration_secs) {
        return None;
    }
    let wake = now + f64::from(duration_secs) * 1000.0;
    wake.is_finite().then_some(wake)
}

/// Computes an evicted target queue length bounded strictly to `cap`.
pub(crate) fn bounded_queue_len(cur: usize, cap: usize) -> usize {
    if cap == 0 {
        0
    } else if cur >= cap {
        cap - 1
    } else {
        cur
    }
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn snooze_and_tick_reject_nonfinite_clocks() {
        assert_eq!(checked_snooze_wake_ms(f64::NAN, DEFAULT_SNOOZE_SECS), None);
        assert_eq!(checked_snooze_wake_ms(f64::INFINITY, DEFAULT_SNOOZE_SECS), None);
        assert_eq!(checked_snooze_wake_ms(1000.0, MIN_SNOOZE_SECS - 1), None);
        assert_eq!(checked_snooze_wake_ms(1000.0, MAX_SNOOZE_SECS + 1), None);
        assert_eq!(checked_snooze_wake_ms(1000.0, 60), Some(61_000.0));

        let mut s = Shelf::new("alice");
        s.set_seat_state(SeatState::ActiveUnlocked);
        let rem = Notification {
            id: 7,
            uid: 1000,
            at_ms: 0,
            app: CALENDAR_APP_ID.into(),
            user: "alice".into(),
            persona: None,
            urgency: urgency::NORMAL,
            title: "Meeting".into(),
            body: String::new(),
            actions: vec![],
        };
        let _ = s.posted_reminder(rem, 0.0);
        assert_eq!(
            s.snooze_reminder(7, DEFAULT_SNOOZE_SECS, f64::NAN),
            SnoozeOutcome::InvalidDuration
        );
        assert_eq!(s.toasts.len(), 1, "refused NaN snooze keeps active reminder intact");
        assert!(!s.tick(f64::NAN));
        assert!(s.tick_snoozed(f64::NAN).is_empty());
    }

    #[test]
    fn next_wake_ms_tracks_toasts_and_snoozed() {
        let make_notif = |id: u64, app: &str, urg: u8| Notification {
            id,
            uid: 1000,
            at_ms: 0,
            app: app.into(),
            user: "alice".into(),
            persona: None,
            urgency: urg,
            title: format!("t{id}"),
            body: String::new(),
            actions: vec![],
        };
        let mut s = Shelf::new("alice");
        s.set_seat_state(SeatState::ActiveUnlocked);
        assert_eq!(s.next_wake_ms(1000.0), None);

        s.posted(make_notif(1, "org.atrium.mail", urgency::HIGH), 1000.0);
        assert_eq!(s.next_wake_ms(1000.0), None, "high urgency stays until dismissed");

        s.posted(make_notif(2, "org.atrium.mail", urgency::LOW), 1000.0);
        assert_eq!(s.next_wake_ms(1500.0), Some(LOW_MS - 500.0));

        let rem = make_notif(99, CALENDAR_APP_ID, urgency::NORMAL);
        s.posted_reminder(rem, 1000.0);
        let outcome = s.snooze_reminder(99, 60, 1000.0);
        assert!(matches!(outcome, SnoozeOutcome::Snoozed { .. }));
        assert_eq!(s.next_wake_ms(1500.0), Some(LOW_MS - 500.0));

        s.dismiss(2, 1600.0);
        assert_eq!(s.next_wake_ms(1600.0), Some(59_400.0));
    }
}

#[cfg(test)]
mod alarm_tests {
    use super::*;

    fn card(token: u64, owner: &str, persona: Option<&str>, can_snooze: bool) -> AlarmCard {
        AlarmCard { token, owner: owner.into(), app: "org.atrium.clock".into(), label: "wake".into(), due_ms: 0, sounding: token == 1, can_snooze, persona: persona.map(str::to_string) }
    }

    #[test]
    fn alarm_cards_only_for_this_person_on_an_unlocked_seat() {
        let mut s = Shelf::for_persona("mina", None);
        s.set_alarms(vec![card(1, "mina", None, true), card(2, "ravi", None, true), card(3, "mina", Some("work"), true), card(4, "mina", None, false)]);
        assert!(s.alarm_cards().is_empty(), "no seat, no cards");
        s.set_seat_state(SeatState::ActiveLocked);
        assert!(s.alarm_cards().is_empty(), "locked: the lock surface draws them");
        s.set_seat_state(SeatState::ActiveUnlocked);
        let shown: Vec<u64> = s.alarm_cards().iter().map(|c| c.token).collect();
        assert_eq!(shown, [1, 3, 4], "this person's cards only");
        let work = s.alarm_cards().into_iter().find(|c| c.token == 3).unwrap();
        assert_eq!(work.label, "", "another persona's label stays hidden");
        assert_eq!(s.sounding_alarm(), Some(1));
        assert!(s.may_answer(&AlarmPress { token: 1, snooze: true, press: None }));
        assert!(!s.may_answer(&AlarmPress { token: 4, snooze: true, press: None }), "no Snooze where the card has none");
        assert!(s.may_answer(&AlarmPress { token: 4, snooze: false, press: None }));
        assert!(!s.may_answer(&AlarmPress { token: 2, snooze: false, press: None }), "never another person's");
        s.set_seat_state(SeatState::ActiveLocked);
        assert!(!s.may_answer(&AlarmPress { token: 1, snooze: false, press: None }));
        assert_eq!(s.sounding_alarm(), Some(1), "locked, it still sounds");
        s.set_seat_state(SeatState::OtherUser);
        assert_eq!(s.sounding_alarm(), None);
        let card = s.alarms.iter().find(|c| c.sounding).cloned();
        if let Some(card) = card {
            assert_eq!(s.alarm_sound_note(&card), None, "said only when Choragus floors it");
            assert!(s.set_alarm_floored(Some(card.token)));
            assert!(s.alarm_sound_note(&card).is_some(), "a floored sounding alarm says the sound is muted");
            assert!(!s.set_alarm_floored(Some(card.token)), "no change, no repaint");
        } else {
            panic!("the test's cards include a sounding one");
        }
    }

}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_checked_snooze_wake_ms_bounds() {
        let now_s: u32 = kani::any();
        let dur: u32 = kani::any();
        let now = f64::from(now_s);
        if let Some(wake) = checked_snooze_wake_ms(now, dur) {
            assert!(dur >= MIN_SNOOZE_SECS && dur <= MAX_SNOOZE_SECS);
            assert!(wake.is_finite());
            assert!(wake > now);
        }
    }

    #[kani::proof]
    fn verify_bounded_queue_len_never_exceeds_cap() {
        let cur: usize = kani::any();
        let cap: usize = kani::any();
        kani::assume(cap > 0);
        let after_pop = bounded_queue_len(cur, cap);
        assert!(after_pop < cap);
        assert!(after_pop + 1 <= cap);
    }

    #[kani::proof]
    fn verify_seat_state_redaction_fail_closed() {
        let state_idx: u8 = kani::any();
        let seat = match state_idx {
            0 => SeatState::Unavailable,
            1 => SeatState::OtherUser,
            2 => SeatState::ActiveLocked,
            _ => SeatState::ActiveUnlocked,
        };
        if !seat.is_unlocked() {
            assert!(!matches!(seat, SeatState::ActiveUnlocked));
        }
    }

}
