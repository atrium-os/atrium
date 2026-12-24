//! Tessera volume keys (tessera-encryption.md §4.3, E2): a key loads into
//! the kernel keyring only for its unlocked owner and its exact scope, and
//! no op ever returns it.

use std::sync::{Arc, Mutex};

use arca_store::codec::{Reader, Writer};
use arcad::label::{parse_services, Label};
use arcad::proto::{op, status, volume_op};
use arcad::server::{State, MACHINE_PERSONA, MACHINE_USER};
use arcad::volume::MemKeyring;

const UUID: [u8; 16] = [0x5a; 16];

fn body(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.buf
}

fn dispensatord() -> Label {
    Label::Service("dispensatord".into())
}

fn setup() -> (tempfile::TempDir, State, Arc<Mutex<MemKeyring>>) {
    let d = tempfile::tempdir().unwrap();
    let mut s = State::new(d.path().into()).unwrap();
    s.open_machine().unwrap();
    for (u, b) in [("alice", 1u8), ("bob", 2)] {
        let r = s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str(u); w.raw(&[b; 32]); }));
        assert_eq!(r.status, status::OK);
    }
    let k = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(k.clone()));
    (d, s, k)
}

fn mint(s: &mut State, who: &Label, user: &str, persona: &str, uuid: [u8; 16]) -> (u8, Vec<u8>) {
    let r = s.handle(who, volume_op::VK_MINT, &body(|w| {
        w.str(user);
        w.str(persona);
        w.raw(&uuid);
        w.u64(0);
        w.str("Work stick, 64 GB");
    }));
    (r.status, r.body.bytes().to_vec())
}

fn load(s: &mut State, who: &Label, user: &str, persona: &str, key_id: &[u8], uuid: [u8; 16], group: u64) -> u8 {
    s.handle(who, volume_op::VK_LOAD, &body(|w| {
        w.str(user);
        w.str(persona);
        w.raw(key_id);
        w.raw(&uuid);
        w.u64(group);
    }))
    .status
}

fn owner_op(s: &mut State, op: u16, user: &str, persona: &str, key_id: &[u8]) -> (u8, Vec<u8>) {
    let r = s.handle(&dispensatord(), op, &body(|w| { w.str(user); w.str(persona); w.raw(key_id); }));
    (r.status, r.body.bytes().to_vec())
}

#[test]
fn mint_loads_the_key_and_no_reply_carries_it() {
    let (_d, mut s, k) = setup();
    let (st, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    assert_eq!(st, status::OK);
    assert_eq!(key_id.len(), 16);
    let (info, key) = k.lock().unwrap().loaded[0].clone();
    assert_eq!(info.key_id[..], key_id[..]);
    assert_eq!(info.uuid, UUID);
    assert_eq!(info.group, 0);
    assert_eq!(info.high_water, 0);
    assert_eq!(info.owner_label, "alice/work");
    assert_ne!(key, [0u8; 32]);

    // Unloaded, then loaded again: the same key.
    k.lock().unwrap().loaded.clear();
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::OK);
    assert_eq!(k.lock().unwrap().loaded[0].1, key);
    // Already loaded is fine.
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::OK);

    // Every op any caller has, with every body shape that names an item,
    // never returns the key's bytes.
    let callers = [
        dispensatord(),
        Label::Service("atrium-volumes".into()),
        Label::Service("vinculumd".into()),
        Label::App { user: "alice".into(), publisher: [3; 32], app_id: "org.example.files".into(), persona: None },
        Label::TrustedUi,
        Label::Vestibulum,
    ];
    let mut seen = Vec::new();
    for who in &callers {
        for o in 0u16..=0xff {
            for b in [
                key_id.clone(),
                body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); }),
                body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); w.raw(&UUID); w.u64(0); }),
                Vec::new(),
            ] {
                if o == volume_op::VK_FORGET {
                    continue; // would succeed after verification; covered below
                }
                let r = s.handle(who, o, &b);
                seen.push(r.body.bytes().to_vec());
            }
        }
    }
    for b in &seen {
        assert!(!b.windows(32).any(|w| w == key), "an op returned the key");
    }
}

#[test]
fn a_key_loads_only_for_its_unlocked_owner_and_exact_scope() {
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    k.lock().unwrap().loaded.clear();

    // Another person, another persona of the same person, another volume,
    // another group: refused, nothing loaded.
    assert_eq!(load(&mut s, &dispensatord(), "bob", "work", &key_id, UUID, 0), status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "personal", &key_id, UUID, 0), status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, [0x5b; 16], 0), status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 7), status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &[9u8; 16], UUID, 0), status::DENIED);
    assert!(k.lock().unwrap().loaded.is_empty());

    // Locked: LOCKED, nothing loaded; unlocked again: loads.
    let user = body(|w| w.str("alice"));
    assert_eq!(s.handle(&Label::Vestibulum, op::V_LOCK, &user).status, status::OK);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::LOCKED);
    assert_eq!(mint(&mut s, &dispensatord(), "alice", "work", UUID).0, status::LOCKED);
    assert!(k.lock().unwrap().loaded.is_empty());
    let unlock = body(|w| { w.str("alice"); w.raw(&[1; 32]); });
    assert_eq!(s.handle(&Label::Vestibulum, op::V_UNLOCK, &unlock).status, status::OK);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::OK);
    assert_eq!(k.lock().unwrap().loaded.len(), 1);
}

#[test]
fn only_the_volume_services_may_use_the_ops() {
    let (_d, mut s, k) = setup();
    for who in [
        Label::Service("vinculumd".into()),
        Label::Service("sigillumd".into()),
        Label::App { user: "alice".into(), publisher: [3; 32], app_id: "org.example.files".into(), persona: None },
        Label::Vestibulum,
        Label::TrustedUi,
        Label::Unknown,
    ] {
        let (st, _) = mint(&mut s, &who, "alice", "work", UUID);
        assert_ne!(st, status::OK, "{who:?} minted a volume key");
    }
    assert!(k.lock().unwrap().loaded.is_empty());
    let (st, _) = mint(&mut s, &Label::Service("atrium-volumes".into()), "alice", "personal", UUID);
    assert_eq!(st, status::OK);
    // The recipient name can't be configured as a service.
    assert!(parse_services("tessera-keyring=65099").is_empty());
}

