//! Wave 6 Shell & Telemetry guest probe for `scripts/game-mode-shell-vm-check.sh`.
//!
//! Exercises real FreeBSD 16 `arm64` binaries (`gm-curia-probe`, `gm-shelf-probe`,
//! `gm-bar-probe`, `atrium-moderamend` uid 65059, `praecod`, `atrium-jaild`,
//! `portcullisd`, `memfed`, `choragusd`, `atrium-stutter`) plus real
//! `forum_wm::config::ForumConfigWatcher`, `forum_wm::game_mode::{GameModeController,
//! ModeramenSocketSink, PerfHudState, build_perf_hud}`, and real `frescod::frame_stats`.

#[path = "../../frescod/src/frame_stats.rs"]
#[allow(dead_code)]
mod frescod_frame_stats;

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "../src/config.rs"]
#[allow(dead_code)]
mod config;

use config::ForumConfigWatcher;
use forum_wm::game_mode::{
    build_perf_hud, AppGameModePolicy, FocusContext, GameModeController, GameModeStatus,
    ModeramenSocketSink,
};

const MODERAMEN_UID: u32 = 65_059;
const WM_UID: u32 = 50_001;
const SHELF_UID: u32 = 50_002;
const SYSTEM_UID: u32 = 50_003;
const GAME_UID: u32 = 50_010;
const NAV_UID: u32 = 50_012;
const CALLS_UID: u32 = 50_013;
const CHAT_UID: u32 = 50_014;

const WM_SOCK: &str = "/var/run/atrium/moderamen-wm/moderamend-wm.sock";
const ST_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
const PORT_SOCK: &str = "/atrium/sockets/portcullis/portcullis.sock";
const MEM_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";
const CHO_SOCK: &str = "/atrium/sockets/audio-gamemode/audio-gamemode.sock";
const PRAE_SOCK: &str = "/var/run/atrium/praecod.sock";
const FRESCOD_SOCK: &str = "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock";
const FRESCO_STATS_JSON: &str = "/var/run/atrium/fresco-stats/stutter.json";
const REG: &str = "/var/run/atrium/app-registry";
const SEAT: &str = "/atrium/sockets/ostiarius/active-session";
const CURIA_ALICE_TOML: &str = "/var/db/atrium/alice/game-mode.toml";
const FORUM_ALICE_TOML: &str = "/var/db/atrium/alice/forum.toml";

fn drop_privs(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs post-fork pre-exec with async-signal-safe `setgid`/`setuid`
    // taking plain integer IDs.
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

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    false
}

