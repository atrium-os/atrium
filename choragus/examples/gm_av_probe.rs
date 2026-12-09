//! Wave 7 live guest probe for real `choragusd` (`audio-gamemode.sock`).
//!
//! Proves LIVE on FreeBSD 16 `arm64`:
//! - Non-`_moderamen` UID (`50010`) is denied on `audio-gamemode.sock`
//! - Real `uid=65059` (`_moderamen`) is accepted
//! - `QueryCompanions` returns same-`owner` streams only (`bob` `50020` excluded, `"*"` denied)
//! - `AcquireLease` tightens `target_fill_frames` (`2400 -> 256`) and protects `game`
//!   streams from Communication ducking (`ToEngine::SetGain` -dB -> 0.0 dB) with ZERO
//!   stream/`/dev/dsp` reopens (`ToEngine::Open` stays fixed at initial 3 opens)
//! - `SIGKILL` (EOF) and `SIGSTOP` (`5 s` TTL) both revert `duck_protected` (`SetGain < -1 dB`).

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use choragus::gamemode::{recv_msg, send_msg, Reply, Request};
use lyra_protocol::fdpass::{recv_fd, send_fd};
use lyra_protocol::wire::{
    recv as lyra_recv, send as lyra_send, FromEngine, Role, StreamParams, ToApp, ToChoragus,
    ToEngine, VERSION,
};

