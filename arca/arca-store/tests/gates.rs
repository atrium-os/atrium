//! arca.md §11 A0 gates that the store alone can prove, plus the
//! properties the rest of Arca leans on.

use std::fs;

use arca_store::*;

fn root(b: u8) -> RootKey {
    RootKey::from_bytes(&[b; 32]).unwrap()
}

fn mail() -> Recipient {
    Recipient::endpoint(Scheme::Https, "mail.example", 443, None).unwrap()
}

fn evil() -> Recipient {
    Recipient::endpoint(Scheme::Https, "evil.example", 443, None).unwrap()
}

fn add(s: &mut Store, r: &Recipient, class: Class, value: &[u8]) -> ItemMeta {
    s.add(NewItem {
        persona: "main",
        recipient: r.clone(),
        class,
        kind: Kind::Password,
        provenance: Provenance::UserTyped,
        account: "alice",
        scope: b"",
        value,
    })
    .unwrap()
}

fn who(r: &Recipient) -> Access<'_> {
    Access { persona: "main", recipient: r }
}

#[test]
fn release_only_to_the_bound_recipient() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"hunter2");
    let (_, v) = s.release(&m.id, &who(&mail()), None).unwrap();
    assert_eq!(v.as_ref(), b"hunter2");

    // Another recipient, a scheme downgrade, another port, another persona,
    // a parent domain: all denied, indistinguishable from "no such item".
    for r in [
        evil(),
        Recipient::endpoint(Scheme::Http, "mail.example", 443, None).unwrap(),
        Recipient::endpoint(Scheme::Https, "mail.example", 8443, None).unwrap(),
        Recipient::endpoint(Scheme::Https, "example", 443, None).unwrap(),
        Recipient::endpoint(Scheme::Https, "mail.example", 443, Some("news.example")).unwrap(),
    ] {
        assert!(matches!(s.release(&m.id, &who(&r), None), Err(Error::Denied)), "{r:?}");
    }
    let other_persona = Access { persona: "work", recipient: &mail() };
    assert!(matches!(s.release(&m.id, &other_persona, None), Err(Error::Denied)));
    assert!(matches!(s.release(&ItemId::random(), &who(&mail()), None), Err(Error::Denied)));
    assert!(s.list(&who(&evil())).unwrap().is_empty());
}

#[test]
fn app_identity_needs_publisher_and_app_id() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let a = Recipient::app([7; 32], "org.example.mail").unwrap();
    let m = add(&mut s, &a, Class::WhileUnlocked, b"dbpass");
    // Same app id, different publisher (an app id that changed hands).
    let b = Recipient::app([8; 32], "org.example.mail").unwrap();
    assert!(matches!(s.release(&m.id, &who(&b), None), Err(Error::Denied)));
    let c = Recipient::app([7; 32], "org.example.mail2").unwrap();
    assert!(matches!(s.release(&m.id, &who(&c), None), Err(Error::Denied)));
    assert!(s.release(&m.id, &who(&a), None).is_ok());
}

#[test]
fn non_canonical_recipients_are_refused() {
    for h in ["Mail.example", "mail.example.", ".mail.example", "mail..example", "-a.example", "10.0.0.1", "", "mail_x.example", "ex ample"] {
        assert!(Recipient::endpoint(Scheme::Https, h, 443, None).is_err(), "{h}");
    }
    assert!(Recipient::endpoint(Scheme::Https, "mail.example", 0, None).is_err());
    assert!(Recipient::app([0; 32], "a/b").is_err());
}

#[test]
fn a_record_moved_between_recipients_fails_to_decrypt() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    add(&mut s, &mail(), Class::WhileUnlocked, b"mail-secret");
    let e = add(&mut s, &evil(), Class::WhileUnlocked, b"evil-secret");
    drop(s);

    // An attacker who can edit the store swaps the item records (everything
    // after the group header) between the two group files.
    let groups: Vec<_> = fs::read_dir(d.path().join("groups")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(groups.len(), 2);
    let a = fs::read(&groups[0]).unwrap();
    let b = fs::read(&groups[1]).unwrap();
    let split = |f: &[u8]| {
        let hl = u32::from_le_bytes(f[25..29].try_into().unwrap()) as usize;
        29 + hl
    };
    let (sa, sb) = (split(&a), split(&b));
    let a2 = [&a[..sa], &b[sb..]].concat();
    let b2 = [&b[..sb], &a[sa..]].concat();
    fs::write(&groups[0], a2).unwrap();
    fs::write(&groups[1], b2).unwrap();

    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root(1)).unwrap();
    // Evil's group now holds mail's record under mail's id: it must not open
    // for evil, nor anywhere else.
    for r in [evil(), mail()] {
        for m in s.list(&who(&r)).into_iter().flatten() {
            panic!("moved record listed: {m:?}");
        }
    }
    assert!(s.list(&who(&evil())).is_err());
    assert!(s.release(&e.id, &who(&evil()), None).is_err());
}

