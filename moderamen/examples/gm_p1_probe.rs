//! Guest-side multi-daemon adversarial probe for `scripts/game-mode-p1-vm-check.sh`.
//!
//! Runs inside the disposable FreeBSD 16.0-CURRENT VM without needing `python3`
//! in `base.raw`, driving real `atrium-moderamend` (`uid=65059`), `portcullisd`,
//! `atrium-jaild`, `memfed`, `choragusd`, and `praecod`.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aqueduct::classes::CLASS_NOTIFY;
use aqueduct::envelope::flag;
use aqueduct::Connection;
use moderamen::downstream::{MemfedReply, MemfedRequest};
use moderamen::proto::{
    read_frame, write_frame, ActivationSource, LeaseProfile, StatusSnapshot, WmFrame,
    WmLeaseRequest, WmReply,
};

const MODERAMEN_UID: u32 = 65_059;
const WM_SOCK: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";
const ST_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
const PORT_SOCK: &str = "/atrium/sockets/portcullis/portcullis.sock";
const MEM_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";
const CHO_SOCK: &str = "/atrium/sockets/audio-gamemode/audio-gamemode.sock";
const PRAE_SOCK: &str = "/var/run/atrium/praecod.sock";
const REG: &str = "/var/run/atrium/app-registry";
const SEAT: &str = "/atrium/sockets/ostiarius/active-session";
const LOCK: &str = "/atrium/sockets/ostiarius/session-locked";

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs in the forked child before `exec`; `setgid` and
    // `setuid` are async-signal-safe POSIX calls and only use plain integers.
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

