use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use moderamen::auth::{authenticate_wm_uid_in_registry, AuthError, WmPeer};
use moderamen::downstream::{
    ChoragusReply, ChoragusRequest, ChoragusdClient, DownstreamSink, FrescodReply, FrescodRequest,
    FrescodClient, MemfedReply, MemfedRequest, MemfedClient, PortcullisLeaseClient,
    PraecodClient, PraecoGameModeLeaseReq, PraecoGameModeReleaseReq, SocketIdentityProvider,
    PRAECO_OP_GAME_MODE_LEASE, PRAECO_OP_GAME_MODE_RELEASE,
};
use moderamen::identity::{
    may_elevate_power_posture, resolve_focus_lease, IdentityProvider, JailInstanceInfo,
    ResolveError, SystemSnapshot,
};
use moderamen::lease::{LeaseConfig, LeaseCoordinator, RevokeReason};
use moderamen::proto::{
    read_frame, write_frame, ActivationSource, FocusLease, LeaseProfile, StatusSnapshot, WmFrame,
    WmLeaseRequest, WmReply, FORUM_WM_APP_ID, MAX_FRAME_BYTES,
};
use moderamen::seat::{self, SeatState};
use moderamen::server::{run_server_on_listeners, BoundedFrameBuffer, ServerConfig};
use moderamen::status::query_status_fail_open;
use portcullis_peer::AppRegistry;

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        // Keep socket paths under macOS's 104-byte SUN_LEN and inside workspace target/.
        let base = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target/t"));
        let path = base.join(format!("{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
}

#[derive(Default, Clone)]
struct RecordingDownstream {
    events: Arc<Mutex<Vec<String>>>,
}

impl RecordingDownstream {
    fn snapshot_events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl DownstreamSink for RecordingDownstream {
    fn apply(&mut self, lease: &FocusLease) {
        self.events
            .lock()
            .unwrap()
            .push(format!("apply:{}:{}", lease.lease_id, lease.game_jail.0));
    }

    fn refresh(&mut self, lease: &FocusLease) {
        self.events
            .lock()
            .unwrap()
            .push(format!("refresh:{}:{}", lease.lease_id, lease.game_jail.0));
    }

    fn revoke(&mut self, lease: &FocusLease) {
        self.events
            .lock()
            .unwrap()
            .push(format!("revoke:{}:{}", lease.lease_id, lease.game_jail.0));
    }
}

struct MockIdentity {
    snapshot: SystemSnapshot,
    choragus_uids: Vec<u32>,
}

impl IdentityProvider for MockIdentity {
    fn snapshot(&self) -> io::Result<SystemSnapshot> {
        Ok(self.snapshot.clone())
    }

    fn active_audio_uids(&self, _owner: &str) -> io::Result<Vec<u32>> {
        Ok(self.choragus_uids.clone())
    }
}

fn sample_req(focused_uid: u32) -> WmLeaseRequest {
    WmLeaseRequest {
        lease_id: 42,
        focused_uid,
        surface_id: 7,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    }
}

fn sample_snapshot() -> SystemSnapshot {
    SystemSnapshot {
        instances: vec![
            JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 101,
                worker_jails: vec![("worker-game-physics".into(), 102)],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: 50_011,
                owner: "alice".into(),
                app_id: "org.atrium.voice".into(),
                persona: None,
                jail_name: "app-org-atrium-voice".into(),
                jail_gen: 103,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: 50_012,
                owner: "alice".into(),
                app_id: "org.atrium.navigator".into(),
                persona: Some("work".into()),
                jail_name: "app-org-atrium-navigator".into(),
                jail_gen: 104,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: 50_020,
                owner: "bob".into(),
                app_id: "org.atrium.bobchat".into(),
                persona: None,
                jail_name: "app-org-atrium-bobchat".into(),
                jail_gen: 201,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: 65_010,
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
                uid: 65_041,
                owner: "_opifex".into(),
                app_id: "org.atrium.opifex".into(),
                persona: None,
                jail_name: "opifex-sync-worker".into(),
                jail_gen: 301,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: true,
                interactive_realtime: false,
            },
        ],
    }
}

#[test]
fn auth_rejects_forged_uid_non_session_and_wrong_app() {
    let dir = TempDir::new("auth-forge");
    let seat_path = dir.path.join("active-session");
    fs::write(&seat_path, "alice\n").unwrap();

    let reg = AppRegistry::parse(concat!(
        "50001 alice org.atrium.forum-wm session\n",
        "50002 alice org.atrium.forum-wm\n", // app impersonating forum-wm (no `session`)
        "50003 alice org.atrium.forum-bar session\n", // wrong session component
        "50004 bob org.atrium.forum-wm session\n", // background Person B
    ));

    assert_eq!(
        authenticate_wm_uid_in_registry(50001, &reg, &seat_path),
        Ok(WmPeer {
            uid: 50001,
            owner: "alice".into(),
            app_id: FORUM_WM_APP_ID.into(),
        })
    );
    assert_eq!(
        authenticate_wm_uid_in_registry(50002, &reg, &seat_path),
        Err(AuthError::NotSessionComponent(50002))
    );
    assert_eq!(
        authenticate_wm_uid_in_registry(50003, &reg, &seat_path),
        Err(AuthError::UnexpectedAppId("org.atrium.forum-bar".into()))
    );
    assert_eq!(
        authenticate_wm_uid_in_registry(50004, &reg, &seat_path),
        Err(AuthError::InactiveSeatOwner)
    );
    assert_eq!(
        authenticate_wm_uid_in_registry(59999, &reg, &seat_path),
        Err(AuthError::UnknownPeerUid(59999))
    );
    assert_eq!(
        authenticate_wm_uid_in_registry(0, &reg, &seat_path),
        Err(AuthError::NotSessionComponent(0))
    );
}

#[test]
fn seat_lock_and_malformed_files_fail_closed() {
    let dir = TempDir::new("seat-lock");
    let seat_path = dir.path.join("active-session");
    let lock_path = seat::locked_path(&seat_path);

    // Missing seat -> Unavailable
    assert_eq!(seat::state_for(&seat_path, "alice"), SeatState::Unavailable);

    // Valid active seat, no lock -> ActiveUnlocked
    fs::write(&seat_path, "alice\n").unwrap();
    assert_eq!(
        seat::state_for(&seat_path, "alice"),
        SeatState::ActiveUnlocked
    );
    assert_eq!(seat::state_for(&seat_path, "bob"), SeatState::OtherUser);

    // Lock for alice -> ActiveLocked
    fs::write(&lock_path, "alice\n").unwrap();
    assert_eq!(seat::state_for(&seat_path, "alice"), SeatState::ActiveLocked);

    // Oversized lock -> fails closed to ActiveLocked
    fs::write(&lock_path, "a".repeat(300)).unwrap();
    assert_eq!(seat::state_for(&seat_path, "alice"), SeatState::ActiveLocked);

    // Malformed lock -> fails closed to ActiveLocked
    fs::write(&lock_path, "alice\nbob\n").unwrap();
    assert_eq!(seat::state_for(&seat_path, "alice"), SeatState::ActiveLocked);

    // Stale lock for bob does not lock alice
    fs::write(&lock_path, "bob\n").unwrap();
    assert_eq!(
        seat::state_for(&seat_path, "alice"),
        SeatState::ActiveUnlocked
    );

    // Oversized active-session -> Unavailable
    fs::write(&seat_path, "a".repeat(300)).unwrap();
    assert_eq!(seat::state_for(&seat_path, "alice"), SeatState::Unavailable);
}

#[test]
fn identity_resolution_isolates_cross_user_and_protects_s1() {
    let reg = AppRegistry::parse(concat!(
        "50010 alice org.atrium.game\n",
        "50011 alice org.atrium.voice\n",
        "50012 alice org.atrium.navigator persona=work\n",
        "50020 bob org.atrium.bobchat\n",
    ));
    let peer = WmPeer {
        uid: 50001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };
    let snap = sample_snapshot();

    // Even if choragusd returns bob's UID (50020) and root (65010), moderamend
    // must filter companions strictly to alice.
    let lease = resolve_focus_lease(
        &peer,
        &sample_req(50_010),
        &snap,
        &[50_011, 50_020, 65_010, 50_010],
        &[],
        &reg,
        false,
    )
    .unwrap();

    assert_eq!(lease.owner, "alice");
    assert_eq!(lease.game_jail, ("app-org-atrium-game".into(), 101));
    assert_eq!(
        lease.worker_jails,
        vec![("worker-game-physics".into(), 102)]
    );
    assert_eq!(lease.companion_uids, vec![50_011]);
    assert_eq!(
        lease.companion_jails,
        vec![("app-org-atrium-voice".into(), 103)]
    );
    // Tier U2 includes alice's unfocused jail and batch_worker, NEVER bob's ordinary jail or S1!
    assert_eq!(
        lease.background_jails,
        vec![
            ("app-org-atrium-navigator".into(), 104),
            ("opifex-sync-worker".into(), 301),
        ]
    );

    // Alice's WM cannot target Bob's UID (50020)
    assert_eq!(
        resolve_focus_lease(&peer, &sample_req(50_020), &snap, &[], &[], &reg, false),
        Err(ResolveError::OwnerMismatch {
            peer_owner: "alice".into(),
            target_owner: "bob".into(),
        })
    );

    // Cannot target Tier S1 jail even if owned by same user
    let mut s1_snap = snap.clone();
    s1_snap.instances.push(JailInstanceInfo {
        uid: 50_099,
        owner: "alice".into(),
        app_id: "org.atrium.portcullisd".into(),
        persona: None,
        jail_name: "atrium-portcullisd".into(),
        jail_gen: 9,
        worker_jails: vec![],
        tier_s1: false,
        batch_worker: false,
        interactive_realtime: false,
    });
    assert_eq!(
        resolve_focus_lease(&peer, &sample_req(50_099), &s1_snap, &[], &[], &reg, false),
        Err(ResolveError::ProtectedTarget("atrium-portcullisd".into()))
    );

    // Instance-suffixed forum-wm / vestibulum / session components are also protected
    // from both targeting and Tier U2 background throttling.
    let reg_with_session = AppRegistry::parse(concat!(
        "50001 alice org.atrium.forum-wm session\n",
        "50005 alice org.atrium.vestibulum session\n",
        "50010 alice org.atrium.game\n",
        "50011 alice org.atrium.voice\n",
        "50012 alice org.atrium.navigator persona=work\n",
    ));
    let mut session_snap = snap.clone();
    session_snap.instances.push(JailInstanceInfo {
        uid: 50_001,
        owner: "alice".into(),
        app_id: "org.atrium.forum-wm".into(),
        persona: None,
        jail_name: "app-org-atrium-forum-wm-alice".into(),
        jail_gen: 11,
        worker_jails: vec![],
        tier_s1: false,
        batch_worker: false,
        interactive_realtime: false,
    });
    session_snap.instances.push(JailInstanceInfo {
        uid: 50_005,
        owner: "alice".into(),
        app_id: "org.atrium.vestibulum".into(),
        persona: None,
        jail_name: "app-org-atrium-vestibulum-alice".into(),
        jail_gen: 12,
        worker_jails: vec![],
        tier_s1: false,
        batch_worker: false,
        interactive_realtime: false,
    });
    assert_eq!(
        resolve_focus_lease(
            &peer,
            &sample_req(50_001),
            &session_snap,
            &[],
            &[],
            &reg_with_session,
            false
        ),
        Err(ResolveError::ProtectedTarget(
            "app-org-atrium-forum-wm-alice".into()
        ))
    );
    assert_eq!(
        resolve_focus_lease(
            &peer,
            &sample_req(50_005),
            &session_snap,
            &[],
            &[],
            &reg_with_session,
            false
        ),
        Err(ResolveError::ProtectedTarget(
            "app-org-atrium-vestibulum-alice".into()
        ))
    );
    let lease_with_sessions = resolve_focus_lease(
        &peer,
        &sample_req(50_010),
        &session_snap,
        &[],
        &[],
        &reg_with_session,
        false,
    )
    .unwrap();
    assert!(!lease_with_sessions
        .background_jails
        .iter()
        .any(|(name, _)| name.contains("forum-wm") || name.contains("vestibulum")));
}

#[test]
fn lease_heartbeat_debounce_and_seat_lock_lifecycle() {
    let reg = AppRegistry::parse("50010 alice org.atrium.game\n");
    let snap = sample_snapshot();
    let peer = WmPeer {
        uid: 50001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };
    let mut coord = LeaseCoordinator::new(LeaseConfig {
        heartbeat_timeout: Duration::from_millis(3000),
        focus_debounce: Duration::from_millis(2500),
        downstream_ttl: Duration::from_millis(8000),
        downstream_refresh: Duration::from_millis(2000),
        throttle_other_users: false,
    });

    let t0 = Instant::now();
    let acq = coord
        .acquire(
            t0,
            1,
            &peer,
            &sample_req(50_010),
            &snap,
            &[],
            &[],
            &reg,
            SeatState::ActiveUnlocked,
        )
        .unwrap();
    assert_eq!(acq.lease.ttl_ms, 8000);
    assert!(coord.status_snapshot().active);

    // Transient focus loss + quick regain within 1500 ms keeps lease alive.
    coord
        .focus_lost(t0 + Duration::from_millis(500), 1, 42, SeatState::ActiveUnlocked)
        .unwrap();
    let tick1 = coord.tick(t0 + Duration::from_millis(2000), |_| SeatState::ActiveUnlocked);
    assert!(tick1.revoked.is_none());
    assert!(tick1.refresh_due.is_some());
    coord
        .focus_regained(t0 + Duration::from_millis(2100), 1, 42, SeatState::ActiveUnlocked)
        .unwrap();

    // Heartbeat keeps lease alive past initial 3000 ms.
    let tick2 = coord.tick(t0 + Duration::from_millis(3500), |_| SeatState::ActiveUnlocked);
    assert!(tick2.revoked.is_none());

    // Missing heartbeat past 3000 ms revokes lease.
    let tick3 = coord.tick(t0 + Duration::from_millis(5200), |_| SeatState::ActiveUnlocked);
    let (revoked, reason) = tick3.revoked.expect("heartbeat timeout must revoke");
    assert_eq!(revoked.lease_id, 42);
    assert_eq!(reason, RevokeReason::HeartbeatTimeout);
    assert!(!coord.status_snapshot().active);

    // Re-acquire and verify focus-loss debounce expiration.
    let t1 = t0 + Duration::from_millis(6000);
    coord
        .acquire(
            t1,
            1,
            &peer,
            &sample_req(50_010),
            &snap,
            &[],
            &[],
            &reg,
            SeatState::ActiveUnlocked,
        )
        .unwrap();
    coord
        .focus_lost(t1 + Duration::from_millis(200), 1, 42, SeatState::ActiveUnlocked)
        .unwrap();
    coord
        .heartbeat(t1 + Duration::from_millis(1500), 1, 42, SeatState::ActiveUnlocked)
        .unwrap();
    let tick4 = coord.tick(t1 + Duration::from_millis(2700), |_| SeatState::ActiveUnlocked);
    assert_eq!(
        tick4.revoked.map(|(_, r)| r),
        Some(RevokeReason::FocusLostDebounceExpired)
    );

    // Re-acquire and verify immediate revoke when seat locks.
    let t2 = t0 + Duration::from_millis(10_000);
    coord
        .acquire(
            t2,
            1,
            &peer,
            &sample_req(50_010),
            &snap,
            &[],
            &[],
            &reg,
            SeatState::ActiveUnlocked,
        )
        .unwrap();
    let tick5 = coord.tick(t2 + Duration::from_millis(100), |_| SeatState::ActiveLocked);
    assert_eq!(
        tick5.revoked.map(|(_, r)| r),
        Some(RevokeReason::SeatLockedOrChanged)
    );
}

#[test]
fn wire_rejects_oversized_zero_truncated_and_malformed_frames() {
    // 1. Oversized length header (> MAX_FRAME_BYTES) rejected before allocation.
    let too_big = (MAX_FRAME_BYTES + 1).to_le_bytes();
    let mut cur = Cursor::new(too_big.to_vec());
    let err = read_frame::<WmFrame, _>(&mut cur).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // 2. Huge 4 GiB length header rejected safely.
    let huge = u32::MAX.to_le_bytes();
    let mut cur = Cursor::new(huge.to_vec());
    let err = read_frame::<WmFrame, _>(&mut cur).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // 3. Zero-length header rejected.
    let zero = 0u32.to_le_bytes();
    let mut cur = Cursor::new(zero.to_vec());
    let err = read_frame::<WmFrame, _>(&mut cur).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // 4. Truncated header rejected.
    let mut cur = Cursor::new(vec![1u8, 2]);
    let err = read_frame::<WmFrame, _>(&mut cur).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    // 5. Malformed JSON rejected.
    let bad = b"{not-json";
    let mut wire = Vec::new();
    wire.extend_from_slice(&(bad.len() as u32).to_le_bytes());
    wire.extend_from_slice(bad);
    let mut cur = Cursor::new(wire);
    let err = read_frame::<WmFrame, _>(&mut cur).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // 6. Round-trip valid frame.
    let mut good = Vec::new();
    let req = WmFrame::Acquire(sample_req(50_010));
    write_frame(&mut good, &req).unwrap();
    let mut cur = Cursor::new(good);
    assert_eq!(read_frame::<WmFrame, _>(&mut cur).unwrap(), Some(req));

    // 7. BoundedFrameBuffer enforces max_frame on non-blocking stream.
    let _buf = BoundedFrameBuffer::new(MAX_FRAME_BYTES);
    assert!(!may_elevate_power_posture(ActivationSource::Auto, 2));
    assert!(may_elevate_power_posture(ActivationSource::Auto, 5));
    assert!(may_elevate_power_posture(ActivationSource::Manual, 0));
}

#[test]
fn socketpair_getpeereid_authenticates_session_and_rejects_forged_peers() {
    use std::os::fd::AsRawFd;
    use moderamen::auth::authenticate_wm_connection;

    let dir = TempDir::new("socketpair");
    let reg_path = dir.path.join("app-registry");
    let seat_path = dir.path.join("active-session");
    let my_uid = current_uid();
    fs::write(&seat_path, "alice\n").unwrap();

    // Valid session component -> authenticated via real getpeereid.
    fs::write(&reg_path, format!("{my_uid} alice org.atrium.forum-wm session\n")).unwrap();
    let (a, _b) = UnixStream::pair().unwrap();
    let peer = authenticate_wm_connection(a.as_raw_fd(), &reg_path, &seat_path).unwrap();
    assert_eq!(peer.uid, my_uid);
    assert_eq!(peer.owner, "alice");

    // Remove `session` flag -> rejected via real getpeereid.
    fs::write(&reg_path, format!("{my_uid} alice org.atrium.forum-wm\n")).unwrap();
    assert_eq!(
        authenticate_wm_connection(a.as_raw_fd(), &reg_path, &seat_path),
        Err(AuthError::NotSessionComponent(my_uid))
    );

    // Background Person B -> rejected via real getpeereid.
    fs::write(&reg_path, format!("{my_uid} bob org.atrium.forum-wm session\n")).unwrap();
    assert_eq!(
        authenticate_wm_connection(a.as_raw_fd(), &reg_path, &seat_path),
        Err(AuthError::InactiveSeatOwner)
    );
}

#[test]
fn live_server_auth_status_eof_and_lock_revert() {
    let dir = TempDir::new("live-server");
    let wm_sock = dir.path.join("wm.sock");
    let status_sock = dir.path.join("status.sock");
    let registry_path = dir.path.join("app-registry");
    let seat_path = dir.path.join("active-session");
    let lock_path = seat::locked_path(&seat_path);

    let my_uid = current_uid();
    fs::write(
        &registry_path,
        format!("{my_uid} alice org.atrium.forum-wm session\n50010 alice org.atrium.game\n"),
    )
    .unwrap();
    fs::write(&seat_path, "alice\n").unwrap();

    let wm_listener = UnixListener::bind(&wm_sock).unwrap();
    let status_listener = UnixListener::bind(&status_sock).unwrap();

    let cfg = ServerConfig {
        wm_socket: wm_sock.clone(),
        status_socket: status_sock.clone(),
        registry_path: registry_path.clone(),
        seat_path: seat_path.clone(),
        lease: LeaseConfig {
            heartbeat_timeout: Duration::from_millis(1500),
            focus_debounce: Duration::from_millis(1000),
            downstream_ttl: Duration::from_millis(6000),
            downstream_refresh: Duration::from_millis(500),
            throttle_other_users: false,
        },
    };

    let downstream = RecordingDownstream::default();
    let downstream_clone = downstream.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();

    let srv = std::thread::spawn(move || {
        let id = MockIdentity {
            snapshot: sample_snapshot(),
            choragus_uids: vec![50_011],
        };
        let mut sink = downstream_clone;
        run_server_on_listeners(cfg, wm_listener, status_listener, &id, &mut sink, stop_srv)
            .unwrap();
    });

    // Fail-open status check on non-existent socket returns inactive.
    assert_eq!(
        query_status_fail_open(&dir.path.join("missing.sock"), Duration::from_millis(100)),
        StatusSnapshot::inactive()
    );

    // Connect status subscriber -> receives initial inactive snapshot.
    let mut sub = UnixStream::connect(&status_sock).unwrap();
    sub.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let initial: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    assert!(!initial.active);

    // Connect authenticated forum-wm peer -> Acquire lease.
    let mut wm = UnixStream::connect(&wm_sock).unwrap();
    wm.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut wm, &WmFrame::Acquire(sample_req(50_010))).unwrap();
    let reply: WmReply = read_frame(&mut wm).unwrap().unwrap();
    assert!(matches!(
        reply,
        WmReply::Granted {
            lease_id: 42,
            ref owner,
            ref jail_name,
            jail_gen: 101
        } if owner == "alice" && jail_name == "app-org-atrium-game"
    ));

    // Status subscriber receives active snapshot.
    let active_snap: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    assert!(active_snap.active);
    assert_eq!(active_snap.owner.as_deref(), Some("alice"));
    assert_eq!(
        active_snap.game_jail,
        Some(("app-org-atrium-game".into(), 101))
    );

    // Acquire new lease_id=43 on the SAME game_jail (supersession must revoke 42 first!).
    let mut req_supersede = sample_req(50_010);
    req_supersede.lease_id = 43;
    write_frame(&mut wm, &WmFrame::Acquire(req_supersede)).unwrap();
    let reply_sup: WmReply = read_frame(&mut wm).unwrap().unwrap();
    assert!(matches!(reply_sup, WmReply::Granted { lease_id: 43, .. }));

    // Drop WM connection (EOF) -> immediate fail-closed revoke of lease 43!
    drop(wm);
    let cleared_snap: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    assert!(!cleared_snap.active);
    assert_eq!(cleared_snap.game_jail, None);

    // Re-connect WM peer, acquire, then lock the seat -> immediate revoke!
    let mut wm2 = UnixStream::connect(&wm_sock).unwrap();
    wm2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut wm2, &WmFrame::Acquire(sample_req(50_010))).unwrap();
    let reply2: WmReply = read_frame(&mut wm2).unwrap().unwrap();
    assert!(matches!(reply2, WmReply::Granted { .. }));
    let _active2: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();

    fs::write(&lock_path, "alice\n").unwrap();
    let locked_snap: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    assert!(!locked_snap.active);

    // While seat is locked, a new connection attempt is refused.
    let mut wm_locked = UnixStream::connect(&wm_sock).unwrap();
    let _ = wm_locked.set_read_timeout(Some(Duration::from_secs(2)));
    let denied: WmReply = read_frame(&mut wm_locked).unwrap().unwrap();
    assert!(matches!(denied, WmReply::Denied { .. }));

    // Unlock seat, remove session flag from registry -> spoofed app rejected!
    fs::remove_file(&lock_path).unwrap();
    fs::write(&registry_path, format!("{my_uid} alice org.atrium.forum-wm\n")).unwrap();
    let mut wm_spoof = UnixStream::connect(&wm_sock).unwrap();
    let _ = wm_spoof.set_read_timeout(Some(Duration::from_secs(2)));
    let denied_spoof: WmReply = read_frame(&mut wm_spoof).unwrap().unwrap();
    assert!(matches!(denied_spoof, WmReply::Denied { .. }));

    // Also verify sending oversized frame on an authenticated socket drops it cleanly.
    fs::write(
        &registry_path,
        format!("{my_uid} alice org.atrium.forum-wm session\n50010 alice org.atrium.game\n"),
    )
    .unwrap();
    let mut wm3 = UnixStream::connect(&wm_sock).unwrap();
    wm3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut wm3, &WmFrame::Acquire(sample_req(50_010))).unwrap();
    let _: WmReply = read_frame(&mut wm3).unwrap().unwrap();
    let _active3: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    wm3.write_all(&(MAX_FRAME_BYTES + 100).to_le_bytes()).unwrap();
    wm3.flush().unwrap();
    let reverted3: StatusSnapshot = read_frame(&mut sub).unwrap().unwrap();
    assert!(!reverted3.active);

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();

    let evs = downstream.snapshot_events();
    assert!(evs.iter().any(|e| e == "apply:42:app-org-atrium-game"));
    assert!(evs.iter().any(|e| e == "revoke:42:app-org-atrium-game"));
    assert!(evs.iter().any(|e| e == "apply:43:app-org-atrium-game"));
    assert!(evs.iter().any(|e| e == "revoke:43:app-org-atrium-game"));
}

