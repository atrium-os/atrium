//! Stateful model-based tests for `atrium-calendar` (Fasti) against a reference oracle.
//!
//! Exercises calendar CRUD, weekly recurrence, occurrence overrides/moves,
//! whole-series & per-slot reminders, snooze/dismiss, receipt-watermark
//! persistence, zero-replay across `Store::open` reloads, the 256-entry
//! receipt cap, `undo` at cap, and corrupt-snapshot fail-closed recovery.

use std::collections::{BTreeMap, BTreeSet};

use atrium_calendar::store::reminders::{
    Slot, MAX_SNOOZE_COUNT, MIN_SNOOZE_SECONDS,
};
use atrium_calendar::store::Store;
use atrium_calendar::{CalendarView, EditScope, Entry, EventEdit, Kind, Span, Zone};
use chrono::{DateTime, Days, NaiveDate, Utc};
use chrono_tz::Tz;
use uuid::Uuid;

const MAX_RECEIPTS: usize = 256;
const FRESH_SECONDS: i64 = 4;

/// Zero-dependency deterministic PRNG (xorshift64).
#[derive(Clone)]
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn next_uuid(&mut self) -> Uuid {
        let hi = self.next_u64() as u128;
        let lo = self.next_u64() as u128;
        let mut v = (hi << 64) | lo;
        if v == 0 {
            v = 1;
        }
        // Set version 4 and variant bits so UUID is always non-nil and canonical.
        v = (v & !(0xf << 76)) | (0x4 << 76);
        v = (v & !(0x3 << 62)) | (0x2 << 62);
        Uuid::from_u128(v)
    }
}

type SlotKey = (Uuid, Option<NaiveDate>);

fn slot_key(s: Slot) -> SlotKey {
    (s.event_id(), s.original_date())
}

#[derive(Clone, Debug)]
struct OracleAlarm {
    slot: Slot,
    due: i64,
    end: i64,
    received: Option<i64>,
    snooze_until: Option<i64>,
    snooze_count: u8,
    last_fired_due: Option<i64>,
    from_series: bool,
}

impl OracleAlarm {
    fn effective_due(&self) -> i64 {
        self.last_fired_due.unwrap_or(self.due)
    }

    fn is_settled(&self, stamp: i64) -> bool {
        self.received.is_some() && self.snooze_until.is_none() && self.end <= stamp
    }
}

#[derive(Clone, Debug)]
struct OracleReceipt {
    slot: Slot,
    due_trig: i64,
    end_trig: i64,
    received: i64,
    due: i64,
}

#[derive(Clone, Debug)]
struct OracleSeries {
    from_date: NaiveDate,
    muted: BTreeSet<NaiveDate>,
    fired_through_due: Option<i64>,
}

struct CalendarOracle {
    revision: u64,
    viewing_zone: Tz,
    entries: BTreeMap<Uuid, Entry>,
    alarms: BTreeMap<SlotKey, OracleAlarm>,
    receipts: BTreeMap<SlotKey, OracleReceipt>,
    series: BTreeMap<Uuid, OracleSeries>,
    last_tick: Option<i64>,
    fresh_due: Option<(SlotKey, i64)>,
    poll_lease: Option<(Uuid, i64)>,
    /// Tracks every `(slot, effective_due)` that has already fired fresh or recorded a receipt.
    emitted_fresh: BTreeSet<(SlotKey, i64)>,
}

impl CalendarOracle {
    fn new() -> Self {
        Self {
            revision: 0,
            viewing_zone: chrono_tz::UTC,
            entries: BTreeMap::new(),
            alarms: BTreeMap::new(),
            receipts: BTreeMap::new(),
            series: BTreeMap::new(),
            last_tick: None,
            fresh_due: None,
            poll_lease: None,
            emitted_fresh: BTreeSet::new(),
        }
    }

    fn resolve_row(&self, key: SlotKey) -> Option<Entry> {
        let (event_id, orig_opt) = key;
        let base = self.entries.get(&event_id)?;
        let Some(orig) = orig_opt else {
            return (base.kind == Kind::Appointment).then(|| base.clone());
        };
        if base.kind != Kind::Weekly {
            return None;
        }
        if let Some(child) = self.entries.values().find(|e| {
            e.kind
                == Kind::Occurrence {
                    series: base.id,
                    original: orig,
                }
        }) {
            return Some(child.clone());
        }
        if !base.appears(orig) {
            return None;
        }
        let mut occ = base.clone();
        occ.date = orig;
        Some(occ)
    }

    fn trigger_for(&self, row: &Entry) -> Option<(i64, i64)> {
        let z = row.zone.unwrap_or(Zone {
            name: self.viewing_zone,
            start_fold: None,
            end_fold: None,
        });
        let (s, e) = z
            .interval(row.date, row.span, row.series_id().is_some())
            .ok()?;
        Some((s.timestamp(), e.timestamp()))
    }

    fn record_receipt(&mut self, r: OracleReceipt) {
        let k = slot_key(r.slot);
        self.receipts.insert(k, r);
        while self.receipts.len() > MAX_RECEIPTS {
            let oldest = self
                .receipts
                .iter()
                .min_by_key(|(_, rec)| {
                    (
                        rec.due,
                        rec.received,
                        *rec.slot.event_id().as_bytes(),
                        rec.slot.original_date(),
                    )
                })
                .map(|(k, _)| *k)
                .unwrap();
            self.receipts.remove(&oldest);
        }
    }

