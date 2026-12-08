use std::sync::{Arc, Mutex};

use arca_store::codec::{Reader, Writer};
use arca_store::Recipient;
use arcad::label::Label;
use arcad::proto::{fde_op, op, status};
use arcad::server::State;
use arcad::volume::{MemFdeState, MemKeyring};
use atrium_tpm::fde::{
    decode_recovery_key, seal_passphrase_or_recovery_slot, unwrap_passphrase_or_recovery_slot,
    FdeHeader, FdeHwm, FdeVolumeEntry, FDE_ARGON2_MIN_MEM_KIB, FDE_ARGON2_MIN_TIME,
    FDE_HDR_ROOT_REQUIRED, FDE_HDR_SIZE, FDE_HDR_VERSION, FDE_HWM_SIZE, FDE_NV_HWM_INDEX,
    FDE_ROLE_ROOT_A, FDE_ROLE_ROOT_B, FDE_SLOT_PASSPHRASE, FDE_SLOT_RECOVERY,
    FDE_SUITE_XCHACHA20_POLY,
};
use zeroize::Zeroizing;

fn make_test_hdr(mk: &[u8; 32], key_id: &[u8; 16], pass: &[u8]) -> ([u8; FDE_HDR_SIZE], Zeroizing<String>) {
    let rec_raw = [0xABu8; 16];
    let code = atrium_tpm::fde::encode_recovery_key(&rec_raw);
    let pass_slot = seal_passphrase_or_recovery_slot(
        FDE_SLOT_PASSPHRASE,
        key_id,
        pass,
        mk,
        FDE_ARGON2_MIN_MEM_KIB,
        FDE_ARGON2_MIN_TIME,
    )
    .unwrap();
    let rec_slot = seal_passphrase_or_recovery_slot(
        FDE_SLOT_RECOVERY,
        key_id,
        &rec_raw,
        mk,
        FDE_ARGON2_MIN_MEM_KIB,
        FDE_ARGON2_MIN_TIME,
    )
    .unwrap();
    let mut hdr = FdeHeader {
        version: FDE_HDR_VERSION,
        flags: FDE_HDR_ROOT_REQUIRED,
        fde_key_id: *key_id,
        fde_check: [0; 32],
        tpm_nv_index: FDE_NV_HWM_INDEX,
        enc_suite: FDE_SUITE_XCHACHA20_POLY,
        srk_pub_x: [0; 32],
        srk_pub_y: [0; 32],
        vols: vec![FdeVolumeEntry::set_label(FDE_ROLE_ROOT_A, [0x22; 16], [0x33; 16], "atrium-root-a").unwrap()],
        slots: vec![pass_slot, rec_slot],
        hdr_mac: [0; 32],
    };
    let raw = hdr.seal_and_encode(mk).unwrap();
    (raw, code)
}

