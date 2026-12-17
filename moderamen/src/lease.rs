//! Focus Lease state machine (`docs/spec/game-mode.md` §§2.3, 11).
//!
//! Pure, clock-injected state machine enforcing:
//! - `2–3 s` `forum-wm` heartbeat timeout (live-hang / `SIGSTOP` safety)
//! - `2–3 s` transient focus-loss debounce
//! - Immediate revocation on `EOF`, explicit `Revoke`, or `ACTIVE_SESSION` lock/switch
//! - Periodic `5–10 s` downstream TTL refresh cadence

use std::time::{Duration, Instant};

use portcullis_peer::AppRegistry;

use crate::auth::WmPeer;
use crate::identity::{resolve_focus_lease, ResolveError, SystemSnapshot};
use crate::proto::{
    validate_wm_request, FocusLease, StatusSnapshot, Tier2NotificationAllow, WmLeaseRequest,
    DEFAULT_DOWNSTREAM_REFRESH_MS, DEFAULT_DOWNSTREAM_TTL_MS, DEFAULT_FOCUS_DEBOUNCE_MS,
    DEFAULT_WM_HEARTBEAT_TIMEOUT_MS,
};
use crate::seat::SeatState;

/// Clamp downstream TTL duration in milliseconds to the spec-mandated `[5_000, 10_000]` window.
pub fn clamp_downstream_ttl_ms(ttl: Duration) -> u64 {
    u64::try_from(ttl.as_millis())
        .unwrap_or(10_000)
        .clamp(5_000, 10_000)
}

/// Configuration for `LeaseCoordinator` timers and multi-user throttling policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseConfig {
    pub heartbeat_timeout: Duration,
    pub focus_debounce: Duration,
    pub downstream_ttl: Duration,
    pub downstream_refresh: Duration,
    pub throttle_other_users: bool,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            heartbeat_timeout: Duration::from_millis(DEFAULT_WM_HEARTBEAT_TIMEOUT_MS),
            focus_debounce: Duration::from_millis(DEFAULT_FOCUS_DEBOUNCE_MS),
            downstream_ttl: Duration::from_millis(DEFAULT_DOWNSTREAM_TTL_MS),
            downstream_refresh: Duration::from_millis(DEFAULT_DOWNSTREAM_REFRESH_MS),
            throttle_other_users: false,
        }
    }
}

/// Active lease tracked by `LeaseCoordinator`.
#[derive(Debug, Clone)]
pub struct ActiveLease {
    pub lease: FocusLease,
    pub peer_id: u64,
    pub last_heartbeat: Instant,
    pub last_downstream_refresh: Instant,
    pub focus_lost_since: Option<Instant>,
}

/// Why an active lease was revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    ExplicitRevoke,
    PeerDisconnected,
    HeartbeatTimeout,
    FocusLostDebounceExpired,
    SeatLockedOrChanged,
    Superseded,
}

/// Result of a successful `acquire` transition.
#[derive(Debug, Clone)]
pub struct AcquireOutcome {
    pub lease: FocusLease,
    pub superseded: Option<FocusLease>,
}

/// Result of `LeaseCoordinator::tick`.
#[derive(Debug, Clone, Default)]
pub struct TickOutcome {
    pub revoked: Option<(FocusLease, RevokeReason)>,
    pub refresh_due: Option<FocusLease>,
}

/// Deterministic coordinator for the single active Focus Lease.
#[derive(Debug)]
pub struct LeaseCoordinator {
    config: LeaseConfig,
    active: Option<ActiveLease>,
}

impl LeaseCoordinator {
    /// Construct a new coordinator with `config`.
    pub fn new(config: LeaseConfig) -> Self {
        Self {
            config,
            active: None,
        }
    }

    /// Borrow the active lease, if any.
    pub fn active(&self) -> Option<&ActiveLease> {
        self.active.as_ref()
    }

