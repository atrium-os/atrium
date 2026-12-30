//! Deterministic Xorshift64-driven stateful oracle & security model for `praeco`.
//!
//! Models quiet-hours windows (including midnight wraparound, weekends, DND,
//! per-persona isolation, and fail-closed invalid clocks/files), lock-screen
//! redaction, authoritative seat gating, `Fake` / `DenyAll` reply-grant
//! single-spend & `RAISE_MS` expiry, per-uid rate limiting, Game Mode leases
//! (`DEFERRED_OWNERS_MAX`, `DEFERRED_PER_OWNER_MAX`, Tier 2 `ChimeOnly` raise
//! blocking, TTL expiry, and quiet-policy ORing), and bounded history.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fresco_protocol::activation::kind;
use praeco::policy::{BURST, HISTORY, PER_MINUTE};
use praeco::proto::{
    self, op, status, Act, Action, Event, GameModeLeaseReq, GameModeReleaseReq, Notification, Post,
    ReminderPost, SnoozeReminder, Tier2Entry, Withdraw, DEFERRED_OWNERS_MAX, DEFERRED_PER_OWNER_MAX,
    GAME_MODE_DEFAULT_TTL_MS, GAME_MODE_MAX_TTL_MS, GAME_MODE_MIN_TTL_MS, MAX_SNOOZE_SECS,
    MIN_SNOOZE_SECS, RAISE_MS, SYSTEM_USER,
};
use praeco::quiet::{LocalClock, QuietPolicy, QuietWindow};
use praeco::reminders::{redact_for_lock_screen, Mailbox, REDACTED_REMINDER_TITLE};
use praeco::seat::{self, SeatState};
use praeco::server::Shared;
use praeco::text::{clean, BODY_MAX, TITLE_MAX};
use tabula::gate::Fake;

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

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("praeco-sm-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tempdir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

const FORUM_UID: u32 = 900;
const MODERAMEN_UID: u32 = 65_059;
const ALICE_MAIL: u32 = 1001; // alice, personal, org.atrium.mail
const ALICE_WORK_CAL: u32 = 50_001; // alice, work, org.atrium.calendar
const BOB_CHAT: u32 = 1002; // bob, personal, org.atrium.chat
const SYS_NET: u32 = 65_010; // *, None, org.atrium.net
const STRANGER_UID: u32 = 4242; // unresolved

const POSTERS: [u32; 5] = [ALICE_MAIL, ALICE_WORK_CAL, BOB_CHAT, SYS_NET, STRANGER_UID];

fn resolve_uid(uid: u32) -> Option<(String, String)> {
    match uid {
        FORUM_UID => Some(("alice".into(), "org.atrium.forum".into())),
        ALICE_MAIL => Some(("alice".into(), "org.atrium.mail".into())),
        ALICE_WORK_CAL => Some(("alice".into(), "org.atrium.calendar".into())),
        BOB_CHAT => Some(("bob".into(), "org.atrium.chat".into())),
        SYS_NET => Some((SYSTEM_USER.into(), "org.atrium.net".into())),
        _ => None,
    }
}

/// Whether what `uid` posts is for Forum's person (alice).
fn for_forums_person(uid: u32) -> bool {
    resolve_uid(uid).is_some_and(|(o, _)| o == "alice" || o == SYSTEM_USER)
}

fn persona_of_uid(uid: u32) -> Option<String> {
    match uid {
        ALICE_WORK_CAL => Some("work".into()),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct ModelLease {
    lease_id: u64,
    expires_at_ms: u64,
    tier2: Vec<Tier2Entry>,
}

#[derive(Clone, Debug)]
struct ModelNote {
    id: u64,
    uid: u32,
    actions: Vec<String>,
    chime_only: bool,
}

struct PraecoModel {
    clock_ms: u64,
    wall_clock: LocalClock,
    quiet: QuietPolicy,
    next_id: u64,
    buckets: BTreeMap<u32, (f64, u64)>,
    history: VecDeque<ModelNote>,
    leases: BTreeMap<String, ModelLease>,
    deferred: BTreeMap<String, (VecDeque<ModelNote>, usize)>,
    chime_only_ids: VecDeque<u64>,
    raisable: Vec<(u32, u64, u64)>,
}

impl PraecoModel {
    fn new(wall_clock: LocalClock) -> Self {
        Self {
            clock_ms: 0,
            wall_clock,
            quiet: QuietPolicy::default(),
            next_id: 0,
            buckets: BTreeMap::new(),
            history: VecDeque::new(),
            leases: BTreeMap::new(),
            deferred: BTreeMap::new(),
            chime_only_ids: VecDeque::new(),
            raisable: Vec::new(),
        }
    }

    fn is_quiet_expected(&self, persona: Option<&str>) -> bool {
        if self.quiet.system.dnd || (self.quiet.system.weekends && self.wall_clock.weekday >= 5) {
            return true;
        }
        if let Some((f, t)) = self.quiet.system.window {
            let m = self.wall_clock.minute_of_day;
            let hit = if f == t {
                false
            } else if f < t {
                m >= f && m < t
            } else {
                m >= f || m < t
            };
            if hit {
                return true;
            }
        }
        let key = persona.map(str::to_owned);
        if let Some(w) = self.quiet.personas.get(&key) {
            if w.dnd || (w.weekends && self.wall_clock.weekday >= 5) {
                return true;
            }
            if let Some((f, t)) = w.window {
                let m = self.wall_clock.minute_of_day;
                let hit = if f == t {
                    false
                } else if f < t {
                    m >= f && m < t
                } else {
                    m >= f || m < t
                };
                if hit {
                    return true;
                }
            }
        }
        false
    }

    fn rate_allow(&mut self, uid: u32) -> bool {
        let (tokens, at_ms) = self.buckets.entry(uid).or_insert((BURST, self.clock_ms));
        let dt_ms = self.clock_ms.saturating_sub(*at_ms);
        let refill = Duration::from_millis(dt_ms).as_secs_f64() * PER_MINUTE / 60.0;
        *tokens = (*tokens + refill).min(BURST);
        *at_ms = self.clock_ms;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn push_history(&mut self, n: ModelNote) {
        if self.history.iter().any(|x| x.id == n.id) {
            return;
        }
        if self.history.len() == HISTORY {
            if let Some(evicted) = self.history.pop_front() {
                self.chime_only_ids.retain(|&id| id != evicted.id);
            }
        }
        self.history.push_back(n);
    }

    fn release_owner_hold(&mut self, owner: &str) {
        self.leases.remove(owner);
        let Some((items, dropped)) = self.deferred.remove(owner) else {
            return;
        };
        if items.is_empty() && dropped == 0 {
            return;
        }
        self.next_id += 1;
        for n in items {
            self.push_history(n);
        }
    }

    fn prune_expired(&mut self) {
        let now_ms = self.clock_ms;
        let expired: Vec<String> = self
            .leases
            .iter()
            .filter(|(_, l)| now_ms >= l.expires_at_ms)
            .map(|(o, _)| o.clone())
            .collect();
        for owner in expired {
            self.release_owner_hold(&owner);
        }
    }

    fn push_deferred(&mut self, owner: &str, n: ModelNote) {
        let (q, dropped) = self
            .deferred
            .entry(owner.to_string())
            .or_insert_with(|| (VecDeque::new(), 0));
        if q.len() >= DEFERRED_PER_OWNER_MAX {
            q.pop_front();
            *dropped += 1;
        }
        q.push_back(n);
    }
}

fn verify_quiet_window_oracle(rng: &mut Xorshift64) {
    let w = QuietWindow {
        dnd: rng.gen_range(4) == 0,
        window: match rng.gen_range(4) {
            0 => None,
            1 => Some((22 * 60, 7 * 60)),  // midnight wraparound
            2 => Some((9 * 60, 17 * 60)),  // daytime
            _ => Some((12 * 60, 12 * 60)), // equal endpoints = inactive
        },
        weekends: rng.gen_range(2) == 1,
    };
    let weekday = rng.gen_range(7) as u8;
    let minute = rng.gen_range(1440) as u16;
    let clock = LocalClock {
        weekday,
        minute_of_day: minute,
    };
    let expected = w.dnd
        || (w.weekends && weekday >= 5)
        || match w.window {
            None => false,
            Some((f, t)) if f == t => false,
            Some((f, t)) if f < t => minute >= f && minute < t,
            Some((f, t)) => minute >= f || minute < t,
        };
    assert_eq!(w.is_quiet(clock), expected);

    // Invalid clock and out-of-range endpoints always fail closed (`true`).
    assert!(w.is_quiet(LocalClock {
        weekday: 7,
        minute_of_day: 0,
    }));
    assert!(w.is_quiet(LocalClock {
        weekday: 0,
        minute_of_day: 1440,
    }));
    let bad_win = QuietWindow {
        dnd: false,
        window: Some((1440, 100)),
        weekends: false,
    };
    assert!(bad_win.is_quiet(clock));
}

fn run_pure_model(seed: u64, steps: usize) {
    let mut rng = Xorshift64::new(seed);
    let t0 = Instant::now();
    let gate = Fake::default();
    let shared = Shared::with(
        Box::new(resolve_uid),
        vec![FORUM_UID],
        Box::new(persona_of_uid),
        Box::new(gate.clone()),
    );
    shared.set_moderamen_uid(Some(MODERAMEN_UID));

    let init_clock = LocalClock::new(0, 23, 30).unwrap();
    let mut model = PraecoModel::new(init_clock);
    shared.set_clock(Some(init_clock));
    shared.set_quiet_policy(Some(model.quiet.clone()));

    let mut expected_raises: Vec<u32> = Vec::new();

    for step in 0..steps {
        let now = t0 + Duration::from_millis(model.clock_ms);
        let choice = rng.gen_range(100);

        if choice < 26 {
            // POST (v0) or POST_ACTIONS (v1)
            let uid = POSTERS[rng.gen_range(POSTERS.len())];
            let urgency = rng.gen_range(4) as u8; // includes invalid urgency 3
            let use_actions = rng.gen_range(2) == 1;
            let raw_title = match rng.gen_range(4) {
                0 => "\u{202E}Alert",
                1 => " \u{200B} ",
                2 => "Meeting at 3",
                _ => "System Status",
            };
            let raw_body = match rng.gen_range(3) {
                0 => "Details\n\n\n\nhere",
                1 => "",
                _ => "Check inbox",
            };
            let actions_in: Vec<(&str, &str)> = if use_actions {
                match rng.gen_range(4) {
                    0 => vec![("reply", "Reply"), ("archive", "Archive")],
                    1 => vec![("bad!", "Bad")],
                    2 => vec![("a", "A"), ("b", "B"), ("c", "C"), ("d", "D")],
                    _ => vec![("open", "Open")],
                }
            } else {
                vec![]
            };

            let (got_st, got_id) = if use_actions {
                let p = Post {
                    urgency,
                    title: raw_title.into(),
                    body: raw_body.into(),
                    actions: actions_in
                        .iter()
                        .map(|(i, l)| Action {
                            id: (*i).into(),
                            label: (*l).into(),
                        })
                        .collect(),
                };
                shared.post_actions(uid, &postcard::to_stdvec(&p).unwrap(), now)
            } else {
                let payload = proto::encode_post(urgency, raw_title, raw_body);
                assert!(proto::decode_post(&payload).is_some());
                shared.post(uid, &payload, now)
            };

            model.prune_expired();
            let resolved = resolve_uid(uid);
            let bad_actions = use_actions
                && (actions_in.len() > proto::ACTIONS_MAX
                    || actions_in
                        .iter()
                        .any(|(i, l)| !proto::action_id_ok(i) || clean(l.as_bytes(), proto::LABEL_MAX, false).is_empty()));
            let cleaned_t = clean(raw_title.as_bytes(), TITLE_MAX, false);
            let cleaned_b = clean(raw_body.as_bytes(), BODY_MAX, true);
            assert!(cleaned_t.len() <= TITLE_MAX && cleaned_b.len() <= BODY_MAX);

            let (exp_st, exp_id) = if bad_actions {
                (status::MALFORMED, 0)
            } else if let Some((owner, app)) = resolved {
                if owner == SYSTEM_USER && !actions_in.is_empty() {
                    (status::NOT_ALLOWED, 0)
                } else if urgency > proto::urgency::HIGH || (cleaned_t.is_empty() && cleaned_b.is_empty()) {
                    (status::MALFORMED, 0)
                } else if !model.rate_allow(uid) {
                    (status::RATE_LIMITED, 0)
                } else {
                    let persona = persona_of_uid(uid);
                    let policy_quiet = model.is_quiet_expected(persona.as_deref());
                    assert_eq!(shared.is_quiet(persona.as_deref()), policy_quiet);

                    model.next_id += 1;
                    let id = model.next_id;
                    let act_ids: Vec<String> = actions_in.iter().map(|(i, _)| (*i).into()).collect();
                    let note = ModelNote {
                        id,
                        uid,
                        actions: act_ids,
                        chime_only: false,
                    };

                    if owner == SYSTEM_USER && urgency == proto::urgency::HIGH {
                        model.push_history(note);
                    } else if owner == SYSTEM_USER {
                        if model.leases.is_empty() {
                            model.push_history(note);
                        } else {
                            let owners: Vec<String> = model.leases.keys().cloned().collect();
                            for o in owners {
                                model.push_deferred(&o, note.clone());
                            }
                        }
                    } else if let Some(lease) = model.leases.get(&owner).cloned() {
                        if let Some(rule) = lease.tier2.iter().find(|r| r.app_id == app) {
                            if !policy_quiet {
                                let mut note = note;
                                note.chime_only = rule.chime_only;
                                if rule.chime_only {
                                    if model.chime_only_ids.len() >= HISTORY {
                                        model.chime_only_ids.pop_front();
                                    }
                                    model.chime_only_ids.push_back(id);
                                }
                                model.push_history(note);
                            } else {
                                model.push_deferred(&owner, note);
                            }
                        } else {
                            model.push_deferred(&owner, note);
                        }
                    } else {
                        model.push_history(note);
                    }
                    (status::OK, id)
                }
            } else {
                (status::NOT_AN_APP, 0)
            };
            assert_eq!((got_st, got_id), (exp_st, exp_id), "step {step} POST mismatch");
        } else if choice < 38 {
            // WITHDRAW (only owner uid can withdraw)
            let caller = POSTERS[rng.gen_range(POSTERS.len())];
            let target_id = if !model.history.is_empty() && rng.gen_range(3) != 0 {
                model.history[rng.gen_range(model.history.len())].id
            } else {
                model.next_id + 5
            };
            let got = shared.withdraw(caller, target_id);
            let mut removed_def = false;
            for (items, _) in model.deferred.values_mut() {
                if let Some(pos) = items.iter().position(|n| n.id == target_id && n.uid == caller) {
                    items.remove(pos);
                    removed_def = true;
                }
            }
            let exp = if let Some(pos) = model
                .history
                .iter()
                .position(|n| n.id == target_id && n.uid == caller)
            {
                model.history.remove(pos);
                model.chime_only_ids.retain(|&x| x != target_id);
                status::OK
            } else if removed_def {
                status::OK
            } else {
                status::NOT_YOURS
            };
            assert_eq!(got, exp, "step {step} WITHDRAW mismatch");
        } else if choice < 54 {
            // ACT (reply-grant single-spend + wrong-uid/wrong-action/wrong-caller checks)
            let by = if rng.gen_range(5) == 0 { ALICE_MAIL } else { FORUM_UID };
            let target = model
                .history
                .iter()
                .find(|n| !n.actions.is_empty())
                .cloned();
            let (id, action, owner_uid, valid_act) = match target {
                Some(n) if rng.gen_range(4) != 0 => {
                    let a = n.actions[rng.gen_range(n.actions.len())].clone();
                    (n.id, a, n.uid, true)
                }
                Some(n) => (n.id, "bogus".to_string(), n.uid, false),
                None => (model.next_id + 10, "reply".to_string(), ALICE_MAIL, false),
            };
            let bad_token = rng.gen_range(4) == 0;
            let token = if bad_token {
                gate.mint(BOB_CHAT, kind::GRANTED)
            } else {
                gate.mint(owner_uid, kind::GRANTED)
            };
            let got = shared.act(
                by,
                Act {
                    id,
                    action: action.clone(),
                    token,
                },
                now,
            );

            let exp = if by != FORUM_UID {
                status::NOT_ALLOWED
            } else if !model.history.iter().any(|n| n.id == id) || !for_forums_person(owner_uid) {
                status::NOT_YOURS
            } else if !valid_act {
                status::MALFORMED
            } else if bad_token && owner_uid != BOB_CHAT {
                status::NO_PRESS
            } else {
                model
                    .raisable
                    .retain(|(_, _, at)| model.clock_ms.saturating_sub(*at) < RAISE_MS);
                if !model.chime_only_ids.contains(&id) {
                    model.raisable.push((owner_uid, id, model.clock_ms));
                }
                status::NOT_RUNNING
            };
            assert_eq!(got, exp, "step {step} ACT mismatch");

            if got == status::NOT_RUNNING {
                // Single-spend: replaying the same token must return NO_PRESS.
                assert_eq!(
                    shared.act(by, Act { id, action, token }, now),
                    status::NO_PRESS
                );
            }
        } else if choice < 66 {
            // RAISE (single-use + RAISE_MS expiry + ChimeOnly block + cross-uid refusal)
            let caller = POSTERS[rng.gen_range(POSTERS.len())];
            let id = if let Some(&(_, rid, _)) = model.raisable.first() {
                rid
            } else if let Some(&cid) = model.chime_only_ids.front() {
                cid
            } else {
                1
            };
            let got = shared.raise(caller, id, now);
            let exp = if model.chime_only_ids.contains(&id) {
                status::NOT_ALLOWED
            } else {
                model
                    .raisable
                    .retain(|(_, _, at)| model.clock_ms.saturating_sub(*at) < RAISE_MS);
                if let Some(pos) = model
                    .raisable
                    .iter()
                    .position(|(u, nid, _)| *u == caller && *nid == id)
                {
                    model.raisable.remove(pos);
                    expected_raises.push(caller);
                    status::OK
                } else {
                    status::NOT_ALLOWED
                }
            };
            assert_eq!(got, exp, "step {step} RAISE mismatch");
            assert_eq!(gate.raised(), expected_raises);
        } else if choice < 80 {
            // GAME_MODE_LEASE / RELEASE / SWEEP
            model.prune_expired();
            let sub = rng.gen_range(3);
            let caller = if rng.gen_range(6) == 0 { ALICE_MAIL } else { MODERAMEN_UID };
            let owner = if rng.gen_range(2) == 0 { "alice" } else { "bob" };
            if sub == 0 {
                let lease_id = if rng.gen_range(6) == 0 { 0 } else { (step as u64) + 1 };
                let ttl_ms = match rng.gen_range(4) {
                    0 => 0,
                    1 => 1000,
                    2 => 20_000,
                    _ => 7_000,
                };
                let tier2 = if rng.gen_range(2) == 0 {
                    vec![Tier2Entry {
                        app_id: "org.atrium.calendar".into(),
                        chime_only: rng.gen_range(2) == 0,
                    }]
                } else {
                    vec![]
                };
                let got = shared.game_mode_lease(
                    caller,
                    1,
                    GameModeLeaseReq {
                        lease_id,
                        owner: owner.into(),
                        ttl_ms,
                        tier2_allow: tier2.clone(),
                    },
                    now,
                );
                let exp = if caller != MODERAMEN_UID {
                    (status::NOT_ALLOWED, 0)
                } else if lease_id == 0 {
                    (status::MALFORMED, 0)
                } else if !model.leases.contains_key(owner) && model.leases.len() >= DEFERRED_OWNERS_MAX {
                    (status::RATE_LIMITED, 0)
                } else {
                    let eff_ttl = if ttl_ms == 0 {
                        GAME_MODE_DEFAULT_TTL_MS
                    } else {
                        ttl_ms.clamp(GAME_MODE_MIN_TTL_MS, GAME_MODE_MAX_TTL_MS)
                    };
                    model.leases.insert(
                        owner.into(),
                        ModelLease {
                            lease_id,
                            expires_at_ms: model.clock_ms + eff_ttl,
                            tier2,
                        },
                    );
                    (status::OK, lease_id)
                };
                assert_eq!(got, exp, "step {step} GAME_MODE_LEASE mismatch");
            } else if sub == 1 {
                let lid = model.leases.get(owner).map_or(0, |l| l.lease_id);
                let got = shared.game_mode_release(
                    caller,
                    GameModeReleaseReq {
                        lease_id: lid,
                        owner: owner.into(),
                    },
                    now,
                );
                let exp = if caller != MODERAMEN_UID {
                    (status::NOT_ALLOWED, 0)
                } else {
                    if model
                        .leases
                        .get(owner)
                        .is_some_and(|l| lid == 0 || l.lease_id == lid)
                    {
                        model.release_owner_hold(owner);
                    }
                    (status::OK, lid)
                };
                assert_eq!(got, exp, "step {step} GAME_MODE_RELEASE mismatch");
            } else {
                shared.sweep_expired(now);
            }
            assert_eq!(
                shared.has_active_game_mode("alice", now),
                model.leases.contains_key("alice")
            );
            assert_eq!(
                shared.blocks_reminder("alice", "org.atrium.calendar", now),
                model
                    .leases
                    .get("alice")
                    .is_some_and(|l| !l.tier2.iter().any(|r| r.app_id == "org.atrium.calendar"))
            );
        } else if choice < 92 {
            // Advance clock (crossing quiet midnight wraparound, rate-limit refill, RAISE_MS, lease TTL)
            let dt = match rng.gen_range(4) {
                0 => 12_000,  // 12s: refills 1.0 token cleanly
                1 => 6_000,   // 6s: lease expiry
                2 => 30_000,  // 30s
                _ => 120_000, // 120s: > RAISE_MS
            };
            model.clock_ms += dt;
            let mins = (model.clock_ms / 60_000) as u32;
            let total_mins = (23 * 60 + 30) + mins;
            let wd = ((total_mins / 1440) % 7) as u8;
            let mod_min = (total_mins % 1440) as u16;
            model.wall_clock = LocalClock {
                weekday: wd,
                minute_of_day: mod_min,
            };
            shared.set_clock(Some(model.wall_clock));

            // Occasionally update QuietPolicy (with midnight wraparound & weekends).
            if rng.gen_range(3) == 0 {
                let mut qp = QuietPolicy::default();
                if rng.gen_range(2) == 0 {
                    qp.set_persona(
                        Some("work".into()),
                        QuietWindow {
                            dnd: false,
                            window: Some((22 * 60, 7 * 60)),
                            weekends: true,
                        },
                    );
                }
                if rng.gen_range(5) == 0 {
                    qp.system.dnd = true;
                }
                model.quiet = qp.clone();
                shared.set_quiet_policy(Some(qp));
            }
        } else {
            // Pure invariants: quiet window math, lock-screen redaction, wire codecs.
            verify_quiet_window_oracle(&mut rng);
            let parsed = QuietPolicy::parse(
                "# header\nsystem 23:00-06:00\npersona=work 19:00-07:00 weekends\n",
            )
            .unwrap();
            assert!(parsed.is_quiet(Some("work"), LocalClock::new(0, 23, 30).unwrap()));
            assert!(parsed.is_quiet(Some("work"), LocalClock::new(1, 6, 30).unwrap()));
            assert!(!parsed.is_quiet(None, LocalClock::new(1, 12, 0).unwrap()));
            assert!(QuietPolicy::parse("persona=Work 19:00-07:00").is_err());

            let sensitive = Notification {
                id: 7,
                app: "org.atrium.calendar".into(),
                user: "alice".into(),
                urgency: proto::urgency::HIGH,
                title: "Private Board Call".into(),
                body: "Secret PIN 9999".into(),
                at_ms: 1000,
                actions: vec![Action {
                    id: "snooze".into(),
                    label: "Snooze".into(),
                }],
                uid: ALICE_WORK_CAL,
                persona: Some("work".into()),
            };
            let red1 = redact_for_lock_screen(sensitive.clone(), 1);
            assert_eq!(red1.title, REDACTED_REMINDER_TITLE);
            assert!(red1.body.is_empty() && red1.actions.is_empty());
            assert_eq!(red1.urgency, proto::urgency::LOW);
            let red3 = redact_for_lock_screen(sensitive, 3);
            assert_eq!(red3.title, "3 reminders");
            assert!(red3.body.is_empty() && red3.actions.is_empty());

            // Wire roundtrips for ReminderPost, SnoozeReminder, Withdraw, Event::Seat.
            let rp = ReminderPost {
                due_ms: 12345,
                title: "Sync".into(),
                location: "Room 1".into(),
                body: "Notes".into(),
            };
            assert_eq!(
                postcard::from_bytes::<ReminderPost>(&postcard::to_stdvec(&rp).unwrap()).unwrap(),
                rp
            );
            let sr = SnoozeReminder {
                id: 9,
                duration_secs: MIN_SNOOZE_SECS,
            };
            assert_eq!(
                postcard::from_bytes::<SnoozeReminder>(&postcard::to_stdvec(&sr).unwrap()).unwrap(),
                sr
            );
            const { assert!(MAX_SNOOZE_SECS >= MIN_SNOOZE_SECS) };
            let _ = op::EV;
            let _ = postcard::to_stdvec(&Withdraw { id: 1 }).unwrap();
            let _ = postcard::to_stdvec(&Event::Seat(SeatState::ActiveLocked)).unwrap();
        }
    }
}

#[test]
fn state_machine_praeco_notifications_quiet_and_grants() {
    for seed in [
        0x94a3_0001_c001_0001,
        0x94a3_0002_c002_0002,
        0x94a3_0003_c003_0003,
        0x94a3_0004_c004_0004,
    ] {
        run_pure_model(seed, 200);
    }
}

#[test]
fn state_machine_praeco_seat_redaction_and_reminders() {
    // Host stateful test covering authoritative seat files (missing, other user,
    // unlocked, locked, corrupt lock file), quiet-hours file fail-closed, and
    // Mailbox reminder delivery + Game Mode gating.
    let dir = TempDir::new("seat-reminders");
    let reg = dir.path.join("app-registry");
    let seat_path = dir.path.join("active-session");
    let lock_path = seat::locked_path(&seat_path);
    let quiet_path = dir.path.join("quiet.policy");

    fs::write(
        &reg,
        "1001 alice org.atrium.calendar\n\
         50001 alice org.atrium.calendar persona=work\n\
         1002 bob org.atrium.calendar\n",
    )
    .unwrap();

    let mailbox = Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat_path.clone(),
        Some(quiet_path.clone()),
    );
    let mut rng = Xorshift64::new(0x5ea7_cafe_9988_7766);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SeatM {
        Missing,
        Malformed,
        Bob,
        AliceUnlocked,
        AliceLocked,
        AliceCorruptLock,
    }

    let mut quiet_corrupt = false;
    let mut work_quiet = false;

    for step in 0..80 {
        let seat_m = match rng.gen_range(6) {
            0 => {
                let _ = fs::remove_file(&seat_path);
                let _ = fs::remove_file(&lock_path);
                SeatM::Missing
            }
            1 => {
                fs::write(&seat_path, [0xff, 0x00]).unwrap();
                SeatM::Malformed
            }
            2 => {
                fs::write(&seat_path, "bob\n").unwrap();
                let _ = fs::remove_file(&lock_path);
                SeatM::Bob
            }
            3 => {
                fs::write(&seat_path, "alice\n").unwrap();
                let _ = fs::remove_file(&lock_path);
                SeatM::AliceUnlocked
            }
            4 => {
                fs::write(&seat_path, "alice\n").unwrap();
                fs::write(&lock_path, "alice\n").unwrap();
                SeatM::AliceLocked
            }
            _ => {
                fs::write(&seat_path, "alice\n").unwrap();
                fs::write(&lock_path, "alice\nbob\n").unwrap();
                SeatM::AliceCorruptLock
            }
        };

        if rng.gen_range(3) == 0 {
            quiet_corrupt = rng.gen_range(2) == 0;
            if quiet_corrupt {
                fs::write(&quiet_path, "garbled policy\n").unwrap();
                work_quiet = true;
            } else {
                work_quiet = rng.gen_range(2) == 0;
                if work_quiet {
                    fs::write(&quiet_path, "persona=work 22:00-07:00\n").unwrap();
                } else {
                    let _ = fs::remove_file(&quiet_path);
                }
            }
        }
        mailbox.set_clock(LocalClock::new(0, 23, 0));

        let expected_seat = match seat_m {
            SeatM::Missing | SeatM::Malformed => SeatState::Unavailable,
            SeatM::Bob => SeatState::OtherUser,
            SeatM::AliceUnlocked => SeatState::ActiveUnlocked,
            SeatM::AliceLocked | SeatM::AliceCorruptLock => SeatState::ActiveLocked,
        };
        assert_eq!(mailbox.seat_state("alice"), expected_seat, "step {step}");

        let post = ReminderPost {
            due_ms: 1000,
            title: "1:1".into(),
            location: "Room 5".into(),
            body: "Confidential".into(),
        };

        let st_work = mailbox.deliver_detailed(50_001, step as u64 + 1, &post);
        let exp_work = if !expected_seat.is_active_owner() {
            status::NOT_ALLOWED
        } else if quiet_corrupt || work_quiet {
            status::QUIET
        } else {
            status::NOT_RUNNING
        };
        assert_eq!(st_work, exp_work, "step {step} work deliver");

        let st_pers = mailbox.deliver_detailed(1001, step as u64 + 1000, &post);
        let exp_pers = if !expected_seat.is_active_owner() {
            status::NOT_ALLOWED
        } else if quiet_corrupt {
            status::QUIET
        } else {
            status::NOT_RUNNING
        };
        assert_eq!(st_pers, exp_pers, "step {step} personal deliver");
    }
}

#[test]
fn miri_smoke_praeco_state_machine() {
    // Fast (< 5s under Miri) deterministic smoke exercising QuietPolicy,
    // midnight wraparound, Game Mode leases & Tier 2/ChimeOnly raise blocking,
    // reply-grant single-spend, rate limiting, and lock-screen redaction
    // without OS socket/O_NONBLOCK syscalls.
    run_pure_model(0x94a3_cafe_5678_1234, 25);

    // Explicit midnight wraparound boundary check: 22:00-07:00.
    let w = QuietWindow {
        dnd: false,
        window: Some((22 * 60, 7 * 60)),
        weekends: false,
    };
    assert!(!w.is_quiet(LocalClock::new(0, 21, 59).unwrap()));
    assert!(w.is_quiet(LocalClock::new(0, 22, 0).unwrap()));
    assert!(w.is_quiet(LocalClock::new(1, 0, 0).unwrap()));
    assert!(w.is_quiet(LocalClock::new(1, 6, 59).unwrap()));
    assert!(!w.is_quiet(LocalClock::new(1, 7, 0).unwrap()));

    // Bounded Game Mode owner cap (DEFERRED_OWNERS_MAX = 16).
    let shared = Shared::new(Box::new(resolve_uid), vec![FORUM_UID]);
    shared.set_moderamen_uid(Some(MODERAMEN_UID));
    let now = Instant::now();
    for i in 0..DEFERRED_OWNERS_MAX {
        let req = GameModeLeaseReq {
            lease_id: (i + 1) as u64,
            owner: format!("user{i}"),
            ttl_ms: 8_000,
            tier2_allow: vec![],
        };
        assert_eq!(shared.game_mode_lease(MODERAMEN_UID, 1, req, now).0, status::OK);
    }
    let overflow = GameModeLeaseReq {
        lease_id: 99,
        owner: "overflow_user".into(),
        ttl_ms: 8_000,
        tier2_allow: vec![],
    };
    assert_eq!(
        shared.game_mode_lease(MODERAMEN_UID, 1, overflow, now),
        (status::RATE_LIMITED, 0)
    );
}
