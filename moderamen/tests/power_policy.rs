//! Phase 3A integration tests for `moderamen` power policy authority:
//! - peer authentication & privilege separation on `moderamend-power.sock`
//! - socket-scoped inhibitor release on EOF + `StatusSnapshot.power` updates
//! - real `HostPowerActuator` round-trip against mock `ostiarius` + `frescod` listeners

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use moderamen::auth::{authenticate_power_uid_in_registry, AuthError, PowerAccess};
use moderamen::downstream::{DownstreamSink, FrescodReply, FrescodRequest};
use moderamen::identity::{IdentityProvider, SystemSnapshot};
use moderamen::lease::LeaseConfig;
use moderamen::power::PowerAction;
use moderamen::power_actuator::{HostPowerActuator, PowerActuatorSink};
use moderamen::proto::{
    read_frame, write_frame, AcpiSupplyState, FocusLease, IdleStage, IdleTimeouts, InhibitKind,
    PostureMode, PowerFrame, PowerReply, StatusSnapshot, UserPowerAction,
};
use moderamen::server::{run_server_with_power, PowerServerOptions, ServerConfig};
use portcullis_peer::AppRegistry;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("mod-pwr-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn my_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
}

struct EmptyIdentity;

impl IdentityProvider for EmptyIdentity {
    fn snapshot(&self) -> io::Result<SystemSnapshot> {
        Ok(SystemSnapshot::default())
    }
    fn active_audio_uids(&self, _owner: &str) -> io::Result<Vec<u32>> {
        Ok(Vec::new())
    }
}

struct NoopDownstream;

impl DownstreamSink for NoopDownstream {
    fn apply(&mut self, _lease: &FocusLease) {}
    fn refresh(&mut self, _lease: &FocusLease) {}
    fn revoke(&mut self, _lease: &FocusLease) {}
}

#[derive(Default)]
struct RecordingPowerSink {
    actions: Arc<Mutex<Vec<String>>>,
    idle_ms: u64,
}

impl PowerActuatorSink for RecordingPowerSink {
    fn execute(&mut self, action: &PowerAction) -> io::Result<()> {
        self.actions.lock().unwrap().push(format!("{action:?}"));
        Ok(())
    }
    fn request_reboot(&mut self) -> io::Result<()> {
        self.actions.lock().unwrap().push("Reboot".into());
        Ok(())
    }
    fn request_shutdown(&mut self) -> io::Result<()> {
        self.actions.lock().unwrap().push("Shutdown".into());
        Ok(())
    }
    fn query_idle_ms(&mut self) -> Option<(u64, bool)> {
        Some((self.idle_ms, false))
    }
}

