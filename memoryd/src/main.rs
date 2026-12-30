//! memoryd — Atrium's lifecycle-aware memory-pressure daemon.
//!
//! The live port of the controller proven in `gpusim engine/src/controller.rs`
//! (atrium-memory-pressure.md Phase 5). It reads the kernel PSI-equivalent signal
//! (`kern.pressure.memory`, Phase 1) and, under sustained thrash, sheds the
//! lowest-lifecycle-tier member — before the kernel's blunt largest-RSS
//! `vm_pageout_oom` — so the foreground survives.
//!
//! Three-tier app-cooperative cascade on the chosen victim, escalating only while
//! the system stays under pressure (each tier gets a posture-scaled grace window):
//!
//!   1. TRIM (SIGINFO) — "shed your caches but keep running": the app's chance to
//!      free reclaimable memory without dying (the `onTrimMemory` analog). A
//!      non-cooperative app ignores SIGINFO (its default), and we escalate.
//!   2. EXIT (SIGTERM) — "exit gracefully, persist state" (the `onDestroy` analog).
//!   3. KILL (SIGKILL) — force, when graceful exit is ignored.
//!
//! If pressure clears at any tier (a SPARE), we stop — the cheapest sufficient
//! action wins, and ideally the app only had to *trim*, never die. A reap-in-flight
//! guard keeps one victim in focus until it is resolved.
//!
//! Members register in a file (`pid tier name` per line) — the stand-in for
//! Portcullis registering each jailed app with its manifest tier. Tier = weight =
//! the Android lmkd priority; lower tier is shed first.
//!
//! Thrash detection: the live kernel signal is PSI `some` only (the `full`
//! all-stalled signal is a later kernel refinement), so — like systemd-oomd / lmkd
//! — we gate sustained-high `some` (avg10) with a low-free-memory floor.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::raw::c_void;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

fn sysctl_i32(name: &str) -> Option<i32> {
    let c = CString::new(name).ok()?;
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: `c` is NUL-terminated; `v` and `len` are valid writable stack targets matching `i32`.
    let ok = unsafe {
        libc::sysctlbyname(c.as_ptr(), &mut v as *mut _ as *mut c_void, &mut len, std::ptr::null_mut(), 0)
    };
    if ok == 0 && len == std::mem::size_of::<i32>() {
        Some(v)
    } else {
        None
    }
}

/// Read a string sysctl (two-call: size, then fill).
fn sysctl_string(name: &str) -> Result<String, ()> {
    let c = CString::new(name).map_err(|_| ())?;
    let mut len: libc::size_t = 0;
    // SAFETY: `c` is NUL-terminated; null `oldp` queries the required buffer byte length into `len`.
    if unsafe { libc::sysctlbyname(c.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 || len == 0 {
        return Err(());
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `c` is NUL-terminated; `buf` has `len` writable bytes matching the queried size.
    if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return Err(());
    }
    buf.truncate(len.saturating_sub(1)); // drop the trailing NUL
    String::from_utf8(buf).map_err(|_| ())
}

fn physmem_mib() -> u64 {
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = CString::new("hw.physmem").unwrap();
    // SAFETY: `v` and `len` point to writable stack storage matching `u64` size.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len == std::mem::size_of::<u64>() {
        v / (1024 * 1024)
    } else {
        0
    }
}

fn free_mib() -> u64 {
    let pages = sysctl_i32("vm.stats.vm.v_free_count").unwrap_or(0);
    let pgsz = sysctl_i32("hw.pagesize").unwrap_or(4096);
    checked_free_mib(pages, pgsz)
}

/// PSI `some` avg10 as a percentage (the kernel exposes fraction ×10000).
fn avg10_pct() -> f64 {
    sysctl_i32("kern.pressure.memory.avg10").unwrap_or(0) as f64 / 100.0
}

/// PSI `full` avg10 as a percentage, or None if the kernel lacks the signal (an
/// older kernel without the per-task `full` accounting). `full` is the true thrash
/// signal — the % of recent time NOTHING progressed because the workload was all
/// blocked on memory — so when present it replaces the some+free-floor heuristic.
fn full_avg10_pct() -> Option<f64> {
    sysctl_i32("kern.pressure.memory.full_avg10").map(|v| v as f64 / 100.0)
}

/// The live system power posture (0..10) — the SAME knob that drives CPU parking,
/// GPU gating and display PSR (atrium-power-posture.md). Following it here makes the
/// one posture span memory reclaim too: powersave reaps eagerly, performance
/// patiently. Falls back to balanced if the sysctl is absent (no Laminar kernel).
fn live_posture() -> u32 {
    clamp_power_posture(sysctl_i32("kern.sched.power_policy").unwrap_or(5))
}

#[derive(Clone)]
struct Member {
    pid: i32,
    tier: i32,
    name: String,
    jid: Option<i32>,       // the jail the member runs in (4th registry field)
    jail: Option<String>,   // the jail's NAME (5th field) — the GovernReap target in --broker mode
}

/// Per-jail `full` stall (ns) from `kern.pressure.memory.jails`, keyed by jid. The
/// thrash CULPRIT is the jail whose `full_ns` is climbing fastest — the one that is
/// locally stalled, not merely the one using the most RAM. Used to bias the
/// within-tier tie-break toward the jail actually causing the pressure.
fn jail_full_ns() -> std::collections::HashMap<i32, u64> {
    let mut m = std::collections::HashMap::new();
    if let Ok(s) = sysctl_string("kern.pressure.memory.jails") {
        for line in s.lines() {
            // "jail <jid> some_ns=<n> full_ns=<n>"
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 4 && f[0] == "jail" {
                if let Ok(jid) = f[1].parse::<i32>() {
                    if let Some(full) = f[3].strip_prefix("full_ns=").and_then(|v| v.parse().ok()) {
                        m.insert(jid, full);
                    }
                }
            }
        }
    }
    m
}

fn alive(pid: i32) -> bool {
    if !is_valid_member_pid(pid) {
        return false;
    }
    // SAFETY: `pid > 0` targets only that single process with signal 0 (existence check).
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Resident set size in KiB (via ps; the daemon polls at 1 Hz so this is cheap).
/// Used only to tie-break within a tier and to quantify the lmkd-vs-RSS contrast.
fn rss_kb(pid: i32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn mib(kb: u64) -> u64 {
    kb / 1024
}

fn read_members(path: &str) -> Vec<Member> {
    let mut v = Vec::new();
    if let Ok(s) = fs::read_to_string(path) {
        for line in s.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 2 {
                if let (Ok(pid), Ok(tier)) = (f[0].parse::<i32>(), f[1].parse::<i32>()) {
                    if pid > 0 && alive(pid) {
                        // optional 4th field = the member's jail id, 5th = the
                        // jail NAME (Portcullis supplies both); absent for bare
                        // host-process members (then --broker can't reap them).
                        let jid = f.get(3).and_then(|s| s.parse().ok());
                        let jail = f.get(4).map(|s| s.to_string());
                        v.push(Member { pid, tier, name: f.get(2).unwrap_or(&"?").to_string(), jid, jail });
                    }
                }
            }
        }
    }
    v
}

fn arg(flag: &str, default: &str) -> String {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == flag).and_then(|i| a.get(i + 1)).cloned().unwrap_or_else(|| default.to_string())
}
fn has(flag: &str) -> bool {
    std::env::args().any(|x| x == flag)
}

/// The cascade tier currently applied to the victim.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Trim,
    Exit,
    Kill,
}
impl Stage {
    fn label(self) -> &'static str {
        match self {
            Stage::Trim => "TRIM(SIGINFO,shed)",
            Stage::Exit => "EXIT(SIGTERM)",
            Stage::Kill => "KILL(SIGKILL)",
        }
    }
}

