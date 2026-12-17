//! Each opt-in belongs to a saved meeting (or its original recurrence slot) or
//! to a whole weekly series. Triggers, series rules, snooze state, and private
//! receipts share the atomic calendar snapshot.
use super::*;
use crate::Zone;
use chrono::{DateTime, Days, Utc};

const MAX_REMINDERS: usize = 256;
const MAX_RECEIPTS: usize = 256;
const MAX_SERIES_REMINDERS: usize = 64;
const MAX_SERIES_EXCLUSIONS: usize = 128;
const MAX_SERIES_SCAN_WEEKS: u64 = 52;
const FRESH_SECONDS: i64 = 4;

/// Minimum allowed snooze duration (1 minute).
pub const MIN_SNOOZE_SECONDS: i64 = 60;
/// Default snooze duration offered in Calendar UI (10 minutes).
pub const DEFAULT_SNOOZE_SECONDS: i64 = 10 * 60;
/// Maximum allowed snooze duration (24 hours).
pub const MAX_SNOOZE_SECONDS: i64 = 24 * 60 * 60;
/// Maximum times a single occurrence reminder may be snoozed.
pub const MAX_SNOOZE_COUNT: u8 = 16;

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    event: Uuid,
    original: Option<NaiveDate>,
}

impl Slot {
    pub fn for_row(row: &Entry, shown: NaiveDate) -> Self {
        match row.kind {
            Kind::Occurrence { series, original } => Self {
                event: series,
                original: Some(original),
            },
            Kind::Weekly => Self {
                event: row.id,
                original: Some(row.source.map_or(shown, |s| s.date)),
            },
            _ => Self {
                event: row.id,
                original: None,
            },
        }
    }

    pub fn event_id(self) -> Uuid {
        self.event
    }

    pub fn original_date(self) -> Option<NaiveDate> {
        self.original
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Trigger {
    due: i64,
    end: i64,
    organizer_revision: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Alarm {
    pub(super) slot: Slot,
    revision: u64,
    trigger: Option<Trigger>,
    received: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snooze_until: Option<i64>,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    snooze_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_fired_due: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_series: bool,
}

impl Alarm {
    pub(super) fn same_trigger(&self, other: &Self) -> bool {
        self.slot == other.slot && self.trigger == other.trigger
    }

    fn effective_due(&self) -> Option<i64> {
        self.last_fired_due.or_else(|| self.trigger.map(|t| t.due))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub(super) slot: Slot,
    trigger: Trigger,
    received: i64,
    due: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_series: bool,
}

impl Receipt {
    pub(super) fn same_trigger(&self, other: &Self) -> bool {
        self.slot == other.slot && self.trigger == other.trigger
    }

    pub(super) fn same_trigger_as_alarm(&self, alarm: &Alarm) -> bool {
        self.slot == alarm.slot && Some(self.trigger) == alarm.trigger
    }
}

/// Whole-series reminder opt-in bound to one `Kind::Weekly` master.
/// Occurrences are materialized lazily when due (bounded by `MAX_REMINDERS`
/// and `MAX_SERIES_SCAN_WEEKS`), respecting overrides, moves, skips,
/// cancellations, and per-occurrence opt-outs (`muted_occurrences`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SeriesAlarm {
    pub(super) series: Uuid,
    revision: u64,
    pub(super) from_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) muted_occurrences: Vec<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) fired_through_due: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub upcoming: usize,
    pub history: usize,
    pub items: Vec<ReviewItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<Slot>,
    pub title: String,
    pub due: i64,
    pub history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshReminder {
    pub slot: Slot,
    pub due: i64,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub location: String,
}

#[derive(Serialize, Deserialize)]
pub struct Poll {
    pub token: Uuid,
    pub fresh_due: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<FreshReminder>,
    pub review: Review,
}

impl Slot {
    fn row<'a>(&self, entries: &'a [Entry]) -> Option<std::borrow::Cow<'a, Entry>> {
        use std::borrow::Cow;
        let base = entries.iter().find(|e| e.id == self.event)?;
        let Some(original) = self.original else {
            return (base.kind == Kind::Appointment).then_some(Cow::Borrowed(base));
        };
        if base.kind != Kind::Weekly {
            return None;
        }
        if let Some(child) = entries.iter().find(|e| {
            e.kind
                == (Kind::Occurrence {
                    series: base.id,
                    original,
                })
        }) {
            return Some(Cow::Borrowed(child));
        }
        if !base.appears(original) {
            return None;
        }
        if base.range_at(original).is_some() {
            return base.inherited(original).map(Cow::Owned);
        }
        let mut occurrence = base.clone();
        occurrence.date = original;
        Some(Cow::Owned(occurrence))
    }
}