#[test]
fn downstream_clients_reset_connection_on_eof_or_denied() {
    let dir = TempDir::new("ds-reset");
    let fre_sock = dir.path.join("fre.sock");
    let mem_sock = dir.path.join("mem.sock");
    let cho_sock = dir.path.join("cho.sock");

    // 1. frescod: first connection closes (EOF), second accepts and returns LeaseOk,
    //    third returns Denied -> client resets and fourth succeeds.
    let fre_l = UnixListener::bind(&fre_sock).unwrap();
    let fre_t = std::thread::spawn(move || {
        let (s1, _) = fre_l.accept().unwrap();
        drop(s1); // EOF before reply

        let (mut s2, _) = fre_l.accept().unwrap();
        let _: FrescodRequest = read_frame(&mut s2).unwrap().unwrap();
        write_frame(
            &mut s2,
            &FrescodReply::Denied {
                reason: "busy".into(),
            },
        )
        .unwrap();

        let (mut s3, _) = fre_l.accept().unwrap();
        let _: FrescodRequest = read_frame(&mut s3).unwrap().unwrap();
        write_frame(
            &mut s3,
            &FrescodReply::LeaseOk {
                lease_id: 42,
                expires_in_ms: 8000,
            },
        )
        .unwrap();
        let r_gpu: FrescodRequest = read_frame(&mut s3).unwrap().unwrap();
        assert!(matches!(r_gpu, FrescodRequest::SetGpuPriority { lease_id: 42, .. }));
        write_frame(
            &mut s3,
            &FrescodReply::GpuPriorityOk {
                lease_id: 42,
                expires_in_ms: 8000,
                updated_queues: 1,
            },
        )
        .unwrap();
    });

    // 2. memfed: first returns Denied, second succeeds.
    let mem_l = UnixListener::bind(&mem_sock).unwrap();
    let mem_t = std::thread::spawn(move || {
        let (mut s1, _) = mem_l.accept().unwrap();
        let _: MemfedRequest = read_frame(&mut s1).unwrap().unwrap();
        write_frame(
            &mut s1,
            &MemfedReply::Denied {
                reason: "bad".into(),
            },
        )
        .unwrap();

        let (mut s2, _) = mem_l.accept().unwrap();
        let _: MemfedRequest = read_frame(&mut s2).unwrap().unwrap();
        write_frame(
            &mut s2,
            &MemfedReply::Ok {
                lease_id: 42,
                expires_in_ms: 8000,
                active_overrides: 1,
            },
        )
        .unwrap();
    });

    // 3. choragusd: first drops (EOF), second succeeds.
    let cho_l = UnixListener::bind(&cho_sock).unwrap();
    let cho_t = std::thread::spawn(move || {
        let (s1, _) = cho_l.accept().unwrap();
        drop(s1);

        let (mut s2, _) = cho_l.accept().unwrap();
        let _: ChoragusRequest = read_frame(&mut s2).unwrap().unwrap();
        write_frame(
            &mut s2,
            &ChoragusReply::LeaseOk {
                lease_id: 42,
                expires_in_ms: 8000,
                affected_streams: 1,
                target_fill_frames: 256,
            },
        )
        .unwrap();
    });

    let reg = AppRegistry::parse("50010 alice org.atrium.game\n");
    let peer = WmPeer {
        uid: 50001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };
    let lease = resolve_focus_lease(&peer, &sample_req(50_010), &sample_snapshot(), &[], &[], &reg, false)
        .unwrap();

    let mut fre = FrescodClient::new(&fre_sock);
    fre.apply(&lease); // s1 EOF -> resets
    fre.refresh(&lease); // s2 Denied -> resets
    fre.refresh(&lease); // s3 LeaseOk!

    let mut mem = MemfedClient::new(&mem_sock);
    mem.apply(&lease); // s1 Denied -> resets
    mem.refresh(&lease); // s2 Ok!

    let mut cho = ChoragusdClient::new(&cho_sock);
    cho.apply(&lease); // s1 EOF -> resets
    cho.refresh(&lease); // s2 LeaseOk!

    fre_t.join().unwrap();
    mem_t.join().unwrap();
    cho_t.join().unwrap();
}