#[test]
fn record_raises_the_high_water_mark_and_load_passes_it() {
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    let kid: [u8; 16] = key_id.clone().try_into().unwrap();
    k.lock().unwrap().generations.push((kid, 41));
    let (st, hw) = owner_op(&mut s, volume_op::VK_RECORD, "alice", "work", &key_id);
    assert_eq!(st, status::OK);
    assert_eq!(u64::from_le_bytes(hw.try_into().unwrap()), 41);
    // Works while the screen is locked (after-first-unlock).
    assert_eq!(s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status, status::OK);
    k.lock().unwrap().generations[0].1 = 57;
    let (st, hw) = owner_op(&mut s, volume_op::VK_RECORD, "alice", "work", &key_id);
    assert_eq!(st, status::OK);
    assert_eq!(u64::from_le_bytes(hw.try_into().unwrap()), 57);
    // Never lowered.
    k.lock().unwrap().generations[0].1 = 3;
    let (_, hw) = owner_op(&mut s, volume_op::VK_RECORD, "alice", "work", &key_id);
    assert_eq!(u64::from_le_bytes(hw.try_into().unwrap()), 57);
    // The next load carries the mark to the kernel.
    let unlock = body(|w| { w.str("alice"); w.raw(&[1; 32]); });
    assert_eq!(s.handle(&Label::Vestibulum, op::V_UNLOCK, &unlock).status, status::OK);
    k.lock().unwrap().loaded.clear();
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::OK);
    assert_eq!(k.lock().unwrap().loaded[0].0.high_water, 57);
}

#[test]
fn forget_needs_verification_then_erases() {
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    let b = body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); });
    assert_eq!(s.handle(&dispensatord(), volume_op::VK_FORGET, &b).status, status::NEEDS_VERIFICATION);
    assert_eq!(k.lock().unwrap().loaded.len(), 1);
    let (user, prompt) = s.verify_prompt(&dispensatord(), volume_op::VK_FORGET, &b).unwrap();
    assert_eq!(user, "alice");
    assert!(prompt.contains("Work stick"));
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_FORGET, &b).status, status::OK);
    assert!(k.lock().unwrap().loaded.is_empty());
    // Gone: it can't be loaded again.
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::DENIED);
}

#[test]
fn the_machine_store_holds_keys_for_internal_disks() {
    let (_d, mut s, k) = setup();
    let (st, key_id) = mint(&mut s, &dispensatord(), MACHINE_USER, MACHINE_PERSONA, UUID);
    assert_eq!(st, status::OK);
    k.lock().unwrap().loaded.clear();
    assert_eq!(load(&mut s, &dispensatord(), MACHINE_USER, MACHINE_PERSONA, &key_id, UUID, 0), status::OK);
    assert_eq!(load(&mut s, &dispensatord(), MACHINE_USER, "other", &key_id, UUID, 0), status::DENIED);
    // A machine-store service can't release it, whatever it's called.
    let r = s.handle(&Label::Service("vinculumd".into()), op::LIST, &[]);
    let mut rd = Reader::new(r.body.bytes());
    assert_eq!(rd.u32().unwrap(), 0);
}

#[test]
fn no_keyring_no_volume_ops() {
    let (_d, mut s, _) = setup();
    s.keyring = None;
    assert_eq!(mint(&mut s, &dispensatord(), "alice", "work", UUID).0, status::UNSUPPORTED);
}

fn find(s: &mut State, who: &Label, user: &str, key_id: &[u8], uuid: [u8; 16], group: u64) -> (u8, Vec<u8>) {
    let r = s.handle(who, volume_op::VK_FIND, &body(|w| {
        w.str(user);
        w.raw(key_id);
        w.raw(&uuid);
        w.u64(group);
    }));
    (r.status, r.body.bytes().to_vec())
}

#[test]
fn a_plugged_in_stick_finds_its_persona() {
    let (_d, mut s, k) = setup();
    let (_, work) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    let (_, personal) = mint(&mut s, &dispensatord(), "alice", "personal", [0x77; 16]);
    k.lock().unwrap().loaded.clear();

    let (st, p) = find(&mut s, &dispensatord(), "alice", &work, UUID, 0);
    assert_eq!((st, p.as_slice()), (status::OK, &b"work\0Work stick, 64 GB"[..]));
    let (st, p) = find(&mut s, &dispensatord(), "alice", &personal, [0x77; 16], 0);
    assert_eq!((st, p.as_slice()), (status::OK, &b"personal\0Work stick, 64 GB"[..]));
    assert_eq!(k.lock().unwrap().loaded.len(), 2);
    assert_eq!(k.lock().unwrap().loaded[0].0.owner_label, "alice/work");
    k.lock().unwrap().loaded.clear();

    // Someone else's stick, a key for another volume, an unknown key, the
    // machine store, an app: nothing found, nothing loaded.
    assert_eq!(find(&mut s, &dispensatord(), "bob", &work, UUID, 0).0, status::DENIED);
    assert_eq!(find(&mut s, &dispensatord(), "alice", &work, [0x5b; 16], 0).0, status::DENIED);
    assert_eq!(find(&mut s, &dispensatord(), "alice", &[9u8; 16], UUID, 0).0, status::DENIED);
    assert_eq!(find(&mut s, &dispensatord(), MACHINE_USER, &work, UUID, 0).0, status::DENIED);
    let app = Label::App { user: "alice".into(), publisher: [3; 32], app_id: "org.example.files".into(), persona: None };
    assert_ne!(find(&mut s, &app, "alice", &work, UUID, 0).0, status::OK);
    assert!(k.lock().unwrap().loaded.is_empty());

    // Locked: LOCKED, and the stick waits.
    assert_eq!(s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status, status::OK);
    assert_eq!(find(&mut s, &dispensatord(), "alice", &work, UUID, 0).0, status::LOCKED);
    assert!(k.lock().unwrap().loaded.is_empty());
}

fn recovery(s: &mut State, user: &str, persona: &str, key_id: &[u8], uuid: [u8; 16]) -> (u8, Vec<u8>) {
    let r = s.handle(&dispensatord(), volume_op::VK_RECOVERY, &body(|w| { w.str(user); w.str(persona); w.raw(key_id); w.raw(&uuid); }));
    (r.status, r.body.bytes().to_vec())
}