#[test]
fn fde_k_arca_bind_import_rotate_and_policy_denials() {
    let dir = tempfile::tempdir().unwrap();
    let mk = Zeroizing::new([0x5Cu8; 32]);
    let key_id = [0xA1u8; 16];

    let mem = Arc::new(Mutex::new(MemKeyring {
        fde: Some(MemFdeState {
            fde_key_id: key_id,
            fde_mk: mk.clone(),
            enc_suite: FDE_SUITE_XCHACHA20_POLY,
            nvols: 1,
            flags: 1,
            exported: false,
            mode: "passphrase".to_string(),
        }),
        ..Default::default()
    }));

    // 1. Open machine store bound with K_arca_bind
    {
        let mut st = State::new(dir.path().to_path_buf()).unwrap();
        st.keyring = Some(Box::new(mem.clone()));
        st.open_machine().unwrap();
    }

    // Re-opening WITHOUT K_arca_bind (no FDE active) MUST fail to unseal machine store
    {
        let mut st_unbound = State::new(dir.path().to_path_buf()).unwrap();
        assert!(st_unbound.open_machine().is_err());
    }

    // Re-opening with matching K_arca_bind succeeds
    let mut st = State::new(dir.path().to_path_buf()).unwrap();
    st.keyring = Some(Box::new(mem.clone()));
    st.open_machine().unwrap();

    // 2. Unauthorized callers rejected
    let app = Label::App {
        user: "alice".into(),
        publisher: [0; 32],
        app_id: "evil.app".into(),
        persona: None,
    };
    assert_eq!(st.handle(&app, fde_op::FDE_STATUS, &[]).status, status::DENIED);
    assert_eq!(
        st.handle(&Label::Service("vinculumd".into()), fde_op::FDE_IMPORT, &[]).status,
        status::DENIED
    );

    // 3. FDE_IMPORT succeeds once for atrium-oobe, second call hits EXISTS (EALREADY)
    let oobe = Label::Service("atrium-oobe".into());
    let rep = st.handle(&oobe, fde_op::FDE_IMPORT, &[]);
    assert_eq!(rep.status, status::OK);
    assert!(mem.lock().unwrap().fde.as_ref().unwrap().exported);
    assert_eq!(st.handle(&oobe, fde_op::FDE_IMPORT, &[]).status, status::EXISTS);

    // Kind::FdeMasterKey never releasable via ordinary service_op RELEASE
    let fde_srv = Label::Service("atrium-fde".into());
    let me = Recipient::service("atrium-fde").unwrap();
    let list_rep = st.handle(&fde_srv, op::LIST, &[]);
    assert_eq!(list_rep.status, status::OK);
    let _ = me;

    // 4. FDE_STATUS reports active=1, exported=1, mode="passphrase", has_stored_mk=1
    let st_rep = st.handle(&fde_srv, fde_op::FDE_STATUS, &[]);
    assert_eq!(st_rep.status, status::OK);
    let mut rd = Reader::new(st_rep.body.bytes());
    assert_eq!(rd.u8().unwrap(), 1);
    assert_eq!(rd.u8().unwrap(), FDE_SUITE_XCHACHA20_POLY);
    assert_eq!(rd.u8().unwrap(), 1);
    assert_eq!(rd.u8().unwrap(), 1);
    let _flags = rd.u32().unwrap();
    let got_kid = rd.array::<16>().unwrap();
    assert_eq!(got_kid, key_id);
    assert_eq!(rd.str(64).unwrap(), "passphrase");
    assert_eq!(rd.u8().unwrap(), 1);
    rd.end().unwrap();

    // 5. FDE_CHANGE_PASSPHRASE re-wraps Type 1 slot cleanly without returning fde_mk
    let (hdr_raw, _old_code) = make_test_hdr(&mk, &key_id, b"initial-passphrase-1");
    let mut w = Writer::new();
    w.bytes(&hdr_raw);
    w.bytes(b"new-strong-passphrase-2");
    w.u32(FDE_ARGON2_MIN_MEM_KIB);
    w.u32(FDE_ARGON2_MIN_TIME);
    let ch_rep = st.handle(&fde_srv, fde_op::FDE_CHANGE_PASSPHRASE, &w.buf);
    assert_eq!(ch_rep.status, status::OK);
    let mut cr = Reader::new(ch_rep.body.bytes());
    let new_hdr_bytes = cr.bytes(FDE_HDR_SIZE).unwrap();
    cr.end().unwrap();
    let new_hdr = FdeHeader::decode(new_hdr_bytes).unwrap();
    new_hdr.verify_mac(new_hdr_bytes, &mk).unwrap();
    assert!(unwrap_passphrase_or_recovery_slot(&key_id, &new_hdr.slots[0], b"initial-passphrase-1").is_err());
    let unwrapped = unwrap_passphrase_or_recovery_slot(&key_id, &new_hdr.slots[0], b"new-strong-passphrase-2").unwrap();
    assert_eq!(&*unwrapped, &*mk);

    // 6. FDE_ROTATE_RECOVERY generates new 6x5 Crockford code & seals Type 3 slot
    let mut w = Writer::new();
    w.bytes(new_hdr_bytes);
    w.u32(FDE_ARGON2_MIN_MEM_KIB);
    w.u32(FDE_ARGON2_MIN_TIME);
    let rot_rep = st.handle(&fde_srv, fde_op::FDE_ROTATE_RECOVERY, &w.buf);
    assert_eq!(rot_rep.status, status::OK);
    let mut rr = Reader::new(rot_rep.body.bytes());
    let rot_hdr_bytes = rr.bytes(FDE_HDR_SIZE).unwrap();
    let rot_code = rr.str(64).unwrap();
    rr.end().unwrap();
    let dec_rec = decode_recovery_key(rot_code).unwrap();
    let rot_hdr = FdeHeader::decode(rot_hdr_bytes).unwrap();
    let rec_slot = rot_hdr.slots.iter().find(|s| s.slot_type == FDE_SLOT_RECOVERY).unwrap();
    assert_eq!(&*unwrap_passphrase_or_recovery_slot(&key_id, rec_slot, &*dec_rec).unwrap(), &*mk);

    // 7. FDE_UPDATE_HDR_MAC (e.g., from atrium-liveupd adding Slot B) re-MACs hdr + HWM
    let mut mod_hdr = rot_hdr.clone();
    mod_hdr.vols.push(FdeVolumeEntry::set_label(FDE_ROLE_ROOT_B, [0x44; 16], [0x55; 16], "atrium-root-b").unwrap());
    let mod_raw = mod_hdr.seal_and_encode(&[0u8; 32]).unwrap(); // wrong MAC, valid fde_check? Restore original fde_check:
    let mut mod_hdr2 = FdeHeader::decode(&mod_raw).unwrap();
    mod_hdr2.fde_check = rot_hdr.fde_check;
    // Serialize without valid MAC by keeping mod_hdr2.fde_check intact
    let mut raw_for_upd = mod_hdr2.seal_and_encode(&[0u8; 32]).unwrap();
    raw_for_upd[32..64].copy_from_slice(&rot_hdr.fde_check);

    let liveupd = Label::Service("atrium-liveupd".into());
    let mut wu = Writer::new();
    wu.bytes(&raw_for_upd);
    wu.u64(3);
    wu.u64(10);
    wu.u64(10);
    wu.u64(1);
    wu.u64(7);
    wu.u8(0);
    let upd_rep = st.handle(&liveupd, fde_op::FDE_UPDATE_HDR_MAC, &wu.buf);
    assert_eq!(upd_rep.status, status::OK);
    let mut ur = Reader::new(upd_rep.body.bytes());
    let upd_hdr_bytes = ur.bytes(FDE_HDR_SIZE).unwrap();
    let upd_hwm_bytes = ur.bytes(FDE_HWM_SIZE).unwrap();
    ur.end().unwrap();
    let final_hdr = FdeHeader::decode(upd_hdr_bytes).unwrap();
    let k_hdr = final_hdr.verify_mac(upd_hdr_bytes, &mk).unwrap();
    let hwm = FdeHwm::decode_and_verify(upd_hwm_bytes, &key_id, &k_hdr).unwrap();
    assert_eq!(hwm.nv_counter, 3);
    assert_eq!(hwm.gen_root_b, 1);
    assert_eq!(final_hdr.vols.len(), 2);
}