fn trigger(row: &Entry, zone: Option<Tz>) -> Option<Trigger> {
    let zone = match row.zone {
        Some(zone) => zone,
        None => Zone {
            name: zone?,
            start_fold: None,
            end_fold: None,
        },
    };
    let (start, end) = zone
        .interval(row.date, row.span, row.series_id().is_some())
        .ok()?;
    Some(Trigger {
        due: start.timestamp(),
        end: end.timestamp(),
        organizer_revision: row.invitation.as_ref().map(|i| i.sequence),
    })
}

pub(super) fn snapshot_version(
    alarms: &[Alarm],
    receipts: &[Receipt],
    series: &[SeriesAlarm],
) -> u8 {
    if !receipts.is_empty() || series.iter().any(|s| s.fired_through_due.is_some()) {
        16
    } else if !series.is_empty()
        || alarms.iter().any(|a| {
            a.snooze_until.is_some()
                || a.snooze_count > 0
                || a.from_series
                || a.last_fired_due.is_some()
        })
    {
        15
    } else if !alarms.is_empty() {
        14
    } else {
        13
    }
}

pub(super) fn valid(alarms: &[Alarm], receipts: &[Receipt]) -> bool {
    alarms.len() <= MAX_REMINDERS
        && receipts.len() <= MAX_RECEIPTS
        && alarms.iter().enumerate().all(|(i, a)| {
            !alarms[..i].iter().any(|b| b.slot == a.slot)
                && !receipts.iter().any(|r| r.slot == a.slot)
                && a.trigger
                    .is_none_or(|t| is_valid_trigger_window(t.due, t.end))
                && (a.received.is_none() || a.trigger.is_some())
                && a.snooze_count <= MAX_SNOOZE_COUNT
                && (a.snooze_until.is_none() || (a.received.is_some() && a.trigger.is_some()))
        })
        && receipts.iter().enumerate().all(|(i, r)| {
            !receipts[..i].iter().any(|b| b.slot == r.slot)
                && is_valid_trigger_window(r.trigger.due, r.trigger.end)
        })
}

pub(super) fn valid_series(series: &[SeriesAlarm], entries: &[Entry]) -> bool {
    series.len() <= MAX_SERIES_REMINDERS
        && series.iter().enumerate().all(|(i, s)| {
            !series[..i].iter().any(|b| b.series == s.series)
                && s.muted_occurrences.len() <= MAX_SERIES_EXCLUSIONS
                && s.muted_occurrences.windows(2).all(|w| w[0] < w[1])
                && entries
                    .iter()
                    .any(|e| e.id == s.series && e.kind == Kind::Weekly)
        })
}

pub(super) fn record_receipt(receipts: &mut Vec<Receipt>, receipt: Receipt) {
    if let Some(pos) = receipts.iter().position(|r| r.slot == receipt.slot) {
        receipts[pos] = receipt;
    } else {
        receipts.push(receipt);
    }
    while receipts.len() > MAX_RECEIPTS {
        let Some((oldest_idx, _)) = receipts.iter().enumerate().min_by_key(|(_, r)| {
            (r.due, r.received, *r.slot.event.as_bytes(), r.slot.original)
        }) else {
            break;
        };
        receipts.swap_remove(oldest_idx);
    }
}

fn is_settled_alarm(alarm: &Alarm, stamp: i64) -> bool {
    alarm.received.is_some()
        && alarm.snooze_until.is_none()
        && alarm.trigger.is_some_and(|t| t.end <= stamp)
}

fn graduate_settled(snap: &mut Snapshot, stamp: i64) -> bool {
    let mut graduated = false;
    let mut kept = Vec::with_capacity(snap.reminders.len());
    for alarm in snap.reminders.drain(..) {
        if is_settled_alarm(&alarm, stamp) {
            if let (Some(t), Some(received)) = (alarm.trigger, alarm.received) {
                let due = alarm.effective_due().unwrap_or(t.due);
                record_receipt(
                    &mut snap.receipts,
                    Receipt {
                        slot: alarm.slot,
                        trigger: t,
                        received,
                        due,
                        from_series: alarm.from_series,
                    },
                );
                graduated = true;
                continue;
            }
        }
        kept.push(alarm);
    }
    snap.reminders = kept;
    graduated
}

