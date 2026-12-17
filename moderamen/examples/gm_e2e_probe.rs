//! Wave 4 End-to-End guest probe for `scripts/game-mode-e2e-vm-check.sh`.
//!
//! Exercises real FreeBSD 16 `arm64` binaries (`atrium-moderamend`,
//! `atrium-jaild`, `portcullisd`, `memfed`, `memoryd`, `choragusd`, `praecod`,
//! `atrium-stutter`) plus a mock `frescod` socket inside a disposable Vaahana
//! VM.

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use aqueduct::classes::CLASS_NOTIFY;
use aqueduct::envelope::flag;
use aqueduct::Connection;
use moderamen::downstream::{FrescodReply, FrescodRequest};
use moderamen::proto::{
    read_frame, write_frame, ActivationSource, LeaseProfile, StatusSnapshot, WmFrame,
    WmLeaseRequest, WmReply,
};
use serde::{Deserialize, Serialize};

const MODERAMEN_UID: u32 = 65_059;
const WM_SOCK: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";
const ST_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
const PORT_SOCK: &str = "/atrium/sockets/portcullis/portcullis.sock";
const MEM_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";
const CHO_SOCK: &str = "/atrium/sockets/audio-gamemode/audio-gamemode.sock";
const PRAE_SOCK: &str = "/var/run/atrium/praecod.sock";
const FRESCOD_SOCK: &str = "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock";
const REG: &str = "/var/run/atrium/app-registry";
const SEAT: &str = "/atrium/sockets/ostiarius/active-session";
const CURIA_ALICE_TOML: &str = "/var/db/atrium/alice/game-mode.toml";

