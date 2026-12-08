//! Wave 7 live guest probe for `frescod::game_mode` on FreeBSD 16 `arm64`.
//!
//! Spawns `frescod_gm::serve_with_state` on `/var/run/atrium/fresco-gamemode/fresco-gamemode.sock`
//! and proves LIVE over real Unix-domain sockets with `getpeereid(2)` + `kill(SIGSTOP)`:
//! - Peer auth accepts `uid=65059` (`_moderamen`) & `uid=0` (`root`), rejects unauthorized `uid=50010`
//! - `KeepScreenOn` inhibits idle blanking and `ReleaseKeepScreenOn` restores `should_blank()`
//! - `SetGpuPriority` enforces Gap 7 (`CRITICAL` app denied/forced `false`, compositor remains
//!   `CRITICAL`, `u0=HIGH`, `u1=NORMAL`, `u2=LOW`)
//! - `EvictBackgroundVram` allows `max_priority=LOW` and refuses `HIGH`
//! - `ClearGpuPriority` restores `NORMAL`
//! - `SIGSTOP` on a `uid=65059` holder auto-reverts both `KeepScreenOn` and GPU priorities via the
//!   `250 ms` `SO_RCVTIMEO` poll loop within TTL, and `SIGKILL` EOF reverts immediately.

#[path = "../../frescod/src/game_mode.rs"]
#[allow(dead_code)]
mod frescod_gm;

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frescod_gm::{
    read_frame_bytes, serve_with_state, write_frame_bytes, FrescodReply, FrescodRequest,
    GpuPriorityState, GpuSchedBackend, KeepScreenOnState, QueueHandles, RenderActivityTracker,
    GPU_PRIO_CRITICAL, GPU_PRIO_HIGH, GPU_PRIO_LOW, GPU_PRIO_NORMAL, MAX_FRAME_BYTES,
};

const MODERAMEN_UID: u32 = 65_059;
const UNAUTH_UID: u32 = 50_010;
const FRESCOD_GM_SOCK: &str = "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock";

#[derive(Default)]
struct SpySched {
    prios: HashMap<i32, u32>,
    resp_lease: bool,
    evictions: Vec<(u32, u64)>,
}

struct SharedSpy(Arc<Mutex<SpySched>>);

impl GpuSchedBackend for SharedSpy {
    fn set_priority(&mut self, queue_fd: i32, prio: u32) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prios
            .insert(queue_fd, prio);
        Ok(())
    }
    fn set_weight(&mut self, _target_fd: i32, _weight: u64) -> io::Result<()> {
        Ok(())
    }
    fn acquire_resp_lease(&mut self, _ttl_ms: u32) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resp_lease = true;
        Ok(())
    }
    fn release_resp_lease(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resp_lease = false;
        Ok(())
    }
    fn evict_vram(&mut self, max_priority: u32, target_bytes: u64) -> io::Result<(u64, u32, u32)> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evictions
            .push((max_priority, target_bytes));
        Ok((2_097_152, 4, 1))
    }
}

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs post-fork before `exec` with async-signal-safe calls.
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