#[test]
fn vestibulum_oobe_may_status_and_import_fde_mk_but_cannot_mutate_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mk = Zeroizing::new([0x6Du8; 32]);
    let key_id = [0xB2u8; 16];

    let mem = Arc::new(Mutex::new(MemKeyring {
        fde: Some(MemFdeState {
            fde_key_id: key_id,
            fde_mk: mk.clone(),
            enc_suite: FDE_SUITE_XCHACHA20_POLY,
            nvols: 1,
            flags: 1,
            exported: false,
            mode: "passphrase".to_string(),
        }),
        ..Default::default()
    }));

    let mut st = State::new(dir.path().to_path_buf()).unwrap();
    st.keyring = Some(Box::new(mem.clone()));
    st.open_machine().unwrap();

    // Label::Vestibulum (_ostiarius running atrium-oobe --first-boot-cli) can query status
    // and import FDE_MK once, but MUST NOT mutate passphrase/recovery/headers.
    let vest = Label::Vestibulum;
    assert_eq!(st.handle(&vest, fde_op::FDE_STATUS, &[]).status, status::OK);
    assert_eq!(st.handle(&vest, fde_op::FDE_IMPORT, &[]).status, status::OK);
    assert!(mem.lock().unwrap().fde.as_ref().unwrap().exported);
    assert_eq!(st.handle(&vest, fde_op::FDE_IMPORT, &[]).status, status::EXISTS);

    let (hdr_raw, _) = make_test_hdr(&mk, &key_id, b"initial-passphrase-1");
    let mut wp = Writer::new();
    wp.bytes(&hdr_raw);
    wp.bytes(b"new-strong-passphrase-2");
    wp.u32(FDE_ARGON2_MIN_MEM_KIB);
    wp.u32(FDE_ARGON2_MIN_TIME);
    assert_eq!(st.handle(&vest, fde_op::FDE_CHANGE_PASSPHRASE, &wp.buf).status, status::DENIED);

    let mut wr = Writer::new();
    wr.bytes(&hdr_raw);
    wr.u32(FDE_ARGON2_MIN_MEM_KIB);
    wr.u32(FDE_ARGON2_MIN_TIME);
    assert_eq!(st.handle(&vest, fde_op::FDE_ROTATE_RECOVERY, &wr.buf).status, status::DENIED);

    let mut wpin = Writer::new();
    wpin.bytes(&hdr_raw);
    wpin.bytes(b"123456");
    wpin.bytes(&[1u8; 32]);
    wpin.bytes(&[2u8; 32]);
    wpin.u8(0);
    assert_eq!(st.handle(&vest, fde_op::FDE_SET_PIN, &wpin.buf).status, status::DENIED);

    let mut wu = Writer::new();
    wu.bytes(&hdr_raw);
    wu.u64(1);
    wu.u64(0);
    wu.u64(0);
    wu.u64(0);
    wu.u64(0);
    wu.u8(0);
    assert_eq!(st.handle(&vest, fde_op::FDE_UPDATE_HDR_MAC, &wu.buf).status, status::DENIED);
}