    fn graduate_settled(&mut self, stamp: i64) {
        let settled_keys: Vec<SlotKey> = self
            .alarms
            .iter()
            .filter(|(_, a)| a.is_settled(stamp))
            .map(|(k, _)| *k)
            .collect();
        for k in settled_keys {
            let a = self.alarms.remove(&k).unwrap();
            let eff = a.effective_due();
            self.record_receipt(OracleReceipt {
                slot: a.slot,
                due_trig: a.due,
                end_trig: a.end,
                received: a.received.unwrap(),
                due: eff,
            });
        }
    }

    fn reschedule(&mut self) {
        self.series
            .retain(|id, _| self.entries.get(id).is_some_and(|e| e.kind == Kind::Weekly));
        let alarm_keys: Vec<SlotKey> = self.alarms.keys().copied().collect();
        for k in alarm_keys {
            let Some(row) = self.resolve_row(k) else {
                self.alarms.remove(&k);
                continue;
            };
            let next_trig = self.trigger_for(&row);
            let a = self.alarms.get_mut(&k).unwrap();
            if next_trig != Some((a.due, a.end)) {
                match next_trig {
                    Some((d, e)) => {
                        a.due = d;
                        a.end = e;
                        a.received = None;
                        a.snooze_until = None;
                        a.snooze_count = 0;
                        a.last_fired_due = None;
                    }
                    None => {
                        self.alarms.remove(&k);
                    }
                }
            }
        }
        let rec_keys: Vec<SlotKey> = self.receipts.keys().copied().collect();
        for k in rec_keys {
            let Some(row) = self.resolve_row(k) else {
                self.receipts.remove(&k);
                continue;
            };
            let cur = self.trigger_for(&row);
            let r = self.receipts.get(&k).unwrap();
            if cur != Some((r.due_trig, r.end_trig)) {
                self.receipts.remove(&k);
            }
        }
    }

    fn add(&mut self, entry: Entry) {
        self.entries.insert(entry.id, entry);
        self.revision += 1;
        self.reschedule();
        self.fresh_due = None;
    }

    fn change_this_event(
        &mut self,
        id: Uuid,
        shown: NaiveDate,
        replacement: Option<EventEdit>,
        store: &Store,
    ) {
        let target_entry = self.entries.get(&id).cloned();
        if let Some(entry) = target_entry {
            match entry.kind {
                Kind::Weekly => {
                    let mut updated = entry.clone();
                    let pos = updated.excluded.partition_point(|d| *d < shown);
                    updated.excluded.insert(pos, shown);
                    self.entries.insert(id, updated);
                    if let Some(rep) = replacement {
                        // Find the newly generated Occurrence ID from Store.
                        let occ = store
                            .day(rep.date)
                            .entries
                            .into_iter()
                            .find(|e| {
                                e.kind
                                    == Kind::Occurrence {
                                        series: id,
                                        original: shown,
                                    }
                            })
                            .expect("store created occurrence");
                        self.entries.insert(occ.id, occ);
                    }
                }
                Kind::Occurrence { .. } | Kind::Appointment => {
                    if let Some(rep) = replacement {
                        let mut updated = entry;
                        updated.date = rep.date;
                        updated.title = rep.title;
                        updated.span = rep.span;
                        updated.zone = rep.zone;
                        self.entries.insert(id, updated);
                    } else {
                        self.entries.remove(&id);
                    }
                }
                _ => unreachable!(),
            }
        } else {
            // Virtual weekly occurrence edited by series ID (`id == series` and `shown != master.date`).
            let Some(master) = self.entries.get(&id).cloned() else {
                panic!("missing series");
            };
            let mut updated = master;
            let pos = updated.excluded.partition_point(|d| *d < shown);
            updated.excluded.insert(pos, shown);
            self.entries.insert(id, updated);
            if let Some(rep) = replacement {
                let occ = store
                    .day(rep.date)
                    .entries
                    .into_iter()
                    .find(|e| {
                        e.kind
                            == Kind::Occurrence {
                                series: id,
                                original: shown,
                            }
                    })
                    .expect("store created occurrence");
                self.entries.insert(occ.id, occ);
            }
        }
        self.revision += 1;
        self.reschedule();
        self.fresh_due = None;
    }

    fn set_series_reminder(&mut self, series_id: Uuid, from_date: NaiveDate, enabled: bool) {
        self.revision += 1;
        if enabled {
            match self.series.get_mut(&series_id) {
                Some(rule) => {
                    rule.from_date = rule.from_date.min(from_date);
                    rule.muted.clear();
                }
                None => {
                    self.series.insert(
                        series_id,
                        OracleSeries {
                            from_date,
                            muted: BTreeSet::new(),
                            fired_through_due: None,
                        },
                    );
                }
            }
        } else if self.series.remove(&series_id).is_some() {
            self.alarms
                .retain(|k, a| !(k.0 == series_id && a.from_series && a.received.is_none()));
        }
        self.fresh_due = None;
    }

