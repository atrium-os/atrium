//! Guest-side live multi-heavy-game stress test & two-layer audio-companion probe
//! for `scripts/game-mode-two-games-stress-vm-check.sh`.
//!
//! Runs inside a 4-vCPU FreeBSD 16.0-CURRENT `ATRIUM` + `Laminar` Vaahana VM,
//! wiring real `atrium-jaild`, `portcullisd`, `choragusd`, `memfed`, and
//! `atrium-moderamend` (`uid=65059`) against four real FreeBSD jails:
//! - `app-org-atrium-game-a` (`uid=50010`, `category = "game"`, audio `Role::Game`)
//! - `app-org-atrium-game-b` (`uid=50012`, `[performance].profile = "interactive-realtime"`, audio `Role::Game` + `Role::Media`)
//! - `app-org-atrium-voice`  (`uid=50014`, non-game companion, audio `Role::Communication`)
//! - `app-org-atrium-game-c` (`uid=50015`, `category = "game"`, audio `Role::Media` only)
//!
//! Explicitly measures *relative VM A/B* scheduling and isolation ratios across
//! >= 3 runs per arm while heavy 8-thread CPU + resident-RAM loads run inside
//! both Game A and Game B jails concurrently with open audio streams.

use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::mem::size_of;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use moderamen::downstream::{ChoragusReply, ChoragusRequest};
use moderamen::proto::{
    read_frame, write_frame, ActivationSource, LeaseProfile, StatusSnapshot, WmFrame,
    WmLeaseRequest, WmReply,
};

const MODERAMEN_UID: u32 = 65_059;
const FORUM_WM_UID: u32 = 50_001;
const GAME_A_UID: u32 = 50_010;
const GAME_B_UID: u32 = 50_012;
const VOICE_UID: u32 = 50_014;
const GAME_C_UID: u32 = 50_015;

const WM_SOCK: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";
const ST_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
const PORT_SOCK: &str = "/atrium/sockets/portcullis/portcullis.sock";
const MEM_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";
const CHO_SOCK: &str = "/atrium/sockets/audio-gamemode/audio-gamemode.sock";
const REG: &str = "/var/run/atrium/app-registry";
const SEAT: &str = "/atrium/sockets/ostiarius/active-session";

const GAME_A_JAIL: &str = "app-org-atrium-game-a";
const GAME_B_JAIL: &str = "app-org-atrium-game-b";
const GAME_C_JAIL: &str = "app-org-atrium-game-c";
const VOICE_JAIL: &str = "app-org-atrium-voice";
const S1_JAIL: &str = "atrium-s1-probe";

const HEAVY_THREADS_PER_GAME: usize = 8;
const HEAVY_MEM_MB_PER_GAME: usize = 24;
const SAMPLE_MS: u64 = 750;
const MIN_FOCUS_RATIO: f64 = 4.0;
const BASELINE_RATIO_MIN: f64 = 0.4;
const BASELINE_RATIO_MAX: f64 = 2.5;

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs between `fork` and `exec` using only async-signal-safe
    // POSIX `setgid`/`setuid` with plain scalar arguments.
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

fn jail_attach_id(jid: i32) -> i32 {
    #[cfg(target_os = "freebsd")]
    {
        // SAFETY: `jail_attach` attaches this child process to an existing persistent jail.
        unsafe { libc::jail_attach(jid) }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let _ = jid;
        -1
    }
}

