//! First-boot restore from a backup disk (backup.md §15.7): an old machine
//! backs a persona up, a new one restores it with the recovery key only.

use std::sync::{Arc, Mutex};

use arca_store::codec::{Reader, Writer};
use arcad::label::Label;
use arcad::proto::{op, rs_op, status, volume_op};
use arcad::server::State;
use arcad::volume::MemKeyring;

const UUID: [u8; 16] = [0x5a; 16];
const DISK: [u8; 16] = [0xd1; 16];
const REC: [u8; 32] = [9; 32];

fn body(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.buf
}

fn dispensatord() -> Label {
    Label::Service("dispensatord".into())
}

fn machine(dir: &std::path::Path) -> (State, Arc<Mutex<MemKeyring>>) {
    let mut s = State::new(dir.into()).unwrap();
    s.open_machine().unwrap();
    let k = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(k.clone()));
    (s, k)
}

fn create(s: &mut State, user: &str, rec: [u8; 32]) -> u8 {
    s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str(user); w.raw(&[1; 32]); w.raw(&rec); })).status
}

/// The old machine: alice backs Work up to DISK. Returns the disk's key id
/// and key, Work's key, its group key id, the slot and the envelope.
struct Old {
    disk_key_id: [u8; 16],
    disk_key: Vec<u8>,
    work_key: Vec<u8>,
    slot: Vec<u8>,
    envelope: Vec<u8>,
    /// GK_NAMES of `3\tDocuments\n` for group 7.
    names: Vec<u8>,
}

fn old_machine() -> Old {
    let d = tempfile::tempdir().unwrap();
    let (mut s, k) = machine(d.path());
    assert_eq!(create(&mut s, "alice", REC), status::OK);
    let r = s.handle(&dispensatord(), volume_op::VK_MINT, &body(|w| { w.str("alice"); w.str("personal"); w.raw(&DISK); w.u64(0); w.str("Shelf"); }));
    assert_eq!(r.status, status::OK);
    let r = s.handle(&Label::Service("atrium-volumes".into()), volume_op::VK_MINT, &body(|w| { w.str("alice"); w.str("work"); w.raw(&UUID); w.u64(7); w.str("Work folders"); }));
    assert_eq!(r.status, status::OK);
    let home = r.body.bytes().to_vec();
    let a = s.handle_verified(&dispensatord(), volume_op::GK_ADOPT, &body(|w| { w.str("alice"); w.str("work"); w.raw(&DISK); })).body.bytes().to_vec();
    assert!(a.len() > 296);
    let ring = k.lock().unwrap();
    let (di, dk) = ring.loaded.iter().find(|(i, _)| i.uuid == DISK && i.group == 0).unwrap().clone();
    let wk = ring.loaded.iter().find(|(i, _)| i.key_id.to_vec() == home).unwrap().1;
    drop(ring);
    let names = names_mac(&mut s, "alice", 7, "3\tDocuments\n");
    assert_eq!(names.0, status::OK);
    Old { disk_key_id: di.key_id, disk_key: dk.to_vec(), work_key: wk.to_vec(), slot: a[40..296].to_vec(), envelope: a[296..].to_vec(), names: names.1 }
}

fn names_mac(s: &mut State, user: &str, group: u64, names: &str) -> (u8, Vec<u8>) {
    let r = s.handle(&dispensatord(), volume_op::GK_NAMES, &body(|w| { w.str(user); w.raw(&DISK); w.u64(group); w.str(names); }));
    (r.status, r.body.bytes().to_vec())
}

fn begin(s: &mut State, who: &Label, rec: [u8; 32], o: &Old) -> u8 {
    s.handle(who, rs_op::RS_BEGIN, &body(|w| {
        w.raw(&rec);
        w.raw(&DISK);
        w.raw(&o.disk_key_id);
        w.u8(2);
        w.raw(&[0u8; 256]); // an unused slot, as a disk has
        w.raw(&o.slot);
    }))
    .status
}

fn envelope(s: &mut State, group: u64, bytes: &[u8]) -> (u8, Vec<u8>) {
    let r = s.handle(&Label::Setup, rs_op::RS_ENVELOPE, &body(|w| { w.raw(&DISK); w.u64(group); w.bytes(bytes); }));
    (r.status, r.body.bytes().to_vec())
}