pub(super) fn reschedule(
    alarms: &mut Vec<Alarm>,
    receipts: &mut Vec<Receipt>,
    series: &mut Vec<SeriesAlarm>,
    entries: &[Entry],
    zone: Option<Tz>,
    revision: u64,
) {
    series.retain(|s| {
        entries
            .iter()
            .any(|e| e.id == s.series && e.kind == Kind::Weekly)
    });
    alarms.retain_mut(|alarm| {
        let Some(row) = alarm.slot.row(entries) else {
            return false;
        };
        let next = trigger(&row, zone);
        if next != alarm.trigger {
            alarm.trigger = next;
            alarm.received = None;
            alarm.snooze_until = None;
            alarm.snooze_count = 0;
            alarm.last_fired_due = None;
            alarm.revision = revision;
        }
        true
    });
    receipts.retain(|receipt| {
        let Some(row) = receipt.slot.row(entries) else {
            return false;
        };
        trigger(&row, zone) == Some(receipt.trigger)
    });
}

/// Bounded set of original occurrence dates for `series` that may be due on or
/// before `now`. Includes moved child overrides and regular weekly dates within
/// `MAX_SERIES_SCAN_WEEKS`, skipping muted, excluded, and cancelled slots.
fn candidate_series_slots(
    rule: &SeriesAlarm,
    master: &Entry,
    entries: &[Entry],
    now: DateTime<Utc>,
) -> Vec<NaiveDate> {
    let mut dates = Vec::new();
    let today = now.date_naive();
    // Look 1 day ahead to accommodate time zones ahead of UTC.
    let end_date = today.checked_add_days(Days::new(1)).unwrap_or(today);
    let earliest_scan = today
        .checked_sub_days(Days::new(MAX_SERIES_SCAN_WEEKS * 7))
        .unwrap_or(NaiveDate::MIN);
    let floor = rule.from_date.max(master.date).max(earliest_scan);

    // 1. Regular weekly dates aligned to `master.date`.
    if floor <= end_date {
        let delta = (floor - master.date).num_days();
        let offset = if delta <= 0 {
            0
        } else {
            let rem = delta % 7;
            if rem == 0 {
                delta
            } else {
                delta + (7 - rem)
            }
        };
        let mut cursor = master.date.checked_add_days(Days::new(offset as u64));
        let mut steps = 0u64;
        while let Some(d) = cursor {
            if d > end_date || steps > MAX_SERIES_SCAN_WEEKS + 2 {
                break;
            }
            if d >= rule.from_date && rule.muted_occurrences.binary_search(&d).is_err() {
                dates.push(d);
            }
            cursor = d.checked_add_days(Days::new(7));
            steps += 1;
        }
    }

    // 2. Moved child occurrences whose original slot is >= from_date (even if
    //    moved earlier than the regular date).
    for child in entries {
        if let Kind::Occurrence { series, original } = child.kind {
            if series == master.id
                && original >= rule.from_date
                && rule.muted_occurrences.binary_search(&original).is_err()
                && !dates.contains(&original)
            {
                dates.push(original);
            }
        }
    }
    dates.sort_unstable();
    dates
}

impl Store {
    fn uncertain_reminders(&self) -> HashSet<Uuid> {
        self.outstanding()
            .filter_map(|(row, change)| {
                let accepted = &row.invitation.as_ref()?.accepted;
                let uncertain = change.conflicted
                    || change.proposed.as_ref().is_none_or(|p| {
                        (p.date, p.span, p.zone) != (accepted.date, accepted.span, accepted.zone)
                    });
                uncertain.then_some(row.id)
            })
            .collect()
    }

    /// Enable or disable a whole-series reminder for a `Kind::Weekly` series
    /// (also accepting a child occurrence ID of that series).
    pub fn set_series_reminder(
        &mut self,
        revision: u64,
        id: Uuid,
        from_date: NaiveDate,
        enabled: bool,
    ) -> Result<(), String> {
        if revision != self.state.revision {
            return Err("Calendar changed. Refresh before saving.".into());
        }
        let series_id = self
            .state
            .entries
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| match e.kind {
                Kind::Weekly => Some(e.id),
                Kind::Occurrence { series, .. } => Some(series),
                _ => None,
            })
            .ok_or("Choose a weekly series")?;
        if !self
            .state
            .entries
            .iter()
            .any(|e| e.id == series_id && e.kind == Kind::Weekly)
        {
            return Err("Choose a weekly series".into());
        }

