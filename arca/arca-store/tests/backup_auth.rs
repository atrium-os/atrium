//! The backup authentication key in the store header (backup.md §15.4).

use std::fs;

use arca_store::*;

fn root(b: u8) -> RootKey {
    RootKey::from_bytes(&[b; 32]).unwrap()
}

#[test]
fn the_backup_key_is_kept_sealed_and_survives_lock_and_reopen() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("alice");
    let mut s = Store::create_with_options(&dir, "alice", &root(1), Some(&root(9)), false, None).unwrap();
    assert!(!s.has_backup_auth());
    assert!(s.backup_auth().unwrap().is_none());
    let before = fs::read(dir.join("header")).unwrap();
    assert_eq!(&before[..8], b"ARCAHDR3", "a store without the key keeps the old header");

    s.set_backup_auth(&[0x5a; 32]).unwrap();
    let hdr = fs::read(dir.join("header")).unwrap();
    assert_eq!(&hdr[..8], b"ARCAHDR4");
    assert!(!hdr.windows(32).any(|w| w == [0x5a; 32]), "never in the clear");
    // The same key again is a no-op; another is refused.
    s.set_backup_auth(&[0x5a; 32]).unwrap();
    assert!(matches!(s.set_backup_auth(&[0x5b; 32]), Err(Error::Exists)));
    assert!(matches!(s.set_backup_auth(&[0x5a; 31]), Err(Error::BadInput(_))));

    // Locked, it stays available (after first unlock), as backups run then.
    s.lock();
    assert_eq!(s.backup_auth().unwrap().unwrap().as_ref(), &[0x5a; 32]);

    // Reopened: sealed until the first unlock, then the same key.
    drop(s);
    let mut s = Store::open(&dir, "alice").unwrap();
    assert!(s.has_backup_auth());
    assert!(matches!(s.backup_auth(), Err(Error::Locked)));
    s.unlock(&root(1)).unwrap();
    assert_eq!(s.backup_auth().unwrap().unwrap().as_ref(), &[0x5a; 32]);
    assert!(s.verify_recovery(&root(9)).is_ok(), "the v3 fields still read");
}

#[test]
fn a_tampered_backup_key_does_not_open() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("alice");
    let mut s = Store::create_with_options(&dir, "alice", &root(1), Some(&root(9)), false, None).unwrap();
    s.set_backup_auth(&[0x5a; 32]).unwrap();
    drop(s);
    let mut hdr = fs::read(dir.join("header")).unwrap();
    let n = hdr.len();
    hdr[n - 1] ^= 1; // the sealed key is the last field
    fs::write(dir.join("header"), &hdr).unwrap();
    let mut s = Store::open(&dir, "alice").unwrap();
    s.unlock(&root(1)).unwrap();
    assert!(matches!(s.backup_auth(), Err(Error::Unsealed)));
}