    fn set_reminder(&mut self, slot: Slot, enabled: bool, now_real: i64) {
        let k = slot_key(slot);
        let has_alarm = self.alarms.contains_key(&k);
        let in_series = k
            .1
            .and_then(|orig| self.series.get_mut(&k.0).filter(|r| orig >= r.from_date));

        match (enabled, has_alarm, in_series) {
            (true, false, Some(rule)) => {
                let orig = k.1.unwrap();
                if !rule.muted.remove(&orig) {
                    return;
                }
            }
            (true, false, None) => {
                let row = self.resolve_row(k).unwrap();
                let (due, end) = self.trigger_for(&row).unwrap();
                self.graduate_settled(now_real);
                self.receipts.remove(&k);
                self.alarms.insert(
                    k,
                    OracleAlarm {
                        slot,
                        due,
                        end,
                        received: None,
                        snooze_until: None,
                        snooze_count: 0,
                        last_fired_due: None,
                        from_series: false,
                    },
                );
            }
            (false, had, rule_opt) => {
                let mut changed = false;
                if had {
                    self.alarms.remove(&k);
                    changed = true;
                }
                if self.receipts.remove(&k).is_some() {
                    changed = true;
                }
                if let (Some(rule), Some(orig)) = (rule_opt, k.1) {
                    if rule.muted.insert(orig) {
                        changed = true;
                    }
                }
                if !changed {
                    return;
                }
            }
            (true, true, _) => return,
        }
        self.revision += 1;
        self.fresh_due = None;
    }

    fn snooze(&mut self, slot: Slot, dur: i64, now: DateTime<Utc>) -> i64 {
        let k = slot_key(slot);
        let wake_at = now.timestamp() + dur;
        let a = self.alarms.get_mut(&k).unwrap();
        a.snooze_until = Some(wake_at);
        a.snooze_count += 1;
        if self.fresh_due.is_some_and(|(fk, _)| fk == k) {
            self.fresh_due = None;
        }
        wake_at
    }

    fn tick(&mut self, now: DateTime<Utc>) {
        let stamp = now.timestamp();
        let previous = self.last_tick.replace(stamp);
        if self.alarms.is_empty() && self.series.is_empty() {
            return;
        }

        let mut changed = false;
        let mut due_count = 0usize;
        let mut fresh: Option<(SlotKey, i64)> = None;

        if self.alarms.values().any(|a| a.is_settled(stamp)) {
            self.graduate_settled(stamp);
            changed = true;
        }

        let keys: Vec<SlotKey> = self.alarms.keys().copied().collect();
        let mut fired_any = false;
        for k in keys {
            let Some(a) = self.alarms.get_mut(&k) else {
                continue;
            };
            if a.received.is_none() && a.due <= stamp {
                a.received = Some(stamp);
                a.last_fired_due = Some(a.due);
                fired_any = true;
                changed = true;
                due_count += 1;
                if previous.is_some_and(|p| p < a.due && stamp.saturating_sub(p) <= FRESH_SECONDS)
                    && a.end > stamp
                {
                    fresh = Some((k, a.due));
                }
            } else if let Some(wake_at) = a.snooze_until {
                if a.received.is_some() && wake_at <= stamp {
                    a.snooze_until = None;
                    a.received = Some(stamp);
                    a.last_fired_due = Some(wake_at);
                    fired_any = true;
                    changed = true;
                    due_count += 1;
                    if previous
                        .is_some_and(|p| p < wake_at && stamp.saturating_sub(p) <= FRESH_SECONDS)
                        && a.end > stamp
                    {
                        fresh = Some((k, wake_at));
                    }
                }
            }
        }
        if fired_any {
            self.graduate_settled(stamp);
        }

        // Materialize due series occurrences.
        let series_ids: Vec<Uuid> = self.series.keys().copied().collect();
        let today = now.date_naive();
        let end_date = today.checked_add_days(Days::new(1)).unwrap_or(today);
        let earliest_scan = today.checked_sub_days(Days::new(52 * 7)).unwrap();
        for sid in series_ids {
            let rule = self.series.get(&sid).unwrap().clone();
            let Some(master) = self
                .entries
                .get(&sid)
                .filter(|e| e.kind == Kind::Weekly)
                .cloned()
            else {
                continue;
            };
            let mut dates = Vec::new();
            let floor = rule.from_date.max(master.date).max(earliest_scan);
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
                let mut cur = master.date.checked_add_days(Days::new(offset as u64));
                let mut steps = 0u64;
                while let Some(d) = cur {
                    if d > end_date || steps > 54 {
                        break;
                    }
                    if d >= rule.from_date && !rule.muted.contains(&d) {
                        dates.push(d);
                    }
                    cur = d.checked_add_days(Days::new(7));
                    steps += 1;
                }
            }
            for child in self.entries.values() {
                if let Kind::Occurrence { series, original } = child.kind {
                    if series == sid
                        && original >= rule.from_date
                        && !rule.muted.contains(&original)
                        && !dates.contains(&original)
                    {
                        dates.push(original);
                    }
                }
            }
            dates.sort_unstable();

            let mut cands = Vec::new();
            for orig in dates {
                let slot = Slot::for_row(&master, orig);
                let k = slot_key(slot);
                let Some(row) = self.resolve_row(k) else {
                    continue;
                };
                let Some((due, end)) = self.trigger_for(&row) else {
                    continue;
                };
                if due > stamp || rule.fired_through_due.is_some_and(|ft| due <= ft) {
                    continue;
                }
                cands.push((due, end, orig, slot, k));
            }
            cands.sort_by_key(|(due, _, orig, _, _)| (*due, *orig));

            let mut new_ft = rule.fired_through_due;
            for (due, end, _orig, slot, k) in cands {
                let present = self.alarms.contains_key(&k) || self.receipts.contains_key(&k);
                if present {
                    new_ft = Some(new_ft.map_or(due, |ft| ft.max(due)));
                    continue;
                }
                if end <= stamp {
                    self.record_receipt(OracleReceipt {
                        slot,
                        due_trig: due,
                        end_trig: end,
                        received: stamp,
                        due,
                    });
                    changed = true;
                    due_count += 1;
                    new_ft = Some(new_ft.map_or(due, |ft| ft.max(due)));
                } else {
                    if self.alarms.len() >= MAX_RECEIPTS {
                        break;
                    }
                    self.alarms.insert(
                        k,
                        OracleAlarm {
                            slot,
                            due,
                            end,
                            received: Some(stamp),
                            snooze_until: None,
                            snooze_count: 0,
                            last_fired_due: Some(due),
                            from_series: true,
                        },
                    );
                    changed = true;
                    due_count += 1;
                    if previous.is_some_and(|p| p < due && stamp.saturating_sub(p) <= FRESH_SECONDS)
                        && end > stamp
                    {
                        fresh = Some((k, due));
                    }
                    new_ft = Some(new_ft.map_or(due, |ft| ft.max(due)));
                }
            }
            if new_ft != rule.fired_through_due {
                self.series.get_mut(&sid).unwrap().fired_through_due = new_ft;
                changed = true;
            }
        }