#[test]
fn a_new_machine_restores_the_persona_with_the_recovery_key_alone() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, k) = machine(d.path());

    // Setup's socket only; the wrong card opens nothing.
    assert_ne!(begin(&mut s, &Label::Vestibulum, REC, &o), status::OK);
    assert_ne!(begin(&mut s, &dispensatord(), REC, &o), status::OK);
    // Root on the ordinary socket (any jail's root looks the same there).
    assert_ne!(begin(&mut s, &Label::PrintBroker, REC, &o), status::OK);
    assert_eq!(begin(&mut s, &Label::Setup, [8; 32], &o), status::WRONG_ROOT);
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::DENIED, "nothing begun");
    assert!(k.lock().unwrap().loaded.is_empty());

    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::OK);
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::DENIED, "one restore at a time");
    {
        let ring = k.lock().unwrap();
        let (_, dk) = ring.loaded.iter().find(|(i, _)| i.key_id == o.disk_key_id && i.uuid == DISK && i.group == 0).unwrap();
        assert_eq!(dk.to_vec(), o.disk_key, "the disk opens here");
    }
    assert_eq!(envelope(&mut s, 8, &o.envelope).0, status::WRONG_ROOT, "another group's name");
    let (st, who) = envelope(&mut s, 7, &o.envelope);
    assert_eq!(st, status::OK);
    let mut r = Reader::new(&who);
    assert_eq!((r.str(64).unwrap(), r.str(64).unwrap()), ("alice", "work"));
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::DENIED, "one envelope per persona");

    // Only alice, only with the same card.
    assert_eq!(create(&mut s, "bob", REC), status::DENIED);
    assert_eq!(create(&mut s, "alice", [8; 32]), status::DENIED);
    assert_eq!(create(&mut s, "alice", REC), status::OK);
    // The disk key left the keyring at the end; it loads from its item.
    assert!(!k.lock().unwrap().loaded.iter().any(|(i, _)| i.key_id == o.disk_key_id && i.group == 0));

    // The disk is this machine's backup disk for Work now: its copy loads.
    let r = s.handle(&dispensatord(), volume_op::GK_LOAD, &body(|w| { w.str("alice"); w.raw(&DISK); }));
    assert_eq!(r.status, status::OK);
    assert_eq!(r.body.bytes()[..4], 1u32.to_le_bytes());
    let ring = k.lock().unwrap();
    let (ci, ck) = ring.loaded.iter().find(|(i, _)| i.uuid == DISK && i.group == 7).unwrap();
    assert_eq!(ck.to_vec(), o.work_key, "Work's own key, from the envelope");
    assert_eq!(ci.group, 7);
    drop(ring);
    // The old machine's folder names verify here: the same backup key,
    // from the same recovery key. Another group, disk text or caller: not.
    assert_eq!(names_mac(&mut s, "alice", 7, "3\tDocuments\n"), (status::OK, o.names.clone()));
    assert_ne!(names_mac(&mut s, "alice", 8, "3\tDocuments\n").1, o.names);
    assert_ne!(names_mac(&mut s, "alice", 7, "3\tPictures\n").1, o.names);
    assert_eq!(names_mac(&mut s, "bob", 7, "x").0, status::LOCKED);
    let r = s.handle(&Label::Service("horreumd".into()), volume_op::GK_NAMES, &body(|w| { w.str("alice"); w.raw(&DISK); w.u64(7); w.str(""); }));
    assert_eq!(r.status, status::DENIED, "only dispensatord");
    // And the disk's own key is alice's: its sheet names it.
    let (_, words) = s.verify_prompt(&dispensatord(), volume_op::GK_ADOPT, &body(|w| { w.str("alice"); w.str("work"); w.raw(&DISK); })).unwrap();
    assert!(words.contains("Backup disk"), "{words}");

    // Never again here, not even after a restart.
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::DENIED);
    drop(s);
    let (mut s, _) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::DENIED);
    // Not even when the stores look gone (not mounted yet, say): the mark
    // the first account left still says no.
    drop(s);
    std::fs::rename(d.path().join("users"), d.path().join("users.away")).unwrap();
    let (mut s, _) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::DENIED);
}

#[test]
fn a_restore_needs_an_envelope_and_ends_when_asked() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, k) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::OK);
    assert_eq!(create(&mut s, "alice", REC), status::DENIED, "no persona to restore yet");
    assert_eq!(s.handle(&Label::Setup, rs_op::RS_END, &[]).status, status::OK);
    assert!(k.lock().unwrap().loaded.is_empty(), "the disk key went with it");
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::DENIED);
    // Ended, the machine is a fresh one: an account is made as always,
    // and no restore can begin after it.
    assert_eq!(create(&mut s, "carol", [3; 32]), status::OK);
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::DENIED);
}

