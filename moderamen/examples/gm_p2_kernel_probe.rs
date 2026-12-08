//! Guest-side kernel + daemon probe for `scripts/game-mode-p2-kernel-vm-check.sh`.
//!
//! Runs inside the disposable FreeBSD 16.0-CURRENT `ATRIUM` + `Laminar` VM,
//! testing:
//! 1. Booted `ATRIUM` kernel (`uname -v`, `kern.sched.name=Laminar`, `/dev/laminar*`).
//! 2. `/dev/laminar-ctl` ABI validation, Prison 0 / Tier S1 `EPERM`, Battery Saver
//!    `AUTO` `EPERM` vs `MANUAL` elevation + `kern.sched.power_policy` preservation.
//! 3. Non-S1 `4096` weight cap, `PreferHousekeeping`/`PreferPerformance` bias,
//!    immediate `SIGKILL` `cdevpriv` dtor revert, and `SIGSTOP` `5 s` TTL expiry.
//! 4. `/dev/laminar` `LAMIOC_UPDATE_FOR` (atomic update, non-owner `EPERM`,
//!    capacity-scaled `U_lane` `ENOSPC`) & `audio_preferred_cpu` presence.
//! 5. Lag-gated high-over-low wake preemption (`kern.sched.laminar.wake_preemptions`)
//!    with `preempt_burst_cap == 4`.
//! 6. `/dev/pressure` dual-ABI (`PRESSURE_GET` 64 vs `PRESSURE_GET_V1` 16) and
//!    dead-jail slot reclamation (`kern.pressure.memory.jail_slots_reclaimed > 0`).
//! 7. Real `uid=65059` `atrium-moderamend` driving `/dev/laminar-ctl` alongside
//!    `portcullisd`, `atrium-jaild`, `praecod`, `choragusd`, and `memfed`, with
//!    `SIGKILL` dtor and `SIGSTOP` TTL cleanup of real kernel weights/posture.

use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::mem::{size_of, zeroed};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use moderamen::laminar_ctl::{
    CpuBias, LamJailCpubiasReq, LamJailWeightReq, LamLaneReqFor, LamPostureLeaseReq,
    LAMIOC_POSTURE_LEASE, LAMIOC_SET_JAIL_CPUBIAS, LAMIOC_SET_JAIL_WEIGHT, LAMIOC_UPDATE_FOR,
    LAMINAR_ACTIVATION_AUTO, LAMINAR_ACTIVATION_MANUAL, LAMINAR_JAIL_NAME_MAX,
    LAMINAR_POSTURE_GAME, LAM_JAIL_REQ_CLEAR, LAM_POSTURE_FLAG_RELEASE,
};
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

const LAMINAR_DEV: &str = "/dev/laminar";
const LAMINAR_CTL_DEV: &str = "/dev/laminar-ctl";
const PRESSURE_DEV: &str = "/dev/pressure";

const IOC_IN: libc::c_ulong = 0x8000_0000;
const IOC_OUT: libc::c_ulong = 0x4000_0000;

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

const LAMIOC_SPONSOR_FOR: libc::c_ulong = iow_sz(b'L', 5, size_of::<LamLaneReqFor>());
const LAMIOC_WITHDRAW_FOR: libc::c_ulong = iow_sz(b'L', 6, size_of::<LamLaneReqFor>());

const PRESSURE_MAX_JAILS: usize = 64;
const PRESSURE_MAX_JAILS_V1: usize = 16;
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

const PRESSURE_GET: libc::c_ulong = ior_sz(b'P', 1, size_of::<PressureSnapshot>());
const PRESSURE_GET_V1: libc::c_ulong = ior_sz(b'P', 1, size_of::<PressureSnapshotV1>());