fn jls_jid(name: &str) -> Option<i32> {
    let out = Command::new("jls").args(["-j", name, "jid"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn sysctl_str(name: &str) -> io::Result<String> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    let mut len: libc::size_t = 0;
    // SAFETY: First `sysctlbyname` call queries buffer length into stack `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; len.saturating_add(1).min(128 * 1024)];
    let mut out_len = buf.len();
    // SAFETY: `buf` provides `out_len` writable bytes matching the sysctl target size.
    let rc2 = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut out_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 {
        return Err(io::Error::last_os_error());
    }
    let slice = &buf[..out_len.min(buf.len())];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Ok(String::from_utf8_lossy(&slice[..end]).trim().to_string())
}

fn sysctl_i32(name: &str) -> io::Result<i32> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    let mut val: i32 = 0;
    let mut len = size_of::<i32>();
    // SAFETY: `val` is a valid stack `i32` matching `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            (&mut val as *mut i32).cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(val)
}

fn kern_sched_jail_weight(jid: i32) -> Option<u32> {
    let txt = sysctl_str("kern.sched.jails").ok()?;
    for line in txt.lines() {
        let mut parts = line.split_whitespace();
        let Some(p0) = parts.next() else { continue };
        let Some(p1) = parts.next() else { continue };
        if p0.parse::<i32>().ok() == Some(jid) {
            return p1.parse::<u32>().ok();
        }
    }
    None
}

fn poll_until<F>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred()
}

// ── Child processes ──────────────────────────────────────────────────────────