        if changed {
            self.fresh_due = if due_count == 1 { fresh } else { None };
        }
    }

    fn expected_review(&self, stamp: i64) -> (usize, usize, Vec<(Option<Slot>, String, i64, bool, Option<i64>)>) {
        let mut upcoming = 0usize;
        let mut history = 0usize;
        let mut items = Vec::new();
        for (k, a) in &self.alarms {
            if a.received.is_none() {
                continue;
            }
            let Some(row) = self.resolve_row(*k) else {
                continue;
            };
            let snoozed_until = a.snooze_until.filter(|&w| w > stamp);
            let eff_due = a.effective_due();
            let hist = snoozed_until.is_none()
                && (a.end <= stamp || stamp.saturating_sub(eff_due) > 300);
            if hist {
                history += 1;
            } else {
                upcoming += 1;
            }
            items.push((Some(a.slot), row.title, eff_due, hist, snoozed_until));
        }
        for (k, r) in &self.receipts {
            let Some(row) = self.resolve_row(*k) else {
                continue;
            };
            let hist = r.end_trig <= stamp || stamp.saturating_sub(r.due) > 300;
            if hist {
                history += 1;
            } else {
                upcoming += 1;
            }
            items.push((Some(r.slot), row.title, r.due, hist, None));
        }
        items.sort_by_key(|(_, _, due, hist, _)| {
            (*hist, if *hist { due.saturating_neg() } else { *due })
        });
        (upcoming, history, items)
    }

    fn verify_poll(&mut self, store: &mut Store, now: i64) -> Uuid {
        let prev_lease = self.poll_lease;
        let poll = store.poll_reminders(prev_lease.map(|(id, _)| id), now);
        let prev_ok = prev_lease
            .filter(|(_, last)| (0..=FRESH_SECONDS).contains(&now.saturating_sub(*last)))
            .map(|(_, last)| last);
        let expected_fresh_due = self
            .fresh_due
            .take()
            .and_then(|(k, due)| {
                let ok = prev_ok.is_some_and(|last| last <= due)
                    && (0..=FRESH_SECONDS).contains(&now.saturating_sub(due))
                    && self.alarms.get(&k).is_some_and(|a| {
                        a.received.is_some()
                            && a.snooze_until.is_none()
                            && a.effective_due() == due
                    });
                ok.then_some((k, due))
            });
        assert_eq!(poll.fresh_due, expected_fresh_due.map(|(_, d)| d));
        if let Some((k, d)) = expected_fresh_due {
            let fresh = poll.fresh.as_ref().expect("expected fresh reminder");
            assert_eq!(slot_key(fresh.slot), k);
            assert_eq!(fresh.due, d);
            assert!(
                self.emitted_fresh.insert((k, d)),
                "REPLAY DETECTED: ({k:?}, {d}) fired fresh more than once!"
            );
        } else {
            assert!(poll.fresh.is_none());
        }

        let (exp_up, exp_hist, exp_items) = self.expected_review(now);
        assert_eq!(poll.review.upcoming, exp_up);
        assert_eq!(poll.review.history, exp_hist);
        let got_items: Vec<_> = poll
            .review
            .items
            .iter()
            .map(|i| (i.slot, i.title.clone(), i.due, i.history, i.snoozed_until))
            .collect();
        assert_eq!(got_items, exp_items);
        assert!(poll.review.history <= MAX_RECEIPTS);

        self.poll_lease = Some((poll.token, now));
        poll.token
    }

    fn reload(&mut self, store: Store, dir: &std::path::Path) -> Store {
        drop(store);
        let mut reopened = Store::open(dir).expect("reload store");
        reopened.sync_device(self.viewing_zone).unwrap();
        self.last_tick = None;
        self.poll_lease = None;
        self.fresh_due = None;
        assert_eq!(reopened.day(Utc::now().date_naive()).revision, self.revision);
        reopened
    }
}

fn make_entry(id: Uuid, date: NaiveDate, title: &str, start: u16, end: u16, kind: Kind) -> Entry {
    Entry {
        id,
        date,
        title: title.into(),
        span: Span { start, end },
        kind,
        excluded: Vec::new(),
        import_hash: None,
        invitation: None,
        zone: None,
        source: None,
    }
}