    /// Earliest instant at which an active lease timer (heartbeat timeout,
    /// focus-loss debounce, or downstream TTL refresh) is next due.
    pub fn next_deadline(&self) -> Option<Instant> {
        let a = self.active.as_ref()?;
        let hb = a.last_heartbeat + self.config.heartbeat_timeout;
        let rf = a.last_downstream_refresh + self.config.downstream_refresh;
        let mut min_dl = hb.min(rf);
        if let Some(lost) = a.focus_lost_since {
            min_dl = min_dl.min(lost + self.config.focus_debounce);
        }
        Some(min_dl)
    }

    /// Update the active lease's Curia notification & shaping settings so
    /// periodic `tick()` refreshes carry the same policy.
    pub fn set_active_user_config(
        &mut self,
        tier2_allow: Vec<Tier2NotificationAllow>,
        background_io_shaping: bool,
        background_net_shaping: bool,
    ) {
        if let Some(active) = self.active.as_mut() {
            active.lease.tier2_allow = tier2_allow;
            active.lease.background_io_shaping = background_io_shaping;
            active.lease.background_net_shaping = background_net_shaping;
        }
    }

    /// Current read-only `StatusSnapshot`.
    pub fn status_snapshot(&self) -> StatusSnapshot {
        match &self.active {
            Some(a) => StatusSnapshot::from_lease(&a.lease),
            None => StatusSnapshot::inactive(),
        }
    }

    /// Attempt to acquire (or replace) the active Focus Lease.
    ///
    /// If the seat is locked or belongs to another user, any currently active
    /// lease is revoked fail-closed and an error is returned.
    #[allow(clippy::too_many_arguments)]
    pub fn acquire(
        &mut self,
        now: Instant,
        peer_id: u64,
        peer: &WmPeer,
        req: &WmLeaseRequest,
        snapshot: &SystemSnapshot,
        choragus_uids: &[u32],
        curia_companions: &[u32],
        registry: &AppRegistry,
        seat_state: SeatState,
    ) -> Result<AcquireOutcome, (String, Option<FocusLease>)> {
        if !seat_state.is_unlocked() {
            let dropped = self.active.take().map(|a| a.lease);
            return Err(("active seat locked or changed".into(), dropped));
        }

        if let Err(msg) = validate_wm_request(req) {
            return Err((msg.into(), None));
        }

        let mut lease = match resolve_focus_lease(
            peer,
            req,
            snapshot,
            choragus_uids,
            curia_companions,
            registry,
            self.config.throttle_other_users,
        ) {
            Ok(l) => l,
            Err(e) => return Err((resolve_err_msg(&e), None)),
        };

        lease.ttl_ms = clamp_downstream_ttl_ms(self.config.downstream_ttl);

        let superseded = self.active.take().map(|a| a.lease);
        self.active = Some(ActiveLease {
            lease: lease.clone(),
            peer_id,
            last_heartbeat: now,
            last_downstream_refresh: now,
            focus_lost_since: None,
        });

        Ok(AcquireOutcome { lease, superseded })
    }

    fn active_for_peer_unlocked(
        &mut self,
        peer_id: u64,
        lease_id: u64,
        seat_state: SeatState,
    ) -> Result<&mut ActiveLease, (String, Option<FocusLease>)> {
        if !seat_state.is_unlocked() {
            let dropped = self.active.take().map(|a| a.lease);
            return Err(("seat locked or inactive".into(), dropped));
        }
        let Some(active) = self.active.as_mut() else {
            return Err(("no active lease".into(), None));
        };
        if active.peer_id != peer_id || active.lease.lease_id != lease_id {
            return Err(("lease_id or peer mismatch".into(), None));
        }
        Ok(active)
    }

    /// Handle a periodic `Heartbeat` from `peer_id` for `lease_id`.
    ///
    /// Returns `Ok(())` when accepted, or `Err((reason, dropped_lease))` if
    /// rejected (revoking the active lease if the seat locked).
    pub fn heartbeat(
        &mut self,
        now: Instant,
        peer_id: u64,
        lease_id: u64,
        seat_state: SeatState,
    ) -> Result<(), (String, Option<FocusLease>)> {
        let active = self.active_for_peer_unlocked(peer_id, lease_id, seat_state)?;
        active.last_heartbeat = now;
        Ok(())
    }