#[test]
fn power_peer_auth_enforces_control_vs_inhibit_and_seat_lock() {
    let dir = TmpDir::new("auth");
    let reg_path = dir.path().join("app-registry");
    let seat_path = dir.path().join("active-session");
    let lock_path = dir.path().join("session-locked");

    fs::write(
        &reg_path,
        concat!(
            "50001 alice org.atrium.forum-bar session\n",
            "50002 alice org.atrium.curia session\n",
            "50010 alice org.atrium.media\n",
            "50011 bob org.atrium.forum-bar session\n",
            "50020 _login org.atrium.vestibulum session\n",
            "50030 alice org.atrium.forum-bar\n", // forged without `session` flag!
        ),
    )
    .unwrap();
    fs::write(&seat_path, "alice\n").unwrap();
    fs::write(&lock_path, "").unwrap();

    let reg = AppRegistry::load(reg_path.to_str().unwrap()).unwrap();

    assert!(matches!(
        authenticate_power_uid_in_registry(0, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::Control
    ));
    assert!(matches!(
        authenticate_power_uid_in_registry(50001, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::Control && p.owner == "alice"
    ));
    assert!(matches!(
        authenticate_power_uid_in_registry(50002, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::Control
    ));
    assert!(matches!(
        authenticate_power_uid_in_registry(50010, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::InhibitOnly
    ));
    assert!(matches!(
        authenticate_power_uid_in_registry(50030, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::InhibitOnly
    ));
    assert_eq!(
        authenticate_power_uid_in_registry(50011, &reg, &seat_path),
        Err(AuthError::InactiveSeatOwner)
    );
    assert_eq!(
        authenticate_power_uid_in_registry(59999, &reg, &seat_path),
        Err(AuthError::UnknownPeerUid(59999))
    );

    // Locked seat denies active user's apps, but allows `vestibulum` (`_login`, `session`).
    fs::write(&lock_path, "alice\n").unwrap();
    assert_eq!(
        authenticate_power_uid_in_registry(50001, &reg, &seat_path),
        Err(AuthError::SeatLocked)
    );
    assert!(matches!(
        authenticate_power_uid_in_registry(50020, &reg, &seat_path),
        Ok(p) if p.access == PowerAccess::Control
    ));
}

#[test]
fn power_socket_inhibitors_drop_on_eof_and_control_ops_require_session_chrome() {
    let dir = TmpDir::new("srv");
    let reg_path = dir.path().join("app-registry");
    let seat_path = dir.path().join("active-session");
    let lock_path = dir.path().join("session-locked");
    let wm_sock = dir.path().join("wm.sock");
    let st_sock = dir.path().join("st.sock");
    let pw_sock = dir.path().join("pw.sock");

    let uid = my_uid();
    // Phase A: Register test UID as a normal app (`InhibitOnly`).
    fs::write(&reg_path, format!("{uid} alice org.atrium.player\n")).unwrap();
    fs::write(&seat_path, "alice\n").unwrap();
    fs::write(&lock_path, "").unwrap();

    let wm_l = UnixListener::bind(&wm_sock).unwrap();
    let st_l = UnixListener::bind(&st_sock).unwrap();
    let pw_l = UnixListener::bind(&pw_sock).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let actions = Arc::new(Mutex::new(Vec::new()));
    let actions_srv = Arc::clone(&actions);
    let stop_srv = Arc::clone(&stop);
    let cfg = ServerConfig {
        wm_socket: wm_sock,
        status_socket: st_sock.clone(),
        registry_path: reg_path.clone(),
        seat_path,
        lease: LeaseConfig::default(),
    };

    let srv = thread::spawn(move || {
        let mut ds = NoopDownstream;
        let mut ps = RecordingPowerSink {
            actions: actions_srv,
            idle_ms: 0,
        };
        let opts = PowerServerOptions {
            power_listener: Some(pw_l),
            initial_supply: AcpiSupplyState {
                on_ac: false,
                battery_percent: Some(55),
                ..AcpiSupplyState::default()
            },
            timeouts: IdleTimeouts::default(),
            watch_acpi: false,
        };
        run_server_with_power(cfg, wm_l, st_l, opts, &EmptyIdentity, &mut ds, &mut ps, stop_srv)
            .unwrap();
    });

    // Subscribe on status socket and verify initial battery posture snapshot arrived.
    let mut st_cli = UnixStream::connect(&st_sock).unwrap();
    let _ = st_cli.set_read_timeout(Some(Duration::from_secs(2)));
    let snap0: StatusSnapshot = read_frame(&mut st_cli).unwrap().unwrap();
    assert_eq!(snap0.power.as_ref().unwrap().baseline_posture, 3);
    assert_eq!(snap0.power.as_ref().unwrap().stage, IdleStage::Active);

    // Connect as `InhibitOnly` app.
    let mut app_cli = UnixStream::connect(&pw_sock).unwrap();
    let _ = app_cli.set_read_timeout(Some(Duration::from_secs(2)));

    write_frame(
        &mut app_cli,
        &PowerFrame::AcquireInhibit {
            kind: InhibitKind::DisplayBlank,
            ttl_ms: 60_000,
            reason: "playing movie".into(),
        },
    )
    .unwrap();
    let inh_rep: PowerReply = read_frame(&mut app_cli).unwrap().unwrap();
    assert!(matches!(inh_rep, PowerReply::InhibitOk { .. }));

    // InhibitOnly cannot change posture or reboot.
    write_frame(
        &mut app_cli,
        &PowerFrame::SetPosture {
            mode: PostureMode::Manual { level: 10 },
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<PowerReply, _>(&mut app_cli).unwrap().unwrap(),
        PowerReply::Denied { .. }
    ));

    write_frame(
        &mut app_cli,
        &PowerFrame::RequestAction {
            action: UserPowerAction::Reboot,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<PowerReply, _>(&mut app_cli).unwrap().unwrap(),
        PowerReply::Denied { .. }
    ));

    // Close `app_cli` -> socket-scoped inhibitor drops cleanly on EOF.
    drop(app_cli);

    // Wait briefly until QueryPower shows active_inhibitors == 0.
    // Re-register UID as trusted `forum-bar` session component to test Control ops.
    fs::write(
        &reg_path,
        format!("{uid} alice org.atrium.forum-bar session\n"),
    )
    .unwrap();
    let mut bar_cli = UnixStream::connect(&pw_sock).unwrap();
    let _ = bar_cli.set_read_timeout(Some(Duration::from_secs(2)));

    let mut inhibitors_cleared = false;
    for _ in 0..40 {
        write_frame(&mut bar_cli, &PowerFrame::QueryPower).unwrap();
        if let PowerReply::Status(st) = read_frame(&mut bar_cli).unwrap().unwrap() {
            if st.active_inhibitors == 0 && !st.blank_inhibited {
                inhibitors_cleared = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(inhibitors_cleared, "EOF must release app's inhibitor");

    write_frame(
        &mut bar_cli,
        &PowerFrame::SetPosture {
            mode: PostureMode::Manual { level: 10 },
        },
    )
    .unwrap();
    assert_eq!(
        read_frame::<PowerReply, _>(&mut bar_cli).unwrap().unwrap(),
        PowerReply::Ok
    );
    write_frame(
        &mut bar_cli,
        &PowerFrame::RequestAction {
            action: UserPowerAction::Suspend,
        },
    )
    .unwrap();
    assert_eq!(
        read_frame::<PowerReply, _>(&mut bar_cli).unwrap().unwrap(),
        PowerReply::Ok
    );

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();

    let recorded = actions.lock().unwrap();
    assert!(recorded.contains(&"SetPowerPolicy(3)".to_string()));
    assert!(recorded.contains(&"SetPowerPolicy(10)".to_string()));
    assert!(recorded.contains(&"SuspendSystem".to_string()));
}

#[test]
fn host_power_actuator_talks_wire_protocols_to_ostiarius_and_frescod() {
    let dir = TmpDir::new("actuator");
    let ost_sock = dir.path().join("ostiarius.sock");
    let fre_sock = dir.path().join("frescod.sock");

    let ost_l = UnixListener::bind(&ost_sock).unwrap();
    let fre_l = UnixListener::bind(&fre_sock).unwrap();
    let ost_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let fre_seen = Arc::new(Mutex::new(Vec::<FrescodRequest>::new()));

    let ost_seen2 = Arc::clone(&ost_seen);
    let ost_t = thread::spawn(move || {
        for _ in 0..7 {
            let (conn, _) = ost_l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            ost_seen2.lock().unwrap().push(line.trim().to_string());
            (&conn)
                .write_all(b"{\"status\":\"ok\",\"active\":\"alice\"}\n")
                .unwrap();
        }
    });

    let fre_seen2 = Arc::clone(&fre_seen);
    let fre_t = thread::spawn(move || {
        for _ in 0..2 {
            let (mut conn, _) = fre_l.accept().unwrap();
            let req: FrescodRequest = read_frame(&mut conn).unwrap().unwrap();
            fre_seen2.lock().unwrap().push(req.clone());
            let rep = match req {
                FrescodRequest::SetDisplayBlank { blank } => FrescodReply::DisplayBlankOk { blank },
                FrescodRequest::QueryIdleMs => FrescodReply::IdleMs {
                    idle_ms: 12_345,
                    blanked: false,
                },
                other => panic!("unexpected frescod request {other:?}"),
            };
            write_frame(&mut conn, &rep).unwrap();
        }
    });

    let mut act = HostPowerActuator::new(&ost_sock, &fre_sock);
    act.execute(&PowerAction::SetPowerPolicy(3)).unwrap();
    act.execute(&PowerAction::SetEnergyCapMw(15_000)).unwrap();
    act.execute(&PowerAction::SetBacklight(20)).unwrap();
    act.execute(&PowerAction::LockSession).unwrap();
    act.execute(&PowerAction::SuspendSystem).unwrap();
    act.request_reboot().unwrap();
    act.request_shutdown().unwrap();
    act.execute(&PowerAction::SetDisplayBlank(true)).unwrap();
    assert_eq!(act.query_idle_ms(), Some((12_345, false)));

    ost_t.join().unwrap();
    fre_t.join().unwrap();

    let ost_reqs = ost_seen.lock().unwrap();
    assert_eq!(ost_reqs[0], r#"{"op":"set_power_policy","policy":3}"#);
    assert_eq!(ost_reqs[1], r#"{"op":"set_energy_cap_mw","cap_mw":15000}"#);
    assert_eq!(ost_reqs[2], r#"{"op":"set_backlight","percent":20}"#);
    assert_eq!(ost_reqs[3], r#"{"op":"lock"}"#);
    assert_eq!(ost_reqs[4], r#"{"op":"suspend"}"#);
    assert_eq!(ost_reqs[5], r#"{"op":"reboot"}"#);
    assert_eq!(ost_reqs[6], r#"{"op":"shutdown"}"#);

    let fre_reqs = fre_seen.lock().unwrap();
    assert_eq!(
        *fre_reqs,
        vec![
            FrescodRequest::SetDisplayBlank { blank: true },
            FrescodRequest::QueryIdleMs,
        ]
    );
}

#[derive(Default)]
struct ConfigurablePowerSink {
    actions: Arc<Mutex<Vec<String>>>,
    fail_persona_sync_after: Option<usize>,
    sync_calls: usize,
}

impl PowerActuatorSink for ConfigurablePowerSink {
    fn execute(&mut self, action: &PowerAction) -> io::Result<()> {
        if matches!(action, PowerAction::SetLockPersonasOnSleep { .. }) {
            let n = self.sync_calls;
            self.sync_calls += 1;
            if self.fail_persona_sync_after.is_some_and(|limit| n >= limit) {
                return Err(io::Error::other("ostiarius sync failed"));
            }
        }
        self.actions.lock().unwrap().push(format!("{action:?}"));
        Ok(())
    }
    fn request_reboot(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn request_shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn query_idle_ms(&mut self) -> Option<(u64, bool)> {
        None
    }
}

#[test]
fn power_socket_toggles_persona_sleep_lock_and_fails_closed_on_sync_error() {
    let dir = TmpDir::new("persona-sleep");
    let reg_path = dir.path().join("app-registry");
    let seat_path = dir.path().join("active-session");
    let lock_path = dir.path().join("session-locked");
    let wm_sock = dir.path().join("wm.sock");
    let st_sock = dir.path().join("st.sock");
    let pw_sock = dir.path().join("pw.sock");

    let uid = my_uid();
    fs::write(&reg_path, format!("{uid} alice org.atrium.player\n")).unwrap();
    fs::write(&seat_path, "alice\n").unwrap();
    fs::write(&lock_path, "").unwrap();

    let wm_l = UnixListener::bind(&wm_sock).unwrap();
    let st_l = UnixListener::bind(&st_sock).unwrap();
    let pw_l = UnixListener::bind(&pw_sock).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let actions = Arc::new(Mutex::new(Vec::new()));
    let actions_srv = Arc::clone(&actions);
    let stop_srv = Arc::clone(&stop);
    let cfg = ServerConfig {
        wm_socket: wm_sock,
        status_socket: st_sock,
        registry_path: reg_path.clone(),
        seat_path,
        lease: LeaseConfig::default(),
    };

    let srv = thread::spawn(move || {
        let mut ds = NoopDownstream;
        let mut ps = ConfigurablePowerSink {
            actions: actions_srv,
            fail_persona_sync_after: None,
            sync_calls: 0,
        };
        let opts = PowerServerOptions {
            power_listener: Some(pw_l),
            initial_supply: AcpiSupplyState::default(),
            timeouts: IdleTimeouts::default(),
            watch_acpi: false,
        };
        run_server_with_power(cfg, wm_l, st_l, opts, &EmptyIdentity, &mut ds, &mut ps, stop_srv)
            .unwrap();
    });

    // InhibitOnly peer cannot toggle SetPersonaLockOnSleep.
    let mut app_cli = UnixStream::connect(&pw_sock).unwrap();
    let _ = app_cli.set_read_timeout(Some(Duration::from_secs(2)));
    write_frame(
        &mut app_cli,
        &PowerFrame::SetPersonaLockOnSleep {
            persona: "work".into(),
            lock: true,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<PowerReply, _>(&mut app_cli).unwrap().unwrap(),
        PowerReply::Denied { .. }
    ));
    drop(app_cli);

    // Control peer (`curia`) toggles `"work"` ON and `"finance"` ON, then `"finance"` OFF.
    fs::write(&reg_path, format!("{uid} alice org.atrium.curia session\n")).unwrap();
    let mut curia_cli = UnixStream::connect(&pw_sock).unwrap();
    let _ = curia_cli.set_read_timeout(Some(Duration::from_secs(2)));

    for (persona, lock) in [("work", true), ("finance", true), ("finance", false)] {
        write_frame(
            &mut curia_cli,
            &PowerFrame::SetPersonaLockOnSleep {
                persona: persona.into(),
                lock,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame::<PowerReply, _>(&mut curia_cli).unwrap().unwrap(),
            PowerReply::Ok
        );
    }

    write_frame(&mut curia_cli, &PowerFrame::QueryPower).unwrap();
    match read_frame::<PowerReply, _>(&mut curia_cli).unwrap().unwrap() {
        PowerReply::Status(st) => assert_eq!(st.lock_personas_on_sleep, vec!["work".to_string()]),
        other => panic!("expected Status, got {other:?}"),
    }

    write_frame(
        &mut curia_cli,
        &PowerFrame::RequestAction {
            action: UserPowerAction::Suspend,
        },
    )
    .unwrap();
    assert_eq!(
        read_frame::<PowerReply, _>(&mut curia_cli).unwrap().unwrap(),
        PowerReply::Ok
    );

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();

    let recorded = actions.lock().unwrap();
    let n = recorded.len();
    assert!(n >= 2);
    assert_eq!(
        recorded[n - 2],
        r#"SetLockPersonasOnSleep { owner: "alice", personas: ["work"] }"#
    );
    assert_eq!(recorded[n - 1], "SuspendSystem");

    // HostPowerActuator serializes SetLockPersonasOnSleep on ostiarius.sock.
    let dir2 = TmpDir::new("act-persona");
    let ost_sock = dir2.path().join("ostiarius.sock");
    let fre_sock = dir2.path().join("frescod.sock");
    let ost_l = UnixListener::bind(&ost_sock).unwrap();
    let _fre_l = UnixListener::bind(&fre_sock).unwrap();
    let t = thread::spawn(move || {
        let (conn, _) = ost_l.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&conn).read_line(&mut line).unwrap();
        (&conn)
            .write_all(b"{\"status\":\"ok\",\"active\":\"alice\"}\n")
            .unwrap();
        line
    });
    let mut act = HostPowerActuator::new(&ost_sock, &fre_sock);
    act.execute(&PowerAction::SetLockPersonasOnSleep {
        owner: "alice".into(),
        personas: vec!["work".into()],
    })
    .unwrap();
    let wire = t.join().unwrap();
    assert_eq!(
        wire.trim(),
        r#"{"op":"set_lock_personas_on_sleep","user":"alice","personas":["work"]}"#
    );

    // Fail-closed: if syncing SetLockPersonasOnSleep fails before SuspendSystem, suspend aborts.
    let dir3 = TmpDir::new("persona-failclosed");
    let reg3 = dir3.path().join("app-registry");
    let seat3 = dir3.path().join("active-session");
    let wm3 = dir3.path().join("wm.sock");
    let st3 = dir3.path().join("st.sock");
    let pw3 = dir3.path().join("pw.sock");
    fs::write(&reg3, format!("{uid} alice org.atrium.curia session\n")).unwrap();
    fs::write(&seat3, "alice\n").unwrap();
    fs::write(dir3.path().join("session-locked"), "").unwrap();

    let stop3 = Arc::new(AtomicBool::new(false));
    let actions3 = Arc::new(Mutex::new(Vec::new()));
    let actions3_srv = Arc::clone(&actions3);
    let stop3_srv = Arc::clone(&stop3);
    let cfg3 = ServerConfig {
        wm_socket: wm3.clone(),
        status_socket: st3.clone(),
        registry_path: reg3,
        seat_path: seat3,
        lease: LeaseConfig::default(),
    };
    let wm_l3 = UnixListener::bind(&wm3).unwrap();
    let st_l3 = UnixListener::bind(&st3).unwrap();
    let pw_l3 = UnixListener::bind(&pw3).unwrap();
    let srv3 = thread::spawn(move || {
        let mut ds = NoopDownstream;
        let mut ps = ConfigurablePowerSink {
            actions: actions3_srv,
            fail_persona_sync_after: Some(1),
            sync_calls: 0,
        };
        let opts = PowerServerOptions {
            power_listener: Some(pw_l3),
            initial_supply: AcpiSupplyState::default(),
            timeouts: IdleTimeouts::default(),
            watch_acpi: false,
        };
        run_server_with_power(cfg3, wm_l3, st_l3, opts, &EmptyIdentity, &mut ds, &mut ps, stop3_srv)
            .unwrap();
    });
    let mut c3 = UnixStream::connect(&pw3).unwrap();
    let _ = c3.set_read_timeout(Some(Duration::from_secs(2)));
    // First sync succeeds to configure `"work"`, then second sync before Suspend fails -> SuspendSystem aborted.
    write_frame(
        &mut c3,
        &PowerFrame::SetPersonaLockOnSleep {
            persona: "work".into(),
            lock: true,
        },
    )
    .unwrap();
    assert_eq!(
        read_frame::<PowerReply, _>(&mut c3).unwrap().unwrap(),
        PowerReply::Ok
    );
    write_frame(
        &mut c3,
        &PowerFrame::RequestAction {
            action: UserPowerAction::Suspend,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<PowerReply, _>(&mut c3).unwrap().unwrap(),
        PowerReply::Denied { .. }
    ));
    stop3.store(true, Ordering::Relaxed);
    srv3.join().unwrap();
    assert!(!actions3.lock().unwrap().contains(&"SuspendSystem".to_string()));
}