#[test]
fn the_first_login_binds_the_restored_key_to_this_machines_volume_once() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, k) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::OK);
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::OK);
    assert_eq!(create(&mut s, "alice", REC), status::OK);
    const HERE: [u8; 16] = [0x6b; 16];
    let vols = Label::Service("atrium-volumes".into());
    let call = |s: &mut State, who: &Label, persona: &str, done: u8| {
        let r = s.handle(who, volume_op::VK_RESTORED, &body(|w| { w.str("alice"); w.str(persona); w.raw(&HERE); w.u8(done); }));
        (r.status, r.body.bytes().to_vec())
    };
    let ask = |s: &mut State, who: &Label, persona: &str| call(s, who, persona, 0);
    assert_ne!(ask(&mut s, &dispensatord(), "work").0, status::OK, "atrium-volumes only");
    assert_eq!(ask(&mut s, &vols, "personal"), (status::OK, Vec::new()), "nothing restored there");
    let (st, a) = ask(&mut s, &vols, "work");
    assert_eq!(st, status::OK);
    assert_eq!(a.len(), 40);
    assert_eq!(a[16..24], 7u64.to_le_bytes(), "the old group id");
    assert_eq!(a[24..40], UUID, "the old key uuid, for GROUP_ADOPT");
    {
        let ring = k.lock().unwrap();
        let (i, key) = ring.loaded.iter().find(|(i, _)| i.uuid == HERE && i.group == 7).unwrap();
        assert!(i.restored, "loaded with TKEY_LOAD_RESTORED");
        assert_eq!(i.key_id.to_vec(), a[..16].to_vec());
        assert_eq!(key.to_vec(), o.work_key);
    }
    // GROUP_ADOPT failed (or atrium-volumes died before it): asked again,
    // the same answer, and the key is loaded marked again (the kernel's
    // mark is used by each attempt).
    k.lock().unwrap().loaded.iter_mut().for_each(|(i, _)| i.restored = false);
    assert_eq!(ask(&mut s, &vols, "work"), (status::OK, a.clone()));
    {
        let ring = k.lock().unwrap();
        let here: Vec<_> = ring.loaded.iter().filter(|(i, _)| i.uuid == HERE).collect();
        assert_eq!(here.len(), 1);
        assert!(here[0].0.restored);
    }
    // The group is made: done. Only then is nothing restored any more;
    // the bound key loads as any persona key does.
    assert_eq!(call(&mut s, &vols, "work", 1), (status::OK, Vec::new()));
    assert_eq!(ask(&mut s, &vols, "work"), (status::OK, Vec::new()));
    assert_eq!(call(&mut s, &vols, "work", 1), (status::OK, Vec::new()));
    k.lock().unwrap().loaded.clear();
    let r = s.handle(&vols, volume_op::VK_LOAD, &body(|w| { w.str("alice"); w.str("work"); w.raw(&a[..16]); w.raw(&HERE); w.u64(7); }));
    assert_eq!(r.status, status::OK);
    assert!(!k.lock().unwrap().loaded[0].0.restored, "an ordinary load carries no mark");
    // One bound item and the disk copy: the retry added no second.
    let r = s.handle(&vols, volume_op::PERSONA_DESTROY, &body(|w| { w.str("alice"); w.str("work"); }));
    assert_eq!(r.body.bytes(), 2u32.to_le_bytes());
}

#[test]
fn a_restored_key_is_refused_beside_another_group_key_and_done_needs_a_bind() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::OK);
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::OK);
    assert_eq!(create(&mut s, "alice", REC), status::OK);
    const HERE: [u8; 16] = [0x6b; 16];
    let vols = Label::Service("atrium-volumes".into());
    let call = |s: &mut State, done: u8| {
        s.handle(&vols, volume_op::VK_RESTORED, &body(|w| { w.str("alice"); w.str("work"); w.raw(&HERE); w.u8(done); })).status
    };
    assert_eq!(call(&mut s, 1), status::DENIED, "done before any bind");
    assert_eq!(call(&mut s, 2), status::DENIED);
    // Work got a new group here meanwhile: the restored key must not
    // make a second.
    let r = s.handle(&vols, volume_op::VK_MINT, &body(|w| { w.str("alice"); w.str("work"); w.raw(&HERE); w.u64(9); w.str("Work folders"); }));
    assert_eq!(r.status, status::OK);
    assert_eq!(call(&mut s, 0), status::DENIED);
}

#[test]
fn removing_a_restored_persona_removes_its_restored_keys() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = machine(d.path());
    assert_eq!(begin(&mut s, &Label::Setup, REC, &o), status::OK);
    assert_eq!(envelope(&mut s, 7, &o.envelope).0, status::OK);
    assert_eq!(create(&mut s, "alice", REC), status::OK);
    let r = s.handle(&Label::Service("atrium-volumes".into()), volume_op::PERSONA_DESTROY, &body(|w| { w.str("alice"); w.str("work"); }));
    assert_eq!(r.status, status::OK);
    assert_eq!(r.body.bytes(), 2u32.to_le_bytes(), "the restored folder key and the disk copy");
    let r = s.handle(&dispensatord(), volume_op::GK_LOAD, &body(|w| { w.str("alice"); w.raw(&DISK); }));
    assert_eq!(r.body.bytes()[..4], 0u32.to_le_bytes());
}

#[test]
fn a_tampered_envelope_or_slot_is_refused() {
    let o = old_machine();
    let d = tempfile::tempdir().unwrap();
    let (mut s, _) = machine(d.path());
    let mut bad = o.slot.clone();
    bad[70] ^= 1;
    let mut t = Old { slot: bad, ..o };
    assert_eq!(begin(&mut s, &Label::Setup, REC, &t), status::WRONG_ROOT);
    t.slot = old_machine().slot;
    // A slot from another old machine's disk key: not this disk's key id.
    assert_eq!(begin(&mut s, &Label::Setup, REC, &t), status::WRONG_ROOT);
}