fn read_framed_json(stream: &mut UnixStream) -> io::Result<Option<serde_json::Value>> {
    let mut hdr = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        match stream.read(&mut hdr[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof header")),
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > 16 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame size"));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_framed_json(stream: &mut UnixStream, v: &serde_json::Value) -> io::Result<()> {
    let raw = serde_json::to_vec(v)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let len = u32::try_from(raw.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame len"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&raw)?;
    stream.flush()
}

#[derive(Default)]
struct MockFrescodState {
    keep_screen_on: BTreeSet<u64>,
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
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o666))?;

    let state = Arc::new(Mutex::new(MockFrescodState::default()));
    let st = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    while !stop.load(Ordering::Relaxed) {
                        match read_framed_json(&mut s) {
                            Ok(Some(v)) => {
                                let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("");
                                let lid = v.get("lease_id").and_then(|x| x.as_u64()).unwrap_or(0);
                                let reply = match op {
                                    "keep_screen_on" => {
                                        st.lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .keep_screen_on
                                            .insert(lid);
                                        serde_json::json!({
                                            "kind": "lease_ok",
                                            "lease_id": lid,
                                            "expires_in_ms": 8000u64,
                                        })
                                    }
                                    "set_gpu_priority" => serde_json::json!({
                                        "kind": "gpu_priority_ok",
                                        "lease_id": lid,
                                        "expires_in_ms": 8000u64,
                                        "updated_queues": 2u32,
                                    }),
                                    "evict_background_vram" => serde_json::json!({
                                        "kind": "vram_evicted",
                                        "freed_bytes": 1048576u64,
                                        "evicted_bos": 1u32,
                                        "suspended_queues": 0u32,
                                    }),
                                    "clear_gpu_priority" | "release_keep_screen_on" => {
                                        if op == "release_keep_screen_on" {
                                            st.lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .keep_screen_on
                                                .remove(&lid);
                                        }
                                        serde_json::json!({
                                            "kind": "released",
                                            "lease_id": lid,
                                        })
                                    }
                                    _ => continue,
                                };
                                let _ = write_framed_json(&mut s, &reply);
                            }
                            Ok(None) => {
                                st.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .keep_screen_on
                                    .clear();
                                break;
                            }
                            Err(e)
                                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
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
    match praeco::client::post(Path::new(PRAE_SOCK), urgency, title, body) {
        Ok(id) => {
            print!("0:{id}");
            0
        }
        Err(e) => {
            eprintln!("praeco post failed: {e}");
            print!("255:0");
            1
        }
    }
}

fn wm_focus_ctx(seat_unlocked: bool) -> FocusContext {
    FocusContext {
        focused_surface_id: 1,
        focused_uid: GAME_UID,
        focused_app_id: "org.atrium.game".into(),
        focused_output_id: 1,
        target_period_us: 8_333,
        true_fullscreen: true,
        app_policy: AppGameModePolicy::Always,
        consented_manifest_hint: true,
        auto_detect_enabled: true,
        f6_or_high_cadence: true,
        pad_claimed: true,
        seat_unlocked,
        active_surfaces: vec![1, 2],
    }
}

fn run_wm_controller_child() -> i32 {
    let sink = Box::new(ModeramenSocketSink::new(WM_SOCK));
    let mut ctrl = GameModeController::new(sink);
    let mut stdin = io::stdin().lock();
    let mut line = String::new();
    let emit_status = |c: &GameModeController, now: Instant, note: &str| {
        let st = c.status();
        let pill = c.hud_pill(now);
        println!(
            "{}",
            serde_json::json!({
                "note": note,
                "active": st.active,
                "manual": st.manual,
                "output_id": st.output_id,
                "pill_visible": pill.visible,
                "pill_text": pill.text,
                "pill_output": pill.output_id,
                "pill_non_focusable": pill.non_focusable,
            })
        );
        let _ = io::stdout().flush();
    };

    println!("WM_READY");
    let _ = io::stdout().flush();

    loop {
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let cmd = line.trim();
                let now = Instant::now();
                match cmd {
                    "acquire" => {
                        let ctx = wm_focus_ctx(true);
                        ctrl.set_manual(true, &ctx, now);
                        emit_status(&ctrl, now, "acquire");
                    }
                    "release" => {
                        let ctx = wm_focus_ctx(true);
                        ctrl.set_manual(false, &ctx, now);
                        emit_status(&ctrl, now, "release");
                    }
                    "lock" => {
                        ctrl.on_seat_locked();
                        emit_status(&ctrl, now, "lock");
                    }
                    "hb" => {
                        let ctx = wm_focus_ctx(true);
                        ctrl.tick(&ctx, now + Duration::from_secs(3));
                        emit_status(&ctrl, now, "hb");
                    }
                    "quit" => break,
                    other => {
                        println!("{}", serde_json::json!({ "err": other }));
                        let _ = io::stdout().flush();
                    }
                }
            }
        }
    }
    0
}

struct WmControllerHandle {
    child: Child,
    out_rx: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl WmControllerHandle {
    fn spawn(exe: &Path) -> io::Result<Self> {
        let mut cmd = Command::new(exe);
        cmd.arg("--child-wm-controller")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        drop_privs(&mut cmd, WM_UID, WM_UID);
        let mut child = cmd.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing wm controller stdout"))?;
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let t = line.trim();
                        if t == "WM_READY" {
                            let _ = ready_tx.send(());
                        } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
                            if tx.send(v).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let _ = ready_rx.recv_timeout(Duration::from_secs(3));
        Ok(Self { child, out_rx: rx })
    }

    fn cmd(&mut self, c: &str) -> Option<serde_json::Value> {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = writeln!(stdin, "{c}");
            let _ = stdin.flush();
        }
        self.out_rx.recv_timeout(Duration::from_secs(4)).ok()
    }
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

fn run_curia_probe(args: &[&str]) -> bool {
    let mut cmd = Command::new("/usr/local/bin/gm-curia-probe");
    cmd.args(args);
    cmd.env("CURIA_GAME_MODE_STATE", CURIA_ALICE_TOML);
    cmd.env("FORUM_CONFIG", FORUM_ALICE_TOML);
    drop_privs(&mut cmd, WM_UID, WM_UID);
    match cmd.output() {
        Ok(out) => {
            if !out.status.success() {
                eprintln!(
                    "gm-curia-probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            out.status.success()
        }
        Err(e) => {
            eprintln!("gm-curia-probe exec failed: {e}");
            false
        }
    }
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
        .env("MODERAMEN_USER_CONFIG_BASE", "/var/db/atrium")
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

fn run_atrium_stutter_json(frame_stats_path: &str) -> (bool, serde_json::Value) {
    let Ok(out) = Command::new("/usr/local/bin/atrium-stutter")
        .args([
            "--frame-stats",
            frame_stats_path,
            "--live",
            "--status-sock",
            ST_SOCK,
            "--json",
        ])
        .output()
    else {
        return (false, serde_json::Value::Null);
    };
    let ok = out.status.success();
    let val = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .unwrap_or(serde_json::Value::Null);
    (ok, val)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(flag) = args
        .get(1)
        .map(String::as_str)
        .filter(|s| s.starts_with("--"))
    {
        let code = match flag {
            "--child-lyra-stub" => {
                run_lyra_stub_child(args.get(2).map(String::as_str).unwrap_or(""))
            }
            "--child-praeco-post" => run_praeco_post_child(
                args.get(2).map(String::as_str).unwrap_or("2"),
                args.get(3).map(String::as_str).unwrap_or(""),
                args.get(4).map(String::as_str).unwrap_or(""),
            ),
            "--child-wm-controller" => run_wm_controller_child(),
            _ => 2,
        };
        std::process::exit(code);
    }

    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-shell"));
    let exe = env::current_exe().expect("current_exe");

    // 1. Curia save real game-mode.toml + sync_forum_config_at (unprivileged uid 50001 -> mode 0644)
    let _ = fs::create_dir_all("/var/db/atrium/alice");
    let _ = fs::set_permissions("/var/db/atrium/alice", fs::Permissions::from_mode(0o755));
    let _ = fs::remove_file(CURIA_ALICE_TOML);
    let _ = fs::remove_file(FORUM_ALICE_TOML);
    let seed_forum = "spaces = 3\nnames = [\"Games\", \"Work\", \"Chat\"]\n[assign]\n\"org.atrium.navigator\" = 1\n";
    let _ = fs::write(FORUM_ALICE_TOML, seed_forum);
    let _ = fs::set_permissions(FORUM_ALICE_TOML, fs::Permissions::from_mode(0o644));
    for p in ["/var/db/atrium/alice\0", "/var/db/atrium/alice/forum.toml\0"] {
        // SAFETY: `p` is a static NUL-terminated ASCII path with valid integer UID/GID.
        let rc = unsafe { libc::chown(p.as_ptr().cast(), WM_UID, WM_UID) };
        if rc != 0 {
            eprintln!("chown {} failed: {}", p.trim_end_matches('\0'), io::Error::last_os_error());
        }
    }

    let curia_init_ok = run_curia_probe(&["--init"]);
    let gm_toml_text = fs::read_to_string(CURIA_ALICE_TOML).unwrap_or_default();
    let forum_toml_text = fs::read_to_string(FORUM_ALICE_TOML).unwrap_or_default();
    let gm_mode = fs::symlink_metadata(CURIA_ALICE_TOML)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0);
    let curia_ok = curia_init_ok
        && gm_mode == 0o644
        && gm_toml_text.contains("auto_activate = true")
        && gm_toml_text.contains("performance_hud = true")
        && gm_toml_text.contains("keep_responsive = true")
        && gm_toml_text.contains("chime_only = true")
        && forum_toml_text.contains("spaces = 3")
        && forum_toml_text.contains("[assign]")
        && forum_toml_text.contains("game_mode_auto_detect = true")
        && forum_toml_text.contains("game_mode_hud = true");
    rec(
        work_dir,
        "curia_save_and_sync_forum_toml",
        curia_ok,
        &format!("init={curia_init_ok} mode={gm_mode:#o} auto_hud=true"),
    );

    // 2. forum-wm ForumConfigWatcher live hot-reload + symlink / >16 KiB negative controls
    let mut watcher = ForumConfigWatcher::load_at(FORUM_ALICE_TOML);
    let init_cfg_ok = watcher.current().spaces == 3
        && watcher.current().game_mode_auto_detect
        && watcher.current().game_mode_hud;

    let set_hud_off_ok = run_curia_probe(&["--set-hud", "false"]);
    let hot_off = watcher
        .reload_if_changed()
        .is_some_and(|c| !c.game_mode_hud && c.spaces == 3);

    // Symlink negative control
    let evil_forum = work_dir.join("evil-forum.toml");
    let _ = fs::write(
        &evil_forum,
        "spaces = 9\ngame_mode_auto_detect = false\ngame_mode_hud = true\n",
    );
    let backup_forum = work_dir.join("forum.bak");
    let _ = fs::copy(FORUM_ALICE_TOML, &backup_forum);
    let _ = fs::remove_file(FORUM_ALICE_TOML);
    let sym_created = std::os::unix::fs::symlink(&evil_forum, FORUM_ALICE_TOML).is_ok();
    let sym_rejected = watcher.force_reload().is_none()
        && watcher.current().spaces == 3
        && watcher.current().game_mode_auto_detect
        && !watcher.current().game_mode_hud;

    // Oversized > 16 KiB negative control
    let _ = fs::remove_file(FORUM_ALICE_TOML);
    let mut oversized = String::from("spaces = 8\ngame_mode_auto_detect = false\ngame_mode_hud = true\n# ");
    oversized.push_str(&"x".repeat(17_000));
    oversized.push('\n');
    let _ = fs::write(FORUM_ALICE_TOML, &oversized);
    let big_rejected = watcher.force_reload().is_none()
        && watcher.current().spaces == 3
        && watcher.current().game_mode_auto_detect
        && !watcher.current().game_mode_hud;

    // Restore valid forum.toml and reload HUD back ON
    let _ = fs::remove_file(FORUM_ALICE_TOML);
    let _ = fs::copy(&backup_forum, FORUM_ALICE_TOML);
    let _ = fs::set_permissions(FORUM_ALICE_TOML, fs::Permissions::from_mode(0o644));
    // SAFETY: static NUL-terminated path with valid integer UID/GID.
    unsafe {
        libc::chown(b"/var/db/atrium/alice/forum.toml\0".as_ptr().cast(), WM_UID, WM_UID);
    }
    let set_hud_on_ok = run_curia_probe(&["--set-hud", "true"]);
    let hot_restored = watcher
        .reload_if_changed()
        .is_some_and(|c| c.game_mode_hud && c.spaces == 3 && c.game_mode_auto_detect);

    rec(
        work_dir,
        "forum_wm_config_watcher_hot_reload_and_adversarial",
        init_cfg_ok && set_hud_off_ok && hot_off && sym_created && sym_rejected && big_rejected && set_hud_on_ok && hot_restored,
        &format!(
            "init={init_cfg_ok} hot_off={hot_off} sym_refused={sym_rejected} big_refused={big_rejected} restored={hot_restored}"
        ),
    );

    // 3. Start mock frescod-gamemode, real moderamend uid=65059, forum-bar probe, forum-shelf probe
    let stop = Arc::new(AtomicBool::new(false));
    let (_fre_state, fre_thread) = spawn_mock_frescod(FRESCOD_SOCK, Arc::clone(&stop))
        .expect("spawn mock frescod-gamemode");

    let mut md = spawn_moderamend(work_dir).expect("spawn moderamend");
    let ps_uid = Command::new("ps")
        .args(["-o", "uid=", "-p", &md.id().to_string()])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let bar_log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("logs/forum-bar.log"))
        .expect("bar log");
    let bar_log_err = bar_log.try_clone().expect("bar log clone");
    let mut bar_cmd = Command::new("/usr/local/bin/gm-bar-probe");
    bar_cmd
        .arg(work_dir)
        .env("MODERAMEN_STATUS_SOCK", ST_SOCK)
        .stdout(Stdio::from(bar_log))
        .stderr(Stdio::from(bar_log_err));
    drop_privs(&mut bar_cmd, WM_UID, WM_UID);
    let mut bar_child = bar_cmd.spawn().expect("spawn gm-bar-probe");

    let shelf_log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work_dir.join("logs/forum-shelf.log"))
        .expect("shelf log");
    let shelf_log_err = shelf_log.try_clone().expect("shelf log clone");
    let mut shelf_cmd = Command::new("/usr/local/bin/gm-shelf-probe");
    shelf_cmd
        .arg(work_dir)
        .env("PRAECO_SOCKET", PRAE_SOCK)
        .env("SHELF_SEAT", SEAT)
        .stdout(Stdio::from(shelf_log))
        .stderr(Stdio::from(shelf_log_err));
    drop_privs(&mut shelf_cmd, SHELF_UID, SHELF_UID);
    let mut shelf_child = shelf_cmd.spawn().expect("spawn gm-shelf-probe");

    let bar_ready = wait_for_file(&work_dir.join("bar.ready"), Duration::from_secs(8));
    let shelf_ready = wait_for_file(&work_dir.join("shelf.ready"), Duration::from_secs(8));

    let mut wm_ctrl = WmControllerHandle::spawn(&exe).expect("spawn wm controller");
    let acq1 = wm_ctrl.cmd("acquire").unwrap_or(serde_json::Value::Null);
    let acq1_ok = acq1["active"].as_bool() == Some(true)
        && acq1["pill_visible"].as_bool() == Some(true)
        && acq1["pill_non_focusable"].as_bool() == Some(true)
        && acq1["pill_output"].as_u64() == Some(1)
        && acq1["pill_text"].as_str() == Some("Game Mode active \u{00b7} Super+G");

    let bar_p1 = wait_for_file(&work_dir.join("bar.phase1"), Duration::from_secs(8));
    let _ = wm_ctrl.cmd("hb");

    // Post Tier 3 first so praecod queues it while active, then Tier 1, Tier 2 visual, Tier 2 chime-only.
    let (nav_st, _) = praeco_post(&exe, NAV_UID, 2, "Download Ready", "Patch 1.2 complete");
    let (sys_st, _) = praeco_post(&exe, SYSTEM_UID, 2, "Thermal Critical", "Battery critical");
    let (call_st, _) = praeco_post(&exe, CALLS_UID, 2, "Incoming Call", "Voice room");
    let (chat_st, _) = praeco_post(&exe, CHAT_UID, 2, "Team Ping", "Match ready");

    let shelf_active_seen = wait_for_file(&work_dir.join("shelf.active_seen"), Duration::from_secs(8));
    std::thread::sleep(Duration::from_millis(250));

    let rel1 = wm_ctrl.cmd("release").unwrap_or(serde_json::Value::Null);
    let rel1_ok = rel1["active"].as_bool() == Some(false)
        && rel1["pill_visible"].as_bool() == Some(true)
        && rel1["pill_text"].as_str() == Some("Game Mode off");

    let bar_p2 = wait_for_file(&work_dir.join("bar.phase2"), Duration::from_secs(8));
    let shelf_passed = wait_for_file(&work_dir.join("shelf.passed"), Duration::from_secs(8));
    let shelf_exit_ok = shelf_child.wait().is_ok_and(|s| s.success());
    let shelf_summary = fs::read_to_string(work_dir.join("shelf.passed")).unwrap_or_default();

    let md_log = fs::read_to_string(work_dir.join("logs/moderamend.log")).unwrap_or_default();
    let md_curia_clean = !md_log.contains("ignoring invalid user config");

    rec(
        work_dir,
        "moderamend_uid_65059_reads_curia_and_drives_praeco",
        ps_uid == "65059" && bar_ready && shelf_ready && acq1_ok && rel1_ok && md_curia_clean,
        &format!(
            "uid={ps_uid} bar_ready={bar_ready} shelf_ready={shelf_ready} acq1={acq1_ok} rel1={rel1_ok} curia_clean={md_curia_clean}"
        ),
    );
    rec(
        work_dir,
        "forum_shelf_tier1_tier2_chime_and_tier3_flush",
        nav_st == 0
            && sys_st == 0
            && call_st == 0
            && chat_st == 0
            && shelf_active_seen
            && shelf_passed
            && shelf_exit_ok,
        &format!(
            "posts=({nav_st},{sys_st},{call_st},{chat_st}) exit_ok={shelf_exit_ok} {}",
            shelf_summary.trim()
        ),
    );

    // 4. frescod::frame_stats -> stutter.json driving PerfHudState + atrium-stutter (--live --json)
    let acq2 = wm_ctrl.cmd("acquire").unwrap_or(serde_json::Value::Null);
    let bar_p3 = wait_for_file(&work_dir.join("bar.phase3"), Duration::from_secs(8));

    frescod_frame_stats::reset_snapshot();
    for _ in 0..119 {
        frescod_frame_stats::record_present_timing(8.333, 8_333, false, true);
    }
    frescod_frame_stats::record_present_timing(18.500, 8_333, true, false);
    let snap = frescod_frame_stats::snapshot();
    let export_ok = frescod_frame_stats::export_json_to(Path::new(FRESCO_STATS_JSON), &snap).is_ok();

    let active_status = GameModeStatus {
        active: acq2["active"].as_bool() == Some(true),
        manual: acq2["manual"].as_bool() == Some(true),
        surface_id: 1,
        output_id: 1,
    };
    let hud_on = build_perf_hud(
        watcher.current().game_mode_hud,
        active_status,
        Path::new(FRESCO_STATS_JSON),
    );
    let hud_on_ok = hud_on.visible
        && hud_on.non_focusable
        && hud_on.output_id == 1
        && hud_on.text.starts_with("GM \u{00b7} ")
        && hud_on.text.contains("fps")
        && hud_on.text.contains("p99");

    let (stut_active_ok, stut_active_js) = run_atrium_stutter_json(FRESCO_STATS_JSON);
    let stutter_active_valid = stut_active_ok
        && stut_active_js["frame_stats"]["total_vblanks"].as_u64() == Some(120)
        && stut_active_js["frame_stats"]["missed_vblanks"].as_u64() == Some(1)
        && stut_active_js["frame_stats"]["frames_per_sec"].as_f64().is_some_and(|v| v > 100.0)
        && stut_active_js["game_mode_status"]["reachable"].as_bool() == Some(true)
        && stut_active_js["game_mode_status"]["active"].as_bool() == Some(true);

    // Hot-reload game_mode_hud = false hides PerfHudState while lease stays active
    let hud_off_save = run_curia_probe(&["--set-hud", "false"]);
    let reloaded_off = watcher.reload_if_changed().is_some_and(|c| !c.game_mode_hud);
    let hud_off = build_perf_hud(
        watcher.current().game_mode_hud,
        active_status,
        Path::new(FRESCO_STATS_JSON),
    );
    let hud_off_hidden = !hud_off.visible && hud_off.text.is_empty();

    // Restore game_mode_hud = true and verify lock/exit hide HUD too
    let _ = run_curia_probe(&["--set-hud", "true"]);
    let reloaded_on = watcher.reload_if_changed().is_some_and(|c| c.game_mode_hud);
    let hud_back_on = build_perf_hud(
        watcher.current().game_mode_hud,
        active_status,
        Path::new(FRESCO_STATS_JSON),
    )
    .visible;
    let inactive_status = GameModeStatus {
        active: false,
        manual: false,
        surface_id: 0,
        output_id: 0,
    };
    let hud_exit_hidden = !build_perf_hud(true, inactive_status, Path::new(FRESCO_STATS_JSON)).visible;

    // 5. SIGKILL moderamend while active -> forum-bar fail-open, lock HUD hidden, atrium-stutter fail-open
    let _ = md.kill();
    let _ = md.wait();

    let locked_after_kill = wm_ctrl.cmd("lock").unwrap_or(serde_json::Value::Null);
    let hud_lock_hidden = !build_perf_hud(
        true,
        GameModeStatus {
            active: locked_after_kill["active"].as_bool() == Some(true),
            manual: false,
            surface_id: 0,
            output_id: 0,
        },
        Path::new(FRESCO_STATS_JSON),
    )
    .visible;

    let bar_passed = wait_for_file(&work_dir.join("bar.passed"), Duration::from_secs(10));
    let bar_exit_ok = bar_child.wait().is_ok_and(|s| s.success());
    let bar_summary = fs::read_to_string(work_dir.join("bar.passed")).unwrap_or_default();

    let (stut_dead_ok, stut_dead_js) = run_atrium_stutter_json(FRESCO_STATS_JSON);
    let stutter_fail_open_ok = stut_dead_ok
        && stut_dead_js["frame_stats"]["total_vblanks"].as_u64() == Some(120)
        && stut_dead_js["game_mode_status"]["reachable"].as_bool() == Some(false)
        && stut_dead_js["game_mode_status"]["active"].as_bool() == Some(false);

    rec(
        work_dir,
        "frescod_frame_stats_perf_hud_and_atrium_stutter",
        export_ok
            && hud_on_ok
            && stutter_active_valid
            && hud_off_save
            && reloaded_off
            && hud_off_hidden
            && reloaded_on
            && hud_back_on
            && hud_exit_hidden
            && hud_lock_hidden
            && stutter_fail_open_ok,
        &format!(
            "export={export_ok} hud={:?} stut_active={stutter_active_valid} off_hidden={hud_off_hidden} back_on={hud_back_on} exit_hidden={hud_exit_hidden} lock_hidden={hud_lock_hidden} stut_dead={stutter_fail_open_ok}",
            hud_on.text
        ),
    );
    rec(
        work_dir,
        "forum_bar_live_status_and_sigkill_fail_open",
        bar_p1 && bar_p2 && bar_p3 && bar_passed && bar_exit_ok,
        &format!(
            "phases=({bar_p1},{bar_p2},{bar_p3}) exit_ok={bar_exit_ok} {}",
            bar_summary.trim()
        ),
    );

    let _ = wm_ctrl.cmd("quit");
    let _ = wm_ctrl.child.kill();
    let _ = wm_ctrl.child.wait();
    stop.store(true, Ordering::Relaxed);
    let _ = fre_thread.join();
    let _ = File::create(work_dir.join("probe.done"));
}