fn adopt(s: &mut State, user: &str, persona: &str, key_id: &[u8], uuid: [u8; 16], slot: &[u8], keep: bool, code: &str) -> u8 {
    s.handle(&dispensatord(), volume_op::VK_ADOPT, &body(|w| {
        w.str(user);
        w.str(persona);
        w.raw(key_id);
        w.raw(&uuid);
        w.raw(slot);
        w.u8(keep as u8);
        w.str(code);
    }))
    .status
}

#[test]
fn a_recovery_code_adopts_a_stick_from_elsewhere() {
    // The stick is made on one machine...
    let (_d, mut s, k) = setup();
    s.kdf_default = arca_store::KdfParams::TEST;
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "personal", UUID);
    let key = k.lock().unwrap().loaded[0].1;
    let (st, b) = recovery(&mut s, "alice", "personal", &key_id, UUID);
    assert_eq!(st, status::OK);
    let (slot, code) = b.split_at(volume_op::SLOT_LEN);
    let code = std::str::from_utf8(code).unwrap().to_string();
    assert_eq!((slot[0], code.len()), (3, 35));
    assert!(!slot.windows(32).any(|w| w == key), "the slot holds the key wrapped");
    // Only for the owner's key and its exact volume.
    assert_eq!(recovery(&mut s, "bob", "personal", &key_id, UUID).0, status::DENIED);
    assert_eq!(recovery(&mut s, "alice", "personal", &key_id, [1; 16]).0, status::DENIED);

    // ...and plugged into another, where Arca has never seen it.
    let (_d2, mut t, k2) = setup();
    assert_eq!(find(&mut t, &dispensatord(), "alice", &key_id, UUID, 0).0, status::DENIED);
    let mut wrong = code.clone().into_bytes();
    wrong[0] = if wrong[0] == b'7' { b'8' } else { b'7' };
    let wrong = String::from_utf8(wrong).unwrap();
    let other = arcad::recovery::encode(&[0x11; 16]);
    assert_ne!(adopt(&mut t, "alice", "personal", &key_id, UUID, slot, true, &other), status::OK);
    assert_ne!(adopt(&mut t, "alice", "personal", &key_id, UUID, slot, true, &wrong), status::OK);
    assert_eq!(adopt(&mut t, "alice", "personal", &key_id, [9; 16], slot, true, &code), status::DENIED, "another volume");
    assert!(k2.lock().unwrap().loaded.is_empty());

    // This session only: loaded, not kept, and its name answered.
    let r = t.handle(&dispensatord(), volume_op::VK_ADOPT, &body(|w| {
        w.str("alice");
        w.str("personal");
        w.raw(&key_id);
        w.raw(&UUID);
        w.raw(slot);
        w.u8(0);
        w.str(&code);
    }));
    assert_eq!((r.status, r.body.bytes()), (status::OK, &b"Work stick, 64 GB"[..]));
    assert_eq!(k2.lock().unwrap().loaded[0].1, key);
    assert_eq!(k2.lock().unwrap().loaded[0].0.owner_label, "alice/personal");
    k2.lock().unwrap().loaded.clear();
    assert_eq!(find(&mut t, &dispensatord(), "alice", &key_id, UUID, 0).0, status::DENIED);

    // Kept: from now on it's found like a stick made here.
    assert_eq!(adopt(&mut t, "alice", "personal", &key_id, UUID, slot, true, &code.to_lowercase()), status::OK);
    k2.lock().unwrap().loaded.clear();
    let (st, p) = find(&mut t, &dispensatord(), "alice", &key_id, UUID, 0);
    assert_eq!((st, p.as_slice()), (status::OK, &b"personal\0Work stick, 64 GB"[..]), "with the name sealed in its slot");
    assert_eq!(k2.lock().unwrap().loaded[0].1, key);

    // Typed into Arca's recovery-code field (Scrinium never sees it): the
    // handle, once, for the user who typed it, and only from that field.
    k2.lock().unwrap().loaded.clear();
    let hold = |t: &mut State, user: &str, v: &str, tag: Option<u8>| -> [u8; 16] {
        let r = t.handle(&Label::TrustedUi, op::U_HOLD, &body(|w| {
            w.str(user);
            w.raw(&[7; 32]);
            w.str("org.atrium.scrinium");
            w.bytes(v.as_bytes());
            if let Some(b) = tag {
                w.u8(b);
            }
        }));
        assert_eq!(r.status, status::OK);
        r.body.bytes().try_into().unwrap()
    };
    let by_handle = |t: &mut State, user: &str, h: [u8; 16]| {
        t.handle(&dispensatord(), volume_op::VK_ADOPT, &body(|w| {
            w.str(user);
            w.str("personal");
            w.raw(&key_id);
            w.raw(&UUID);
            w.raw(slot);
            w.u8(0);
            w.str("");
            w.raw(&h);
        }))
        .status
    };
    let h = hold(&mut t, "alice", &code, None);
    assert_eq!(by_handle(&mut t, "alice", h), status::DENIED, "a password field's value");
    let h = hold(&mut t, "bob", &code, Some(op::HOLD_FOR_RECOVERY));
    assert_eq!(by_handle(&mut t, "alice", h), status::DENIED, "another user's");
    let h = hold(&mut t, "alice", &format!(" {code} "), Some(op::HOLD_FOR_RECOVERY));
    assert_eq!(by_handle(&mut t, "alice", h), status::OK);
    assert_eq!(k2.lock().unwrap().loaded[0].1, key);
    assert_eq!(by_handle(&mut t, "alice", h), status::DENIED, "once");
    // Nor is a recovery code's handle any app's to redeem.
    let h = hold(&mut t, "alice", &code, Some(op::HOLD_FOR_RECOVERY));
    assert_eq!(t.handle(&Label::Service(op::WIFI_SERVICE.into()), op::TAKE_WIFI, &h).status, status::DENIED);

    // A locked store adopts nothing.
    assert_eq!(t.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status, status::OK);
    assert_eq!(adopt(&mut t, "alice", "personal", &key_id, UUID, slot, true, &code), status::LOCKED);
}

#[test]
fn a_forgotten_key_leaves_its_stick_locked() {
    // §9: after "Forget this stick's key", plugging the stick in finds
    // nothing (dispensatord shows it Locked) and the kernel holds no key.
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    assert_eq!(owner_op(&mut s, volume_op::VK_FORGET, "alice", "work", &key_id).0, status::NEEDS_VERIFICATION);
    let r = s.handle_verified(&dispensatord(), volume_op::VK_FORGET, &body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); }));
    assert_eq!(r.status, status::OK);
    assert!(k.lock().unwrap().loaded.is_empty());
    assert_eq!(find(&mut s, &dispensatord(), "alice", &key_id, UUID, 0).0, status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::DENIED);
    assert!(k.lock().unwrap().loaded.is_empty());
}

