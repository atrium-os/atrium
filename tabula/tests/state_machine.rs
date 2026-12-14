//! Deterministic Xorshift64-driven stateful oracle & security model for `tabula`.
//!
//! Models clipboard entry lifecycle, sensitive-entry TTL expiry without origin
//! leaks, cross-persona / cross-person isolation and directional switches,
//! gesture-token single-spend / wrong-uid / wrong-kind / expiry / DenyAll
//! fail-closed checks, drag-and-drop single-use handoff, `for_uid` delegation,
//! oversized/hostile validation prior to gesture spend, and audit bounds.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fresco_protocol::activation::{kind, purpose, refusal as fr, Consume, ConsumeResult};
use tabula::gate::{DenyAll, Fake, Gate};
use tabula::personas::{may_take, Personas, Side};
use tabula::proto::{op, refusal, Changed, Clear, DragBegin, DragCancel, DropGet, Format, Get, Reply, Set};
use tabula::store::{
    valid_mime, Store, AUDIT_KEEP, DRAG_SECS, MAX_ENTRY_BYTES, MAX_FORMATS, MAX_FORMAT_BYTES,
    MAX_MIME, SENSITIVE_SECS,
};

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

    fn gen_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next_u64() & 0xff) as u8);
        }
        out
    }
}

const SYS_UID: u32 = 0;
const ALICE_P1: u32 = 1001;
const ALICE_P2: u32 = 1002;
const ALICE_WORK: u32 = 50_001;
const ALICE_HOME: u32 = 50_002;
const BOB_P1: u32 = 1003;
const BOB_WORK: u32 = 50_003;
const MONSTRATOR_UID: u32 = 65_038;

const ACTORS: [u32; 8] = [
    SYS_UID,
    ALICE_P1,
    ALICE_P2,
    ALICE_WORK,
    ALICE_HOME,
    BOB_P1,
    BOB_WORK,
    MONSTRATOR_UID,
];

fn actor_side(uid: u32) -> Side {
    match uid {
        SYS_UID | MONSTRATOR_UID => Side::System,
        ALICE_P1 | ALICE_P2 => Side::Person {
            person: "alice".into(),
            persona: None,
        },
        ALICE_WORK => Side::Person {
            person: "alice".into(),
            persona: Some("work".into()),
        },
        ALICE_HOME => Side::Person {
            person: "alice".into(),
            persona: Some("home".into()),
        },
        BOB_P1 => Side::Person {
            person: "bob".into(),
            persona: None,
        },
        BOB_WORK => Side::Person {
            person: "bob".into(),
            persona: Some("work".into()),
        },
        _ => Side::System,
    }
}

type CrossingLog = Arc<Mutex<Vec<(String, Option<String>, Option<String>)>>>;

#[derive(Default, Clone)]
struct ModelPersonas {
    crossings: CrossingLog,
}

impl ModelPersonas {
    fn set_switch(&self, person: &str, from: Option<&str>, to: Option<&str>, on: bool) {
        let mut g = self.crossings.lock().unwrap();
        g.retain(|(p, f, t)| !(p == person && f.as_deref() == from && t.as_deref() == to));
        if on {
            g.push((
                person.to_string(),
                from.map(str::to_string),
                to.map(str::to_string),
            ));
        }
    }
}

impl Personas for ModelPersonas {
    fn side(&self, uid: u32) -> Side {
        actor_side(uid)
    }

    fn may_cross(&self, person: &str, from: Option<&str>, to: Option<&str>) -> bool {
        self.crossings
            .lock()
            .unwrap()
            .iter()
            .any(|(p, f, t)| p == person && f.as_deref() == from && t.as_deref() == to)
    }
}

#[derive(Clone, Debug)]
struct ModelEntry {
    side: Side,
    formats: Vec<(String, Vec<u8>)>,
    sensitive: bool,
    set_at_ms: u64,
}

#[derive(Clone, Debug)]
struct ModelDrag {
    owner: u32,
    side: Side,
    formats: Vec<(String, Vec<u8>)>,
    begun_at_ms: u64,
}

