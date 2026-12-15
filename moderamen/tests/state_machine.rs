//! Deterministic Xorshift64-driven stateful oracle & security model for `moderamen`.
//!
//! Models focus-lease grant/renewal/TTL-expiry/revocation, locked-seat
//! `FocusLost` immediate revocation, competing-game audio-companion exclusion
//! (`interactive_realtime` vs `keep_responsive`), Tier S1/U0/U1/U2 invariants,
//! Battery Saver posture gating, and bounded wire/config validation.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use moderamen::auth::{authenticate_wm_uid_in_registry, AuthError, WmPeer};
use moderamen::downstream::DownstreamSink;
use moderamen::identity::{
    apply_user_config_to_lease, is_protected_s1_name, may_elevate_power_posture,
    resolve_focus_lease, resolve_keep_responsive_uids, JailInstanceInfo, SystemSnapshot,
};
use moderamen::laminar_ctl::{
    CpuBias, LamJailCpubiasReq, LamJailWeightReq, LamPostureLeaseReq, LaminarCtlBackend,
    LaminarCtlClient, LAMINAR_ACTIVATION_AUTO, LAMINAR_ACTIVATION_MANUAL, LAMINAR_POSTURE_GAME,
    LAMINAR_POSTURE_MEDIA, LAMINAR_WEIGHT_TIER_U0, LAMINAR_WEIGHT_TIER_U1, LAMINAR_WEIGHT_TIER_U2,
    LAM_JAIL_REQ_CLEAR, LAM_POSTURE_FLAG_RELEASE,
};
use moderamen::lease::{clamp_downstream_ttl_ms, LeaseConfig, LeaseCoordinator, RevokeReason};
use moderamen::proto::{
    bound_reason, check_frame_len, read_frame_bounded, valid_jail_name, valid_owner,
    validate_wm_request, write_frame, ActivationSource, FocusLease, JailRef, LeaseProfile,
    StatusSnapshot, WmFrame, WmLeaseRequest, WmReply, MAX_FRAME_BYTES, MAX_REASON_LEN,
};
use moderamen::seat::SeatState;
use moderamen::user_config::parse_state_toml;
use portcullis_peer::AppRegistry;

struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        assert_ne!(seed, 0);
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        (self.next_u64() % (bound as u64)) as usize
    }
}

#[derive(Default)]
struct MockLaminarBackend {
    weights: BTreeMap<(String, u64), (u32, u32)>,
    biases: BTreeMap<(String, u64), (u32, u32)>,
    posture: Option<(u32, u32, u32)>,
    power_policy: Option<i32>,
    fd_open: bool,
}

impl MockLaminarBackend {
    fn decode_name(buf: &[u8; 128]) -> String {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }
}

impl LaminarCtlBackend for MockLaminarBackend {
    fn set_jail_weight(&mut self, req: &LamJailWeightReq) -> std::io::Result<()> {
        self.fd_open = true;
        let name = Self::decode_name(&req.jail_name);
        assert!(!is_protected_s1_name(&name) || req.weight >= 8192);
        if req.flags & LAM_JAIL_REQ_CLEAR != 0 {
            self.weights.remove(&(name, req.jail_gen));
        } else {
            assert!((5_000..=10_000).contains(&req.ttl_ms));
            self.weights.insert((name, req.jail_gen), (req.weight, req.ttl_ms));
        }
        Ok(())
    }

    fn set_jail_cpubias(&mut self, req: &LamJailCpubiasReq) -> std::io::Result<()> {
        self.fd_open = true;
        let name = Self::decode_name(&req.jail_name);
        if req.flags & LAM_JAIL_REQ_CLEAR != 0 {
            self.biases.remove(&(name, req.jail_gen));
        } else {
            self.biases.insert((name, req.jail_gen), (req.cpubias, req.ttl_ms));
        }
        Ok(())
    }

    fn set_posture_lease(&mut self, req: &LamPostureLeaseReq) -> std::io::Result<()> {
        self.fd_open = true;
        if req.flags & LAM_POSTURE_FLAG_RELEASE != 0 {
            self.posture = None;
        } else {
            assert!((5_000..=10_000).contains(&req.ttl_ms));
            self.posture = Some((req.posture, req.activation_source, req.ttl_ms));
        }
        Ok(())
    }

    fn close_lease_fd(&mut self) {
        self.fd_open = false;
    }