const OP_POST: u16 = 0x00;
const OP_WITHDRAW: u16 = 0x01;
const OP_SUBSCRIBE: u16 = 0x10;
const OP_RAISE: u16 = 0x12;
const OP_EV: u16 = 0x80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PraecoAction {
    id: String,
    label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PraecoNotification {
    id: u64,
    app: String,
    user: String,
    urgency: u8,
    title: String,
    body: String,
    at_ms: u64,
    actions: Vec<PraecoAction>,
    uid: u32,
    persona: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PraecoSeatState {
    ActiveUnlocked,
    ActiveLocked,
    OtherUser,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum PraecoEvent {
    Posted(PraecoNotification),
    Withdrawn { id: u64 },
    Person { user: String },
    Seat(PraecoSeatState),
    ChimeOnly(PraecoNotification),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PraecoWithdraw {
    id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PraecoRaiseMe {
    id: u64,
}

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs in the forked child before `exec`; `setgid` and
    // `setuid` are async-signal-safe POSIX calls taking plain integers.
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

#[derive(Default)]
struct MockFrescodState {
    keep_screen_on: BTreeSet<u64>,
    gpu_priority: Vec<(u64, u32, Vec<u32>, Vec<u32>)>,
    cleared_gpu: Vec<u64>,
    released_keep_on: Vec<u64>,
    evict_calls: Vec<(u32, u64)>,
}

fn spawn_mock_frescod(
    sock_path: &str,
    stop: Arc<AtomicBool>,
) -> io::Result<(Arc<Mutex<MockFrescodState>>, std::thread::JoinHandle<()>)> {
    if let Some(parent) = Path::new(sock_path).parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path)?;
    listener.set_nonblocking(true)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(sock_path, fs::Permissions::from_mode(0o666))?;
    }

    let state = Arc::new(Mutex::new(MockFrescodState::default()));
    let st = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    while !stop.load(Ordering::Relaxed) {
                        match read_frame::<FrescodRequest, _>(&mut s) {
                            Ok(Some(FrescodRequest::KeepScreenOn { lease_id, .. })) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .keep_screen_on
                                    .insert(lease_id);
                                let _ = write_frame(
                                    &mut s,
                                    &FrescodReply::LeaseOk {
                                        lease_id,
                                        expires_in_ms: 8_000,
                                    },
                                );
                            }
                            Ok(Some(FrescodRequest::SetGpuPriority {
                                lease_id,
                                u0_uid,
                                u1_uids,
                                worker_uids,
                                ..
                            })) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .gpu_priority
                                    .push((lease_id, u0_uid, u1_uids, worker_uids));
                                let _ = write_frame(
                                    &mut s,
                                    &FrescodReply::GpuPriorityOk {
                                        lease_id,
                                        expires_in_ms: 8_000,
                                        updated_queues: 2,
                                    },
                                );
                            }
                            Ok(Some(FrescodRequest::EvictBackgroundVram {
                                max_priority,
                                target_bytes,
                            })) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .evict_calls
                                    .push((max_priority, target_bytes));
                                let _ = write_frame(
                                    &mut s,
                                    &FrescodReply::VramEvicted {
                                        freed_bytes: 1_048_576,
                                        evicted_bos: 2,
                                        suspended_queues: 1,
                                    },
                                );
                            }
                            Ok(Some(FrescodRequest::ClearGpuPriority { lease_id })) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .cleared_gpu
                                    .push(lease_id);
                                let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                            }
                            Ok(Some(FrescodRequest::ReleaseKeepScreenOn { lease_id })) => {
                                let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                                g.keep_screen_on.remove(&lease_id);
                                g.released_keep_on.push(lease_id);
                                let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                            }
                            Ok(Some(FrescodRequest::QueryActivity | FrescodRequest::SetDisplayBlank { .. } | FrescodRequest::QueryIdleMs)) => {}
                            Ok(None) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .keep_screen_on
                                    .clear();
                                break;
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Ok((state, handle))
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

fn run_praeco_post_child(urgency_s: &str, title: &str, body: &str) -> i32 {
    let urgency: u8 = urgency_s.parse().unwrap_or(2);
    let Ok(s) = UnixStream::connect(PRAE_SOCK) else {
        print!("255:0");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(mut c) = Connection::wrap(s) else {
        print!("255:0");
        return 1;
    };
    let tb = title.as_bytes();
    let bb = body.as_bytes();
    let (Ok(tl), Ok(bl)) = (u16::try_from(tb.len()), u16::try_from(bb.len())) else {
        print!("255:0");
        return 1;
    };
    let mut payload = Vec::with_capacity(5 + tb.len() + bb.len());
    payload.push(urgency);
    payload.extend_from_slice(&tl.to_le_bytes());
    payload.extend_from_slice(tb);
    payload.extend_from_slice(&bl.to_le_bytes());
    payload.extend_from_slice(bb);
    if c.send_message(CLASS_NOTIFY, OP_POST, flag::RESPONSE_EXPECTED, &payload)
        .is_err()
    {
        print!("255:0");
        return 1;
    }
    match c.recv_message() {
        Ok(msg) => {
            let st = msg.payload.first().copied().unwrap_or(255);
            let id = msg
                .payload
                .get(1..9)
                .and_then(|b| b.try_into().ok())
                .map(u64::from_le_bytes)
                .unwrap_or(0);
            print!("{st}:{id}");
            0
        }
        Err(_) => {
            print!("255:0");
            1
        }
    }
}

fn run_praeco_withdraw_child(id_s: &str) -> i32 {
    let Ok(id) = id_s.parse::<u64>() else {
        print!("255");
        return 1;
    };
    let Ok(s) = UnixStream::connect(PRAE_SOCK) else {
        print!("255");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(mut c) = Connection::wrap(s) else {
        print!("255");
        return 1;
    };
    let Ok(p) = postcard::to_stdvec(&PraecoWithdraw { id }) else {
        print!("255");
        return 1;
    };
    if c.send_message(CLASS_NOTIFY, OP_WITHDRAW, flag::RESPONSE_EXPECTED, &p)
        .is_err()
    {
        print!("255");
        return 1;
    }
    match c.recv_message() {
        Ok(m) => {
            print!("{}", m.payload.first().copied().unwrap_or(255));
            0
        }
        Err(_) => {
            print!("255");
            1
        }
    }
}

fn run_praeco_raise_child(id_s: &str) -> i32 {
    let Ok(id) = id_s.parse::<u64>() else {
        print!("255");
        return 1;
    };
    let Ok(s) = UnixStream::connect(PRAE_SOCK) else {
        print!("255");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(mut c) = Connection::wrap(s) else {
        print!("255");
        return 1;
    };
    let Ok(p) = postcard::to_stdvec(&PraecoRaiseMe { id }) else {
        print!("255");
        return 1;
    };
    if c.send_message(CLASS_NOTIFY, OP_RAISE, flag::RESPONSE_EXPECTED, &p)
        .is_err()
    {
        print!("255");
        return 1;
    }
    match c.recv_message() {
        Ok(m) => {
            print!("{}", m.payload.first().copied().unwrap_or(255));
            0
        }
        Err(_) => {
            print!("255");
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
    if c.send_message(CLASS_NOTIFY, OP_SUBSCRIBE, 0, &[]).is_err() {
        return 1;
    }
    println!("READY");
    let _ = io::stdout().flush();
    loop {
        match c.recv_message() {
            Ok(msg) if msg.op == OP_EV => {
                match postcard::from_bytes::<PraecoEvent>(&msg.payload) {
                    Ok(ev) => {
                        if let Ok(js) = serde_json::to_string(&ev) {
                            println!("EV:{js}");
                        }
                    }
                    Err(e) => println!("EV_ERR:{e}"),
                }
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

fn run_wm_client_child(lease_id_s: &str) -> i32 {
    let lease_id: u64 = lease_id_s.parse().unwrap_or(101);
    let Ok(mut s) = UnixStream::connect(WM_SOCK) else {
        println!(r#"{{"err":"connect"}}"#);
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let req = WmLeaseRequest {
        lease_id,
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
            let _ = io::stdout().flush();
        }
        _ => {
            println!(r#"{{"err":"acquire_reply"}}"#);
            return 1;
        }
    }
    let mut stdin = io::stdin().lock();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let cmd = line.trim();
                if cmd == "release" {
                    let _ = write_frame(&mut s, &WmFrame::Revoke { lease_id });
                    let rep = read_frame::<WmReply, _>(&mut s).ok().flatten();
                    println!("{}", serde_json::to_string(&rep).unwrap_or_default());
                    let _ = io::stdout().flush();
                    break;
                } else if cmd == "hb" {
                    let _ = write_frame(&mut s, &WmFrame::Heartbeat { lease_id });
                    let _ = read_frame::<WmReply, _>(&mut s);
                }
            }
        }
    }
    0
}

fn praeco_post(exe: &Path, uid: u32, urgency: u8, title: &str, body: &str) -> (u8, u64) {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-praeco-post")
        .arg(urgency.to_string())
        .arg(title)
        .arg(body);
    drop_privs(&mut cmd, uid, uid);
    let Ok(out) = cmd.output() else {
        return (255, 0);
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let Some((st, id)) = s.trim().split_once(':') else {
        return (255, 0);
    };
    (st.parse().unwrap_or(255), id.parse().unwrap_or(0))
}

fn praeco_withdraw(exe: &Path, uid: u32, id: u64) -> u8 {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-praeco-withdraw").arg(id.to_string());
    drop_privs(&mut cmd, uid, uid);
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(255)
}

fn praeco_raise(exe: &Path, uid: u32, id: u64) -> u8 {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-praeco-raise").arg(id.to_string());
    drop_privs(&mut cmd, uid, uid);
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(255)
}

struct WmSessionHandle {
    child: Child,
    reply: Option<WmReply>,
}

impl WmSessionHandle {
    fn spawn(exe: &Path, uid: u32, lease_id: u64) -> io::Result<Self> {
        let mut cmd = Command::new(exe);
        cmd.arg("--child-wm-client")
            .arg(lease_id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        drop_privs(&mut cmd, uid, uid);
        let mut child = cmd.spawn()?;
        let mut line = String::new();
        if let Some(stdout) = child.stdout.as_mut() {
            let mut r = BufReader::new(stdout);
            let _ = r.read_line(&mut line);
        }
        let reply = serde_json::from_str::<WmReply>(line.trim()).ok();
        Ok(Self { child, reply })
    }

    fn heartbeat(&mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = writeln!(stdin, "hb");
            let _ = stdin.flush();
        }
    }

    fn release(mut self) -> Option<WmReply> {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = writeln!(stdin, "release");
            let _ = stdin.flush();
        }
        let mut line = String::new();
        if let Some(stdout) = self.child.stdout.as_mut() {
            let mut r = BufReader::new(stdout);
            let _ = r.read_line(&mut line);
        }
        let _ = self.child.wait();
        serde_json::from_str::<WmReply>(line.trim()).ok()
    }
}

fn spawn_memoryd(work_dir: &Path) -> io::Result<Child> {
    let logf = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("logs/memoryd.log"))?;
    let logf_err = logf.try_clone()?;
    Command::new("/usr/local/bin/memoryd")
        .args([
            "--trip",
            "0",
            "--free-floor",
            "999999",
            "--posture",
            "1",
            "--registry",
        ])
        .arg(work_dir.join("memoryd.members"))
        .env("MODERAMEN_STATUS_SOCK", ST_SOCK)
        .stdout(Stdio::from(logf))
        .stderr(Stdio::from(logf_err))
        .spawn()
}

fn spawn_praeco_subscriber(
    exe: &Path,
    uid: u32,
) -> io::Result<(Child, mpsc::Receiver<PraecoEvent>)> {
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
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end();
                    if trimmed == "READY" {
                        let _ = ready_tx.send(());
                    } else if let Some(js) = trimmed.strip_prefix("EV:") {
                        if let Ok(ev) = serde_json::from_str::<PraecoEvent>(js) {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
    let _ = ready_rx.recv_timeout(Duration::from_secs(3));
    Ok((child, rx))
}

fn drain_praeco_events(rx: &mpsc::Receiver<PraecoEvent>) -> Vec<PraecoEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

fn spawn_moderamend(work_dir: &Path) -> io::Result<Child> {
    for sp in [WM_SOCK, ST_SOCK] {
        let _ = fs::remove_file(sp);
    }
    let logf = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("logs/moderamend.log"))?;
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
        .env("MODERAMEN_FRESCOD_SOCK", FRESCOD_SOCK)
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

fn wait_status_active(s: &mut UnixStream, want_active: bool) -> Option<StatusSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(snap)) = read_status(s, Duration::from_millis(500)) {
            if snap.active == want_active {
                return Some(snap);
            }
        }
    }
    None
}

fn run_atrium_stutter_json() -> (bool, serde_json::Value) {
    let Ok(out) = Command::new("/usr/local/bin/atrium-stutter")
        .args(["--live", "--status-sock", ST_SOCK, "--json"])
        .output()
    else {
        return (false, serde_json::Value::Null);
    };
    let ok = out.status.success();
    let val = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or(serde_json::Value::Null);
    (ok, val)
}

fn count_jaild_conns(work_dir: &Path) -> usize {
    fs::read_to_string(work_dir.join("logs/jaild.log"))
        .map(|s| s.lines().filter(|l| l.contains("accepted conn")).count())
        .unwrap_or(0)
}

fn write_curia_toml(body: &str) {
    let _ = fs::remove_file(CURIA_ALICE_TOML);
    if let Some(p) = Path::new(CURIA_ALICE_TOML).parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::write(CURIA_ALICE_TOML, body);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(flag) = args
        .get(1)
        .map(String::as_str)
        .filter(|s| s.starts_with("--"))
    {
        let code = match flag {
            "--child-lyra-stub" => run_lyra_stub_child(args.get(2).map(String::as_str).unwrap_or("")),
            "--child-praeco-post" => run_praeco_post_child(
                args.get(2).map(String::as_str).unwrap_or("2"),
                args.get(3).map(String::as_str).unwrap_or(""),
                args.get(4).map(String::as_str).unwrap_or(""),
            ),
            "--child-praeco-withdraw" => {
                run_praeco_withdraw_child(args.get(2).map(String::as_str).unwrap_or("0"))
            }
            "--child-praeco-raise" => {
                run_praeco_raise_child(args.get(2).map(String::as_str).unwrap_or("0"))
            }
            "--child-praeco-sub" => run_praeco_subscriber_child(),
            "--child-wm-client" => {
                run_wm_client_child(args.get(2).map(String::as_str).unwrap_or("101"))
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
        .unwrap_or_else(|| Path::new("/opt/gm-e2e"));
    let exe = env::current_exe()
        .unwrap_or_else(|_| Path::new("/usr/local/bin/gm-e2e-probe").to_path_buf());

    let stop = Arc::new(AtomicBool::new(false));
    let (fre_state, fre_thread) = match spawn_mock_frescod(FRESCOD_SOCK, Arc::clone(&stop)) {
        Ok(x) => x,
        Err(e) => {
            rec(work_dir, "mock_frescod", false, &format!("{e}"));
            std::process::exit(1);
        }
    };

    // Write baseline Curia config before spawning moderamend.
    write_curia_toml(
        r#"
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true

[[notifications]]
app_id = "org.atrium.calls"
label = "Calls"
system_default = true
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.alarms"
label = "Alarms"
system_default = true
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.chat"
label = "Chat"
system_default = false
allowed = true
chime_only = true

[[notifications]]
app_id = "org.atrium.navigator"
label = "Navigator"
system_default = false
allowed = false
chime_only = false

[[apps]]
app_id = "org.atrium.voice"
display_name = "Voice"
policy = "auto"
keep_responsive = true
"#,
    );

    let mut md = match spawn_moderamend(work_dir) {
        Ok(c) => c,
        Err(e) => {
            rec(work_dir, "moderamend_uid_65059", false, &format!("{e}"));
            std::process::exit(1);
        }
    };

    // Check 1: moderamend runs as _moderamen (65059)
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
        &format!("uid={ps_uid}"),
    );

    let mut st = match UnixStream::connect(ST_SOCK) {
        Ok(s) => s,
        Err(e) => {
            rec(work_dir, "status_connect", false, &format!("{e}"));
            let _ = md.kill();
            std::process::exit(1);
        }
    };
    let _ = read_status(&mut st, Duration::from_secs(2));

    let (mut sub_child, sub_rx) = match spawn_praeco_subscriber(exe.as_path(), 50_002) {
        Ok(x) => x,
        Err(e) => {
            rec(work_dir, "praeco_sub", false, &format!("{e}"));
            let _ = md.kill();
            std::process::exit(1);
        }
    };
    std::thread::sleep(Duration::from_millis(200));
    let _ = drain_praeco_events(&sub_rx);

    // Check 2: Curia game-mode.toml -> praecod Tier 2 breakthrough + Event::ChimeOnly + RAISE blocked + Tier 3 deferred
    let mut wm1 = WmSessionHandle::spawn(&exe, 50_001, 101).expect("spawn wm1");
    let snap1 = wait_status_active(&mut st, true);
    std::thread::sleep(Duration::from_millis(400));

    let (call_st, _) = praeco_post(&exe, 50_013, 2, "Incoming Call", "Voice room");
    let (chat_st, chat_id) = praeco_post(&exe, 50_014, 2, "Ping Chime", "Chime alert");
    let raise_st = praeco_raise(&exe, 50_014, chat_id);
    let (nav_keep_st, _) = praeco_post(&exe, 50_012, 2, "Defer Me", "Hold until exit");
    let (nav_w_st, nav_w_id) = praeco_post(&exe, 50_012, 2, "Withdraw Me", "Cancel before release");
    let withdraw_st = praeco_withdraw(&exe, 50_012, nav_w_id);
    std::thread::sleep(Duration::from_millis(400));

    let evs1 = drain_praeco_events(&sub_rx);
    let got_call_posted = evs1
        .iter()
        .any(|e| matches!(e, PraecoEvent::Posted(n) if n.app == "org.atrium.calls" && n.title == "Incoming Call"));
    let got_chat_chime = evs1
        .iter()
        .any(|e| matches!(e, PraecoEvent::ChimeOnly(n) if n.app == "org.atrium.chat" && n.title == "Ping Chime"));
    let chat_not_posted = !evs1
        .iter()
        .any(|e| matches!(e, PraecoEvent::Posted(n) if n.app == "org.atrium.chat"));
    let nav_deferred = !evs1
        .iter()
        .any(|e| matches!(e, PraecoEvent::Posted(n) | PraecoEvent::ChimeOnly(n) if n.app == "org.atrium.navigator"));
    rec(
        work_dir,
        "curia_praeco_tier2_chime_only_and_defer",
        matches!(wm1.reply, Some(WmReply::Granted { lease_id: 101, .. }))
            && snap1.as_ref().is_some_and(|s| s.active)
            && call_st == 0
            && chat_st == 0
            && raise_st != 0
            && nav_keep_st == 0
            && nav_w_st == 0
            && withdraw_st == 0
            && got_call_posted
            && got_chat_chime
            && chat_not_posted
            && nav_deferred,
        &format!(
            "call=({call_st},{got_call_posted}) chat=({chat_st},chime={got_chat_chime},not_posted={chat_not_posted},raise={raise_st}) defer=({nav_keep_st},{nav_w_st},withdraw={withdraw_st},clean={nav_deferred})"
        ),
    );

    // Check 3: mock frescod receives KeepScreenOn + SetGpuPriority (U0=50010, U1=[50011]) + EvictBackgroundVram
    let fre_snap = {
        let g = fre_state.lock().unwrap_or_else(|e| e.into_inner());
        let has_keep = g.keep_screen_on.contains(&101);
        let has_prio = g.gpu_priority.iter().any(|(lid, u0, u1, _)| {
            *lid == 101 && *u0 == 50_010 && u1.contains(&50_011)
        });
        let has_evict = g
            .evict_calls
            .iter()
            .any(|(prio, bytes)| *prio == 0 && *bytes == 256 * 1024 * 1024);
        (has_keep, has_prio, has_evict, g.gpu_priority.clone(), g.evict_calls.clone())
    };
    rec(
        work_dir,
        "frescod_gpu_priority_evict_and_u1_companion",
        fre_snap.0 && fre_snap.1 && fre_snap.2,
        &format!(
            "keep={} prio={} evict={} log={:?}/{:?}",
            fre_snap.0, fre_snap.1, fre_snap.2, fre_snap.3, fre_snap.4
        ),
    );

    // Check 4: atrium-stutter --live --json reports active + live memoryd subscribes and exempts Tier U0
    wm1.heartbeat();
    let mut memoryd_child = spawn_memoryd(work_dir).expect("spawn memoryd");
    let (stut_ok, stut_js) = run_atrium_stutter_json();
    let mut mem_exempt = false;
    let mem_deadline = Instant::now() + Duration::from_secs(4);
    let mut last_hb = Instant::now();
    let memoryd_log_path = work_dir.join("logs/memoryd.log");
    while Instant::now() < mem_deadline {
        if last_hb.elapsed() >= Duration::from_millis(800) {
            wm1.heartbeat();
            last_hb = Instant::now();
        }
        if fs::read_to_string(&memoryd_log_path)
            .is_ok_and(|s| s.contains("Tier U0 Game Mode exempt"))
        {
            mem_exempt = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    wm1.heartbeat();
    let stut_active_ok = stut_ok
        && stut_js["game_mode_status"]["reachable"].as_bool() == Some(true)
        && stut_js["game_mode_status"]["active"].as_bool() == Some(true)
        && stut_js["game_mode_status"]["game_jail"].as_str() == Some("app-org-atrium-game");
    rec(
        work_dir,
        "stutter_live_active_and_memoryd_exempt",
        stut_active_ok && mem_exempt,
        &format!("stut_ok={stut_ok} gm={} mem_exempt={mem_exempt}", stut_js["game_mode_status"]),
    );

    // Check 5: Lease Release -> frescod ClearGpuPriority + ReleaseKeepScreenOn, Praeco summary w/o Withdraw Me, stutter inactive
    let rel_rep = wm1.release();
    let snap_off = wait_status_active(&mut st, false);
    std::thread::sleep(Duration::from_millis(450));
    let evs_rel = drain_praeco_events(&sub_rx);
    let summary_text: String = evs_rel
        .iter()
        .filter_map(|e| match e {
            PraecoEvent::Posted(n) if n.app == "org.atrium.praeco" => {
                Some(format!("{} {}", n.title, n.body))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ");
    let cleared_ok = {
        let g = fre_state.lock().unwrap_or_else(|e| e.into_inner());
        g.cleared_gpu.contains(&101)
            && g.released_keep_on.contains(&101)
            && !g.keep_screen_on.contains(&101)
    };
    let (stut_off_ok, stut_off_js) = run_atrium_stutter_json();
    rec(
        work_dir,
        "praeco_release_withdraw_frescod_clear_and_stutter_off",
        matches!(rel_rep, Some(WmReply::Revoked { lease_id: 101 }))
            && snap_off.as_ref().is_some_and(|s| !s.active)
            && cleared_ok
            && summary_text.contains("Defer Me")
            && !summary_text.contains("Withdraw Me")
            && stut_off_ok
            && stut_off_js["game_mode_status"]["active"].as_bool() == Some(false),
        &format!(
            "rel={rel_rep:?} snap_off={snap_off:?} cleared={cleared_ok} summary={summary_text:?} stut_off={}",
            stut_off_js["game_mode_status"]
        ),
    );

    // Check 6: Curia background_io_shaping=false, background_net_shaping=false suppresses jaild rctl/net_qos
    write_curia_toml(
        r#"
[game_mode]
auto_activate = true
background_io_shaping = false
background_net_shaping = false

[[apps]]
app_id = "org.atrium.voice"
display_name = "Voice"
policy = "auto"
keep_responsive = true
"#,
    );
    let jaild_before = count_jaild_conns(work_dir);
    let wm2 = WmSessionHandle::spawn(&exe, 50_001, 102).expect("spawn wm2");
    let _ = wait_status_active(&mut st, true);
    std::thread::sleep(Duration::from_millis(350));
    let jaild_after = count_jaild_conns(work_dir);
    let u1_still_set = fre_state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .gpu_priority
        .iter()
        .any(|(lid, _, u1, _)| *lid == 102 && u1.contains(&50_011));
    let _ = wm2.release();
    let _ = wait_status_active(&mut st, false);
    rec(
        work_dir,
        "curia_shaping_toggles_disabled",
        jaild_after <= jaild_before + 1 && u1_still_set,
        &format!("jaild_conns {jaild_before}->{jaild_after} u1_still_set={u1_still_set}"),
    );

    // Check 7: Adversarial symlink game-mode.toml rejected -> fallback defaults (Calls allowed + shaping enabled)
    let bad_target = work_dir.join("evil-target.toml");
    let _ = fs::write(
        &bad_target,
        "[game_mode]\nbackground_io_shaping = false\nbackground_net_shaping = false\n[[notifications]]\napp_id = \"org.atrium.calls\"\nlabel = \"Calls\"\nsystem_default = true\nallowed = false\nchime_only = false\n",
    );
    let _ = fs::remove_file(CURIA_ALICE_TOML);
    let sym_ok = std::os::unix::fs::symlink(&bad_target, CURIA_ALICE_TOML).is_ok();
    let jaild_sym_before = count_jaild_conns(work_dir);
    let wm3 = WmSessionHandle::spawn(&exe, 50_001, 103).expect("spawn wm3");
    let _ = wait_status_active(&mut st, true);
    std::thread::sleep(Duration::from_millis(350));
    let _ = drain_praeco_events(&sub_rx);
    let (sym_call_st, _) = praeco_post(&exe, 50_013, 2, "Symlink Default Call", "Must break through");
    std::thread::sleep(Duration::from_millis(250));
    let sym_evs = drain_praeco_events(&sub_rx);
    let sym_call_posted = sym_evs.iter().any(|e| {
        matches!(e, PraecoEvent::Posted(n) if n.app == "org.atrium.calls" && n.title == "Symlink Default Call")
    });
    let jaild_sym_after = count_jaild_conns(work_dir);
    let md_log_sym = fs::read_to_string(work_dir.join("logs/moderamend.log")).unwrap_or_default();
    let _ = wm3.release();
    let _ = wait_status_active(&mut st, false);
    rec(
        work_dir,
        "curia_adversarial_symlink_fallback_defaults",
        sym_ok
            && sym_call_st == 0
            && sym_call_posted
            && jaild_sym_after >= jaild_sym_before + 3
            && md_log_sym.contains("ignoring invalid user config"),
        &format!(
            "sym_ok={sym_ok} call=({sym_call_st},{sym_call_posted}) jaild_conns={jaild_sym_before}->{jaild_sym_after}"
        ),
    );

    // Check 8: Adversarial oversized (> 16 KiB) game-mode.toml rejected -> fallback defaults + SIGKILL memoryd fail-open revert
    let mut big_toml = String::from(
        "[game_mode]\nbackground_io_shaping = false\nbackground_net_shaping = false\n[[notifications]]\napp_id = \"org.atrium.calls\"\nlabel = \"Calls\"\nsystem_default = true\nallowed = false\nchime_only = false\n",
    );
    big_toml.push_str("# ");
    big_toml.push_str(&"x".repeat(17_000));
    big_toml.push('\n');
    write_curia_toml(&big_toml);

    let jaild_big_before = count_jaild_conns(work_dir);
    let wm4 = WmSessionHandle::spawn(&exe, 50_001, 104).expect("spawn wm4");
    let _ = wait_status_active(&mut st, true);
    std::thread::sleep(Duration::from_millis(350));
    let _ = drain_praeco_events(&sub_rx);
    let (big_call_st, _) = praeco_post(&exe, 50_013, 2, "Oversize Default Call", "Must break through");
    std::thread::sleep(Duration::from_millis(250));
    let big_evs = drain_praeco_events(&sub_rx);
    let big_call_posted = big_evs.iter().any(|e| {
        matches!(e, PraecoEvent::Posted(n) if n.app == "org.atrium.calls" && n.title == "Oversize Default Call")
    });
    let jaild_big_after = count_jaild_conns(work_dir);
    rec(
        work_dir,
        "curia_adversarial_oversized_fallback_defaults",
        big_call_st == 0 && big_call_posted && jaild_big_after >= jaild_big_before + 3,
        &format!(
            "call=({big_call_st},{big_call_posted}) jaild_conns={jaild_big_before}->{jaild_big_after}"
        ),
    );

    // Check 9: SIGKILL moderamend -> status EOF, atrium-stutter fail-open, memoryd reverts fail-open & sheds
    let mem_log_before_len = fs::read_to_string(&memoryd_log_path)
        .map(|s| s.len())
        .unwrap_or(0);
    let _ = md.kill();
    let _ = md.wait();
    let st_eof = read_status(&mut st, Duration::from_secs(2));
    let (stut_dead_ok, stut_dead_js) = run_atrium_stutter_json();

    let mut memoryd_reverted = false;
    let reap_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < reap_deadline {
        if let Ok(full_log) = fs::read_to_string(&memoryd_log_path) {
            let tail = full_log.get(mem_log_before_len..).unwrap_or("");
            if tail.contains("REAP pid=") && tail.contains("app-org-atrium-game") {
                memoryd_reverted = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    rec(
        work_dir,
        "memoryd_and_stutter_sigkill_fail_open_revert",
        matches!(st_eof, Ok(None))
            && stut_dead_ok
            && stut_dead_js["game_mode_status"]["active"].as_bool() == Some(false)
            && stut_dead_js["game_mode_status"]["reachable"].as_bool() == Some(false)
            && memoryd_reverted,
        &format!(
            "st_eof={st_eof:?} stut={} memoryd_reverted={memoryd_reverted}",
            stut_dead_js["game_mode_status"]
        ),
    );

    let _ = memoryd_child.kill();
    let _ = memoryd_child.wait();
    let mut wm4_child = wm4.child;
    let _ = wm4_child.kill();
    let _ = wm4_child.wait();
    let _ = sub_child.kill();
    let _ = sub_child.wait();
    stop.store(true, Ordering::Relaxed);
    let _ = fre_thread.join();
    let _ = File::create(work_dir.join("probe.done"));
}