struct Pending {
    pid: i32,
    tier: i32,
    name: String,
    jail: Option<String>,   // the victim's jail name, for --broker escalation
    stage: Stage,
    since: Instant,
}

/// Reap a jail through portcullisd (which capability-checks us, then forwards to
/// jaild) — the jailed-governor act path. Connect, Hello, GovernReap. Returns 0 on
/// Ok, nonzero on any failure (logged). atrium-memory-pressure.md §9.5.
fn broker_reap(sock: &str, jail: &str, sig: portcullis_ipc::GovSignal) -> i32 {
    use portcullis_ipc::{round_trip, Request, Response, PROTO_VERSION};
    use std::os::unix::net::UnixStream;
    let mut s = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(e) => { eprintln!("broker connect {sock}: {e}"); return 1; }
    };
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { .. }) => {}
        other => { eprintln!("broker handshake: {other:?}"); return 2; }
    }
    let req = Request::GovernReap { jail_name: jail.to_string(), signal: sig };
    match round_trip(&mut s, &req) {
        Ok(Response::Ok) => 0,
        Ok(Response::Error { message }) => { eprintln!("broker reap rejected: {message}"); 3 }
        Ok(other) => { eprintln!("broker reap unexpected: {other:?}"); 4 }
        Err(e) => { eprintln!("broker reap io: {e}"); 5 }
    }
}

/// Map a cascade signal number to the bounded GovSignal the broker accepts.
fn gov_signal(sig: i32) -> portcullis_ipc::GovSignal {
    match sig {
        libc::SIGINFO => portcullis_ipc::GovSignal::Trim,
        libc::SIGTERM => portcullis_ipc::GovSignal::Exit,
        _ => portcullis_ipc::GovSignal::Kill,
    }
}

/// Emit `AGBP` v1 `OP_MEM_PRESSURE` (`0x0304`) to `atrium-gpu-brokerd`'s
/// `memfed.sock` (`docs/spec/gpu-brokerd.md` §6.2), bounded to 250 ms and
/// strictly fail-open if the broker is absent.
fn notify_gpu_broker_pressure(level: u32, target_evict_bytes: u64) {
    use std::io::Write;
    let sock_path = std::env::var_os("ATRIUM_GPU_BROKER_MEMFED_SOCK")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/run/atrium/gpu-broker-memfed/memfed.sock"));
    let Ok(mut stream) = UnixStream::connect(&sock_path) else {
        return;
    };
    let timeout = Some(Duration::from_millis(250));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let level_str = if level >= 2 { "evict_occluded" } else { "trim" };
    let body = format!(
        "{{\"jail_name\":\"\",\"jail_gen\":0,\"level\":\"{level_str}\",\"target_reclaim_bytes\":{target_evict_bytes}}}"
    );
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(b"AGBP");
    hdr[4..6].copy_from_slice(&1u16.to_le_bytes());
    hdr[6..8].copy_from_slice(&0x0304u16.to_le_bytes());
    hdr[8..12].copy_from_slice(&(body.len() as u32).to_le_bytes());
    if stream.write_all(&hdr).is_ok()
        && stream.write_all(body.as_bytes()).is_ok()
        && stream.flush().is_ok()
    {
        let mut rhdr = [0u8; 12];
        let _ = stream.read_exact(&mut rhdr);
    }
}

/// One per-jail entry in a PRESSURE_GET snapshot. Layout MUST match
/// `struct pressure_jail_stat` in <sys/pressure.h> (averages in basis points).
const PRESSURE_JAIL_NAME: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
struct PressureJailStat {
    jid: i32,
    full_avg10: u32,
    full_avg60: u32,
    full_avg300: u32,
    some_ns: u64,
    full_ns: u64,
    /// Per-jail RSS bytes (RACCT_RSS); 0 if racct disabled. memfed reads
    /// its budgeting RSS here instead of host `rctl -u`.
    memoryuse: u64,
    /// Jail name (NUL-terminated, truncated) so a jailed governor can match
    /// snapshot entries to by-name config without resolving sibling jids.
    name: [u8; PRESSURE_JAIL_NAME],
}

// KERNEL PREREQUISITE (freebsd-src kernel source is outside this workspace):
// `/dev/pressure` exposes a fixed `PRESSURE_MAX_JAILS = 16` static array and
// does not yet recycle slots when ephemeral jails exit. Once >= 16 slots are
// occupied, `s.njails >= PRESSURE_MAX_JAILS` drops newly created jails from the
// snapshot until `kern_pressure.c` + `<sys/pressure.h>` reclaim dead slots and
// lift the cap. Clamp all indexing to `PRESSURE_MAX_JAILS` and warn loudly.
const PRESSURE_MAX_JAILS: usize = 16;
static PRESSURE_SATURATED_WARNED: AtomicBool = AtomicBool::new(false);

fn check_pressure_saturation(njails: u32) -> bool {
    let saturated = (njails as usize) >= PRESSURE_MAX_JAILS;
    if saturated {
        if !PRESSURE_SATURATED_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "memoryd: WARNING /dev/pressure reached {PRESSURE_MAX_JAILS}-jail static slot cap \
                 (njails={njails}); new jails may be omitted until kernel kern_pressure.c slot \
                 reclamation and cap lift land"
            );
        }
    } else {
        PRESSURE_SATURATED_WARNED.store(false, Ordering::Relaxed);
    }
    saturated
}