fn send_signal(pid: u32, sig: i32) {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return;
    };
    // SAFETY: `kill(2)` is called with a valid child PID and POSIX signal.
    unsafe {
        let _ = libc::kill(p, sig);
    }
}

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn run_connect_probe_child() -> i32 {
    match UnixStream::connect(WM_SOCK) {
        Ok(mut s) => {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            match read_frame::<WmReply, _>(&mut s) {
                Ok(Some(rep)) => {
                    println!("{}", serde_json::to_string(&rep).unwrap_or_default());
                    0
                }
                Ok(None) => {
                    println!(r#"{{"err":"eof"}}"#);
                    1
                }
                Err(e) => {
                    println!("{}", serde_json::json!({ "err": e.to_string() }));
                    1
                }
            }
        }
        Err(e) => {
            println!("{}", serde_json::json!({ "err": e.to_string() }));
            1
        }
    }
}

fn run_wm_session_child() -> i32 {
    let Ok(mut s) = UnixStream::connect(WM_SOCK) else {
        println!(r#"{{"err":"connect"}}"#);
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let req = WmLeaseRequest {
        lease_id: 101,
        focused_uid: 50_010,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    };
    if let Err(e) = write_frame(&mut s, &WmFrame::Acquire(req)) {
        println!("{}", serde_json::json!({ "err": e.to_string() }));
        return 1;
    }
    match read_frame::<WmReply, _>(&mut s) {
        Ok(Some(rep)) => {
            println!("{}", serde_json::to_string(&rep).unwrap_or_default());
        }
        Ok(None) => {
            println!(r#"{{"err":"eof"}}"#);
            return 1;
        }
        Err(e) => {
            println!("{}", serde_json::json!({ "err": e.to_string() }));
            return 1;
        }
    }
    // Keep socket open without heartbeats until SIGSTOP / SIGKILL.
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_praeco_post_child(urgency_s: &str, title: &str, body: &str) -> i32 {
    let urgency: u8 = urgency_s.parse().unwrap_or(2);
    let Ok(s) = UnixStream::connect(PRAE_SOCK) else {
        print!("ERR:connect");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(mut c) = Connection::wrap(s) else {
        print!("ERR:wrap");
        return 1;
    };
    let tb = title.as_bytes();
    let bb = body.as_bytes();
    let Ok(tl) = u16::try_from(tb.len()) else {
        print!("ERR:title_len");
        return 1;
    };
    let Ok(bl) = u16::try_from(bb.len()) else {
        print!("ERR:body_len");
        return 1;
    };
    let mut payload = Vec::with_capacity(5 + tb.len() + bb.len());
    payload.push(urgency);
    payload.extend_from_slice(&tl.to_le_bytes());
    payload.extend_from_slice(tb);
    payload.extend_from_slice(&bl.to_le_bytes());
    payload.extend_from_slice(bb);

    if let Err(e) = c.send_message(CLASS_NOTIFY, 0x00, flag::RESPONSE_EXPECTED, &payload) {
        print!("ERR:{e}");
        return 1;
    }
    match c.recv_message() {
        Ok(msg) => {
            let st = msg.payload.first().copied().unwrap_or(255);
            print!("{st}");
            0
        }
        Err(e) => {
            print!("ERR:{e}");
            1
        }
    }
}

fn run_praeco_subscriber_child() -> i32 {
    let Ok(s) = UnixStream::connect(PRAE_SOCK) else {
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    let Ok(mut c) = Connection::wrap(s) else {
        return 1;
    };
    if c.send_message(CLASS_NOTIFY, 0x10, 0, &[]).is_err() {
        return 1;
    }
    println!("READY");
    let _ = io::stdout().flush();
    loop {
        match c.recv_message() {
            Ok(msg) if msg.op == 0x80 => {
                let text = String::from_utf8_lossy(&msg.payload).replace('\n', " ");
                println!("EV:{text}");
                let _ = io::stdout().flush();
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    0
}

fn probe_connect_as_uid(exe: &Path, uid: u32) -> String {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-connect-probe");
    drop_privs(&mut cmd, uid, uid);
    match cmd.output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(e) => format!(r#"{{"err":"spawn:{e}"}}"#),
    }
}

fn praeco_post_as_uid(exe: &Path, uid: u32, urgency: u8, title: &str, body: &str) -> String {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-praeco-post")
        .arg(urgency.to_string())
        .arg(title)
        .arg(body);
    drop_privs(&mut cmd, uid, uid);
    match cmd.output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(e) => format!("ERR:{e}"),
    }
}

fn spawn_wm_session(exe: &Path, uid: u32) -> io::Result<(Child, String)> {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-wm-session")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut cmd, uid, uid);
    let mut child = cmd.spawn()?;
    let mut line = String::new();
    if let Some(stdout) = child.stdout.take() {
        let mut r = BufReader::new(stdout);
        let _ = r.read_line(&mut line);
    }
    Ok((child, line.trim().to_string()))
}

fn spawn_praeco_subscriber(exe: &Path, uid: u32) -> io::Result<(Child, mpsc::Receiver<String>)> {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-praeco-sub")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut cmd, uid, uid);
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing subscriber stdout"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.trim_end().to_string()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Ok((child, rx))
}

fn drain_events(rx: &mpsc::Receiver<String>) -> String {
    let mut out = String::new();
    while let Ok(line) = rx.try_recv() {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn spawn_moderamend(work_dir: &Path) -> io::Result<Child> {
    for sp in [WM_SOCK, ST_SOCK] {
        let _ = fs::remove_file(sp);
    }
    let log_path = work_dir.join("logs/moderamend.log");
    let logf = OpenOptions::new().create(true).append(true).open(log_path)?;
    let logf_err = logf.try_clone()?;

    let mut cmd = Command::new("/usr/local/bin/atrium-moderamend");
    cmd.env("MODERAMEN_WM_SOCKET", WM_SOCK)
        .env("MODERAMEN_STATUS_SOCKET", ST_SOCK)
        .env("MODERAMEN_APP_REGISTRY", REG)
        .env("MODERAMEN_SEAT", SEAT)
        .env("MODERAMEN_PORTCULLIS_SOCK", PORT_SOCK)
        .env("MODERAMEN_MEMFED_SOCK", MEM_SOCK)
        .env("MODERAMEN_CHORAGUS_SOCK", CHO_SOCK)
        .env("MODERAMEN_PRAECO_SOCK", PRAE_SOCK)
        .stdout(Stdio::from(logf))
        .stderr(Stdio::from(logf_err));
    drop_privs(&mut cmd, MODERAMEN_UID, MODERAMEN_UID);
    let child = cmd.spawn()?;

    for _ in 0..80 {
        if Path::new(WM_SOCK).exists() && Path::new(ST_SOCK).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child)
}

fn read_status(s: &mut UnixStream, timeout: Duration) -> io::Result<Option<StatusSnapshot>> {
    let _ = s.set_read_timeout(Some(timeout));
    read_frame::<StatusSnapshot, _>(s)
}

fn run_lyra_stub_child(sock_path: &str) -> i32 {
    let _ = fs::remove_file(sock_path);
    let Ok(listener) = UnixListener::bind(sock_path) else {
        return 1;
    };
    while let Ok((mut stream, _)) = listener.accept() {
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        });
    }
    0
}

fn is_denied_json(s: &str) -> bool {
    serde_json::from_str::<WmReply>(s)
        .map(|r| matches!(r, WmReply::Denied { .. }))
        .unwrap_or(false)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(flag) = args
        .get(1)
        .map(String::as_str)
        .filter(|s| s.starts_with("--"))
    {
        let code = match flag {
            "--child-connect-probe" => run_connect_probe_child(),
            "--child-wm-session" => run_wm_session_child(),
            "--child-praeco-post" => {
                let u = args.get(2).map(String::as_str).unwrap_or("2");
                let t = args.get(3).map(String::as_str).unwrap_or("");
                let b = args.get(4).map(String::as_str).unwrap_or("");
                run_praeco_post_child(u, t, b)
            }
            "--child-praeco-sub" => run_praeco_subscriber_child(),
            "--child-lyra-stub" => {
                let sock = args.get(2).map(String::as_str).unwrap_or("");
                run_lyra_stub_child(sock)
            }
            _ => {
                eprintln!("unknown flag: {flag}");
                2
            }
        };
        std::process::exit(code);
    }

    let work_dir = args
        .get(1)
        .map(Path::new)
        .unwrap_or_else(|| Path::new("/opt/gm-p1"));
    let exe = env::current_exe().unwrap_or_else(|_| Path::new("/usr/local/bin/gm-p1-probe").to_path_buf());

    let mut md = match spawn_moderamend(work_dir) {
        Ok(c) => c,
        Err(e) => {
            rec(work_dir, "moderamend_spawn", false, &format!("spawn failed: {e}"));
            std::process::exit(1);
        }
    };

    let mut sub_child: Option<Child>;
    let mut wm_child: Option<Child> = None;

    // Check 3: moderamend runs as _moderamen (65059)
    let ps_uid = Command::new("ps")
        .args(["-o", "uid=", "-p", &md.id().to_string()])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    rec(
        work_dir,
        "moderamend_uid_65059",
        ps_uid == "65059",
        &format!("moderamend running as uid={ps_uid}"),
    );

    // Check 4: unregistered UID (50019) refused via getpeereid
    let rep_unreg = probe_connect_as_uid(&exe, 50_019);
    rec(
        work_dir,
        "auth_unregistered_uid",
        is_denied_json(&rep_unreg),
        &format!("unregistered 50019={rep_unreg}"),
    );

    // Check 5: non-session app UID (50012) refused via getpeereid
    let rep_nonsess = probe_connect_as_uid(&exe, 50_012);
    rec(
        work_dir,
        "auth_non_session",
        is_denied_json(&rep_nonsess),
        &format!("non-session 50012={rep_nonsess}"),
    );

    // Check 6: locked seat refused for session 50001
    let _ = fs::write(LOCK, "alice\n");
    let rep_locked = probe_connect_as_uid(&exe, 50_001);
    rec(
        work_dir,
        "auth_locked_seat",
        is_denied_json(&rep_locked),
        &format!("locked 50001={rep_locked}"),
    );
    let _ = fs::remove_file(LOCK);

    // Check 7: background Person B refused for alice's session 50001
    let _ = fs::write(SEAT, "bob\n");
    let rep_person_b = probe_connect_as_uid(&exe, 50_001);
    rec(
        work_dir,
        "auth_person_b",
        is_denied_json(&rep_person_b),
        &format!("person_b 50001={rep_person_b}"),
    );
    let _ = fs::write(SEAT, "alice\n");

    // Check 8: initial status.sock inactive
    let mut st = match UnixStream::connect(ST_SOCK) {
        Ok(s) => s,
        Err(e) => {
            rec(work_dir, "status_init_inactive", false, &format!("connect: {e}"));
            let _ = md.kill();
            let _ = md.wait();
            std::process::exit(1);
        }
    };
    let init_snap = read_status(&mut st, Duration::from_secs(3)).ok().flatten();
    rec(
        work_dir,
        "status_init_inactive",
        init_snap.as_ref().is_some_and(|s| !s.active),
        &format!("init={init_snap:?}"),
    );

    // Subscribe to real praecod as 50002 (forum-shelf)
    let sub_rx = match spawn_praeco_subscriber(&exe, 50_002) {
        Ok((c, rx)) => {
            sub_child = Some(c);
            let _ = rx.recv_timeout(Duration::from_secs(2));
            rx
        }
        Err(e) => {
            rec(work_dir, "praeco_sub_spawn", false, &format!("{e}"));
            let _ = md.kill();
            let _ = md.wait();
            std::process::exit(1);
        }
    };

    // Check 9: Acquire lease via session 50001 -> propagates to real daemons
    let g_rep = match spawn_wm_session(&exe, 50_001) {
        Ok((c, line)) => {
            wm_child = Some(c);
            line
        }
        Err(e) => format!(r#"{{"err":"{e}"}}"#),
    };
    let act_snap = read_status(&mut st, Duration::from_secs(3)).ok().flatten();
    std::thread::sleep(Duration::from_millis(400));

    let mem_pong = UnixStream::connect(MEM_SOCK)
        .and_then(|mut ms| {
            let _ = ms.set_read_timeout(Some(Duration::from_secs(2)));
            write_frame(&mut ms, &MemfedRequest::Ping)?;
            read_frame::<MemfedReply, _>(&mut ms)
        })
        .ok()
        .flatten();
    let mem_log = fs::read_to_string(work_dir.join("logs/memfed.log")).unwrap_or_default();
    let cho_log = fs::read_to_string(work_dir.join("logs/choragusd.log")).unwrap_or_default();
    let jaild_lines = fs::read_to_string(work_dir.join("logs/jaild.log"))
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let granted_ok = serde_json::from_str::<WmReply>(&g_rep)
        .is_ok_and(|r| matches!(r, WmReply::Granted { .. }));
    let snap_ok = act_snap.as_ref().is_some_and(|s| {
        s.active && s.game_jail.as_ref() == Some(&("app-org-atrium-game".to_string(), 101))
    });
    let pong_ok = matches!(mem_pong, Some(MemfedReply::Pong));
    rec(
        work_dir,
        "lease_acquire_real_daemons",
        granted_ok
            && snap_ok
            && pong_ok
            && !mem_log.to_lowercase().contains("denied")
            && !cho_log.to_lowercase().contains("denied"),
        &format!(
            "granted={g_rep} snap={act_snap:?} pong={mem_pong:?} jaild_lines={jaild_lines}"
        ),
    );

    // Check 10: Praeco SYSTEM_USER HIGH breaks through; untrusted app HIGH stays deferred
    let st_sys = praeco_post_as_uid(&exe, 50_003, 2, "Thermal Alert", "Hotspot");
    let st_app = praeco_post_as_uid(&exe, 50_012, 2, "Chat Ping", "Should defer");
    std::thread::sleep(Duration::from_millis(400));
    let ev_txt = drain_events(&sub_rx);
    rec(
        work_dir,
        "praeco_tier1_breakthrough_tier3_defer",
        st_sys == "0"
            && st_app == "0"
            && ev_txt.contains("Thermal Alert")
            && !ev_txt.contains("Chat Ping"),
        &format!("sys={st_sys} app={st_app} ev={ev_txt:?}"),
    );

    // Check 11: kill -9 on moderamend -> status EOF + praeco deferred summary flushed
    let _ = md.kill();
    let _ = md.wait();
    let st_eof = read_status(&mut st, Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(400));
    let ev_after = drain_events(&sub_rx);
    rec(
        work_dir,
        "moderamend_sigkill_eof_revert",
        matches!(st_eof, Ok(None))
            && (ev_after.to_lowercase().contains("deferred") || ev_after.contains("Chat Ping")),
        &format!("st_eof={st_eof:?} praeco_flush={ev_after:?}"),
    );
    drop(st);
    if let Some(mut c) = wm_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }

    // Check 12: Restart moderamend + acquire + SIGSTOP on moderamend -> <= 10 s TTL expiry
    md = spawn_moderamend(work_dir).expect("respawn moderamend");
    let mut st2 = UnixStream::connect(ST_SOCK).expect("connect status2");
    let _ = read_status(&mut st2, Duration::from_secs(2));
    let (wm2, _) = spawn_wm_session(&exe, 50_001).expect("spawn wm2");
    wm_child = Some(wm2);
    let _ = read_status(&mut st2, Duration::from_secs(3));
    let _ = praeco_post_as_uid(&exe, 50_012, 2, "Paused Ping", "Defer until TTL");
    send_signal(md.id(), libc::SIGSTOP);
    let mut ttl_flushed = false;
    let mut ttl_buf = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(line) = sub_rx.recv_timeout(Duration::from_millis(200)) {
            ttl_buf.push_str(&line);
            ttl_buf.push('\n');
            if ttl_buf.to_lowercase().contains("deferred") || ttl_buf.contains("Paused Ping") {
                ttl_flushed = true;
                break;
            }
        }
    }
    rec(
        work_dir,
        "moderamend_sigstop_ttl_expire",
        ttl_flushed,
        &format!("ttl_buf={ttl_buf:?}"),
    );
    let _ = md.kill();
    let _ = md.wait();
    drop(st2);
    if let Some(mut c) = wm_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }

    // Check 13: SIGSTOP on forum-wm (50001) -> <= 3 s heartbeat timeout revokes lease
    md = spawn_moderamend(work_dir).expect("respawn moderamend 3");
    let mut st3 = UnixStream::connect(ST_SOCK).expect("connect status3");
    let _ = read_status(&mut st3, Duration::from_secs(2));
    let (wm3, _) = spawn_wm_session(&exe, 50_001).expect("spawn wm3");
    let wm3_pid = wm3.id();
    wm_child = Some(wm3);
    let _ = read_status(&mut st3, Duration::from_secs(3));
    send_signal(wm3_pid, libc::SIGSTOP);
    let exp_snap = read_status(&mut st3, Duration::from_millis(4500)).ok().flatten();
    rec(
        work_dir,
        "wm_sigstop_heartbeat_revoke",
        exp_snap.as_ref().is_some_and(|s| !s.active),
        &format!("exp={exp_snap:?}"),
    );
    if let Some(mut c) = wm_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }

    // Check 14: SIGKILL on forum-wm (50001) -> immediate EOF revoke
    let (wm4, _) = spawn_wm_session(&exe, 50_001).expect("spawn wm4");
    wm_child = Some(wm4);
    let _ = read_status(&mut st3, Duration::from_secs(3));
    if let Some(mut c) = wm_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let eof_snap = read_status(&mut st3, Duration::from_secs(2)).ok().flatten();
    rec(
        work_dir,
        "wm_sigkill_eof_revoke",
        eof_snap.as_ref().is_some_and(|s| !s.active),
        &format!("eof_snap={eof_snap:?}"),
    );
    drop(st3);

    let _ = md.kill();
    let _ = md.wait();
    if let Some(mut c) = sub_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let _ = File::create(work_dir.join("probe.done"));
}
