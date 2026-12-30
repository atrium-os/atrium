//! Vestibulum's unlock path end to end over the socket: first login makes
//! the store, a wrong passcode unlocks nothing, sign-out locks.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use arca_store::KdfParams;
use arcad::client::{ClientError, Unlocked, VestibulumLink};
use arcad::label::Resolver;
use arcad::proto::status;
use arcad::server::State;

#[test]
fn login_unlocks_and_logout_locks() {
    let d = tempfile::tempdir().unwrap();
    // SAFETY: getuid has no preconditions and cannot fail.
    let me = unsafe { libc::getuid() };
    let resolver = Resolver {
        registry: d.path().join("registry"),
        vestibulum_uid: Some(me),
        ui_uid: None,
        allow_unsigned: false,
        courier_registry: None, web_broker: None, share_registry: None, file_manager: None, services: vec![], passwords: None
    };
    std::fs::write(&resolver.registry, "").unwrap();
    let mut st = State::new(d.path().join("db")).unwrap();
    st.kdf_default = KdfParams::TEST;
    let state = Arc::new(Mutex::new(st));
    let sock = d.path().join("arcad.sock");
    let l = UnixListener::bind(&sock).unwrap();
    let s2 = state.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (uid, _) = portcullis_peer::uid_gid(c.as_raw_fd()).unwrap();
            let label = resolver.resolve(uid);
            let s = s2.clone();
            std::thread::spawn(move || arcad::serve_conn(c, &label, &s));
        }
    });

    let v = VestibulumLink::new(&sock);
    assert_eq!(v.state("alice").unwrap(), 0);
    assert_eq!(v.unlock("alice", b"correct horse").unwrap(), Unlocked::Created);
    assert_eq!(v.state("alice").unwrap(), 3);
    v.lock("alice").unwrap();
    assert_eq!(v.state("alice").unwrap(), 2);
    assert!(matches!(v.unlock("alice", b"wrong horse"), Err(ClientError::Refused(status::WRONG_ROOT))));
    assert_eq!(v.state("alice").unwrap(), 2);
    assert_eq!(v.unlock("alice", b"correct horse").unwrap(), Unlocked::Existing);
    assert_eq!(v.state("alice").unwrap(), 3);
    // A check of the passcode changes nothing: not a locked store, and not a
    // name that has none.
    v.lock("alice").unwrap();
    assert_eq!(v.verify("alice", b"correct horse").unwrap(), Some(true));
    assert_eq!(v.verify("alice", b"wrong horse").unwrap(), Some(false));
    assert_eq!(v.state("alice").unwrap(), 2);
    assert_eq!(v.verify("nobody", b"correct horse").unwrap(), None);
    // What turns a passcode into a key is the same at every ask, kept for
    // nobody without a store, and it outlasts a restart before the store is made.
    let kdf = |who: &str| v.kdf_params(who).unwrap().0;
    let before = kdf("nobody");
    assert_eq!(kdf("nobody"), before);
    assert_ne!(kdf("nobodyelse"), before);
    assert!(!d.path().join("db/users/nobody").exists());
    // Nor after a restart, when the store is only on disk.
    let mut fresh = State::new(d.path().join("db")).unwrap();
    fresh.kdf_default = KdfParams::TEST;
    *state.lock().unwrap() = fresh;
    assert_eq!(kdf("nobody"), before);
    assert_eq!(v.verify("alice", b"wrong horse").unwrap(), Some(false));
    assert_eq!(v.verify("alice", b"correct horse").unwrap(), Some(true));
    assert_eq!(v.state("alice").unwrap(), 0);
    // Five wrong ones, however they are asked, then not even the right one is
    // looked at, and a restart changes nothing. Bob is not held up by it.
    for i in 0..5 {
        if i % 2 == 0 {
            assert_eq!(v.verify("alice", b"wrong horse").unwrap(), Some(false));
        } else {
            assert!(matches!(v.unlock("alice", b"wrong horse"), Err(ClientError::Refused(status::WRONG_ROOT))));
        }
    }
    let shut = |r: Result<Option<bool>, ClientError>| match r {
        Err(ClientError::TooManyGuesses(left)) => (30..=60).contains(&left.as_secs()),
        _ => false,
    };
    assert!(shut(v.verify("alice", b"correct horse")));
    assert!(matches!(v.unlock("alice", b"correct horse"), Err(ClientError::TooManyGuesses(_))));
    let mut fresh = State::new(d.path().join("db")).unwrap();
    fresh.kdf_default = KdfParams::TEST;
    *state.lock().unwrap() = fresh;
    assert!(shut(v.verify("alice", b"correct horse")));
    assert_eq!(v.state("alice").unwrap(), 0);
    // The salt is per user: same passcode, separate store, separate key.
    assert_eq!(v.unlock("bob", b"correct horse").unwrap(), Unlocked::Created);
    let a = std::fs::read(d.path().join("db/users/alice/kdf")).unwrap();
    let b = std::fs::read(d.path().join("db/users/bob/kdf")).unwrap();
    assert_ne!(a[..16], b[..16]);
}

/// A damaged seed never turns into another one: the salt answered for a name
/// would change under a store being made with it.
#[test]
fn a_damaged_salt_seed_stops_new_stores_and_not_old_ones() {
    let d = tempfile::tempdir().unwrap();
    let kdf = |s: &mut State, who: &str| {
        let mut b = arca_store::codec::Writer::new();
        b.str(who);
        s.handle(&arcad::label::Label::Vestibulum, arcad::proto::op::V_KDF, &b.buf).status
    };
    let create = |s: &mut State, who: &str| {
        let mut b = arca_store::codec::Writer::new();
        b.str(who);
        b.raw(&[1; 32]);
        s.handle(&arcad::label::Label::Vestibulum, arcad::proto::op::V_CREATE, &b.buf).status
    };
    let mut s = State::new(d.path().into()).unwrap();
    assert_eq!(create(&mut s, "alice"), status::OK);
    std::fs::write(d.path().join("salt-seed"), b"short").unwrap();
    let mut s = State::new(d.path().into()).unwrap();
    assert_eq!(kdf(&mut s, "alice"), status::OK);
    assert_ne!(kdf(&mut s, "bob"), status::OK);
    assert_ne!(create(&mut s, "bob"), status::OK);
    assert!(!d.path().join("users/bob").exists());
    assert_eq!(std::fs::read(d.path().join("salt-seed")).unwrap(), b"short");
}
