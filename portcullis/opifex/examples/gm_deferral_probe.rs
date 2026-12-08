//! Guest helper probe for `scripts/game-mode-deferral-vm-check.sh`.
//!
//! Exercises `opifex::moderamen` + `opifex::daemon::Daemon`, drives `moderamend-wm.sock`
//! as `uid 50001` (`org.atrium.forum-wm`), and serves adversarial oversized (`> 16 KiB`)
//! and malformed status-socket payloads for fail-open verification across `opifex`,
//! `atrium-mail`, and `atrium-liveupd`.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opifex::daemon::{Daemon, KlpApplier, KlpHost, OsStageArgs, OsStager};
use opifex::moderamen::{
    is_game_mode_active_at, should_defer_unattended_tick, MAX_FRAME_BYTES,
    MAX_SECURITY_DEFERRAL_SECS,
};
use opifex_catalog as oc;
use serde::{Deserialize, Serialize};

const FORUM_WM_UID: u32 = 50_001;
const MAX_WM_FRAME: usize = 64 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `on_signal` only stores to an `AtomicBool`; `SIG_IGN` ignores SIGPIPE.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WmFrameOut {
    Acquire {
        lease_id: u64,
        focused_uid: u32,
        surface_id: u32,
        output_id: u32,
        profile: &'static str,
        target_period_us: u64,
        activated_by: &'static str,
    },
    Heartbeat {
        lease_id: u64,
    },
    Revoke {
        lease_id: u64,
    },
}

#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WmReplyIn {
    Granted {
        lease_id: u64,
        owner: String,
        jail_name: String,
        jail_gen: u64,
    },
    HeartbeatOk {
        #[allow(dead_code)]
        lease_id: u64,
    },
    Denied {
        reason: String,
    },
    Revoked {
        #[allow(dead_code)]
        lease_id: u64,
    },
    FocusDebounce {
        #[allow(dead_code)]
        lease_id: u64,
    },
}