#[test]
fn a_record_replayed_at_an_old_version_fails() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"v1");
    let g = fs::read_dir(d.path().join("groups")).unwrap().next().unwrap().unwrap().path();
    let old = fs::read(&g).unwrap();
    s.update(&m.id, &who(&mail()), b"v2", None).unwrap();
    let new = fs::read(&g).unwrap();
    // Splice the old sealed value into the new file under the new version.
    let tail = |f: &[u8]| f.len() - (24 + 2 + 16 + 4);
    let mut spliced = new[..tail(&new)].to_vec();
    spliced.extend_from_slice(&old[tail(&old)..]);
    fs::write(&g, &spliced).unwrap();
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root(1)).unwrap();
    assert!(matches!(s.release(&m.id, &who(&mail()), None), Err(Error::Unsealed)));
}

#[test]
fn while_unlocked_is_unreadable_after_lock() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let pw = add(&mut s, &mail(), Class::WhileUnlocked, b"pw");
    let ck = add(&mut s, &mail(), Class::AfterFirstUnlock, b"cookie");
    s.lock();
    assert_eq!(s.state(), LockState::Locked);
    // The password is gone, not merely refused: even its existence isn't
    // in memory while locked.
    assert!(matches!(s.release(&pw.id, &who(&mail()), None), Err(Error::Denied)));
    assert!(matches!(s.add(NewItem {
        persona: "main", recipient: mail(), class: Class::WhileUnlocked, kind: Kind::Password,
        provenance: Provenance::UserTyped, account: "", scope: b"", value: b"x" }), Err(Error::Locked)));
    // Cookies keep working for pages already open (§6.2).
    assert_eq!(s.release(&ck.id, &who(&mail()), None).unwrap().1.as_ref(), b"cookie");
    s.unlock(&root(1)).unwrap();
    assert_eq!(s.release(&pw.id, &who(&mail()), None).unwrap().1.as_ref(), b"pw");
}

#[test]
fn sealed_after_boot_until_unlock() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let ck = add(&mut s, &mail(), Class::AfterFirstUnlock, b"cookie");
    drop(s);
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert_eq!(s.state(), LockState::Sealed);
    assert!(s.release(&ck.id, &who(&mail()), None).is_err());
    assert!(matches!(s.unlock(&root(2)), Err(Error::WrongRootKey)));
    assert_eq!(s.state(), LockState::Sealed);
    s.unlock(&root(1)).unwrap();
    assert!(s.release(&ck.id, &who(&mail()), None).is_ok());
}

#[test]
fn verify_each_use_needs_a_fresh_check_each_time() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let m = add(&mut s, &mail(), Class::VerifyEachUse, b"crown-jewels");
    assert!(matches!(s.release(&m.id, &who(&mail()), None), Err(Error::NeedsVerification)));
    let (_, v) = s.release(&m.id, &who(&mail()), Some(UserVerified::vouched_by_vestibulum())).unwrap();
    assert_eq!(v.as_ref(), b"crown-jewels");
    // Listing shows it exists while unlocked, without the value.
    assert_eq!(s.list(&who(&mail())).unwrap().len(), 1);
    s.lock();
    assert!(s.release(&m.id, &who(&mail()), Some(UserVerified::vouched_by_vestibulum())).is_err());
}