/// Heavy game simulator running inside `jail_name`: allocates and touches
/// `mem_mb` MiB of resident pages and runs `HEAVY_THREADS_PER_GAME` CPU+memory
/// workers while answering `SAMPLE <ms>` and `QUIT` commands on stdin/stdout.
fn child_game_load(jail_name: &str, mem_mb: usize) -> i32 {
    if let Some(jid) = jls_jid(jail_name) {
        if jail_attach_id(jid) != 0 {
            eprintln!("ERR:jail_attach({jail_name}):{}", io::Error::last_os_error());
            return 1;
        }
    } else {
        eprintln!("ERR:missing_jail({jail_name})");
        return 1;
    }

    let bytes = mem_mb.saturating_mul(1024 * 1024);
    let mut mem = vec![0u8; bytes];
    for idx in (0..mem.len()).step_by(4096) {
        mem[idx] = (idx as u8).wrapping_add(1);
    }
    let shared_mem = Arc::new(mem);

    let stop = Arc::new(AtomicBool::new(false));
    let counters: Vec<Arc<AtomicU64>> = (0..HEAVY_THREADS_PER_GAME)
        .map(|_| Arc::new(AtomicU64::new(0)))
        .collect();

    let mut handles = Vec::with_capacity(HEAVY_THREADS_PER_GAME);
    for (tid, cnt) in counters.iter().enumerate() {
        let st = Arc::clone(&stop);
        let cnt = Arc::clone(cnt);
        let mem_ref = Arc::clone(&shared_mem);
        handles.push(std::thread::spawn(move || {
            let mut acc = (tid as u64).wrapping_add(1);
            let page_stride = 4096usize;
            let num_pages = (mem_ref.len() / page_stride).max(1);
            let mut page_idx = tid % num_pages;
            while !st.load(Ordering::Relaxed) {
                for _ in 0..512 {
                    acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(acc);
                }
                let off = page_idx * page_stride;
                if off < mem_ref.len() {
                    // Touch resident buffer byte to keep working-set memory active.
                    let b = mem_ref[off];
                    std::hint::black_box(b);
                }
                page_idx = (page_idx + 1) % num_pages;
                cnt.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    println!("READY");
    let _ = io::stdout().flush();

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let cmd = line.trim();
        if cmd == "QUIT" {
            break;
        }
        if let Some(ms_str) = cmd.strip_prefix("SAMPLE ") {
            let ms = ms_str.trim().parse::<u64>().unwrap_or(SAMPLE_MS).clamp(50, 5_000);
            for c in &counters {
                c.store(0, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(ms));
            let total: u64 = counters
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .sum();
            println!("COUNT {total}");
            let _ = io::stdout().flush();
        }
    }

    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
    0
}

/// Runs inside Tier S1 (`atrium-s1-probe`) measuring Condvar wakeup latency (`umtx`)
/// during game contention to prove system control-plane starvation never occurs.
fn child_wake_probe(jail_name: &str, duration_ms: u64) -> i32 {
    if let Some(jid) = jls_jid(jail_name) {
        if jail_attach_id(jid) != 0 {
            eprintln!("ERR:jail_attach({jail_name}):{}", io::Error::last_os_error());
            return 1;
        }
    }
    let pair = Arc::new((Mutex::new((false, false, Instant::now())), Condvar::new()));
    let p2 = Arc::clone(&pair);
    let deadline = Instant::now() + Duration::from_millis(duration_ms.clamp(100, 5_000));
    let waker = std::thread::spawn(move || {
        let (lk, cv) = &*p2;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            let mut g = lk.lock().unwrap_or_else(|e| e.into_inner());
            g.2 = Instant::now();
            g.0 = true;
            cv.notify_one();
        }
        let mut g = lk.lock().unwrap_or_else(|e| e.into_inner());
        g.1 = true;
        cv.notify_all();
    });

    let mut lats_us = Vec::new();
    let (lk, cv) = &*pair;
    loop {
        let mut g = lk.lock().unwrap_or_else(|e| e.into_inner());
        while !g.0 && !g.1 {
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        if g.0 {
            lats_us.push(g.2.elapsed().as_micros() as u64);
            g.0 = false;
        } else if g.1 {
            break;
        }
    }
    let _ = waker.join();
    if lats_us.is_empty() {
        println!("0 999999");
        return 0;
    }
    let cycles = lats_us.len();
    lats_us.sort_unstable();
    let p99_idx = ((cycles * 99) / 100).min(cycles - 1);
    println!("{cycles} {}", lats_us[p99_idx]);
    0
}

fn child_query_choragus(sock_path: &str, owner: &str, exclude_uid: Option<u32>) -> i32 {
    let Ok(mut s) = UnixStream::connect(sock_path) else {
        eprintln!("ERR:connect");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    if write_frame(
        &mut s,
        &ChoragusRequest::QueryCompanions {
            owner: owner.to_string(),
            exclude_uid,
        },
    )
    .is_err()
    {
        return 1;
    }
    match read_frame::<ChoragusReply, _>(&mut s) {
        Ok(Some(ChoragusReply::Companions { companion_uids, .. })) => {
            let joined: Vec<String> = companion_uids.iter().map(|u| u.to_string()).collect();
            println!("COMPANIONS:{}", joined.join(","));
            0
        }
        other => {
            eprintln!("ERR:choragus_reply:{other:?}");
            1
        }
    }
}

fn child_wm_bridge(sock_path: &str) -> i32 {
    let Ok(mut s) = UnixStream::connect(sock_path) else {
        println!("ERR:connect");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    println!("READY");
    let _ = io::stdout().flush();

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("ACQUIRE") => {
                let Some(lease_id) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
                    println!("ERR:args");
                    continue;
                };
                let Some(focused_uid) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
                    println!("ERR:args");
                    continue;
                };
                let Some(surface_id) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
                    println!("ERR:args");
                    continue;
                };
                let req = WmLeaseRequest {
                    lease_id,
                    focused_uid,
                    surface_id,
                    output_id: 1,
                    profile: LeaseProfile::InteractiveRealtime,
                    target_period_us: 8_333,
                    activated_by: ActivationSource::Manual,
                };
                if write_frame(&mut s, &WmFrame::Acquire(req)).is_err() {
                    println!("ERR:write");
                    break;
                }
                match read_frame::<WmReply, _>(&mut s) {
                    Ok(Some(rep)) => {
                        println!("{}", serde_json::to_string(&rep).unwrap_or_default());
                    }
                    _ => println!("ERR:read"),
                }
                let _ = io::stdout().flush();
            }
            Some("REVOKE") => {
                let Some(lease_id) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
                    println!("ERR:args");
                    continue;
                };
                if write_frame(&mut s, &WmFrame::Revoke { lease_id }).is_err() {
                    println!("ERR:write");
                    break;
                }
                match read_frame::<WmReply, _>(&mut s) {
                    Ok(Some(rep)) => {
                        println!("{}", serde_json::to_string(&rep).unwrap_or_default());
                    }
                    _ => println!("ERR:read"),
                }
                let _ = io::stdout().flush();
            }
            Some("QUIT") => break,
            _ => {}
        }
    }
    0
}

// ── Helpers for parent orchestrator ──────────────────────────────────────────

struct GameLoad {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl GameLoad {
    fn spawn(exe: &Path, jail: &str, mem_mb: usize) -> io::Result<Self> {
        let mut child = Command::new(exe)
            .args(["--child-game-load", jail, &mem_mb.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing stdin"))?;
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing stdout"))?,
        );
        let mut ready = String::new();
        stdout.read_line(&mut ready)?;
        if ready.trim() != "READY" {
            return Err(io::Error::other(format!("unexpected ready: {ready:?}")));
        }
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn start_sample(&mut self, ms: u64) -> io::Result<()> {
        writeln!(self.stdin, "SAMPLE {ms}")?;
        self.stdin.flush()
    }

    fn read_sample(&mut self) -> io::Result<u64> {
        let mut line = String::new();
        self.stdout.read_line(&mut line)?;
        line.trim()
            .strip_prefix("COUNT ")
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| io::Error::other(format!("bad sample line: {line:?}")))
    }

    fn finish(mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
}

struct WmBridge {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WmBridge {
    fn spawn(exe: &Path) -> io::Result<Self> {
        let mut cmd = Command::new(exe);
        cmd.args(["--child-wm-bridge", WM_SOCK])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        drop_privs(&mut cmd, FORUM_WM_UID, FORUM_WM_UID);
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing wm stdin"))?;
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing wm stdout"))?,
        );
        let mut ready = String::new();
        stdout.read_line(&mut ready)?;
        if ready.trim() != "READY" {
            return Err(io::Error::other(format!("wm bridge failed: {ready:?}")));
        }
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn acquire(&mut self, lease_id: u64, uid: u32, surface_id: u32) -> io::Result<String> {
        writeln!(self.stdin, "ACQUIRE {lease_id} {uid} {surface_id}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        self.stdout.read_line(&mut line)?;
        Ok(line.trim().to_string())
    }

    fn revoke(&mut self, lease_id: u64) -> io::Result<String> {
        writeln!(self.stdin, "REVOKE {lease_id}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        self.stdout.read_line(&mut line)?;
        Ok(line.trim().to_string())
    }

    fn finish(mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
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

fn query_choragus(exe: &Path, exclude_uid: Option<u32>) -> io::Result<HashSet<u32>> {
    let mut cmd = Command::new(exe);
    cmd.args(["--child-query-choragus", CHO_SOCK, "alice"]);
    if let Some(ex) = exclude_uid {
        cmd.arg(ex.to_string());
    }
    drop_privs(&mut cmd, MODERAMEN_UID, MODERAMEN_UID);
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "query choragus failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(list) = stdout.trim().strip_prefix("COMPANIONS:") else {
        return Err(io::Error::other(format!("bad choragus out: {stdout:?}")));
    };
    let mut set = HashSet::new();
    for tok in list.split(',').filter(|s| !s.is_empty()) {
        if let Ok(u) = tok.parse::<u32>() {
            set.insert(u);
        }
    }
    Ok(set)
}

fn spawn_audio_stream(uid: u32, app_sock: &str, role: &str) -> io::Result<Child> {
    let mut cmd = Command::new("/usr/local/bin/gm-av-probe");
    cmd.args(["--child-app", app_sock, role])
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
    if !line.trim().starts_with("OPEN:") {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other(format!(
            "audio stream uid={uid} role={role} failed: {line:?}"
        )));
    }
    Ok(child)
}

fn measure_paired(
    exe: &Path,
    load_a: &mut GameLoad,
    load_b: &mut GameLoad,
    with_s1_probe: bool,
) -> (Vec<(u64, u64)>, u64, u64) {
    let mut pairs = Vec::with_capacity(3);
    let mut last_s1_cycles = 0u64;
    let mut last_s1_p99 = 999_999u64;

    for run_idx in 0..3 {
        let s1_child = if with_s1_probe && run_idx == 1 {
            Command::new(exe)
                .args(["--child-wake-probe", S1_JAIL, &SAMPLE_MS.to_string()])
                .stdout(Stdio::piped())
                .spawn()
                .ok()
        } else {
            None
        };
        load_a.start_sample(SAMPLE_MS).expect("start sample A");
        load_b.start_sample(SAMPLE_MS).expect("start sample B");
        let cnt_a = load_a.read_sample().expect("read sample A");
        let cnt_b = load_b.read_sample().expect("read sample B");
        if let Some(c) = s1_child {
            if let Ok(out) = c.wait_with_output() {
                let s = String::from_utf8_lossy(&out.stdout);
                let mut it = s.split_whitespace();
                last_s1_cycles = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                last_s1_p99 = it.next().and_then(|v| v.parse().ok()).unwrap_or(999_999);
            }
        }
        pairs.push((cnt_a, cnt_b));
    }
    (pairs, last_s1_cycles, last_s1_p99)
}

fn median3_f64(mut vals: [f64; 3]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[1]
}

fn log_offset(path: &Path) -> usize {
    fs::read_to_string(path).map(|s| s.len()).unwrap_or(0)
}

fn memfed_has_since(path: &Path, offset: usize, needles: &[&str]) -> bool {
    let Ok(txt) = fs::read_to_string(path) else {
        return false;
    };
    let tail = if offset <= txt.len() {
        &txt[offset..]
    } else {
        txt.as_str()
    };
    needles.iter().all(|n| tail.contains(n))
}

fn read_status_snapshot(st: &mut UnixStream) -> Option<StatusSnapshot> {
    let _ = st.set_read_timeout(Some(Duration::from_secs(2)));
    read_frame::<StatusSnapshot, _>(st).ok().flatten()
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(flag) = args.get(1).map(String::as_str).filter(|s| s.starts_with("--")) {
        let code = match flag {
            "--child-game-load" => child_game_load(
                args.get(2).map(String::as_str).unwrap_or(""),
                args.get(3).and_then(|s| s.parse().ok()).unwrap_or(HEAVY_MEM_MB_PER_GAME),
            ),
            "--child-wake-probe" => child_wake_probe(
                args.get(2).map(String::as_str).unwrap_or(S1_JAIL),
                args.get(3).and_then(|s| s.parse().ok()).unwrap_or(SAMPLE_MS),
            ),
            "--child-query-choragus" => child_query_choragus(
                args.get(2).map(String::as_str).unwrap_or(CHO_SOCK),
                args.get(3).map(String::as_str).unwrap_or("alice"),
                args.get(4).and_then(|s| s.parse().ok()),
            ),
            "--child-wm-bridge" => child_wm_bridge(
                args.get(2).map(String::as_str).unwrap_or(WM_SOCK),
            ),
            _ => 2,
        };
        std::process::exit(code);
    }

    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-two-games"));
    let expected_ident = args.get(2).map(String::as_str).unwrap_or("ATRIUM");
    let app_audio_sock = args
        .get(3)
        .map(String::as_str)
        .unwrap_or("/opt/gm-two-games/choragus-app.sock");
    let exe = env::current_exe().expect("current_exe");

    let jid_a = jls_jid(GAME_A_JAIL).expect("jid game-a");
    let jid_b = jls_jid(GAME_B_JAIL).expect("jid game-b");
    let jid_c = jls_jid(GAME_C_JAIL).expect("jid game-c");
    let jid_v = jls_jid(VOICE_JAIL).expect("jid voice");

    let k_ver = sysctl_str("kern.version").unwrap_or_default();
    let sched_name = sysctl_str("kern.sched.name").unwrap_or_default();
    let ncpu = sysctl_i32("hw.ncpu").unwrap_or(0);
    let orig_pp = sysctl_i32("kern.sched.effective_power_policy").unwrap_or(5);
    rec(
        work_dir,
        "booted_4vcpu_laminar",
        k_ver.contains(expected_ident) && sched_name == "Laminar" && ncpu == 4,
        &format!("sched={sched_name} ncpu={ncpu} ident_match={}", k_ver.contains(expected_ident)),
    );

    // 1. Open simultaneous live audio streams on real choragusd for ALL 4 apps:
    //    - Game A (50010): Game
    //    - Game B (50012): Game + Media (two active streams!)
    //    - Voice  (50014): Communication
    //    - Game C (50015): Media only ("stealth game")
    let mut s_ga = spawn_audio_stream(GAME_A_UID, app_audio_sock, "game").expect("audio game-a");
    let mut s_gb_g = spawn_audio_stream(GAME_B_UID, app_audio_sock, "game").expect("audio game-b game");
    let mut s_gb_m = spawn_audio_stream(GAME_B_UID, app_audio_sock, "media").expect("audio game-b media");
    let mut s_v = spawn_audio_stream(VOICE_UID, app_audio_sock, "comm").expect("audio voice");
    let mut s_gc_m = spawn_audio_stream(GAME_C_UID, app_audio_sock, "media").expect("audio game-c media");

    // Layer 1 verification directly on choragusd:
    // Focusing Game A (exclude 50010): returns {50014, 50015}, EXCLUDES 50012 (Game+Media)!
    let comp_a = query_choragus(&exe, Some(GAME_A_UID)).unwrap_or_default();
    // Focusing Game B (exclude 50012): returns {50014, 50015}, EXCLUDES 50010 (Game)!
    let comp_b = query_choragus(&exe, Some(GAME_B_UID)).unwrap_or_default();
    let layer1_ok = comp_a.contains(&VOICE_UID)
        && comp_a.contains(&GAME_C_UID)
        && !comp_a.contains(&GAME_B_UID)
        && comp_b.contains(&VOICE_UID)
        && comp_b.contains(&GAME_C_UID)
        && !comp_b.contains(&GAME_A_UID);
    rec(
        work_dir,
        "choragus_layer1_excludes_unfocused_games",
        layer1_ok,
        &format!("comp_excl_A={comp_a:?} comp_excl_B={comp_b:?}"),
    );

    // Start real atrium-moderamend + long-lived forum-wm session + heavy loads inside Game A & B.
    let mut moderamend = spawn_moderamend(work_dir).expect("spawn moderamend");
    let mut st_sock = UnixStream::connect(ST_SOCK).expect("connect status");
    let _ = read_status_snapshot(&mut st_sock);
    let mut wm = WmBridge::spawn(&exe).expect("spawn wm bridge");

    let mut load_a = GameLoad::spawn(&exe, GAME_A_JAIL, HEAVY_MEM_MB_PER_GAME).expect("load A");
    let mut load_b = GameLoad::spawn(&exe, GAME_B_JAIL, HEAVY_MEM_MB_PER_GAME).expect("load B");

    let mem_log = work_dir.join("logs/memfed.log");

    // 2. Arm 1 — Baseline (Game Mode OFF, both heavy games at 1024, unclaimed jails default 1024, memfed w=1).
    let base_wa = kern_sched_jail_weight(jid_a);
    let base_wb = kern_sched_jail_weight(jid_b);
    let base_wc = kern_sched_jail_weight(jid_c);
    let base_wv = kern_sched_jail_weight(jid_v);
    let base_w_ok = base_wa == Some(1024)
        && base_wb == Some(1024)
        && base_wc.unwrap_or(1024) == 1024
        && base_wv.unwrap_or(1024) == 1024;
    let (base_pairs, _, _) = measure_paired(&exe, &mut load_a, &mut load_b, false);
    let base_ratios: [f64; 3] = [
        base_pairs[0].0 as f64 / (base_pairs[0].1.max(1) as f64),
        base_pairs[1].0 as f64 / (base_pairs[1].1.max(1) as f64),
        base_pairs[2].0 as f64 / (base_pairs[2].1.max(1) as f64),
    ];
    let base_med = median3_f64(base_ratios);
    rec(
        work_dir,
        "arm1_baseline_two_heavy_games_balanced",
        base_w_ok && base_med >= BASELINE_RATIO_MIN && base_med <= BASELINE_RATIO_MAX,
        &format!(
            "weights=({base_wa:?},{base_wv:?},{base_wb:?},{base_wc:?}) \
             pairs={base_pairs:?} median_A_over_B={base_med:.2}"
        ),
    );

    // 3. Arm 2 — Focus Game A (`50010`):
    //    Game A -> Tier U0 (4096, w=10), Voice -> Tier U1 (1024, w=4),
    //    Game B -> Tier U2 (64, w=0.25), Game C -> Tier U2 (64, w=0.25, Layer 2 manifest guard!).
    let off_arm2 = log_offset(&mem_log);
    let rep_a = wm.acquire(101, GAME_A_UID, 1).expect("acquire A");
    let _ = read_status_snapshot(&mut st_sock);
    let weights_a_ok = poll_until(Duration::from_secs(3), || {
        kern_sched_jail_weight(jid_a) == Some(4096)
            && kern_sched_jail_weight(jid_v) == Some(1024)
            && kern_sched_jail_weight(jid_b) == Some(64)
            && kern_sched_jail_weight(jid_c) == Some(64)
    });
    let mem_a_ok = poll_until(Duration::from_secs(4), || {
        memfed_has_since(
            &mem_log,
            off_arm2,
            &[
                "jail app-org-atrium-game-a w=10 ",
                "jail app-org-atrium-voice w=4 ",
                "jail app-org-atrium-game-b w=0.25 ",
                "jail app-org-atrium-game-c w=0.25 ",
            ],
        )
    });
    rec(
        work_dir,
        "arm2_focus_a_tiers_and_layer2_guard",
        rep_a.contains(r#""kind":"granted""#) && weights_a_ok && mem_a_ok,
        &format!(
            "reply={rep_a} laminar=({:?},{:?},{:?},{:?}) memfed_ok={mem_a_ok}",
            kern_sched_jail_weight(jid_a),
            kern_sched_jail_weight(jid_v),
            kern_sched_jail_weight(jid_b),
            kern_sched_jail_weight(jid_c),
        ),
    );

    let (arm2_pairs, s1_a_cyc, s1_a_p99) = measure_paired(&exe, &mut load_a, &mut load_b, true);
    let arm2_ratios: [f64; 3] = [
        arm2_pairs[0].0 as f64 / (arm2_pairs[0].1.max(1) as f64),
        arm2_pairs[1].0 as f64 / (arm2_pairs[1].1.max(1) as f64),
        arm2_pairs[2].0 as f64 / (arm2_pairs[2].1.max(1) as f64),
    ];
    let arm2_med = median3_f64(arm2_ratios);
    rec(
        work_dir,
        "arm2_focus_a_isolation_and_s1_liveness",
        arm2_med >= MIN_FOCUS_RATIO && s1_a_cyc >= 40 && s1_a_p99 < 100_000,
        &format!(
            "pairs={arm2_pairs:?} median_A_over_B={arm2_med:.2}x (min={MIN_FOCUS_RATIO:.1}x) \
             s1_cycles={s1_a_cyc} s1_p99_us={s1_a_p99}"
        ),
    );

    // 4. Arm 3 — Live Focus Flip (`50010` -> `50012` without gap):
    //    Game B -> Tier U0 (4096, w=10), Voice -> Tier U1 (1024, w=4),
    //    Game A -> Tier U2 (64, w=0.25), Game C -> Tier U2 (64, w=0.25).
    let off_arm3 = log_offset(&mem_log);
    let rep_b = wm.acquire(102, GAME_B_UID, 2).expect("acquire B");
    let _ = read_status_snapshot(&mut st_sock);
    let weights_b_ok = poll_until(Duration::from_secs(3), || {
        kern_sched_jail_weight(jid_b) == Some(4096)
            && kern_sched_jail_weight(jid_v) == Some(1024)
            && kern_sched_jail_weight(jid_a) == Some(64)
            && kern_sched_jail_weight(jid_c) == Some(64)
    });
    let mem_b_ok = poll_until(Duration::from_secs(4), || {
        memfed_has_since(
            &mem_log,
            off_arm3,
            &[
                "jail app-org-atrium-game-b w=10 ",
                "jail app-org-atrium-voice w=4 ",
                "jail app-org-atrium-game-a w=0.25 ",
                "jail app-org-atrium-game-c w=0.25 ",
            ],
        )
    });
    rec(
        work_dir,
        "arm3_flip_focus_b_tiers_and_memfed",
        rep_b.contains(r#""kind":"granted""#) && weights_b_ok && mem_b_ok,
        &format!(
            "reply={rep_b} laminar=({:?},{:?},{:?},{:?}) memfed_ok={mem_b_ok}",
            kern_sched_jail_weight(jid_a),
            kern_sched_jail_weight(jid_v),
            kern_sched_jail_weight(jid_b),
            kern_sched_jail_weight(jid_c),
        ),
    );

    let (arm3_pairs, s1_b_cyc, s1_b_p99) = measure_paired(&exe, &mut load_a, &mut load_b, true);
    let arm3_inv_ratios: [f64; 3] = [
        arm3_pairs[0].1 as f64 / (arm3_pairs[0].0.max(1) as f64),
        arm3_pairs[1].1 as f64 / (arm3_pairs[1].0.max(1) as f64),
        arm3_pairs[2].1 as f64 / (arm3_pairs[2].0.max(1) as f64),
    ];
    let arm3_med = median3_f64(arm3_inv_ratios);
    rec(
        work_dir,
        "arm3_flip_focus_b_isolation_and_s1_liveness",
        arm3_med >= MIN_FOCUS_RATIO && s1_b_cyc >= 40 && s1_b_p99 < 100_000,
        &format!(
            "pairs={arm3_pairs:?} median_B_over_A={arm3_med:.2}x (min={MIN_FOCUS_RATIO:.1}x) \
             s1_cycles={s1_b_cyc} s1_p99_us={s1_b_p99}"
        ),
    );

    // 5. Arm 4 — Explicit Revoke -> weights, memfed, posture & throughput revert cleanly.
    let off_arm4 = log_offset(&mem_log);
    let rep_rev = wm.revoke(102).expect("revoke B");
    let _ = read_status_snapshot(&mut st_sock);
    let reverted_w = poll_until(Duration::from_secs(3), || {
        kern_sched_jail_weight(jid_a) == Some(1024)
            && kern_sched_jail_weight(jid_b) == Some(1024)
            && kern_sched_jail_weight(jid_c) == Some(1024)
            && kern_sched_jail_weight(jid_v) == Some(1024)
            && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(orig_pp)
    });
    let mem_rev_ok = poll_until(Duration::from_secs(4), || {
        memfed_has_since(
            &mem_log,
            off_arm4,
            &[
                "jail app-org-atrium-game-a w=1 ",
                "jail app-org-atrium-game-b w=1 ",
                "jail app-org-atrium-game-c w=1 ",
                "jail app-org-atrium-voice w=1 ",
            ],
        )
    });
    let (rev_pairs, _, _) = measure_paired(&exe, &mut load_a, &mut load_b, false);
    let rev_ratios: [f64; 3] = [
        rev_pairs[0].0 as f64 / (rev_pairs[0].1.max(1) as f64),
        rev_pairs[1].0 as f64 / (rev_pairs[1].1.max(1) as f64),
        rev_pairs[2].0 as f64 / (rev_pairs[2].1.max(1) as f64),
    ];
    let rev_med = median3_f64(rev_ratios);
    rec(
        work_dir,
        "arm4_revoke_reverts_weights_memfed_and_balance",
        reverted_w && mem_rev_ok && rev_med >= BASELINE_RATIO_MIN && rev_med <= BASELINE_RATIO_MAX,
        &format!(
            "reply={rep_rev} w_reverted={reverted_w} mem_reverted={mem_rev_ok} \
             pairs={rev_pairs:?} median_A_over_B={rev_med:.2}"
        ),
    );

    // Clean teardown of all workers, audio clients, WM bridge, and moderamend.
    load_a.finish();
    load_b.finish();
    wm.finish();
    drop(st_sock);
    let _ = moderamend.kill();
    let _ = moderamend.wait();
    for ch in [&mut s_ga, &mut s_gb_g, &mut s_gb_m, &mut s_v, &mut s_gc_m] {
        let _ = ch.kill();
        let _ = ch.wait();
    }

    let _ = File::create(work_dir.join("probe.done"));
}