#[test]
fn an_older_copy_opens_read_only_after_verification() {
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    let b = body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); w.raw(&UUID); });
    // Not without Sigillum's VERIFY_USER, and the prompt says what for.
    assert_eq!(s.handle(&dispensatord(), volume_op::VK_OLDER, &b).status, status::NEEDS_VERIFICATION);
    assert!(!k.lock().unwrap().loaded[0].0.older_read_only);
    let (user, what) = s.verify_prompt(&dispensatord(), volume_op::VK_OLDER, &b).unwrap();
    assert_eq!(user, "alice");
    assert!(what.starts_with("Open an older copy of"), "{what}");
    // Verified: reloaded marked, the same key, the mark unchanged.
    let key = k.lock().unwrap().loaded[0].1;
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_OLDER, &b).status, status::OK);
    let l = k.lock().unwrap().loaded.clone();
    assert_eq!(l.len(), 1);
    assert!(l[0].0.older_read_only);
    assert_eq!(l[0].1, key);
    // Another person, another volume: no.
    let bob = body(|w| { w.str("bob"); w.str("work"); w.raw(&key_id); w.raw(&UUID); });
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_OLDER, &bob).status, status::DENIED);
    let other = body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); w.raw(&[1; 16]); });
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_OLDER, &other).status, status::DENIED);
}

#[test]
fn an_older_copy_becomes_current_after_verification() {
    let (_d, mut s, k) = setup();
    let (_, key_id) = mint(&mut s, &dispensatord(), "alice", "work", UUID);
    let kid: [u8; 16] = key_id.clone().try_into().unwrap();
    // The stick reached generation 57 here.
    k.lock().unwrap().generations.push((kid, 57));
    owner_op(&mut s, volume_op::VK_RECORD, "alice", "work", &key_id);
    let b = body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); w.raw(&UUID); });
    // An older copy, opened read-only: the kernel saw generation 12.
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_OLDER, &b).status, status::OK);
    k.lock().unwrap().generations[0].1 = 12;
    // Not without Sigillum, and the prompt says what for.
    assert_eq!(s.handle(&dispensatord(), volume_op::VK_CURRENT, &b).status, status::NEEDS_VERIFICATION);
    let (user, what) = s.verify_prompt(&dispensatord(), volume_op::VK_CURRENT, &b).unwrap();
    assert_eq!(user, "alice");
    assert!(what.starts_with("Use this older copy of"), "{what}");
    // Another person, another volume: no.
    let bob = body(|w| { w.str("bob"); w.str("work"); w.raw(&key_id); w.raw(&UUID); });
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_CURRENT, &bob).status, status::DENIED);
    let other = body(|w| { w.str("alice"); w.str("work"); w.raw(&key_id); w.raw(&[1; 16]); });
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_CURRENT, &other).status, status::DENIED);
    // Verified: the mark drops to what was mounted, the key is reloaded as usual.
    let r = s.handle_verified(&dispensatord(), volume_op::VK_CURRENT, &b);
    assert_eq!(r.status, status::OK);
    assert_eq!(u64::from_le_bytes(r.body.bytes().try_into().unwrap()), 12);
    let l = k.lock().unwrap().loaded.clone();
    assert_eq!(l.len(), 1);
    assert!(!l[0].0.older_read_only);
    assert_eq!(l[0].0.high_water, 12);
    // And it stays: a later load carries 12.
    k.lock().unwrap().loaded.clear();
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &key_id, UUID, 0), status::OK);
    assert_eq!(k.lock().unwrap().loaded[0].0.high_water, 12);
    // Never raised by it: a copy at the mark stays at the mark.
    k.lock().unwrap().generations[0].1 = 30;
    let r = s.handle_verified(&dispensatord(), volume_op::VK_CURRENT, &b);
    assert_eq!(u64::from_le_bytes(r.body.bytes().try_into().unwrap()), 12);
    // No key in the kernel (nothing was opened): no.
    k.lock().unwrap().loaded.clear();
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::VK_CURRENT, &b).status, status::DENIED);
}

#[test]
fn a_persona_group_key_drops_when_its_person_logs_out() {
    // tessera-encryption.md §5.4, E4.6: atrium-volumes loads a persona's
    // group key at login; the store's lock at logout drops it, and only
    // that person's.
    let (_d, mut s, k) = setup();
    let vols = Label::Service("atrium-volumes".into());
    let mint_group = |s: &mut State, user: &str, group: u64| {
        let r = s.handle(&vols, volume_op::VK_MINT, &body(|w| {
            w.str(user);
            w.str("Personal");
            w.raw(&UUID);
            w.u64(group);
            w.str("Personal folders");
        }));
        assert_eq!(r.status, status::OK);
        r.body.bytes().to_vec()
    };
    let a = mint_group(&mut s, "alice", 1);
    let b = mint_group(&mut s, "bob", 2);
    let (st, stick) = mint(&mut s, &dispensatord(), "alice", "Personal", [0x77; 16]);
    assert_eq!(st, status::OK);
    assert_eq!(k.lock().unwrap().loaded.len(), 3);

    let r = s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice")));
    assert_eq!(r.status, status::OK);
    let ids: Vec<Vec<u8>> = k.lock().unwrap().loaded.iter().map(|(i, _)| i.key_id.to_vec()).collect();
    assert!(!ids.contains(&a), "alice's group key stays loaded after logout");
    assert!(ids.contains(&b), "bob's group key went with alice's logout");
    assert!(ids.contains(&stick), "a stick key isn't a group key");

    // Back at login: unlocked again, the key loads again and drops again.
    let r = s.handle(&Label::Vestibulum, op::V_UNLOCK, &body(|w| { w.str("alice"); w.raw(&[1u8; 32]); }));
    assert_eq!(r.status, status::OK);
    assert_eq!(load(&mut s, &vols, "alice", "Personal", &a, UUID, 1), status::OK);
    assert!(k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == a));
    s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice")));
    assert!(!k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == a));
}

