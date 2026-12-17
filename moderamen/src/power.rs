//! Auto-posture calculation, AC/battery idle state machine, and inhibitor leases
//! (`docs/spec/power-and-sleep.md` §§2–3, Decisions D1 & D3).
//!
//! Pure, clock-injected policy core executed by `moderamend` (`_moderamen`,
//! unprivileged). Emits high-level [`PowerAction`] values that are dispatched
//! through [`crate::power_actuator::PowerActuatorSink`] (`ostiarius` + `frescod`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use atrium_devevents::AcpiEvent;

use crate::proto::{
    valid_owner, valid_persona_name, AcpiSupplyState, IdleStage, IdleTimeouts, InhibitKind,
    PostureMode, PowerStatusSnapshot, MAX_LOCK_PERSONAS,
};

pub const MAX_POWER_POLICY: u8 = 10;
pub const POSTURE_POWERSAVE: u8 = 0;
pub const POSTURE_BATTERY: u8 = 3;
pub const POSTURE_BALANCED: u8 = 5;

pub const MAX_INHIBITORS: usize = 64;
pub const MIN_INHIBIT_TTL_MS: u64 = 1_000;
pub const MAX_INHIBIT_TTL_MS: u64 = 3_600_000;
pub const MAX_INHIBIT_REASON_LEN: usize = 128;

const LOCK_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerAction {
    SetPowerPolicy(u8),
    SetEnergyCapMw(u64),
    SetBacklight(u8),
    SetDisplayBlank(bool),
    LockSession,
    SuspendSystem,
    SetLockPersonasOnSleep { owner: String, personas: Vec<String> },
}

#[derive(Debug, Clone)]
struct InhibitorEntry {
    conn_id: u64,
    kind: InhibitKind,
    expires_at: Instant,
    #[allow(dead_code)]
    reason: String,
}

fn validate_inhibit_reason(reason: &str) -> Result<(), &'static str> {
    if reason.is_empty() || reason.len() > MAX_INHIBIT_REASON_LEN {
        return Err("inhibitor reason length out of bounds");
    }
    if reason.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("inhibitor reason contains control characters");
    }
    Ok(())
}

/// Deterministic coordinator for system power posture, idle pipeline, and inhibitors.
#[derive(Debug)]
pub struct PowerCoordinator {
    posture_mode: PostureMode,
    timeouts: IdleTimeouts,
    supply: AcpiSupplyState,
    stage: IdleStage,
    last_activity: Instant,
    locked_since: Option<Instant>,
    lock_requested_at: Option<Instant>,
    was_locked: bool,
    last_applied_posture: Option<u8>,
    game_mode_active: bool,
    next_inhibit_id: u64,
    inhibitors: BTreeMap<u64, InhibitorEntry>,
    lock_personas_on_sleep: BTreeMap<String, BTreeSet<String>>,
}

impl PowerCoordinator {
    pub fn new(now: Instant, timeouts: IdleTimeouts, supply: AcpiSupplyState) -> Self {
        Self {
            posture_mode: PostureMode::Auto,
            timeouts,
            supply,
            stage: IdleStage::Active,
            last_activity: now,
            locked_since: None,
            lock_requested_at: None,
            was_locked: false,
            last_applied_posture: None,
            game_mode_active: false,
            next_inhibit_id: 1,
            inhibitors: BTreeMap::new(),
            lock_personas_on_sleep: BTreeMap::new(),
        }
    }

    pub fn stage(&self) -> IdleStage {
        self.stage
    }

    pub fn supply(&self) -> &AcpiSupplyState {
        &self.supply
    }

    pub fn compute_baseline_posture(&self) -> u8 {
        if self.supply.thermal_critical {
            return POSTURE_POWERSAVE;
        }
        match self.posture_mode {
            PostureMode::Manual { level } => level.min(MAX_POWER_POLICY),
            PostureMode::Auto => {
                if self.supply.on_ac {
                    POSTURE_BALANCED
                } else if self
                    .supply
                    .battery_percent
                    .is_some_and(|p| p <= self.timeouts.low_battery_threshold)
                {
                    POSTURE_POWERSAVE
                } else {
                    POSTURE_BATTERY
                }
            }
        }
    }

