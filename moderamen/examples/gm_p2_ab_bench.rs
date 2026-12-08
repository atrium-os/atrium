//! Guest-side Phase 2 Laminar A/B contention, asymmetric capacity, and 1/2/4-vCPU
//! boot benchmark & verification probe for `scripts/game-mode-p2-ab-vm-check.sh`.
//!
//! Explicitly measures *relative VM A/B* behavior inside FreeBSD 16.0-CURRENT
//! Vaahana guests (not bare-metal product timing).

use std::env;
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use moderamen::laminar_ctl::{
    CpuBias, LamJailCpubiasReq, LamJailWeightReq, LamPostureLeaseReq, LAMIOC_POSTURE_LEASE,
    LAMIOC_SET_JAIL_CPUBIAS, LAMIOC_SET_JAIL_WEIGHT, LAMINAR_ACTIVATION_MANUAL,
    LAMINAR_JAIL_NAME_MAX, LAMINAR_POSTURE_GAME, LAM_JAIL_REQ_CLEAR, LAM_POSTURE_FLAG_RELEASE,
};

const LAMINAR_DEV: &str = "/dev/laminar";
const LAMINAR_CTL_DEV: &str = "/dev/laminar-ctl";

const IOC_VOID: libc::c_ulong = 0x2000_0000;
const IOC_IN: libc::c_ulong = 0x8000_0000;
const IOC_OUT: libc::c_ulong = 0x4000_0000;

const fn io_void(group: u8, num: u8) -> libc::c_ulong {
    IOC_VOID | ((group as libc::c_ulong) << 8) | (num as libc::c_ulong)
}

const fn iow_sz(group: u8, num: u8, sz: usize) -> libc::c_ulong {
    IOC_IN
        | (((sz & 0x1fff) as libc::c_ulong) << 16)
        | ((group as libc::c_ulong) << 8)
        | (num as libc::c_ulong)
}

const fn ior_sz(group: u8, num: u8, sz: usize) -> libc::c_ulong {
    IOC_OUT
        | (((sz & 0x1fff) as libc::c_ulong) << 16)
        | ((group as libc::c_ulong) << 8)
        | (num as libc::c_ulong)
}

#[repr(C)]
struct LamLaneReq {
    q_us: u64,
    t_us: u64,
}

#[repr(C)]
#[derive(Default)]
struct LamLaneStats {
    periods: u64,
    misses: u64,
    throttles: u64,
    max_late_us: u64,
    cpu: i32,
    pad: i32,
}

const LAMIOC_SPONSOR: libc::c_ulong = iow_sz(b'L', 1, size_of::<LamLaneReq>());
const LAMIOC_WITHDRAW: libc::c_ulong = io_void(b'L', 2);
const LAMIOC_YIELD: libc::c_ulong = io_void(b'L', 3);
const LAMIOC_STATS: libc::c_ulong = ior_sz(b'L', 4, size_of::<LamLaneStats>());

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn jail_attach_id(jid: i32) -> i32 {
    #[cfg(target_os = "freebsd")]
    {
        // SAFETY: `jail_attach` attaches this single-threaded child process to live `jid`.
        unsafe { libc::jail_attach(jid) }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let _ = jid;
        -1
    }
}

fn current_cpu() -> i32 {
    #[cfg(target_os = "freebsd")]
    {
        // SAFETY: `sched_getcpu` returns the current CPU id or -1 on error.
        unsafe { libc::sched_getcpu() }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        -1
    }
}

fn sysctl_str(name: &str) -> io::Result<String> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    let mut len: libc::size_t = 0;
    // SAFETY: Queries required buffer size into stack `len`.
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
    // SAFETY: `buf` is valid writable memory of `out_len` bytes.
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

fn sysctl_u64(name: &str) -> io::Result<u64> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    let mut val: u64 = 0;
    let mut len = size_of::<u64>();
    // SAFETY: `val` is a valid stack `u64` matching `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            (&mut val as *mut u64).cast::<libc::c_void>(),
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