fn write_wm_frame(stream: &mut UnixStream, frame: &WmFrameOut) -> io::Result<()> {
    let body = serde_json::to_vec(frame)?;
    let len = u32::try_from(body.len()).map_err(|_| io::Error::other("frame too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_wm_frame(stream: &mut UnixStream) -> io::Result<WmReplyIn> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_WM_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid wm reply length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("wm json: {e}")))
}

fn cmd_acquire_lease(wm_sock: &str, focused_uid: u32, lease_id: u64, ready_file: &str) -> i32 {
    install_signal_handlers();
    // SAFETY: drops privileges to session `org.atrium.forum-wm` (uid/gid 50001)
    // before connecting to `moderamend-wm.sock`.
    unsafe {
        if libc::setgid(FORUM_WM_UID) != 0 || libc::setuid(FORUM_WM_UID) != 0 {
            eprintln!("gm_deferral_probe: setuid/setgid {FORUM_WM_UID} failed");
            return 1;
        }
    }
    let mut stream = match UnixStream::connect(wm_sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("gm_deferral_probe: connect {wm_sock}: {e}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let acq = WmFrameOut::Acquire {
        lease_id,
        focused_uid,
        surface_id: 1,
        output_id: 1,
        profile: "interactive_realtime",
        target_period_us: 16_667,
        activated_by: "manual",
    };
    if let Err(e) = write_wm_frame(&mut stream, &acq) {
        eprintln!("gm_deferral_probe: send acquire: {e}");
        return 1;
    }
    match read_wm_frame(&mut stream) {
        Ok(WmReplyIn::Granted {
            lease_id: id,
            owner,
            jail_name,
            jail_gen,
        }) => {
            println!("granted lease={id} owner={owner} jail={jail_name} gen={jail_gen}");
            if let Err(e) = fs::write(
                ready_file,
                format!("granted\t{id}\t{owner}\t{jail_name}\t{jail_gen}\n"),
            ) {
                eprintln!("gm_deferral_probe: write {ready_file}: {e}");
                return 1;
            }
        }
        Ok(WmReplyIn::Denied { reason }) => {
            eprintln!("gm_deferral_probe: acquire denied: {reason}");
            return 1;
        }
        Ok(other) => {
            eprintln!("gm_deferral_probe: unexpected reply: {other:?}");
            return 1;
        }
        Err(e) => {
            eprintln!("gm_deferral_probe: read acquire reply: {e}");
            return 1;
        }
    }

    while !STOP.load(Ordering::SeqCst) {
        for _ in 0..15 {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if write_wm_frame(&mut stream, &WmFrameOut::Heartbeat { lease_id }).is_err() {
            break;
        }
        match read_wm_frame(&mut stream) {
            Ok(WmReplyIn::HeartbeatOk { .. }) => {}
            _ => break,
        }
    }
    let _ = write_wm_frame(&mut stream, &WmFrameOut::Revoke { lease_id });
    0
}

struct DummyHost;
impl KlpHost for DummyHost {
    fn arch(&self) -> &str {
        "aarch64"
    }
    fn min_epoch(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn target_build_id(&self, _target_name: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
}

struct DummyApplier;
impl KlpApplier for DummyApplier {
    fn apply_klp(
        &self,
        _ko: &Path,
        _sig: &Path,
        _e: &oc::boot::KlpCatalogEntry,
    ) -> Result<(), String> {
        Ok(())
    }
}

struct DummyStager;
impl OsStager for DummyStager {
    fn stage_os(&self, _args: &OsStageArgs<'_>) -> Result<String, String> {
        Ok("ok".into())
    }
}

fn cmd_check_opifex(sock_path: &str, work_dir: &str) -> i32 {
    let sock = Path::new(sock_path);
    let base = PathBuf::from(work_dir);
    let root = base.join("root");
    let state = base.join("state");
    let revisions_dir = state.join("revisions");
    let orphan_rev = revisions_dir.join("a".repeat(64));
    if let Err(e) = fs::create_dir_all(&root)
        .and_then(|_| fs::create_dir_all(&revisions_dir))
        .and_then(|_| fs::write(&orphan_rev, b"{}"))
    {
        eprintln!("gm_deferral_probe: mkdir: {e}");
        return 1;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);

    let active = is_game_mode_active_at(sock);
    let fresh = should_defer_unattended_tick(sock, None, now);
    let capped = should_defer_unattended_tick(sock, Some(now.saturating_sub(MAX_SECURITY_DEFERRAL_SECS + 5)), now);

    let daemon = Daemon {
        root: root.clone(),
        state: state.clone(),
        root_toml: base.join("root.toml"),
        check_bin: base.join("opifex-check"),
        sandbox: false,
        worker_uid: 0,
        sheet_uid: Some(65042),
        trust: portcullis_trust::Trust::new(base.join("pubs"), true),
        require_content: true,
        fetch_cmd: vec!["/usr/bin/true".into()],
        catalog_url: "https://example.org/cat/".into(),
        fetch_any_cmd: vec!["/usr/bin/true".into()],
        praeco: None,
        fonts: base.join("fonts"),
        system: base.join("sys"),
        sysroot: base.join("sysroot"),
        app_registry: base.join("reg"),
        lock: Mutex::new(()),
    };
    let tick_ok = daemon
        .tick_with_all_and_gamemode(false, &DummyApplier, &DummyHost, &DummyStager, false, active)
        .is_ok();
    let orphan_kept = orphan_rev.exists();

    println!(
        "active={} fresh_nonsec={} fresh_sec={} cap_nonsec={} cap_sec={} tick_ok={} orphan_kept={}",
        active,
        fresh.defer_non_security,
        fresh.defer_security,
        capped.defer_non_security,
        capped.defer_security,
        tick_ok,
        orphan_kept
    );
    if tick_ok {
        0
    } else {
        1
    }
}

fn spawn_bad_server(path: PathBuf, payload: Vec<u8>) -> io::Result<std::thread::JoinHandle<()>> {
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o666));
    listener.set_nonblocking(true)?;
    Ok(std::thread::spawn(move || {
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let hdr = len.to_le_bytes();
        while !STOP.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.write_all(&hdr);
                    let _ = s.write_all(&payload);
                    let _ = s.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    }))
}

fn cmd_bad_status_server(oversize_sock: &str, malformed_sock: &str, ready_file: &str) -> i32 {
    install_signal_handlers();
    let pad = "A".repeat(MAX_FRAME_BYTES + 256);
    let oversize = format!("{{\"active\":true,\"pad\":\"{pad}\"}}").into_bytes();
    let malformed = b"{not-valid-json".to_vec();

    let h1 = match spawn_bad_server(PathBuf::from(oversize_sock), oversize) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("gm_deferral_probe: bind oversize {oversize_sock}: {e}");
            return 1;
        }
    };
    let h2 = match spawn_bad_server(PathBuf::from(malformed_sock), malformed) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("gm_deferral_probe: bind malformed {malformed_sock}: {e}");
            return 1;
        }
    };
    if let Err(e) = fs::write(ready_file, b"ready\n") {
        eprintln!("gm_deferral_probe: write {ready_file}: {e}");
        return 1;
    }
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = h1.join();
    let _ = h2.join();
    let _ = fs::remove_file(oversize_sock);
    let _ = fs::remove_file(malformed_sock);
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let rc = match args.get(1).map(String::as_str) {
        Some("--acquire-lease") if args.len() == 6 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            let lease_id: u64 = args[4].parse().unwrap_or(1);
            cmd_acquire_lease(&args[2], uid, lease_id, &args[5])
        }
        Some("--check-opifex") if args.len() == 4 => cmd_check_opifex(&args[2], &args[3]),
        Some("--bad-status-server") if args.len() == 5 => {
            cmd_bad_status_server(&args[2], &args[3], &args[4])
        }
        _ => {
            eprintln!(
                "usage:\n  {p} --acquire-lease <wm.sock> <uid> <lease_id> <ready>\n  {p} --check-opifex <status.sock> <work_dir>\n  {p} --bad-status-server <oversize.sock> <malformed.sock> <ready>",
                p = args.first().map(String::as_str).unwrap_or("gm_deferral_probe")
            );
            2
        }
    };
    std::process::exit(rc);
}