/// The complete pressure state, read in one PRESSURE_GET ioctl on /dev/pressure —
/// the jailed-governor read path (sysctls aren't reachable from inside a jail).
/// Layout MUST match `struct pressure_snapshot` in <sys/pressure.h>.
#[repr(C)]
struct PressureSnapshot {
    some_ns: u64,
    full_ns: u64,
    some_avg10: u32,
    some_avg60: u32,
    some_avg300: u32,
    full_avg10: u32,
    full_avg60: u32,
    full_avg300: u32,
    nstalled: i32,
    njails: u32,
    jails: [PressureJailStat; PRESSURE_MAX_JAILS],
}
const _: () = assert!(std::mem::size_of::<PressureSnapshot>() <= 8191);

/// `_IOR('P', 1, struct pressure_snapshot)`, computed from the FreeBSD ioctl
/// encoding so it tracks the struct size automatically.
const fn pressure_get_ioctl() -> libc::c_ulong {
    const IOC_OUT: libc::c_ulong = 0x4000_0000;
    const IOCPARM_MASK: libc::c_ulong = 0x1fff;
    let size = std::mem::size_of::<PressureSnapshot>() as libc::c_ulong;
    IOC_OUT | ((size & IOCPARM_MASK) << 16) | ((b'P' as libc::c_ulong) << 8) | 1
}

/// kqueue edge-trigger on `/dev/pressure` (the kernel's PSI poll/trigger,
/// kern_pressure.c): register an EVFILT_READ knote whose `data` carries the `full`
/// threshold in basis points (fraction ×10000 — 40% = 4000). The kernel KNOTEs it
/// each aggregation tick, so we sleep in `kevent` with ZERO wakeups until pressure
/// crosses the threshold — no 1 Hz poll while idle ([[feedback_kqueue_native]]).
/// The same fd serves PRESSURE_GET (the full snapshot) — one granted device.
struct PressureKq {
    kq: i32,
    fd: i32,
    wake_r: Option<OwnedFd>,
}

impl PressureKq {
    fn new(trip_bp: i64, wake_r: Option<OwnedFd>) -> Option<Self> {
        let path = CString::new("/dev/pressure").ok()?;
        // SAFETY: `path` is a valid NUL-terminated device path.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
        if fd < 0 {
            return None; // older kernel without the trigger → caller falls back to polling
        }
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            // SAFETY: `fd` is a valid open descriptor from `open` above and is not stored elsewhere.
            unsafe { libc::close(fd) };
            return None;
        }
        // SAFETY: `libc::kevent` is a plain C POD struct where all-zero is valid.
        let mut kev: libc::kevent = unsafe { std::mem::zeroed() };
        kev.ident = fd as usize;
        kev.filter = libc::EVFILT_READ;
        kev.flags = (libc::EV_ADD | libc::EV_CLEAR) as u16;
        kev.data = trip_bp as _; // threshold delivered to the knote as kn_sdata
        // SAFETY: `kq` is a valid kqueue fd and `kev` is a valid 1-element changelist.
        let r = unsafe {
            libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null())
        };
        if r < 0 {
            // SAFETY: `kq` and `fd` are valid open descriptors owned exclusively here.
            unsafe { libc::close(kq); libc::close(fd) };
            return None;
        }
        if let Some(ref wfd) = wake_r {
            // SAFETY: `libc::kevent` is a plain C POD struct where all-zero is valid.
            let mut wkev: libc::kevent = unsafe { std::mem::zeroed() };
            wkev.ident = wfd.as_raw_fd() as usize;
            wkev.filter = libc::EVFILT_READ;
            wkev.flags = libc::EV_ADD as u16;
            // SAFETY: wfd stays open for the lifetime of PressureKq; kq is valid.
            let _ = unsafe {
                libc::kevent(kq, &wkev, 1, std::ptr::null_mut(), 0, std::ptr::null())
            };
        }
        Some(PressureKq { kq, fd, wake_r })
    }

    /// Block until a pressure edge, status wake pipe, or `timeout`, draining
    /// any pending wake bytes. `None` = sleep indefinitely — zero-wakeup idle.
    fn wait(&self, timeout: Option<Duration>) {
        // SAFETY: `[libc::kevent; 2]` is a plain C POD array where all-zero is valid.
        let mut evs: [libc::kevent; 2] = unsafe { std::mem::zeroed() };
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: libc::time_t::try_from(d.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: d.subsec_nanos() as libc::c_long,
        });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const _);
        // SAFETY: `self.kq` is a valid kqueue fd, `evs` holds 2 writable entries, and `tsp` is null or valid `timespec`.
        let n = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, evs.as_mut_ptr(), 2, tsp) };
        if n > 0 {
            if let Some(ref wfd) = self.wake_r {
                let mut drain = [0u8; 64];
                loop {
                    // SAFETY: wfd is a non-blocking pipe fd owned by self.
                    let r = unsafe { libc::read(wfd.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len()) };
                    if r <= 0 {
                        break;
                    }
                }
            }
        }
    }

    /// Read the full pressure snapshot via PRESSURE_GET. This is the jailed read
    /// path: everything (global + per-jail) from this one granted device, no host
    /// sysctl. `None` if the ioctl fails (caller falls back to sysctls).
    fn snapshot(&self) -> Option<PressureSnapshot> {
        // SAFETY: `PressureSnapshot` is a plain `#[repr(C)]` struct of integers/byte arrays.
        let mut s: PressureSnapshot = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is an open `/dev/pressure` descriptor and `s` matches `pressure_get_ioctl()`.
        let r = unsafe {
            libc::ioctl(self.fd, pressure_get_ioctl(), &mut s as *mut PressureSnapshot)
        };
        if r < 0 {
            None
        } else {
            let _ = check_pressure_saturation(s.njails);
            Some(s)
        }
    }
}

impl Drop for PressureKq {
    fn drop(&mut self) {
        // SAFETY: `self.kq` and `self.fd` are valid open descriptors owned exclusively by `self`.
        unsafe { libc::close(self.kq); libc::close(self.fd) };
    }
}