    /// Start (or keep running) the 2–3 s transient focus-loss debounce timer.
    ///
    /// Fails closed if `seat_state` is locked or inactive, immediately revoking
    /// any active lease rather than leaving it in focus-loss debounce.
    pub fn focus_lost(
        &mut self,
        now: Instant,
        peer_id: u64,
        lease_id: u64,
        seat_state: SeatState,
    ) -> Result<(), (String, Option<FocusLease>)> {
        let active = self.active_for_peer_unlocked(peer_id, lease_id, seat_state)?;
        active.focus_lost_since.get_or_insert(now);
        Ok(())
    }

    /// Cancel the transient focus-loss debounce timer when focus returns.
    pub fn focus_regained(
        &mut self,
        now: Instant,
        peer_id: u64,
        lease_id: u64,
        seat_state: SeatState,
    ) -> Result<(), (String, Option<FocusLease>)> {
        let active = self.active_for_peer_unlocked(peer_id, lease_id, seat_state)?;
        active.focus_lost_since = None;
        active.last_heartbeat = now;
        Ok(())
    }

    /// Explicit revoke by the owning `forum-wm` peer.
    pub fn revoke(&mut self, peer_id: u64, lease_id: u64) -> Option<FocusLease> {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|a| a.peer_id == peer_id && a.lease.lease_id == lease_id);
        if matches {
            self.active.take().map(|a| a.lease)
        } else {
            None
        }
    }

    /// Immediate fail-closed revocation on owning `forum-wm` socket `EOF`.
    pub fn peer_disconnected(&mut self, peer_id: u64) -> Option<FocusLease> {
        let matches = self.active.as_ref().is_some_and(|a| a.peer_id == peer_id);
        if matches {
            self.active.take().map(|a| a.lease)
        } else {
            None
        }
    }

    /// Advance timers: checks seat state, heartbeat timeout, focus-loss debounce,
    /// and downstream TTL refresh cadence.
    pub fn tick<F>(&mut self, now: Instant, seat_check: F) -> TickOutcome
    where
        F: FnOnce(&str) -> SeatState,
    {
        let Some(active) = self.active.as_ref() else {
            return TickOutcome::default();
        };

        if !seat_check(&active.lease.owner).is_unlocked() {
            let dropped = self.active.take().map(|a| a.lease);
            return TickOutcome {
                revoked: dropped.map(|l| (l, RevokeReason::SeatLockedOrChanged)),
                refresh_due: None,
            };
        }

        if now.saturating_duration_since(active.last_heartbeat) >= self.config.heartbeat_timeout {
            let dropped = self.active.take().map(|a| a.lease);
            return TickOutcome {
                revoked: dropped.map(|l| (l, RevokeReason::HeartbeatTimeout)),
                refresh_due: None,
            };
        }

        if let Some(lost_at) = active.focus_lost_since {
            if now.saturating_duration_since(lost_at) >= self.config.focus_debounce {
                let dropped = self.active.take().map(|a| a.lease);
                return TickOutcome {
                    revoked: dropped.map(|l| (l, RevokeReason::FocusLostDebounceExpired)),
                    refresh_due: None,
                };
            }
        }

        if let Some(active_mut) = self.active.as_mut() {
            if now.saturating_duration_since(active_mut.last_downstream_refresh)
                >= self.config.downstream_refresh
            {
                active_mut.last_downstream_refresh = now;
                return TickOutcome {
                    revoked: None,
                    refresh_due: Some(active_mut.lease.clone()),
                };
            }
        }

        TickOutcome::default()
    }
}

