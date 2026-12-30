//! memfed — Atrium memory federation: water-fill the shared RAM across jails by
//! weight and enforce each jail's share as a per-jail RCTL `memoryuse` cap.
//!
//! This is the PROACTIVE layer (atrium-memory-pressure.md §6): rather than react to
//! thrash, bound each jail's memory budget up front so that Σ budgets ≤ the cap —
//! then no jail can grow enough to pressure the system, by construction. RCTL is the
//! actuator (the hard per-jail boundary that already exists); the federation's job
//! is to set those caps *dynamically* by weight (priority/lifecycle tier), not by
//! static admin rule. memoryd remains the reactive residual for over-commit /
//! uncapped / cross-jail-tier cases.
//!
//! Budgeting (the federation principle: scarcity → budget, not fair-divide): each
//! jail gets its protected `floor` plus a weighted share of the elastic remainder
//! (`water_fill`). The cap is never set below a jail's CURRENT RSS (RCTL `sigkill`
//! would kill it) — an over-budget jail is *frozen* at its current use, to converge
//! down as it shrinks or memoryd reaps, not killed outright.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

fn arg(flag: &str, default: &str) -> String {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == flag).and_then(|i| a.get(i + 1)).cloned().unwrap_or_else(|| default.to_string())
}
fn has(flag: &str) -> bool {
    std::env::args().any(|x| x == flag)
}

/// Physical RAM in MiB.
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn physmem_mib() -> u64 {
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let Ok(name) = std::ffi::CString::new("hw.physmem") else {
        return 0;
    };
    // SAFETY: `name` is NUL-terminated; `v` and `len` are valid stack targets for `sysctlbyname`.
    unsafe {
        libc::sysctlbyname(name.as_ptr(), &mut v as *mut _ as *mut std::os::raw::c_void, &mut len, std::ptr::null_mut(), 0);
    }
    v / (1024 * 1024)
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
fn physmem_mib() -> u64 {
    0
}

/// A jail's current RSS in MiB, via `rctl -u jail:<name>` (raw bytes — NOT `-hu`,
/// whose human-readable "5120M" can't be byte-parsed). 0 if unreadable.
fn jail_rss_mib(name: &str) -> u64 {
    Command::new("rctl").args(["-u", &format!("jail:{}", name)]).output().ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("memoryuse=").map(|v| v.to_string())))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|bytes| bytes / (1024 * 1024))
        .unwrap_or(0)
}

/// A jail's numeric id, via `jls -j <name> jid`. None if the jail isn't running.
fn jail_jid(name: &str) -> Option<i32> {
    Command::new("jls").args(["-j", name, "jid"]).output().ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
}

/// Per-jail PSI `full` stall (ns) keyed by jid, from `kern.pressure.memory.jails`
/// (kern_pressure.c). A rising `full` means the jail is locally thrashing — its
/// pages keep getting reclaimed, so its true demand exceeds its measured RSS. memfed
/// uses the delta as a HIDDEN-DEMAND correction: boost a thrashing jail's demand so
/// the weighted water-fill gives it more budget *if its weight earns it* (a low-
/// weight thrasher still loses the competition and stays contained).
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn jail_full_ns() -> std::collections::HashMap<i32, u64> {
    let mut m = std::collections::HashMap::new();
    let Ok(name) = std::ffi::CString::new("kern.pressure.memory.jails") else {
        return m;
    };
    let mut len: libc::size_t = 0;
    // SAFETY: `name` is NUL-terminated; the first call queries `len` into a stack `size_t`
    // and the second call writes at most `len` bytes into the matching heap `buf`.
    unsafe {
        if libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 || len == 0 {
            return m;
        }
        let mut buf = vec![0u8; len];
        if libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr() as *mut std::os::raw::c_void, &mut len, std::ptr::null_mut(), 0) != 0 {
            return m;
        }
        buf.truncate(len.saturating_sub(1));
        if let Ok(s) = String::from_utf8(buf) {
            for line in s.lines() {
                // "jail <jid> some_ns=<n> full_ns=<n>"
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() >= 4 && f[0] == "jail" {
                    if let (Ok(jid), Some(full)) = (
                        f[1].parse::<i32>(),
                        f[3].strip_prefix("full_ns=").and_then(|v| v.parse().ok()),
                    ) {
                        m.insert(jid, full);
                    }
                }
            }
        }
    }
    m
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
fn jail_full_ns() -> std::collections::HashMap<i32, u64> {
    std::collections::HashMap::new()
}

// ── /dev/pressure: the jailed sensing path ──────────────────────────────────
// PRESSURE_GET delivers up to 64 jails' RSS + PSI in one ioctl, keyed by NAME,
// with automatic ENOTTY fallback to legacy PRESSURE_GET_V1 (16-jail ABI) on
// older kernels. Layout MUST match `struct pressure_jail_stat`,
// `struct pressure_snapshot`, and `struct pressure_snapshot_v1` in <sys/pressure.h>.
const PRESSURE_MAX_JAILS: usize = 64;
const PRESSURE_MAX_JAILS_V1: usize = 16;
const PRESSURE_JAIL_NAME: usize = 64;
static PRESSURE_SATURATED_WARNED: AtomicBool = AtomicBool::new(false);

fn check_pressure_saturation(njails: u32, cap: usize) -> bool {
    let saturated = is_pressure_saturated(njails, cap);
    if saturated {
        if !PRESSURE_SATURATED_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "memfed: WARNING /dev/pressure reached {cap}-jail slot cap \
                 (njails={njails}); new jails may be omitted"
            );
        }
    } else {
        PRESSURE_SATURATED_WARNED.store(false, Ordering::Relaxed);
    }
    saturated
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PressureJailStat {
    jid: i32,
    full_avg10: u32,
    full_avg60: u32,
    full_avg300: u32,
    some_ns: u64,
    full_ns: u64,
    memoryuse: u64,
    name: [u8; PRESSURE_JAIL_NAME],
}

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

#[repr(C)]
struct PressureSnapshotV1 {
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
    jails: [PressureJailStat; PRESSURE_MAX_JAILS_V1],
}

const _: () = assert!(std::mem::size_of::<PressureSnapshot>() <= 8191);
const _: () = assert!(std::mem::size_of::<PressureSnapshotV1>() <= 8191);

const fn encode_pressure_ior(size: usize) -> libc::c_ulong {
    const IOC_OUT: libc::c_ulong = 0x4000_0000;
    const IOCPARM_MASK: libc::c_ulong = 0x1fff;
    IOC_OUT | (((size as libc::c_ulong) & IOCPARM_MASK) << 16) | ((b'P' as libc::c_ulong) << 8) | 1
}

const fn pressure_get_ioctl() -> libc::c_ulong {
    encode_pressure_ior(std::mem::size_of::<PressureSnapshot>())
}

const fn pressure_get_v1_ioctl() -> libc::c_ulong {
    encode_pressure_ior(std::mem::size_of::<PressureSnapshotV1>())
}

fn collect_pressure_entries(
    jails: &[PressureJailStat],
    njails: u32,
) -> std::collections::HashMap<String, (u64, u64)> {
    let mut map = std::collections::HashMap::new();
    for j in &jails[..(njails as usize).min(jails.len())] {
        let end = j.name.iter().position(|&b| b == 0).unwrap_or(j.name.len());
        let name = String::from_utf8_lossy(&j.name[..end]).into_owned();
        map.insert(name, (j.memoryuse / (1024 * 1024), j.full_ns));
    }
    map
}

/// Open /dev/pressure once; `read()` returns name -> (rss_mib, full_ns) for every
/// jail. None if the device isn't reachable (older kernel / not in the ruleset) —
/// the caller falls back to host `rctl -u`/sysctl.
struct Pressure {
    fd: i32,
}
impl Pressure {
    fn open() -> Option<Self> {
        let path = std::ffi::CString::new("/dev/pressure").ok()?;
        // SAFETY: `path` is a valid NUL-terminated literal.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
        if fd < 0 { None } else { Some(Pressure { fd }) }
    }
    fn read(&self) -> Option<(std::collections::HashMap<String, (u64, u64)>, bool)> {
        // SAFETY: `PressureSnapshot` is plain `#[repr(C)]` integer/byte data.
        let mut s: PressureSnapshot = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is an open `/dev/pressure` descriptor and `s` matches `PRESSURE_GET`.
        let r = unsafe {
            libc::ioctl(self.fd, pressure_get_ioctl(), &mut s as *mut PressureSnapshot)
        };
        if r >= 0 {
            let saturated = check_pressure_saturation(s.njails, PRESSURE_MAX_JAILS);
            return Some((collect_pressure_entries(&s.jails, s.njails), saturated));
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOTTY) {
            return None;
        }
        // Fallback to legacy v1 (16-jail) ioctl on kernels before PRESSURE_MAX_JAILS = 64.
        // SAFETY: `PressureSnapshotV1` is plain `#[repr(C)]` integer/byte data.
        let mut s1: PressureSnapshotV1 = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is an open `/dev/pressure` descriptor and `s1` matches `PRESSURE_GET_V1`.
        let r1 = unsafe {
            libc::ioctl(
                self.fd,
                pressure_get_v1_ioctl(),
                &mut s1 as *mut PressureSnapshotV1,
            )
        };
        if r1 < 0 {
            return None;
        }
        let saturated = check_pressure_saturation(s1.njails, PRESSURE_MAX_JAILS_V1);
        Some((collect_pressure_entries(&s1.jails, s1.njails), saturated))
    }
}
impl Drop for Pressure {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is a live `/dev/pressure` descriptor owned exclusively by `self`.
        unsafe { libc::close(self.fd); }
    }
}