    fn read_power_policy(&self) -> Option<i32> {
        self.power_policy
    }
}

const WM_UID_ALICE: u32 = 50_001;
const WM_UID_BOB: u32 = 50_002;
const GAME_UID_ALICE: u32 = 50_010;
const GAME_UID_2_ALICE: u32 = 50_011; // competing interactive_realtime game
const VOICE_UID_ALICE: u32 = 50_012; // non-game audio companion
const NAV_UID_ALICE: u32 = 50_013; // background browser
const GAME_UID_BOB: u32 = 50_020; // cross-user target
const S1_FRESCOD_UID: u32 = 65_010;
const BATCH_UID_OPIFEX: u32 = 65_041;

fn build_registry() -> AppRegistry {
    AppRegistry::parse(concat!(
        "50001 alice org.atrium.forum-wm session\n",
        "50002 bob org.atrium.forum-wm session\n",
        "50010 alice org.atrium.game\n",
        "50011 alice org.atrium.game2\n",
        "50012 alice org.atrium.voice\n",
        "50013 alice org.atrium.navigator\n",
        "50020 bob org.atrium.bobgame\n",
    ))
}

fn build_snapshot() -> SystemSnapshot {
    SystemSnapshot {
        instances: vec![
            JailInstanceInfo {
                uid: GAME_UID_ALICE,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 101,
                worker_jails: vec![
                    ("worker-game-phys".into(), 102),
                    ("atrium-frescod".into(), 1), // hostile S1 injection must be stripped
                ],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: GAME_UID_2_ALICE,
                owner: "alice".into(),
                app_id: "org.atrium.game2".into(),
                persona: None,
                jail_name: "app-org-atrium-game2".into(),
                jail_gen: 103,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: VOICE_UID_ALICE,
                owner: "alice".into(),
                app_id: "org.atrium.voice".into(),
                persona: None,
                jail_name: "app-org-atrium-voice".into(),
                jail_gen: 104,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: NAV_UID_ALICE,
                owner: "alice".into(),
                app_id: "org.atrium.navigator".into(),
                persona: Some("work".into()),
                jail_name: "app-org-atrium-navigator".into(),
                jail_gen: 105,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: GAME_UID_BOB,
                owner: "bob".into(),
                app_id: "org.atrium.bobgame".into(),
                persona: None,
                jail_name: "app-org-atrium-bobgame".into(),
                jail_gen: 201,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: S1_FRESCOD_UID,
                owner: "root".into(),
                app_id: "org.atrium.frescod".into(),
                persona: None,
                jail_name: "atrium-frescod".into(),
                jail_gen: 1,
                worker_jails: vec![],
                tier_s1: true,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: BATCH_UID_OPIFEX,
                owner: "_opifex".into(),
                app_id: "org.atrium.opifex".into(),
                persona: None,
                jail_name: "opifex-sync".into(),
                jail_gen: 301,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: true,
                interactive_realtime: false,
            },
        ],
    }
}

#[derive(Clone, Debug)]
struct OracleLease {
    lease_id: u64,
    peer_id: u64,
    last_heartbeat_ms: u64,
    last_refresh_ms: u64,
    focus_lost_ms: Option<u64>,
    lease: FocusLease,
}

struct ModeramenModel {
    clock_ms: u64,
    config: LeaseConfig,
    seat: SeatState,
    active: Option<OracleLease>,
    next_lease_id: u64,
    expected_posture: Option<(u32, u32, u32)>,
}

impl ModeramenModel {
    fn new(config: LeaseConfig) -> Self {
        Self {
            clock_ms: 0,
            config,
            seat: SeatState::ActiveUnlocked,
            active: None,
            next_lease_id: 1,
            expected_posture: None,
        }
    }

    fn update_expected_posture(&mut self, lease: &FocusLease, power_policy: Option<i32>) {
        let allow = may_elevate_power_posture(lease.activated_by, power_policy.unwrap_or(0));
        if allow {
            let p = match lease.profile {
                LeaseProfile::InteractiveRealtime => LAMINAR_POSTURE_GAME,
                LeaseProfile::MediaPlayback => LAMINAR_POSTURE_MEDIA,
            };
            let s = match lease.activated_by {
                ActivationSource::Auto => LAMINAR_ACTIVATION_AUTO,
                ActivationSource::Manual => LAMINAR_ACTIVATION_MANUAL,
            };
            self.expected_posture = Some((p, s, lease.ttl_ms as u32));
        } else {
            self.expected_posture = None;
        }
    }