#[test]
fn a_removed_personas_group_key_is_retired_only_by_atrium_volumes() {
    // E4.6: a removed persona's folder key goes (item deleted, kernel drops
    // it) so its group can be crypto-erased; only for a key group's key,
    // and only atrium-volumes may ask.
    let (_d, mut s, k) = setup();
    let vols = Label::Service("atrium-volumes".into());
    let r = s.handle(&vols, volume_op::VK_MINT, &body(|w| {
        w.str("alice");
        w.str("work");
        w.raw(&UUID);
        w.u64(7);
        w.str("Work folders");
    }));
    assert_eq!(r.status, status::OK);
    let g = r.body.bytes().to_vec();
    let (st, stick) = mint(&mut s, &dispensatord(), "alice", "work", [0x66; 16]);
    assert_eq!(st, status::OK);
    let retire = |s: &mut State, who: &Label, id: &[u8]| s.handle(who, volume_op::VK_RETIRE, &body(|w| { w.str("alice"); w.str("work"); w.raw(id); })).status;

    assert_eq!(retire(&mut s, &dispensatord(), &g), status::DENIED, "only atrium-volumes retires");
    assert_eq!(retire(&mut s, &vols, &stick), status::DENIED, "a stick's key needs VK_FORGET");
    assert_eq!(retire(&mut s, &vols, &g), status::OK);
    assert!(!k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == g), "the kernel still has it");
    assert!(k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == stick));
    assert_eq!(load(&mut s, &vols, "alice", "work", &g, UUID, 7), status::DENIED, "the item is gone");
    assert_eq!(retire(&mut s, &vols, &g), status::DENIED);
}

#[test]
fn a_removed_persona_is_destroyed_whole_and_its_sticks_lock() {
    // E5: everything of the persona goes, its loaded keys first, so its
    // sticks show Locked; another persona's stick is untouched; only
    // atrium-volumes may ask, and never for Personal.
    let (_d, mut s, k) = setup();
    let vols = Label::Service("atrium-volumes".into());
    let r = s.handle(&vols, volume_op::VK_MINT, &body(|w| {
        w.str("alice");
        w.str("work");
        w.raw(&UUID);
        w.u64(7);
        w.str("Work folders");
    }));
    assert_eq!(r.status, status::OK);
    let g = r.body.bytes().to_vec();
    let (st, work_stick) = mint(&mut s, &dispensatord(), "alice", "work", [0x66; 16]);
    assert_eq!(st, status::OK);
    let (st, home_stick) = mint(&mut s, &dispensatord(), "alice", "home", [0x67; 16]);
    assert_eq!(st, status::OK);
    let destroy = |s: &mut State, who: &Label, persona: &str| {
        s.handle(who, volume_op::PERSONA_DESTROY, &body(|w| { w.str("alice"); w.str(persona); }))
    };

    assert_eq!(destroy(&mut s, &dispensatord(), "work").status, status::DENIED, "only atrium-volumes");
    assert_eq!(destroy(&mut s, &vols, "personal").status, status::DENIED, "never Personal");
    assert_eq!(destroy(&mut s, &vols, "main").status, status::DENIED, "never Personal");
    let r = destroy(&mut s, &vols, "work");
    assert_eq!(r.status, status::OK);
    assert_eq!(r.body.bytes(), &2u32.to_le_bytes(), "the folder key and the stick key");
    let loaded: Vec<Vec<u8>> = k.lock().unwrap().loaded.iter().map(|(i, _)| i.key_id.to_vec()).collect();
    assert!(!loaded.contains(&g) && !loaded.contains(&work_stick), "the kernel still has a Work key");
    assert!(loaded.contains(&home_stick), "another persona's stick key went");
    // Plugged in again, the Work stick finds no key: Locked.
    assert_eq!(find(&mut s, &dispensatord(), "alice", &work_stick, [0x66; 16], 0).0, status::DENIED);
    assert_eq!(find(&mut s, &dispensatord(), "alice", &home_stick, [0x67; 16], 0).0, status::OK);
    assert_eq!(load(&mut s, &vols, "alice", "work", &g, UUID, 7), status::DENIED);
    // Nothing left: a second destroy finds nothing.
    let r = destroy(&mut s, &vols, "work");
    assert_eq!((r.status, r.body.bytes()), (status::OK, &0u32.to_le_bytes()[..]));
}

#[test]
fn v_lock_persona_drops_only_target_persona_key_and_unlock_reloads_it() {
    let (_d, mut s, k) = setup();
    let vols = Label::Service("atrium-volumes".into());
    let mint_group = |s: &mut State, persona: &str, group: u64| {
        let r = s.handle(&vols, volume_op::VK_MINT, &body(|w| {
            w.str("alice");
            w.str(persona);
            w.raw(&UUID);
            w.u64(group);
            w.str("Persona folders");
        }));
        assert_eq!(r.status, status::OK);
        r.body.bytes().to_vec()
    };
    let personal_k = mint_group(&mut s, "personal", 1);
    let work_k = mint_group(&mut s, "work", 2);
    let school_k = mint_group(&mut s, "school", 3);

    // Store an app secret in "work" too so we verify Vestibulum persona lock evicts both keys & items.
    let work_app = Label::App {
        user: "alice".into(),
        publisher: [7; 32],
        app_id: "org.example.notes".into(),
        persona: Some("work".into()),
    };
    // Mint/store under main isn't persona-scoped; verify directly on VK_LOAD + VK_RECORD and V_LOCK_PERSONA gates.
    assert_eq!(
        s.handle(&work_app, op::V_LOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status,
        status::DENIED,
        "only Vestibulum may call V_LOCK_PERSONA"
    );
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| { w.str("alice"); w.str("personal"); })).status,
        status::DENIED,
        "Personal cannot be sleep-locked separately"
    );
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| { w.str("alice"); w.str("main"); })).status,
        status::DENIED,
        "main cannot be sleep-locked separately"
    );

    let r = s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| {
        w.str("alice");
        w.str("work");
    }));
    assert_eq!(r.status, status::OK);

    let ids: Vec<Vec<u8>> = k.lock().unwrap().loaded.iter().map(|(i, _)| i.key_id.to_vec()).collect();
    assert!(!ids.contains(&work_k), "work's Tessera group key must drop on V_LOCK_PERSONA");
    assert!(ids.contains(&personal_k), "personal's key must remain loaded");
    assert!(ids.contains(&school_k), "school's key must remain loaded");

    // Locked persona rejects VK_LOAD and VK_MINT while unlocked personas still work.
    assert_eq!(load(&mut s, &vols, "alice", "work", &work_k, UUID, 2), status::LOCKED);
    assert_eq!(load(&mut s, &vols, "alice", "school", &school_k, UUID, 3), status::OK);

    // Idempotent second lock succeeds cleanly.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status,
        status::OK
    );

    // Unlock restores access and reloads work's Tessera group key into the keyring.
    assert_eq!(
        s.handle(&work_app, op::V_UNLOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status,
        status::DENIED,
        "only Vestibulum may call V_UNLOCK_PERSONA"
    );
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_UNLOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status,
        status::OK
    );
    let ids_after: Vec<Vec<u8>> = k.lock().unwrap().loaded.iter().map(|(i, _)| i.key_id.to_vec()).collect();
    assert!(ids_after.contains(&work_k), "V_UNLOCK_PERSONA must reload work's group key");
    assert_eq!(load(&mut s, &vols, "alice", "work", &work_k, UUID, 2), status::OK);
}