#[test]
fn forget_destroys_the_recipient_only() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let a = add(&mut s, &mail(), Class::WhileUnlocked, b"a");
    add(&mut s, &mail(), Class::AfterFirstUnlock, b"b");
    let e = add(&mut s, &evil(), Class::WhileUnlocked, b"e");
    assert_eq!(s.forget(&who(&mail())).unwrap(), 2);
    assert!(s.release(&a.id, &who(&mail()), None).is_err());
    assert!(s.release(&e.id, &who(&evil()), None).is_ok());
    drop(s);
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root(1)).unwrap();
    assert!(s.list(&who(&mail())).unwrap().is_empty());
    assert_eq!(s.recipients().unwrap(), vec![("main".to_string(), evil())]);
}

#[test]
fn passcode_change_rewraps_the_master_only() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"pw");
    assert!(matches!(s.rewrap_root(&root(9), &root(2)), Err(Error::WrongRootKey)));
    s.rewrap_root(&root(1), &root(2)).unwrap();
    drop(s);
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert!(matches!(s.unlock(&root(1)), Err(Error::WrongRootKey)));
    s.unlock(&root(2)).unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"pw");
}

#[test]
fn the_store_is_bound_to_its_user() {
    let d = tempfile::tempdir().unwrap();
    Store::create(d.path(), "alice", &root(1)).unwrap();
    assert!(Store::open(d.path(), "bob").is_err());
    // Rewriting the user name in the header breaks the master key's AAD.
    let h = d.path().join("header");
    let mut b = fs::read(&h).unwrap();
    let pos = b.windows(5).position(|w| w == b"alice").unwrap();
    b[pos..pos + 5].copy_from_slice(b"mallo");
    fs::write(&h, b).unwrap();
    let mut s = Store::open(d.path(), "mallo").unwrap();
    assert!(matches!(s.unlock(&root(1)), Err(Error::WrongRootKey)));
}

#[test]
fn nothing_secret_on_disk_in_clear() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    add(&mut s, &mail(), Class::WhileUnlocked, b"PLAINTEXT-SECRET");
    for e in fs::read_dir(d.path().join("groups")).unwrap() {
        let b = fs::read(e.unwrap().path()).unwrap();
        for needle in [&b"PLAINTEXT-SECRET"[..], b"mail.example", b"alice", b"main"] {
            assert!(b.windows(needle.len()).all(|w| w != needle), "{:?} in clear", std::str::from_utf8(needle));
        }
    }
}