const _: () = assert!(size_of::<PressureSnapshot>() <= 8191);
const _: () = assert!(size_of::<PressureSnapshotV1>() <= 8191);

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` executes between `fork` and `exec` using only async-signal-safe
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

fn send_signal(pid: u32, sig: i32) {
    if let Ok(p) = libc::pid_t::try_from(pid) {
        // SAFETY: `kill(2)` is invoked with a live child PID and valid signal number.
        unsafe {
            let _ = libc::kill(p, sig);
        }
    }
}

fn current_tid() -> i32 {
    #[cfg(target_os = "freebsd")]
    {
        extern "C" {
            fn thr_self(id: *mut libc::c_long) -> libc::c_int;
        }
        let mut id: libc::c_long = 0;
        // SAFETY: `thr_self` writes the calling thread's kernel `lwpid_t` into `id`.
        if unsafe { thr_self(&mut id) } == 0 {
            return i32::try_from(id).unwrap_or(-1);
        }
    }
    -1
}

fn jail_attach_id(jid: i32) -> i32 {
    #[cfg(target_os = "freebsd")]
    {
        // SAFETY: `jail_attach` attaches this child process to `jid` created by the parent.
        unsafe { libc::jail_attach(jid) }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let _ = jid;
        -1
    }
}

fn sysctl_str(name: &str) -> io::Result<String> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL"))?;
    let mut len: libc::size_t = 0;
    // SAFETY: First `sysctlbyname` queries required buffer size into stack `len`.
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
    // SAFETY: `buf` is valid writable memory of `out_len` bytes for `sysctlbyname`.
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
    // SAFETY: `val` is a stack `i32` matching `len`.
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
    // SAFETY: `val` is a stack `u64` matching `len`.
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
    // SAFETY: Caller passes an open device descriptor `fd` and valid `#[repr(C)]` `arg`
    // matching the ioctl request size encoding.
    let rc = unsafe { libc::ioctl(fd, req, arg as *mut T) };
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
        std::thread::sleep(Duration::from_millis(80));
    }
    pred()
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

// --- Child helpers ---