        let mut next = self.state.clone();
        let next_rev = revision.checked_add(1).ok_or("Revision limit reached")?;
        let found = next
            .series_reminders
            .iter()
            .position(|s| s.series == series_id);
        match (enabled, found) {
            (true, None) => {
                if next.series_reminders.len() >= MAX_SERIES_REMINDERS {
                    return Err("Series reminder limit reached".into());
                }
                next.series_reminders.push(SeriesAlarm {
                    series: series_id,
                    revision: next_rev,
                    from_date,
                    muted_occurrences: Vec::new(),
                    fired_through_due: None,
                });
            }
            (true, Some(i)) => {
                next.series_reminders[i].from_date =
                    next.series_reminders[i].from_date.min(from_date);
                next.series_reminders[i].muted_occurrences.clear();
                next.series_reminders[i].revision = next_rev;
            }
            (false, Some(i)) => {
                next.series_reminders.remove(i);
                // Remove unfired series-generated alarms while keeping already-fired receipts.
                next.reminders
                    .retain(|a| !(a.slot.event == series_id && a.from_series && a.received.is_none()));
            }
            (false, None) => return Ok(()),
        }
        next.revision = next_rev;
        next.version = snapshot_version(&next.reminders, &next.receipts, &next.series_reminders);
        self.persist(next)?;
        self.undo = None;
        self.fresh_due = None;
        Ok(())
    }

    /// Whether whole-series reminder opt-in is active for `series_id`.
    pub fn has_series_reminder(&self, series_id: Uuid) -> bool {
        self.state
            .series_reminders
            .iter()
            .any(|s| s.series == series_id)
    }

    pub fn set_reminder(
        &mut self,
        revision: u64,
        id: Uuid,
        shown: NaiveDate,
        enabled: bool,
    ) -> Result<(), String> {
        if revision != self.state.revision {
            return Err("Calendar changed. Refresh before saving.".into());
        }
        let row = self
            .window(shown, shown)
            .iter()
            .find_map(|e| {
                (e.id == id)
                    .then(|| e.on_day(shown, self.viewing_zone()))
                    .flatten()
            })
            .ok_or("Refresh the event first")?;
        if !matches!(
            row.kind,
            Kind::Appointment | Kind::Weekly | Kind::Occurrence { .. }
        ) {
            return Err("Choose a timed meeting".into());
        }
        let slot = Slot::for_row(&row, shown);
        let mut next = self.state.clone();
        let next_rev = revision.checked_add(1).ok_or("Revision limit reached")?;
        let found = next.reminders.iter().position(|a| a.slot == slot);
        let series_idx = slot.original.and_then(|orig| {
            next.series_reminders
                .iter()
                .position(|s| s.series == slot.event && orig >= s.from_date)
        });

        match (enabled, found, series_idx) {
            (true, None, Some(si)) => {
                // Re-enable a muted occurrence of an opted-in series, or ensure
                // it is active if muted.
                let orig = slot.original.unwrap();
                let rule = &mut next.series_reminders[si];
                if let Ok(pos) = rule.muted_occurrences.binary_search(&orig) {
                    rule.muted_occurrences.remove(pos);
                } else {
                    return Ok(());
                }
            }
            (true, None, None) => {
                let raw = slot.row(&next.entries).ok_or("Refresh the event first")?;
                let t = trigger(&raw, Some(self.viewing_zone()))
                    .ok_or("Reminder time is unresolved")?;
                let now_stamp = Utc::now().timestamp();
                if t.due <= now_stamp {
                    return Err("Choose a future meeting".into());
                }
                graduate_settled(&mut next, now_stamp);
                if next.reminders.len() >= MAX_REMINDERS {
                    return Err("Calendar reminder limit reached".into());
                }
                next.receipts.retain(|r| r.slot != slot);
                next.reminders.push(Alarm {
                    slot,
                    revision: next_rev,
                    trigger: Some(t),
                    received: None,
                    snooze_until: None,
                    snooze_count: 0,
                    last_fired_due: None,
                    from_series: false,
                });
            }
            (false, found_opt, series_opt) => {
                let mut changed = false;
                if let Some(i) = found_opt {
                    next.reminders.remove(i);
                    changed = true;
                }
                let old_receipts = next.receipts.len();
                next.receipts.retain(|r| r.slot != slot);
                if next.receipts.len() != old_receipts {
                    changed = true;
                }
                if let (Some(si), Some(orig)) = (series_opt, slot.original) {
                    let muted = &mut next.series_reminders[si].muted_occurrences;
                    if let Err(pos) = muted.binary_search(&orig) {
                        if muted.len() >= MAX_SERIES_EXCLUSIONS {
                            return Err("Series reminder exclusion limit reached".into());
                        }
                        muted.insert(pos, orig);
                        changed = true;
                    }
                }
                if !changed {
                    return Ok(());
                }
            }
            (true, Some(_), _) => return Ok(()),
        }
        next.revision = next_rev;
        next.version = snapshot_version(&next.reminders, &next.receipts, &next.series_reminders);
        self.persist(next)?;
        self.undo = None;
        self.fresh_due = None;
        Ok(())
    }

    /// Snooze an active, fired, non-ended reminder by a bounded duration in
    /// `[MIN_SNOOZE_SECONDS, MAX_SNOOZE_SECONDS]`. Persists atomically so a
    /// restart never replays the old receipt or loses the snooze deadline.
    pub fn snooze_reminder(
        &mut self,
        slot: Slot,
        duration_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<i64, String> {
        if !(MIN_SNOOZE_SECONDS..=MAX_SNOOZE_SECONDS).contains(&duration_secs) {
            return Err("Snooze duration out of range".into());
        }
        if self.uncertain_reminders().contains(&slot.event) {
            return Err("Meeting has unreviewed organizer changes".into());
        }
        let stamp = now.timestamp();
        let idx = self
            .state
            .reminders
            .iter()
            .position(|a| a.slot == slot)
            .ok_or("Reminder not found")?;
        let alarm = &self.state.reminders[idx];
        let t = alarm.trigger.ok_or("Reminder time is unresolved")?;
        if alarm.received.is_none() {
            return Err("Reminder has not fired yet".into());
        }
        if t.end <= stamp {
            return Err("Meeting has already ended".into());
        }
        if alarm.snooze_count >= MAX_SNOOZE_COUNT {
            return Err("Snooze limit reached for this reminder".into());
        }
        let wake_at = checked_snooze_wake_unix(stamp, duration_secs, t.end, alarm.snooze_count)
            .ok_or("Snooze time out of range")?;

        let mut next = self.state.clone();
        next.reminders[idx].snooze_until = Some(wake_at);
        next.reminders[idx].snooze_count = next.reminders[idx].snooze_count.saturating_add(1);
        next.version = snapshot_version(&next.reminders, &next.receipts, &next.series_reminders);
        self.persist(next)?;
        if self.fresh_due.is_some_and(|(s, _)| s == slot) {
            self.fresh_due = None;
        }
        Ok(wake_at)
    }

    /// Receipt publication precedes any handoff. A crash between them leaves
    /// the reminder in the private review and never repeats a public notice.
    pub fn tick_reminders(&mut self, now: DateTime<Utc>) -> Result<(), String> {
        let stamp = now.timestamp();
        let previous = self.last_tick.replace(stamp);
        if self.state.reminders.is_empty() && self.state.series_reminders.is_empty() {
            return Ok(());
        }
        let blocked = self.uncertain_reminders();
        let mut next: Option<Snapshot> = None;
        let mut fresh = None;
        let mut due_count = 0;

        // 0. Move ended active alarms into bounded receipt history first so
        //    delivered receipts never starve active reminder or snooze slots.
        if self.state.reminders.iter().any(|a| is_settled_alarm(a, stamp)) {
            let snap = next.get_or_insert_with(|| self.state.clone());
            graduate_settled(snap, stamp);
        }

        // 1. Fire due single-occurrence alarms and expired snoozes.
        let mut fired_any = false;
        let active_len = next
            .as_ref()
            .unwrap_or(&self.state)
            .reminders
            .len();
        for i in 0..active_len {
            let alarm = next
                .as_ref()
                .unwrap_or(&self.state)
                .reminders[i]
                .clone();
            let Some(t) = alarm.trigger else { continue };
            if blocked.contains(&alarm.slot.event) {
                continue;
            }
            if !self.device_available && !self.has_pinned_zone() {
                continue;
            }
            if alarm.received.is_none() && t.due <= stamp {
                let snap = next.get_or_insert_with(|| self.state.clone());
                snap.reminders[i].received = Some(stamp);
                snap.reminders[i].last_fired_due = Some(t.due);
                fired_any = true;
                due_count += 1;
                if previous.is_some_and(|p| p < t.due && stamp.saturating_sub(p) <= FRESH_SECONDS)
                    && t.end > stamp
                {
                    fresh = Some((alarm.slot, t.due));
                }
            } else if let Some(wake_at) = alarm.snooze_until {
                if alarm.received.is_some() && wake_at <= stamp {
                    let snap = next.get_or_insert_with(|| self.state.clone());
                    snap.reminders[i].snooze_until = None;
                    snap.reminders[i].received = Some(stamp);
                    snap.reminders[i].last_fired_due = Some(wake_at);
                    fired_any = true;
                    due_count += 1;
                    if previous
                        .is_some_and(|p| p < wake_at && stamp.saturating_sub(p) <= FRESH_SECONDS)
                        && t.end > stamp
                    {
                        fresh = Some((alarm.slot, wake_at));
                    }
                }
            }
        }
        if fired_any {
            if let Some(snap) = next.as_mut() {
                graduate_settled(snap, stamp);
            }
        }

        // 2. Materialize any due occurrences from whole-series opt-ins (bounded).
        if !self.state.series_reminders.is_empty() {
            let zone = (self.device_available || self.has_pinned_zone())
                .then(|| self.viewing_zone());
            for si in 0..self.state.series_reminders.len() {
                let rule = &self.state.series_reminders[si];
                if blocked.contains(&rule.series) {
                    continue;
                }
                let Some(master) = self
                    .state
                    .entries
                    .iter()
                    .find(|e| e.id == rule.series && e.kind == Kind::Weekly)
                else {
                    continue;
                };
                let prev_fired_through = rule.fired_through_due;
                let mut due_candidates = Vec::new();
                for orig in candidate_series_slots(rule, master, &self.state.entries, now) {
                    let slot = Slot {
                        event: master.id,
                        original: Some(orig),
                    };
                    let Some(row) = slot.row(&self.state.entries) else {
                        continue;
                    };
                    if row.zone.is_none() && zone.is_none() {
                        continue;
                    }
                    let Some(t) = trigger(&row, zone) else {
                        continue;
                    };
                    if t.due > stamp || prev_fired_through.is_some_and(|ft| t.due <= ft) {
                        continue;
                    }
                    due_candidates.push((t, orig, slot, row.id));
                }
                due_candidates.sort_by_key(|(t, orig, _, _)| (t.due, *orig));

                let mut watermark_blocked = false;
                let mut new_fired_through = prev_fired_through;
                for (t, _orig, slot, row_id) in due_candidates {
                    if blocked.contains(&row_id) {
                        watermark_blocked = true;
                        continue;
                    }
                    let cur = next.as_ref().unwrap_or(&self.state);
                    let already_present = cur.reminders.iter().any(|a| a.slot == slot)
                        || cur.receipts.iter().any(|r| r.slot == slot);
                    if already_present {
                        if !watermark_blocked {
                            new_fired_through =
                                Some(new_fired_through.map_or(t.due, |ft| ft.max(t.due)));
                        }
                        continue;
                    }
                    if t.end <= stamp {
                        let snap = next.get_or_insert_with(|| self.state.clone());
                        record_receipt(
                            &mut snap.receipts,
                            Receipt {
                                slot,
                                trigger: t,
                                received: stamp,
                                due: t.due,
                                from_series: true,
                            },
                        );
                        due_count += 1;
                        if !watermark_blocked {
                            new_fired_through =
                                Some(new_fired_through.map_or(t.due, |ft| ft.max(t.due)));
                        }
                    } else {
                        let snap = next.get_or_insert_with(|| self.state.clone());
                        if snap.reminders.len() >= MAX_REMINDERS {
                            break;
                        }
                        snap.reminders.push(Alarm {
                            slot,
                            revision: rule.revision,
                            trigger: Some(t),
                            received: Some(stamp),
                            snooze_until: None,
                            snooze_count: 0,
                            last_fired_due: Some(t.due),
                            from_series: true,
                        });
                        due_count += 1;
                        if previous
                            .is_some_and(|p| p < t.due && stamp.saturating_sub(p) <= FRESH_SECONDS)
                            && t.end > stamp
                        {
                            fresh = Some((slot, t.due));
                        }
                        if !watermark_blocked {
                            new_fired_through =
                                Some(new_fired_through.map_or(t.due, |ft| ft.max(t.due)));
                        }
                    }
                }
                if new_fired_through != prev_fired_through {
                    let snap = next.get_or_insert_with(|| self.state.clone());
                    snap.series_reminders[si].fired_through_due = new_fired_through;
                }
            }
        }

        if let Some(mut next) = next {
            next.version =
                snapshot_version(&next.reminders, &next.receipts, &next.series_reminders);
            self.persist(next)?;
            self.fresh_due = if due_count == 1 { fresh } else { None };
        }
        Ok(())
    }

    pub fn reminder_review(&self, stamp: i64) -> Review {
        let mut review = Review::default();
        let blocked = self.uncertain_reminders();
        for a in &self.state.reminders {
            if blocked.contains(&a.slot.event) {
                continue;
            }
            let Some(t) = a.trigger.filter(|_| a.received.is_some()) else {
                continue;
            };
            let Some(row) = a.slot.row(&self.state.entries) else {
                continue;
            };
            let snoozed_until = a.snooze_until.filter(|&w| w > stamp);
            let effective_due = a.effective_due().unwrap_or(t.due);
            let history = snoozed_until.is_none()
                && (t.end <= stamp || stamp.saturating_sub(effective_due) > 300);
            if history {
                review.history += 1;
            } else {
                review.upcoming += 1;
            }
            review.items.push(ReviewItem {
                slot: Some(a.slot),
                title: row.title.clone(),
                due: effective_due,
                history,
                snoozed_until,
            });
        }
        for r in &self.state.receipts {
            if blocked.contains(&r.slot.event) {
                continue;
            }
            let Some(row) = r.slot.row(&self.state.entries) else {
                continue;
            };
            if blocked.contains(&row.id) {
                continue;
            }
            let history =
                r.trigger.end <= stamp || stamp.saturating_sub(r.due) > 300;
            if history {
                review.history += 1;
            } else {
                review.upcoming += 1;
            }
            review.items.push(ReviewItem {
                slot: Some(r.slot),
                title: row.title.clone(),
                due: r.due,
                history,
                snoozed_until: None,
            });
        }
        review.items.sort_by_key(|item| {
            (
                item.history,
                if item.history {
                    item.due.saturating_neg()
                } else {
                    item.due
                },
            )
        });
        review
    }

    pub fn poll_reminders(&mut self, token: Option<Uuid>, now: i64) -> Poll {
        let previous_poll = token.zip(self.poll_lease).and_then(|(key, (held, last))| {
            (key == held && (0..=FRESH_SECONDS).contains(&now.saturating_sub(last))).then_some(last)
        });
        let fresh_slot = self.fresh_due.take().and_then(|(slot, due)| {
            (previous_poll.is_some_and(|last| last <= due)
                && (0..=FRESH_SECONDS).contains(&now.saturating_sub(due))
                && !self.uncertain_reminders().contains(&slot.event)
                && self.state.reminders.iter().any(|a| {
                    a.slot == slot
                        && a.received.is_some()
                        && a.snooze_until.is_none()
                        && a.effective_due() == Some(due)
                }))
            .then_some((slot, due))
        });
        let due = fresh_slot.map(|(_, due)| due);
        let fresh = fresh_slot.and_then(|(slot, due)| {
            let row = slot.row(&self.state.entries)?;
            let location = row
                .invitation
                .as_ref()
                .map(|i| i.location.clone())
                .unwrap_or_default();
            Some(FreshReminder {
                slot,
                due,
                title: row.title.clone(),
                location,
            })
        });
        let token = Uuid::new_v4();
        self.poll_lease = Some((token, now));
        Poll {
            token,
            fresh_due: due,
            fresh,
            review: self.reminder_review(now),
        }
    }

    /// Time until the next reminder trigger, snooze expiry, settlement
    /// graduation, or series occurrence check; `None` if no reminders or
    /// series rules are active.
    pub fn next_reminder_wait(&self, now: DateTime<Utc>) -> Option<std::time::Duration> {
        if self.state.reminders.is_empty() && self.state.series_reminders.is_empty() {
            return None;
        }
        let stamp = now.timestamp();
        let blocked = self.uncertain_reminders();
        let can_evaluate = self.device_available || self.has_pinned_zone();
        let mut earliest: Option<i64> = None;
        let mut consider = |ts: i64| {
            earliest = Some(earliest.map_or(ts, |cur| cur.min(ts)));
        };

        for alarm in &self.state.reminders {
            if is_settled_alarm(alarm, stamp) {
                return Some(std::time::Duration::ZERO);
            }
            let Some(t) = alarm.trigger else { continue };
            if blocked.contains(&alarm.slot.event) || !can_evaluate {
                continue;
            }
            if alarm.received.is_none() {
                consider(t.due);
            } else if let Some(wake_at) = alarm.snooze_until {
                consider(wake_at);
            } else {
                consider(t.end);
            }
        }

        if !self.state.series_reminders.is_empty() && can_evaluate {
            let zone = Some(self.viewing_zone());
            for rule in &self.state.series_reminders {
                if blocked.contains(&rule.series) {
                    continue;
                }
                let Some(master) = self
                    .state
                    .entries
                    .iter()
                    .find(|e| e.id == rule.series && e.kind == Kind::Weekly)
                else {
                    continue;
                };
                for orig in candidate_series_slots(rule, master, &self.state.entries, now) {
                    let slot = Slot {
                        event: master.id,
                        original: Some(orig),
                    };
                    let Some(row) = slot.row(&self.state.entries) else {
                        continue;
                    };
                    if blocked.contains(&row.id) || (row.zone.is_none() && zone.is_none()) {
                        continue;
                    }
                    let Some(t) = trigger(&row, zone) else {
                        continue;
                    };
                    if rule.fired_through_due.is_some_and(|ft| t.due <= ft) {
                        continue;
                    }
                    let already_present = self.state.reminders.iter().any(|a| a.slot == slot)
                        || self.state.receipts.iter().any(|r| r.slot == slot);
                    if !already_present {
                        consider(t.due);
                    }
                }
                // Re-scan series rules periodically even when the next occurrence is > 1 day away.
                consider(stamp.saturating_add(12 * 3600));
            }
        }

        earliest.map(|ts| std::time::Duration::from_secs(ts.saturating_sub(stamp).max(0) as u64))
    }

    pub(super) fn muted_series_slots(&self) -> Vec<Slot> {
        self.state
            .series_reminders
            .iter()
            .flat_map(|rule| {
                rule.muted_occurrences.iter().map(move |&orig| Slot {
                    event: rule.series,
                    original: Some(orig),
                })
            })
            .collect()
    }

    pub(super) fn series_reminder_ids(&self) -> Vec<(Uuid, NaiveDate)> {
        self.state
            .series_reminders
            .iter()
            .map(|r| (r.series, r.from_date))
            .collect()
    }
}