#[test]
fn v_lock_persona_fails_closed_if_tkey_drop_errors() {
    use arcad::volume::{FdeBind, FdeExport, FdeKernelStatus, Keyring, LoadInfo};

    struct FailDropKeyring {
        inner: Arc<Mutex<MemKeyring>>,
    }
    impl Keyring for FailDropKeyring {
        fn load(&mut self, info: &LoadInfo, key: &[u8; 32]) -> Result<(), i32> {
            self.inner.lock().unwrap().load(info, key)
        }
        fn drop_key(&mut self, _key_id: &[u8; 16]) -> Result<(), i32> {
            Err(libc::EIO)
        }
        fn generation(&mut self, key_id: &[u8; 16]) -> Result<u64, i32> {
            self.inner.lock().unwrap().generation(key_id)
        }
        fn fde_get_arca_bind(&mut self) -> Result<FdeBind, i32> {
            self.inner.lock().unwrap().fde_get_arca_bind()
        }
        fn fde_export_once(&mut self) -> Result<FdeExport, i32> {
            self.inner.lock().unwrap().fde_export_once()
        }
        fn fde_status(&mut self) -> Result<FdeKernelStatus, i32> {
            self.inner.lock().unwrap().fde_status()
        }
    }

    let d = tempfile::tempdir().unwrap();
    let mut s = State::new(d.path().into()).unwrap();
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&[1u8; 32]); })).status,
        status::OK
    );
    let inner = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(FailDropKeyring { inner: inner.clone() }));
    let vols = Label::Service("atrium-volumes".into());
    let mint_r = s.handle(&vols, volume_op::VK_MINT, &body(|w| {
        w.str("alice");
        w.str("work");
        w.raw(&UUID);
        w.u64(9);
        w.str("Work");
    }));
    assert_eq!(mint_r.status, status::OK);
    let work_k = mint_r.body.bytes().to_vec();

    // TKEY_DROP EIO must abort V_LOCK_PERSONA without marking the persona locked.
    let lock_r = s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| {
        w.str("alice");
        w.str("work");
    }));
    assert_eq!(lock_r.status, status::INTERNAL);
    assert_eq!(load(&mut s, &vols, "alice", "work", &work_k, UUID, 9), status::OK);
}

// ── Backup disks (backup.md §13.2) ──────────────────────────────────────

const DISK: [u8; 16] = [0xd1; 16];

fn mint_folders(s: &mut State, persona: &str, group: u64) -> Vec<u8> {
    let r = s.handle(&Label::Service("atrium-volumes".into()), volume_op::VK_MINT, &body(|w| {
        w.str("alice");
        w.str(persona);
        w.raw(&UUID);
        w.u64(group);
        w.str("Work folders");
    }));
    assert_eq!(r.status, status::OK);
    r.body.bytes().to_vec()
}

/// The backup disk's own key (a stick key for the disk's uuid), named
/// `label`, in alice's Personal.
fn disk_key(s: &mut State, disk: [u8; 16], label: &str) {
    let r = s.handle(&dispensatord(), volume_op::VK_MINT, &body(|w| { w.str("alice"); w.str("personal"); w.raw(&disk); w.u64(0); w.str(label); }));
    assert_eq!(r.status, status::OK);
}

fn gk_body(persona: &str, disk: [u8; 16], _label: &str) -> Vec<u8> {
    body(|w| { w.str("alice"); w.str(persona); w.raw(&disk); })
}

fn gk_load(s: &mut State, disk: [u8; 16]) -> (u8, Vec<u8>) {
    let r = s.handle(&dispensatord(), volume_op::GK_LOAD, &body(|w| { w.str("alice"); w.raw(&disk); }));
    (r.status, r.body.bytes().to_vec())
}