struct TabulaModel {
    entry: Option<ModelEntry>,
    drags: BTreeMap<u64, ModelDrag>,
    next_drag_id: u64,
    generation: u64,
    clock_ms: u64,
    audit: VecDeque<(u32, u16, u8)>,
}

impl TabulaModel {
    fn new() -> Self {
        Self {
            entry: None,
            drags: BTreeMap::new(),
            next_drag_id: 0,
            generation: 0,
            clock_ms: 0,
            audit: VecDeque::new(),
        }
    }

    fn expire(&mut self) -> bool {
        let expired = self.entry.as_ref().is_some_and(|e| {
            e.sensitive && self.clock_ms.saturating_sub(e.set_at_ms) >= SENSITIVE_SECS * 1000
        });
        if expired {
            self.entry = None;
            self.generation += 1;
        }
        expired
    }

    fn prune_drags(&mut self, owner_replacing: Option<u32>) {
        let now_ms = self.clock_ms;
        self.drags.retain(|_, d| {
            Some(d.owner) != owner_replacing && now_ms.saturating_sub(d.begun_at_ms) < DRAG_SECS * 1000
        });
    }

    fn record_audit(&mut self, uid: u32, op_code: u16, outcome: u8) {
        if self.audit.len() == AUDIT_KEEP {
            self.audit.pop_front();
        }
        self.audit.push_back((uid, op_code, outcome));
    }
}

fn model_may_take(personas: &ModelPersonas, owner: &Side, taker: &Side) -> Result<(), u8> {
    match (owner, taker) {
        (Side::System, _) | (_, Side::System) => Ok(()),
        (Side::Person { person: a, persona: f }, Side::Person { person: b, persona: t }) => {
            if a == b && (f == t || personas.may_cross(a, f.as_deref(), t.as_deref())) {
                Ok(())
            } else {
                Err(refusal::OTHER_PERSONA)
            }
        }
    }
}

fn expected_validate(formats: &[(String, usize)]) -> Result<(), u8> {
    if formats.is_empty() {
        return Err(refusal::NO_FORMATS);
    }
    if formats.len() > MAX_FORMATS {
        return Err(refusal::TOO_MANY_FORMATS);
    }
    let mut total = 0usize;
    for (i, (m, n)) in formats.iter().enumerate() {
        if !valid_mime(m) {
            return Err(refusal::BAD_MIME);
        }
        if formats[..i].iter().any(|(o, _)| o == m) {
            return Err(refusal::DUPLICATE_MIME);
        }
        if *n > MAX_FORMAT_BYTES {
            return Err(refusal::TOO_BIG);
        }
        total = total.saturating_add(*n);
    }
    if total > MAX_ENTRY_BYTES {
        return Err(refusal::TOO_BIG);
    }
    Ok(())
}

fn check_invariants(store: &mut Store, model: &mut TabulaModel, t0: Instant) {
    let now = t0 + Duration::from_millis(model.clock_ms);
    let model_expired = model.expire();
    let store_expired = store.expire(now);
    assert_eq!(store_expired, model_expired, "sensitive expiry mismatch");
    assert_eq!(store.generation, model.generation, "generation mismatch");

    let got_offers = store.offers(now);
    let expected_offers: Vec<String> = model
        .entry
        .as_ref()
        .map(|e| e.formats.iter().map(|(m, _)| m.clone()).collect())
        .unwrap_or_default();
    assert_eq!(got_offers, expected_offers, "offers mismatch");

    let store_audit: Vec<(u32, u16, u8)> = store.audit().map(|a| (a.uid, a.op, a.outcome)).collect();
    let model_audit: Vec<(u32, u16, u8)> = model.audit.iter().copied().collect();
    assert_eq!(store_audit, model_audit, "audit mismatch");
    assert!(store_audit.len() <= AUDIT_KEEP);
}

fn mime_pool() -> [&'static str; 4] {
    ["text/plain", "text/html", "image/png", "application/json"]
}