/// `--dump`: read one PRESSURE_GET snapshot and print every jail (jid, name,
/// RSS, full PSI), then exit. Verifies the kernel's per-jail telemetry and is
/// the operator's window onto what memfed/memoryd see. Run as root on the host
/// (or jailed with /dev/pressure granted).
fn dump_snapshot() {
    let pkq = match PressureKq::new(4000, None) {
        Some(k) => k,
        None => { eprintln!("memoryd --dump: cannot open /dev/pressure"); std::process::exit(1); }
    };
    let snap = match pkq.snapshot() {
        Some(s) => s,
        None => { eprintln!("memoryd --dump: PRESSURE_GET failed (kernel/struct mismatch?)"); std::process::exit(2); }
    };
    println!("global: some_avg10={}bp full_avg10={}bp nstalled={} njails={}",
        snap.some_avg10, snap.full_avg10, snap.nstalled, snap.njails);
    for i in 0..(snap.njails as usize).min(PRESSURE_MAX_JAILS) {
        let j = &snap.jails[i];
        let end = j.name.iter().position(|&b| b == 0).unwrap_or(j.name.len());
        let name = String::from_utf8_lossy(&j.name[..end]);
        println!("  jid={:<4} name={:<26} rss={}MB full_avg10={}bp full_ns={}",
            j.jid, name, j.memoryuse / (1024 * 1024), j.full_avg10, j.full_ns);
    }
}