fn resolve_err_msg(err: &ResolveError) -> String {
    err.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::JailInstanceInfo;
    use crate::proto::{ActivationSource, LeaseProfile, FORUM_WM_APP_ID};

    #[test]
    fn focus_lost_while_seat_locked_immediately_revokes_active_lease() {
        let reg = AppRegistry::parse("50010 alice org.atrium.game\n");
        let snap = SystemSnapshot {
            instances: vec![JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 101,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            }],
        };
        let peer = WmPeer {
            uid: 50_001,
            owner: "alice".into(),
            app_id: FORUM_WM_APP_ID.into(),
        };
        let req = WmLeaseRequest {
            lease_id: 42,
            focused_uid: 50_010,
            surface_id: 7,
            output_id: 1,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: 8_333,
            activated_by: ActivationSource::Auto,
        };
        let mut coord = LeaseCoordinator::new(LeaseConfig::default());
        let t0 = Instant::now();
        coord
            .acquire(t0, 1, &peer, &req, &snap, &[], &[], &reg, SeatState::ActiveUnlocked)
            .unwrap();
        assert!(coord.active().is_some());

        let err = coord
            .focus_lost(t0 + Duration::from_millis(50), 1, 42, SeatState::ActiveLocked)
            .expect_err("locked seat on focus_lost must fail closed");
        assert!(err.0.contains("locked"), "unexpected reason: {}", err.0);
        let dropped = err.1.expect("active lease must be dropped and returned");
        assert_eq!(dropped.lease_id, 42);
        assert!(coord.active().is_none(), "active lease must be cleared");
        assert!(!coord.status_snapshot().active);
    }

    #[test]
    fn next_deadline_tracks_heartbeat_refresh_and_focus_debounce() {
        let reg = AppRegistry::parse("50010 alice org.atrium.game\n");
        let snap = SystemSnapshot {
            instances: vec![JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 101,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            }],
        };
        let peer = WmPeer {
            uid: 50_001,
            owner: "alice".into(),
            app_id: FORUM_WM_APP_ID.into(),
        };
        let req = WmLeaseRequest {
            lease_id: 7,
            focused_uid: 50_010,
            surface_id: 3,
            output_id: 1,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: 8_333,
            activated_by: ActivationSource::Auto,
        };
        let mut coord = LeaseCoordinator::new(LeaseConfig::default());
        assert_eq!(coord.next_deadline(), None);
        let t0 = Instant::now();
        coord
            .acquire(t0, 1, &peer, &req, &snap, &[], &[], &reg, SeatState::ActiveUnlocked)
            .unwrap();
        let expected_refresh = t0 + LeaseConfig::default().downstream_refresh;
        let expected_hb = t0 + LeaseConfig::default().heartbeat_timeout;
        assert_eq!(coord.next_deadline(), Some(expected_refresh.min(expected_hb)));

        coord
            .focus_lost(t0 + Duration::from_millis(100), 1, 7, SeatState::ActiveUnlocked)
            .unwrap();
        let expected_focus = t0 + Duration::from_millis(100) + LeaseConfig::default().focus_debounce;
        assert_eq!(
            coord.next_deadline(),
            Some(expected_refresh.min(expected_hb).min(expected_focus))
        );

        assert!(coord.revoke(1, 7).is_some());
        assert_eq!(coord.next_deadline(), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_clamp_downstream_ttl_ms_bounds() {
        let secs: u64 = kani::any();
        let nanos: u32 = kani::any();
        kani::assume(nanos < 1_000_000_000);
        let dur = Duration::new(secs, nanos);
        let clamped = clamp_downstream_ttl_ms(dur);
        assert!((5_000..=10_000).contains(&clamped));

        let ms: u64 = kani::any();
        let exact = clamp_downstream_ttl_ms(Duration::from_millis(ms));
        assert!((5_000..=10_000).contains(&exact));
        if (5_000..=10_000).contains(&ms) {
            assert_eq!(exact, ms);
        } else if ms < 5_000 {
            assert_eq!(exact, 5_000);
        } else {
            assert_eq!(exact, 10_000);
        }
    }
}