fn child_tid_sleep() -> i32 {
    println!("{} {}", std::process::id(), current_tid());
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn child_ctl_hold(ttl_ms: u32, jail_name: &str, jid_hint: i32) -> i32 {
    let Ok(f) = OpenOptions::new().read(true).write(true).open(LAMINAR_CTL_DEV) else {
        eprintln!("ERR:open_ctl");
        return 1;
    };
    let fd = f.as_raw_fd();
    let mut pr = posture_req(LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_MANUAL, ttl_ms, 0);
    if let Err(e) = ioctl_mut(fd, LAMIOC_POSTURE_LEASE, &mut pr) {
        eprintln!("ERR:posture:{e}");
        return 1;
    }
    let mut wr = jail_weight_req(jail_name, jid_hint, 101, 8192, ttl_ms, 0);
    if let Err(e) = ioctl_mut(fd, LAMIOC_SET_JAIL_WEIGHT, &mut wr) {
        eprintln!("ERR:weight:{e}");
        return 1;
    }
    let mut br = jail_cpubias_req(
        jail_name,
        jid_hint,
        101,
        CpuBias::PreferHousekeeping as u32,
        ttl_ms,
        0,
    );
    if let Err(e) = ioctl_mut(fd, LAMIOC_SET_JAIL_CPUBIAS, &mut br) {
        eprintln!("ERR:cpubias:{e}");
        return 1;
    }
    println!("HELD");
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn child_spin_cpu0(jail_name: &str, mode: &str) -> i32 {
    let pid_str = std::process::id().to_string();
    if mode == "spin" {
        match Command::new("cpuset").args(["-l", "0", "-p", &pid_str]).status() {
            Ok(st) if st.success() => {}
            other => {
                eprintln!("ERR:cpuset:{other:?}");
                return 1;
            }
        }
        if let Some(jid) = jls_jid(jail_name) {
            let rc = jail_attach_id(jid);
            if rc != 0 {
                eprintln!("ERR:jail_attach:{}", io::Error::last_os_error());
                return 1;
            }
        }
        println!("READY");
        let _ = io::stdout().flush();
        let end = Instant::now() + Duration::from_secs(6);
        let mut x = 1u64;
        while Instant::now() < end {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            std::hint::black_box(x);
        }
        return 0;
    }

    // Wake mode: attach single-threaded first, then spawn `waker` (CPU 1) and pin `main` (CPU 0)
    // synchronized via `std::sync::Condvar` (`umtx`, pri=0 -> `laminar_is_timeshare == true`).
    if let Some(jid) = jls_jid(jail_name) {
        let rc = jail_attach_id(jid);
        if rc != 0 {
            eprintln!("ERR:jail_attach:{}", io::Error::last_os_error());
            return 1;
        }
    }
    use std::sync::{Arc, Condvar, Mutex};
    let main_tid = current_tid();
    let tid_pair = Arc::new((Mutex::new(Option::<i32>::None), Condvar::new()));
    let wake_pair = Arc::new((Mutex::new((false, false, false)), Condvar::new()));

    let tp2 = tid_pair.clone();
    let wp2 = wake_pair.clone();
    let waker = std::thread::spawn(move || {
        let wt = current_tid();
        {
            let (lk, cv) = &*tp2;
            let mut g = lk.lock().unwrap();
            *g = Some(wt);
            cv.notify_all();
        }
        let (lk, cv) = &*wp2;
        for _ in 0..30 {
            {
                let mut g = lk.lock().unwrap();
                while !g.0 && !g.2 {
                    g = cv.wait(g).unwrap();
                }
                if g.2 {
                    break;
                }
                g.0 = false;
            }
            std::thread::sleep(Duration::from_millis(20));
            {
                let mut g = lk.lock().unwrap();
                g.1 = true;
                cv.notify_all();
            }
        }
    });

    let waker_tid = {
        let (lk, cv) = &*tid_pair;
        let mut g = lk.lock().unwrap();
        while g.is_none() {
            g = cv.wait(g).unwrap();
        }
        g.unwrap_or(-1)
    };
    let s0 = Command::new("cpuset")
        .args(["-l", "0", "-t", &main_tid.to_string()])
        .status();
    let s1 = Command::new("cpuset")
        .args(["-l", "1", "-t", &waker_tid.to_string()])
        .status();
    if !matches!(s0, Ok(ref s) if s.success()) || !matches!(s1, Ok(ref s) if s.success()) {
        eprintln!("ERR:cpuset_t:s0={s0:?}:s1={s1:?}");
        let (lk, cv) = &*wake_pair;
        if let Ok(mut g) = lk.lock() {
            g.2 = true;
            cv.notify_all();
        }
        let _ = waker.join();
        return 1;
    }
    println!("READY");
    let _ = io::stdout().flush();

    let (lk, cv) = &*wake_pair;
    for _ in 0..30 {
        let mut g = lk.lock().unwrap();
        g.1 = false;
        g.0 = true;
        cv.notify_all();
        while !g.1 && !g.2 {
            g = cv.wait(g).unwrap();
        }
        let mut x = 1u64;
        for _ in 0..5_000 {
            x = x.wrapping_add(3);
            std::hint::black_box(x);
        }
    }
    let _ = waker.join();
    0
}

fn child_pressure_alloc(jid: i32) -> i32 {
    if jail_attach_id(jid) != 0 {
        return 1;
    }
    let jid_token = format!("jail {jid} ");
    let mut regions: Vec<(*mut libc::c_void, usize)> = Vec::new();
    let chunk = 16 * 1024 * 1024usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        // SAFETY: Anonymous private RW mapping of fixed `chunk` size.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                chunk,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            break;
        }
        // SAFETY: `ptr` points to `chunk` mapped bytes; stride-4096 commits physical pages.
        unsafe {
            let p = ptr.cast::<u8>();
            let mut off = 0usize;
            while off < chunk {
                std::ptr::write_volatile(p.add(off), 0xA5);
                off += 4096;
            }
        }
        regions.push((ptr, chunk));
        if sysctl_str("kern.pressure.memory.jails")
            .map(|s| s.contains(&jid_token))
            .unwrap_or(false)
        {
            println!("STALLED");
            break;
        }
    }
    for (ptr, len) in regions {
        // SAFETY: Matches earlier `mmap` pointer and length.
        unsafe {
            let _ = libc::munmap(ptr, len);
        }
    }
    0
}