    fn hb_timeout_ms(&self) -> u64 {
        self.config.heartbeat_timeout.as_millis() as u64
    }

    fn debounce_ms(&self) -> u64 {
        self.config.focus_debounce.as_millis() as u64
    }

    fn refresh_ms(&self) -> u64 {
        self.config.downstream_refresh.as_millis() as u64
    }
}

fn assert_lease_tier_invariants(lease: &FocusLease, curia_pinned: &[u32], throttle_other_users: bool) {
    assert!((5_000..=10_000).contains(&lease.ttl_ms));
    assert!(!is_protected_s1_name(&lease.game_jail.0));
    let mut u0: BTreeSet<JailRef> = BTreeSet::new();
    u0.insert(lease.game_jail.clone());
    for w in &lease.worker_jails {
        assert!(!is_protected_s1_name(&w.0), "S1 jail leaked into worker_jails: {w:?}");
        assert!(u0.insert(w.clone()), "duplicate U0 jail {w:?}");
    }
    let mut u1: BTreeSet<JailRef> = BTreeSet::new();
    for c in &lease.companion_jails {
        assert!(!is_protected_s1_name(&c.0), "S1 jail leaked into companion_jails: {c:?}");
        assert!(!u0.contains(c), "U0/U1 overlap on {c:?}");
        assert!(u1.insert(c.clone()), "duplicate U1 jail {c:?}");
    }
    for &cuid in &lease.companion_uids {
        assert_ne!(cuid, lease.focused_uid);
        assert_ne!(cuid, GAME_UID_BOB, "cross-user companion leaked");
        if cuid == GAME_UID_2_ALICE {
            assert!(
                curia_pinned.contains(&GAME_UID_2_ALICE),
                "competing interactive_realtime game promoted without Curia keep_responsive"
            );
        }
    }
    let mut u2: BTreeSet<JailRef> = BTreeSet::new();
    for bg in &lease.background_jails {
        assert!(!is_protected_s1_name(&bg.0), "S1 jail leaked into background_jails: {bg:?}");
        assert!(!u0.contains(bg), "U0/U2 overlap on {bg:?}");
        assert!(!u1.contains(bg), "U1/U2 overlap on {bg:?}");
        assert!(u2.insert(bg.clone()), "duplicate U2 jail {bg:?}");
        if !throttle_other_users && bg.0 == "app-org-atrium-bobgame" {
            panic!("other user's interactive jail throttled when throttle_other_users=false");
        }
    }
}

fn assert_laminar_matches_lease(
    backend: &MockLaminarBackend,
    lease: Option<&FocusLease>,
    expected_posture: Option<(u32, u32, u32)>,
) {
    match lease {
        None => {
            assert!(backend.weights.is_empty());
            assert!(backend.biases.is_empty());
            assert!(backend.posture.is_none());
            assert!(!backend.fd_open);
        }
        Some(l) => {
            assert!(backend.fd_open);
            assert_eq!(
                backend.weights.get(&l.game_jail).map(|w| w.0),
                Some(LAMINAR_WEIGHT_TIER_U0)
            );
            assert_eq!(
                backend.biases.get(&l.game_jail).map(|b| b.0),
                Some(CpuBias::PreferPerformance as u32)
            );
            for w in &l.worker_jails {
                assert_eq!(backend.weights.get(w).map(|x| x.0), Some(LAMINAR_WEIGHT_TIER_U0));
            }
            for c in &l.companion_jails {
                assert_eq!(backend.weights.get(c).map(|x| x.0), Some(LAMINAR_WEIGHT_TIER_U1));
                assert_eq!(backend.biases.get(c).map(|x| x.0), Some(CpuBias::Default as u32));
            }
            for bg in &l.background_jails {
                assert_eq!(backend.weights.get(bg).map(|x| x.0), Some(LAMINAR_WEIGHT_TIER_U2));
                assert_eq!(
                    backend.biases.get(bg).map(|x| x.0),
                    Some(CpuBias::PreferHousekeeping as u32)
                );
            }
            assert_eq!(backend.posture, expected_posture);
        }
    }
}