#[test]
fn a_backup_disk_gets_a_copy_of_the_persona_group_key_on_a_verified_press() {
    let (_d, mut s, k) = setup();
    disk_key(&mut s, DISK, "Shelf\u{202e}evil");
    disk_key(&mut s, [0xd3; 16], "Other");
    disk_key(&mut s, [0xd4; 16], "Two");
    let home = mint_folders(&mut s, "work", 7);
    let b = gk_body("work", DISK, "Shelf\u{202e}evil");

    // Only dispensatord, and only after Sigillum verified the person.
    assert_eq!(s.handle(&Label::Service("atrium-volumes".into()), volume_op::GK_ADOPT, &b).status, status::DENIED);
    assert_eq!(s.handle(&dispensatord(), volume_op::GK_ADOPT, &b).status, status::NEEDS_VERIFICATION);
    assert_eq!(k.lock().unwrap().loaded.len(), 4, "nothing loaded before the press");
    let (user, words) = s.verify_prompt(&dispensatord(), volume_op::GK_ADOPT, &b).unwrap();
    assert_eq!(user, "alice");
    assert_eq!(words, "Back up \u{201c}work\u{201d} to the backup disk \u{201c}Shelfevil\u{201d}? It can be restored on this computer only.");
    // A disk whose own key this person doesn't hold: refused, no sheet.
    let unknown = gk_body("work", [0xee; 16], "x");
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &unknown).status, status::DENIED);
    assert!(s.verify_prompt(&dispensatord(), volume_op::GK_ADOPT, &unknown).is_none());

    let r = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &b);
    assert_eq!(r.status, status::OK);
    let a = r.body.bytes().to_vec();
    assert_eq!(a.len(), 40);
    let copy = a[..16].to_vec();
    assert_ne!(copy, home, "the copy has its own key id");
    assert_eq!(u64::from_le_bytes(a[16..24].try_into().unwrap()), 7);
    assert_eq!(a[24..], UUID, "key uuid = the group's home volume");
    {
        let ring = k.lock().unwrap();
        let (hi, hk) = ring.loaded.iter().find(|(i, _)| i.key_id.to_vec() == home).unwrap().clone();
        let (ci, ck) = ring.loaded.iter().find(|(i, _)| i.key_id.to_vec() == copy).unwrap().clone();
        assert_eq!(ck, hk, "the same group key");
        assert_eq!((ci.uuid, ci.group, hi.uuid), (DISK, 7, UUID), "scoped to the disk");
    }
    // Asked again: the same copy, not a second one.
    let again = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &b);
    assert_eq!(again.body.bytes()[..16], copy[..]);
    // The copy is no stick key: VK_LOAD and VK_FIND never load it.
    let vols = Label::Service("atrium-volumes".into());
    k.lock().unwrap().loaded.retain(|(i, _)| i.key_id.to_vec() != copy);
    assert_eq!(load(&mut s, &vols, "alice", "work", &copy, DISK, 7), status::DENIED);
    assert_eq!(load(&mut s, &dispensatord(), "alice", "work", &copy, DISK, 7), status::DENIED);
    assert_eq!(find(&mut s, &dispensatord(), "alice", &copy, DISK, 7).0, status::DENIED);

    // At mount, GK_LOAD loads it for the disk.
    let (st, l) = gk_load(&mut s, DISK);
    assert_eq!(st, status::OK);
    assert_eq!(l[..4], 1u32.to_le_bytes());
    assert_eq!(l[4..20], copy[..]);
    assert_eq!(gk_load(&mut s, [0xd2; 16]).1, 0u32.to_le_bytes(), "another disk holds none");
    assert_eq!(s.handle(&vols, volume_op::GK_LOAD, &body(|w| { w.str("alice"); w.raw(&DISK); })).status, status::DENIED);
}

#[test]
fn a_persona_needs_exactly_one_key_group_to_be_backed_up() {
    let (_d, mut s, _k) = setup();
    disk_key(&mut s, DISK, "Shelf\u{202e}evil");
    disk_key(&mut s, [0xd3; 16], "Other");
    disk_key(&mut s, [0xd4; 16], "Two");
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "Shelf")).status, status::UNSUPPORTED);
    mint_folders(&mut s, "work", 7);
    mint_folders(&mut s, "work", 8);
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "Shelf")).status, status::UNSUPPORTED);
}

#[test]
fn a_disk_copy_locks_and_unlocks_with_its_persona_and_logout() {
    let (_d, mut s, k) = setup();
    disk_key(&mut s, DISK, "Shelf\u{202e}evil");
    disk_key(&mut s, [0xd3; 16], "Other");
    disk_key(&mut s, [0xd4; 16], "Two");
    mint_folders(&mut s, "work", 7);
    let copy = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "Shelf")).body.bytes()[..16].to_vec();
    let has = |k: &Arc<Mutex<MemKeyring>>| k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == copy);
    assert!(has(&k));
    assert_eq!(s.handle(&Label::Vestibulum, op::V_LOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status, status::OK);
    assert!(!has(&k), "a locked persona's copy must drop");
    assert_eq!(gk_load(&mut s, DISK).1, 0u32.to_le_bytes(), "nor load while locked");
    assert_eq!(s.handle(&Label::Vestibulum, op::V_UNLOCK_PERSONA, &body(|w| { w.str("alice"); w.str("work"); })).status, status::OK);
    assert!(has(&k), "unlocking the persona loads its copy again");
    let ci = k.lock().unwrap().loaded.iter().find(|(i, _)| i.key_id.to_vec() == copy).unwrap().0.clone();
    assert_eq!((ci.uuid, ci.group), (DISK, 7));
    s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice")));
    assert!(!has(&k), "logout drops it");
}

#[test]
fn stopping_a_backup_needs_a_press_and_retiring_the_group_takes_its_copies() {
    let (_d, mut s, k) = setup();
    disk_key(&mut s, DISK, "Shelf\u{202e}evil");
    disk_key(&mut s, [0xd3; 16], "Other");
    disk_key(&mut s, [0xd4; 16], "Two");
    let home = mint_folders(&mut s, "work", 7);
    let copy = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "Shelf")).body.bytes()[..16].to_vec();
    let d = gk_body("work", DISK, "Shelf");
    assert_eq!(s.handle(&dispensatord(), volume_op::GK_DROP, &d).status, status::NEEDS_VERIFICATION);
    assert_eq!(s.verify_prompt(&dispensatord(), volume_op::GK_DROP, &d).unwrap().1, "Stop backing up \u{201c}work\u{201d} to the backup disk \u{201c}Shelfevil\u{201d}");
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_DROP, &d).status, status::OK);
    assert!(!k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == copy));
    assert_eq!(gk_load(&mut s, DISK).1, 0u32.to_le_bytes());
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_DROP, &d).status, status::DENIED, "already gone");

    // A removed persona's group: its disk copies go with it.
    let copy2 = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", [0xd3; 16], "Other")).body.bytes()[..16].to_vec();
    let vols = Label::Service("atrium-volumes".into());
    assert_eq!(s.handle(&vols, volume_op::VK_RETIRE, &body(|w| { w.str("alice"); w.str("work"); w.raw(&home); })).status, status::OK);
    assert!(!k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id.to_vec() == copy2), "the copy's key stays loaded");
    assert_eq!(gk_load(&mut s, [0xd3; 16]).1, 0u32.to_le_bytes(), "the copy item stays");
}

#[test]
fn each_backup_disk_has_its_own_copy_and_a_removed_persona_drops_them() {
    let (_d, mut s, k) = setup();
    disk_key(&mut s, DISK, "Shelf\u{202e}evil");
    disk_key(&mut s, [0xd3; 16], "Other");
    disk_key(&mut s, [0xd4; 16], "Two");
    mint_folders(&mut s, "work", 7);
    let one = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "One")).body.bytes()[..16].to_vec();
    let two = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", [0xd4; 16], "Two")).body.bytes()[..16].to_vec();
    assert_ne!(one, two);
    let l = gk_load(&mut s, DISK).1;
    assert_eq!((l[..4].to_vec(), l[4..20].to_vec()), (1u32.to_le_bytes().to_vec(), one.clone()));
    let vols = Label::Service("atrium-volumes".into());
    assert_eq!(s.handle(&vols, volume_op::PERSONA_DESTROY, &body(|w| { w.str("alice"); w.str("work"); })).status, status::OK);
    let ring = k.lock().unwrap();
    assert!(!ring.loaded.iter().any(|(i, _)| i.key_id.to_vec() == one || i.key_id.to_vec() == two), "a removed persona's disk copies stay loaded");
}

