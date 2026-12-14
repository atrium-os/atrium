//! Deterministic Xorshift64-driven stateful property tests for `arca-store`.
//!
//! Models lock-state transitions (`FreshlyOpened`, `Unlocked`, `LockedAfterUnlock`),
//! class key eviction (`AfterFirstUnlock`, `WhileUnlocked`, `VerifyEachUse`),
//! cross-persona / cross-recipient isolation, deletion/forget persistence,
//! and reopen recovery across multiple seeds.

use arca_store::{
    Access, Class, Error, ItemId, Kind, LockState, NewItem, Provenance, Recipient, RootKey,
    Scheme, Store, UserVerified,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelLockState {
    FreshlyOpened,
    Unlocked,
    LockedAfterUnlock,
}

#[derive(Clone, Debug)]
struct ModelItem {
    id: ItemId,
    persona_idx: usize,
    recipient_idx: usize,
    class: Class,
    account: String,
    value: Vec<u8>,
}

struct StoreModel {
    lock_state: ModelLockState,
    live: Vec<ModelItem>,
    tombstones: Vec<ModelItem>,
    seq: u64,
}

impl StoreModel {
    fn new() -> Self {
        Self {
            lock_state: ModelLockState::Unlocked,
            live: Vec::new(),
            tombstones: Vec::new(),
            seq: 0,
        }
    }

    fn expected_lock_state(&self) -> LockState {
        match self.lock_state {
            ModelLockState::FreshlyOpened => LockState::Sealed,
            ModelLockState::Unlocked => LockState::Unlocked,
            ModelLockState::LockedAfterUnlock => LockState::Locked,
        }
    }
}

fn test_personas() -> [&'static str; 2] {
    ["personal", "work"]
}

fn test_recipients() -> [Recipient; 3] {
    [
        Recipient::endpoint(Scheme::Https, "mail.example", 443, None).unwrap(),
        Recipient::endpoint(Scheme::Https, "vault.example", 8443, Some("portal.example")).unwrap(),
        Recipient::app([0x5a; 32], "org.atrium.notes").unwrap(),
    ]
}

fn root(b: u8) -> RootKey {
    RootKey::from_bytes(&[b; 32]).unwrap()
}

fn check_release_item(
    store: &Store,
    lock_state: ModelLockState,
    item: &ModelItem,
    personas: &[&str],
    recipients: &[Recipient],
    verified: bool,
) {
    let who = Access {
        persona: personas[item.persona_idx],
        recipient: &recipients[item.recipient_idx],
    };
    let proof = verified.then(UserVerified::vouched_by_vestibulum);
    let res = store.release(&item.id, &who, proof);

    match lock_state {
        ModelLockState::FreshlyOpened => {
            // In Sealed state, no groups are loaded into memory; release fails closed with Denied
            // (and write/forget paths fail with Error::Locked).
            assert!(
                matches!(res, Err(Error::Denied)),
                "expected Denied on FreshlyOpened release for {:?}, got {res:?}",
                item.class
            );
        }
        ModelLockState::LockedAfterUnlock => match item.class {
            Class::AfterFirstUnlock => {
                let (meta, val) = res.expect("AfterFirstUnlock must release while LockedAfterUnlock");
                assert_eq!(meta.id, item.id);
                assert_eq!(meta.class, Class::AfterFirstUnlock);
                assert_eq!(meta.account, item.account);
                assert_eq!(val.as_ref(), item.value.as_slice());
            }
            Class::WhileUnlocked | Class::VerifyEachUse => {
                // Evicted from in-memory groups/by_item on lock().
                assert!(
                    matches!(res, Err(Error::Denied)),
                    "expected evicted Denied for {:?} in LockedAfterUnlock, got {res:?}",
                    item.class
                );
            }
        },
        ModelLockState::Unlocked => match item.class {
            Class::AfterFirstUnlock | Class::WhileUnlocked => {
                let (meta, val) = res.expect("AFU/WU must release while Unlocked");
                assert_eq!(meta.id, item.id);
                assert_eq!(meta.class, item.class);
                assert_eq!(meta.account, item.account);
                assert_eq!(val.as_ref(), item.value.as_slice());
            }
            Class::VerifyEachUse => {
                if verified {
                    let (meta, val) = res.expect("VerifyEachUse with UserVerified must release");
                    assert_eq!(meta.id, item.id);
                    assert_eq!(meta.class, Class::VerifyEachUse);
                    assert_eq!(meta.account, item.account);
                    assert_eq!(val.as_ref(), item.value.as_slice());
                } else {
                    assert!(
                        matches!(res, Err(Error::NeedsVerification)),
                        "expected NeedsVerification without proof, got {res:?}"
                    );
                }
            }
        },
    }
}

fn check_cross_isolation(
    store: &Store,
    item: &ModelItem,
    personas: &[&str],
    recipients: &[Recipient],
    verified: bool,
) {
    let other_persona = personas[1 - item.persona_idx];
    let cross_persona_who = Access {
        persona: other_persona,
        recipient: &recipients[item.recipient_idx],
    };
    let proof_p = verified.then(UserVerified::vouched_by_vestibulum);
    assert!(
        matches!(store.release(&item.id, &cross_persona_who, proof_p), Err(Error::Denied)),
        "cross-persona release must always return Denied"
    );

    for (r_idx, r) in recipients.iter().enumerate() {
        if r_idx == item.recipient_idx {
            continue;
        }
        let cross_recip_who = Access {
            persona: personas[item.persona_idx],
            recipient: r,
        };
        let proof_r = verified.then(UserVerified::vouched_by_vestibulum);
        assert!(
            matches!(store.release(&item.id, &cross_recip_who, proof_r), Err(Error::Denied)),
            "cross-recipient release must always return Denied"
        );
    }
}

fn verify_all_invariants(
    store: &mut Store,
    model: &StoreModel,
    personas: &[&str],
    recipients: &[Recipient],
) {
    assert_eq!(store.state(), model.expected_lock_state());

    // 1. Check write-side class locking invariants directly via side-effect-free Error::Locked checks.
    match model.lock_state {
        ModelLockState::FreshlyOpened => {
            for c in Class::ALL {
                let err = store.add(NewItem {
                    persona: personas[0],
                    recipient: recipients[0].clone(),
                    class: c,
                    kind: Kind::Password,
                    provenance: Provenance::UserTyped,
                    account: "probe",
                    scope: b"",
                    value: b"probe",
                });
                assert!(
                    matches!(err, Err(Error::Locked)),
                    "FreshlyOpened add({c:?}) must return Err(Error::Locked), got {err:?}"
                );
            }
            let f_err = store.forget(&Access {
                persona: personas[0],
                recipient: &recipients[0],
            });
            assert!(matches!(f_err, Err(Error::Locked)));
        }
        ModelLockState::LockedAfterUnlock => {
            for c in [Class::WhileUnlocked, Class::VerifyEachUse] {
                let err = store.add(NewItem {
                    persona: personas[0],
                    recipient: recipients[0].clone(),
                    class: c,
                    kind: Kind::Password,
                    provenance: Provenance::UserTyped,
                    account: "probe",
                    scope: b"",
                    value: b"probe",
                });
                assert!(
                    matches!(err, Err(Error::Locked)),
                    "LockedAfterUnlock add({c:?}) must return Err(Error::Locked), got {err:?}"
                );
            }
            let f_err = store.forget(&Access {
                persona: personas[0],
                recipient: &recipients[0],
            });
            assert!(matches!(f_err, Err(Error::Locked)));
        }
        ModelLockState::Unlocked => {}
    }

    // 2. Check list invariants across all (persona, recipient) pairs.
    for (p_idx, p) in personas.iter().enumerate() {
        for (r_idx, r) in recipients.iter().enumerate() {
            let who = Access {
                persona: p,
                recipient: r,
            };
            let listed = store.list(&who).expect("list must succeed in every state");
            let mut got_ids: Vec<ItemId> = listed.iter().map(|m| m.id).collect();
            got_ids.sort();

            let mut expected_ids: Vec<ItemId> = model
                .live
                .iter()
                .filter(|it| {
                    it.persona_idx == p_idx
                        && it.recipient_idx == r_idx
                        && match model.lock_state {
                            ModelLockState::FreshlyOpened => false,
                            ModelLockState::LockedAfterUnlock => {
                                it.class == Class::AfterFirstUnlock
                            }
                            ModelLockState::Unlocked => true,
                        }
                })
                .map(|it| it.id)
                .collect();
            expected_ids.sort();
            assert_eq!(
                got_ids, expected_ids,
                "list mismatch for ({p}, {r_idx}) in {:?}",
                model.lock_state
            );

            for tomb in &model.tombstones {
                assert!(
                    !got_ids.contains(&tomb.id),
                    "deleted/forgotten item {:?} reappeared in list",
                    tomb.id
                );
            }
        }
    }

    // 3. Check release invariants + cross-persona/cross-recipient isolation for every live item.
    for item in &model.live {
        check_release_item(store, model.lock_state, item, personas, recipients, false);
        check_release_item(store, model.lock_state, item, personas, recipients, true);
        check_cross_isolation(store, item, personas, recipients, false);
        check_cross_isolation(store, item, personas, recipients, true);
    }

    // 4. Check deleted/forgotten items NEVER become releasable again.
    for tomb in &model.tombstones {
        let who = Access {
            persona: personas[tomb.persona_idx],
            recipient: &recipients[tomb.recipient_idx],
        };
        assert!(
            matches!(
                store.release(&tomb.id, &who, Some(UserVerified::vouched_by_vestibulum())),
                Err(Error::Denied)
            ),
            "tombstone item {:?} must remain Denied",
            tomb.id
        );
    }
}

fn run_seed(seed: u64, steps: usize) {
    let dir = tempfile::tempdir().unwrap();
    let personas = test_personas();
    let recipients = test_recipients();
    let good_root = root(0x2a);
    let wrong_root = root(0x99);

    let mut rng = Xorshift64::new(seed);
    let mut store = Store::create(dir.path(), "alice", &good_root).unwrap();
    let mut model = StoreModel::new();

    verify_all_invariants(&mut store, &model, &personas, &recipients);

    for step in 0..steps {
        let op = rng.gen_range(100);
        if op < 24 {
            // Add
            let persona_idx = rng.gen_range(personas.len());
            let recipient_idx = rng.gen_range(recipients.len());
            let class = Class::ALL[rng.gen_range(Class::ALL.len())];
            let val_len = 1 + rng.gen_range(64);
            let value = rng.gen_bytes(val_len);
            let seq = model.seq;
            model.seq += 1;
            let account = format!("acct-{seed}-{step}-{seq}");

            let res = store.add(NewItem {
                persona: personas[persona_idx],
                recipient: recipients[recipient_idx].clone(),
                class,
                kind: match class {
                    Class::AfterFirstUnlock => Kind::Cookie,
                    Class::WhileUnlocked => Kind::Password,
                    Class::VerifyEachUse => Kind::ApiKey,
                },
                provenance: Provenance::UserTyped,
                account: &account,
                scope: b"state-machine",
                value: &value,
            });

            let can_add = match model.lock_state {
                ModelLockState::FreshlyOpened => false,
                ModelLockState::LockedAfterUnlock => class == Class::AfterFirstUnlock,
                ModelLockState::Unlocked => true,
            };

            if can_add {
                let meta = res.unwrap_or_else(|e| panic!("add failed at step {step}: {e}"));
                assert_eq!(meta.class, class);
                assert_eq!(meta.persona, personas[persona_idx]);
                assert_eq!(meta.recipient, recipients[recipient_idx]);
                model.live.push(ModelItem {
                    id: meta.id,
                    persona_idx,
                    recipient_idx,
                    class,
                    account,
                    value,
                });
            } else {
                assert!(
                    matches!(res, Err(Error::Locked)),
                    "expected Err(Error::Locked) for add({class:?}) in {:?}, got {res:?}",
                    model.lock_state
                );
            }
        } else if op < 44 {
            // Release(verified=false or true)
            if !model.live.is_empty() {
                let idx = rng.gen_range(model.live.len());
                let verified = rng.gen_range(2) == 1;
                let item = &model.live[idx];
                check_release_item(&store, model.lock_state, item, &personas, &recipients, verified);
            }
        } else if op < 56 {
            // CrossPersonaRelease / CrossRecipientRelease
            if !model.live.is_empty() {
                let idx = rng.gen_range(model.live.len());
                let verified = rng.gen_range(2) == 1;
                let item = &model.live[idx];
                check_cross_isolation(&store, item, &personas, &recipients, verified);
            }
        } else if op < 66 {
            // List
            let p_idx = rng.gen_range(personas.len());
            let r_idx = rng.gen_range(recipients.len());
            let who = Access {
                persona: personas[p_idx],
                recipient: &recipients[r_idx],
            };
            let listed = store.list(&who).unwrap();
            let expected_count = model
                .live
                .iter()
                .filter(|it| {
                    it.persona_idx == p_idx
                        && it.recipient_idx == r_idx
                        && match model.lock_state {
                            ModelLockState::FreshlyOpened => false,
                            ModelLockState::LockedAfterUnlock => {
                                it.class == Class::AfterFirstUnlock
                            }
                            ModelLockState::Unlocked => true,
                        }
                })
                .count();
            assert_eq!(listed.len(), expected_count);
        } else if op < 76 {
            // Delete
            if !model.live.is_empty() {
                let idx = rng.gen_range(model.live.len());
                let item = model.live[idx].clone();
                let who = Access {
                    persona: personas[item.persona_idx],
                    recipient: &recipients[item.recipient_idx],
                };
                let res = store.delete(&item.id, &who);
                let can_delete = match model.lock_state {
                    ModelLockState::FreshlyOpened => false,
                    ModelLockState::LockedAfterUnlock => item.class == Class::AfterFirstUnlock,
                    ModelLockState::Unlocked => true,
                };
                if can_delete {
                    res.expect("delete must succeed");
                    let removed = model.live.remove(idx);
                    model.tombstones.push(removed);
                } else {
                    assert!(matches!(res, Err(Error::Denied)));
                }
            }
        } else if op < 82 {
            // Forget
            let p_idx = rng.gen_range(personas.len());
            let r_idx = rng.gen_range(recipients.len());
            let who = Access {
                persona: personas[p_idx],
                recipient: &recipients[r_idx],
            };
            let res = store.forget(&who);
            if model.lock_state == ModelLockState::Unlocked {
                let expected = model
                    .live
                    .iter()
                    .filter(|it| it.persona_idx == p_idx && it.recipient_idx == r_idx)
                    .count();
                let removed_n = res.expect("forget while Unlocked must succeed");
                assert_eq!(removed_n, expected);
                let mut kept = Vec::with_capacity(model.live.len());
                for it in model.live.drain(..) {
                    if it.persona_idx == p_idx && it.recipient_idx == r_idx {
                        model.tombstones.push(it);
                    } else {
                        kept.push(it);
                    }
                }
                model.live = kept;
            } else {
                assert!(matches!(res, Err(Error::Locked)));
            }
        } else if op < 88 {
            // Lock
            store.lock();
            model.lock_state = match model.lock_state {
                ModelLockState::FreshlyOpened => ModelLockState::FreshlyOpened,
                ModelLockState::Unlocked | ModelLockState::LockedAfterUnlock => {
                    ModelLockState::LockedAfterUnlock
                }
            };
        } else if op < 94 {
            // Unlock (first probe wrong root key occasionally, must preserve state)
            if rng.gen_range(3) == 0 {
                assert!(matches!(store.unlock(&wrong_root), Err(Error::WrongRootKey)));
                assert_eq!(store.state(), model.expected_lock_state());
            }
            store.unlock(&good_root).expect("unlock with good root must succeed");
            model.lock_state = ModelLockState::Unlocked;
        } else {
            // Reopen: drop Store, Store::open, verify Sealed + Locked on all classes prior to unlock
            drop(store);
            store = Store::open(dir.path(), "alice").expect("reopen must succeed");
            model.lock_state = ModelLockState::FreshlyOpened;
            assert_eq!(store.state(), LockState::Sealed);
        }

        verify_all_invariants(&mut store, &model, &personas, &recipients);
    }

    // Final forced persistence check: Reopen -> verify Sealed/Locked -> Unlock -> verify all live
    // items and ensure no deleted/forgotten item ever returns.
    drop(store);
    let mut reopened = Store::open(dir.path(), "alice").unwrap();
    model.lock_state = ModelLockState::FreshlyOpened;
    verify_all_invariants(&mut reopened, &model, &personas, &recipients);

    reopened.unlock(&good_root).unwrap();
    model.lock_state = ModelLockState::Unlocked;
    verify_all_invariants(&mut reopened, &model, &personas, &recipients);
}

#[test]
fn state_machine_lock_eviction_isolation_and_persistence() {
    // 4 seeds x 150 steps = 600 randomized stateful operations plus final reopen checks.
    for seed in [
        0x5eed_0001_a4c4_0001,
        0x5eed_0002_b8d2_0002,
        0x5eed_0003_c9e3_0003,
        0x5eed_0004_d0f4_0004,
    ] {
        run_seed(seed, 150);
    }
}