fn main() {
    if has("--dump") { dump_snapshot(); return; }
    let armed = has("--arm");
    let trip = arg("--trip", "80").parse::<f64>().unwrap_or(80.0);
    let free_floor = arg("--free-floor", "256").parse::<u64>().unwrap_or(256);
    // `full` avg10 % above which the system is thrashing (the primary gate when the
    // kernel exposes PSI `full`). full = nothing progressing because the workload is
    // blocked on memory — a true thrash signal, no free-floor heuristic needed.
    let full_trip = arg("--full-trip", "40").parse::<f64>().unwrap_or(40.0);
    let registry = arg("--registry", "/var/run/memoryd/members");
    // Posture: an explicit --posture pins it; otherwise FOLLOW the live system
    // power posture (kern.sched.power_policy) so the one knob spans memory too.
    let fixed_posture: Option<u32> = if has("--posture") {
        Some(arg("--posture", "5").parse::<u32>().unwrap_or(5).min(10))
    } else {
        None
    };

    let (wake_r, wake_w) = nonblock_wake_pipe();
    let gm_state = Arc::new(Mutex::new(GameModeState::default()));
    spawn_status_subscriber(status_sock_path(), Arc::clone(&gm_state), wake_w);

    let have_full = full_avg10_pct().is_some();
    // Edge-trigger when the kernel exposes `full` (the trip is on full_avg10, which
    // is exactly what /dev/pressure fires on). Without `full` the gate is some+free,
    // which the trigger does not track, so fall back to the 1 s poll.
    let pkq = if have_full { PressureKq::new((full_trip * 100.0) as i64, wake_r) } else { None };
    eprintln!(
        "memoryd: {} | thrash = {} | wakeup = {} | posture {} | cascade TRIM->EXIT->KILL | registry {}",
        if armed { "ARMED" } else { "dry-run" },
        if have_full { format!("full_avg10>={:.0}% (PSI full)", full_trip) }
        else { format!("avg10>={:.0}% & free<={}MB (some+free fallback)", trip, free_floor) },
        if pkq.is_some() { "kqueue edge (/dev/pressure, 0-wakeup idle)" } else { "1s poll" },
        match fixed_posture { Some(p) => format!("pinned {}", p), None => "FOLLOW kern.sched.power_policy".into() },
        registry
    );

    // --broker <sock>: reap through portcullisd -> jaild (the jailed governor can't
    // signal across jail PID namespaces, so it brokers). Default = direct kill (the
    // v1 host-side bring-up). A victim without a jail name falls back to direct kill.
    let broker: Option<String> = has("--broker")
        .then(|| arg("--broker", "/atrium/sockets/portcullis.sock"));
    eprintln!("memoryd: act = {}",
        match &broker {
            Some(s) => format!("broker via portcullisd {s} (jailed-governor path)"),
            None => "direct kill(2) (v1 host-side)".into(),
        });
    let signal = |pid: i32, jail: Option<&str>, sig: i32| -> i32 {
        if !armed {
            return 0;
        }
        match (&broker, jail) {
            (Some(sock), Some(j)) => broker_reap(sock, j, gov_signal(sig)),
            _ if pid <= 0 => -1,
            _ => {
                // SAFETY: `pid > 0` ensures `kill` only targets that single process.
                unsafe { libc::kill(pid, sig) }
            }
        }
    };
    let dry = |s: &str| if armed { format!(" {}", s) } else { format!(" [dry-run:{}]", s) };

    let mut thrash_run = 0u32;
    let mut pending: Option<Pending> = None;
    let mut prev_jail_full: std::collections::HashMap<i32, u64> = std::collections::HashMap::new();
    let mut last_pretrim_gen = 0u64;
    let phys_mib = physmem_mib();
    loop {
        // Primary read path: one PRESSURE_GET ioctl on /dev/pressure delivers the
        // whole state (global + per-jail) — the jailed governor never touches a host
        // sysctl. Fall back to the sysctls when the device snapshot is unavailable
        // (older kernel, or /dev/pressure not in the ruleset).
        let snap = pkq.as_ref().and_then(|kq| kq.snapshot());
        let avg10 = snap.as_ref().map_or_else(avg10_pct, |s| s.some_avg10 as f64 / 100.0);
        let full = match &snap {
            Some(s) => Some(s.full_avg10 as f64 / 100.0),
            None => full_avg10_pct(),
        };
        let free = free_mib(); // not pressure data — always a vm stat
        let nstalled = snap.as_ref().map_or_else(
            || sysctl_i32("kern.pressure.memory.nstalled").unwrap_or(0),
            |s| s.nstalled);
        let members = read_members(&registry);
        let gm_snap = {
            gm_state.lock().unwrap_or_else(|e| e.into_inner()).clone()
        };
        if gm_snap.active && gm_snap.lease_gen != last_pretrim_gen {
            last_pretrim_gen = gm_snap.lease_gen;
            if below_pretrim_watermark(free, phys_mib) {
                for m in pretrim_candidates(&members, &gm_snap.exempt_jails) {
                    let r = signal(m.pid, m.jail.as_deref(), libc::SIGINFO);
                    eprintln!(
                        "GAME_MODE PRE-TRIM pid={} tier={} name={} jail={:?} -> SIGINFO{}",
                        m.pid, m.tier, m.name, m.jail, dry(&format!("rc={r}"))
                    );
                }
            }
        }
        // The culprit jail = the one whose per-jail `full` climbed most since the
        // last tick (locally stalled, not merely RAM-hungry). Used only to bias the
        // within-tier tie-break — tier still dominates. None if no jail is thrashing.
        let cur_jail_full = match &snap {
            Some(s) => s.jails[..(s.njails as usize).min(PRESSURE_MAX_JAILS)].iter()
                .map(|j| (j.jid, j.full_ns)).collect(),
            None => jail_full_ns(),
        };
        let culprit: Option<i32> = cur_jail_full.iter()
            .map(|(&jid, &f)| (jid, f.saturating_sub(*prev_jail_full.get(&jid).unwrap_or(&0))))
            .filter(|&(_, delta)| delta > 0)
            .max_by_key(|&(_, delta)| delta)
            .map(|(jid, _)| jid);
        prev_jail_full = cur_jail_full;
        // Thrash gate = sustained-thrash confirmation AND still-stalled-right-now.
        // PSI `full` (when present) is the sustained signal — but it's a 10s decaying
        // average that LAGS, so on its own it keeps firing after pressure clears and
        // would reap innocents during the decay tail. Gate it with `nstalled > 0`
        // (instantaneous: zero the moment nobody is blocked) so reaping stops the
        // instant a kill relieves the pressure. Fallback (no `full`) = some+free-floor.
        let thrash = match full {
            Some(f) => f >= full_trip && nstalled > 0,
            None => avg10 >= trip && free <= free_floor,
        };
        // Re-read the posture each tick so a runtime change to kern.sched.power_policy
        // adapts memory reclaim live, in lock-step with CPU/GPU/display.
        let posture = fixed_posture.unwrap_or_else(live_posture);
        let tolerance = 1 + posture; // sustained thrash seconds before acting
        let grace = Duration::from_secs((1 + posture / 2) as u64); // per-tier escalation window

        match pending.take() {
            Some(mut p) => {
                if !alive(p.pid) {
                    eprintln!("RESOLVED pid={} tier={} name={} exited at {}", p.pid, p.tier, p.name, p.stage.label());
                    thrash_run = 0;
                } else if p.stage == Stage::Kill {
                    // SIGKILL sent; await teardown without re-signalling (the guard).
                    eprintln!("avg10={:.1}% free={}MB n={} awaiting-death pid={}", avg10, free, nstalled, p.pid);
                    pending = Some(p);
                } else if !thrash {
                    // pressure relieved at this tier — the cheapest sufficient action
                    // won (a TRIM that freed enough never has to become an EXIT/KILL).
                    eprintln!("SPARE pid={} tier={} name={} pressure cleared after {} — no escalation",
                        p.pid, p.tier, p.name, p.stage.label());
                    thrash_run = 0;
                } else if p.since.elapsed() >= grace {
                    match p.stage {
                        Stage::Trim => {
                            let r = signal(p.pid, p.jail.as_deref(), libc::SIGTERM);
                            eprintln!("ESCALATE pid={} tier={} name={} trim insufficient -> EXIT(SIGTERM){}",
                                p.pid, p.tier, p.name, dry(&format!("rc={}", r)));
                            p.stage = Stage::Exit;
                        }
                        Stage::Exit => {
                            let r = signal(p.pid, p.jail.as_deref(), libc::SIGKILL);
                            eprintln!("ESCALATE pid={} tier={} name={} ignored SIGTERM -> KILL(SIGKILL){}",
                                p.pid, p.tier, p.name, dry(&format!("rc={}", r)));
                            p.stage = Stage::Kill;
                        }
                        Stage::Kill => {}
                    }
                    p.since = Instant::now();
                    pending = Some(p);
                } else {
                    eprintln!("avg10={:.1}% free={}MB n={} await pid={} at {} ({:.0}s/{}s)",
                        avg10, free, nstalled, p.pid, p.stage.label(), p.since.elapsed().as_secs_f64(), grace.as_secs());
                    pending = Some(p);
                }
            }
            None => {
                if thrash { thrash_run += 1 } else { thrash_run = 0 }
                let fulls = full.map(|f| format!("{:.1}%", f)).unwrap_or_else(|| "n/a".into());
                eprintln!("full={} some={:.1}% free={}MB nstalled={} members={} culprit={:?} posture={}(tol {}s) thrash_run={}{}",
                    fulls, avg10, free, nstalled, members.len(), culprit, posture, tolerance, thrash_run, if thrash { " [THRASH]" } else { "" });
                if thrash_run >= tolerance {
                    let physical_oom = free <= free_floor.min(128);
                    // Spec §6.2: notify `gpu-brokerd` on sustained pressure so
                    // background GPU memory is reclaimed cooperatively before
                    // escalating to a jail kill (fail-open if broker absent).
                    if armed {
                        let level = if physical_oom { 2 } else { 1 };
                        notify_gpu_broker_pressure(level, 256 * 1024 * 1024);
                    }
                    let exempt = if gm_snap.active { &gm_snap.exempt_jails[..] } else { &[] };
                    if let Some(v) = select_victim(&members, culprit, exempt, physical_oom, |pid| rss_kb(pid)).cloned() {
                        let min_tier = v.tier;
                        let culprit_in_tier = culprit.is_some()
                            && v.jid == culprit;
                        if culprit_in_tier {
                            eprintln!("ATTRIBUTION culprit jail {} (highest per-jail full delta); biasing the tier-{} tie-break toward it",
                                culprit.unwrap(), min_tier);
                        }
                        let oom = members.iter().max_by_key(|m| rss_kb(m.pid)).unwrap();
                        eprintln!("DECISION lmkd-tier vs largest-RSS-OOM: kernel OOM would kill {}(t{}, {}MB); memoryd sheds {}(t{}, {}MB) — sparing the foreground",
                            oom.name, oom.tier, mib(rss_kb(oom.pid)), v.name, v.tier, mib(rss_kb(v.pid)));
                        let r = signal(v.pid, v.jail.as_deref(), libc::SIGINFO);
                        eprintln!("REAP pid={} tier={} name={} -> TRIM(SIGINFO, shed-not-die){}",
                            v.pid, v.tier, v.name, dry(&format!("rc={}", r)));
                        pending = Some(Pending { pid: v.pid, tier: v.tier, name: v.name.clone(), jail: v.jail.clone(), stage: Stage::Trim, since: Instant::now() });
                        thrash_run = 0;
                    } else if !members.is_empty() {
                        eprintln!("thrash but all live members are Tier U0 Game Mode exempt (no physical OOM)");
                    } else {
                        eprintln!("thrash but no registered members to shed");
                    }
                }
            }
        }
        // Next tick. When idle (nothing in flight, no thrash accumulating), block on
        // the kernel pressure edge — zero wakeups until pressure crosses the trip.
        // While managing a victim or counting toward tolerance, keep the 1 s cadence
        // (the kernel re-KNOTEs each second of sustained pressure anyway, but the
        // timeout also covers a victim that dies while `full` has dipped below trip).
        match &pkq {
            Some(kq) if pending.is_none() && thrash_run == 0 => kq.wait(None),
            Some(kq) => kq.wait(Some(Duration::from_secs(1))),
            None => sleep(Duration::from_secs(1)),
        }
    }
}