    fn sync_posture(&mut self, actions: &mut Vec<PowerAction>) {
        let p = self.compute_baseline_posture();
        if self.last_applied_posture != Some(p) {
            self.last_applied_posture = Some(p);
            actions.push(PowerAction::SetPowerPolicy(p));
        }
    }

    pub fn prune_expired(&mut self, now: Instant) -> usize {
        let before = self.inhibitors.len();
        self.inhibitors.retain(|_, entry| entry.expires_at > now);
        before.saturating_sub(self.inhibitors.len())
    }

    pub fn acquire_inhibit(
        &mut self,
        conn_id: u64,
        kind: InhibitKind,
        ttl_ms: u64,
        reason: &str,
        now: Instant,
    ) -> Result<(u64, u64), &'static str> {
        self.prune_expired(now);
        validate_inhibit_reason(reason)?;
        if self.inhibitors.len() >= MAX_INHIBITORS {
            return Err("too many active power inhibitors");
        }
        let clamped_ms = ttl_ms.clamp(MIN_INHIBIT_TTL_MS, MAX_INHIBIT_TTL_MS);
        let id = self.next_inhibit_id;
        self.next_inhibit_id = self.next_inhibit_id.saturating_add(1);
        self.inhibitors.insert(
            id,
            InhibitorEntry {
                conn_id,
                kind,
                expires_at: now + Duration::from_millis(clamped_ms),
                reason: reason.to_string(),
            },
        );
        Ok((id, clamped_ms))
    }

    pub fn release_inhibit(&mut self, conn_id: u64, inhibit_id: u64) -> bool {
        if let Some(entry) = self.inhibitors.get(&inhibit_id) {
            if entry.conn_id == conn_id {
                self.inhibitors.remove(&inhibit_id);
                return true;
            }
        }
        false
    }

    pub fn on_peer_disconnect(&mut self, conn_id: u64) -> usize {
        let before = self.inhibitors.len();
        self.inhibitors.retain(|_, e| e.conn_id != conn_id);
        before.saturating_sub(self.inhibitors.len())
    }

    pub fn is_blank_inhibited(&self, now: Instant) -> bool {
        self.game_mode_active
            || self
                .inhibitors
                .values()
                .any(|e| e.expires_at > now && e.kind == InhibitKind::DisplayBlank)
    }

    pub fn is_sleep_inhibited(&self, now: Instant) -> bool {
        self.game_mode_active
            || self.inhibitors.values().any(|e| {
                e.expires_at > now
                    && matches!(e.kind, InhibitKind::DisplayBlank | InhibitKind::SystemSleep)
            })
    }

    pub fn set_game_mode_active(&mut self, active: bool) {
        self.game_mode_active = active;
    }

    pub fn set_posture_mode(&mut self, mode: PostureMode) -> Result<Vec<PowerAction>, &'static str> {
        if let PostureMode::Manual { level } = mode {
            if level > MAX_POWER_POLICY {
                return Err("manual posture level must be 0..=10");
            }
        }
        self.posture_mode = mode;
        let mut actions = Vec::new();
        self.sync_posture(&mut actions);
        Ok(actions)
    }

    pub fn set_timeouts(&mut self, timeouts: IdleTimeouts) -> Result<(), &'static str> {
        timeouts.validate()?;
        self.timeouts = timeouts;
        Ok(())
    }

    pub fn set_persona_lock_on_sleep(
        &mut self,
        owner: &str,
        persona: &str,
        lock: bool,
    ) -> Result<Vec<PowerAction>, &'static str> {
        if !valid_owner(owner) {
            return Err("invalid session owner");
        }
        if !valid_persona_name(persona) {
            return Err("invalid named persona");
        }
        if lock {
            let set = self.lock_personas_on_sleep.entry(owner.to_string()).or_default();
            if !set.contains(persona) && set.len() >= MAX_LOCK_PERSONAS {
                return Err("too many sleep-locked personas");
            }
            set.insert(persona.to_string());
        } else if let Some(set) = self.lock_personas_on_sleep.get_mut(owner) {
            set.remove(persona);
            if set.is_empty() {
                self.lock_personas_on_sleep.remove(owner);
            }
        }
        let personas = self.lock_personas_for(Some(owner));
        Ok(vec![PowerAction::SetLockPersonasOnSleep {
            owner: owner.to_string(),
            personas,
        }])
    }

    pub fn lock_personas_for(&self, owner: Option<&str>) -> Vec<String> {
        owner
            .and_then(|o| self.lock_personas_on_sleep.get(o))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_external_displays(
        &mut self,
        count: u32,
        now: Instant,
        seat_locked: bool,
    ) -> Vec<PowerAction> {
        self.supply.external_displays = count;
        self.tick(now, seat_locked)
    }

    pub fn update_supply(
        &mut self,
        mut supply: AcpiSupplyState,
        now: Instant,
        seat_locked: bool,
    ) -> Vec<PowerAction> {
        // Preserve `external_displays` if caller passed a hardware-only probe default when unknown,
        // or accept full snapshot directly. Callers that know external_displays pass it here.
        if supply.external_displays == 0 {
            supply.external_displays = self.supply.external_displays;
        }
        self.supply = supply;
        self.tick(now, seat_locked)
    }

    pub fn on_acpi_event(
        &mut self,
        ev: &AcpiEvent,
        now: Instant,
        seat_locked: bool,
    ) -> Vec<PowerAction> {
        let mut actions = Vec::new();
        match ev {
            AcpiEvent::AcAdapter { on_ac } => {
                self.supply.on_ac = *on_ac;
                self.sync_posture(&mut actions);
            }
            AcpiEvent::Thermal { critical, .. } => {
                self.supply.thermal_critical = *critical;
                self.sync_posture(&mut actions);
            }
            AcpiEvent::Lid { open: false } => {
                self.supply.lid_open = false;
                if self.supply.external_displays == 0 {
                    if !seat_locked {
                        actions.push(PowerAction::LockSession);
                        self.lock_requested_at = Some(now);
                    }
                    self.stage = IdleStage::DisplayOff;
                    actions.push(PowerAction::SetDisplayBlank(true));
                    actions.push(PowerAction::SetBacklight(0));
                    if !self.is_sleep_inhibited(now) {
                        self.stage = IdleStage::Suspended;
                        actions.push(PowerAction::SuspendSystem);
                    }
                }
            }
            AcpiEvent::Lid { open: true } => {
                self.supply.lid_open = true;
                self.last_activity = now;
                self.lock_requested_at = None;
                if matches!(self.stage, IdleStage::DisplayOff | IdleStage::Suspended | IdleStage::Dimmed) {
                    if matches!(self.stage, IdleStage::DisplayOff | IdleStage::Suspended) {
                        actions.push(PowerAction::SetDisplayBlank(false));
                    }
                    actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
                }
                if seat_locked {
                    self.stage = IdleStage::Locked;
                    self.locked_since = Some(now);
                } else {
                    self.stage = IdleStage::Active;
                    self.locked_since = None;
                }
            }
            AcpiEvent::SleepButton => {
                if !seat_locked {
                    actions.push(PowerAction::LockSession);
                    self.lock_requested_at = Some(now);
                }
                self.stage = IdleStage::Suspended;
                actions.push(PowerAction::SuspendSystem);
            }
            AcpiEvent::Resume { .. } => {
                self.last_activity = now;
                self.lock_requested_at = None;
                actions.push(PowerAction::SetDisplayBlank(false));
                actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
                // Force re-applying scheduler posture across S3/S0ix resume.
                self.last_applied_posture = None;
                self.sync_posture(&mut actions);
                if seat_locked {
                    self.stage = IdleStage::Locked;
                    self.locked_since = Some(now);
                } else {
                    self.stage = IdleStage::Active;
                    self.locked_since = None;
                }
            }
            AcpiEvent::Battery { .. }
            | AcpiEvent::PowerButton
            | AcpiEvent::Suspend { .. } => {}
        }
        actions.extend(self.tick(now, seat_locked));
        actions
    }

    pub fn note_user_activity(&mut self, now: Instant, seat_locked: bool) -> Vec<PowerAction> {
        let mut actions = Vec::new();
        self.last_activity = now;
        self.lock_requested_at = None;
        if seat_locked {
            if matches!(self.stage, IdleStage::DisplayOff | IdleStage::Suspended) {
                actions.push(PowerAction::SetDisplayBlank(false));
                actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
                self.stage = IdleStage::Locked;
                self.locked_since = Some(now);
            }
        } else if matches!(
            self.stage,
            IdleStage::Dimmed | IdleStage::DisplayOff | IdleStage::Suspended
        ) {
            if matches!(self.stage, IdleStage::DisplayOff | IdleStage::Suspended) {
                actions.push(PowerAction::SetDisplayBlank(false));
            }
            actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
            self.stage = IdleStage::Active;
        }
        actions
    }

    /// Incorporate compositor `QueryIdleMs` (`idle_ms` since last `tactus` input).
    pub fn sync_external_idle_ms(
        &mut self,
        idle_ms: u64,
        now: Instant,
        seat_locked: bool,
    ) -> Vec<PowerAction> {
        let reported_last = now
            .checked_sub(Duration::from_millis(idle_ms))
            .unwrap_or(now);
        if reported_last > self.last_activity {
            let actions = self.note_user_activity(now, seat_locked);
            // Preserve the exact `reported_last` timestamp for accurate remaining countdown.
            self.last_activity = reported_last;
            actions
        } else {
            Vec::new()
        }
    }

    /// Whether an imminent dim/lock deadline warrants querying `frescod` once for `QueryIdleMs`.
    pub fn needs_idle_sync(&self, now: Instant, seat_locked: bool) -> bool {
        if seat_locked || self.is_blank_inhibited(now) {
            return false;
        }
        let (dim_secs, lock_secs) = self.active_dim_lock_secs();
        let idle = now.saturating_duration_since(self.last_activity);
        let dim_due = self.stage == IdleStage::Active
            && dim_secs > 0
            && idle >= Duration::from_secs(dim_secs);
        let lock_due = lock_secs > 0 && idle >= Duration::from_secs(lock_secs);
        dim_due || lock_due
    }

    fn active_dim_lock_secs(&self) -> (u64, u64) {
        if self.supply.on_ac {
            (self.timeouts.ac_dim_secs, self.timeouts.ac_lock_secs)
        } else {
            (self.timeouts.bat_dim_secs, self.timeouts.bat_lock_secs)
        }
    }

    fn lock_display_off_secs(&self) -> u64 {
        if self.supply.on_ac {
            self.timeouts.ac_lock_display_off_secs
        } else {
            self.timeouts.bat_lock_display_off_secs
        }
    }

    fn suspend_secs(&self) -> u64 {
        if self.supply.on_ac {
            self.timeouts.ac_suspend_secs
        } else {
            self.timeouts.bat_suspend_secs
        }
    }

    pub fn tick(&mut self, now: Instant, seat_locked: bool) -> Vec<PowerAction> {
        let mut actions = Vec::new();
        self.prune_expired(now);
        self.sync_posture(&mut actions);

        if !self.was_locked && seat_locked {
            self.was_locked = true;
            self.lock_requested_at = None;
            self.locked_since.get_or_insert(now);
            if matches!(self.stage, IdleStage::Active | IdleStage::Dimmed) {
                self.stage = IdleStage::Locked;
            }
        } else if self.was_locked && !seat_locked {
            self.was_locked = false;
            self.lock_requested_at = None;
            self.locked_since = None;
            self.last_activity = now;
            if matches!(self.stage, IdleStage::DisplayOff | IdleStage::Suspended) {
                actions.push(PowerAction::SetDisplayBlank(false));
                actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
            } else if self.stage == IdleStage::Dimmed {
                actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
            }
            self.stage = IdleStage::Active;
        }

        if seat_locked {
            let off_secs = self.lock_display_off_secs();
            if self.stage == IdleStage::Locked && off_secs > 0 {
                let since = self.locked_since.unwrap_or(now);
                if now.saturating_duration_since(since) >= Duration::from_secs(off_secs) {
                    self.stage = IdleStage::DisplayOff;
                    actions.push(PowerAction::SetDisplayBlank(true));
                    actions.push(PowerAction::SetBacklight(0));
                }
            }
            let susp_secs = self.suspend_secs();
            if self.stage == IdleStage::DisplayOff
                && susp_secs > 0
                && !self.is_sleep_inhibited(now)
                && now.saturating_duration_since(self.last_activity)
                    >= Duration::from_secs(susp_secs)
            {
                self.stage = IdleStage::Suspended;
                actions.push(PowerAction::SuspendSystem);
            }
        } else if self.is_blank_inhibited(now) {
            self.lock_requested_at = None;
            if self.stage == IdleStage::Dimmed {
                actions.push(PowerAction::SetBacklight(self.timeouts.normal_backlight_percent));
                self.stage = IdleStage::Active;
            }
        } else {
            let (dim_secs, lock_secs) = self.active_dim_lock_secs();
            let idle = now.saturating_duration_since(self.last_activity);
            if lock_secs > 0 && idle >= Duration::from_secs(lock_secs) {
                let should_req = self
                    .lock_requested_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= LOCK_RETRY_COOLDOWN);
                if should_req {
                    actions.push(PowerAction::LockSession);
                    self.lock_requested_at = Some(now);
                }
            } else if self.stage == IdleStage::Active
                && dim_secs > 0
                && idle >= Duration::from_secs(dim_secs)
            {
                self.stage = IdleStage::Dimmed;
                actions.push(PowerAction::SetBacklight(self.timeouts.dim_backlight_percent));
            }
        }

        actions
    }

    pub fn next_deadline(&self, now: Instant, seat_locked: bool) -> Option<Instant> {
        let mut min_dl = self.inhibitors.values().map(|e| e.expires_at).min();
        let mut consider = |dl: Instant| {
            min_dl = Some(min_dl.map_or(dl, |cur| cur.min(dl)));
        };

        if seat_locked {
            match self.stage {
                IdleStage::Locked => {
                    let off_secs = self.lock_display_off_secs();
                    if off_secs > 0 {
                        let since = self.locked_since.unwrap_or(now);
                        consider(since + Duration::from_secs(off_secs));
                    }
                }
                IdleStage::DisplayOff => {
                    let susp_secs = self.suspend_secs();
                    if susp_secs > 0 && !self.is_sleep_inhibited(now) {
                        consider((self.last_activity + Duration::from_secs(susp_secs)).max(now));
                    }
                }
                IdleStage::Active | IdleStage::Dimmed | IdleStage::Suspended => {}
            }
        } else if !self.is_blank_inhibited(now) {
            let (dim_secs, lock_secs) = self.active_dim_lock_secs();
            if self.stage == IdleStage::Active && dim_secs > 0 {
                consider(self.last_activity + Duration::from_secs(dim_secs));
            }
            if lock_secs > 0 {
                let target = self.last_activity + Duration::from_secs(lock_secs);
                if let Some(req_at) = self.lock_requested_at {
                    consider(target.max(req_at + LOCK_RETRY_COOLDOWN));
                } else {
                    consider(target);
                }
            }
        }

        min_dl
    }

    pub fn status_snapshot(&self, now: Instant) -> PowerStatusSnapshot {
        self.status_snapshot_for(now, None)
    }

    pub fn status_snapshot_for(&self, now: Instant, owner: Option<&str>) -> PowerStatusSnapshot {
        PowerStatusSnapshot {
            posture_mode: self.posture_mode,
            baseline_posture: self.compute_baseline_posture(),
            stage: self.stage,
            on_ac: self.supply.on_ac,
            battery_percent: self.supply.battery_percent,
            battery_charging: self.supply.battery_charging,
            lid_open: self.supply.lid_open,
            external_displays: self.supply.external_displays,
            thermal_critical: self.supply.thermal_critical,
            blank_inhibited: self.is_blank_inhibited(now),
            sleep_inhibited: self.is_sleep_inhibited(now),
            active_inhibitors: self
                .inhibitors
                .values()
                .filter(|e| e.expires_at > now)
                .count(),
            timeouts: self.timeouts,
            lock_personas_on_sleep: self.lock_personas_for(owner),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coord(t0: Instant) -> PowerCoordinator {
        PowerCoordinator::new(t0, IdleTimeouts::default(), AcpiSupplyState::default())
    }

    #[test]
    fn auto_posture_tracks_ac_battery_low_battery_and_thermal_critical() {
        let t0 = Instant::now();
        let mut c = coord(t0);
        assert_eq!(c.compute_baseline_posture(), POSTURE_BALANCED);
        assert_eq!(
            c.tick(t0, false),
            vec![PowerAction::SetPowerPolicy(POSTURE_BALANCED)]
        );
        // Repeated tick with no change emits nothing.
        assert!(c.tick(t0 + Duration::from_secs(1), false).is_empty());

        // Unplug AC at 60% battery -> POSTURE_BATTERY (3).
        let acts = c.update_supply(
            AcpiSupplyState {
                on_ac: false,
                battery_percent: Some(60),
                ..AcpiSupplyState::default()
            },
            t0 + Duration::from_secs(2),
            false,
        );
        assert_eq!(acts, vec![PowerAction::SetPowerPolicy(POSTURE_BATTERY)]);

        // Drop to <= 20% -> POSTURE_POWERSAVE (0).
        let acts = c.update_supply(
            AcpiSupplyState {
                on_ac: false,
                battery_percent: Some(20),
                ..AcpiSupplyState::default()
            },
            t0 + Duration::from_secs(3),
            false,
        );
        assert_eq!(acts, vec![PowerAction::SetPowerPolicy(POSTURE_POWERSAVE)]);

        // Manual override to performance (10) holds until thermal_critical hits.
        let acts = c.set_posture_mode(PostureMode::Manual { level: 10 }).unwrap();
        assert_eq!(acts, vec![PowerAction::SetPowerPolicy(10)]);
        assert!(c.set_posture_mode(PostureMode::Manual { level: 11 }).is_err());

        let acts = c.on_acpi_event(
            &AcpiEvent::Thermal {
                zone: "\\_TZ_.TZ00".into(),
                notify: 0xcc,
                critical: true,
            },
            t0 + Duration::from_secs(4),
            false,
        );
        assert_eq!(acts, vec![PowerAction::SetPowerPolicy(POSTURE_POWERSAVE)]);
    }

    #[test]
    fn idle_pipeline_enforces_d3_15s_battery_and_30s_ac_lock_grace() {
        let t0 = Instant::now();
        let mut c = coord(t0);
        // Apply initial posture on AC.
        assert_eq!(c.tick(t0, false), vec![PowerAction::SetPowerPolicy(5)]);

        // AC: dim at 300s, lock at 600s, display_off 30s after lock, never auto-suspend on AC.
        assert_eq!(c.next_deadline(t0, false), Some(t0 + Duration::from_secs(300)));
        assert!(c.tick(t0 + Duration::from_secs(299), false).is_empty());
        assert_eq!(
            c.tick(t0 + Duration::from_secs(300), false),
            vec![PowerAction::SetBacklight(20)]
        );
        assert_eq!(c.stage(), IdleStage::Dimmed);

        assert_eq!(
            c.tick(t0 + Duration::from_secs(600), false),
            vec![PowerAction::LockSession]
        );
        // Seat becomes locked at t = 601s.
        let t_lock = t0 + Duration::from_secs(601);
        assert!(c.tick(t_lock, true).is_empty());
        assert_eq!(c.stage(), IdleStage::Locked);
        assert_eq!(c.next_deadline(t_lock, true), Some(t_lock + Duration::from_secs(30)));
        assert!(c.tick(t_lock + Duration::from_secs(29), true).is_empty());
        assert_eq!(
            c.tick(t_lock + Duration::from_secs(30), true),
            vec![PowerAction::SetDisplayBlank(true), PowerAction::SetBacklight(0)]
        );
        assert_eq!(c.stage(), IdleStage::DisplayOff);
        // AC suspend is disabled by default -> no deadline when DisplayOff on AC.
        assert_eq!(c.next_deadline(t_lock + Duration::from_secs(30), true), None);

        // Input while locked + DisplayOff repaints lock screen & restarts 30s grace.
        let t_wake = t_lock + Duration::from_secs(40);
        assert_eq!(
            c.note_user_activity(t_wake, true),
            vec![PowerAction::SetDisplayBlank(false), PowerAction::SetBacklight(80)]
        );
        assert_eq!(c.stage(), IdleStage::Locked);
        assert_eq!(c.next_deadline(t_wake, true), Some(t_wake + Duration::from_secs(30)));

        // Switch to battery -> D3 lock-to-off grace drops to 15s and suspend at 600s.
        let acts = c.on_acpi_event(&AcpiEvent::AcAdapter { on_ac: false }, t_wake, true);
        assert_eq!(acts, vec![PowerAction::SetPowerPolicy(3)]);
        assert_eq!(c.next_deadline(t_wake, true), Some(t_wake + Duration::from_secs(15)));
        assert_eq!(
            c.tick(t_wake + Duration::from_secs(15), true),
            vec![PowerAction::SetDisplayBlank(true), PowerAction::SetBacklight(0)]
        );
        assert_eq!(
            c.tick(t_wake + Duration::from_secs(600), true),
            vec![PowerAction::SuspendSystem]
        );
        assert_eq!(c.stage(), IdleStage::Suspended);
    }

    #[test]
    fn lid_close_blanks_and_suspends_unless_clamshell_or_sleep_inhibited() {
        let t0 = Instant::now();
        let mut c = coord(t0);
        let _ = c.tick(t0, false);

        // Clamshell mode with external monitor ignores lid close.
        let _ = c.set_external_displays(1, t0, false);
        assert!(c
            .on_acpi_event(&AcpiEvent::Lid { open: false }, t0 + Duration::from_secs(1), false)
            .is_empty());
        assert_eq!(c.stage(), IdleStage::Active);

        // No external display + SystemSleep inhibitor -> locks and blanks immediately, skips suspend.
        let _ = c.set_external_displays(0, t0 + Duration::from_secs(2), false);
        let (inh_id, _) = c
            .acquire_inhibit(7, InhibitKind::SystemSleep, 60_000, "opifex upgrade", t0 + Duration::from_secs(2))
            .unwrap();
        let acts = c.on_acpi_event(
            &AcpiEvent::Lid { open: false },
            t0 + Duration::from_secs(3),
            false,
        );
        assert_eq!(
            acts,
            vec![
                PowerAction::LockSession,
                PowerAction::SetDisplayBlank(true),
                PowerAction::SetBacklight(0),
            ]
        );
        assert_eq!(c.stage(), IdleStage::DisplayOff);

        // Release inhibitor, open lid -> wakes back up on lock screen.
        assert!(c.release_inhibit(7, inh_id));
        let acts = c.on_acpi_event(
            &AcpiEvent::Lid { open: true },
            t0 + Duration::from_secs(4),
            true,
        );
        assert_eq!(
            acts,
            vec![PowerAction::SetDisplayBlank(false), PowerAction::SetBacklight(80)]
        );
        assert_eq!(c.stage(), IdleStage::Locked);

        // Without sleep inhibitor, lid close locks, blanks, and suspends.
        let acts = c.on_acpi_event(
            &AcpiEvent::Lid { open: false },
            t0 + Duration::from_secs(5),
            true,
        );
        assert_eq!(
            acts,
            vec![
                PowerAction::SetDisplayBlank(true),
                PowerAction::SetBacklight(0),
                PowerAction::SuspendSystem,
            ]
        );
        assert_eq!(c.stage(), IdleStage::Suspended);
    }

    #[test]
    fn inhibitors_are_peer_scoped_ttl_bounded_and_restore_dim_state() {
        let t0 = Instant::now();
        let mut c = coord(t0);
        let _ = c.tick(t0, false);

        // Dim after 300s.
        assert_eq!(
            c.tick(t0 + Duration::from_secs(300), false),
            vec![PowerAction::SetBacklight(20)]
        );
        assert_eq!(c.stage(), IdleStage::Dimmed);

        // DisplayBlank inhibitor restores brightness on tick and blocks lock at 600s.
        c.acquire_inhibit(11, InhibitKind::DisplayBlank, 400_000, "video", t0 + Duration::from_secs(305))
            .unwrap();
        assert_eq!(
            c.tick(t0 + Duration::from_secs(305), false),
            vec![PowerAction::SetBacklight(80)]
        );
        assert_eq!(c.stage(), IdleStage::Active);
        assert!(c.tick(t0 + Duration::from_secs(600), false).is_empty());

        // Peer disconnect drops the inhibitor cleanly.
        assert_eq!(c.on_peer_disconnect(11), 1);
        assert_eq!(
            c.tick(t0 + Duration::from_secs(600), false),
            vec![PowerAction::LockSession]
        );
    }

    #[test]
    fn per_persona_sleep_lock_validates_bounds_and_isolates_owners() {
        let t0 = Instant::now();
        let mut c = coord(t0);
        for bad in ["personal", "portal", "Work", "1work", "../x", ""] {
            assert!(c.set_persona_lock_on_sleep("alice", bad, true).is_err());
        }
        assert!(c.set_persona_lock_on_sleep("../bad", "work", true).is_err());

        let acts = c.set_persona_lock_on_sleep("alice", "work", true).unwrap();
        assert_eq!(
            acts,
            vec![PowerAction::SetLockPersonasOnSleep {
                owner: "alice".into(),
                personas: vec!["work".into()],
            }]
        );
        c.set_persona_lock_on_sleep("alice", "finance", true).unwrap();
        c.set_persona_lock_on_sleep("bob", "school", true).unwrap();
        assert_eq!(
            c.status_snapshot_for(t0, Some("alice")).lock_personas_on_sleep,
            vec!["finance".to_string(), "work".to_string()]
        );
        assert_eq!(
            c.status_snapshot_for(t0, Some("bob")).lock_personas_on_sleep,
            vec!["school".to_string()]
        );

        for i in 0..6 {
            c.set_persona_lock_on_sleep("alice", &format!("p{i}"), true).unwrap();
        }
        assert_eq!(c.lock_personas_for(Some("alice")).len(), MAX_LOCK_PERSONAS);
        assert!(c.set_persona_lock_on_sleep("alice", "ninth", true).is_err());

        let acts = c.set_persona_lock_on_sleep("alice", "work", false).unwrap();
        assert_eq!(acts.len(), 1);
        assert!(!c.lock_personas_for(Some("alice")).contains(&"work".to_string()));
        assert_eq!(c.lock_personas_for(Some("bob")), vec!["school".to_string()]);
    }
}