/// Fast Miri smoke test (< 15s under Miri with `-Zmiri-disable-isolation`):
/// covers store open, recurrence + appointment reminders, fresh poll, snooze,
/// reload zero-replay, dismiss/mute, receipt graduation, and corrupt snapshot
/// fail-closed rejection.
#[test]
fn miri_smoke_calendar_state_machine() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();
    let mut oracle = CalendarOracle::new();

    let base = Utc::now().date_naive() + Days::new(2);
    let appt_id = Uuid::from_u128(0x1111_2222_3333_4444_8888_9999_aaaa_bbbb);
    let appt = make_entry(appt_id, base, "Design Review", 600, 630, Kind::Appointment);
    store.add(oracle.revision, appt.clone()).unwrap();
    oracle.add(appt);

    let series_id = Uuid::from_u128(0x2222_3333_4444_5555_8888_9999_cccc_dddd);
    let weekly = make_entry(series_id, base, "Weekly Sync", 700, 730, Kind::Weekly);
    store.add(oracle.revision, weekly.clone()).unwrap();
    oracle.add(weekly);

    store
        .set_reminder(oracle.revision, appt_id, base, true)
        .unwrap();
    oracle.set_reminder(
        Slot::for_row(&oracle.entries[&appt_id], base),
        true,
        Utc::now().timestamp(),
    );
    store
        .set_series_reminder(oracle.revision, series_id, base, true)
        .unwrap();
    oracle.set_series_reminder(series_id, base, true);

    // Tick 1s before appointment due -> lease; tick at due -> fresh fire.
    let appt_due = base.and_hms_opt(10, 0, 0).unwrap().and_utc();
    let prior = appt_due - chrono::Duration::seconds(1);
    store.tick_reminders(prior).unwrap();
    oracle.tick(prior);
    oracle.verify_poll(&mut store, prior.timestamp());

    store.tick_reminders(appt_due).unwrap();
    oracle.tick(appt_due);
    oracle.verify_poll(&mut store, appt_due.timestamp());
    // Immediate re-poll must not replay.
    oracle.verify_poll(&mut store, appt_due.timestamp());

    // Snooze for 10 minutes, reload Store, verify snooze survives & zero replay before wake.
    let appt_slot = Slot::for_row(&oracle.entries[&appt_id], base);
    let wake_at = store
        .snooze_reminder(appt_slot, 600, appt_due + chrono::Duration::seconds(10))
        .unwrap();
    let exp_wake = oracle.snooze(appt_slot, 600, appt_due + chrono::Duration::seconds(10));
    assert_eq!(wake_at, exp_wake);

    store = oracle.reload(store, dir.path());

    let before_wake = DateTime::from_timestamp(wake_at - 1, 0).unwrap();
    store.tick_reminders(before_wake).unwrap();
    oracle.tick(before_wake);
    oracle.verify_poll(&mut store, before_wake.timestamp());

    let at_wake = DateTime::from_timestamp(wake_at, 0).unwrap();
    store.tick_reminders(at_wake).unwrap();
    oracle.tick(at_wake);
    oracle.verify_poll(&mut store, at_wake.timestamp());

    // Series occurrence at 11:40 fires, then dismiss/mute it.
    let ser_due = base.and_hms_opt(11, 40, 0).unwrap().and_utc();
    let ser_prior = ser_due - chrono::Duration::seconds(1);
    store.tick_reminders(ser_prior).unwrap();
    oracle.tick(ser_prior);
    oracle.verify_poll(&mut store, ser_prior.timestamp());
    store.tick_reminders(ser_due).unwrap();
    oracle.tick(ser_due);
    oracle.verify_poll(&mut store, ser_due.timestamp());

    store
        .set_reminder(oracle.revision, series_id, base, false)
        .unwrap();
    oracle.set_reminder(
        Slot::for_row(&oracle.entries[&series_id], base),
        false,
        Utc::now().timestamp(),
    );
    assert!(store.page(base, Some(CalendarView::Today)).muted_series_slots.len() == 1);

    // Advance past appointment end -> graduates to receipt, reload -> zero replay.
    let after_end = base.and_hms_opt(11, 0, 0).unwrap().and_utc() + chrono::Duration::minutes(120);
    store.tick_reminders(after_end).unwrap();
    oracle.tick(after_end);
    store = oracle.reload(store, dir.path());
    store.tick_reminders(after_end + chrono::Duration::seconds(5)).unwrap();
    oracle.tick(after_end + chrono::Duration::seconds(5));
    oracle.verify_poll(&mut store, after_end.timestamp() + 5);

    // Corrupt snapshot fail-closed check.
    drop(store);
    let path = dir.path().join("calendar.json");
    std::fs::write(&path, b"{not valid json").unwrap();
    assert!(Store::open(dir.path()).is_err());
}