fn run_wm_session_child() -> i32 {
    let Ok(mut s) = UnixStream::connect(WM_SOCK) else {
        println!(r#"{{"err":"connect"}}"#);
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let req = WmLeaseRequest {
        lease_id: 201,
        focused_uid: 50_010,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Manual,
    };
    if let Err(e) = write_frame(&mut s, &WmFrame::Acquire(req)) {
        println!("{}", serde_json::json!({ "err": e.to_string() }));
        return 1;
    }
    match read_frame::<WmReply, _>(&mut s) {
        Ok(Some(rep)) => println!("{}", serde_json::to_string(&rep).unwrap_or_default()),
        _ => return 1,
    }
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_lyra_stub_child(sock_path: &str) -> i32 {
    let _ = fs::remove_file(sock_path);
    let Ok(listener) = UnixListener::bind(sock_path) else {
        return 1;
    };
    while let Ok((mut stream, _)) = listener.accept() {
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            while let Ok(n) = std::io::Read::read(&mut stream, &mut buf) {
                if n == 0 {
                    break;
                }
            }
        });
    }
    0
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

fn expect_errno(res: io::Result<()>, expected: i32) -> bool {
    matches!(res, Err(ref e) if e.raw_os_error() == Some(expected))
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() >= 2 {
        match args[1].as_str() {
            "--child-tid-sleep" => std::process::exit(child_tid_sleep()),
            "--child-ctl-hold" => {
                let ttl: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(8000);
                let name = args.get(3).map(String::as_str).unwrap_or("app-org-atrium-game");
                let jid: i32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
                std::process::exit(child_ctl_hold(ttl, name, jid));
            }
            "--child-spin-cpu0" => {
                let jn = args.get(2).map(String::as_str).unwrap_or("");
                let mode = args.get(3).map(String::as_str).unwrap_or("spin");
                std::process::exit(child_spin_cpu0(jn, mode));
            }
            "--child-pressure-alloc" => {
                let jid: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                std::process::exit(child_pressure_alloc(jid));
            }
            "--child-wm-session" => std::process::exit(run_wm_session_child()),
            "--child-lyra-stub" => {
                let p = args.get(2).map(String::as_str).unwrap_or("/tmp/lyra.sock");
                std::process::exit(run_lyra_stub_child(p));
            }
            _ => {}
        }
    }

    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-p2"));
    let expected_ident = args.get(2).map(String::as_str).unwrap_or("ATRIUM");
    let exe = env::current_exe().expect("current_exe");

    // Create baseline real FreeBSD jails for tests.
    let jid_game = ensure_jail("app-org-atrium-game").expect("create app-org-atrium-game");
    let jid_nav = ensure_jail("app-org-atrium-navigator").expect("create app-org-atrium-navigator");
    let jid_fresco = ensure_jail("atrium-frescod").expect("create atrium-frescod");

    // 1. Verify booted ATRIUM + Laminar kernel and device nodes.
    let k_ver = sysctl_str("kern.version").unwrap_or_default();
    let sched_name = sysctl_str("kern.sched.name").unwrap_or_default();
    let lam_meta = fs::metadata(LAMINAR_DEV);
    let ctl_meta = fs::metadata(LAMINAR_CTL_DEV);
    let dev_ok = match (&lam_meta, &ctl_meta) {
        (Ok(_), Ok(cm)) => (cm.mode() & 0o777) == 0o660 && cm.uid() == 0 && cm.gid() == MODERAMEN_UID,
        _ => false,
    };
    let kernel_ok = k_ver.contains(expected_ident) && sched_name == "Laminar" && dev_ok;
    rec(
        work_dir,
        "booted_atrium_laminar_kernel",
        kernel_ok,
        &format!(
            "sched={sched_name} ver_match={} ctl_mode={:?} ctl_gid={:?}",
            k_ver.contains(expected_ident),
            ctl_meta.as_ref().map(|m| format!("{:o}", m.mode() & 0o777)),
            ctl_meta.as_ref().map(|m| m.gid()),
        ),
    );

    // 2. /dev/laminar-ctl ABI validation + Prison 0 / Tier S1 EPERM + ENOENT.
    let ctl = OpenOptions::new()
        .read(true)
        .write(true)
        .open(LAMINAR_CTL_DEV)
        .expect("open /dev/laminar-ctl");
    let cfd = ctl.as_raw_fd();

    let mut bad_sz = jail_weight_req("app-org-atrium-game", jid_game, 101, 4096, 6000, 0);
    bad_sz.struct_size = 12;
    let r_bad_sz = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_sz), libc::EINVAL);

    let mut bad_res = jail_weight_req("app-org-atrium-game", jid_game, 101, 4096, 6000, 0);
    bad_res._reserved = 1;
    let r_bad_res = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_res), libc::EINVAL);

    let mut bad_ttl = jail_weight_req("app-org-atrium-game", jid_game, 101, 4096, 4999, 0);
    let r_bad_ttl = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_ttl), libc::EINVAL);

    let mut bad_gen = jail_weight_req("app-org-atrium-game", jid_game, 0, 4096, 6000, 0);
    let r_bad_gen = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_gen), libc::EINVAL);

    let mut bad_p0_w = jail_weight_req("0", 0, 1, 4096, 6000, 0);
    let r_p0_w = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_p0_w), libc::EPERM);

    let mut bad_p0_b = jail_cpubias_req("prison0", 0, 1, CpuBias::PreferPerformance as u32, 6000, 0);
    let r_p0_b = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_CPUBIAS, &mut bad_p0_b), libc::EPERM);

    let mut bad_s1_w = jail_weight_req("atrium-frescod", jid_fresco, 10, 4096, 6000, 0);
    let r_s1_w = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_s1_w), libc::EPERM);

    let mut bad_s1_b = jail_cpubias_req("atrium-frescod", jid_fresco, 10, CpuBias::PreferHousekeeping as u32, 6000, 0);
    let r_s1_b = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_CPUBIAS, &mut bad_s1_b), libc::EPERM);

    let mut bad_missing = jail_weight_req("nonexistent-jail-w5", 0, 1, 2048, 6000, 0);
    let r_missing = expect_errno(ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut bad_missing), libc::ENOENT);

    let mut set_nav = jail_weight_req("app-org-atrium-navigator", jid_nav, 104, 2048, 6000, 0);
    let set_ok = ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut set_nav).is_ok()
        && kern_sched_jail_weight(jid_nav) == Some(2048);
    let mut clr_nav = jail_weight_req("app-org-atrium-navigator", jid_nav, 104, 0, 0, LAM_JAIL_REQ_CLEAR);
    let clr_ok = ioctl_mut(cfd, LAMIOC_SET_JAIL_WEIGHT, &mut clr_nav).is_ok()
        && kern_sched_jail_weight(jid_nav) == Some(1024);

    rec(
        work_dir,
        "laminar_ctl_validation_and_tier_guards",
        r_bad_sz && r_bad_res && r_bad_ttl && r_bad_gen && r_p0_w && r_p0_b
            && r_s1_w && r_s1_b && r_missing && set_ok && clr_ok,
        &format!(
            "sz={r_bad_sz} res={r_bad_res} ttl={r_bad_ttl} gen={r_bad_gen} \
             p0_w={r_p0_w} p0_b={r_p0_b} s1_w={r_s1_w} s1_b={r_s1_b} missing={r_missing} \
             set={set_ok} clr={clr_ok}"
        ),
    );

    // 3. Battery Saver guard + posture lease isolation (never mutates power_policy).
    let orig_pp = sysctl_i32("kern.sched.power_policy").unwrap_or(5);
    let _ = sysctl_set_i32("kern.sched.power_policy", 2);
    let eff_bs = sysctl_i32("kern.sched.effective_power_policy").unwrap_or(-1);
    let mut pr_auto = posture_req(LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_AUTO, 6000, 0);
    let auto_eperm = expect_errno(ioctl_mut(cfd, LAMIOC_POSTURE_LEASE, &mut pr_auto), libc::EPERM);
    let mut pr_man = posture_req(LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_MANUAL, 6000, 0);
    let man_ok = ioctl_mut(cfd, LAMIOC_POSTURE_LEASE, &mut pr_man).is_ok();
    let pp_still_2 = sysctl_i32("kern.sched.power_policy").unwrap_or(-1) == 2;
    let eff_elevated = sysctl_i32("kern.sched.effective_power_policy").unwrap_or(-1) == 9;
    let mut pr_rel = posture_req(0, LAMINAR_ACTIVATION_MANUAL, 0, LAM_POSTURE_FLAG_RELEASE);
    let rel_ok = ioctl_mut(cfd, LAMIOC_POSTURE_LEASE, &mut pr_rel).is_ok();
    let eff_restored = sysctl_i32("kern.sched.effective_power_policy").unwrap_or(-1) == 2;
    let _ = sysctl_set_i32("kern.sched.power_policy", orig_pp);
    drop(ctl);
    rec(
        work_dir,
        "laminar_ctl_battery_saver_and_posture",
        eff_bs == 2 && auto_eperm && man_ok && pp_still_2 && eff_elevated && rel_ok && eff_restored,
        &format!(
            "eff_bs={eff_bs} auto_eperm={auto_eperm} man_ok={man_ok} \
             pp_2={pp_still_2} eff_9={eff_elevated} rel={rel_ok} eff_2={eff_restored}"
        ),
    );

    // 4. Weight cap (8192 -> 4096) + immediate SIGKILL cdevpriv dtor revert.
    let mut hold1 = Command::new(&exe)
        .args(["--child-ctl-hold", "8000", "app-org-atrium-game", &jid_game.to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hold1");
    let mut line1 = String::new();
    if let Some(so) = hold1.stdout.take() {
        let _ = BufReader::new(so).read_line(&mut line1);
    }
    let cap_w = kern_sched_jail_weight(jid_game);
    let cap_eff = sysctl_i32("kern.sched.effective_power_policy").ok();
    let _ = hold1.kill();
    let _ = hold1.wait();
    let after_kill_w = kern_sched_jail_weight(jid_game);
    let after_kill_eff = sysctl_i32("kern.sched.effective_power_policy").ok();
    rec(
        work_dir,
        "laminar_ctl_cap_and_sigkill_dtor",
        line1.trim() == "HELD"
            && cap_w == Some(4096)
            && cap_eff == Some(9)
            && after_kill_w == Some(1024)
            && after_kill_eff == Some(orig_pp),
        &format!(
            "held={:?} cap_w={cap_w:?} cap_eff={cap_eff:?} \
             after_w={after_kill_w:?} after_eff={after_kill_eff:?}",
            line1.trim()
        ),
    );

    // 5. SIGSTOP child holding /dev/laminar-ctl -> 5s TTL callout sweep reverts.
    let mut hold2 = Command::new(&exe)
        .args(["--child-ctl-hold", "5000", "app-org-atrium-game", &jid_game.to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hold2");
    let mut line2 = String::new();
    if let Some(so) = hold2.stdout.take() {
        let _ = BufReader::new(so).read_line(&mut line2);
    }
    let w_before_stop = kern_sched_jail_weight(jid_game);
    send_signal(hold2.id(), libc::SIGSTOP);
    let ttl_reverted = poll_until(Duration::from_millis(7500), || {
        kern_sched_jail_weight(jid_game) == Some(1024)
            && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(orig_pp)
    });
    let _ = hold2.kill();
    let _ = hold2.wait();
    rec(
        work_dir,
        "laminar_ctl_sigstop_ttl_expiry",
        line2.trim() == "HELD" && w_before_stop == Some(4096) && ttl_reverted,
        &format!("w_before={w_before_stop:?} ttl_reverted={ttl_reverted}"),
    );

    // 6. /dev/laminar LAMIOC_UPDATE_FOR + non-owner EPERM + capacity-scaled ENOSPC.
    let mut tid_child = Command::new(&exe)
        .arg("--child-tid-sleep")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn tid child");
    let mut tid_line = String::new();
    if let Some(so) = tid_child.stdout.take() {
        let _ = BufReader::new(so).read_line(&mut tid_line);
    }
    let mut tok = tid_line.split_whitespace();
    let c_pid: i32 = tok.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let c_tid: i32 = tok.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    let l1 = OpenOptions::new().read(true).write(true).open(LAMINAR_DEV).expect("open /dev/laminar fd1");
    let l2 = OpenOptions::new().read(true).write(true).open(LAMINAR_DEV).expect("open /dev/laminar fd2");
    let mut req_s = LamLaneReqFor {
        pid: c_pid,
        tid: c_tid,
        q_us: 2000,
        t_us: 16667,
        anchor_ns: 0,
    };
    let sp_ok = ioctl_mut(l1.as_raw_fd(), LAMIOC_SPONSOR_FOR, &mut req_s).is_ok();
    let mut req_u_other = LamLaneReqFor {
        pid: c_pid,
        tid: c_tid,
        q_us: 2500,
        t_us: 16667,
        anchor_ns: 0,
    };
    let non_owner_eperm = expect_errno(ioctl_mut(l2.as_raw_fd(), LAMIOC_UPDATE_FOR, &mut req_u_other), libc::EPERM);
    let mut req_u1 = LamLaneReqFor {
        pid: c_pid,
        tid: c_tid,
        q_us: 3000,
        t_us: 8333,
        anchor_ns: 0,
    };
    let u1_ok = ioctl_mut(l1.as_raw_fd(), LAMIOC_UPDATE_FOR, &mut req_u1).is_ok();

    let ncpu = sysctl_i32("hw.ncpu").unwrap_or(4).clamp(1, 32);
    let audio_cpu = sysctl_i32("kern.sched.laminar.audio_preferred_cpu").unwrap_or(-1);
    let orig_cap = sysctl_i32("kern.sched.laminar.cpu0.capacity").unwrap_or(100);
    let capped_cap = (orig_cap / 4).max(1);
    for c in 0..ncpu {
        let _ = sysctl_set_i32(&format!("kern.sched.laminar.cpu{c}.capacity"), capped_cap);
    }
    let mut req_over = LamLaneReqFor {
        pid: c_pid,
        tid: c_tid,
        q_us: 4000,
        t_us: 10000,
        anchor_ns: 0,
    };
    let cap_enospc = expect_errno(ioctl_mut(l1.as_raw_fd(), LAMIOC_UPDATE_FOR, &mut req_over), libc::ENOSPC);
    let mut req_fit = LamLaneReqFor {
        pid: c_pid,
        tid: c_tid,
        q_us: 1000,
        t_us: 10000,
        anchor_ns: 0,
    };
    let cap_fit_ok = ioctl_mut(l1.as_raw_fd(), LAMIOC_UPDATE_FOR, &mut req_fit).is_ok();
    for c in 0..ncpu {
        let _ = sysctl_set_i32(&format!("kern.sched.laminar.cpu{c}.capacity"), orig_cap);
    }
    let _ = ioctl_mut(l1.as_raw_fd(), LAMIOC_WITHDRAW_FOR, &mut req_fit);
    drop(l2);
    drop(l1);
    let _ = tid_child.kill();
    let _ = tid_child.wait();
    rec(
        work_dir,
        "laminar_update_for_and_capacity_admission",
        sp_ok && non_owner_eperm && u1_ok && cap_enospc && cap_fit_ok && (ncpu < 2 || audio_cpu >= 0),
        &format!(
            "sp={sp_ok} eperm={non_owner_eperm} u1={u1_ok} \
             enospc={cap_enospc} fit={cap_fit_ok} ncpu={ncpu} audio_cpu={audio_cpu}"
        ),
    );

    // 7. Lag-gated wake preemption + preempt_burst_cap == 4.
    let burst_cap = sysctl_i32("kern.sched.laminar.preempt_burst_cap").unwrap_or(-1);
    let ctl_w = OpenOptions::new().read(true).write(true).open(LAMINAR_CTL_DEV).expect("ctl wake");
    let _ = ioctl_mut(
        ctl_w.as_raw_fd(),
        LAMIOC_SET_JAIL_WEIGHT,
        &mut jail_weight_req("app-org-atrium-game", jid_game, 101, 4096, 8000, 0),
    );
    let _ = ioctl_mut(
        ctl_w.as_raw_fd(),
        LAMIOC_SET_JAIL_WEIGHT,
        &mut jail_weight_req("app-org-atrium-navigator", jid_nav, 104, 64, 8000, 0),
    );
    let pre_before = sysctl_u64("kern.sched.laminar.wake_preemptions").unwrap_or(0);
    let mut low = Command::new(&exe)
        .args(["--child-spin-cpu0", "app-org-atrium-navigator", "spin"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn low spin");
    let mut low_line = String::new();
    if let Some(so) = low.stdout.take() {
        let _ = BufReader::new(so).read_line(&mut low_line);
    }
    std::thread::sleep(Duration::from_millis(150));
    let mut hi = Command::new(&exe)
        .args(["--child-spin-cpu0", "app-org-atrium-game", "wake"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hi wake");
    let _ = hi.wait();
    let _ = low.kill();
    let _ = low.wait();
    let pre_after = sysctl_u64("kern.sched.laminar.wake_preemptions").unwrap_or(0);
    drop(ctl_w);
    rec(
        work_dir,
        "laminar_wake_preempt_and_burst_cap",
        burst_cap == 4 && pre_after > pre_before,
        &format!("burst_cap={burst_cap} before={pre_before} after={pre_after}"),
    );

    // 8. /dev/pressure dual-ABI (64 vs 16) + dead-jail slot reclamation.
    let mut extra_jails = Vec::new();
    for idx in 1..=18u32 {
        let jn = format!("p2-slot-{idx:02}");
        if ensure_jail(&jn).is_ok() {
            extra_jails.push(jn);
        }
    }
    let pdev = File::open(PRESSURE_DEV).expect("open /dev/pressure");
    // SAFETY: `PressureSnapshot` and `PressureSnapshotV1` are plain `#[repr(C)]` buffers.
    let mut snap2: PressureSnapshot = unsafe { zeroed() };
    // SAFETY: Matches above.
    let mut snap1: PressureSnapshotV1 = unsafe { zeroed() };
    let get2_ok = ioctl_mut(pdev.as_raw_fd(), PRESSURE_GET, &mut snap2).is_ok();
    let get1_ok = ioctl_mut(pdev.as_raw_fd(), PRESSURE_GET_V1, &mut snap1).is_ok();
    for jn in &extra_jails {
        remove_jail(jn);
    }

    let reclaimed_before = sysctl_u64("kern.pressure.memory.jail_slots_reclaimed").unwrap_or(0);
    let eph_name = "p2-stall-reclaim";
    let eph_jid = ensure_jail(eph_name).unwrap_or(0);
    let mut stalled = false;
    if eph_jid > 0 {
        if let Ok(mut pa) = Command::new(&exe)
            .args(["--child-pressure-alloc", &eph_jid.to_string()])
            .stdout(Stdio::piped())
            .spawn()
        {
            let mut pl = String::new();
            if let Some(so) = pa.stdout.take() {
                let _ = BufReader::new(so).read_line(&mut pl);
            }
            stalled = pl.trim() == "STALLED";
            let _ = pa.wait();
        }
        remove_jail(eph_name);
        let mut snap_reclaim: PressureSnapshot = unsafe { zeroed() };
        let _ = ioctl_mut(pdev.as_raw_fd(), PRESSURE_GET, &mut snap_reclaim);
    }
    let reclaimed_after = sysctl_u64("kern.pressure.memory.jail_slots_reclaimed").unwrap_or(0);
    drop(pdev);
    rec(
        work_dir,
        "dev_pressure_dual_abi_and_reclaim",
        get2_ok
            && get1_ok
            && snap2.njails >= 18
            && snap1.njails == 16
            && stalled
            && reclaimed_after > reclaimed_before,
        &format!(
            "get2={get2_ok}(nj={}) get1={get1_ok}(nj={}) stalled={stalled} \
             reclaim={reclaimed_before}->{reclaimed_after}",
            snap2.njails, snap1.njails
        ),
    );

    // 9. Real uid=65059 atrium-moderamend driving /dev/laminar-ctl end-to-end.
    let mut md = spawn_moderamend(work_dir).expect("spawn moderamend");
    let mut st = UnixStream::connect(ST_SOCK).expect("connect status");
    let _ = read_status(&mut st, Duration::from_secs(2));
    let (mut wm1, rep1) = spawn_wm_session(&exe, 50_001).expect("spawn wm1");
    let _ = read_status(&mut st, Duration::from_secs(3));
    let w_game_active = poll_until(Duration::from_secs(2), || kern_sched_jail_weight(jid_game) == Some(4096));
    let w_nav_active = kern_sched_jail_weight(jid_nav) == Some(64);
    let eff_active = sysctl_i32("kern.sched.effective_power_policy").ok() == Some(9);

    let _ = md.kill();
    let _ = md.wait();
    let _ = wm1.kill();
    let _ = wm1.wait();
    drop(st);
    let eof_reverted = poll_until(Duration::from_secs(2), || {
        kern_sched_jail_weight(jid_game) == Some(1024)
            && kern_sched_jail_weight(jid_nav) == Some(1024)
            && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(orig_pp)
    });

    // Restart moderamend, acquire, and SIGSTOP -> <= 10 s kernel TTL callout cleanup.
    let mut md2 = spawn_moderamend(work_dir).expect("respawn moderamend");
    let mut st2 = UnixStream::connect(ST_SOCK).expect("connect status2");
    let _ = read_status(&mut st2, Duration::from_secs(2));
    let (mut wm2, _) = spawn_wm_session(&exe, 50_001).expect("spawn wm2");
    let _ = read_status(&mut st2, Duration::from_secs(3));
    let re_active = poll_until(Duration::from_secs(2), || kern_sched_jail_weight(jid_game) == Some(4096));
    send_signal(md2.id(), libc::SIGSTOP);
    let sigstop_ttl_reverted = poll_until(Duration::from_secs(12), || {
        kern_sched_jail_weight(jid_game) == Some(1024)
            && kern_sched_jail_weight(jid_nav) == Some(1024)
            && sysctl_i32("kern.sched.effective_power_policy").ok() == Some(orig_pp)
    });
    let _ = md2.kill();
    let _ = md2.wait();
    let _ = wm2.kill();
    let _ = wm2.wait();
    drop(st2);

    rec(
        work_dir,
        "real_moderamend_laminar_ctl_e2e",
        rep1.contains(r#""kind":"granted""#)
            && w_game_active
            && w_nav_active
            && eff_active
            && eof_reverted
            && re_active
            && sigstop_ttl_reverted,
        &format!(
            "rep1={rep1} game_4096={w_game_active} nav_64={w_nav_active} eff_9={eff_active} \
             eof_rev={eof_reverted} re_act={re_active} stop_ttl_rev={sigstop_ttl_reverted}"
        ),
    );

    remove_jail("atrium-frescod");
    remove_jail("app-org-atrium-navigator");
    remove_jail("app-org-atrium-game");
    let _ = File::create(work_dir.join("probe.done"));
}