#[test]
fn files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path().join("st").as_path(), "alice", &root(1)).unwrap();
    add(&mut s, &mail(), Class::WhileUnlocked, b"x");
    let st = d.path().join("st");
    assert_eq!(fs::metadata(st.join("header")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(st.join("groups")).unwrap().permissions().mode() & 0o777, 0o700);
    for e in fs::read_dir(st.join("groups")).unwrap() {
        assert_eq!(e.unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn argon2_root_key_is_deterministic_per_salt() {
    let salt = [3u8; 16];
    let a = RootKey::derive(b"correct horse", &salt, KdfParams::TEST).unwrap();
    let b = RootKey::derive(b"correct horse", &salt, KdfParams::TEST).unwrap();
    let c = RootKey::derive(b"correct horse", &[4u8; 16], KdfParams::TEST).unwrap();
    assert_eq!(a.as_bytes(), b.as_bytes());
    assert_ne!(a.as_bytes(), c.as_bytes());
}

/// Positive control plus mutation: every single-byte flip and truncation of
/// a valid group file is refused cleanly (no panic, no wrong value).
#[test]
fn corrupted_group_files_fail_closed() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"pw");
    drop(s);
    let g = fs::read_dir(d.path().join("groups")).unwrap().next().unwrap().unwrap().path();
    let good = fs::read(&g).unwrap();
    let check = |bytes: &[u8]| {
        fs::write(&g, bytes).unwrap();
        let mut s = Store::open(d.path(), "alice").unwrap();
        match s.unlock(&root(1)) {
            Err(_) => None,
            Ok(()) => s.release(&m.id, &who(&mail()), None).ok().map(|(_, v)| v.as_ref().to_vec()),
        }
    };
    assert_eq!(check(&good), Some(b"pw".to_vec()));
    for i in 0..good.len() {
        let mut b = good.clone();
        b[i] ^= 0x41;
        let got = check(&b);
        assert!(got.is_none() || got.as_deref() == Some(b"pw"), "flip at {i} gave {got:?}");
        // A flip anywhere outside the tolerated length fields must fail.
        if i >= 8 {
            assert!(got.is_none(), "flip at {i} accepted");
        }
    }
    for n in 0..good.len() {
        assert!(check(&good[..n]).is_none(), "truncation to {n} accepted");
    }
}

#[test]
fn rollback_counter_persists_and_rejects_tampered_or_rolled_back_header() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(1)).unwrap();
    assert_eq!(s.rollback_counter(), 0);
    s.set_rollback_counter(5).unwrap();
    assert_eq!(s.rollback_counter(), 5);
    assert!(matches!(s.set_rollback_counter(4), Err(Error::Rollback)));
    // Setting rollback counter also works while Locked (AFU resident).
    s.lock();
    s.set_rollback_counter(7).unwrap();
    assert_eq!(s.rollback_counter(), 7);
    drop(s);

    // Reopen validates counter against NV high-water mark.
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert_eq!(s.rollback_counter(), 7);
    s.check_rollback(7).unwrap();
    assert!(matches!(s.check_rollback(8), Err(Error::Rollback)));
    s.unlock(&root(1)).unwrap();
    drop(s);

    // Tampering with the plaintext rollback_counter in the header must fail AEAD verification on unlock.
    let h = d.path().join("header");
    let mut bytes = fs::read(&h).unwrap();
    // Counter u64 LE sits right before the 4-byte length prefix + 48-byte hdr_rollback.
    let c_off = bytes.len() - (8 + 4 + 48);
    assert_eq!(u64::from_le_bytes(bytes[c_off..c_off + 8].try_into().unwrap()), 7);
    bytes[c_off..c_off + 8].copy_from_slice(&8u64.to_le_bytes());
    fs::write(&h, &bytes).unwrap();
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert_eq!(s.rollback_counter(), 8);
    assert!(matches!(s.unlock(&root(1)), Err(Error::Unsealed)));

    // Legacy ARCAHDR1 header (no rollback field) opens with counter 0 and fails check_rollback(1).
    let d_v1 = tempfile::tempdir().unwrap();
    let mut s_v1 = Store::create(d_v1.path(), "alice", &root(1)).unwrap();
    drop(s_v1);
    let h_v1 = d_v1.path().join("header");
    let mut b_v1 = fs::read(&h_v1).unwrap();
    b_v1[..8].copy_from_slice(b"ARCAHDR1");
    b_v1.truncate(b_v1.len() - (8 + 4 + 48));
    fs::write(&h_v1, &b_v1).unwrap();
    s_v1 = Store::open(d_v1.path(), "alice").unwrap();
    assert_eq!(s_v1.rollback_counter(), 0);
    s_v1.check_rollback(0).unwrap();
    assert!(matches!(s_v1.check_rollback(1), Err(Error::Rollback)));
    s_v1.unlock(&root(1)).unwrap();
}

#[test]
fn tpm_enrolled_store_requires_recovery_key_and_recovers_master() {
    let d = tempfile::tempdir().unwrap();
    assert!(matches!(
        Store::create_with_options(d.path(), "alice", &root(1), None, true, None),
        Err(Error::RecoveryRequired)
    ));
    let rec = root(9);
    let rec_pub = [0x44u8; 32];
    let mut s = Store::create_with_options(d.path(), "alice", &root(1), Some(&rec), true, Some(rec_pub)).unwrap();
    assert!(s.has_recovery());
    assert!(s.is_tpm_enrolled());
    assert_eq!(s.recovery_pubkey(), Some(rec_pub));
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"secret-before-tpm-loss");
    drop(s);

    let mut s = Store::open(d.path(), "alice").unwrap();
    assert!(s.has_recovery());
    assert!(s.is_tpm_enrolled());
    assert!(matches!(s.verify_recovery(&root(2)), Err(Error::WrongRootKey)));
    s.verify_recovery(&rec).unwrap();
    assert!(matches!(
        s.recover_root_with_personas(&root(2), &root(3), true, None, &std::collections::HashMap::new()),
        Err(Error::WrongRootKey)
    ));
    s.recover_root_with_personas(&rec, &root(3), true, None, &std::collections::HashMap::new())
        .unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"secret-before-tpm-loss");
    drop(s);

    let mut s = Store::open(d.path(), "alice").unwrap();
    assert!(matches!(s.unlock(&root(1)), Err(Error::WrongRootKey)));
    s.unlock(&root(3)).unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"secret-before-tpm-loss");
}