#[inline]
pub(crate) fn is_valid_trigger_window(due: i64, end: i64) -> bool {
    due < end
}

#[inline]
pub(crate) fn checked_snooze_wake_unix(
    stamp: i64,
    duration_secs: i64,
    meeting_end: i64,
    snooze_count: u8,
) -> Option<i64> {
    if !(MIN_SNOOZE_SECONDS..=MAX_SNOOZE_SECONDS).contains(&duration_secs)
        || meeting_end <= stamp
        || snooze_count >= MAX_SNOOZE_COUNT
    {
        return None;
    }
    stamp.checked_add(duration_secs)
}

#[inline]
pub(crate) fn next_reminder_revision(rev: u64) -> Option<u64> {
    rev.checked_add(1)
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn reminder_math_enforces_snooze_and_revision_bounds() {
        assert!(!is_valid_trigger_window(100, 100));
        assert!(is_valid_trigger_window(100, 200));
        assert_eq!(
            checked_snooze_wake_unix(i64::MAX - 10, MIN_SNOOZE_SECONDS, i64::MAX, 0),
            None
        );
        assert_eq!(
            checked_snooze_wake_unix(100, MIN_SNOOZE_SECONDS, 100, 0),
            None
        );
        assert_eq!(
            checked_snooze_wake_unix(100, MIN_SNOOZE_SECONDS, 500, MAX_SNOOZE_COUNT),
            None
        );
        assert_eq!(
            checked_snooze_wake_unix(100, DEFAULT_SNOOZE_SECONDS, 500, 0),
            Some(100 + DEFAULT_SNOOZE_SECONDS)
        );
        assert_eq!(next_reminder_revision(u64::MAX), None);
        assert_eq!(next_reminder_revision(41), Some(42));
    }

    #[test]
    fn next_reminder_wait_tracks_idle_future_and_due() {
        let dir = std::env::temp_dir().join(format!("fastid-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut store = Store::open(&dir).unwrap();
        store.device_available = true;
        assert_eq!(store.next_reminder_wait(t0), None);

        store.state.reminders.push(Alarm {
            slot: Slot { event: Uuid::new_v4(), original: None },
            revision: 1,
            trigger: Some(Trigger {
                due: t0.timestamp() + 45,
                end: t0.timestamp() + 300,
                organizer_revision: None,
            }),
            received: None,
            snooze_until: None,
            snooze_count: 0,
            last_fired_due: None,
            from_series: false,
        });
        assert_eq!(store.next_reminder_wait(t0), Some(std::time::Duration::from_secs(45)));
        assert_eq!(
            store.next_reminder_wait(DateTime::from_timestamp(t0.timestamp() + 50, 0).unwrap()),
            Some(std::time::Duration::ZERO)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_snooze_wake_unix_bounds() {
        let stamp: i64 = kani::any();
        let dur: i64 = kani::any();
        let end: i64 = kani::any();
        let count: u8 = kani::any();
        if let Some(wake) = checked_snooze_wake_unix(stamp, dur, end, count) {
            assert!(dur >= MIN_SNOOZE_SECONDS && dur <= MAX_SNOOZE_SECONDS);
            assert!(wake > stamp);
            assert!(end > stamp);
            assert!(count < MAX_SNOOZE_COUNT);
        }
    }

    #[kani::proof]
    fn verify_next_reminder_revision_strictly_increasing() {
        let rev: u64 = kani::any();
        match next_reminder_revision(rev) {
            None => { assert_eq!(rev, u64::MAX); }
            Some(next) => { assert!(next > rev); }
        }
    }

    #[kani::proof]
    fn verify_trigger_window_irreflexive() {
        let due: i64 = kani::any();
        let end: i64 = kani::any();
        if is_valid_trigger_window(due, end) {
            assert!(end > due);
        }
    }
}