#[test]
fn with_a_recovery_key_the_backup_disk_gets_an_envelope_only_that_key_opens() {
    let d = tempfile::tempdir().unwrap();
    let mut s = State::new(d.path().into()).unwrap();
    s.open_machine().unwrap();
    let r = s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&[1; 32]); w.raw(&[9; 32]); }));
    assert_eq!(r.status, status::OK);
    let k = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(k.clone()));
    disk_key(&mut s, DISK, "Shelf");
    let home = mint_folders(&mut s, "work", 7);
    let b = gk_body("work", DISK, "Shelf");
    let (_, words) = s.verify_prompt(&dispensatord(), volume_op::GK_ADOPT, &b).unwrap();
    assert_eq!(words, "Back up \u{201c}work\u{201d} to the backup disk \u{201c}Shelf\u{201d}? It can be restored on this computer, or on a new one with your recovery key.");

    let a = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &b);
    assert_eq!(a.status, status::OK);
    let a = a.body.bytes().to_vec();
    assert!(a.len() > 40 + 256, "the slot and the envelope follow the key");
    assert_eq!(a[16..24], 7u64.to_le_bytes());
    let rec = arca_store::RootKey::from_bytes(&[9; 32]).unwrap();
    // The disk's recovery-key slot opens its own volume key.
    let slot = &a[40..296];
    let (di, dk) = k.lock().unwrap().loaded.iter().find(|(i, _)| i.uuid == DISK && i.group == 0).unwrap().clone();
    assert_eq!(arcad::horreum::open_vk_slot(slot, &DISK, &di.key_id, &rec).unwrap().as_ref(), &dk[..]);
    assert!(arcad::horreum::open_vk_slot(slot, &DISK, &di.key_id, &arca_store::RootKey::from_bytes(&[1; 32]).unwrap()).is_err());
    let blob = &a[296..];
    let e = arcad::horreum::open_envelope(blob, &DISK, 7, &rec).unwrap();
    assert_eq!((e.user.as_str(), e.persona.as_str(), e.group), ("alice", "work", 7));
    assert_eq!(e.key_id.to_vec(), home, "the persona's own folder key, not the disk's copy");
    assert_eq!(e.key_uuid, UUID);
    let hk = k.lock().unwrap().loaded.iter().find(|(i, _)| i.key_id.to_vec() == home).unwrap().1;
    assert_eq!(e.key.as_ref(), &hk[..], "K_p itself");
    // The passcode is no recovery key; nor is another disk or group.
    assert!(arcad::horreum::open_envelope(blob, &DISK, 7, &arca_store::RootKey::from_bytes(&[1; 32]).unwrap()).is_err());
    assert!(arcad::horreum::open_envelope(blob, &[0xd3; 16], 7, &rec).is_err());

    // Asked again: a fresh envelope for the same key.
    let again = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &b).body.bytes().to_vec();
    assert_eq!(again[..40], a[..40]);
    assert_eq!(arcad::horreum::open_envelope(&again[296..], &DISK, 7, &rec).unwrap().key.as_ref(), &hk[..]);
}

#[test]
fn a_store_without_a_recovery_key_writes_no_envelope_and_says_so() {
    let (_d, mut s, _k) = setup();
    disk_key(&mut s, DISK, "Shelf");
    mint_folders(&mut s, "work", 7);
    let b = gk_body("work", DISK, "Shelf");
    assert!(s.verify_prompt(&dispensatord(), volume_op::GK_ADOPT, &b).unwrap().1.ends_with("on this computer only."));
    assert_eq!(s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &b).body.bytes().len(), 40);
}

#[test]
fn a_store_made_before_the_backup_key_gets_it_when_the_recovery_key_is_typed() {
    // A wrong recovery key first: refused, and the store gains nothing.
    {
        let d = tempfile::tempdir().unwrap();
        let rec = arca_store::RootKey::from_bytes(&[9; 32]).unwrap();
        drop(arca_store::Store::create_with_options(&d.path().join("users/alice"), "alice", &arca_store::RootKey::from_bytes(&[1; 32]).unwrap(), Some(&rec), false, None).unwrap());
        let mut s = State::new(d.path().into()).unwrap();
        s.open_machine().unwrap();
        let r = s.handle(&Label::Vestibulum, op::V_RECOVER, &body(|w| { w.str("alice"); w.raw(&[8; 32]); w.raw(&[2; 32]); }));
        assert_ne!(r.status, status::OK);
        let st = arca_store::Store::open(&d.path().join("users/alice"), "alice").unwrap();
        assert!(!st.has_backup_auth() && st.recovery_pubkey().is_none());
    }
    let d = tempfile::tempdir().unwrap();
    let rec = arca_store::RootKey::from_bytes(&[9; 32]).unwrap();
    // An older store: recovery-wrapped, but no public key and no backup key.
    let old = arca_store::Store::create_with_options(&d.path().join("users/alice"), "alice", &arca_store::RootKey::from_bytes(&[1; 32]).unwrap(), Some(&rec), false, None).unwrap();
    assert!(!old.has_backup_auth() && old.recovery_pubkey().is_none());
    drop(old);
    let mut s = State::new(d.path().into()).unwrap();
    s.open_machine().unwrap();
    let r = s.handle(&Label::Vestibulum, op::V_RECOVER, &body(|w| { w.str("alice"); w.raw(&[9; 32]); w.raw(&[2; 32]); }));
    assert_eq!(r.status, status::OK);
    s.keyring = Some(Box::new(Arc::new(Mutex::new(MemKeyring::default()))));
    disk_key(&mut s, DISK, "Shelf");
    mint_folders(&mut s, "work", 7);
    let a = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &gk_body("work", DISK, "Shelf")).body.bytes().to_vec();
    assert!(arcad::horreum::open_envelope(&a[296..], &DISK, 7, &rec).is_ok());
}