#[test]
fn persona_wrapping_secret_rotation_invalidates_old_group_blobs() {
    use std::collections::HashMap;
    let d = tempfile::tempdir().unwrap();
    let rec = root(9);
    let mut s = Store::create_with_options(d.path(), "alice", &root(1), Some(&rec), true, None).unwrap();
    let sec1 = secret::LockedBuf::from_slice(&[0x11u8; 32]).unwrap();
    s.rotate_persona_secret("main", sec1).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"kept-across-rotation");
    let g_path = fs::read_dir(d.path().join("groups")).unwrap().next().unwrap().unwrap().path();
    let old_group_bytes = fs::read(&g_path).unwrap();

    // Rotate persona wrapping secret to sec2: surviving item remains readable under sec2.
    let sec2 = secret::LockedBuf::from_slice(&[0x22u8; 32]).unwrap();
    s.rotate_persona_secret("main", sec2).unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"kept-across-rotation");
    drop(s);

    // Reopen with sec2 works.
    let mut map2 = HashMap::new();
    map2.insert("main".to_string(), secret::LockedBuf::from_slice(&[0x22u8; 32]).unwrap());
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock_with_personas(&root(1), &map2).unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"kept-across-rotation");
    drop(s);

    // Restoring old group file (wrapped with sec1) MUST fail to decrypt under sec2 or no secret.
    fs::write(&g_path, &old_group_bytes).unwrap();
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert!(matches!(s.unlock_with_personas(&root(1), &map2), Err(Error::Unsealed)));
    assert!(matches!(s.unlock(&root(1)), Err(Error::Unsealed)));
}

#[test]
fn device_bound_kinds_have_key_shape() {
    assert_eq!(Kind::DbscKey.shape(), Shape::Key);
    assert_eq!(Kind::DeviceBoundP256.shape(), Shape::Key);
    assert_eq!(Kind::FdeMasterKey.shape(), Shape::Key);
    assert_eq!(Kind::from_u16(0x10A).unwrap(), Kind::FdeMasterKey);
}

#[test]
fn failed_load_groups_restores_lock_state_and_secrets() {
    let d = tempfile::tempdir().unwrap();
    let rec = root(88);
    let mut s = Store::create_with_options(d.path(), "alice", &root(1), Some(&rec), true, Some([0x33; 32])).unwrap();
    let mut map1 = std::collections::HashMap::new();
    map1.insert("main".to_string(), secret::LockedBuf::from_slice(&[0x11u8; 32]).unwrap());
    s.rotate_persona_secret("main", secret::LockedBuf::from_slice(&[0x11u8; 32]).unwrap()).unwrap();

    let wu = s
        .add(NewItem {
            persona: "main",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "wu@example.com",
            scope: b"",
            value: b"while-unlocked-secret",
        })
        .unwrap();
    let afu = s
        .add(NewItem {
            persona: "main",
            recipient: mail(),
            class: Class::AfterFirstUnlock,
            kind: Kind::OAuthToken,
            provenance: Provenance::AppMinted,
            account: "afu@example.com",
            scope: b"",
            value: b"after-first-unlock-secret",
        })
        .unwrap();
    s.lock();
    assert_eq!(s.state(), LockState::Locked);

    // Unlocking without the required persona secret fails in load_groups() and MUST leave the store Locked.
    assert!(matches!(s.unlock(&root(1)), Err(Error::Unsealed)));
    assert_eq!(s.state(), LockState::Locked);
    // WhileUnlocked items must stay inaccessible and writes must fail with Error::Locked, while AfterFirstUnlock items remain intact.
    assert!(s.release(&wu.id, &who(&mail()), None).is_err());
    assert!(matches!(
        s.add(NewItem {
            persona: "main",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "blocked@example.com",
            scope: b"",
            value: b"nope",
        }),
        Err(Error::Locked)
    ));
    assert_eq!(
        s.release(&afu.id, &who(&mail()), None).unwrap().1.as_ref(),
        b"after-first-unlock-secret"
    );

    // Recovering without the required persona secret also fails in load_groups() without leaving the store Unlocked.
    assert!(matches!(
        s.recover_root_with_personas(&rec, &root(2), true, Some([0x33; 32]), &std::collections::HashMap::new()),
        Err(Error::Unsealed)
    ));
    assert_eq!(s.state(), LockState::Locked);
    assert!(s.release(&wu.id, &who(&mail()), None).is_err());

    // On a freshly opened Sealed store, a failed unlock_with_personas leaves the store Sealed.
    let mut s_sealed = Store::open(d.path(), "alice").unwrap();
    assert_eq!(s_sealed.state(), LockState::Sealed);
    assert!(matches!(s_sealed.unlock(&root(2)), Err(Error::Unsealed)));
    assert_eq!(s_sealed.state(), LockState::Sealed);

    // Now providing the right persona secret unlocks cleanly with the new root.
    s_sealed.unlock_with_personas(&root(2), &map1).unwrap();
    assert_eq!(s_sealed.state(), LockState::Unlocked);
    assert_eq!(
        s_sealed.release(&wu.id, &who(&mail()), None).unwrap().1.as_ref(),
        b"while-unlocked-secret"
    );
}