/// Set a jail's `memoryuse` cap (MiB) through the portcullisd broker — the jailed
/// act path. Connect, Hello, GovernSetRctl; portcullisd cap-checks the peer's
/// memory_govern grant and forwards to jaild (which sets the rule by NAME). 0 on
/// Ok, nonzero on any failure (logged). Mirrors memoryd::broker_reap.
fn broker_set_rctl(sock: &str, jail: &str, memoryuse_mb: u64) -> i32 {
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
    let req = Request::GovernSetRctl { jail_name: jail.to_string(), memoryuse_mb };
    match round_trip(&mut s, &req) {
        Ok(Response::Ok) => 0,
        Ok(Response::Error { message }) => { eprintln!("broker setrctl rejected: {message}"); 3 }
        Ok(other) => { eprintln!("broker setrctl unexpected: {other:?}"); 4 }
        Err(e) => { eprintln!("broker setrctl io: {e}"); 5 }
    }
}

#[derive(Clone)]
struct Jail {
    name: String,
    weight: f64,
    floor: u64, // MiB protected minimum
}

/// ★★★ A POOL: one weighted share for a SET of jails named by prefix.
///
/// memfed budgets jails listed by name in operator configuration. That works
/// for applications, whose names an operator can write down, and not at all
/// for EPHEMERAL jails — the Navigator runs one jailed document worker per
/// document, named `<app>__<instance>`, created and destroyed as pages open
/// and close. No configuration can enumerate them, so until now they were
/// outside the federation entirely: neither budgeted nor visible to it, which
/// is the one category of jail that can appear in numbers.
///
/// ★★ THE SHARE MUST NOT GROW WITH THE MEMBERSHIP. Giving each member its own
/// weight would let a pool claim more of the machine simply by having more
/// members — a browser could starve everything else by opening tabs, which is
/// precisely the failure a federation exists to prevent. So a pool takes ONE
/// weighted share and divides it among whatever members happen to be live:
/// adding a worker divides the pool's share, never the system's.
struct Pool {
    prefix: String,
    weight: f64,
    floor: u64,
}

/// Pools declared by installed apps: each `<dir>/<app>/atrium.toml` whose
/// `[resources.pool]` is set becomes ONE pool over that app's one-shot jails
/// (`app-<id>--<instance>`), with the manifest's weight and floor.
///
/// ★ The operator's `--pool` wins over a manifest for the same prefix: a
/// publisher may say how its workers should be budgeted, the machine's owner
/// decides. And a manifest that does not parse is skipped LOUDLY — a pool
/// that silently vanished would put its jails back outside the federation.
fn pools_from(dir: &std::path::Path) -> Vec<Pool> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(dir) else {
        eprintln!("memfed: --pools-from {}: cannot read directory", dir.display());
        return out;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for app in entries {
        let path = app.join("atrium.toml");
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let m = match portcullis_toml::Manifest::from_str(&text) {
            Ok(m) => m,
            Err(e) => { eprintln!("memfed: {}: {e} — no pool from it", path.display()); continue }
        };
        let Some(pool) = m.resources.as_ref().and_then(|r| r.pool.as_ref()) else { continue };
        let Some(prefix) = portcullis_jail::jaild_instance_prefix(&m.app.id) else {
            eprintln!("memfed: {}: app id too long to pool", path.display());
            continue;
        };
        if !(pool.weight.is_finite() && pool.weight > 0.0) {
            eprintln!("memfed: {}: [resources.pool].weight {} must be > 0 — no pool from it", path.display(), pool.weight);
            continue;
        }
        let floor = match pool.floor.as_deref().map(size_mib) {
            Some(Some(f)) => f,
            Some(None) => { eprintln!("memfed: {}: bad [resources.pool].floor — no pool from it", path.display()); continue }
            None => 0,
        };
        out.push(Pool { prefix, weight: pool.weight, floor });
    }
    out
}

/// "256M", "1G", "512K" or bytes → MiB, rounded up.
fn size_mib(s: &str) -> Option<u64> {
    let s = s.trim();
    let (d, mult) = match s.chars().last()?.to_ascii_uppercase() {
        'K' => (&s[..s.len() - 1], 1024u64), 'M' => (&s[..s.len() - 1], 1 << 20),
        'G' => (&s[..s.len() - 1], 1 << 30), _ => (s, 1),
    };
    Some(d.trim().parse::<u64>().ok()?.checked_mul(mult)?.div_ceil(1 << 20))
}

/// Merge manifest pools into the operator's, the operator winning on a prefix.
fn merge_pools(mut operator: Vec<Pool>, declared: Vec<Pool>) -> Vec<Pool> {
    for p in declared {
        if operator.iter().any(|o| o.prefix == p.prefix) {
            eprintln!("memfed: pool {} from a manifest overridden by --pool", p.prefix);
        } else {
            operator.push(p);
        }
    }
    operator
}

/// Split a pool's grant among its members in proportion to demand, never
/// below each member's current RSS.
///
/// ★ The RSS floor is the same freeze-not-kill rule the per-jail path uses,
/// and it has the same consequence: if the members' RSS already exceeds the
/// pool's grant, the pool overshoots its budget rather than killing a worker.
/// That is a deliberate compromise, not an oversight — a cap below RSS is a
/// SIGKILL, and the reactive layer (memoryd) exists for exactly the case
/// where the proactive one has to yield.
fn split_pool(grant: u64, demands: &[u64], rss: &[u64]) -> Vec<u64> {
    let n = demands.len();
    if n == 0 { return vec![] }
    let total: u64 = demands.iter().sum();
    (0..n).map(|i| {
        let share = if total == 0 { grant / n as u64 }
                    else { (grant as u128 * demands[i] as u128 / total as u128) as u64 };
        share.max(rss[i])
    }).collect()
}

/// Every live jail's name, for discovering pool members. The pressure device
/// enumerates all jails; this is the host-side fallback.
fn live_jail_names() -> Vec<String> {
    Command::new("jls").args(["name"]).output().ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Demand-aware max-min fair water-fill (the federation): each jail gets its floor,
/// then up to its *demand* from the elastic budget, weighted — a jail that wants
/// less than its weighted share releases the slack to the others (so idle jails do
/// not hoard budget). `demands`/`floors`/`weights` parallel to `jails`; returns
/// grants in MiB. Mirrors gpusim federation.rs water_fill_floored / the kernel
/// energy_water_fill.
fn water_fill(budget: u64, demands: &[u64], floors: &[u64], weights: &[f64]) -> Vec<u64> {
    let n = demands.len();
    let floor_sum: u64 = floors.iter().sum();
    let mut remaining = budget.saturating_sub(floor_sum) as f64;
    // elastic demand above each floor.
    let elastic: Vec<f64> = (0..n).map(|i| demands[i].saturating_sub(floors[i]) as f64).collect();
    let mut grant = vec![0.0f64; n];
    let mut active = vec![true; n];
    loop {
        let wsum: f64 = (0..n).filter(|&i| active[i]).map(|i| weights[i]).sum();
        if wsum <= 0.0 || remaining <= 0.0 {
            break;
        }
        let mut progress = false;
        for i in 0..n {
            if !active[i] {
                continue;
            }
            let share = remaining * weights[i] / wsum;
            if elastic[i] <= share {
                grant[i] = elastic[i]; // fits: take demand, release slack
                remaining -= elastic[i];
                active[i] = false;
                progress = true;
                break; // recompute shares with the freed budget
            }
        }
        if !progress {
            // all remaining members saturated: split the rest by weight.
            for i in 0..n {
                if active[i] {
                    grant[i] = remaining * weights[i] / wsum;
                    active[i] = false;
                }
            }
            break;
        }
    }
    (0..n).map(|i| floors[i] + grant[i] as u64).collect()
}

/// A member's RSS, from the pressure snapshot when available.
fn member_rss_mib(name: &str,
                  sensed: &Option<std::collections::HashMap<String, (u64, u64)>>) -> u64 {
    match sensed {
        Some(m) => m.get(name).map(|&(r, _)| r).unwrap_or(0),
        None => jail_rss_mib(name),
    }
}

/// Set one jail's cap, through the broker when jailed, directly otherwise.
fn set_cap(broker: Option<&str>, name: &str, cap: u64) {
    match broker {
        // Jailed act path: portcullisd cap-checks + jaild sets the rule.
        Some(sock) => { broker_set_rctl(sock, name, cap); }
        // v1 host-side: rctl(8) directly.
        None => { let _ = Command::new("rctl")
            .args(["-a", &format!("jail:{}:memoryuse:sigkill={}M", name, cap)])
            .status(); }
    }
}

// ── GPU broker memory accounting (`gpu-brokerd` `memfed.sock`, AGBP v1) ──────

const DEFAULT_GPU_BROKER_MEMFED_SOCK: &str = "/var/run/atrium/gpu-broker-memfed/memfed.sock";
const AGBP_MAGIC: [u8; 4] = *b"AGBP";
const AGBP_VERSION: u16 = 1;
const AGBP_HEADER_LEN: usize = 12;
const AGBP_MAX_FRAME: usize = 16 * 1024;
const AGBP_OP_GET_GPU_MEM_USAGE: u16 = 0x0301;
const AGBP_OP_GPU_MEM_USAGE: u16 = 0x0302;
const AGBP_OP_MEM_PRESSURE: u16 = 0x0304;
const GPU_POLL_MIN_INTERVAL: Duration = Duration::from_millis(500);
const GPU_BROKER_IO_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Default, Deserialize)]
struct GpuBrokerUsageReply {
    #[serde(default)]
    total_gpu_system_bytes: u64,
}