fn run_seed(seed: u64, steps: usize) {
    let mut rng = Xorshift64::new(seed);
    let t0 = Instant::now();
    let cfg = LeaseConfig {
        heartbeat_timeout: Duration::from_millis(3_000),
        focus_debounce: Duration::from_millis(2_500),
        downstream_ttl: Duration::from_millis(8_000),
        downstream_refresh: Duration::from_millis(2_500),
        throttle_other_users: rng.gen_range(2) == 1,
    };
    let mut coord = LeaseCoordinator::new(cfg.clone());
    let mut model = ModeramenModel::new(cfg.clone());
    let mut laminar = LaminarCtlClient::new(MockLaminarBackend {
        power_policy: Some(3),
        ..Default::default()
    });
    let reg = build_registry();
    let snap = build_snapshot();
    let alice_peer = WmPeer {
        uid: WM_UID_ALICE,
        owner: "alice".into(),
        app_id: "org.atrium.forum-wm".into(),
    };

    for step in 0..steps {
        let now = t0 + Duration::from_millis(model.clock_ms);
        let choice = rng.gen_range(100);

        if choice < 25 {
            // ACQUIRE (valid alice game, or hostile cross-user / S1 / invalid request)
            let target_kind = rng.gen_range(5);
            let focused_uid = match target_kind {
                0 | 1 => GAME_UID_ALICE,
                2 => GAME_UID_2_ALICE,
                3 => GAME_UID_BOB,
                _ => S1_FRESCOD_UID,
            };
            let peer_id = if rng.gen_range(4) == 0 { 2 } else { 1 };
            let lid = model.next_lease_id;
            model.next_lease_id += 1;
            let profile = if rng.gen_range(3) == 0 {
                LeaseProfile::MediaPlayback
            } else {
                LeaseProfile::InteractiveRealtime
            };
            let activated_by = if rng.gen_range(2) == 0 {
                ActivationSource::Auto
            } else {
                ActivationSource::Manual
            };
            let req = WmLeaseRequest {
                lease_id: lid,
                focused_uid,
                surface_id: 1,
                output_id: 1,
                profile,
                target_period_us: 8_333,
                activated_by,
            };

            // Competing game + audio companion + optional keep_responsive pin.
            let choragus = vec![VOICE_UID_ALICE, GAME_UID_2_ALICE, GAME_UID_BOB, S1_FRESCOD_UID];
            let pin_game2 = rng.gen_range(3) == 0;
            let toml_text = if pin_game2 {
                "[game_mode]\nbackground_io_shaping = true\n[[apps]]\napp_id = \"org.atrium.game2\"\ndisplay_name = \"Game2\"\nkeep_responsive = true\n"
            } else {
                "[game_mode]\nbackground_io_shaping = true\n"
            };
            let ucfg = parse_state_toml(toml_text).unwrap();
            let mut curia_uids = resolve_keep_responsive_uids(
                "alice",
                &ucfg.keep_responsive_app_ids(),
                &snap,
                &reg,
                focused_uid,
            );
            // Also inject cross-user UID into curia list to prove resolve_focus_lease rejects it.
            curia_uids.push(GAME_UID_BOB);

            let got = coord.acquire(
                now,
                peer_id,
                &alice_peer,
                &req,
                &snap,
                &choragus,
                &curia_uids,
                &reg,
                model.seat,
            );

            if !model.seat.is_unlocked() {
                let (_, dropped) = got.expect_err("locked/inactive seat must deny acquire");
                let had = model.active.take().map(|a| a.lease);
                assert_eq!(dropped, had);
                if let Some(d) = dropped {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            } else if focused_uid == GAME_UID_BOB || focused_uid == S1_FRESCOD_UID {
                assert!(got.is_err(), "step {step}: hostile target {focused_uid} accepted");
            } else {
                let mut outcome = got.expect("valid acquire");
                apply_user_config_to_lease(&mut outcome.lease, &ucfg);
                coord.set_active_user_config(
                    outcome.lease.tier2_allow.clone(),
                    outcome.lease.background_io_shaping,
                    outcome.lease.background_net_shaping,
                );
                assert_lease_tier_invariants(
                    &outcome.lease,
                    &curia_uids,
                    cfg.throttle_other_users,
                );
                let prev = model.active.take().map(|a| a.lease);
                assert_eq!(outcome.superseded, prev);
                if let Some(old) = &outcome.superseded {
                    laminar.revoke(old);
                }
                laminar.apply(&outcome.lease);
                model.update_expected_posture(&outcome.lease, laminar.backend().power_policy);
                model.active = Some(OracleLease {
                    lease_id: lid,
                    peer_id,
                    last_heartbeat_ms: model.clock_ms,
                    last_refresh_ms: model.clock_ms,
                    focus_lost_ms: None,
                    lease: outcome.lease,
                });
            }
        } else if choice < 40 {
            // HEARTBEAT
            let (pid, lid) = match (&model.active, rng.gen_range(4)) {
                (Some(a), 0) => (a.peer_id + 1, a.lease_id), // wrong peer
                (Some(a), 1) => (a.peer_id, a.lease_id + 99), // wrong lease_id
                (Some(a), _) => (a.peer_id, a.lease_id),
                (None, _) => (1, 1),
            };
            let res = coord.heartbeat(now, pid, lid, model.seat);
            if !model.seat.is_unlocked() {
                let (_, dropped) = res.expect_err("locked seat must fail heartbeat");
                let had = model.active.take().map(|a| a.lease);
                assert_eq!(dropped, had);
                if let Some(d) = dropped {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            } else if let Some(a) = model.active.as_mut().filter(|a| a.peer_id == pid && a.lease_id == lid) {
                res.expect("valid heartbeat");
                a.last_heartbeat_ms = model.clock_ms;
            } else {
                assert!(res.is_err());
            }
        } else if choice < 52 {
            // FOCUS_LOST (must immediately revoke if seat is locked!)
            let (pid, lid) = match &model.active {
                Some(a) if rng.gen_range(5) != 0 => (a.peer_id, a.lease_id),
                _ => (1, 999),
            };
            let res = coord.focus_lost(now, pid, lid, model.seat);
            if !model.seat.is_unlocked() {
                let (_, dropped) = res.expect_err("locked seat on focus_lost must fail closed");
                let had = model.active.take().map(|a| a.lease);
                assert_eq!(dropped, had);
                if let Some(d) = dropped {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            } else if let Some(a) = model.active.as_mut().filter(|a| a.peer_id == pid && a.lease_id == lid) {
                res.expect("valid focus_lost");
                if a.focus_lost_ms.is_none() {
                    a.focus_lost_ms = Some(model.clock_ms);
                }
            } else {
                assert!(res.is_err());
            }
        } else if choice < 62 {
            // FOCUS_REGAINED
            let (pid, lid) = match &model.active {
                Some(a) if rng.gen_range(5) != 0 => (a.peer_id, a.lease_id),
                _ => (1, 999),
            };
            let res = coord.focus_regained(now, pid, lid, model.seat);
            if !model.seat.is_unlocked() {
                let (_, dropped) = res.expect_err("locked seat must fail focus_regained");
                let had = model.active.take().map(|a| a.lease);
                assert_eq!(dropped, had);
                if let Some(d) = dropped {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            } else if let Some(a) = model.active.as_mut().filter(|a| a.peer_id == pid && a.lease_id == lid) {
                res.expect("valid focus_regained");
                a.focus_lost_ms = None;
                a.last_heartbeat_ms = model.clock_ms;
            } else {
                assert!(res.is_err());
            }
        } else if choice < 72 {
            // REVOKE or PEER_DISCONNECTED
            if rng.gen_range(2) == 0 {
                let (pid, lid) = match &model.active {
                    Some(a) if rng.gen_range(4) != 0 => (a.peer_id, a.lease_id),
                    _ => (99, 99),
                };
                let got = coord.revoke(pid, lid);
                let exp = if model.active.as_ref().is_some_and(|a| a.peer_id == pid && a.lease_id == lid) {
                    model.active.take().map(|a| a.lease)
                } else {
                    None
                };
                assert_eq!(got, exp);
                if let Some(d) = got {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            } else {
                let pid = if rng.gen_range(2) == 0 { 1 } else { 2 };
                let got = coord.peer_disconnected(pid);
                let exp = if model.active.as_ref().is_some_and(|a| a.peer_id == pid) {
                    model.active.take().map(|a| a.lease)
                } else {
                    None
                };
                assert_eq!(got, exp);
                if let Some(d) = got {
                    laminar.revoke(&d);
                    model.expected_posture = None;
                }
            }
        } else if choice < 88 {
            // Advance clock & tick timers, or toggle seat / battery policy
            let dt = match rng.gen_range(4) {
                0 => 500,
                1 => 1_500,
                2 => 2_600,
                _ => 3_200,
            };
            model.clock_ms += dt;
            if rng.gen_range(5) == 0 {
                model.seat = match rng.gen_range(4) {
                    0 => SeatState::ActiveLocked,
                    1 => SeatState::OtherUser,
                    2 => SeatState::Unavailable,
                    _ => SeatState::ActiveUnlocked,
                };
            }
            if rng.gen_range(4) == 0 {
                laminar.backend_mut().power_policy = match rng.gen_range(3) {
                    0 => Some(1), // Battery Saver active
                    1 => None,    // Unreadable sysctl -> fail-safe block Auto
                    _ => Some(4), // AC / performance
                };
            }
            let tick_now = t0 + Duration::from_millis(model.clock_ms);
            let tick = coord.tick(tick_now, |owner| {
                assert_eq!(owner, "alice");
                model.seat
            });

            if let Some(a) = &model.active {
                if !model.seat.is_unlocked() {
                    let dropped = model.active.take().unwrap().lease;
                    assert_eq!(tick.revoked, Some((dropped.clone(), RevokeReason::SeatLockedOrChanged)));
                    laminar.revoke(&dropped);
                    model.expected_posture = None;
                } else if model.clock_ms - a.last_heartbeat_ms >= model.hb_timeout_ms() {
                    let dropped = model.active.take().unwrap().lease;
                    assert_eq!(tick.revoked, Some((dropped.clone(), RevokeReason::HeartbeatTimeout)));
                    laminar.revoke(&dropped);
                    model.expected_posture = None;
                } else if a.focus_lost_ms.is_some_and(|lost| model.clock_ms - lost >= model.debounce_ms()) {
                    let dropped = model.active.take().unwrap().lease;
                    assert_eq!(tick.revoked, Some((dropped.clone(), RevokeReason::FocusLostDebounceExpired)));
                    laminar.revoke(&dropped);
                    model.expected_posture = None;
                } else if model.clock_ms - a.last_refresh_ms >= model.refresh_ms() {
                    let active_mut = model.active.as_mut().unwrap();
                    active_mut.last_refresh_ms = model.clock_ms;
                    assert_eq!(tick.revoked, None);
                    let r = tick.refresh_due.expect("refresh due");
                    assert_eq!(r, active_mut.lease);
                    laminar.refresh(&r);
                    model.update_expected_posture(&r, laminar.backend().power_policy);
                } else {
                    assert!(tick.revoked.is_none() && tick.refresh_due.is_none());
                }
            } else {
                assert!(tick.revoked.is_none() && tick.refresh_due.is_none());
            }
        } else {
            // Pure wire/validation/config invariants
            assert_eq!(clamp_downstream_ttl_ms(Duration::from_millis(1)), 5_000);
            assert_eq!(clamp_downstream_ttl_ms(Duration::from_millis(99_000)), 10_000);
            assert_eq!(clamp_downstream_ttl_ms(Duration::MAX), 10_000);
            assert!(valid_owner("alice") && !valid_owner("*") && !valid_owner(".."));
            assert!(valid_jail_name("app-game") && !valid_jail_name("a..b"));
            assert!(check_frame_len(0, MAX_FRAME_BYTES).is_err());
            assert!(check_frame_len(MAX_FRAME_BYTES + 1, MAX_FRAME_BYTES).is_err());
            assert!(bound_reason(&"x".repeat(MAX_REASON_LEN + 50)).len() <= MAX_REASON_LEN);
            assert!(validate_wm_request(&WmLeaseRequest {
                lease_id: 0,
                focused_uid: GAME_UID_ALICE,
                surface_id: 1,
                output_id: 1,
                profile: LeaseProfile::InteractiveRealtime,
                target_period_us: 8_333,
                activated_by: ActivationSource::Auto,
            })
            .is_err());

            let frame = WmFrame::Heartbeat { lease_id: 9 };
            let mut wire = Vec::new();
            write_frame(&mut wire, &frame).unwrap();
            let mut cur = std::io::Cursor::new(&wire);
            assert_eq!(read_frame_bounded::<WmFrame, _>(&mut cur, MAX_FRAME_BYTES).unwrap(), Some(frame));
            let rep = WmReply::Denied { reason: "locked".into() };
            let mut rwire = Vec::new();
            write_frame(&mut rwire, &rep).unwrap();
            assert_eq!(
                read_frame_bounded::<WmReply, _>(&mut std::io::Cursor::new(&rwire), MAX_FRAME_BYTES).unwrap(),
                Some(rep)
            );
        }

        // Global model/coordinator/laminar/status invariants at every step
        assert_eq!(
            coord.active().map(|a| &a.lease),
            model.active.as_ref().map(|a| &a.lease),
            "step {step} active lease mismatch"
        );
        let expected_status = match &model.active {
            Some(a) => StatusSnapshot::from_lease(&a.lease),
            None => StatusSnapshot::inactive(),
        };
        assert_eq!(coord.status_snapshot(), expected_status, "step {step} status mismatch");
        assert_laminar_matches_lease(
            laminar.backend(),
            model.active.as_ref().map(|a| &a.lease),
            model.expected_posture,
        );
    }
}

#[test]
fn state_machine_moderamen_leases_tiers_and_seat_lock() {
    for seed in [
        0x4d0d_0001_a11c_0001,
        0x4d0d_0002_b22d_0002,
        0x4d0d_0003_c33e_0003,
        0x4d0d_0004_d44f_0004,
    ] {
        run_seed(seed, 200);
    }
}

#[test]
fn state_machine_moderamen_auth_and_seat_files() {
    let dir = std::env::temp_dir().join(format!("mod-sm-seat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let seat_path = dir.join("active-session");
    let lock_path = moderamen::seat::locked_path(&seat_path);
    let reg = build_registry();

    // Missing seat fails closed.
    assert_eq!(
        authenticate_wm_uid_in_registry(WM_UID_ALICE, &reg, &seat_path),
        Err(AuthError::SeatUnavailable)
    );
    // Unlocked alice -> succeeds; bob -> InactiveSeatOwner.
    std::fs::write(&seat_path, "alice\n").unwrap();
    assert!(authenticate_wm_uid_in_registry(WM_UID_ALICE, &reg, &seat_path).is_ok());
    assert_eq!(
        authenticate_wm_uid_in_registry(WM_UID_BOB, &reg, &seat_path),
        Err(AuthError::InactiveSeatOwner)
    );
    // Locked or corrupt session-locked -> SeatLocked.
    std::fs::write(&lock_path, "alice\n").unwrap();
    assert_eq!(
        authenticate_wm_uid_in_registry(WM_UID_ALICE, &reg, &seat_path),
        Err(AuthError::SeatLocked)
    );
    std::fs::write(&lock_path, "alice\nbob\n").unwrap();
    assert_eq!(
        authenticate_wm_uid_in_registry(WM_UID_ALICE, &reg, &seat_path),
        Err(AuthError::SeatLocked)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn miri_smoke_moderamen_state_machine() {
    // Fast (< 5s under Miri) deterministic smoke exercising LeaseCoordinator,
    // TTL clamping, competing-game companion exclusion vs keep_responsive,
    // Tier S1/U0/U1/U2 isolation, locked-seat FocusLost revocation,
    // LaminarCtlClient Battery Saver guard, and wire frame validation.
    run_seed(0x4d0d_cafe_1234_5678, 25);

    // Explicit boundary check: locked-seat FocusLost drops lease immediately,
    // and competing interactive_realtime app is excluded unless keep_responsive.
    let reg = build_registry();
    let snap = build_snapshot();
    let peer = WmPeer {
        uid: WM_UID_ALICE,
        owner: "alice".into(),
        app_id: "org.atrium.forum-wm".into(),
    };
    let req = WmLeaseRequest {
        lease_id: 7,
        focused_uid: GAME_UID_ALICE,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    };
    let lease = resolve_focus_lease(
        &peer,
        &req,
        &snap,
        &[VOICE_UID_ALICE, GAME_UID_2_ALICE],
        &[],
        &reg,
        false,
    )
    .unwrap();
    assert_eq!(lease.companion_uids, vec![VOICE_UID_ALICE]);
    assert!(!lease.companion_uids.contains(&GAME_UID_2_ALICE));
    assert!(!lease.worker_jails.iter().any(|(n, _)| is_protected_s1_name(n)));
    assert!(!lease.background_jails.iter().any(|(n, _)| is_protected_s1_name(n)));
}