const DEFAULT_STATUS_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
const MAX_STATUS_FRAME_BYTES: usize = 16 * 1024;
const STATUS_READ_TIMEOUT: Duration = Duration::from_secs(2);

fn status_sock_path() -> PathBuf {
    match std::env::var("MODERAMEN_STATUS_SOCK") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => PathBuf::from(DEFAULT_STATUS_SOCK),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct StatusSnapshot {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    game_jail: Option<(String, u64)>,
    #[serde(default)]
    worker_jails: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GameModeState {
    active: bool,
    exempt_jails: Vec<(String, u64)>,
    lease_gen: u64,
}

impl GameModeState {
    fn apply_snapshot(&mut self, snap: StatusSnapshot) -> bool {
        let mut next_exempt = Vec::new();
        if snap.active {
            if let Some(gj) = snap.game_jail.clone() {
                next_exempt.push(gj);
            }
            next_exempt.extend(snap.worker_jails);
        }
        let entered = snap.active
            && (!self.active
                || next_exempt.first() != self.exempt_jails.first());
        self.active = snap.active;
        self.exempt_jails = next_exempt;
        if entered {
            self.lease_gen = self.lease_gen.wrapping_add(1);
        }
        entered
    }

    fn reset_fail_open(&mut self) {
        self.active = false;
        self.exempt_jails.clear();
    }
}

fn below_pretrim_watermark(free: u64, phys_mib: u64) -> bool {
    free < 1024 || (phys_mib > 0 && free * 100 < phys_mib * 15)
}

fn is_exempt_member(m: &Member, exempt: &[(String, u64)]) -> bool {
    m.jail
        .as_deref()
        .is_some_and(|jname| exempt.iter().any(|(name, _)| name == jname))
}

fn pretrim_candidates<'a>(members: &'a [Member], exempt: &[(String, u64)]) -> Vec<&'a Member> {
    let Some(min_tier) = members
        .iter()
        .filter(|m| !is_exempt_member(m, exempt))
        .map(|m| m.tier)
        .min()
    else {
        return Vec::new();
    };
    members
        .iter()
        .filter(|m| !is_exempt_member(m, exempt) && m.tier == min_tier)
        .collect()
}

fn select_victim<'a, F>(
    members: &'a [Member],
    culprit: Option<i32>,
    exempt: &[(String, u64)],
    physical_oom: bool,
    mut rss_fn: F,
) -> Option<&'a Member>
where
    F: FnMut(i32) -> u64,
{
    let non_exempt: Vec<&'a Member> = members
        .iter()
        .filter(|m| !is_exempt_member(m, exempt))
        .collect();
    let pool: Vec<&'a Member> = if !non_exempt.is_empty() {
        non_exempt
    } else if physical_oom {
        members.iter().collect()
    } else {
        return None;
    };
    let min_tier = pool.iter().map(|m| m.tier).min()?;
    let culprit_in_tier = culprit.is_some()
        && pool.iter().any(|m| m.tier == min_tier && m.jid == culprit);
    pool.into_iter()
        .filter(|m| m.tier == min_tier && (!culprit_in_tier || m.jid == culprit))
        .max_by_key(|m| rss_fn(m.pid))
}

/// One read attempt on `moderamend-status.sock`.
#[derive(Debug)]
enum StatusRead {
    /// A complete, validated snapshot.
    Frame(StatusSnapshot),
    /// The idle timeout elapsed on a frame boundary with zero bytes read.
    /// `moderamend` publishes only on state change, so silence is normal and
    /// the last snapshot stays authoritative.
    IdleTimeout,
    /// The peer closed the connection on a frame boundary.
    Eof,
}

/// A byte source whose per-read timeout can be changed, so a frame that has
/// started must finish within one bounded deadline.
trait TimedRead: Read {
    fn set_read_timeout_for(&mut self, t: Duration) -> std::io::Result<()>;
}

impl TimedRead for UnixStream {
    fn set_read_timeout_for(&mut self, t: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(t))
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Fill `buf` before `deadline`; running out of time, EOF, or any error is `Err`.
fn read_exact_by<R: TimedRead>(r: &mut R, mut buf: &mut [u8], deadline: Instant) -> std::io::Result<()> {
    while !buf.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "status frame not completed within its deadline",
            ));
        }
        r.set_read_timeout_for(remaining)?;
        match r.read(buf) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "status peer closed mid-frame",
                ))
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read one status frame. Waiting for the first header byte may time out
/// (`IdleTimeout`, state kept); once a byte has arrived the rest of the frame
/// must arrive within `timeout` or the read is an error (caller fails open).
fn read_status_frame<R: TimedRead>(r: &mut R, timeout: Duration) -> std::io::Result<StatusRead> {
    r.set_read_timeout_for(timeout)?;
    let mut hdr = [0u8; 4];
    let first = loop {
        match r.read(&mut hdr) {
            Ok(0) => return Ok(StatusRead::Eof),
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => return Ok(StatusRead::IdleTimeout),
            Err(e) => return Err(e),
        }
    };
    let deadline = Instant::now() + timeout;
    if first < hdr.len() {
        read_exact_by(r, &mut hdr[first..], deadline)?;
    }
    let len = usize::try_from(u32::from_le_bytes(hdr)).unwrap_or(usize::MAX);
    if len == 0 || len > MAX_STATUS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("status frame length {len} out of 1..={MAX_STATUS_FRAME_BYTES}"),
        ));
    }
    let mut body = vec![0u8; len];
    read_exact_by(r, &mut body, deadline)?;
    let snap = serde_json::from_slice::<StatusSnapshot>(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(StatusRead::Frame(snap))
}

fn nonblock_wake_pipe() -> (Option<OwnedFd>, Option<OwnedFd>) {
    let mut fds = [-1i32; 2];
    // SAFETY: fds points to a 2-element i32 array for pipe().
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return (None, None);
    }
    for fd in fds {
        // SAFETY: fd was just returned open by pipe().
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
            let fd_fl = libc::fcntl(fd, libc::F_GETFD);
            if fd_fl >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, fd_fl | libc::FD_CLOEXEC);
            }
        }
    }
    // SAFETY: fds[0] and fds[1] are valid newly opened descriptors.
    unsafe { (Some(OwnedFd::from_raw_fd(fds[0])), Some(OwnedFd::from_raw_fd(fds[1]))) }
}