#[test]
fn seeded_calendar_recurrence_reminder_persistence_and_reload_campaigns() {
    for seed in [1u64, 7, 42, 0xca1e_4da2] {
        let mut rng = XorShift64::new(seed);
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.sync_device(chrono_tz::UTC).unwrap();
        let mut oracle = CalendarOracle::new();

        let base = Utc::now().date_naive() + Days::new(3);
        let mut sim_now = base.and_hms_opt(7, 0, 0).unwrap().and_utc();

        // Seed 2 weekly series and 3 appointments.
        let mut series_ids = Vec::new();
        for i in 0..2u16 {
            let sid = rng.next_uuid();
            let d = base + Days::new(u64::from(i));
            let s = make_entry(sid, d, &format!("Series-{seed}-{i}"), 540 + i * 60, 570 + i * 60, Kind::Weekly);
            store.add(oracle.revision, s.clone()).unwrap();
            oracle.add(s);
            store.set_series_reminder(oracle.revision, sid, d, true).unwrap();
            oracle.set_series_reminder(sid, d, true);
            series_ids.push(sid);
        }

        for step in 0..140usize {
            match rng.gen_range(10) {
                0..=1 => {
                    // Add a future appointment relative to sim_now.
                    let day_off = 1 + rng.gen_range(21) as u64;
                    let d = sim_now.date_naive() + Days::new(day_off);
                    let start = (480 + rng.gen_range(12) * 30) as u16;
                    let id = rng.next_uuid();
                    let row = make_entry(
                        id,
                        d,
                        &format!("Appt-{seed}-{step}"),
                        start,
                        start + 25,
                        Kind::Appointment,
                    );
                    store.add(oracle.revision, row.clone()).unwrap();
                    oracle.add(row.clone());
                    if rng.gen_range(2) == 0 {
                        store.set_reminder(oracle.revision, id, d, true).unwrap();
                        oracle.set_reminder(
                            Slot::for_row(&row, d),
                            true,
                            Utc::now().timestamp(),
                        );
                    }
                }
                2 => {
                    // Move an upcoming weekly occurrence forward by 1-2 days.
                    let sid = series_ids[rng.gen_range(series_ids.len())];
                    let master = oracle.entries[&sid].clone();
                    let weeks_ahead = 1 + ((sim_now.date_naive() - master.date).num_days().max(0) / 7) as u64;
                    let orig = master.date + Days::new(weeks_ahead * 7);
                    if !master.excluded.contains(&orig) {
                        let moved_day = orig + Days::new(1 + (rng.gen_range(2) as u64));
                        let rep = EventEdit {
                            date: moved_day,
                            title: format!("Moved-{seed}-{step}"),
                            span: Span {
                                start: master.span.start + 15,
                                end: master.span.end + 15,
                            },
                            zone: None,
                        };
                        store
                            .change(oracle.revision, sid, orig, EditScope::ThisEvent, Some(rep.clone()))
                            .unwrap();
                        oracle.change_this_event(sid, orig, Some(rep), &store);
                    }
                }
                3..=5 => {
                    // Advance time: either land 1s before and right on the next due alarm, or step forward.
                    let next_due = oracle
                        .alarms
                        .values()
                        .filter_map(|a| {
                            if a.received.is_none() {
                                (a.due > sim_now.timestamp()).then_some(a.due)
                            } else {
                                a.snooze_until.filter(|&w| w > sim_now.timestamp())
                            }
                        })
                        .min();
                    if let Some(target_ts) = next_due.filter(|_| rng.gen_range(2) == 0) {
                        let target = DateTime::from_timestamp(target_ts, 0).unwrap();
                        let prior = target - chrono::Duration::seconds(1);
                        if prior > sim_now {
                            sim_now = prior;
                            store.tick_reminders(sim_now).unwrap();
                            oracle.tick(sim_now);
                            oracle.verify_poll(&mut store, sim_now.timestamp());
                        }
                        sim_now = target;
                    } else {
                        sim_now += chrono::Duration::minutes(20 + rng.gen_range(720) as i64);
                    }
                    store.tick_reminders(sim_now).unwrap();
                    oracle.tick(sim_now);
                    oracle.verify_poll(&mut store, sim_now.timestamp());
                    // Re-polling at the exact same instant must never replay.
                    oracle.verify_poll(&mut store, sim_now.timestamp());
                }
                6 => {
                    // Snooze an active, fired, non-ended alarm if one exists.
                    let candidate = oracle
                        .alarms
                        .values()
                        .find(|a| {
                            a.received.is_some()
                                && a.end > sim_now.timestamp()
                                && a.snooze_count < MAX_SNOOZE_COUNT
                        })
                        .map(|a| a.slot);
                    if let Some(slot) = candidate {
                        let dur = MIN_SNOOZE_SECONDS + (rng.gen_range(600) as i64);
                        let got = store.snooze_reminder(slot, dur, sim_now).unwrap();
                        let exp = oracle.snooze(slot, dur, sim_now);
                        assert_eq!(got, exp);
                        oracle.verify_poll(&mut store, sim_now.timestamp());
                    }
                }
                7 => {
                    // Dismiss/disable a fired or upcoming reminder.
                    let candidate = oracle.alarms.values().next().map(|a| a.slot);
                    if let Some(slot) = candidate {
                        if let Some(row) = oracle.resolve_row(slot_key(slot)) {
                            let shown = row.date;
                            store
                                .set_reminder(oracle.revision, row.id, shown, false)
                                .unwrap();
                            oracle.set_reminder(slot, false, Utc::now().timestamp());
                        }
                    }
                }
                8 => {
                    // Reload from disk and assert zero replay + exact review parity.
                    store = oracle.reload(store, dir.path());
                    sim_now += chrono::Duration::seconds(1);
                    store.tick_reminders(sim_now).unwrap();
                    oracle.tick(sim_now);
                    oracle.verify_poll(&mut store, sim_now.timestamp());
                }
                _ => {
                    // Toggle a weekly series reminder off and back on, or delete an appointment.
                    if let Some(appt_id) = oracle
                        .entries
                        .values()
                        .find(|e| e.kind == Kind::Appointment)
                        .map(|e| e.id)
                    {
                        let d = oracle.entries[&appt_id].date;
                        store
                            .change(oracle.revision, appt_id, d, EditScope::ThisEvent, None)
                            .unwrap();
                        oracle.change_this_event(appt_id, d, None, &store);
                    }
                }
            }
        }
        // Final reload & parity check.
        store = oracle.reload(store, dir.path());
        sim_now += chrono::Duration::seconds(2);
        store.tick_reminders(sim_now).unwrap();
        oracle.tick(sim_now);
        oracle.verify_poll(&mut store, sim_now.timestamp());
    }
}