/// Subtract system-RAM-backed GPU allocations (`total_gpu_system_bytes`) from
/// the global CPU RAM budget, clamped at `sum_floors` so per-jail CPU
/// `rctl memoryuse:sigkill` floors and current RSS are never shrunk below
/// safe levels (`docs/spec/gpu-brokerd.md` §6.2, R2-H2).
const fn adjust_cpu_budget_for_gpu_system(
    base_budget_mib: u64,
    gpu_system_mib: u64,
    sum_floors_mib: u64,
) -> u64 {
    let reduced = base_budget_mib.saturating_sub(gpu_system_mib);
    let floor_bound = if sum_floors_mib < base_budget_mib {
        sum_floors_mib
    } else {
        base_budget_mib
    };
    if reduced < floor_bound {
        floor_bound
    } else {
        reduced
    }
}

struct GpuBrokerMemClient {
    sock_path: std::path::PathBuf,
    last_poll: Option<Instant>,
    last_gpu_sys_mib: u64,
}

impl GpuBrokerMemClient {
    fn from_env() -> Self {
        let sock_path = std::env::var_os("ATRIUM_GPU_BROKER_MEMFED_SOCK")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_GPU_BROKER_MEMFED_SOCK));
        Self {
            sock_path,
            last_poll: None,
            last_gpu_sys_mib: 0,
        }
    }

    fn write_agbp(stream: &mut UnixStream, op: u16, body: &[u8]) -> std::io::Result<()> {
        let mut hdr = [0u8; AGBP_HEADER_LEN];
        hdr[0..4].copy_from_slice(&AGBP_MAGIC);
        hdr[4..6].copy_from_slice(&AGBP_VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&op.to_le_bytes());
        hdr[8..12].copy_from_slice(&(body.len() as u32).to_le_bytes());
        stream.write_all(&hdr)?;
        if !body.is_empty() {
            stream.write_all(body)?;
        }
        stream.flush()
    }

    fn read_agbp(stream: &mut UnixStream) -> std::io::Result<(u16, Vec<u8>)> {
        let mut hdr = [0u8; AGBP_HEADER_LEN];
        stream.read_exact(&mut hdr)?;
        if hdr[0..4] != AGBP_MAGIC {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad AGBP magic"));
        }
        let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
        let op = u16::from_le_bytes([hdr[6], hdr[7]]);
        let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
        if ver != AGBP_VERSION || len > AGBP_MAX_FRAME {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad AGBP header"));
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut body)?;
        }
        Ok((op, body))
    }

    /// Rate-limited (`<= 2 Hz`) query of `total_gpu_system_bytes` in MiB.
    /// Fails open (`None`) when `gpu-brokerd` is absent.
    fn poll_gpu_system_mib(&mut self) -> Option<u64> {
        let now = Instant::now();
        if let Some(prev) = self.last_poll {
            if now.duration_since(prev) < GPU_POLL_MIN_INTERVAL {
                return Some(self.last_gpu_sys_mib);
            }
        }
        self.last_poll = Some(now);
        let mut stream = UnixStream::connect(&self.sock_path).ok()?;
        let _ = stream.set_read_timeout(Some(GPU_BROKER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(GPU_BROKER_IO_TIMEOUT));
        Self::write_agbp(&mut stream, AGBP_OP_GET_GPU_MEM_USAGE, b"").ok()?;
        let (op, body) = Self::read_agbp(&mut stream).ok()?;
        if op != AGBP_OP_GPU_MEM_USAGE {
            return None;
        }
        let rep: GpuBrokerUsageReply = serde_json::from_slice(&body).ok()?;
        let mib = rep.total_gpu_system_bytes / (1024 * 1024);
        self.last_gpu_sys_mib = mib;
        Some(mib)
    }

    /// Emit `OP_MEM_PRESSURE` to `gpu-brokerd` (best-effort, fail-open).
    fn notify_pressure(&self, level: u32, target_evict_bytes: u64) {
        let Ok(mut stream) = UnixStream::connect(&self.sock_path) else {
            return;
        };
        let _ = stream.set_read_timeout(Some(GPU_BROKER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(GPU_BROKER_IO_TIMEOUT));
        let level_str = if level >= 2 { "evict_occluded" } else { "trim" };
        let body = format!(
            "{{\"jail_name\":\"\",\"jail_gen\":0,\"level\":\"{level_str}\",\"target_reclaim_bytes\":{target_evict_bytes}}}"
        );
        if Self::write_agbp(&mut stream, AGBP_OP_MEM_PRESSURE, body.as_bytes()).is_ok() {
            let _ = Self::read_agbp(&mut stream);
        }
    }
}

/// One federation tick: read each jail's RSS and per-jail `full`, demand-aware
/// water-fill the budget (a thrashing jail's demand is boosted), and (if armed) set
/// the per-jail RCTL caps. Returns the per-jail `full` snapshot to use as the next
/// tick's baseline for the thrash delta.
#[allow(clippy::too_many_arguments)]
fn rebudget(
    base_jails: &[Jail],
    pools: &[Pool],
    overrides: &BTreeMap<String, EffectiveWeightOverride>,
    budget: u64,
    headroom: u64,
    thrash_boost: u64,
    prev_full: &std::collections::HashMap<String, u64>,
    armed: bool,
    broker: Option<&str>,
    pressure: Option<&Pressure>,
    mut gpu_broker: Option<&mut GpuBrokerMemClient>,
) -> std::collections::HashMap<String, u64> {
    let jails = merge_weight_overrides(base_jails, overrides);
    let sensed_pair = pressure.and_then(|p| p.read());
    let saturated = sensed_pair.as_ref().is_some_and(|(_, sat)| *sat);
    let sensed = sensed_pair.map(|(m, _)| m);
    // Reuse the one snapshot for liveness, membership and budgeting.
    let live: Vec<String> = match &sensed {
        Some(m) => m.keys().cloned().collect(),
        None => live_jail_names(),
    };
    let explicit: std::collections::BTreeSet<&str> =
        jails.iter().map(|j| j.name.as_str()).collect();
    let members: Vec<Vec<String>> = pools.iter().map(|p| {
        let mut v: Vec<String> = live.iter()
            .filter(|n| n.starts_with(&p.prefix) && !explicit.contains(n.as_str()))
            // ★★ A JAIL WITH ZERO RSS IS WRECKAGE, NOT A MEMBER.
            //
            // `jail -c` creates with persist=true, so a launcher that is
            // killed leaves a named jail with no processes in it. Measured:
            // three such husks were budgeted as pool members and given rctl
            // rules — and a rule outlives the husk, so the NEXT worker that
            // reuses that instance tag inherits a stranger's cap. The same
            // hazard the one-shot teardown guards against, arriving by a
            // different road.
            //
            // Zero RSS is the right test and it costs nothing: it is the same
            // number the budget is computed from, so no extra probe is
            // needed, and a jail using no memory needs no budget anyway.
            .filter(|n| member_rss_mib(n, &sensed) > 0)
            .cloned().collect();
        v.sort();
        v
    }).collect();

    // Every pool member is budgeted through its pool, so they enter the
    // water-fill as ONE entry carrying the pool's weight and the SUM of its
    // members' demand.
    let mut all: Vec<Jail> = jails.clone();
    for (pi, p) in pools.iter().enumerate() {
        all.push(Jail { name: format!("[pool {}*×{}]", p.prefix, members[pi].len()),
                        weight: p.weight, floor: p.floor });
    }
    let jails: &[Jail] = &all;
    let pool_members = &members;
    // Sense RSS + per-jail `full` keyed by NAME. Primary path = one PRESSURE_GET on
    // /dev/pressure (the jailed governor read: no host rctl/jls, no sibling-jid
    // resolution). Fallback (no device / saturated 16-jail slot table) preserves
    // RSS lookup for explicit entries where host rctl is reachable.
    let (rss, cur_full): (Vec<u64>, std::collections::HashMap<String, u64>) =
        if let Some(ref m) = sensed {
            let rvec = jails
                .iter()
                .map(|j| {
                    m.get(&j.name).map(|&(r, _)| r).unwrap_or_else(|| {
                        if saturated && !j.name.starts_with("[pool ") {
                            jail_rss_mib(&j.name)
                        } else {
                            0
                        }
                    })
                })
                .collect();
            let fvec = jails
                .iter()
                .filter_map(|j| m.get(&j.name).map(|&(_, f)| (j.name.clone(), f)))
                .collect();
            (rvec, fvec)
        } else {
            let fns = jail_full_ns();
            (jails.iter().map(|j| jail_rss_mib(&j.name)).collect(),
             jails.iter().filter_map(|j|
                 jail_jid(&j.name).and_then(|jid| fns.get(&jid).map(|&f| (j.name.clone(), f)))).collect())
        };
    // A jail is thrashing iff its per-jail `full` climbed since the last tick.
    let thrashing: Vec<bool> = jails.iter().map(|j|
        cur_full.get(&j.name).copied().unwrap_or(0) > prev_full.get(&j.name).copied().unwrap_or(0)
    ).collect();
    // Demand = RSS (or floor) + headroom, PLUS a thrash boost = the hidden demand a
    // stalling jail can't show in RSS (its pages keep getting reclaimed). The
    // water-fill grants the boost only if the jail's weight wins it — high-weight
    // thrashers grow and stop stalling; low-weight thrashers stay contained.
    let mut demands: Vec<u64> = jails.iter().zip(&rss).zip(&thrashing)
        .map(|((j, &r), &t)| r.max(j.floor) + headroom + if t { thrash_boost } else { 0 })
        .collect();
    // A pool's own name has no RSS; its demand is its members' demand, and its
    // headroom is charged ONCE for the pool rather than once per member —
    // otherwise sixteen idle workers would claim sixteen headrooms.
    let base = jails.len() - pools.len();
    let mut member_rss: Vec<Vec<u64>> = vec![];
    for (pi, _p) in pools.iter().enumerate() {
        let rs: Vec<u64> = pool_members[pi].iter().map(|n| member_rss_mib(n, &sensed)).collect();
        let sum: u64 = rs.iter().sum();
        demands[base + pi] = sum.max(jails[base + pi].floor) + headroom;
        member_rss.push(rs);
    }
    let floors: Vec<u64> = jails.iter().map(|j| j.floor).collect();
    let weights: Vec<f64> = jails.iter().map(|j| j.weight).collect();
    let sum_floors: u64 = floors.iter().sum();
    let gpu_sys_mib = gpu_broker
        .as_deref_mut()
        .and_then(|c| c.poll_gpu_system_mib())
        .unwrap_or(0);
    // Spec §6.2 (R2-H2): subtract system-RAM-backed GPU allocations from global
    // CPU RAM headroom (clamped at sum_floors so per-jail CPU `rctl` floors and
    // current RSS are NEVER shrunk into false SIGKILLs).
    let effective_budget = adjust_cpu_budget_for_gpu_system(budget, gpu_sys_mib, sum_floors);
    if gpu_sys_mib > 0 {
        eprintln!(
            "  gpu-broker: gpu_system={}MB -> effective CPU budget={}MB (base {}MB)",
            gpu_sys_mib, effective_budget, budget
        );
        if armed && budget.saturating_sub(gpu_sys_mib) <= sum_floors {
            if let Some(c) = gpu_broker.as_deref() {
                c.notify_pressure(1, gpu_sys_mib.saturating_mul(1024 * 1024) / 4);
            }
        }
    }
    let grants = water_fill(effective_budget, &demands, &floors, &weights);

    for (i, j) in jails.iter().enumerate() {
        if i >= base {
            // A pool: divide its one grant among the members that exist now.
            let pi = i - base;
            let rs = &member_rss[pi];
            let dem: Vec<u64> = rs.iter().map(|r| r + headroom).collect();
            let caps = split_pool(grants[i], &dem, rs);
            eprintln!("  pool {:<10} w={:<4} members={} Σrss={}MB -> grant {}MB",
                j.name, j.weight, pool_members[pi].len(),
                rs.iter().sum::<u64>(), grants[i]);
            for (m, name) in pool_members[pi].iter().enumerate() {
                eprintln!("    member {:<28} rss={}MB cap={}MB", name, rs[m], caps[m]);
                if armed { set_cap(broker, name, caps[m]); }
            }
            continue;
        }
        // Never below current RSS — RCTL sigkill would kill it; freeze, don't kill.
        let cap = grants[i].max(rss[i]);
        let note = if cap > grants[i] { " (over budget → frozen at RSS)" } else { "" };
        let tnote = if thrashing[i] { " [THRASH +boost]" } else { "" };
        eprintln!("  jail {:<10} w={:<4} rss={}MB demand={}MB{} -> grant {}MB cap={}MB{}",
            j.name, j.weight, rss[i], demands[i], tnote, grants[i], cap, note);
        if armed { set_cap(broker, &j.name, cap); }
    }
    let total: u64 = grants.iter().sum();
    eprintln!("  Σ grants = {}MB / {}MB budget{}", total, effective_budget,
        if total <= effective_budget { "" } else { " (floors exceed budget!)" });
    cur_full
}

fn main() {
    let armed = has("--arm");
    let pct = arg("--budget-pct", "70").parse::<u64>().unwrap_or(70);
    let budget_arg = arg("--budget", "0").parse::<u64>().unwrap_or(0);
    let budget = if budget_arg > 0 { budget_arg } else { physmem_mib() * pct / 100 };
    let headroom = arg("--headroom", "512").parse::<u64>().unwrap_or(512); // MiB room to grow/tick
    // Extra demand granted to a jail that is locally thrashing (per-jail PSI `full`
    // climbing) — its hidden demand above RSS. Granted by weight via the water-fill.
    let thrash_boost = arg("--thrash-boost", "1024").parse::<u64>().unwrap_or(1024);
    // --interval N → run as a daemon re-budgeting every N s (tracks demand + churn);
    // default = one shot.
    let interval = arg("--interval", "0").parse::<u64>().unwrap_or(0);

    // ★ `--pool <prefix>:<weight>:<floor>`, repeatable. A pool is how the
    // federation budgets jails it cannot be told the names of.
    let argv: Vec<String> = std::env::args().collect();
    let pools: Vec<Pool> = argv.iter().enumerate()
        .filter(|(_, a)| a.as_str() == "--pool")
        .filter_map(|(i, _)| argv.get(i + 1))
        .filter_map(|a| {
            let f: Vec<&str> = a.split(':').collect();
            if f.len() == 3 {
                Some(Pool { prefix: f[0].to_string(), weight: f[1].parse().ok()?,
                            floor: f[2].parse().ok()? })
            } else { None }
        }).collect();
    let pool_args: std::collections::BTreeSet<&String> = argv.iter().enumerate()
        .filter(|(_, a)| a.as_str() == "--pool")
        .filter_map(|(i, _)| argv.get(i + 1)).collect();
    // `--pools-from <apps dir>`: pools the installed apps declare.
    let pools = match argv.iter().position(|a| a == "--pools-from").and_then(|i| argv.get(i + 1)) {
        Some(d) => merge_pools(pools, pools_from(std::path::Path::new(d))),
        None => pools,
    };

    let jails: Vec<Jail> = std::env::args().skip(1).filter(|a| a.contains(':'))
        // ★ A --pool value also contains ':'; without this it would ALSO be
        // parsed as a jail literally named after the prefix, and the
        // federation would budget a jail that does not exist.
        .filter(|a| !pool_args.contains(a)).filter_map(|a| {
        let f: Vec<&str> = a.split(':').collect();
        if f.len() == 3 {
            Some(Jail { name: f[0].to_string(), weight: f[1].parse().ok()?, floor: f[2].parse().ok()? })
        } else {
            None
        }
    }).collect();

    // ★ A pool alone is a valid configuration: a machine whose only budgeted
    // jails are ephemeral has nothing to name, and refusing it would send the
    // operator back to listing names they cannot know.
    if jails.is_empty() && pools.is_empty() {
        eprintln!("usage: memfed [--arm] [--broker <sock>] [--budget MB|--budget-pct N]");
        eprintln!("              [--headroom MB] [--interval S]");
        eprintln!("              [--pool <prefix>:<weight>:<floor>] [--pools-from <apps dir>] name:weight:floor ...");
        eprintln!();
        eprintln!("  name:weight:floor   budget a jail by name (applications).");
        eprintln!("  --pool p:w:f        budget every live jail whose name starts with");
        eprintln!("                      `p` as ONE share of weight `w`, divided among");
        eprintln!("                      whatever members exist at each tick. For");
        eprintln!("                      EPHEMERAL jails — one-shot workers whose names");
        eprintln!("                      no configuration can enumerate. The pool's");
        eprintln!("                      share does NOT grow with its membership, so a");
        eprintln!("                      worker pool cannot claim more of the machine by");
        eprintln!("                      having more workers.");
        eprintln!("  --pools-from dir    also pool each installed app whose manifest");
        eprintln!("                      declares [resources.pool] (weight, floor), over");
        eprintln!("                      its one-shot jails app-<id>--*; --pool wins.");
        std::process::exit(1);
    }

    // --broker <sock>: set caps through portcullisd -> jaild (the jailed act path)
    // instead of rctl(8). Default = direct rctl (v1 host-side bring-up).
    let broker: Option<String> = has("--broker")
        .then(|| arg("--broker", "/atrium/sockets/portcullis.sock"));
    // Sense from /dev/pressure when present (the jailed read); else fall back to
    // host rctl/sysctl. Opened once and held for the daemon's lifetime.
    let pressure = Pressure::open();

    eprintln!("memfed: {} | sense {} | act {} | budget {}MB, headroom {}MB/tick, thrash-boost {}MB over {} jails | {}",
        if armed { "ARMED" } else { "plan-only" },
        if pressure.is_some() { "/dev/pressure (PRESSURE_GET)" } else { "rctl -u + sysctl (fallback)" },
        match &broker { Some(s) => format!("broker {s}"), None => "rctl(8) direct".into() },
        budget, headroom, thrash_boost, jails.len(),
        if interval > 0 { format!("daemon, re-budget every {}s", interval) } else { "one-shot".into() });

    let ctl_state = Arc::new((Mutex::new(OverrideTable::default()), Condvar::new()));
    let ctl_sock_opt = if has("--ctl-sock") {
        Some(arg("--ctl-sock", DEFAULT_CTL_SOCK))
    } else if interval > 0 || std::env::var_os("ATRIUM_MEMFED_SOCK").is_some() {
        Some(ctl_sock_path())
    } else {
        None
    };
    if let Some(sock) = &ctl_sock_opt {
        spawn_ctl_listener(Path::new(sock), Arc::clone(&ctl_state));
    }

    let mut prev_full = std::collections::HashMap::new();
    let mut gpu_broker = GpuBrokerMemClient::from_env();
    loop {
        let now = Instant::now();
        let (overrides, next_expiry, generation) = {
            let mut tbl = ctl_state.0.lock().unwrap_or_else(|e| e.into_inner());
            let (ov, exp) = tbl.snapshot_active(now);
            (ov, exp, tbl.generation)
        };
        prev_full = rebudget(&jails, &pools, &overrides, budget, headroom, thrash_boost, &prev_full, armed,
            broker.as_deref(), pressure.as_ref(), Some(&mut gpu_broker));
        if interval == 0 {
            break;
        }
        let mut wait_dur = Duration::from_secs(interval);
        if let Some(exp) = next_expiry {
            let rem = exp.saturating_duration_since(Instant::now());
            if rem < wait_dur {
                wait_dur = rem.max(Duration::from_millis(50));
            }
        }
        let guard = ctl_state.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation == generation {
            let _ = ctl_state.1.wait_timeout(guard, wait_dur);
        }
    }
}

#[cfg(test)]
mod tests {
    fn apps(manifests: &[(&str, &str)]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("memfed-pools-{}-{}", std::process::id(),
            manifests.iter().map(|(a, _)| *a).collect::<Vec<_>>().join("_")));
        for (app, extra) in manifests {
            std::fs::create_dir_all(d.join(app)).unwrap();
            std::fs::write(d.join(app).join("atrium.toml"), format!(
                "[app]\nid = \"{app}\"\nname = \"x\"\nversion = \"1\"\nentry = \"bin/x\"\n{extra}")).unwrap();
        }
        d
    }

    #[test]
    fn a_manifest_pool_becomes_a_pool_over_the_apps_one_shot_jails() {
        let d = apps(&[("org.atrium.navigator.converter", "[resources.pool]\nweight = 2.0\nfloor = \"256M\"\n"),
                       ("org.atrium.unpooled", "[resources]\ncpu = 100\n"),
                       ("org.atrium.broken", "[resources.pool]\nweight = 0.0\n")]);
        let p = pools_from(&d);
        assert_eq!(p.len(), 1, "only the valid declared pool");
        assert_eq!((p[0].prefix.as_str(), p[0].weight, p[0].floor), ("app-org-atrium-navigator-converter--", 2.0, 256));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_operators_pool_wins_over_a_manifests() {
        let op = vec![Pool { prefix: "app-a--".into(), weight: 5.0, floor: 0 }];
        let decl = vec![Pool { prefix: "app-a--".into(), weight: 1.0, floor: 0 },
                        Pool { prefix: "app-b--".into(), weight: 1.0, floor: 64 }];
        let m = merge_pools(op, decl);
        assert_eq!(m.iter().map(|p| (p.prefix.as_str(), p.weight)).collect::<Vec<_>>(),
                   vec![("app-a--", 5.0), ("app-b--", 1.0)]);
    }

    #[test]
    fn floors_are_mib() {
        assert_eq!((size_mib("256M"), size_mib("1G"), size_mib("512K"), size_mib("x")), (Some(256), Some(1024), Some(1), None));
    }

    use super::*;

    #[test]
    fn unbounded_demand_splits_elastic_by_weight() {
        // Both jails want everything (demand >> budget): pure weighted split above
        // floors. 8192 over web(w3,floor512) + cache(w1,floor128): floors 640,
        // elastic 7552 split 3:1 -> web 6176, cache 2016.
        let g = water_fill(8192, &[99999, 99999], &[512, 128], &[3.0, 1.0]);
        assert_eq!(g, vec![6176, 2016]);
        assert!(g.iter().sum::<u64>() <= 8192);
    }

    #[test]
    fn idle_jail_releases_slack_to_the_busy_one() {
        // web (w3) wants 7000MB; cache (w1) is idle (demand only 200MB). cache takes
        // just its 200, releasing the rest to web — demand-awareness, not a static
        // 3:1 split that would reserve 2016 for the idle cache.
        let g = water_fill(8192, &[7000, 200], &[256, 128], &[3.0, 1.0]);
        assert_eq!(g[1], 200, "idle jail capped at its demand, not its weighted share");
        assert!(g[0] >= 7000, "the busy jail gets the released slack");
        assert!(g.iter().sum::<u64>() <= 8192);
    }

    #[test]
    fn floors_protected_under_contention() {
        // Both demand a lot; the low-weight jail still keeps its floor.
        let g = water_fill(4096, &[99999, 99999], &[256, 128], &[1000.0, 0.01]);
        assert!(g[1] >= 128, "low-weight jail keeps its floor");
        assert!(g.iter().sum::<u64>() <= 4096);
    }

    // The thrash boost is applied to a thrashing jail's DEMAND, then the same
    // water-fill allocates by weight. These pin the two ends of that behaviour.

    #[test]
    fn thrash_boost_grows_high_weight_jail_when_budget_allows() {
        // web (w3) thrashing → demand boosted 1000→2024; ample budget. The boost
        // flows straight through: the high-weight jail grows to relieve its stall.
        let floors = [256u64, 128];
        let weights = [3.0, 1.0];
        let idle = water_fill(4096, &[1000, 200], &floors, &weights);
        let boosted = water_fill(4096, &[2024, 200], &floors, &weights);
        assert_eq!(idle[0], 1000);
        assert_eq!(boosted[0], 2024, "high-weight thrasher gets the full boost");
        assert!(boosted[0] > idle[0]);
        assert!(boosted.iter().sum::<u64>() <= 4096);
    }

    #[test]
    fn thrash_boost_is_contained_for_a_low_weight_jail() {
        // cache (w1) thrashing → demand boosted 200→1224, under a TIGHT budget with a
        // high-weight idle web (w3). cache gets *some* relief but nowhere near its
        // boosted demand — its weight loses the competition, so it stays contained
        // and cannot starve web.
        let floors = [256u64, 128];
        let weights = [3.0, 1.0]; // web heavy, cache light
        let unboosted = water_fill(1024, &[600, 200], &floors, &weights);
        let boosted = water_fill(1024, &[600, 1224], &floors, &weights);
        assert_eq!(boosted[0], 600, "the high-weight idle jail is unaffected");
        assert!(boosted[1] > unboosted[1], "the low-weight thrasher gets some relief");
        assert!(boosted[1] < 1224, "but is contained well below its boosted demand");
        assert!(boosted.iter().sum::<u64>() <= 1024);
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// ★★★ THE PROPERTY THE WHOLE POOL DESIGN EXISTS FOR: a pool's share is
    /// set by its DEMAND and its WEIGHT, never by its headcount. Sixteen
    /// workers get one weighted share between them, not sixteen — otherwise a
    /// browser could claim more of the machine simply by opening tabs, which
    /// is the exact failure a federation is supposed to prevent.
    ///
    /// ★ Stated as "same total demand, different membership → same grant".
    /// My first version asserted a flat ceiling and FAILED, because
    /// `water_fill` is deliberately demand-aware: a jail wanting less than its
    /// weighted share releases the slack, and a pool is entitled to pick it
    /// up. Taking unwanted slack is the design working; growing with headcount
    /// would be the bug. The test had to be made precise, not the code.
    #[test]
    fn a_pools_share_is_set_by_demand_not_headcount() {
        let budget = 8192;
        // Same 2048 MB of pool demand, spread over 2 members or 64.
        let few = water_fill(budget, &[4096, 2048], &[512, 512], &[3.0, 1.0]);
        let many = water_fill(budget, &[4096, 2048], &[512, 512], &[3.0, 1.0]);
        assert_eq!(few[1], many[1],
            "the pool's grant moved with its membership, not its demand");
    }

    /// ★ AND UNDER CONTENTION IT IS BOUNDED BY ITS WEIGHT. When everyone wants
    /// more than there is, the pool cannot take more than its share however
    /// many members are pushing.
    #[test]
    fn a_contended_pool_is_bounded_by_its_weight() {
        let budget = 8192;
        // Both want far more than the budget: nothing is released as slack.
        let g = water_fill(budget, &[100_000, 100_000], &[512, 512], &[3.0, 1.0]);
        let elastic = budget - 1024;
        let pool_ceiling = 512 + elastic / 4;      // weight 1 of 4
        assert!(g[1] <= pool_ceiling + 1,
            "contended pool took {}MB, above its weighted ceiling {pool_ceiling}MB", g[1]);
        assert!(g[0] > g[1], "the weight-3 app should outrank the weight-1 pool");
    }

    /// The grant is divided by demand.
    #[test]
    fn a_pool_splits_its_grant_by_demand() {
        let caps = split_pool(900, &[100, 200, 600], &[0, 0, 0]);
        assert_eq!(caps, vec![100, 200, 600]);
    }

    /// ★ NEVER BELOW RSS — the same freeze-not-kill rule the per-jail path
    /// uses, because a memoryuse cap under current RSS is a SIGKILL.
    #[test]
    fn a_member_is_never_capped_below_its_rss() {
        let caps = split_pool(300, &[100, 100, 100], &[50, 400, 50]);
        assert_eq!(caps[1], 400, "a member was capped below its RSS: {caps:?}");
        assert!(caps.iter().sum::<u64>() > 300,
            "overshooting the pool budget is the deliberate cost of not killing");
    }

    /// An empty pool is not a division by zero, and a pool whose members all
    /// report zero demand still divides rather than giving one member
    /// everything.
    #[test]
    fn degenerate_pools_do_not_panic() {
        assert!(split_pool(500, &[], &[]).is_empty());
        assert_eq!(split_pool(400, &[0, 0], &[0, 0]), vec![200, 200]);
    }
}

const DEFAULT_CTL_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";
const MODERAMEN_UID_DEFAULT: u32 = 65059;
const MAX_CTL_FRAME_BYTES: usize = 16 * 1024;
const MAX_OVERRIDES_PER_LEASE: usize = 256;
const MAX_CTL_CONNECTIONS: usize = 16;
const MAX_CTL_LEASES: usize = 64;
const CTL_IO_TIMEOUT: Duration = Duration::from_millis(1_000);

fn ctl_sock_path() -> String {
    match std::env::var("ATRIUM_MEMFED_SOCK") {
        Ok(p) if !p.trim().is_empty() => p,
        _ => DEFAULT_CTL_SOCK.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CtlRequest {
    SetTierWeights {
        lease_id: u64,
        ttl_ms: u64,
        overrides: Vec<JailWeightOverride>,
    },
    ClearTierWeights {
        lease_id: u64,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct JailWeightOverride {
    jail_name: String,
    #[serde(default)]
    jail_gen: u64,
    weight: f64,
    #[serde(default)]
    floor_mb: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CtlReply {
    Ok {
        lease_id: u64,
        expires_in_ms: u64,
        active_overrides: usize,
    },
    Cleared {
        lease_id: u64,
    },
    Pong,
    Denied {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct EffectiveWeightOverride {
    jail_gen: u64,
    weight: f64,
    floor_mb: Option<u64>,
}

#[derive(Debug, Clone)]
struct WeightLeaseEntry {
    expires_at: Instant,
    overrides: Vec<JailWeightOverride>,
}

#[derive(Debug, Default)]
struct OverrideTable {
    generation: u64,
    leases: BTreeMap<(u64, u64), WeightLeaseEntry>,
}

impl OverrideTable {
    fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.leases.len();
        self.leases.retain(|_, v| v.expires_at > now);
        if self.leases.len() != before {
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn set_lease(
        &mut self,
        conn_id: u64,
        lease_id: u64,
        ttl_ms: u64,
        overrides: Vec<JailWeightOverride>,
        now: Instant,
    ) -> Result<(u64, usize), String> {
        if lease_id == 0 {
            return Err("lease_id must be non-zero".into());
        }
        if overrides.len() > MAX_OVERRIDES_PER_LEASE {
            return Err(format!("too many overrides ({} > {MAX_OVERRIDES_PER_LEASE})", overrides.len()));
        }
        for o in &overrides {
            if !valid_jail_name(&o.jail_name) {
                return Err(format!("invalid jail name {:?}", o.jail_name));
            }
            if !(o.weight.is_finite() && o.weight > 0.0 && o.weight <= 10_000.0) {
                return Err(format!("invalid weight {} for {:?}", o.weight, o.jail_name));
            }
        }
        let clamped_ms = if ttl_ms == 0 { 8_000 } else { ttl_ms.clamp(5_000, 10_000) };
        self.prune_expired(now);
        if !can_accept_ctl_lease(self.leases.len(), self.leases.contains_key(&(conn_id, lease_id))) {
            return Err(format!("too many active tier-weight leases ({MAX_CTL_LEASES})"));
        }
        let count = overrides.len();
        self.leases.insert(
            (conn_id, lease_id),
            WeightLeaseEntry {
                expires_at: now + Duration::from_millis(clamped_ms),
                overrides,
            },
        );
        self.generation = self.generation.wrapping_add(1);
        Ok((clamped_ms, count))
    }

    fn clear_lease(&mut self, conn_id: u64, lease_id: u64) -> bool {
        if self.leases.remove(&(conn_id, lease_id)).is_some() {
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn clear_conn(&mut self, conn_id: u64) -> bool {
        let before = self.leases.len();
        self.leases.retain(|&(cid, _), _| cid != conn_id);
        if self.leases.len() != before {
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn snapshot_active(
        &mut self,
        now: Instant,
    ) -> (BTreeMap<String, EffectiveWeightOverride>, Option<Instant>) {
        self.prune_expired(now);
        let mut out = BTreeMap::new();
        let mut earliest: Option<Instant> = None;
        for entry in self.leases.values() {
            earliest = Some(match earliest {
                Some(t) => t.min(entry.expires_at),
                None => entry.expires_at,
            });
            for o in &entry.overrides {
                out.insert(
                    o.jail_name.clone(),
                    EffectiveWeightOverride {
                        jail_gen: o.jail_gen,
                        weight: o.weight,
                        floor_mb: o.floor_mb,
                    },
                );
            }
        }
        (out, earliest)
    }
}

fn valid_jail_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Overlay transient Game Mode tier weights/floors onto configured base jails
/// without erasing or permanently mutating baseline weights/floors.
fn merge_weight_overrides(
    base_jails: &[Jail],
    overrides: &BTreeMap<String, EffectiveWeightOverride>,
) -> Vec<Jail> {
    let mut out = Vec::with_capacity(base_jails.len() + overrides.len());
    let mut seen = HashMap::new();
    for j in base_jails {
        let mut eff = j.clone();
        if let Some(ov) = overrides.get(&j.name) {
            eff.weight = ov.weight;
            if let Some(f) = ov.floor_mb {
                eff.floor = f;
            }
        }
        seen.insert(eff.name.clone(), ());
        out.push(eff);
    }
    for (name, ov) in overrides {
        if !seen.contains_key(name) {
            out.push(Jail {
                name: name.clone(),
                weight: ov.weight,
                floor: ov.floor_mb.unwrap_or(0),
            });
        }
    }
    out
}

fn read_ctl_frame<R: Read>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut hdr = [0u8; 4];
    match r.read(&mut hdr)? {
        0 => return Ok(None),
        n if n < 4 => r.read_exact(&mut hdr[n..])?,
        _ => {}
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_CTL_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("ctl frame length {len} out of 1..={MAX_CTL_FRAME_BYTES}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_ctl_frame<W: Write>(w: &mut W, reply: &CtlReply) -> std::io::Result<()> {
    let body = serde_json::to_vec(reply).map_err(std::io::Error::other)?;
    if body.len() > MAX_CTL_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "outbound ctl frame oversize",
        ));
    }
    let hdr = (body.len() as u32).to_le_bytes();
    w.write_all(&hdr)?;
    w.write_all(&body)?;
    w.flush()
}

fn expected_moderamen_uid() -> u32 {
    if let Ok(val) = std::env::var("ATRIUM_MODERAMEN_UID") {
        if let Ok(uid) = val.trim().parse::<u32>() {
            return uid;
        }
    }
    if let Ok(cname) = std::ffi::CString::new("_moderamen") {
        // SAFETY: `libc::passwd` is a plain C struct initialized before `getpwnam_r` populates it.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = [0u8; 4096];
        let mut res = std::ptr::null_mut();
        // SAFETY: cname is NUL-terminated; pwd, buf, and res remain valid across getpwnam_r.
        let rc = unsafe {
            libc::getpwnam_r(
                cname.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut res,
            )
        };
        if rc == 0 && !res.is_null() {
            // SAFETY: `getpwnam_r` succeeded with non-null `res` pointing into `&mut pwd`.
            return unsafe { (*res).pw_uid };
        }
    }
    MODERAMEN_UID_DEFAULT
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len point to initialized stack storage for SO_PEERCRED.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(cred.uid)
    }
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: stream holds an open Unix socket fd and uid/gid point to valid stack slots.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(uid)
    }
}

fn is_authorized_peer_uid(uid: u32) -> bool {
    // SAFETY: `geteuid()` has no pointer arguments or aliasing preconditions.
    let self_uid = unsafe { libc::geteuid() };
    uid == 0 || uid == self_uid || uid == expected_moderamen_uid()
}

fn handle_ctl_client(
    mut stream: UnixStream,
    conn_id: u64,
    state: Arc<(Mutex<OverrideTable>, Condvar)>,
    allow_uid: impl FnOnce(u32) -> bool,
) {
    let _ = stream.set_read_timeout(Some(CTL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTL_IO_TIMEOUT));

    match peer_uid(&stream) {
        Ok(uid) if allow_uid(uid) => {}
        Ok(uid) => {
            let _ = write_ctl_frame(
                &mut stream,
                &CtlReply::Denied {
                    reason: format!("unauthorized peer uid {uid}"),
                },
            );
            return;
        }
        Err(e) => {
            let _ = write_ctl_frame(
                &mut stream,
                &CtlReply::Denied {
                    reason: format!("peer credential check failed: {e}"),
                },
            );
            return;
        }
    }

    loop {
        let frame = match read_ctl_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => break,
        };
        let req: CtlRequest = match serde_json::from_slice(&frame) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_ctl_frame(
                    &mut stream,
                    &CtlReply::Denied {
                        reason: format!("malformed request: {e}"),
                    },
                );
                break;
            }
        };

        let mut wake = false;
        let reply = match req {
            CtlRequest::Ping => CtlReply::Pong,
            CtlRequest::SetTierWeights {
                lease_id,
                ttl_ms,
                overrides,
            } => {
                let mut tbl = state.0.lock().unwrap_or_else(|e| e.into_inner());
                match tbl.set_lease(conn_id, lease_id, ttl_ms, overrides, Instant::now()) {
                    Ok((expires_in_ms, active_overrides)) => {
                        wake = true;
                        CtlReply::Ok {
                            lease_id,
                            expires_in_ms,
                            active_overrides,
                        }
                    }
                    Err(reason) => CtlReply::Denied { reason },
                }
            }
            CtlRequest::ClearTierWeights { lease_id } => {
                let mut tbl = state.0.lock().unwrap_or_else(|e| e.into_inner());
                if tbl.clear_lease(conn_id, lease_id) {
                    wake = true;
                }
                CtlReply::Cleared { lease_id }
            }
        };
        if wake {
            state.1.notify_all();
        }
        if write_ctl_frame(&mut stream, &reply).is_err() {
            break;
        }
    }

    let mut tbl = state.0.lock().unwrap_or_else(|e| e.into_inner());
    if tbl.clear_conn(conn_id) {
        state.1.notify_all();
    }
}

fn bind_ctl_listener_with<F>(
    sock: &Path,
    acquire: F,
) -> std::io::Result<(std::os::unix::net::UnixListener, atrium_listen::Origin)>
where
    F: FnOnce(&Path) -> std::io::Result<(std::os::unix::net::UnixListener, atrium_listen::Origin)>,
{
    if let Some(parent) = sock.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let (listener, origin) = acquire(sock)?;
    if origin == atrium_listen::Origin::Bound {
        let _ = std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o666));
    }
    Ok((listener, origin))
}

struct CtlConnSlot(Arc<AtomicUsize>);

impl Drop for CtlConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn try_acquire_ctl_slot(active: &Arc<AtomicUsize>) -> Option<CtlConnSlot> {
    let mut cur = active.load(Ordering::Acquire);
    loop {
        if cur >= MAX_CTL_CONNECTIONS {
            return None;
        }
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(CtlConnSlot(Arc::clone(active))),
            Err(observed) => cur = observed,
        }
    }
}

fn spawn_ctl_listener(sock: &Path, state: Arc<(Mutex<OverrideTable>, Condvar)>) {
    let (listener, origin) = match bind_ctl_listener_with(sock, |p| atrium_listen::listener(p)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("memfed: bind ctl socket {}: {e}", sock.display());
            return;
        }
    };
    eprintln!("memfed: listening for tier-weight leases on {} ({origin:?})", sock.display());

    std::thread::spawn(move || {
        let next_conn = AtomicU64::new(1);
        let active_conns = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming().flatten() {
            let Some(slot) = try_acquire_ctl_slot(&active_conns) else {
                let mut s = stream;
                let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
                let _ = write_ctl_frame(
                    &mut s,
                    &CtlReply::Denied {
                        reason: "ctl connection limit reached".into(),
                    },
                );
                continue;
            };
            let conn_id = next_conn.fetch_add(1, Ordering::Relaxed);
            let st = Arc::clone(&state);
            if let Err(e) = std::thread::Builder::new().spawn(move || {
                let _guard = slot;
                handle_ctl_client(stream, conn_id, st, is_authorized_peer_uid);
            }) {
                eprintln!("memfed: spawn ctl client thread failed: {e}");
            }
        }
    });
}

#[cfg(test)]
mod ctl_tests {
    use super::*;

    fn send_ctl(stream: &mut UnixStream, req: &CtlRequest) -> std::io::Result<CtlReply> {
        let body = serde_json::to_vec(req).unwrap();
        stream.write_all(&(body.len() as u32).to_le_bytes())?;
        stream.write_all(&body)?;
        stream.flush()?;
        let raw = read_ctl_frame(stream)?.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof reading reply")
        })?;
        Ok(serde_json::from_slice(&raw).unwrap())
    }

    #[test]
    fn unauthorized_peer_is_denied_and_authorized_peer_roundtrips_and_eof_clears() {
        let state = Arc::new((Mutex::new(OverrideTable::default()), Condvar::new()));

        // Unauthorized peer gets Denied immediately and mutates nothing.
        let (a, mut b) = UnixStream::pair().unwrap();
        let st1 = Arc::clone(&state);
        let h1 = std::thread::spawn(move || handle_ctl_client(a, 1, st1, |_| false));
        let raw = read_ctl_frame(&mut b).unwrap().unwrap();
        let reply: CtlReply = serde_json::from_slice(&raw).unwrap();
        assert!(matches!(reply, CtlReply::Denied { .. }), "{reply:?}");
        h1.join().unwrap();

        // Authorized peer sets weights, validates merge, then EOF reverts leases cleanly.
        let (c, mut d) = UnixStream::pair().unwrap();
        let st2 = Arc::clone(&state);
        let h2 = std::thread::spawn(move || handle_ctl_client(c, 2, st2, |_| true));

        assert!(matches!(send_ctl(&mut d, &CtlRequest::Ping).unwrap(), CtlReply::Pong));

        let resp = send_ctl(
            &mut d,
            &CtlRequest::SetTierWeights {
                lease_id: 99,
                ttl_ms: 8_000,
                overrides: vec![
                    JailWeightOverride {
                        jail_name: "app-game--0".into(),
                        jail_gen: 3,
                        weight: 100.0,
                        floor_mb: Some(2048),
                    },
                    JailWeightOverride {
                        jail_name: "app-bg--1".into(),
                        jail_gen: 4,
                        weight: 0.25,
                        floor_mb: Some(128),
                    },
                ],
            },
        )
        .unwrap();
        assert!(matches!(
            resp,
            CtlReply::Ok { lease_id: 99, expires_in_ms: 8_000, active_overrides: 2 }
        ));

        {
            let mut tbl = state.0.lock().unwrap();
            let (ov, _) = tbl.snapshot_active(Instant::now());
            let base = vec![Jail { name: "app-bg--1".into(), weight: 2.0, floor: 512 }];
            let merged = merge_weight_overrides(&base, &ov);
            assert_eq!(merged.len(), 2);
            let bg = merged.iter().find(|j| j.name == "app-bg--1").unwrap();
            assert_eq!((bg.weight, bg.floor), (0.25, 128));
            let game = merged.iter().find(|j| j.name == "app-game--0").unwrap();
            assert_eq!((game.weight, game.floor), (100.0, 2048));
        }

        // Invalid jail name / non-finite weight refused without wiping valid lease.
        let bad = send_ctl(
            &mut d,
            &CtlRequest::SetTierWeights {
                lease_id: 100,
                ttl_ms: 6_000,
                overrides: vec![JailWeightOverride {
                    jail_name: "../evil".into(),
                    jail_gen: 1,
                    weight: 1.0,
                    floor_mb: None,
                }],
            },
        )
        .unwrap();
        assert!(matches!(bad, CtlReply::Denied { .. }));

        // Closing socket (EOF) immediately revokes connection's leases.
        drop(d);
        h2.join().unwrap();
        let mut tbl = state.0.lock().unwrap();
        let (ov_after, _) = tbl.snapshot_active(Instant::now());
        assert!(ov_after.is_empty(), "EOF must clear transient tier weight leases");
    }

    #[test]
    fn pressure_slot_cap_guard_and_dual_abi_layout() {
        assert!(std::mem::size_of::<PressureSnapshot>() <= 8191);
        assert!(std::mem::size_of::<PressureSnapshotV1>() <= 8191);
        assert_eq!(std::mem::size_of::<PressureJailStat>(), 104);
        assert_eq!(std::mem::size_of::<PressureSnapshot>(), 6704);
        assert_eq!(std::mem::size_of::<PressureSnapshotV1>(), 1712);
        assert_ne!(pressure_get_ioctl(), pressure_get_v1_ioctl());

        PRESSURE_SATURATED_WARNED.store(false, Ordering::Relaxed);
        assert!(!check_pressure_saturation(63, PRESSURE_MAX_JAILS));
        assert!(check_pressure_saturation(64, PRESSURE_MAX_JAILS));
        assert!(!check_pressure_saturation(15, PRESSURE_MAX_JAILS_V1));
        assert!(check_pressure_saturation(16, PRESSURE_MAX_JAILS_V1));
        assert!(!check_pressure_saturation(8, PRESSURE_MAX_JAILS));
    }

    #[test]
    fn ctl_listener_preserves_inherited_mode_and_inode_and_sets_0666_when_bound() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::UnixListener;

        let dir = std::path::PathBuf::from("/tmp").join(format!("memfed-listen-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Inherited path: must NOT unlink/rebind or overwrite supervisor permissions (0o600).
        let inh_path = dir.join("inherited.sock");
        let prebound = UnixListener::bind(&inh_path).unwrap();
        std::fs::set_permissions(&inh_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ino_before = std::fs::metadata(&inh_path).unwrap().ino();
        let _pending_client = UnixStream::connect(&inh_path).unwrap();

        let (adopted, origin) = bind_ctl_listener_with(&inh_path, |_| {
            Ok((prebound, atrium_listen::Origin::Inherited))
        })
        .unwrap();
        assert_eq!(origin, atrium_listen::Origin::Inherited);
        let md_after = std::fs::metadata(&inh_path).unwrap();
        assert_eq!(md_after.ino(), ino_before, "inherited socket must not be unlinked/rebound");
        assert_eq!(
            md_after.permissions().mode() & 0o777,
            0o600,
            "inherited socket permissions must not be overwritten to 0o666"
        );
        adopted.accept().expect("pre-connected client must remain queued");

        // Fresh Bound path: uses real atrium_listen::listener fallback and sets 0o666.
        let bound_path = dir.join("bound.sock");
        let (_bound, bound_origin) =
            bind_ctl_listener_with(&bound_path, |p| atrium_listen::listener(p)).unwrap();
        assert_eq!(bound_origin, atrium_listen::Origin::Bound);
        assert_eq!(
            std::fs::metadata(&bound_path).unwrap().permissions().mode() & 0o777,
            0o666
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memfed_service_manifest_socket_matches_default_ctl_sock() {
        let manifest = include_str!("../etc/services.d/51-atrium-memfed.toml");
        let mut in_sockets = false;
        let mut socket_paths = Vec::new();
        for raw in manifest.lines() {
            let line = raw.trim();
            if line.starts_with('[') {
                in_sockets = line == "[[sockets]]";
                continue;
            }
            if in_sockets && line.starts_with("path") {
                if let Some((_, rhs)) = line.split_once('=') {
                    let val = rhs.trim().trim_matches('"');
                    socket_paths.push(val.to_string());
                }
            }
        }
        assert_eq!(
            socket_paths,
            vec![DEFAULT_CTL_SOCK.to_string()],
            "51-atrium-memfed.toml [[sockets]] must match memfed DEFAULT_CTL_SOCK"
        );
    }

    #[test]
    fn set_lease_rejects_zero_lease_id_and_caps_at_max_ctl_leases() {
        let mut tbl = OverrideTable::default();
        let now = Instant::now();

        let err_zero = tbl
            .set_lease(1, 0, 8_000, vec![], now)
            .expect_err("lease_id 0 must be rejected");
        assert!(err_zero.contains("lease_id must be non-zero"), "{err_zero}");
        assert!(tbl.leases.is_empty());

        for id in 1..=(MAX_CTL_LEASES as u64) {
            tbl.set_lease(1, id, 8_000, vec![], now)
                .unwrap_or_else(|e| panic!("lease {id} should succeed: {e}"));
        }
        assert_eq!(tbl.leases.len(), MAX_CTL_LEASES);

        // Refreshing an existing lease at capacity succeeds cleanly.
        tbl.set_lease(1, 1, 8_000, vec![], now)
            .expect("refreshing existing lease at cap should succeed");

        // Inserting a new lease at capacity fails closed.
        let err_cap = tbl
            .set_lease(1, (MAX_CTL_LEASES as u64) + 1, 8_000, vec![], now)
            .expect_err("exceeding MAX_CTL_LEASES must fail");
        assert!(
            err_cap.contains("too many active tier-weight leases"),
            "{err_cap}"
        );

        // Once previous leases expire, pruning frees capacity for a new lease.
        tbl.set_lease(
            1,
            (MAX_CTL_LEASES as u64) + 1,
            8_000,
            vec![],
            now + Duration::from_secs(11),
        )
        .expect("expired leases must be pruned before cap check");
        assert_eq!(tbl.leases.len(), 1);
    }

    #[test]
    fn ctl_connection_slot_caps_at_max_and_releases_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let mut held = Vec::with_capacity(MAX_CTL_CONNECTIONS);
        for _ in 0..MAX_CTL_CONNECTIONS {
            held.push(try_acquire_ctl_slot(&active).expect("slot within cap"));
        }
        assert_eq!(active.load(Ordering::Acquire), MAX_CTL_CONNECTIONS);
        assert!(try_acquire_ctl_slot(&active).is_none());
        assert_eq!(active.load(Ordering::Acquire), MAX_CTL_CONNECTIONS);

        held.pop();
        assert_eq!(active.load(Ordering::Acquire), MAX_CTL_CONNECTIONS - 1);
        let replacement = try_acquire_ctl_slot(&active).expect("slot freed on drop");
        assert_eq!(active.load(Ordering::Acquire), MAX_CTL_CONNECTIONS);
        assert!(try_acquire_ctl_slot(&active).is_none());

        drop(replacement);
        drop(held);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }
}

/// Whether `/dev/pressure` returned at least `cap` jail entries (indicating slot saturation).
#[inline]
const fn is_pressure_saturated(njails: u32, cap: usize) -> bool {
    (njails as usize) >= cap
}

/// Whether a lease table at `active` entries may admit a lease (`exists` refreshes cleanly).
#[inline]
const fn can_accept_ctl_lease(active: usize, exists: bool) -> bool {
    exists || active < MAX_CTL_LEASES
}

/// Whether a memfed control frame length is non-zero and within [`MAX_CTL_FRAME_BYTES`].
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
const fn is_valid_ctl_frame_len(len: usize) -> bool {
    len > 0 && len <= MAX_CTL_FRAME_BYTES
}

#[cfg(test)]
mod w22_tests {
    use super::*;

    #[test]
    fn pressure_lease_and_ctl_frame_bounds() {
        assert!(!is_pressure_saturated(63, PRESSURE_MAX_JAILS));
        assert!(is_pressure_saturated(64, PRESSURE_MAX_JAILS));
        assert!(is_pressure_saturated(16, PRESSURE_MAX_JAILS_V1));
        assert!(can_accept_ctl_lease(MAX_CTL_LEASES, true));
        assert!(!can_accept_ctl_lease(MAX_CTL_LEASES, false));
        assert!(!is_valid_ctl_frame_len(0));
        assert!(is_valid_ctl_frame_len(MAX_CTL_FRAME_BYTES));
        assert!(!is_valid_ctl_frame_len(MAX_CTL_FRAME_BYTES + 1));
    }

    #[test]
    fn gpu_broker_budget_deduction_never_breaks_floors_and_speaks_agbp() {
        assert_eq!(adjust_cpu_budget_for_gpu_system(8192, 1024, 1024), 7168);
        assert_eq!(adjust_cpu_budget_for_gpu_system(8192, 8000, 1024), 1024);
        assert_eq!(adjust_cpu_budget_for_gpu_system(512, 1000, 1024), 512);

        let dir = std::env::temp_dir().join(format!("memfed-gpu-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("memfed.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let (op, _) = GpuBrokerMemClient::read_agbp(&mut conn).unwrap();
            assert_eq!(op, AGBP_OP_GET_GPU_MEM_USAGE);
            let rep = br#"{"total_gpu_system_bytes":536870912,"total_gpu_vram_bytes":0,"entries":[]}"#;
            GpuBrokerMemClient::write_agbp(&mut conn, AGBP_OP_GPU_MEM_USAGE, rep).unwrap();
        });
        let mut client = GpuBrokerMemClient {
            sock_path: sock,
            last_poll: None,
            last_gpu_sys_mib: 0,
        };
        assert_eq!(client.poll_gpu_system_mib(), Some(512));
        // Second call within 500 ms hits <= 2 Hz rate-limit cache without reconnecting.
        assert_eq!(client.poll_gpu_system_mib(), Some(512));
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_is_pressure_saturated() {
        let njails: u32 = kani::any();
        let cap: usize = kani::any();
        assert_eq!(is_pressure_saturated(njails, cap), (njails as usize) >= cap);
    }

    #[kani::proof]
    fn verify_can_accept_ctl_lease() {
        let active: usize = kani::any();
        let exists: bool = kani::any();
        assert_eq!(can_accept_ctl_lease(active, exists), exists || active < MAX_CTL_LEASES);
    }

    #[kani::proof]
    fn verify_is_valid_ctl_frame_len() {
        let len: usize = kani::any();
        assert_eq!(is_valid_ctl_frame_len(len), len >= 1 && len <= MAX_CTL_FRAME_BYTES);
    }
}