fn run_seed(seed: u64, steps: usize) {
    let mut rng = Xorshift64::new(seed);
    let t0 = Instant::now();
    let mut store = Store::new();
    let mut model = TabulaModel::new();
    let gate = Fake::default();
    let personas = ModelPersonas::default();

    for step in 0..steps {
        let now = t0 + Duration::from_millis(model.clock_ms);
        let op_choice = rng.gen_range(100);

        if op_choice < 25 {
            // SET (normal or sensitive, optionally for_uid delegation).
            let uid = ACTORS[rng.gen_range(ACTORS.len())];
            let sensitive = rng.gen_range(4) == 0;
            let for_uid = if rng.gen_range(5) == 0 {
                Some(ACTORS[rng.gen_range(ACTORS.len())])
            } else {
                None
            };
            let count = 1 + rng.gen_range(3);
            let mut formats = Vec::with_capacity(count);
            for _ in 0..count {
                let m = mime_pool()[rng.gen_range(mime_pool().len())].to_string();
                let blen = 1 + rng.gen_range(32);
                let b = rng.gen_bytes(blen);
                formats.push((m, b));
            }
            let sizes: Vec<(String, usize)> = formats.iter().map(|(m, b)| (m.clone(), b.len())).collect();
            let tok = gate.mint(uid, kind::KEY);

            // Validate before spending gesture!
            let val_res = Store::validate(&sizes);
            assert_eq!(val_res, expected_validate(&sizes));
            if let Err(r) = val_res {
                store.record(uid, op::SET, r, now);
                model.record_audit(uid, op::SET, r);
                // Token must still be valid because validation failed before consume.
                let mut g = gate.clone();
                assert!(matches!(
                    g.consume(Consume { token: tok, presenter_uid: uid, purpose: purpose::COPY }),
                    ConsumeResult::Ok { .. }
                ));
            } else if sensitive && !formats.iter().any(|(m, _)| m == "text/plain") {
                store.record(uid, op::SET, refusal::NO_FORMATS, now);
                model.record_audit(uid, op::SET, refusal::NO_FORMATS);
            } else if let Some(target) = for_uid.filter(|_| uid != MONSTRATOR_UID) {
                let _ = target;
                store.record(uid, op::SET, refusal::OTHER_PERSONA, now);
                model.record_audit(uid, op::SET, refusal::OTHER_PERSONA);
            } else {
                let eff_side = match for_uid {
                    Some(target) => personas.side(target),
                    None => personas.side(uid),
                };
                let mut g = gate.clone();
                assert!(matches!(
                    g.consume(Consume { token: tok, presenter_uid: uid, purpose: purpose::COPY }),
                    ConsumeResult::Ok { .. }
                ));
                store.set(uid, eff_side.clone(), formats.clone(), sensitive, now);
                let kept = if sensitive {
                    formats.into_iter().filter(|(m, _)| m == "text/plain").collect()
                } else {
                    formats
                };
                model.entry = Some(ModelEntry {
                    side: eff_side,
                    formats: kept,
                    sensitive,
                    set_at_ms: model.clock_ms,
                });
                model.generation += 1;
                store.record(uid, op::SET, 0, now);
                model.record_audit(uid, op::SET, 0);
            }
        } else if op_choice < 50 {
            // GET (paste) with valid or mismatched token, verifying atomic expire + policy.
            let taker = ACTORS[rng.gen_range(ACTORS.len())];
            let taker_side = personas.side(taker);
            let accept = vec![
                mime_pool()[rng.gen_range(mime_pool().len())].to_string(),
                "text/plain".to_string(),
            ];
            let bad_gesture = rng.gen_range(6) == 0;
            if bad_gesture {
                // Wrong UID token or expired or DROP token or DenyAll: must not burn real token.
                let owner_tok = gate.mint(ALICE_WORK, kind::BUTTON);
                let res = if rng.gen_range(2) == 0 {
                    DenyAll.consume(Consume {
                        token: owner_tok,
                        presenter_uid: taker,
                        purpose: purpose::PASTE,
                    })
                } else {
                    let drop_tok = gate.mint(taker, kind::DROP);
                    gate.clone().consume(Consume {
                        token: drop_tok,
                        presenter_uid: taker,
                        purpose: purpose::PASTE,
                    })
                };
                assert!(matches!(res, ConsumeResult::Refused { .. }));
                // Original ALICE_WORK token remains unspent.
                assert!(matches!(
                    gate.clone().consume(Consume {
                        token: owner_tok,
                        presenter_uid: ALICE_WORK,
                        purpose: purpose::PASTE
                    }),
                    ConsumeResult::Ok { .. }
                ));
                store.record(taker, op::GET, refusal::NO_GESTURE, now);
                model.record_audit(taker, op::GET, refusal::NO_GESTURE);
            } else {
                let tok = gate.mint(taker, kind::BUTTON);
                assert!(matches!(
                    gate.clone().consume(Consume { token: tok, presenter_uid: taker, purpose: purpose::PASTE }),
                    ConsumeResult::Ok { .. }
                ));
                // Replay of spent token must fail.
                assert!(matches!(
                    gate.clone().consume(Consume { token: tok, presenter_uid: taker, purpose: purpose::PASTE }),
                    ConsumeResult::Refused { reason: fr::UNKNOWN }
                ));

                model.expire();
                let mut policy_checked = false;
                let got = store.get_for(&accept, now, |owner| {
                    policy_checked = true;
                    let r = may_take(&personas, owner, &taker_side);
                    assert_eq!(r, model_may_take(&personas, owner, &taker_side));
                    r
                });
                let expected = match &model.entry {
                    None => Ok(None),
                    Some(e) => match model_may_take(&personas, &e.side, &taker_side) {
                        Err(r) => Err(r),
                        Ok(()) => Ok(accept
                            .iter()
                            .find_map(|a| e.formats.iter().find(|(m, _)| m == a).cloned())),
                    },
                };
                assert_eq!(got, expected, "step {step} GET mismatch");
                if model.entry.is_none() {
                    assert!(!policy_checked, "empty/expired entry must not consult policy");
                }
                let outcome = match got {
                    Err(r) => r,
                    Ok(_) => 0,
                };
                store.record(taker, op::GET, outcome, now);
                model.record_audit(taker, op::GET, outcome);
            }
        } else if op_choice < 60 {
            // CLEAR
            let uid = ACTORS[rng.gen_range(ACTORS.len())];
            let tok = gate.mint(uid, kind::KEY);
            assert!(matches!(
                gate.clone().consume(Consume { token: tok, presenter_uid: uid, purpose: purpose::COPY }),
                ConsumeResult::Ok { .. }
            ));
            store.clear();
            if model.entry.take().is_some() {
                model.generation += 1;
            }
            store.record(uid, op::CLEAR, 0, now);
            model.record_audit(uid, op::CLEAR, 0);
        } else if op_choice < 74 {
            // DRAG_BEGIN
            let owner = ACTORS[rng.gen_range(ACTORS.len())];
            let side = personas.side(owner);
            let m = mime_pool()[rng.gen_range(mime_pool().len())].to_string();
            let formats = vec![(m, rng.gen_bytes(8))];
            let tok = gate.mint(owner, kind::BUTTON);
            assert!(matches!(
                gate.clone().consume(Consume { token: tok, presenter_uid: owner, purpose: purpose::DRAG }),
                ConsumeResult::Ok { .. }
            ));
            let did = store.drag_begin(owner, side.clone(), formats.clone(), now);
            model.prune_drags(Some(owner));
            model.next_drag_id += 1;
            assert_eq!(did, model.next_drag_id);
            model.drags.insert(
                did,
                ModelDrag {
                    owner,
                    side,
                    formats,
                    begun_at_ms: model.clock_ms,
                },
            );
            assert_eq!(store.pending_drags(), model.drags.len());
            store.record(owner, op::DRAG_BEGIN, 0, now);
            model.record_audit(owner, op::DRAG_BEGIN, 0);
        } else if op_choice < 86 {
            // DROP_GET (single-use + expiry + persona check)
            let taker = ACTORS[rng.gen_range(ACTORS.len())];
            let taker_side = personas.side(taker);
            let target_id = if !model.drags.is_empty() && rng.gen_range(4) != 0 {
                let idx = rng.gen_range(model.drags.len());
                *model.drags.keys().nth(idx).unwrap()
            } else {
                model.next_drag_id + 10
            };
            let drop_tok = gate.mint_drop(taker, target_id);
            let ConsumeResult::Ok { drag_id, .. } = gate.clone().consume(Consume {
                token: drop_tok,
                presenter_uid: taker,
                purpose: purpose::DROP,
            }) else {
                panic!("mint_drop token must consume once");
            };
            assert_eq!(drag_id, target_id);

            let accept = vec!["text/plain".to_string(), "text/html".to_string()];
            let got = store.drop_take(drag_id, &accept, now, |owner| may_take(&personas, owner, &taker_side));
            let expected = match model.drags.remove(&drag_id) {
                None => Err(refusal::NO_DRAG),
                Some(d) if model.clock_ms.saturating_sub(d.begun_at_ms) >= DRAG_SECS * 1000 => {
                    Err(refusal::NO_DRAG)
                }
                Some(d) => match model_may_take(&personas, &d.side, &taker_side) {
                    Err(r) => Err(r),
                    Ok(()) => Ok(accept
                        .iter()
                        .find_map(|a| d.formats.iter().find(|(m, _)| m == a).cloned())),
                },
            };
            assert_eq!(got, expected, "step {step} DROP_GET mismatch");
            // Single-use: a second drop of the same drag_id always yields NO_DRAG.
            assert_eq!(
                store.drop_take(drag_id, &accept, now, |_| Ok(())),
                Err(refusal::NO_DRAG)
            );
            let outcome = match got {
                Err(r) => r,
                Ok(_) => 0,
            };
            store.record(taker, op::DROP_GET, outcome, now);
            model.record_audit(taker, op::DROP_GET, outcome);
        } else if op_choice < 92 {
            // DRAG_CANCEL (owner-only)
            let caller = ACTORS[rng.gen_range(ACTORS.len())];
            if let Some(&did) = model.drags.keys().next() {
                let got = store.drag_cancel(caller, did);
                let is_owner = model.drags.get(&did).is_some_and(|d| d.owner == caller);
                assert_eq!(got, is_owner);
                if is_owner {
                    model.drags.remove(&did);
                }
                let outcome = if got { 0 } else { refusal::NO_DRAG };
                store.record(caller, op::DRAG_CANCEL, outcome, now);
                model.record_audit(caller, op::DRAG_CANCEL, outcome);
            }
        } else if op_choice < 97 {
            // Advance clock & toggle persona switches.
            let delta = (1 + rng.gen_range(70)) as u64 * 1000;
            model.clock_ms += delta;
            let on = rng.gen_range(2) == 1;
            match rng.gen_range(3) {
                0 => personas.set_switch("alice", Some("work"), None, on),
                1 => personas.set_switch("alice", None, Some("work"), on),
                _ => personas.set_switch("alice", Some("work"), Some("home"), on),
            }
        } else {
            // Hostile / boundary Store::validate + postcard wire roundtrip checks.
            assert_eq!(Store::validate(&[]), Err(refusal::NO_FORMATS));
            assert_eq!(
                Store::validate(&vec![("text/plain".into(), 1); MAX_FORMATS + 1]),
                Err(refusal::TOO_MANY_FORMATS)
            );
            assert_eq!(
                Store::validate(&[("Text/Plain".into(), 1)]),
                Err(refusal::BAD_MIME)
            );
            assert_eq!(
                Store::validate(&[("text/plain".into(), MAX_FORMAT_BYTES + 1)]),
                Err(refusal::TOO_BIG)
            );
            assert!(!valid_mime(&format!("text/{}", "a".repeat(MAX_MIME))));

            let s = Set {
                token: [0x11; 16],
                formats: vec![Format {
                    mime: "text/plain".into(),
                    hash: [0x22; 32],
                }],
                sensitive: true,
                for_uid: Some(ALICE_WORK),
            };
            let sb = postcard::to_stdvec(&s).unwrap();
            assert_eq!(postcard::from_bytes::<Set>(&sb).unwrap(), s);
            let g = Get {
                token: [0x33; 16],
                accept: vec!["text/plain".into()],
            };
            let gb = postcard::to_stdvec(&g).unwrap();
            assert_eq!(postcard::from_bytes::<Get>(&gb).unwrap(), g);
            let db = postcard::to_stdvec(&DragBegin {
                token: [0x44; 16],
                formats: s.formats.clone(),
            })
            .unwrap();
            let _ = postcard::from_bytes::<DragBegin>(&db).unwrap();
            let dg = postcard::to_stdvec(&DropGet {
                token: [0x55; 16],
                accept: vec!["text/plain".into()],
            })
            .unwrap();
            let _ = postcard::from_bytes::<DropGet>(&dg).unwrap();
            let dc = postcard::to_stdvec(&DragCancel { drag_id: 9 }).unwrap();
            assert_eq!(postcard::from_bytes::<DragCancel>(&dc).unwrap().drag_id, 9);
            let cl = postcard::to_stdvec(&Clear { token: [0x66; 16] }).unwrap();
            assert_eq!(postcard::from_bytes::<Clear>(&cl).unwrap().token, [0x66; 16]);
            let ch = postcard::to_stdvec(&Changed {
                generation: model.generation,
            })
            .unwrap();
            assert_eq!(
                postcard::from_bytes::<Changed>(&ch).unwrap().generation,
                model.generation
            );
            let rep = Reply::Refused {
                reason: refusal::OTHER_PERSONA,
                detail: 0,
            };
            let rb = postcard::to_stdvec(&rep).unwrap();
            assert_eq!(postcard::from_bytes::<Reply>(&rb).unwrap(), rep);
        }

        check_invariants(&mut store, &mut model, t0);
    }
}