#[test]
fn lock_persona_evicts_only_target_persona_and_rejects_access_until_unlocked() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(7)).unwrap();
    let vol = Recipient::service("atrium-volumes").unwrap();
    let work_vk = s
        .add(NewItem {
            persona: "work",
            recipient: vol.clone(),
            class: Class::AfterFirstUnlock,
            kind: Kind::VolumeKey,
            provenance: Provenance::ArcaGenerated,
            account: "work-vol",
            scope: b"vk-scope-work",
            value: b"work-volume-key-material-32bytes",
        })
        .unwrap();
    let work_pw = s
        .add(NewItem {
            persona: "work",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "alice@work",
            scope: b"",
            value: b"work-pw",
        })
        .unwrap();
    let school_pw = s
        .add(NewItem {
            persona: "school",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "alice@school",
            scope: b"",
            value: b"school-pw",
        })
        .unwrap();

    s.lock_persona("work").unwrap();
    assert!(s.is_persona_locked("work"));
    assert!(!s.is_persona_locked("school"));

    let work_vol = Access { persona: "work", recipient: &vol };
    let work_mail = Access { persona: "work", recipient: &mail() };
    let school_mail = Access { persona: "school", recipient: &mail() };
    assert!(matches!(s.release(&work_vk.id, &work_vol, None), Err(Error::Locked)));
    assert!(matches!(s.release(&work_pw.id, &work_mail, None), Err(Error::Locked)));
    assert!(matches!(s.list(&work_mail), Err(Error::Locked)));
    assert!(matches!(
        s.add(NewItem {
            persona: "work",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "blocked",
            scope: b"",
            value: b"x",
        }),
        Err(Error::Locked)
    ));

    // Another persona remains unaffected.
    assert_eq!(s.release(&school_pw.id, &school_mail, None).unwrap().1.as_ref(), b"school-pw");

    s.unlock_persona("work", None).unwrap();
    assert!(!s.is_persona_locked("work"));
    assert_eq!(s.release(&work_vk.id, &work_vol, None).unwrap().1.as_ref(), b"work-volume-key-material-32bytes");
    assert_eq!(s.release(&work_pw.id, &work_mail, None).unwrap().1.as_ref(), b"work-pw");
}