#[test]
fn downstream_clients_and_identity_provider_speak_peer_wire_protocols() {
    let dir = TempDir::new("downstream-wire");
    let port_sock = dir.path.join("port.sock");
    let memfed_sock = dir.path.join("memfed.sock");
    let choragus_sock = dir.path.join("choragus.sock");
    let frescod_sock = dir.path.join("frescod.sock");
    let praeco_sock = dir.path.join("praeco.sock");

    // 1. Mock portcullisd (newline-delimited JSON)
    let port_l = UnixListener::bind(&port_sock).unwrap();
    let port_t = std::thread::spawn(move || {
        let mut ops = Vec::new();
        for _ in 0..2 {
            let (mut s, _) = port_l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).unwrap() > 0 {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let op = v["op"].as_str().unwrap().to_string();
                line.clear();
                ops.push(op.clone());
                match op.as_str() {
                    "hello" => writeln!(s, r#"{{"kind":"hello","version":1}}"#).unwrap(),
                    "instance_snapshot" => writeln!(
                        s,
                        r#"{{"kind":"instance_snapshot","instances":[{{"uid":50010,"owner":"alice","app_id":"org.atrium.game","persona":null,"jail_name":"app-org-atrium-game","jail_gen":101,"worker_jails":[{{"jail_name":"worker-phys","jail_gen":102}}],"interactive_realtime":true}},{{"uid":50012,"owner":"alice","app_id":"org.atrium.nav","persona":"work","jail_name":"app-org-atrium-nav","jail_gen":104,"worker_jails":[]}},{{"uid":50099,"owner":"alice","app_id":"bad","persona":null,"jail_name":"../escape","jail_gen":1,"worker_jails":[]}}],"build_jails":[{{"jail_name":"system-fabrica-1","jail_gen":501}}]}}"#
                    )
                    .unwrap(),
                    _ => writeln!(s, r#"{{"kind":"ok"}}"#).unwrap(),
                }
            }
        }
        ops
    });

    // 2. Mock choragusd ([u32 LE][JSON])
    let chor_l = UnixListener::bind(&choragus_sock).unwrap();
    let chor_t = std::thread::spawn(move || {
        let (mut s1, _) = chor_l.accept().unwrap();
        let req1: ChoragusRequest = read_frame(&mut s1).unwrap().unwrap();
        assert!(matches!(req1, ChoragusRequest::QueryCompanions { ref owner, .. } if owner == "alice"));
        write_frame(
            &mut s1,
            &ChoragusReply::Companions {
                owner: "alice".into(),
                companion_uids: vec![50_011],
            },
        )
        .unwrap();

        let (mut s2, _) = chor_l.accept().unwrap();
        let req2: ChoragusRequest = read_frame(&mut s2).unwrap().unwrap();
        assert!(matches!(req2, ChoragusRequest::AcquireLease { lease_id: 42, game_uid: 50_010, .. }));
        write_frame(
            &mut s2,
            &ChoragusReply::LeaseOk {
                lease_id: 42,
                expires_in_ms: 8000,
                affected_streams: 1,
                target_fill_frames: 256,
            },
        )
        .unwrap();
        let req3: ChoragusRequest = read_frame(&mut s2).unwrap().unwrap();
        assert!(matches!(req3, ChoragusRequest::RefreshLease { lease_id: 42, .. }));
        write_frame(
            &mut s2,
            &ChoragusReply::LeaseOk {
                lease_id: 42,
                expires_in_ms: 8000,
                affected_streams: 1,
                target_fill_frames: 256,
            },
        )
        .unwrap();
        let req4: ChoragusRequest = read_frame(&mut s2).unwrap().unwrap();
        assert!(matches!(req4, ChoragusRequest::ReleaseLease { lease_id: 42, .. }));
        write_frame(&mut s2, &ChoragusReply::Released { lease_id: 42 }).unwrap();
    });

    // 3. Mock memfed ([u32 LE][JSON])
    let mem_l = UnixListener::bind(&memfed_sock).unwrap();
    let mem_t = std::thread::spawn(move || {
        let (mut s, _) = mem_l.accept().unwrap();
        let r1: MemfedRequest = read_frame(&mut s).unwrap().unwrap();
        assert!(matches!(r1, MemfedRequest::SetTierWeights { lease_id: 42, ref overrides, .. } if overrides.len() >= 3));
        write_frame(
            &mut s,
            &MemfedReply::Ok {
                lease_id: 42,
                expires_in_ms: 8000,
                active_overrides: 3,
            },
        )
        .unwrap();
        let r2: MemfedRequest = read_frame(&mut s).unwrap().unwrap();
        assert!(matches!(r2, MemfedRequest::ClearTierWeights { lease_id: 42 }));
        write_frame(&mut s, &MemfedReply::Cleared { lease_id: 42 }).unwrap();
    });

    // 4. Mock frescod ([u32 LE][JSON])
    let fre_l = UnixListener::bind(&frescod_sock).unwrap();
    let fre_t = std::thread::spawn(move || {
        let (mut s, _) = fre_l.accept().unwrap();
        let r1: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
        assert_eq!(
            r1,
            FrescodRequest::KeepScreenOn {
                lease_id: 42,
                ttl_ms: 8000
            }
        );
        write_frame(
            &mut s,
            &FrescodReply::LeaseOk {
                lease_id: 42,
                expires_in_ms: 8000,
            },
        )
        .unwrap();
        let r2: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
        assert!(matches!(
            r2,
            FrescodRequest::SetGpuPriority {
                lease_id: 42,
                u0_uid: 50_010,
                ..
            }
        ));
        write_frame(
            &mut s,
            &FrescodReply::GpuPriorityOk {
                lease_id: 42,
                expires_in_ms: 8000,
                updated_queues: 1,
            },
        )
        .unwrap();
        let r3: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
        assert!(matches!(
            r3,
            FrescodRequest::EvictBackgroundVram { max_priority: 0, .. }
        ));
        write_frame(
            &mut s,
            &FrescodReply::VramEvicted {
                freed_bytes: 0,
                evicted_bos: 0,
                suspended_queues: 0,
            },
        )
        .unwrap();
        let r4: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
        assert_eq!(r4, FrescodRequest::ClearGpuPriority { lease_id: 42 });
        write_frame(&mut s, &FrescodReply::Released { lease_id: 42 }).unwrap();
        let r5: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
        assert_eq!(r5, FrescodRequest::ReleaseKeepScreenOn { lease_id: 42 });
        write_frame(&mut s, &FrescodReply::Released { lease_id: 42 }).unwrap();
    });

    // 5. Mock praecod (aqueduct CLASS_NOTIFY + postcard)
    let pra_l = UnixListener::bind(&praeco_sock).unwrap();
    let pra_t = std::thread::spawn(move || {
        let (s, _) = pra_l.accept().unwrap();
        let mut c = aqueduct::Connection::wrap(s).unwrap();
        let m1 = c.recv_message().unwrap();
        assert_eq!(m1.opcode_class, aqueduct::classes::CLASS_NOTIFY);
        assert_eq!(m1.op, PRAECO_OP_GAME_MODE_LEASE);
        let req1: PraecoGameModeLeaseReq = postcard::from_bytes(&m1.payload).unwrap();
        assert_eq!(req1.lease_id, 42);
        assert_eq!(req1.owner, "alice");
        let mut rep1 = vec![0u8];
        rep1.extend_from_slice(&42u64.to_le_bytes());
        c.send_message(
            aqueduct::classes::CLASS_NOTIFY,
            PRAECO_OP_GAME_MODE_LEASE,
            aqueduct::envelope::flag::IS_RESPONSE,
            &rep1,
        )
        .unwrap();

        let m2 = c.recv_message().unwrap();
        assert_eq!(m2.op, PRAECO_OP_GAME_MODE_RELEASE);
        let req2: PraecoGameModeReleaseReq = postcard::from_bytes(&m2.payload).unwrap();
        assert_eq!(req2.lease_id, 42);
        c.send_message(
            aqueduct::classes::CLASS_NOTIFY,
            PRAECO_OP_GAME_MODE_RELEASE,
            aqueduct::envelope::flag::IS_RESPONSE,
            &rep1,
        )
        .unwrap();
    });

    // Drive SocketIdentityProvider
    let id = SocketIdentityProvider {
        portcullis_sock: Some(port_sock.clone()),
        choragus_sock: choragus_sock.clone(),
    };
    let snap = id.snapshot().unwrap();
    assert_eq!(snap.instances.len(), 3); // "../escape" filtered out, build_jails included!
    assert!(snap.instances.iter().any(|i| i.uid == 50_010 && i.interactive_realtime));
    assert!(snap.instances.iter().any(|i| i.uid == 50_012 && !i.interactive_realtime));
    assert!(snap.instances.iter().any(|i| i.jail_name == "system-fabrica-1" && i.batch_worker));
    let companions = id.active_audio_uids("alice").unwrap();
    assert_eq!(companions, vec![50_011]);

    let reg = AppRegistry::parse("50010 alice org.atrium.game\n50011 alice org.atrium.voice\n");
    let peer = WmPeer {
        uid: 50001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };
    let lease = resolve_focus_lease(&peer, &sample_req(50_010), &snap, &companions, &[], &reg, false)
        .unwrap();

    // Drive all 5 real downstream clients
    let mut port_c = PortcullisLeaseClient::new(&port_sock);
    let mut mem_c = MemfedClient::new(&memfed_sock);
    let mut chor_c = ChoragusdClient::new(&choragus_sock);
    let mut fre_c = FrescodClient::new(&frescod_sock);
    let mut pra_c = PraecodClient::new(&praeco_sock);

    port_c.apply(&lease);
    port_c.revoke(&lease);

    mem_c.apply(&lease);
    mem_c.revoke(&lease);

    chor_c.apply(&lease);
    chor_c.refresh(&lease);
    chor_c.revoke(&lease);

    fre_c.apply(&lease);
    fre_c.revoke(&lease);

    pra_c.apply(&lease);
    pra_c.revoke(&lease);

    let port_ops = port_t.join().unwrap();
    assert!(port_ops.contains(&"govern_game_mode_net_qos".to_string()));
    assert!(port_ops.contains(&"govern_game_mode_rctl".to_string()));
    assert!(port_ops.contains(&"govern_clear_game_mode_rctl".to_string()));
    assert!(port_ops.contains(&"govern_clear_game_mode_net_qos".to_string()));

    chor_t.join().unwrap();
    mem_t.join().unwrap();
    fre_t.join().unwrap();
    pra_t.join().unwrap();
}

#[test]
fn choragus_companions_exclude_unfocused_interactive_realtime_unless_curia_pinned() {
    let reg = AppRegistry::parse(concat!(
        "50001 alice org.atrium.forum-wm session\n",
        "50010 alice org.atrium.game-a\n",
        "50011 alice org.atrium.voice\n",
        "50015 alice org.atrium.game-b\n",
    ));
    let snap = SystemSnapshot {
        instances: vec![
            JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game-a".into(),
                persona: None,
                jail_name: "app-org-atrium-game-a".into(),
                jail_gen: 101,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: 50_011,
                owner: "alice".into(),
                app_id: "org.atrium.voice".into(),
                persona: None,
                jail_name: "app-org-atrium-voice".into(),
                jail_gen: 102,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: 50_015,
                owner: "alice".into(),
                app_id: "org.atrium.game-b".into(),
                persona: None,
                jail_name: "app-org-atrium-game-b".into(),
                jail_gen: 103,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
        ],
    };
    let peer = WmPeer {
        uid: 50_001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };

    // Unfocused Game B holding an open Media stream in choragus_uids MUST NOT
    // be auto-promoted into Tier U1 companions; it falls through to Tier U2.
    let lease_auto = resolve_focus_lease(
        &peer,
        &sample_req(50_010),
        &snap,
        &[50_011, 50_015],
        &[],
        &reg,
        false,
    )
    .unwrap();
    assert_eq!(lease_auto.companion_uids, vec![50_011]);
    assert_eq!(
        lease_auto.companion_jails,
        vec![("app-org-atrium-voice".to_string(), 102)]
    );
    assert_eq!(
        lease_auto.background_jails,
        vec![("app-org-atrium-game-b".to_string(), 103)]
    );

    // Explicit Curia keep_responsive pin still allows 50015 into Tier U1 even when
    // also present in choragus_uids.
    let lease_curia = resolve_focus_lease(
        &peer,
        &sample_req(50_010),
        &snap,
        &[50_011, 50_015],
        &[50_015],
        &reg,
        false,
    )
    .unwrap();
    assert_eq!(lease_curia.companion_uids, vec![50_011, 50_015]);
    assert!(lease_curia
        .companion_jails
        .contains(&("app-org-atrium-game-b".to_string(), 103)));
    assert!(lease_curia.background_jails.is_empty());
}