fn wake_loop(wake_w: Option<&OwnedFd>) {
    if let Some(w) = wake_w {
        let b = [1u8; 1];
        // SAFETY: non-blocking write of 1 byte to wake kqueue waiter.
        let _ = unsafe { libc::write(w.as_raw_fd(), b.as_ptr().cast(), 1) };
    }
}

fn run_status_connection(
    stream: UnixStream,
    state: &Mutex<GameModeState>,
    wake_w: Option<&OwnedFd>,
) {
    run_status_connection_with_timeout(stream, state, wake_w, STATUS_READ_TIMEOUT);
}

/// Follow `moderamend-status.sock` until EOF or a protocol/I-O error, then
/// fail open (drop every Tier U0 exemption). An idle connection keeps the
/// last snapshot; a frame that stalls part-way fails open.
fn run_status_connection_with_timeout(
    mut stream: UnixStream,
    state: &Mutex<GameModeState>,
    wake_w: Option<&OwnedFd>,
    timeout: Duration,
) {
    loop {
        match read_status_frame(&mut stream, timeout) {
            Ok(StatusRead::Frame(snap)) => {
                let entered = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.apply_snapshot(snap)
                };
                if entered {
                    wake_loop(wake_w);
                }
            }
            Ok(StatusRead::IdleTimeout) => {}
            Ok(StatusRead::Eof) | Err(_) => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.reset_fail_open();
                return;
            }
        }
    }
}

fn spawn_status_subscriber(
    sock: PathBuf,
    state: Arc<Mutex<GameModeState>>,
    wake_w: Option<OwnedFd>,
) {
    std::thread::spawn(move || loop {
        match UnixStream::connect(&sock) {
            Ok(stream) => {
                run_status_connection(stream, &state, wake_w.as_ref());
            }
            Err(_) => {
                state.lock().unwrap_or_else(|e| e.into_inner()).reset_fail_open();
            }
        }
        sleep(Duration::from_millis(500));
    });
}