#[test]
fn receipt_cap_256_watermark_and_undo_at_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();
    let mut oracle = CalendarOracle::new();

    let first = Utc::now().date_naive() + Days::new(2);
    // 10 weekly series * 28 weeks = 280 occurrences (> 256 receipt cap).
    let mut series = Vec::new();
    for i in 0..10u16 {
        let sid = Uuid::from_u128(0x1000_0000_0000_0000_8000_0000_0000_0001 + u128::from(i));
        let d = first + Days::new(u64::from(i % 5));
        let start = 500 + i * 20;
        let row = make_entry(sid, d, &format!("CapSeries-{i}"), start, start + 15, Kind::Weekly);
        store.add(oracle.revision, row.clone()).unwrap();
        oracle.add(row);
        store.set_series_reminder(oracle.revision, sid, d, true).unwrap();
        oracle.set_series_reminder(sid, d, true);
        series.push((sid, d, start));
    }

    // Step week by week through 28 weeks so every occurrence fires fresh and settles,
    // crossing the 256-receipt boundary cleanly with periodic reloads.
    for week in 0..28u64 {
        let mut week_events: Vec<DateTime<Utc>> = series
            .iter()
            .map(|&(_, d, start)| {
                let occ = d + Days::new(week * 7);
                occ.and_hms_opt(u32::from(start / 60), u32::from(start % 60), 0)
                    .unwrap()
                    .and_utc()
            })
            .collect();
        week_events.sort();
        week_events.dedup();
        for due in week_events {
            let prior = due - chrono::Duration::seconds(1);
            store.tick_reminders(prior).unwrap();
            oracle.tick(prior);
            oracle.verify_poll(&mut store, prior.timestamp());
            store.tick_reminders(due).unwrap();
            oracle.tick(due);
            oracle.verify_poll(&mut store, due.timestamp());
        }
        if week == 25 || week == 27 {
            store = oracle.reload(store, dir.path());
            let after_reload = (first + Days::new(week * 7 + 5))
                .and_hms_opt(23, 0, 0)
                .unwrap()
                .and_utc();
            store.tick_reminders(after_reload).unwrap();
            oracle.tick(after_reload);
            oracle.verify_poll(&mut store, after_reload.timestamp());
        }
    }

    // Confirm we evicted older receipts down to exactly 256 and never replayed evicted ones across reload.
    let settle_at = (first + Days::new(28 * 7))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    store.tick_reminders(settle_at).unwrap();
    oracle.tick(settle_at);
    let rev = store.reminder_review(settle_at.timestamp());
    assert_eq!(rev.history, MAX_RECEIPTS);
    assert_eq!(rev.upcoming, 0);
    assert_eq!(rev.items.len(), MAX_RECEIPTS);

    // Positive-control test for `Store::undo` at the 256-receipt cap:
    // 1. Add an ongoing appointment with an active fired reminder `A` on a day with no series (+5).
    let ongoing_day = first + Days::new(28 * 7 + 5);
    let a_id = Uuid::from_u128(0xaaaa_0000_0000_0000_8000_0000_0000_0001);
    let a_row = make_entry(a_id, ongoing_day, "Active A", 600, 630, Kind::Appointment);
    store.add(oracle.revision, a_row).unwrap();
    oracle.revision += 1;
    store
        .set_reminder(oracle.revision, a_id, ongoing_day, true)
        .unwrap();
    oracle.revision += 1;

    let a_due = ongoing_day.and_hms_opt(10, 0, 0).unwrap().and_utc();
    store.tick_reminders(a_due).unwrap();
    assert_eq!(store.reminder_review(a_due.timestamp()).upcoming, 1);
    assert_eq!(store.reminder_review(a_due.timestamp()).history, MAX_RECEIPTS);

    // 2. Perform an unrelated `add`, which captures `previous.receipts` (256) and `previous.reminders` ([A]).
    let b_id = Uuid::from_u128(0xbbbb_0000_0000_0000_8000_0000_0000_0002);
    let b_row = make_entry(b_id, ongoing_day, "Added B", 700, 730, Kind::Appointment);
    let undo_receipt = store.add(oracle.revision, b_row).unwrap();

    // 3. Advance past A's end so A graduates into receipts (evicting 1 old receipt to stay at 256).
    let a_ended = ongoing_day.and_hms_opt(10, 31, 0).unwrap().and_utc();
    store.tick_reminders(a_ended).unwrap();
    assert_eq!(store.reminder_review(a_ended.timestamp()).history, MAX_RECEIPTS);

    // 4. Undo the `add` of B and reload from disk: must NOT exceed 256 receipts or brick Store::open!
    store.undo(undo_receipt).unwrap();
    drop(store);
    let reopened = Store::open(dir.path()).expect("undo at 256 receipt cap must reload cleanly");
    let post_undo_rev = reopened.reminder_review(a_ended.timestamp());
    assert!(
        post_undo_rev.history <= MAX_RECEIPTS,
        "history exceeded 256 after undo: {}",
        post_undo_rev.history
    );
}