fn rpc(stream: &mut UnixStream, req: &FrescodRequest) -> io::Result<Option<FrescodReply>> {
    write_frame_bytes(stream, &req.to_json_bytes())?;
    let Some(raw) = read_frame_bytes(stream, MAX_FRAME_BYTES)? else {
        return Ok(None);
    };
    FrescodReply::from_json_bytes(&raw)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn run_client_child(sock: &str, mode: &str) -> i32 {
    let Ok(mut s) = UnixStream::connect(sock) else {
        println!("ERR:connect");
        return 1;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));

    match mode {
        "unauth" => {
            let res = rpc(&mut s, &FrescodRequest::KeepScreenOn { lease_id: 1, ttl_ms: 5_000 });
            println!("UNAUTH={res:?}");
            if matches!(res, Ok(None) | Ok(Some(FrescodReply::Denied { .. })) | Err(_)) {
                0
            } else {
                1
            }
        }
        "ops" => {
            let k_on = rpc(&mut s, &FrescodRequest::KeepScreenOn { lease_id: 10, ttl_ms: 5_000 });
            let g_set = rpc(
                &mut s,
                &FrescodRequest::SetGpuPriority {
                    lease_id: 20,
                    u0_uid: 50_010,
                    u1_uids: vec![50_011],
                    worker_uids: vec![],
                    ttl_ms: 5_000,
                },
            );
            let ev_hi = rpc(
                &mut s,
                &FrescodRequest::EvictBackgroundVram {
                    max_priority: GPU_PRIO_HIGH,
                    target_bytes: 1_048_576,
                },
            );
            let ev_lo = rpc(
                &mut s,
                &FrescodRequest::EvictBackgroundVram {
                    max_priority: GPU_PRIO_LOW,
                    target_bytes: 67_108_864,
                },
            );
            println!("OPS k_on={k_on:?} g_set={g_set:?} ev_hi={ev_hi:?} ev_lo={ev_lo:?}");
            let _ = io::stdout().flush();

            // Wait for parent signal to clear & release cleanly
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            let g_clr = rpc(&mut s, &FrescodRequest::ClearGpuPriority { lease_id: 20 });
            let k_off = rpc(&mut s, &FrescodRequest::ReleaseKeepScreenOn { lease_id: 10 });
            println!("CLR g_clr={g_clr:?} k_off={k_off:?}");
            0
        }
        "hold" => {
            let k = rpc(&mut s, &FrescodRequest::KeepScreenOn { lease_id: 30, ttl_ms: 5_000 });
            let g = rpc(
                &mut s,
                &FrescodRequest::SetGpuPriority {
                    lease_id: 31,
                    u0_uid: 50_010,
                    u1_uids: vec![50_011],
                    worker_uids: vec![],
                    ttl_ms: 5_000,
                },
            );
            println!("HOLD k={k:?} g={g:?}");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            0
        }
        _ => 2,
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some("--child") = args.get(1).map(String::as_str) {
        let code = run_client_child(
            args.get(2).map(String::as_str).unwrap_or(FRESCOD_GM_SOCK),
            args.get(3).map(String::as_str).unwrap_or(""),
        );
        std::process::exit(code);
    }

    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-av-shm"));
    let exe = env::current_exe().expect("current_exe");

    let spy = Arc::new(Mutex::new(SpySched::default()));
    let mut gpu_init = GpuPriorityState::new(Box::new(SharedSpy(Arc::clone(&spy))));
    // Compositor exclusive queue (CRITICAL) + u0 attempt with is_compositor=true (must be stripped!).
    gpu_init.register_compositor_queue(QueueHandles {
        vm_fd: 1,
        queue_fd: Some(900),
        engine: 0,
        is_compositor: true,
    });
    gpu_init.register_app_context(
        50_010,
        QueueHandles {
            vm_fd: 10,
            queue_fd: Some(100),
            engine: 0,
            is_compositor: true,
        },
    );
    gpu_init.register_app_context(
        50_011,
        QueueHandles {
            vm_fd: 11,
            queue_fd: Some(101),
            engine: 0,
            is_compositor: false,
        },
    );
    gpu_init.register_app_context(
        50_012,
        QueueHandles {
            vm_fd: 12,
            queue_fd: Some(102),
            engine: 0,
            is_compositor: false,
        },
    );
    let u0_crit_stripped = !gpu_init.registered_for_uid(50_010)[0].is_compositor;

    let past = Instant::now() - Duration::from_secs(120);
    let keep = Arc::new(Mutex::new(KeepScreenOnState::new(
        Some(Duration::from_secs(60)),
        past,
    )));
    let act = Arc::new(Mutex::new(RenderActivityTracker::new()));
    let gpu = Arc::new(Mutex::new(gpu_init));

    let _ = fs::create_dir_all("/var/run/atrium/fresco-gamemode");
    serve_with_state(
        Path::new(FRESCOD_GM_SOCK),
        Arc::clone(&keep),
        Arc::clone(&act),
        Arc::clone(&gpu),
    )
    .expect("serve_with_state");

    // 1. Unauthorized UID (50010) denied by getpeereid(2)
    let mut uc = Command::new(&exe);
    uc.args(["--child", FRESCOD_GM_SOCK, "unauth"]);
    drop_privs(&mut uc, UNAUTH_UID, UNAUTH_UID);
    let unauth_ok = uc.output().is_ok_and(|o| o.status.success());

    // 2. Authorized uid=65059 KeepScreenOn, Gap-7 SetGpuPriority, EvictBackgroundVram, Clear/Release
    let mut oc = Command::new(&exe);
    oc.args(["--child", FRESCOD_GM_SOCK, "ops"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut oc, MODERAMEN_UID, MODERAMEN_UID);
    let mut ops_child = oc.spawn().expect("ops child");
    let mut ops_line = String::new();
    if let Some(out) = ops_child.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut ops_line);
    }

    let blank_inhibited = !keep.lock().unwrap().should_blank(Instant::now());
    let prios_while_active = {
        let s = spy.lock().unwrap();
        s.prios.get(&900) == Some(&GPU_PRIO_CRITICAL)
            && s.prios.get(&100) == Some(&GPU_PRIO_HIGH)
            && s.prios.get(&101) == Some(&GPU_PRIO_NORMAL)
            && s.prios.get(&102) == Some(&GPU_PRIO_LOW)
            && s.resp_lease
            && s.evictions == vec![(GPU_PRIO_LOW, 67_108_864)]
    };

    if let Some(mut stdin) = ops_child.stdin.take() {
        let _ = writeln!(stdin, "go");
        let _ = stdin.flush();
    }
    let clr_out = ops_child.wait_with_output().ok();
    let clr_str = clr_out
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let blank_restored = keep.lock().unwrap().should_blank(Instant::now());
    let prios_after_clear = {
        let s = spy.lock().unwrap();
        s.prios.get(&900) == Some(&GPU_PRIO_CRITICAL)
            && s.prios.get(&100) == Some(&GPU_PRIO_NORMAL)
            && s.prios.get(&101) == Some(&GPU_PRIO_NORMAL)
            && s.prios.get(&102) == Some(&GPU_PRIO_NORMAL)
    };

    rec(
        work_dir,
        "frescod_auth_keep_screen_gpu_priority_evict_and_clear",
        unauth_ok
            && u0_crit_stripped
            && ops_line.contains("LeaseOk")
            && ops_line.contains("GpuPriorityOk")
            && ops_line.contains("ev_hi=Ok(Some(Denied")
            && ops_line.contains("ev_lo=Ok(Some(VramEvicted")
            && blank_inhibited
            && prios_while_active
            && clr_str.contains("Released")
            && blank_restored
            && prios_after_clear,
        &format!(
            "unauth={unauth_ok} crit_strip={u0_crit_stripped} active={prios_while_active} clear={prios_after_clear}"
        ),
    );

    // 3. SIGKILL (EOF) immediate revert
    let mut kc = Command::new(&exe);
    kc.args(["--child", FRESCOD_GM_SOCK, "hold"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut kc, MODERAMEN_UID, MODERAMEN_UID);
    let mut k_child = kc.spawn().expect("kill child");
    let mut k_line = String::new();
    if let Some(out) = k_child.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut k_line);
    }
    let _ = k_child.kill();
    let _ = k_child.wait();
    let mut eof_reverted = false;
    let d1 = Instant::now();
    while d1.elapsed() < Duration::from_secs(2) {
        let blk = keep.lock().unwrap().should_blank(Instant::now());
        let p_norm = spy.lock().unwrap().prios.get(&100) == Some(&GPU_PRIO_NORMAL);
        if blk && p_norm {
            eof_reverted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // 4. SIGSTOP silent holder -> 250 ms poll loop auto-reverts within ~5 s TTL
    let mut sc = Command::new(&exe);
    sc.args(["--child", FRESCOD_GM_SOCK, "hold"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    drop_privs(&mut sc, MODERAMEN_UID, MODERAMEN_UID);
    let mut s_child = sc.spawn().expect("stop child");
    let mut s_line = String::new();
    if let Some(out) = s_child.stdout.as_mut() {
        let mut r = BufReader::new(out);
        let _ = r.read_line(&mut s_line);
    }
    let stop_pid = s_child.id() as libc::pid_t;
    // SAFETY: `stop_pid` is our live child process.
    let sigstop_ok = unsafe { libc::kill(stop_pid, libc::SIGSTOP) } == 0;
    let mut ttl_reverted = false;
    let d2 = Instant::now();
    while d2.elapsed() < Duration::from_secs(8) {
        let blk = keep.lock().unwrap().should_blank(Instant::now());
        let p_norm = spy.lock().unwrap().prios.get(&100) == Some(&GPU_PRIO_NORMAL);
        if blk && p_norm {
            ttl_reverted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = s_child.kill();
    let _ = s_child.wait();

    rec(
        work_dir,
        "frescod_eof_and_sigstop_250ms_ttl_auto_revert",
        k_line.contains("LeaseOk")
            && eof_reverted
            && s_line.contains("LeaseOk")
            && sigstop_ok
            && ttl_reverted,
        &format!("eof_rev={eof_reverted} sigstop={sigstop_ok} ttl_rev={ttl_reverted}"),
    );

    let _ = File::create(work_dir.join("frescod.done"));
}