#[cfg(test)]
mod gamemode_tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    fn member(pid: i32, tier: i32, name: &str, jail: Option<&str>) -> Member {
        Member {
            pid,
            tier,
            name: name.into(),
            jid: None,
            jail: jail.map(str::to_string),
        }
    }

    #[test]
    fn tier_u0_exempts_game_and_workers_until_physical_oom() {
        let members = vec![
            member(101, 100, "game", Some("app-game--0")),
            member(102, 100, "game-worker", Some("w-dec-101-1")),
            member(201, 200, "bg-app", Some("app-bg--0")),
        ];
        let exempt = vec![
            ("app-game--0".into(), 11),
            ("w-dec-101-1".into(), 12),
        ];

        // Even though game + worker have lower tier (100 < 200), non-OOM thrash must pick bg-app!
        let v = select_victim(&members, None, &exempt, false, |pid| pid as u64 * 1024).unwrap();
        assert_eq!(v.pid, 201);

        // If ONLY exempt members exist and not physical OOM, select_victim returns None.
        let only_u0 = &members[..2];
        assert!(select_victim(only_u0, None, &exempt, false, |pid| pid as u64).is_none());

        // Under physical OOM with zero non-exempt left, fallback may shed.
        assert!(select_victim(only_u0, None, &exempt, true, |pid| pid as u64).is_some());
    }

    #[test]
    fn pretrim_targets_lowest_non_exempt_tier_when_below_watermark() {
        assert!(below_pretrim_watermark(900, 16384));
        assert!(below_pretrim_watermark(1500, 16384)); // < 15% of 16 GiB (2457 MiB)
        assert!(!below_pretrim_watermark(4096, 16384));

        let members = vec![
            member(1, 50, "game", Some("app-game--0")),
            member(2, 100, "bg-tab", Some("app-bg--1")),
            member(3, 500, "fg-music", Some("app-music--0")),
        ];
        let exempt = vec![("app-game--0".into(), 7)];
        let cands = pretrim_candidates(&members, &exempt);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].pid, 2);
    }

    #[test]
    fn status_subscriber_parses_frames_and_resets_fail_open_on_eof() {
        let dir = std::env::temp_dir().join(format!("memoryd-gm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("status.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let state = Arc::new(Mutex::new(GameModeState::default()));
        let t_server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let msg = serde_json::to_vec(&StatusSnapshot {
                active: true,
                owner: Some("ada".into()),
                game_jail: Some(("app-game--0".into(), 5)),
                worker_jails: vec![("w-game-1".into(), 6)],
            })
            .unwrap();
            conn.write_all(&(msg.len() as u32).to_le_bytes()).unwrap();
            conn.write_all(&msg).unwrap();
            conn.flush().unwrap();
            // Brief wait before closing to let client observe active state.
            std::thread::sleep(Duration::from_millis(80));
            drop(conn);
        });

        let stream = UnixStream::connect(&sock).unwrap();
        let st_clone = Arc::clone(&state);
        let h_client = std::thread::spawn(move || run_status_connection(stream, &st_clone, None));
        std::thread::sleep(Duration::from_millis(30));
        {
            let st = state.lock().unwrap();
            assert!(st.active);
            assert_eq!(st.lease_gen, 1);
            assert_eq!(st.exempt_jails.len(), 2);
        }
        t_server.join().unwrap();
        h_client.join().unwrap();
        let st = state.lock().unwrap();
        assert!(!st.active, "EOF must fail open and drop Game Mode exemptions");
        assert!(st.exempt_jails.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn active_frame(game: &str, gen: u64) -> Vec<u8> {
        let msg = serde_json::to_vec(&StatusSnapshot {
            active: true,
            owner: Some("alice".into()),
            game_jail: Some((game.into(), gen)),
            worker_jails: vec![("w-game-1".into(), gen + 1)],
        })
        .unwrap();
        let mut out = (msg.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&msg);
        out
    }

    const TEST_TIMEOUT: Duration = Duration::from_millis(50);

    fn spawn_client(
        state: &Arc<Mutex<GameModeState>>,
    ) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (peer, ours) = UnixStream::pair().unwrap();
        let st = Arc::clone(state);
        let h = std::thread::spawn(move || {
            run_status_connection_with_timeout(ours, &st, None, TEST_TIMEOUT)
        });
        (peer, h)
    }

    fn wait_until<F: Fn() -> bool>(f: F, limit: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < limit {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    #[test]
    fn idle_silent_status_peer_keeps_active_past_read_timeout() {
        let state = Arc::new(Mutex::new(GameModeState::default()));
        let (mut peer, h) = spawn_client(&state);

        peer.write_all(&active_frame("app-game--0", 5)).unwrap();
        assert!(wait_until(|| state.lock().unwrap().active, Duration::from_secs(2)));

        // Stay silent for more than 3x the read timeout, sampling throughout.
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(180) {
            {
                let st = state.lock().unwrap();
                assert!(st.active, "idle peer must not drop the Tier U0 exemption");
                assert_eq!(st.exempt_jails.len(), 2);
                assert_eq!(st.lease_gen, 1);
            }
            assert!(!h.is_finished(), "reader must keep following an idle connection");
            std::thread::sleep(Duration::from_millis(10));
        }

        // The stream is still in frame sync: a new lease after the silence is applied.
        peer.write_all(&active_frame("app-game--1", 9)).unwrap();
        assert!(wait_until(|| state.lock().unwrap().lease_gen == 2, Duration::from_secs(2)));
        assert!(state.lock().unwrap().active);

        // EOF fails open promptly.
        let t_close = Instant::now();
        drop(peer);
        h.join().unwrap();
        assert!(t_close.elapsed() < Duration::from_millis(500));
        let st = state.lock().unwrap();
        assert!(!st.active, "EOF must fail open");
        assert!(st.exempt_jails.is_empty());
    }

    #[test]
    fn partial_frame_timeout_fails_open() {
        let state = Arc::new(Mutex::new(GameModeState::default()));
        let (mut peer, h) = spawn_client(&state);

        peer.write_all(&active_frame("app-game--0", 5)).unwrap();
        assert!(wait_until(|| state.lock().unwrap().active, Duration::from_secs(2)));

        // Start a header, then stall past the timeout while keeping the socket open.
        let next = active_frame("app-game--1", 9);
        let t0 = Instant::now();
        peer.write_all(&next[..2]).unwrap();
        assert!(
            wait_until(|| h.is_finished(), Duration::from_millis(500)),
            "a stalled partial header must end the connection"
        );
        assert!(t0.elapsed() < Duration::from_millis(500));
        h.join().unwrap();
        let st = state.lock().unwrap();
        assert!(!st.active, "partial-frame timeout must fail open");
        assert!(st.exempt_jails.is_empty());
        drop(peer);
    }

    #[test]
    fn trickled_frame_exceeding_frame_deadline_fails_open() {
        let state = Arc::new(Mutex::new(GameModeState::default()));
        let (mut peer, h) = spawn_client(&state);

        peer.write_all(&active_frame("app-game--0", 5)).unwrap();
        assert!(wait_until(|| state.lock().unwrap().active, Duration::from_secs(2)));

        // One byte every 20 ms: each read beats the 50 ms timeout, but the
        // whole frame cannot finish inside one 50 ms frame deadline.
        let next = active_frame("app-game--1", 9);
        let t0 = Instant::now();
        for b in &next {
            if h.is_finished() || peer.write_all(std::slice::from_ref(b)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            wait_until(|| h.is_finished(), Duration::from_millis(500)),
            "a trickled frame must hit the frame deadline"
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "deadline bounds the whole frame");
        h.join().unwrap();
        let st = state.lock().unwrap();
        assert!(!st.active, "trickled frame must fail open");
        assert_eq!(st.lease_gen, 1, "the trickled frame must never be applied");
        drop(peer);
    }

    #[test]
    fn pressure_slot_cap_guard_detects_saturation() {
        PRESSURE_SATURATED_WARNED.store(false, Ordering::Relaxed);
        assert!(!check_pressure_saturation(15));
        assert!(check_pressure_saturation(16));
        assert!(!check_pressure_saturation(2));
    }

    #[test]
    fn read_members_rejects_nonpositive_pids() {
        let dir = std::env::temp_dir().join(format!("memoryd-members-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("members");
        let self_pid = std::process::id();
        std::fs::write(
            &path,
            format!("0 100 zero\n-1 100 all\n-42 100 pgrp\n{self_pid} 200 self 7 jail-a\n"),
        )
        .unwrap();
        let members = read_members(path.to_str().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].pid, self_pid as i32);
        assert_eq!(members[0].name, "self");
        assert!(!alive(0));
        assert!(!alive(-1));
    }
}

/// Converts free page count and page size to MiB, rejecting non-positive sysctl values without overflow.
#[inline]
const fn checked_free_mib(pages: i32, page_size: i32) -> u64 {
    if pages <= 0 || page_size <= 0 {
        return 0;
    }
    (pages as u64).saturating_mul(page_size as u64) / (1024 * 1024)
}

/// Clamps raw power posture sysctl into `[0, 10]`.
#[inline]
const fn clamp_power_posture(raw: i32) -> u32 {
    if raw <= 0 {
        0
    } else if raw >= 10 {
        10
    } else {
        raw as u32
    }
}

/// Rejects zero or negative PIDs so `kill(0, sig)` / `kill(-1, sig)` are impossible.
#[inline]
const fn is_valid_member_pid(pid: i32) -> bool {
    pid > 0
}

#[cfg(test)]
mod w22_tests {
    use super::*;

    #[test]
    fn free_mib_posture_and_pid_guards() {
        assert_eq!(checked_free_mib(-1, 4096), 0);
        assert_eq!(checked_free_mib(1024, 0), 0);
        assert_eq!(checked_free_mib(1024, 4096), 4);
        assert_eq!(checked_free_mib(i32::MAX, i32::MAX), ((i32::MAX as u64) * (i32::MAX as u64)) / (1024 * 1024));
        assert_eq!(clamp_power_posture(-5), 0);
        assert_eq!(clamp_power_posture(5), 5);
        assert_eq!(clamp_power_posture(99), 10);
        assert!(!is_valid_member_pid(0));
        assert!(!is_valid_member_pid(-42));
        assert!(is_valid_member_pid(1234));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_checked_free_mib() {
        let pages: i32 = kani::any();
        let page_size: i32 = kani::any();
        let mib = checked_free_mib(pages, page_size);
        if pages <= 0 || page_size <= 0 {
            assert_eq!(mib, 0);
        }
    }

    #[kani::proof]
    fn verify_clamp_power_posture() {
        let raw: i32 = kani::any();
        let p = clamp_power_posture(raw);
        assert!(p <= 10);
    }

    #[kani::proof]
    fn verify_is_valid_member_pid() {
        let pid: i32 = kani::any();
        assert_eq!(is_valid_member_pid(pid), pid > 0);
    }
}