#[test]
fn lock_persona_evicts_tpm_persona_secret_and_unlock_requires_it() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(8)).unwrap();
    let sec_work = arca_store::secret::LockedBuf::from_slice(&[0x42u8; 32]).unwrap();
    let sec_fin = arca_store::secret::LockedBuf::from_slice(&[0x43u8; 32]).unwrap();
    let wrong = arca_store::secret::LockedBuf::from_slice(&[0x99u8; 32]).unwrap();
    s.rotate_persona_secret("work", sec_work).unwrap();
    s.rotate_persona_secret("finance", sec_fin).unwrap();

    let work_item = s
        .add(NewItem {
            persona: "work",
            recipient: mail(),
            class: Class::AfterFirstUnlock,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "w",
            scope: b"",
            value: b"w-sec",
        })
        .unwrap();
    let fin_item = s
        .add(NewItem {
            persona: "finance",
            recipient: mail(),
            class: Class::AfterFirstUnlock,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "f",
            scope: b"",
            value: b"f-sec",
        })
        .unwrap();

    s.lock_persona("work").unwrap();
    s.lock_persona("finance").unwrap();
    assert!(!s.has_persona_secret("work"));
    assert!(!s.has_persona_secret("finance"));

    // Wrong or missing secret fails closed even while another persona is still locked.
    assert!(matches!(s.unlock_persona("work", None), Err(Error::Unsealed)));
    assert!(s.is_persona_locked("work"));
    assert!(matches!(s.unlock_persona("work", Some(wrong)), Err(Error::Unsealed)));
    assert!(s.is_persona_locked("work"));

    let right_work = arca_store::secret::LockedBuf::from_slice(&[0x42u8; 32]).unwrap();
    s.unlock_persona("work", Some(right_work)).unwrap();
    assert!(!s.is_persona_locked("work"));
    assert!(s.has_persona_secret("work"));
    assert!(s.is_persona_locked("finance"));
    assert_eq!(
        s.release(&work_item.id, &Access { persona: "work", recipient: &mail() }, None).unwrap().1.as_ref(),
        b"w-sec"
    );

    let right_fin = arca_store::secret::LockedBuf::from_slice(&[0x43u8; 32]).unwrap();
    s.unlock_persona("finance", Some(right_fin)).unwrap();
    assert_eq!(
        s.release(&fin_item.id, &Access { persona: "finance", recipient: &mail() }, None).unwrap().1.as_ref(),
        b"f-sec"
    );
}

#[test]
fn lock_and_unlock_whole_store_clears_locked_personas() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root(9)).unwrap();
    let item = s
        .add(NewItem {
            persona: "work",
            recipient: mail(),
            class: Class::WhileUnlocked,
            kind: Kind::Password,
            provenance: Provenance::UserTyped,
            account: "a",
            scope: b"",
            value: b"v",
        })
        .unwrap();
    s.lock_persona("work").unwrap();
    assert!(s.is_persona_locked("work"));
    s.lock();
    assert!(!s.is_persona_locked("work"));
    s.unlock(&root(9)).unwrap();
    assert!(!s.is_persona_locked("work"));
    assert_eq!(
        s.release(&item.id, &Access { persona: "work", recipient: &mail() }, None).unwrap().1.as_ref(),
        b"v"
    );
}

/// backup.md §15.13 (B4d-M1): the header a backup disk carries has no root
/// wrap, so the copy opens with the recovery key alone, and then holds the
/// same items under the new passcode's root.
#[test]
fn a_backup_header_opens_only_with_the_recovery_key() {
    let d = tempfile::tempdir().unwrap();
    let old = d.path().join("old");
    let rec = root(9);
    let mut s = Store::create_with_options(&old, "alice", &root(1), Some(&rec), true, Some([0x44; 32])).unwrap();
    let m = add(&mut s, &mail(), Class::WhileUnlocked, b"kept");
    let hdr = s.backup_header().unwrap();
    assert_ne!(hdr, std::fs::read(old.join("header")).unwrap());
    drop(s);
    let new = d.path().join("new");
    std::fs::create_dir_all(new.join("groups")).unwrap();
    std::fs::write(new.join("header"), &hdr).unwrap();
    for e in std::fs::read_dir(old.join("groups")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), new.join("groups").join(e.file_name())).unwrap();
    }
    let mut s = Store::open(&new, "alice").unwrap();
    assert!(!s.is_tpm_enrolled(), "not this machine's TPM's");
    assert!(s.unlock(&root(1)).is_err(), "the old passcode's root doesn't open it");
    assert!(s.recover_root_with_personas(&root(2), &root(3), false, None, &std::collections::HashMap::new()).is_err());
    s.recover_root_with_personas(&rec, &root(3), false, None, &std::collections::HashMap::new()).unwrap();
    assert_eq!(s.release(&m.id, &who(&mail()), None).unwrap().1.as_ref(), b"kept");
    drop(s);
    let mut s = Store::open(&new, "alice").unwrap();
    s.unlock(&root(3)).unwrap();
    assert_eq!(s.recovery_pubkey(), Some([0x44; 32]));
    // A store without a recovery wrap has no backup header.
    let plain = Store::create(&d.path().join("plain"), "bob", &root(1)).unwrap();
    assert!(plain.backup_header().is_err());
}