const MODERAMEN_UID: u32 = 65_059;
const GAME_UID: u32 = 50_010;
const VOICE_UID: u32 = 50_011;
const BOB_UID: u32 = 50_020;

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` invokes async-signal-safe `setgid`/`setuid` with fixed integers.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgid(gid) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn anon_memfd(name: &std::ffi::CStr) -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        // SAFETY: static NUL-terminated name and standard `MFD_CLOEXEC`.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh owned descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: truncate fresh memfd to 1 page for ring/clock pass-through.
        if unsafe { libc::ftruncate(owned.as_raw_fd(), 4096) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let _ = name;
        Err(io::Error::new(io::ErrorKind::Unsupported, "memfd requires FreeBSD/Linux"))
    }
}

struct LyradObs {
    open_count: AtomicUsize,
    gains: Mutex<Vec<(u32, f32)>>,
}

impl LyradObs {
    fn new() -> Self {
        Self {
            open_count: AtomicUsize::new(0),
            gains: Mutex::new(Vec::new()),
        }
    }

    fn wait_gain<F>(&self, stream: u32, timeout: Duration, mut pred: F) -> Option<f32>
    where
        F: FnMut(f32) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen_idx = 0usize;
        while Instant::now() < deadline {
            {
                let g = self.gains.lock().unwrap_or_else(|e| e.into_inner());
                while seen_idx < g.len() {
                    let (s, db) = g[seen_idx];
                    seen_idx += 1;
                    if s == stream && pred(db) {
                        return Some(db);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }
}

fn spawn_mock_lyrad(
    sock_path: &Path,
    stop: Arc<AtomicBool>,
) -> io::Result<(Arc<LyradObs>, std::thread::JoinHandle<()>)> {
    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path)?;
    listener.set_nonblocking(true)?;
    let obs = Arc::new(LyradObs::new());
    let obs_c = Arc::clone(&obs);

    let h = std::thread::spawn(move || {
        let mut stream = loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        while !stop.load(Ordering::Relaxed) {
            match lyra_recv::<_, ToEngine>(&mut stream) {
                Ok(ToEngine::Open { stream: sid, ring_frames, .. }) => {
                    obs_c.open_count.fetch_add(1, Ordering::SeqCst);
                    if let (Ok(ring), Ok(clock)) = (anon_memfd(c"lyra-ring"), anon_memfd(c"lyra-clk")) {
                        let _ = lyra_send(
                            &mut stream,
                            &FromEngine::Opened {
                                stream: sid,
                                ring_frames,
                                latency_ns: 5_000_000,
                            },
                        );
                        let _ = send_fd(stream.as_raw_fd(), ring.as_raw_fd());
                        let _ = send_fd(stream.as_raw_fd(), clock.as_raw_fd());
                    }
                }
                Ok(ToEngine::SetGain { stream: sid, db }) => {
                    obs_c.gains.lock().unwrap_or_else(|e| e.into_inner()).push((sid, db));
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => break,
            }
        }
    });
    Ok((obs, h))
}

fn run_app_stream_child(app_sock: &str, role_str: &str) -> i32 {
    let role = match role_str {
        "game" => Role::Game,
        "comm" => Role::Communication,
        _ => Role::Media,
    };
    let Ok(mut s) = UnixStream::connect(app_sock) else {
        println!("ERR:connect");
        return 1;
    };
    if lyra_send(&mut s, &ToChoragus::Hello { version: VERSION, ticket: None }).is_err() {
        println!("ERR:hello");
        return 1;
    }
    match lyra_recv::<_, ToApp>(&mut s) {
        Ok(ToApp::Welcome { .. }) => {}
        other => {
            println!("ERR:welcome:{other:?}");
            return 1;
        }
    }
    let open = ToChoragus::Open {
        tag: 1,
        params: StreamParams {
            role,
            rate: 48_000,
            channels: 2,
            buffer_ms: 50,
            label: role_str.into(),
        },
    };
    if lyra_send(&mut s, &open).is_err() {
        println!("ERR:open");
        return 1;
    }
    let stream_id = match lyra_recv::<_, ToApp>(&mut s) {
        Ok(ToApp::Opened { stream, .. }) => {
            let _ = recv_fd(s.as_raw_fd());
            let _ = recv_fd(s.as_raw_fd());
            stream
        }
        other => {
            println!("ERR:opened:{other:?}");
            return 1;
        }
    };
    println!("OPEN:{stream_id}");
    let _ = io::stdout().flush();

    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    0
}

fn run_gm_client_child(gm_sock: &str, mode: &str) -> i32 {
    let Ok(mut s) = UnixStream::connect(gm_sock) else {
        println!("ERR:connect");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));

    match mode {
        "unauthorized" => {
            let _ = send_msg(
                &mut s,
                &Request::QueryCompanions {
                    owner: "alice".into(),
                    exclude_uid: None,
                },
            );
            match recv_msg::<_, Reply>(&mut s) {
                Ok(Reply::Denied { reason }) => {
                    println!("DENIED:{reason}");
                    0
                }
                other => {
                    println!("UNEXPECTED:{other:?}");
                    1
                }
            }
        }
        "authorized_ops" => {
            // 1. QueryCompanions for alice excluding game UID
            let _ = send_msg(
                &mut s,
                &Request::QueryCompanions {
                    owner: "alice".into(),
                    exclude_uid: Some(GAME_UID),
                },
            );
            let comp_alice = recv_msg::<_, Reply>(&mut s);
            let _ = send_msg(
                &mut s,
                &Request::QueryCompanions {
                    owner: "*".into(),
                    exclude_uid: None,
                },
            );
            let comp_wild = recv_msg::<_, Reply>(&mut s);
            let _ = send_msg(
                &mut s,
                &Request::QueryCompanions {
                    owner: "bob".into(),
                    exclude_uid: None,
                },
            );
            let comp_bob = recv_msg::<_, Reply>(&mut s);
            let _ = send_msg(
                &mut s,
                &Request::AcquireLease {
                    lease_id: 1,
                    owner: "alice".into(),
                    game_uid: GAME_UID,
                    ttl_ms: 5_000,
                },
            );
            let acq = recv_msg::<_, Reply>(&mut s);
            let ok_fmt = |r: io::Result<Reply>| match r {
                Ok(v) => format!("{v:?}"),
                Err(e) => format!("Err({e})"),
            };
            println!(
                "COMP_ALICE={} COMP_BOB={} COMP_WILD={} ACQ={}",
                ok_fmt(comp_alice),
                ok_fmt(comp_bob),
                ok_fmt(comp_wild),
                ok_fmt(acq)
            );
            let _ = io::stdout().flush();
            // Stay alive until SIGKILL'd for EOF revert test.
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            0
        }
        "acquire_hold" => {
            let _ = send_msg(
                &mut s,
                &Request::AcquireLease {
                    lease_id: 2,
                    owner: "alice".into(),
                    game_uid: GAME_UID,
                    ttl_ms: 5_000,
                },
            );
            let acq = recv_msg::<_, Reply>(&mut s);
            println!("HOLD_ACQ={acq:?}");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            0
        }
        _ => 2,
    }
}

fn spawn_stream_client(exe: &Path, uid: u32, app_sock: &Path, role: &str) -> io::Result<(Child, u32)> {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-app")
        .arg(app_sock)
        .arg(role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut cmd, uid, uid);
    let mut child = cmd.spawn()?;
    let mut line = String::new();
    if let Some(out) = child.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut line);
    }
    let sid = line
        .trim()
        .strip_prefix("OPEN:")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    Ok((child, sid))
}

fn run_mock_lyrad_daemon(sock_path: &str) -> i32 {
    let stop = Arc::new(AtomicBool::new(false));
    let Ok((_obs, h)) = spawn_mock_lyrad(Path::new(sock_path), Arc::clone(&stop)) else {
        println!("ERR:mock-lyrad");
        return 1;
    };
    println!("READY");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    stop.store(true, Ordering::Relaxed);
    let _ = h.join();
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(flag) = args.get(1).map(String::as_str).filter(|s| s.starts_with("--")) {
        let code = match flag {
            "--child-app" => run_app_stream_child(
                args.get(2).map(String::as_str).unwrap_or(""),
                args.get(3).map(String::as_str).unwrap_or("media"),
            ),
            "--child-gm" => run_gm_client_child(
                args.get(2).map(String::as_str).unwrap_or(""),
                args.get(3).map(String::as_str).unwrap_or(""),
            ),
            "--mock-lyrad" => run_mock_lyrad_daemon(
                args.get(2).map(String::as_str).unwrap_or("/tmp/lyra-stub.sock"),
            ),
            _ => 2,
        };
        std::process::exit(code);
    }

    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-av-shm"));
    let exe = env::current_exe().expect("current_exe");

    let reg = work_dir.join("av-registry");
    let grants = work_dir.join("av-grants");
    let app_sock = work_dir.join("choragus-app.sock");
    let gm_sock = Path::new("/atrium/sockets/audio-gamemode/audio-gamemode.sock");
    let lyrad_sock = work_dir.join("lyrad-stub.sock");

    let _ = fs::write(
        &reg,
        "50010 alice org.atrium.game\n50011 alice org.atrium.voice\n50020 bob org.atrium.bobapp\n",
    );
    let _ = fs::write(
        &grants,
        "org.atrium.game audio\norg.atrium.voice audio\norg.atrium.bobapp audio\n",
    );
    let _ = fs::set_permissions(&reg, fs::Permissions::from_mode(0o644));
    let _ = fs::set_permissions(&grants, fs::Permissions::from_mode(0o644));
    let _ = fs::remove_file(&app_sock);
    let _ = fs::remove_file(gm_sock);

    let stop = Arc::new(AtomicBool::new(false));
    let (obs, lyrad_h) = spawn_mock_lyrad(&lyrad_sock, Arc::clone(&stop)).expect("mock lyrad");

    let ch_log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("logs/choragusd.log"))
        .expect("choragusd log");
    let ch_err = ch_log.try_clone().expect("choragusd log clone");
    let mut ch = Command::new("/usr/local/bin/choragusd")
        .arg("--daemon")
        .arg(&app_sock)
        .arg(&lyrad_sock)
        .arg("--grants")
        .arg(&grants)
        .arg("--gamemode")
        .arg(gm_sock)
        .arg("--moderamen-uid")
        .arg(MODERAMEN_UID.to_string())
        .arg("--app-registry")
        .arg(&reg)
        .stdout(Stdio::from(ch_log))
        .stderr(Stdio::from(ch_err))
        .spawn()
        .expect("spawn choragusd");

    for _ in 0..80 {
        if app_sock.exists() && gm_sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::set_permissions(&app_sock, fs::Permissions::from_mode(0o666));
    let _ = fs::set_permissions(gm_sock, fs::Permissions::from_mode(0o666));

    // Open 3 live app streams via choragusd: alice game, alice comm (ducks game), bob media.
    let (mut g_cli, game_sid) = spawn_stream_client(&exe, GAME_UID, &app_sock, "game").expect("game cli");
    let (mut v_cli, voice_sid) = spawn_stream_client(&exe, VOICE_UID, &app_sock, "comm").expect("voice cli");
    let (mut b_cli, bob_sid) = spawn_stream_client(&exe, BOB_UID, &app_sock, "media").expect("bob cli");
    let initial_opens = obs.open_count.load(Ordering::SeqCst);
    let pre_duck = obs.wait_gain(game_sid, Duration::from_secs(3), |db| db < -1.0);

    // 1. Non-_moderamen UID (50010) denied on audio-gamemode.sock
    let mut unauth_cmd = Command::new(&exe);
    unauth_cmd
        .arg("--child-gm")
        .arg(gm_sock)
        .arg("unauthorized");
    drop_privs(&mut unauth_cmd, GAME_UID, GAME_UID);
    let unauth_out = unauth_cmd.output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let unauth_denied = unauth_out.starts_with("DENIED:");

    // 2. Authorized uid=65059 client: QueryCompanions same-owner isolation + AcquireLease tightening/un-duck
    let mut gm1_cmd = Command::new(&exe);
    gm1_cmd
        .arg("--child-gm")
        .arg(gm_sock)
        .arg("authorized_ops")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut gm1_cmd, MODERAMEN_UID, MODERAMEN_UID);
    let mut gm1 = gm1_cmd.spawn().expect("gm1");
    let mut gm1_line = String::new();
    if let Some(out) = gm1.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut gm1_line);
    }
    let comp_ok = gm1_line.contains("COMP_ALICE=Companions { owner: \"alice\", companion_uids: [50011] }")
        && gm1_line.contains("COMP_BOB=Companions { owner: \"bob\", companion_uids: [50020] }")
        && gm1_line.contains("COMP_WILD=Denied");
    let acq_ok = gm1_line.contains("affected_streams: 1")
        && gm1_line.contains("target_fill_frames: 256");
    let unducked = obs.wait_gain(game_sid, Duration::from_secs(3), |db| db.abs() < 0.01);

    rec(
        work_dir,
        "choragus_auth_companions_tighten_and_no_dsp_reopen",
        game_sid > 0
            && voice_sid > 0
            && bob_sid > 0
            && initial_opens == 3
            && pre_duck.is_some()
            && unauth_denied
            && comp_ok
            && acq_ok
            && unducked.is_some()
            && obs.open_count.load(Ordering::SeqCst) == 3,
        &format!(
            "streams=({game_sid},{voice_sid},{bob_sid}) opens={initial_opens}->{} unauth={unauth_denied} comp={comp_ok} acq={acq_ok} duck=({pre_duck:?}->{unducked:?})",
            obs.open_count.load(Ordering::SeqCst)
        ),
    );

    // 3. SIGKILL gm1 (EOF) -> duck_protected reverts immediately, zero reopens
    let _ = gm1.kill();
    let _ = gm1.wait();
    let sigkill_reverted = obs.wait_gain(game_sid, Duration::from_secs(3), |db| db < -1.0);

    // 4. SIGSTOP gm2 (5s TTL) -> choragusd TTL sweep reverts while gm2 is stopped, zero reopens
    let mut gm2_cmd = Command::new(&exe);
    gm2_cmd
        .arg("--child-gm")
        .arg(gm_sock)
        .arg("acquire_hold")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut gm2_cmd, MODERAMEN_UID, MODERAMEN_UID);
    let mut gm2 = gm2_cmd.spawn().expect("gm2");
    let mut gm2_line = String::new();
    if let Some(out) = gm2.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut gm2_line);
    }
    let gm2_unducked = obs.wait_gain(game_sid, Duration::from_secs(3), |db| db.abs() < 0.01);
    let gm2_pid = gm2.id() as libc::pid_t;
    // SAFETY: `gm2_pid` is our live child process owned by this orchestrator.
    let stopped_ok = unsafe { libc::kill(gm2_pid, libc::SIGSTOP) } == 0;
    let sigstop_reverted = obs.wait_gain(game_sid, Duration::from_secs(8), |db| db < -1.0);
    let _ = gm2.kill();
    let _ = gm2.wait();

    let final_opens = obs.open_count.load(Ordering::SeqCst);
    rec(
        work_dir,
        "choragus_sigkill_eof_and_sigstop_ttl_revert",
        sigkill_reverted.is_some()
            && gm2_line.contains("LeaseOk")
            && gm2_unducked.is_some()
            && stopped_ok
            && sigstop_reverted.is_some()
            && final_opens == 3,
        &format!(
            "sigkill_rev={sigkill_reverted:?} gm2_unduck={gm2_unducked:?} sigstop_rev={sigstop_reverted:?} opens={final_opens}"
        ),
    );

    let _ = g_cli.kill();
    let _ = v_cli.kill();
    let _ = b_cli.kill();
    let _ = g_cli.wait();
    let _ = v_cli.wait();
    let _ = b_cli.wait();
    let _ = ch.kill();
    let _ = ch.wait();
    stop.store(true, Ordering::Relaxed);
    let _ = lyrad_h.join();
    let _ = File::create(work_dir.join("av.done"));
}