fn sysctl_set_i32(name: &str, mut new_val: i32) -> io::Result<()> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    // SAFETY: `new_val` is a valid `i32` passed for `sysctlbyname`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&mut new_val as *mut i32).cast::<libc::c_void>(),
            size_of::<i32>(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_mut<T>(fd: i32, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    // SAFETY: Caller passes an open device descriptor `fd` and valid `#[repr(C)]` `arg`.
    let rc = unsafe { libc::ioctl(fd, req, arg as *mut T) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_void(fd: i32, req: libc::c_ulong) -> io::Result<()> {
    // SAFETY: Caller passes an open device descriptor `fd` for an `_IO` ioctl with no payload.
    let rc = unsafe { libc::ioctl(fd, req) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn encode_name(name: &str) -> [u8; LAMINAR_JAIL_NAME_MAX] {
    let mut out = [0u8; LAMINAR_JAIL_NAME_MAX];
    let bytes = name.as_bytes();
    let n = bytes.len().min(LAMINAR_JAIL_NAME_MAX.saturating_sub(1));
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

fn jail_weight_req(
    name: &str,
    jid_hint: i32,
    jail_gen: u64,
    weight: u32,
    ttl_ms: u32,
    flags: u32,
) -> LamJailWeightReq {
    LamJailWeightReq {
        struct_size: size_of::<LamJailWeightReq>() as u32,
        flags,
        jail_gen,
        weight,
        ttl_ms,
        _reserved: 0,
        jid_hint,
        jail_name: encode_name(name),
    }
}

fn jail_cpubias_req(
    name: &str,
    jid_hint: i32,
    jail_gen: u64,
    cpubias: u32,
    ttl_ms: u32,
    flags: u32,
) -> LamJailCpubiasReq {
    LamJailCpubiasReq {
        struct_size: size_of::<LamJailCpubiasReq>() as u32,
        flags,
        jail_gen,
        cpubias,
        ttl_ms,
        _reserved: 0,
        jid_hint,
        jail_name: encode_name(name),
    }
}

fn posture_req(posture: u32, activation_source: u32, ttl_ms: u32, flags: u32) -> LamPostureLeaseReq {
    LamPostureLeaseReq {
        struct_size: size_of::<LamPostureLeaseReq>() as u32,
        flags,
        posture,
        activation_source,
        ttl_ms,
        _reserved: 0,
    }
}

fn jls_jid(name: &str) -> Option<i32> {
    let out = Command::new("jls").args(["-j", name, "jid"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn ensure_jail(name: &str) -> io::Result<i32> {
    if let Some(j) = jls_jid(name) {
        return Ok(j);
    }
    let st = Command::new("jail")
        .args(["-c", &format!("name={name}"), "path=/", "persist"])
        .status()?;
    if !st.success() {
        return Err(io::Error::other(format!("jail -c {name} failed: {st}")));
    }
    jls_jid(name).ok_or_else(|| io::Error::other(format!("jls -j {name} missing")))
}

fn remove_jail(name: &str) {
    let _ = Command::new("jail").args(["-r", name]).status();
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

// --- Worker children ---

/// Spawns 16 spinner threads inside `jail_name` until `stdin` closes (EOF).
/// Prints `READY`, then upon stdin close prints space-separated iteration counts for all 16 threads.
fn child_u2_spinners(jail_name: &str) -> i32 {
    if let Some(jid) = jls_jid(jail_name) {
        if jail_attach_id(jid) != 0 {
            eprintln!("ERR:jail_attach:{}", io::Error::last_os_error());
            return 1;
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let counters: Vec<Arc<AtomicU64>> = (0..16).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut handles = Vec::with_capacity(16);
    for c in &counters {
        let st = stop.clone();
        let cnt = c.clone();
        handles.push(std::thread::spawn(move || {
            let mut acc = 1u64;
            while !st.load(Ordering::Relaxed) {
                for _ in 0..512 {
                    acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(acc);
                }
                cnt.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    println!("READY");
    let _ = io::stdout().flush();
    let mut buf = [0u8; 8];
    let _ = io::stdin().read(&mut buf);
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
    let counts: Vec<String> = counters
        .iter()
        .map(|c| c.load(Ordering::Relaxed).to_string())
        .collect();
    println!("{}", counts.join(" "));
    0
}

/// Runs inside `jail_name` for `duration_ms` measuring Condvar wakeup latency (`umtx`, `pri=0`)
/// and completed cycles against background contention. Prints `cycles p99_us mean_us`.
fn child_wake_probe(jail_name: &str, duration_ms: u64) -> i32 {
    if let Some(jid) = jls_jid(jail_name) {
        if jail_attach_id(jid) != 0 {
            eprintln!("ERR:jail_attach:{}", io::Error::last_os_error());
            return 1;
        }
    }
    let pair = Arc::new((Mutex::new((false, false, Instant::now())), Condvar::new()));
    let p2 = pair.clone();
    let deadline = Instant::now() + Duration::from_millis(duration_ms);
    let waker = std::thread::spawn(move || {
        let (lk, cv) = &*p2;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            let mut g = lk.lock().unwrap();
            g.2 = Instant::now();
            g.0 = true;
            cv.notify_one();
        }
        let mut g = lk.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    });

    let mut lats_us = Vec::new();
    let (lk, cv) = &*pair;
    loop {
        let mut g = lk.lock().unwrap();
        while !g.0 && !g.1 {
            g = cv.wait(g).unwrap();
        }
        if g.0 {
            let dt = g.2.elapsed().as_micros() as u64;
            lats_us.push(dt);
            g.0 = false;
            drop(g);
            // Tiny fixed compute unit per wakeup cycle.
            let mut x = 1u64;
            for _ in 0..4_000 {
                x = x.wrapping_add(7);
                std::hint::black_box(x);
            }
        } else if g.1 {
            break;
        }
    }
    let _ = waker.join();
    if lats_us.is_empty() {
        println!("0 999999 999999");
        return 0;
    }
    let cycles = lats_us.len();
    let sum: u64 = lats_us.iter().sum();
    let mean = sum / (cycles as u64);
    lats_us.sort_unstable();
    let idx = ((cycles * 99) / 100).min(cycles - 1);
    println!("{cycles} {} {mean}", lats_us[idx]);
    0
}

/// Opens `/dev/laminar`, attaches to `jail_name`, sponsors a `(1500, 10000)` audio lane,
/// runs `periods_target` yield cycles, prints `periods misses throttles max_late_us cpu`.
fn child_audio_lane(jail_name: &str, q_us: u64, t_us: u64, periods_target: u32) -> i32 {
    let Ok(f) = OpenOptions::new().read(true).write(true).open(LAMINAR_DEV) else {
        eprintln!("ERR:open_laminar");
        return 1;
    };
    let fd = f.as_raw_fd();
    if !jail_name.is_empty() && jail_name != "0" {
        if let Some(jid) = jls_jid(jail_name) {
            if jail_attach_id(jid) != 0 {
                eprintln!("ERR:jail_attach:{}", io::Error::last_os_error());
                return 1;
            }
        }
    }
    let mut req = LamLaneReq { q_us, t_us };
    if let Err(e) = ioctl_mut(fd, LAMIOC_SPONSOR, &mut req) {
        eprintln!("ERR:sponsor:{e}");
        return 1;
    }
    // Yield once immediately to align cleanly onto the first period boundary, and run
    // bounded compute per period without wall-clock `Instant::now()` busy-waiting.
    let _ = ioctl_void(fd, LAMIOC_YIELD);
    for _ in 0..periods_target {
        let mut x = 1u64;
        for _ in 0..8_000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            std::hint::black_box(x);
        }
        let _ = ioctl_void(fd, LAMIOC_YIELD);
    }
    // SAFETY: `LamLaneStats` is plain `#[repr(C)]` integer data.
    let mut st: LamLaneStats = unsafe { zeroed() };
    let _ = ioctl_mut(fd, LAMIOC_STATS, &mut st);
    let _ = ioctl_void(fd, LAMIOC_WITHDRAW);
    println!(
        "{} {} {} {} {}",
        st.periods, st.misses, st.throttles, st.max_late_us, st.cpu
    );
    0
}

/// Attaches to `jail_name`, performs short sleep+compute wakes to sample `sched_getcpu()` distribution.
fn child_cpu_sample(jail_name: &str) -> i32 {
    if let Some(jid) = jls_jid(jail_name) {
        if jail_attach_id(jid) != 0 {
            return 1;
        }
    }
    let mut cpus = Vec::new();
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(8));
        let mut x = 1u64;
        for _ in 0..10_000 {
            x = x.wrapping_add(5);
            std::hint::black_box(x);
        }
        cpus.push(current_cpu().to_string());
    }
    println!("{}", cpus.join(","));
    0
}

fn child_ctl_hold_kill() -> i32 {
    let Ok(f) = OpenOptions::new().read(true).write(true).open(LAMINAR_CTL_DEV) else {
        return 1;
    };
    let fd = f.as_raw_fd();
    let _ = ioctl_mut(
        fd,
        LAMIOC_POSTURE_LEASE,
        &mut posture_req(LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_MANUAL, 8000, 0),
    );
    if let Some(jid) = jls_jid("app-gm-u0") {
        let _ = ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("app-gm-u0", jid, 10, 4096, 8000, 0),
        );
    }
    println!("HELD");
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[derive(Debug)]
struct ArmMetrics {
    u0_cycles: u64,
    u0_p99_us: u64,
    s1_cycles: u64,
    s1_p99_us: u64,
    audio_periods: u64,
    audio_misses: u64,
    u2_min_iters: u64,
    wake_preempt_delta: u64,
}

fn run_arm(exe: &Path, jid_u0: i32, jid_u2: i32, on: bool) -> ArmMetrics {
    let ctl_file = if on {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(LAMINAR_CTL_DEV)
            .expect("open ctl");
        let fd = f.as_raw_fd();
        ioctl_mut(
            fd,
            LAMIOC_POSTURE_LEASE,
            &mut posture_req(LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_MANUAL, 8000, 0),
        )
        .expect("posture");
        ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("app-gm-u0", jid_u0, 10, 4096, 8000, 0),
        )
        .expect("u0 weight");
        ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_CPUBIAS,
            &mut jail_cpubias_req(
                "app-gm-u0",
                jid_u0,
                10,
                CpuBias::PreferPerformance as u32,
                8000,
                0,
            ),
        )
        .expect("u0 bias");
        ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("app-gm-u2", jid_u2, 11, 64, 8000, 0),
        )
        .expect("u2 weight");
        ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_CPUBIAS,
            &mut jail_cpubias_req(
                "app-gm-u2",
                jid_u2,
                11,
                CpuBias::PreferHousekeeping as u32,
                8000,
                0,
            ),
        )
        .expect("u2 bias");
        Some(f)
    } else {
        None
    };

    let mut spinners = Command::new(exe)
        .args(["--child-u2-spinners", "app-gm-u2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn u2 spinners");
    let mut spin_out = BufReader::new(spinners.stdout.take().expect("spin stdout"));
    let mut ready_line = String::new();
    let _ = spin_out.read_line(&mut ready_line);
    std::thread::sleep(Duration::from_millis(60));

    let pre0 = sysctl_u64("kern.sched.laminar.wake_preemptions").unwrap_or(0);

    let mut audio_c = if on {
        Some(
            Command::new(exe)
                .args(["--child-audio-lane", "app-gm-u0", "2500", "10000", "65"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn audio"),
        )
    } else {
        None
    };

    let u0_c = Command::new(exe)
        .args(["--child-wake-probe", "app-gm-u0", "850"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn u0 probe");
    let s1_c = Command::new(exe)
        .args(["--child-wake-probe", "atrium-s1-probe", "850"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn s1 probe");

    let u0_out = u0_c.wait_with_output().expect("wait u0");
    let s1_out = s1_c.wait_with_output().expect("wait s1");
    let (mut audio_periods, mut audio_misses) = (0, 0);
    if let Some(ac) = audio_c.take() {
        if let Ok(ao) = ac.wait_with_output() {
            let txt = String::from_utf8_lossy(&ao.stdout);
            let mut it = txt.split_whitespace();
            audio_periods = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            audio_misses = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    let pre1 = sysctl_u64("kern.sched.laminar.wake_preemptions").unwrap_or(0);

    // Signal spinners to stop cleanly by dropping stdin (EOF).
    drop(spinners.stdin.take());
    let mut counts_line = String::new();
    let _ = spin_out.read_line(&mut counts_line);
    let _ = spinners.wait();

    let u2_counts: Vec<u64> = counts_line
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    let u2_min_iters = if u2_counts.len() == 16 {
        *u2_counts.iter().min().unwrap_or(&0)
    } else {
        0
    };

    let parse_wake = |b: &[u8]| -> (u64, u64) {
        let s = String::from_utf8_lossy(b);
        let mut it = s.split_whitespace();
        let c = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let p99 = it.next().and_then(|x| x.parse().ok()).unwrap_or(999_999);
        (c, p99)
    };
    let (u0_cycles, u0_p99_us) = parse_wake(&u0_out.stdout);
    let (s1_cycles, s1_p99_us) = parse_wake(&s1_out.stdout);

    if let Some(f) = ctl_file {
        let fd = f.as_raw_fd();
        let _ = ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("app-gm-u0", jid_u0, 10, 0, 0, LAM_JAIL_REQ_CLEAR),
        );
        let _ = ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_CPUBIAS,
            &mut jail_cpubias_req("app-gm-u0", jid_u0, 10, 0, 0, LAM_JAIL_REQ_CLEAR),
        );
        let _ = ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("app-gm-u2", jid_u2, 11, 0, 0, LAM_JAIL_REQ_CLEAR),
        );
        let _ = ioctl_mut(
            fd,
            LAMIOC_SET_JAIL_CPUBIAS,
            &mut jail_cpubias_req("app-gm-u2", jid_u2, 11, 0, 0, LAM_JAIL_REQ_CLEAR),
        );
        let _ = ioctl_mut(
            fd,
            LAMIOC_POSTURE_LEASE,
            &mut posture_req(0, LAMINAR_ACTIVATION_MANUAL, 0, LAM_POSTURE_FLAG_RELEASE),
        );
        drop(f);
    }

    ArmMetrics {
        u0_cycles,
        u0_p99_us,
        s1_cycles,
        s1_p99_us,
        audio_periods,
        audio_misses,
        u2_min_iters,
        wake_preempt_delta: pre1.saturating_sub(pre0),
    }
}

fn median3(mut v: [u64; 3]) -> u64 {
    v.sort_unstable();
    v[1]
}

fn run_ab4(work_dir: &Path, expected_ident: &str) {
    let exe = env::current_exe().expect("exe");
    let k_ver = sysctl_str("kern.version").unwrap_or_default();
    let sched_name = sysctl_str("kern.sched.name").unwrap_or_default();
    let ncpu = sysctl_i32("hw.ncpu").unwrap_or(0);
    rec(
        work_dir,
        "smp4_kernel_boot",
        ncpu == 4 && sched_name == "Laminar" && k_ver.contains(expected_ident),
        &format!("ncpu={ncpu} sched={sched_name} ver_match={}", k_ver.contains(expected_ident)),
    );

    let _jid_s1 = ensure_jail("atrium-s1-probe").expect("s1 jail");
    let jid_u0 = ensure_jail("app-gm-u0").expect("u0 jail");
    let jid_u2 = ensure_jail("app-gm-u2").expect("u2 jail");

    // Verify S1 protection directly.
    let ctl_s1 = OpenOptions::new().read(true).write(true).open(LAMINAR_CTL_DEV).expect("ctl");
    let s1_eperm = matches!(
        ioctl_mut(
            ctl_s1.as_raw_fd(),
            LAMIOC_SET_JAIL_WEIGHT,
            &mut jail_weight_req("atrium-s1-probe", 0, 1, 64, 6000, 0)
        ),
        Err(ref e) if e.raw_os_error() == Some(libc::EPERM)
    );
    drop(ctl_s1);

    let orig_pp = sysctl_i32("kern.sched.power_policy").unwrap_or(5);
    let mut off_runs = Vec::with_capacity(3);
    let mut on_runs = Vec::with_capacity(3);
    for _ in 0..3 {
        off_runs.push(run_arm(&exe, jid_u0, jid_u2, false));
        on_runs.push(run_arm(&exe, jid_u0, jid_u2, true));
    }

    let off_u0_p99 = median3([off_runs[0].u0_p99_us, off_runs[1].u0_p99_us, off_runs[2].u0_p99_us]);
    let on_u0_p99 = median3([on_runs[0].u0_p99_us, on_runs[1].u0_p99_us, on_runs[2].u0_p99_us]);
    let off_s1_p99 = median3([off_runs[0].s1_p99_us, off_runs[1].s1_p99_us, off_runs[2].s1_p99_us]);
    let on_s1_p99 = median3([on_runs[0].s1_p99_us, on_runs[1].s1_p99_us, on_runs[2].s1_p99_us]);
    let off_u0_cyc = median3([off_runs[0].u0_cycles, off_runs[1].u0_cycles, off_runs[2].u0_cycles]);
    let on_u0_cyc = median3([on_runs[0].u0_cycles, on_runs[1].u0_cycles, on_runs[2].u0_cycles]);
    let off_s1_cyc = median3([off_runs[0].s1_cycles, off_runs[1].s1_cycles, off_runs[2].s1_cycles]);
    let on_s1_cyc = median3([on_runs[0].s1_cycles, on_runs[1].s1_cycles, on_runs[2].s1_cycles]);
    let on_preempt_sum: u64 = on_runs.iter().map(|r| r.wake_preempt_delta).sum();
    let on_audio_periods_min = on_runs.iter().map(|r| r.audio_periods).min().unwrap_or(0);
    let on_audio_misses_max = on_runs.iter().map(|r| r.audio_misses).max().unwrap_or(99);
    let on_u2_min = on_runs.iter().map(|r| r.u2_min_iters).min().unwrap_or(0);

    // Also test SIGKILL cdevpriv revert after ON contention.
    let mut hold = Command::new(&exe)
        .arg("--child-ctl-hold-kill")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hold");
    let mut hl = String::new();
    if let Some(so) = hold.stdout.take() {
        let _ = BufReader::new(so).read_line(&mut hl);
    }
    let active_while_held = kern_sched_jail_weight(jid_u0) == Some(4096)
        && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(9);
    let _ = hold.kill();
    let _ = hold.wait();
    let reverted_after_kill = kern_sched_jail_weight(jid_u0) == Some(1024)
        && kern_sched_jail_weight(jid_u2) == Some(1024)
        && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(orig_pp);

    rec(
        work_dir,
        "ab4_contention_pacing_and_wake_preempt",
        s1_eperm
            && on_preempt_sum > 0
            && (on_u0_p99 < off_u0_p99 || on_u0_cyc > off_u0_cyc)
            && (on_s1_p99 <= off_s1_p99 || on_s1_cyc >= off_s1_cyc)
            && on_audio_periods_min >= 30
            && on_audio_misses_max == 0,
        &format!(
            "[relative VM A/B] s1_eperm={s1_eperm} preempt_on={on_preempt_sum} \
             u0_p99_us={off_u0_p99}->{on_u0_p99} s1_p99_us={off_s1_p99}->{on_s1_p99} \
             u0_cyc={off_u0_cyc}->{on_u0_cyc} s1_cyc={off_s1_cyc}->{on_s1_cyc} \
             audio_per_min={on_audio_periods_min} audio_miss_max={on_audio_misses_max}"
        ),
    );
    rec(
        work_dir,
        "ab4_u2_16thread_non_starvation_and_revert",
        on_u2_min > 0 && active_while_held && reverted_after_kill,
        &format!(
            "u2_16thread_min_iters={on_u2_min} held={active_while_held} \
             sigkill_reverted={reverted_after_kill} off_arms={off_runs:?} on_arms={on_runs:?}"
        ),
    );

    // Asymmetric capacity (`cpu0=50`, `cpu1..3=100`) + cpubias + capacity-scaled admission.
    let orig_cap = sysctl_i32("kern.sched.laminar.cpu0.capacity").unwrap_or(100);
    let _ = sysctl_set_i32("kern.sched.laminar.cpu0.capacity", 50);
    let ctl_b = OpenOptions::new().read(true).write(true).open(LAMINAR_CTL_DEV).expect("ctl b");
    let bfd = ctl_b.as_raw_fd();
    let perf_ok = ioctl_mut(
        bfd,
        LAMIOC_SET_JAIL_CPUBIAS,
        &mut jail_cpubias_req(
            "app-gm-u0",
            jid_u0,
            10,
            CpuBias::PreferPerformance as u32,
            8000,
            0,
        ),
    )
    .is_ok();
    let hk_ok = ioctl_mut(
        bfd,
        LAMIOC_SET_JAIL_CPUBIAS,
        &mut jail_cpubias_req(
            "app-gm-u2",
            jid_u2,
            11,
            CpuBias::PreferHousekeeping as u32,
            8000,
            0,
        ),
    )
    .is_ok();

    let u0_cpus_out = Command::new(&exe)
        .args(["--child-cpu-sample", "app-gm-u0"])
        .output()
        .expect("u0 sample");
    let u2_cpus_out = Command::new(&exe)
        .args(["--child-cpu-sample", "app-gm-u2"])
        .output()
        .expect("u2 sample");
    let u0_cpus: Vec<i32> = String::from_utf8_lossy(&u0_cpus_out.stdout)
        .trim()
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    let u2_cpus: Vec<i32> = String::from_utf8_lossy(&u2_cpus_out.stdout)
        .trim()
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    let u0_perf_non0 = u0_cpus.iter().filter(|&&c| c > 0).count();
    let u2_hk_on0 = u2_cpus.iter().filter(|&&c| c == 0).count();

    // Test /dev/laminar capacity-scaled admission at cpu0=50 vs all-cpus=50.
    let ldev = OpenOptions::new().read(true).write(true).open(LAMINAR_DEV).expect("laminar");
    let mut r40 = LamLaneReq {
        q_us: 4000,
        t_us: 10000,
    };
    let asym_admit_ok = ioctl_mut(ldev.as_raw_fd(), LAMIOC_SPONSOR, &mut r40).is_ok();
    // SAFETY: Plain `#[repr(C)]` integer struct.
    let mut st40: LamLaneStats = unsafe { zeroed() };
    let _ = ioctl_mut(ldev.as_raw_fd(), LAMIOC_STATS, &mut st40);
    let _ = ioctl_void(ldev.as_raw_fd(), LAMIOC_WITHDRAW);

    for c in 0..4 {
        let _ = sysctl_set_i32(&format!("kern.sched.laminar.cpu{c}.capacity"), 50);
    }
    let all50_reject = matches!(
        ioctl_mut(ldev.as_raw_fd(), LAMIOC_SPONSOR, &mut r40),
        Err(ref e) if e.raw_os_error() == Some(libc::ENOSPC)
    );
    let mut r25 = LamLaneReq {
        q_us: 2500,
        t_us: 10000,
    };
    let all50_fit = ioctl_mut(ldev.as_raw_fd(), LAMIOC_SPONSOR, &mut r25).is_ok();
    let _ = ioctl_void(ldev.as_raw_fd(), LAMIOC_WITHDRAW);
    drop(ldev);

    for c in 0..4 {
        let _ = sysctl_set_i32(&format!("kern.sched.laminar.cpu{c}.capacity"), orig_cap);
    }
    let clr_u0 = ioctl_mut(
        bfd,
        LAMIOC_SET_JAIL_CPUBIAS,
        &mut jail_cpubias_req("app-gm-u0", jid_u0, 10, 0, 0, LAM_JAIL_REQ_CLEAR),
    )
    .is_ok();
    let clr_u2 = ioctl_mut(
        bfd,
        LAMIOC_SET_JAIL_CPUBIAS,
        &mut jail_cpubias_req("app-gm-u2", jid_u2, 11, 0, 0, LAM_JAIL_REQ_CLEAR),
    )
    .is_ok();
    drop(ctl_b);

    rec(
        work_dir,
        "ab4_asymmetric_cpubias_and_capacity_admission",
        perf_ok
            && hk_ok
            && clr_u0
            && clr_u2
            && u0_perf_non0 >= 12
            && u2_hk_on0 >= 10
            && asym_admit_ok
            && st40.cpu >= 1
            && all50_reject
            && all50_fit,
        &format!(
            "perf={perf_ok} hk={hk_ok} u0_non0={u0_perf_non0}/16 u2_on0={u2_hk_on0}/16 \
             asym40={asym_admit_ok}(cpu={}) all50_reject={all50_reject} all50_fit={all50_fit}",
            st40.cpu
        ),
    );

    remove_jail("atrium-s1-probe");
    remove_jail("app-gm-u0");
    remove_jail("app-gm-u2");
}

fn run_smp2(work_dir: &Path, expected_ident: &str) {
    let exe = env::current_exe().expect("exe");
    let k_ver = sysctl_str("kern.version").unwrap_or_default();
    let sched_name = sysctl_str("kern.sched.name").unwrap_or_default();
    let ncpu = sysctl_i32("hw.ncpu").unwrap_or(0);
    let audio_cpu = sysctl_i32("kern.sched.laminar.audio_preferred_cpu").unwrap_or(-1);

    // 1. Short-period audio lane `(2000, 10000)` lands on `audio_preferred_cpu == 1` with 0 misses.
    let audio_out = Command::new(&exe)
        .args(["--child-audio-lane", "0", "2000", "10000", "40"])
        .output()
        .expect("smp2 audio");
    let atxt = String::from_utf8_lossy(&audio_out.stdout);
    let mut ait = atxt.split_whitespace();
    let aper: u64 = ait.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let amiss: u64 = ait.next().and_then(|s| s.parse().ok()).unwrap_or(99);
    let _athr: u64 = ait.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let _alate: u64 = ait.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let acpu: i32 = ait.next().and_then(|s| s.parse().ok()).unwrap_or(-1);

    // 2. Non-audio `(12000, 20000)` (60% > 55% non-audio cap on CPU 1) steers to CPU 0.
    let non_audio_out = Command::new(&exe)
        .args(["--child-audio-lane", "0", "12000", "20000", "10"])
        .output()
        .expect("smp2 non-audio");
    let ntxt = String::from_utf8_lossy(&non_audio_out.stdout);
    let ncpu_lane: i32 = ntxt.split_whitespace().nth(4).and_then(|s| s.parse().ok()).unwrap_or(-1);

    rec(
        work_dir,
        "smp2_audio_preferred_cpu_and_edf",
        ncpu == 2
            && sched_name == "Laminar"
            && k_ver.contains(expected_ident)
            && audio_cpu == 1
            && acpu == 1
            && aper >= 30
            && amiss == 0
            && ncpu_lane == 0,
        &format!(
            "ncpu={ncpu} sched={sched_name} ver={} audio_cpu={audio_cpu} \
             audio=(cpu={acpu},per={aper},miss={amiss}) non_audio_cpu={ncpu_lane}",
            k_ver.contains(expected_ident)
        ),
    );
}

fn run_smp1(work_dir: &Path, expected_ident: &str) {
    let exe = env::current_exe().expect("exe");
    let k_ver = sysctl_str("kern.version").unwrap_or_default();
    let sched_name = sysctl_str("kern.sched.name").unwrap_or_default();
    let ncpu = sysctl_i32("hw.ncpu").unwrap_or(0);
    let audio_cpu = sysctl_i32("kern.sched.laminar.audio_preferred_cpu").unwrap_or(-99);

    let out = Command::new(&exe)
        .args(["--child-audio-lane", "0", "2000", "10000", "35"])
        .output()
        .expect("smp1 edf");
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut it = txt.split_whitespace();
    let per: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let miss: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(99);
    let cpu: i32 = it.nth(2).and_then(|s| s.parse().ok()).unwrap_or(-1);

    let ldev = OpenOptions::new().read(true).write(true).open(LAMINAR_DEV).expect("laminar");
    let mut over = LamLaneReq {
        q_us: 8000,
        t_us: 10000,
    };
    let reject_80 = matches!(
        ioctl_mut(ldev.as_raw_fd(), LAMIOC_SPONSOR, &mut over),
        Err(ref e) if e.raw_os_error() == Some(libc::ENOSPC)
    );
    drop(ldev);

    rec(
        work_dir,
        "smp1_edf_admission_and_no_audio_reserve",
        ncpu == 1
            && sched_name == "Laminar"
            && k_ver.contains(expected_ident)
            && audio_cpu == -1
            && cpu == 0
            && per >= 25
            && miss == 0
            && reject_80,
        &format!(
            "ncpu={ncpu} sched={sched_name} ver={} audio_cpu={audio_cpu} \
             edf=(cpu={cpu},per={per},miss={miss}) reject_80={reject_80}",
            k_ver.contains(expected_ident)
        ),
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() >= 2 {
        match args[1].as_str() {
            "--child-u2-spinners" => {
                let jn = args.get(2).map(String::as_str).unwrap_or("app-gm-u2");
                std::process::exit(child_u2_spinners(jn));
            }
            "--child-wake-probe" => {
                let jn = args.get(2).map(String::as_str).unwrap_or("app-gm-u0");
                let ms = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(800);
                std::process::exit(child_wake_probe(jn, ms));
            }
            "--child-audio-lane" => {
                let jn = args.get(2).map(String::as_str).unwrap_or("0");
                let q = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1500);
                let t = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(10000);
                let p = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(40);
                std::process::exit(child_audio_lane(jn, q, t, p));
            }
            "--child-cpu-sample" => {
                let jn = args.get(2).map(String::as_str).unwrap_or("app-gm-u0");
                std::process::exit(child_cpu_sample(jn));
            }
            "--child-ctl-hold-kill" => std::process::exit(child_ctl_hold_kill()),
            "ab4" => {
                let wd = Path::new(args.get(2).map(String::as_str).unwrap_or("/opt/gm-ab"));
                let ident = args.get(3).map(String::as_str).unwrap_or("ATRIUM");
                run_ab4(wd, ident);
                return;
            }
            "smp2" => {
                let wd = Path::new(args.get(2).map(String::as_str).unwrap_or("/opt/gm-ab"));
                let ident = args.get(3).map(String::as_str).unwrap_or("ATRIUM");
                run_smp2(wd, ident);
                return;
            }
            "smp1" => {
                let wd = Path::new(args.get(2).map(String::as_str).unwrap_or("/opt/gm-ab"));
                let ident = args.get(3).map(String::as_str).unwrap_or("ATRIUM");
                run_smp1(wd, ident);
                return;
            }
            _ => {}
        }
    }
    eprintln!("usage: gm_p2_ab_bench <ab4|smp2|smp1> <work_dir> <expected_ident>");
    std::process::exit(2);
}