#[test]
fn corrupt_snapshot_fail_closed_and_persist_fault_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();

    let day = Utc::now().date_naive() + Days::new(2);
    let id = Uuid::from_u128(0x3333_4444_5555_6666_8888_9999_aaaa_0001);
    let row = make_entry(id, day, "Baseline", 600, 620, Kind::Appointment);
    store.add(0, row).unwrap();
    store.set_reminder(1, id, day, true).unwrap();
    let due = day.and_hms_opt(10, 0, 0).unwrap().and_utc();
    store.tick_reminders(due).unwrap();
    drop(store);

    let path = dir.path().join("calendar.json");
    let intact = std::fs::read(&path).unwrap();
    let base_doc: serde_json::Value = serde_json::from_slice(&intact).unwrap();
    let alarm0 = base_doc["reminders"][0].clone();
    let trigger0 = alarm0["trigger"].clone();

    // 1. Truncated / invalid JSON.
    std::fs::write(&path, b"{\"version\":16,").unwrap();
    assert!(Store::open(dir.path()).is_err());

    // 2. Oversized snapshot (> 1 MiB).
    let oversized = vec![b' '; (1024 * 1024) + 16];
    std::fs::write(&path, oversized).unwrap();
    assert!(Store::open(dir.path()).is_err());

    // 3. Invalid snapshot versions (0, 17).
    for bad_ver in [0u64, 17] {
        let mut d = base_doc.clone();
        d["version"] = serde_json::json!(bad_ver);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err(), "version {bad_ver} must fail");
    }

    // 4. Overlapping slot in reminders and receipts.
    {
        let mut d = base_doc.clone();
        d["version"] = serde_json::json!(16);
        d["receipts"] = serde_json::json!([{
            "slot": alarm0["slot"],
            "trigger": trigger0,
            "received": due.timestamp(),
            "due": due.timestamp()
        }]);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());
    }

    // 5. Duplicate slot in receipts, and > 256 receipts.
    {
        let mut d = base_doc.clone();
        d["version"] = serde_json::json!(16);
        d["reminders"] = serde_json::json!([]);
        d["receipts"] = serde_json::json!([
            {"slot": alarm0["slot"], "trigger": trigger0, "received": due.timestamp(), "due": due.timestamp()},
            {"slot": alarm0["slot"], "trigger": trigger0, "received": due.timestamp(), "due": due.timestamp()}
        ]);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());

        let over: Vec<_> = (0..257u128)
            .map(|i| {
                serde_json::json!({
                    "slot": {"event": Uuid::from_u128(0x9000_0000_0000_0000_8000_0000_0000_0001 + i), "original": null},
                    "trigger": trigger0,
                    "received": due.timestamp(),
                    "due": due.timestamp()
                })
            })
            .collect();
        d["receipts"] = serde_json::Value::Array(over);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());
    }

    // 6. Invalid alarm invariants: snooze_count > MAX_SNOOZE_COUNT, snooze_until without received, end <= due.
    {
        let mut d = base_doc.clone();
        d["version"] = serde_json::json!(15);
        d["reminders"][0]["snooze_count"] = serde_json::json!(MAX_SNOOZE_COUNT + 1);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());

        let mut d2 = base_doc.clone();
        d2["version"] = serde_json::json!(15);
        d2["reminders"][0]["received"] = serde_json::Value::Null;
        d2["reminders"][0]["snooze_until"] = serde_json::json!(due.timestamp() + 60);
        std::fs::write(&path, serde_json::to_vec(&d2).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());

        let mut d3 = base_doc.clone();
        d3["reminders"][0]["trigger"]["end"] = d3["reminders"][0]["trigger"]["due"].clone();
        std::fs::write(&path, serde_json::to_vec(&d3).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());
    }

    // 7. Invalid series_reminders (missing series, or unsorted muted_occurrences).
    {
        let mut d = base_doc.clone();
        d["version"] = serde_json::json!(15);
        d["series_reminders"] = serde_json::json!([{
            "series": id, // id is an Appointment, not Weekly
            "revision": 2,
            "from_date": day,
            "muted_occurrences": []
        }]);
        std::fs::write(&path, serde_json::to_vec(&d).unwrap()).unwrap();
        assert!(Store::open(dir.path()).is_err());
    }

    // 8. Restore intact snapshot, simulate failed persist (target is a dir), and verify clean recovery.
    std::fs::write(&path, &intact).unwrap();
    let mut recovered = Store::open(dir.path()).unwrap();
    recovered.sync_device(chrono_tz::UTC).unwrap();
    assert_eq!(recovered.reminder_review(due.timestamp()).upcoming, 1);

    let saved = dir.path().join("backup.json");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    let extra = make_entry(
        Uuid::from_u128(0x4444_5555_6666_7777_8888_9999_aaaa_0002),
        day,
        "Blocked",
        700,
        720,
        Kind::Appointment,
    );
    assert!(recovered.add(recovered.day(day).revision, extra).is_err());

    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();
    drop(recovered);
    let final_store = Store::open(dir.path()).unwrap();
    assert_eq!(final_store.day(day).entries.len(), 1);
    assert_eq!(final_store.reminder_review(due.timestamp()).upcoming, 1);
}