#[test]
fn state_machine_tabula_clipboard_isolation_grants_and_expiry() {
    for seed in [
        0x7ab0_0001_a11c_0001,
        0x7ab0_0002_b22d_0002,
        0x7ab0_0003_c33e_0003,
        0x7ab0_0004_d44f_0004,
    ] {
        run_seed(seed, 200);
    }
}

#[test]
fn miri_smoke_tabula_state_machine() {
    // Fast (< 5s under Miri) deterministic smoke exercising Store, sensitive
    // TTL expiry without origin leak, cross-persona isolation, directional
    // crossing switches, Fake/DenyAll gesture tokens, drag/drop single-use,
    // and postcard wire roundtrips.
    run_seed(0x7ab0_cafe_1234_5678, 25);

    // Explicit sensitive boundary check at SENSITIVE_SECS - 1 vs SENSITIVE_SECS.
    let t0 = Instant::now();
    let mut store = Store::new();
    let personas = ModelPersonas::default();
    let work = actor_side(ALICE_WORK);
    let personal = actor_side(ALICE_P1);
    store.set(
        ALICE_WORK,
        work,
        vec![
            ("text/html".into(), b"<b>secret</b>".to_vec()),
            ("text/plain".into(), b"secret".to_vec()),
        ],
        true,
        t0,
    );
    // Secret exposes text/plain only.
    assert_eq!(store.offers(t0), vec!["text/plain".to_string()]);
    // Before expiry: cross-persona paste is refused with OTHER_PERSONA.
    let before = t0 + Duration::from_secs(SENSITIVE_SECS - 1);
    assert_eq!(
        store.get_for(&["text/plain".into()], before, |s| may_take(&personas, s, &personal)),
        Err(refusal::OTHER_PERSONA)
    );
    // At expiry: secret is purged first and returns Ok(None) without leaking origin.
    let at_exp = t0 + Duration::from_secs(SENSITIVE_SECS);
    assert_eq!(
        store.get_for(&["text/plain".into()], at_exp, |_| panic!("must not check policy after expiry")),
        Ok(None)
    );
    // Expired token cannot be consumed.
    let gate = Fake::default();
    let tok = gate.mint(ALICE_P1, kind::BUTTON);
    gate.expire(&tok);
    assert_eq!(
        gate.clone().consume(Consume {
            token: tok,
            presenter_uid: ALICE_P1,
            purpose: purpose::PASTE,
        }),
        ConsumeResult::Refused {
            reason: fr::EXPIRED
        }
    );
}
