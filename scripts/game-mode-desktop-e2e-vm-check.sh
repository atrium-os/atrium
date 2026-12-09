#!/bin/sh
# game-mode-desktop-e2e-vm-check.sh: Wave 15 Track 2 full desktop end-to-end
# Game Mode VM gate on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under
# Vaahana (docs/spec/game-mode.md §§2.2–2.3, 7, 9.1, 10, 11, 13).
#
# Runs REAL cross-built FreeBSD 16 binaries together:
#   - /usr/local/bin/frescod (headless compute, FRESCOD_FRAME_STATS_JSON)
#   - /usr/local/bin/atrium-moderamend (unprivileged uid/gid 65059)
#   - /usr/local/bin/forum-wm (unprivileged uid/gid 50001 alice, connected to
#     fresco-wm.sock and moderamend-wm.sock, serving forum-ctl.sock)
#   - /usr/local/bin/forum-ctl (game-mode status / on / off / surfaces)
#   - /usr/local/bin/atrium-stutter (--frame-stats ... --status-sock ... --json)
#   - /usr/local/bin/atrium-jaild (--dry-run) + /usr/local/bin/portcullisd
#   - /usr/local/bin/praecod + /usr/local/bin/gm-praeco-probe (Tier 1/2/3 + summary)
#   - /usr/local/bin/memfed (plan-only tier-weight lease governor)
#   - /usr/local/bin/choragusd (--daemon, audio-gamemode door, lyrad stub from gm-e2e-probe)
#   - /usr/local/bin/memoryd (dry-run, forced some+free thrash, Tier U0 exemption)
#   - real client windows (uid 50010, uid 50012) on fresco.sock (surface_id > 0)
#
# Verifies:
#   1. forum-wm focuses the real uid=50010 client window cleanly with Game Mode
#      initially inactive across both forum-ctl and atrium-stutter.
#   2. `forum-ctl game-mode on` activates the full desktop pipeline:
#      forum-ctl status -> active, atrium-stutter --frame-stats --status-sock --json
#      -> active=true + real frescod frame stats, non-empty headless PNG.
#   3. `forum-ctl game-mode off` reverts both forum-ctl status and atrium-stutter.
#   4. `Super+G` hotkey injected over `FRESCOD_INPUT_SOCK` toggles Game Mode ON
#      and OFF cleanly end-to-end across `frescod` -> `forum-wm` -> `moderamend`
#      -> `forum-ctl` & `atrium-stutter`.
#   5. Live `forum-bar::game_mode` (`follow()` + `query_status_fail_open()`)
#      tracks the `GAME_CONTROLLER` chip state (`inactive -> active alice /
#      app-org-atrium-gm-u0 -> inactive`) across the `Super+G` toggle (`gm_bar_probe`
#      also built & verified).
#   6. `Super+F` fullscreen auto-trigger (`game_mode_auto_detect = true` +
#      `game_mode_consented_hints`) activates `active (auto)` and unzoom revokes.
#   7. `forum.toml` hot-reload `[game_mode_apps]` `"never"` / `"always"` policies
#      and `Super+G` manual suppression.
#   8. Multi-window (`uid=50010` + `uid=50012`): `Super+Tab` focus loss +
#      `FocusRegained` cancels `2.5 s` debounce; sustained focus loss expires
#      debounce; `Super+Tab` escapes fullscreen (`zoomed`) to `surface 2` and
#      restores on return; `Super+2`/`Super+1` preserves per-space zoom and
#      auto-restores `game-mode active (auto)`; `Super+2` Space switch and
#      `SIGTERM` leased-window exit revoke immediately (`< 500 ms`).
#   9. Live `praecod` (`MODERAMEN_PRAECO_SOCK`): during active Game Mode, Tier 1
#      critical system alert delivers immediately while Tier 3 app notification
#      is held, then `forum-ctl game-mode off` flushes `1 notification held
#      during Game Mode` summary (`org.atrium.praeco`).
#  10. Live Curia Tier 2 breakthrough (`MODERAMEN_USER_CONFIG` with
#      `org.atrium.calls` `chime_only = true`): delivers `Event::ChimeOnly`
#      immediately without visual toast or double-queuing into `deferred_summary`
#      while Tier 3 `gm-u2` (`"Background sync"`) stays deferred until release.
#  11. Live `memfed` (`MODERAMEN_MEMFED_SOCK`): baseline `w=1` -> active Game
#      Mode applies `u0 w=10` (512 MB floor) and `u2 w=0.25` (32 MB floor) ->
#      release cleanly reverts both jails to `w=1`.
#  12. Live `choragusd` (`MODERAMEN_CHORAGUS_SOCK`): non-`_moderamen` peer
#      (uid 50010) is refused on `audio-gamemode` with `"kind":"denied"`, and a
#      Game Mode on/off cycle holds a live `moderamend` -> `choragusd` connection
#      with zero `choragusd ... skipped` downstream errors.
#  13. Live `memoryd` under forced pressure: a Tier U0 member in
#      `app-org-atrium-gm-u0` is exempt while Game Mode is active, and once
#      Game Mode is released `memoryd` drops the exemption and logs `REAP`.
#  14. Live Ostiarius seat lock (`session-locked` = `"alice\n"`) immediately
#      revokes an active Game Mode lease and refuses `forum-ctl game-mode on`.
#  15. `kill -9 forum-wm` mid-lease -> moderamend-wm.sock EOF revokes lease < 500 ms.
#  16. Restarted `forum-wm` re-acquires lease, and `kill -9 atrium-moderamend`
#      proves fail-closed heartbeat revocation live (<= 4 s):
#      `forum-ctl game-mode status` flips to inactive AND `atrium-stutter` reports
#      reachable=false, active=false.
#  17. Zero panics across all daemons/tools, clean PSCI SYSTEM_OFF, zero leftover disks.
#
# Usage:
#   sh scripts/game-mode-desktop-e2e-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,35p' "$0"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-desktop-e2e-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

gate_begin game-mode-desktop-e2e-vm-check 25

FRESCOD_BIN="$ROOT/frescod/target/$TARGET/release/frescod"
FORUM_WM_BIN="$ROOT/forum-wm/target/$TARGET/release/forum-wm"
FORUM_CTL_BIN="$ROOT/forum-ctl/target/$TARGET/release/forum-ctl"
MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
BAR_PROBE_BIN="$ROOT/forum-bar/target/$TARGET/release/examples/gm_bar_probe"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
RCTL_PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PRAECOD_BIN="$ROOT/praeco/target/$TARGET/release/praecod"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
MEMORYD_BIN="$ROOT/memoryd/target/$TARGET/release/memoryd"
E2E_PROBE_BIN="$ROOT/moderamen/target/$TARGET/release/examples/gm_e2e_probe"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/forum-wm" && cargo build --offline --release --target "$TARGET" --bin forum-wm) \
        || gate_abort "cross-build failed for forum-wm ($TARGET)"
    (cd "$ROOT/forum-ctl" && cargo build --offline --release --target "$TARGET" --bin forum-ctl) \
        || gate_abort "cross-build failed for forum-ctl ($TARGET)"
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend --example gm_e2e_probe) \
        || gate_abort "cross-build failed for moderamend + gm_e2e_probe ($TARGET)"
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/forum-bar" && cargo build --offline --release --target "$TARGET" --example gm_bar_probe) \
        || gate_abort "cross-build failed for gm_bar_probe ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild --bin atrium-jaild --example gm_rctl_dn_probe -p portcullisd --bin portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
    (cd "$ROOT/praeco" && cargo build --offline --release --target "$TARGET" --bin praecod) \
        || gate_abort "cross-build failed for praecod ($TARGET)"
    (cd "$ROOT/memfed" && cargo build --offline --release --target "$TARGET" --bin memfed) \
        || gate_abort "cross-build failed for memfed ($TARGET)"
    (cd "$ROOT/choragus" && cargo build --offline --release --target "$TARGET" --bin choragusd) \
        || gate_abort "cross-build failed for choragusd ($TARGET)"
    (cd "$ROOT/memoryd" && cargo build --offline --release --target "$TARGET" --bin memoryd) \
        || gate_abort "cross-build failed for memoryd ($TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$TARGET" --bin frescod) \
        || gate_abort "cross-build failed for frescod ($TARGET)"
fi

# Build ephemeral FreeBSD arm64 helpers in /tmp (desktop window/key/status probe
# and praeco subscriber/poster probe) without touching any repo crate.
TMP_HELPER_DIR="$(mktemp -d /tmp/gm-desktop-helper.XXXXXX)"
TMP_PRAECO_DIR="$(mktemp -d /tmp/gm-praeco-helper.XXXXXX)"
cleanup_tmp_helper() {
    [ -n "${TMP_HELPER_DIR:-}" ] && rm -rf "$TMP_HELPER_DIR"
    [ -n "${TMP_PRAECO_DIR:-}" ] && rm -rf "$TMP_PRAECO_DIR"
}
trap cleanup_tmp_helper EXIT

mkdir -p "$TMP_HELPER_DIR/src"
cat > "$TMP_HELPER_DIR/Cargo.toml" <<EOF
[package]
name = "gm-desktop-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
fresco-client = { path = "$ROOT/fresco-client" }
fresco-protocol = { path = "$ROOT/fresco-protocol" }
forum-ctl = { path = "$ROOT/forum-ctl" }
EOF
cp "$ROOT/forum-wm/Cargo.lock" "$TMP_HELPER_DIR/Cargo.lock"

cat > "$TMP_HELPER_DIR/src/main.rs" <<EOF
#[path = "$ROOT/forum-bar/src/game_mode.rs"]
#[allow(dead_code)]
mod bar_gm;
EOF

cat >> "$TMP_HELPER_DIR/src/main.rs" <<'EOF'
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use bar_gm::{follow, query_status_fail_open, GameModeShown};
use fresco_client::Connection;
use fresco_protocol::{RectParams, WindowHints, WmRole};

const MAX_STATUS_FRAME: usize = 16 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `on_signal` only stores to an `AtomicBool`, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
    }
}

fn drop_privs(uid: u32) -> io::Result<()> {
    // SAFETY: `setgid` and `setuid` drop this test helper to `uid`/`gid` using
    // plain integers with no pointer arguments.
    unsafe {
        if libc::setgid(uid) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::setuid(uid) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn cmd_open_window(sock_path: &str, uid: u32, ready_path: &str) -> i32 {
    install_signal_handlers();
    if let Err(e) = drop_privs(uid) {
        eprintln!("gm-desktop-probe: setuid({uid}) failed: {e}");
        return 1;
    }
    let mut conn = match Connection::connect(Path::new(sock_path)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gm-desktop-probe: connect {sock_path}: {e}");
            return 1;
        }
    };
    let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));

    let hints = WindowHints {
        role: Some(WmRole::Document),
        min_size: Some((320, 240)),
        ..Default::default()
    };
    let wid = match conn.window_create(800, 600, "Game Mode Live Desktop Probe", hints) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("gm-desktop-probe: window_create: {e}");
            return 1;
        }
    };
    if let Err(e) = conn.scene_frame_begin() {
        eprintln!("gm-desktop-probe: scene_frame_begin: {e}");
        return 1;
    }
    if let Err(e) = conn.scene_node_rect(
        1,
        RectParams {
            x: 0.0,
            y: 0.0,
            w: 800.0,
            h: 600.0,
            r: 0.10,
            g: 0.35,
            b: 0.72,
            a: 1.0,
            radius: 0.0,
        },
    ) {
        eprintln!("gm-desktop-probe: scene_node_rect: {e}");
        return 1;
    }
    if let Err(e) = conn.scene_frame_end() {
        eprintln!("gm-desktop-probe: scene_frame_end: {e}");
        return 1;
    }
    if let Err(e) = conn.window_present(wid) {
        eprintln!("gm-desktop-probe: window_present: {e}");
        return 1;
    }

    let tmp_ready = format!("{ready_path}.tmp");
    let pid = std::process::id();
    if let Err(e) = fs::write(&tmp_ready, format!("{pid}\t{wid}\n").as_bytes()) {
        eprintln!("gm-desktop-probe: write {tmp_ready}: {e}");
        return 1;
    }
    if let Err(e) = fs::rename(&tmp_ready, ready_path) {
        eprintln!("gm-desktop-probe: rename {ready_path}: {e}");
        return 1;
    }

    let _ = conn.set_read_timeout(Some(Duration::from_millis(100)));
    while !STOP.load(Ordering::SeqCst) {
        let _ = conn.poll_event();
        std::thread::sleep(Duration::from_millis(80));
    }
    let _ = conn.window_destroy(wid);
    0
}

fn read_status_active(sock_path: &str) -> Option<bool> {
    let mut s = UnixStream::connect(sock_path).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(120)));
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).ok()?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_STATUS_FRAME {
        return None;
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).ok()?;
    let txt = std::str::from_utf8(&body).ok()?;
    if txt.contains("\"active\":true") {
        Some(true)
    } else if txt.contains("\"active\":false") {
        Some(false)
    } else {
        None
    }
}

fn cmd_wait_inactive_ms(sock_path: &str, timeout_ms: u64) -> i32 {
    let start = Instant::now();
    let limit = Duration::from_millis(timeout_ms);
    loop {
        if read_status_active(sock_path) == Some(false) {
            println!("inactive_ms={}", start.elapsed().as_millis());
            return 0;
        }
        if start.elapsed() >= limit {
            eprintln!(
                "wait-inactive-ms timed out after {} ms",
                start.elapsed().as_millis()
            );
            return 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn cmd_wm_enum(wm_sock: &str) -> i32 {
    let mut conn = match Connection::connect(Path::new(wm_sock)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wm-enum connect {wm_sock}: {e}");
            return 1;
        }
    };
    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
    match conn.wm_enumerate() {
        Ok(surfs) => {
            for s in surfs {
                println!(
                    "surface={} uid={} app={} role={:?} rect={}x{}+{}+{}",
                    s.surface_id, s.owner_uid, s.owner_app, s.role, s.rect.w, s.rect.h, s.rect.x, s.rect.y
                );
            }
            0
        }
        Err(e) => {
            eprintln!("wm-enum err: {e}");
            1
        }
    }
}

fn cmd_probe_acquire(wm_sock: &str, uid: u32, focused_uid: u32) -> i32 {
    if let Err(e) = drop_privs(uid) {
        eprintln!("probe-acquire setuid({uid}): {e}");
        return 1;
    }
    let mut s = match UnixStream::connect(wm_sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("probe-acquire connect {wm_sock}: {e}");
            return 1;
        }
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        r#"{{"op":"acquire","lease_id":77,"focused_uid":{focused_uid},"surface_id":1,"output_id":0,"profile":"interactive_realtime","target_period_us":16667,"activated_by":"manual"}}"#
    );
    let len = req.len() as u32;
    if s.write_all(&len.to_le_bytes()).is_err() || s.write_all(req.as_bytes()).is_err() {
        eprintln!("probe-acquire write err");
        return 1;
    }
    let _ = s.flush();
    let mut hdr = [0u8; 4];
    if let Err(e) = s.read_exact(&mut hdr) {
        eprintln!("probe-acquire read hdr err: {e}");
        return 1;
    }
    let rlen = u32::from_le_bytes(hdr) as usize;
    let mut body = vec![0u8; rlen.min(MAX_STATUS_FRAME)];
    if let Err(e) = s.read_exact(&mut body) {
        eprintln!("probe-acquire read body err: {e}");
        return 1;
    }
    println!("reply={}", String::from_utf8_lossy(&body));
    let _ = s.write_all(&27u32.to_le_bytes());
    let _ = s.write_all(br#"{"op":"revoke","lease_id":77}"#);
    0
}

fn cmd_inject_keys(sock_path: &str, lines: &[String]) -> i32 {
    let mut s = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("inject-keys connect {sock_path}: {e}");
            return 1;
        }
    };
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let mut payload = Vec::new();
    for line in lines {
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
    }
    if let Err(e) = s.write_all(&payload) {
        eprintln!("inject-keys write {sock_path}: {e}");
        return 1;
    }
    let _ = s.flush();
    0
}

fn bar_wait<F>(
    rx: &Receiver<GameModeShown>,
    timeout: Duration,
    seen: &mut Vec<GameModeShown>,
    mut pred: F,
) -> Option<GameModeShown>
where
    F: FnMut(&GameModeShown) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let rem = deadline.saturating_duration_since(now);
        match rx.recv_timeout(rem.min(Duration::from_millis(200))) {
            Ok(st) => {
                seen.push(st.clone());
                if pred(&st) {
                    return Some(st);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn write_marker(path: &Path, text: &str) -> bool {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text.as_bytes()).is_ok() && fs::rename(&tmp, path).is_ok()
}

fn cmd_bar_chip_cycle(work_dir: &str, expected_owner: &str, expected_jail: &str) -> i32 {
    let dir = PathBuf::from(work_dir);
    let rx = follow();
    let mut seen = Vec::new();
    let Some(init) = bar_wait(&rx, Duration::from_secs(8), &mut seen, |s| {
        s.available && !s.active
    }) else {
        eprintln!("bar-chip-cycle: timed out waiting for initial inactive snapshot ({seen:?})");
        return 1;
    };
    if !write_marker(&dir.join("bar.ready"), &format!("{init:?}\n")) {
        return 1;
    }

    let Some(p1) = bar_wait(&rx, Duration::from_secs(8), &mut seen, |s| {
        s.available && s.active
    }) else {
        eprintln!("bar-chip-cycle: timed out waiting for active=true ({seen:?})");
        return 1;
    };
    let q1 = query_status_fail_open();
    if p1.owner.as_deref() != Some(expected_owner)
        || p1.jail_name.as_deref() != Some(expected_jail)
        || q1 != p1
    {
        eprintln!("bar-chip-cycle: active mismatch p1={p1:?} q1={q1:?}");
        return 1;
    }
    if !write_marker(&dir.join("bar.active"), &format!("{p1:?}\n")) {
        return 1;
    }

    let Some(p2) = bar_wait(&rx, Duration::from_secs(8), &mut seen, |s| {
        s.available && !s.active
    }) else {
        eprintln!("bar-chip-cycle: timed out waiting for inactive after Super+G off ({seen:?})");
        return 1;
    };
    let q2 = query_status_fail_open();
    if p2.owner.is_some() || p2.jail_name.is_some() || q2 != p2 {
        eprintln!("bar-chip-cycle: inactive mismatch p2={p2:?} q2={q2:?}");
        return 1;
    }
    let summary = format!(
        "BAR_CHIP_OK on=({},owner={:?},jail={:?}) off=({},active={})\n",
        p1.available, p1.owner, p1.jail_name, p2.available, p2.active
    );
    let _ = write_marker(&dir.join("bar.passed"), &summary);
    print!("{summary}");
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match args.get(1).map(String::as_str) {
        Some("--open-window") if args.len() == 5 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            cmd_open_window(&args[2], uid, &args[4])
        }
        Some("--wait-inactive-ms") if args.len() == 4 => {
            let ms: u64 = args[3].parse().unwrap_or(500);
            cmd_wait_inactive_ms(&args[2], ms)
        }
        Some("--inject-keys") if args.len() >= 4 => cmd_inject_keys(&args[2], &args[3..]),
        Some("--bar-chip-cycle") if args.len() == 5 => {
            cmd_bar_chip_cycle(&args[2], &args[3], &args[4])
        }
        Some("--wm-enum") if args.len() == 3 => cmd_wm_enum(&args[2]),
        Some("--probe-acquire") if args.len() == 5 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            let fuid: u32 = args[4].parse().unwrap_or(0);
            cmd_probe_acquire(&args[2], uid, fuid)
        }
        Some("--probe-choragus-denied") if args.len() == 4 => {
            let uid: u32 = args[3].parse().unwrap_or(u32::MAX);
            cmd_probe_choragus_denied(&args[2], uid)
        }
        _ => {
            eprintln!("usage: gm-desktop-probe <--open-window|--wait-inactive-ms|--inject-keys|--bar-chip-cycle|--probe-choragus-denied>");
            2
        }
    };
    exit(code);
}

/// Maximum choragusd `audio-gamemode` reply frame accepted (matches
/// `choragus::gamemode::MAX_FRAME_BYTES`).
const MAX_CHORAGUS_FRAME: usize = 16_384;

/// Connect to choragusd's `audio-gamemode` door as `uid` (never `_moderamen`)
/// and succeed only if choragusd answers with a `denied` reply.
fn cmd_probe_choragus_denied(sock_path: &str, uid: u32) -> i32 {
    if let Err(e) = drop_privs(uid) {
        eprintln!("gm-desktop-probe: setuid({uid}) failed: {e}");
        return 1;
    }
    let mut s = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("gm-desktop-probe: connect {sock_path}: {e}");
            return 1;
        }
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let body: &[u8] = br#"{"op":"query_companions","owner":"alice","exclude_uid":null}"#;
    let len = match u32::try_from(body.len()) {
        Ok(n) => n.to_le_bytes(),
        Err(_) => return 1,
    };
    // choragusd checks the peer uid before reading, so it may already have
    // replied and closed: a failed write is expected and the reply decides.
    let _ = s.write_all(&len);
    let _ = s.write_all(body);
    let mut hdr = [0u8; 4];
    if let Err(e) = s.read_exact(&mut hdr) {
        eprintln!("gm-desktop-probe: choragus reply header: {e}");
        return 1;
    }
    let n = match usize::try_from(u32::from_le_bytes(hdr)) {
        Ok(n) if n > 0 && n <= MAX_CHORAGUS_FRAME => n,
        _ => {
            eprintln!("gm-desktop-probe: choragus reply length out of bounds");
            return 1;
        }
    };
    let mut buf = vec![0u8; n];
    if let Err(e) = s.read_exact(&mut buf) {
        eprintln!("gm-desktop-probe: choragus reply body: {e}");
        return 1;
    }
    let text = String::from_utf8_lossy(&buf);
    println!("CHORAGUS_REPLY {text}");
    if text.contains("\"kind\":\"denied\"") {
        0
    } else {
        1
    }
}
EOF

(cd "$ROOT" && cargo build --manifest-path "$TMP_HELPER_DIR/Cargo.toml" --offline --release --target "$TARGET") \
    || gate_abort "cross-build failed for ephemeral gm-desktop-probe ($TARGET)"

HELPER_BIN="$TMP_HELPER_DIR/target/$TARGET/release/gm-desktop-probe"

mkdir -p "$TMP_PRAECO_DIR/src"
cat > "$TMP_PRAECO_DIR/Cargo.toml" <<EOF
[package]
name = "gm-praeco-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
postcard = { version = "1", features = ["use-std"] }
praeco = { path = "$ROOT/praeco" }
aqueduct = { path = "$ROOT/aqueduct" }
EOF
cp "$ROOT/praeco/Cargo.lock" "$TMP_PRAECO_DIR/Cargo.lock"

cat > "$TMP_PRAECO_DIR/src/main.rs" <<'EOF'
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::exit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aqueduct::{flag, Connection};
use praeco::proto::{self, op, status, Event};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `on_signal` only stores to an `AtomicBool`, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
    }
}

fn drop_privs(uid: u32) -> io::Result<()> {
    // SAFETY: `setgid` and `setuid` pass plain integer IDs with no pointer arguments.
    unsafe {
        if libc::setgid(uid) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::setuid(uid) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn cmd_subscribe(sock: &str, uid: u32, ready_file: &str, events_log: &str) -> i32 {
    install_signal_handlers();
    if let Err(e) = drop_privs(uid) {
        eprintln!("gm-praeco-probe: drop_privs({uid}) failed: {e}");
        return 1;
    }
    let mut conn = match Connection::connect(Path::new(sock)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gm-praeco-probe: connect {sock}: {e}");
            return 1;
        }
    };
    if let Err(e) = conn.send_message(proto::CLASS, op::SUBSCRIBE, flag::RESPONSE_EXPECTED, &[]) {
        eprintln!("gm-praeco-probe: send SUBSCRIBE: {e}");
        return 1;
    }
    loop {
        match conn.recv_message() {
            Ok(m)
                if m.opcode_class == proto::CLASS
                    && m.op == op::SUBSCRIBE
                    && (m.flags & flag::IS_RESPONSE) != 0 =>
            {
                if m.payload.first() != Some(&status::OK) {
                    eprintln!("gm-praeco-probe: SUBSCRIBE rejected: {:?}", m.payload);
                    return 1;
                }
                break;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("gm-praeco-probe: SUBSCRIBE reply error: {e}");
                return 1;
            }
        }
    }

    let mut log = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(events_log)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("gm-praeco-probe: open {events_log}: {e}");
            return 1;
        }
    };

    let tmp_ready = format!("{ready_file}.tmp");
    let pid = std::process::id();
    if let Err(e) = fs::write(&tmp_ready, format!("{pid}\n").as_bytes()) {
        eprintln!("gm-praeco-probe: write {tmp_ready}: {e}");
        return 1;
    }
    if let Err(e) = fs::rename(&tmp_ready, ready_file) {
        eprintln!("gm-praeco-probe: rename {ready_file}: {e}");
        return 1;
    }

    while !STOP.load(Ordering::SeqCst) {
        match conn.recv_message_or_timeout(Duration::from_millis(50)) {
            Ok(None) => {}
            Ok(Some(m)) if m.opcode_class == proto::CLASS && m.op == op::EV => {
                if let Ok(ev) = postcard::from_bytes::<Event>(&m.payload) {
                    match ev {
                        Event::Posted(n) => {
                            let _ = writeln!(
                                log,
                                "POSTED app={} urgency={} title={} body={}",
                                n.app, n.urgency, n.title, n.body
                            );
                            let _ = log.flush();
                        }
                        Event::ChimeOnly(n) => {
                            let _ = writeln!(
                                log,
                                "CHIME app={} urgency={} title={}",
                                n.app, n.urgency, n.title
                            );
                            let _ = log.flush();
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(_)) => {}
            Err(_) => break,
        }
    }
    0
}

fn cmd_post(sock: &str, uid: u32, urgency: u8, title: &str, body: &str) -> i32 {
    if let Err(e) = drop_privs(uid) {
        eprintln!("gm-praeco-probe: drop_privs({uid}) failed: {e}");
        return 1;
    }
    match praeco::client::post(Path::new(sock), urgency, title, body) {
        Ok(id) => {
            println!("POST_ID={id}");
            0
        }
        Err(e) => {
            eprintln!("gm-praeco-probe: post failed: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match args.get(1).map(String::as_str) {
        Some("--subscribe") if args.len() == 6 => {
            let uid: u32 = args[3].parse().unwrap_or(u32::MAX);
            cmd_subscribe(&args[2], uid, &args[4], &args[5])
        }
        Some("--post") if args.len() == 7 => {
            let uid: u32 = args[3].parse().unwrap_or(u32::MAX);
            let urgency: u8 = args[4].parse().unwrap_or(1);
            cmd_post(&args[2], uid, urgency, &args[5], &args[6])
        }
        _ => {
            eprintln!("usage: gm-praeco-probe <--subscribe sock uid ready log|--post sock uid urg title body>");
            2
        }
    };
    exit(code);
}
EOF

(cd "$ROOT" && cargo build --manifest-path "$TMP_PRAECO_DIR/Cargo.toml" --offline --release --target "$TARGET") \
    || gate_abort "cross-build failed for ephemeral gm-praeco-probe ($TARGET)"

PRAECO_HELPER_BIN="$TMP_PRAECO_DIR/target/$TARGET/release/gm-praeco-probe"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$FRESCOD_BIN" "$FORUM_WM_BIN" "$FORUM_CTL_BIN" "$MODERAMEND_BIN" \
    "$STUTTER_BIN" "$BAR_PROBE_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" "$PORTCULLISD_BIN" \
    "$PRAECOD_BIN" "$MEMFED_BIN" "$CHORAGUSD_BIN" "$MEMORYD_BIN" "$E2E_PROBE_BIN" \
    "$HELPER_BIN" "$PRAECO_HELPER_BIN" \
    "$ROOT/etc/jaild.policy.toml" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, FreeBSD release bins: frescod, forum-wm, forum-ctl, moderamend, atrium-stutter, gm-bar-probe, jaild, portcullisd, praecod, memfed, choragusd, memoryd, gm-e2e-probe, probe, praeco-probe)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" \
    "$FRESCOD_BIN" "$FORUM_WM_BIN" "$FORUM_CTL_BIN" "$MODERAMEND_BIN" \
    "$STUTTER_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" "$PORTCULLISD_BIN" "$PRAECOD_BIN" \
    "$MEMFED_BIN" "$CHORAGUSD_BIN" "$MEMORYD_BIN" "$E2E_PROBE_BIN" \
    "$HELPER_BIN" "$PRAECO_HELPER_BIN" <<'PY'
import fcntl
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY,
    FRESCOD_BIN, FORUM_WM_BIN, FORUM_CTL_BIN, MODERAMEND_BIN,
    STUTTER_BIN, JAILD_BIN, RCTL_PROBE_BIN, PORTCULLISD_BIN, PRAECOD_BIN,
    MEMFED_BIN, CHORAGUSD_BIN, MEMORYD_BIN, E2E_PROBE_BIN,
    HELPER_BIN, PRAECO_HELPER_BIN,
) = sys.argv[1:25]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-desktop-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-desktop-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-desktop-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-desktop-e2e-serial.log")

STAGE_BINS = [
    ("frescod", FRESCOD_BIN),
    ("forum-wm", FORUM_WM_BIN),
    ("forum-ctl", FORUM_CTL_BIN),
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", RCTL_PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("praecod", PRAECOD_BIN),
    ("memfed", MEMFED_BIN),
    ("choragusd", CHORAGUSD_BIN),
    ("memoryd", MEMORYD_BIN),
    ("gm-e2e-probe", E2E_PROBE_BIN),
    ("gm-desktop-probe", HELPER_BIN),
    ("gm-praeco-probe", PRAECO_HELPER_BIN),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-desktop
LOGS=$W/logs
FR=/tmp/fresco-headless
mkdir -p "$LOGS" "$FR" /tmp/frescod-kernels /usr/local/bin /etc/atrium /etc/atrium/services.d \
    /var/run/atrium /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats \
    /var/db/atrium/alice \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/fresco /atrium/sockets/fresco-wm /atrium/sockets/fresco-activation \
    /atrium/sockets/forum-ctl
chmod 0755 "$W" "$FR" /var/run/atrium /var/db/atrium /atrium /atrium/sockets \
    /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats \
    /atrium/sockets/fresco /atrium/sockets/fresco-wm /atrium/sockets/fresco-activation \
    /atrium/sockets/forum-ctl
chmod 1777 "$LOGS" /tmp/frescod-kernels
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
log_step() { printf '[desktop-e2e] %s\n' "$1"; }

JAILD_PID=""
PORT_PID=""
BAR_PID=""
MEMFED_PID=""
CHO_PID=""
LYRA_STUB_PID=""
MEMD_PID=""
MEMD_TARGET_PID=""

cleanup_guest() {
    for pf in "$LOGS/praeco-sub2.pid" "$LOGS/praeco-sub.pid" "$LOGS/praecod.pid" "$LOGS/win2.pid" "$LOGS/win.pid" "$LOGS/forum-wm.pid" "$LOGS/moderamend.pid" "$LOGS/frescod.pid"; do
        if [ -f "$pf" ]; then
            p="$(cat "$pf" 2>/dev/null || true)"
            [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true
        fi
    done
    for p in "$BAR_PID" "$MEMD_PID" "$MEMD_TARGET_PID" "$CHO_PID" "$LYRA_STUB_PID" "$MEMFED_PID" "$PORT_PID" "$JAILD_PID"; do
        [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true
    done
    pkill -9 -x gm-praeco-probe 2>/dev/null || true
    pkill -9 -x gm-desktop-probe 2>/dev/null || true
    pkill -9 -x memoryd 2>/dev/null || true
    pkill -9 -x choragusd 2>/dev/null || true
    pkill -9 -x gm-e2e-probe 2>/dev/null || true
    pkill -9 -x memfed 2>/dev/null || true
    pkill -9 -x praecod 2>/dev/null || true
    pkill -9 -x forum-wm 2>/dev/null || true
    pkill -9 -x atrium-moderamend 2>/dev/null || true
    pkill -9 -x frescod 2>/dev/null || true
    pkill -9 -x portcullisd 2>/dev/null || true
    pkill -9 -x atrium-jaild 2>/dev/null || true
    wait 2>/dev/null || true
    jail -r app-org-atrium-gm-u2 2>/dev/null || true
    jail -r app-org-atrium-gm-u0 2>/dev/null || true
    jail -r app-org-atrium-forum-wm 2>/dev/null || true
}
trap cleanup_guest EXIT

for b in frescod forum-wm forum-ctl atrium-moderamend atrium-stutter atrium-jaild gm-rctl-dn-probe portcullisd praecod memfed choragusd memoryd gm-e2e-probe gm-desktop-probe gm-praeco-probe; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/atrium-gm-sleeper
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
pw groupshow alice >/dev/null 2>&1 || pw groupadd alice -g 50001
pw usershow alice >/dev/null 2>&1 || pw useradd alice -u 50001 -g 50001 -d /nonexistent -s /usr/sbin/nologin

chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chown alice:alice /var/db/atrium/alice /atrium/sockets/forum-ctl
chmod 0755 /var/db/atrium/alice /atrium/sockets/forum-ctl

REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK_FILE="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
PRAECO_SOCK="/var/run/atrium/praecod.sock"
MEMFED_SOCK="/var/run/atrium/memfed-ctl.sock"
CHO_SOCK="/var/run/atrium/choragus-gamemode.sock"
LYRA_STUB_SOCK="$W/lyra-stub.sock"
CHO_APP_SOCK="$W/chor-app.sock"
MEMD_MEMBERS="$W/memoryd.members"
USER_GM_CFG="$W/alice-game-mode.toml"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
FRE_GM_SOCK="/var/run/atrium/fresco-gamemode/fresco-gamemode.sock"
STATS_JSON="/var/run/atrium/fresco-stats/stutter.json"
FRE_SOCK="/atrium/sockets/fresco/fresco.sock"
FRE_WM_SOCK="/atrium/sockets/fresco-wm/fresco-wm.sock"
FRE_ACT_SOCK="/atrium/sockets/fresco-activation/fresco-activation.sock"
FRE_INJ_SOCK="$FR/inject.sock"
CTL_SOCK="/atrium/sockets/forum-ctl/forum-ctl.sock"
SET_SOCK="/tmp/gm-display-settings.sock"
FSTAT_SOCK="/tmp/gm-forum-status.sock"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.gm-u0
50012 alice org.atrium.gm-u2
50013 alice org.atrium.calls
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
: > "$LOCK_FILE"
chmod 0644 "$SEAT" "$LOCK_FILE"

cat > "$USER_GM_CFG" <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false

[[notifications]]
app_id = "org.atrium.calls"
label = "Calls"
system_default = true
allowed = true
chime_only = true
EOF
chmod 0644 "$USER_GM_CFG"

cat > /var/db/atrium/alice/game-mode.toml <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false
EOF
cat > /var/db/atrium/alice/forum.toml <<'EOF'
game_mode_hud = true
EOF
chown alice:alice /var/db/atrium/alice/game-mode.toml /var/db/atrium/alice/forum.toml
chmod 0644 /var/db/atrium/alice/game-mode.toml /var/db/atrium/alice/forum.toml

jail -r app-org-atrium-gm-u2 2>/dev/null || true
jail -r app-org-atrium-gm-u0 2>/dev/null || true
jail -r app-org-atrium-forum-wm 2>/dev/null || true
jail -c name=app-org-atrium-forum-wm path=/ persist
jail -c name=app-org-atrium-gm-u0 path=/ persist
jail -c name=app-org-atrium-gm-u2 path=/ persist
WM_JID="$(jls -j app-org-atrium-forum-wm jid)"
GM0_JID="$(jls -j app-org-atrium-gm-u0 jid)"
GM2_JID="$(jls -j app-org-atrium-gm-u2 jid)"

cat > "$JAILD_STATE" <<EOF
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 200

[[jails]]
name = "app-org-atrium-forum-wm"
jid = $WM_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-forum-wm"
uid = 50001
gid = 50001
jail_gen = 100
is_build = false
persistent = true
filtered = false

[[jails]]
name = "app-org-atrium-gm-u0"
jid = $GM0_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-gm-u0"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-gm-u2"
jid = $GM2_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-gm-u2"
uid = 50012
gid = 50012
jail_gen = 102
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096
EOF

rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" \
    "$FRE_GM_SOCK" "$STATS_JSON" "$FRE_SOCK" "$FRE_WM_SOCK" "$FRE_ACT_SOCK" "$FRE_INJ_SOCK" \
    "$CTL_SOCK" "$SET_SOCK" "$FSTAT_SOCK" "$FR/screen.png" "$LOGS/win.ready"

wait_sock() {
    sp="$1"
    j=0
    while [ $j -lt 160 ] && [ ! -S "$sp" ]; do
        sleep 0.05
        j=$((j + 1))
    done
    [ -S "$sp" ]
}

write_forum_toml() {
    tmp="/var/db/atrium/alice/forum.toml.tmp"
    cat > "$tmp"
    chown alice:alice "$tmp"
    chmod 0644 "$tmp"
    mv -f "$tmp" /var/db/atrium/alice/forum.toml
}

count_log_matches() {
    c="$(grep -F -c "$1" "$2" 2>/dev/null || true)"
    printf '%s\n' "${c:-0}"
}

wait_log_matches_gt() {
    pat="$1"
    prev_cnt="$2"
    logf="$3"
    max_iters="${4:-30}"
    j=0
    while [ $j -lt "$max_iters" ]; do
        cur_cnt="$(count_log_matches "$pat" "$logf")"
        if [ "$cur_cnt" -gt "$prev_cnt" ]; then
            return 0
        fi
        sleep 0.05
        j=$((j + 1))
    done
    return 1
}

wait_surfaces_focus() {
    want_cnt="$1"
    want_id="$2"
    j=0
    while [ $j -lt 80 ]; do
        SURF_NOW="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null || true)"
        SURF_CNT="$(printf '%s\n' "$SURF_NOW" | sed '/^$/d' | wc -l | tr -d ' ')"
        if [ "$SURF_CNT" = "$want_cnt" ] && printf '%s\n' "$SURF_NOW" | grep -q "^\* *${want_id} "; then
            return 0
        fi
        sleep 0.1
        j=$((j + 1))
    done
    return 1
}

wait_surfaces_count() {
    want_cnt="$1"
    j=0
    while [ $j -lt 80 ]; do
        SURF_NOW="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null || true)"
        SURF_CNT="$(printf '%s\n' "$SURF_NOW" | sed '/^$/d' | wc -l | tr -d ' ')"
        if [ "$SURF_CNT" = "$want_cnt" ]; then
            return 0
        fi
        sleep 0.1
        j=$((j + 1))
    done
    return 1
}

wait_single_surface_focus() {
    wait_surfaces_focus 1 1
}

start_moderamend() {
    logf="$1"
    rm -f "$WM_SOCK" "$ST_SOCK" "$LOGS/moderamend.pid"
    daemon -f -u _moderamen -p "$LOGS/moderamend.pid" -o "$logf" env \
        MODERAMEN_WM_SOCKET="$WM_SOCK" \
        MODERAMEN_STATUS_SOCKET="$ST_SOCK" \
        MODERAMEN_APP_REGISTRY="$REG" \
        MODERAMEN_SEAT="$SEAT" \
        MODERAMEN_USER_CONFIG="$USER_GM_CFG" \
        MODERAMEN_PORTCULLIS_SOCK="$PORT_SOCK" \
        MODERAMEN_MEMFED_SOCK="$MEMFED_SOCK" \
        MODERAMEN_PRAECO_SOCK="$PRAECO_SOCK" \
        MODERAMEN_CHORAGUS_SOCK="$CHO_SOCK" \
        MODERAMEN_FRESCOD_SOCK="$FRE_GM_SOCK" \
        MODERAMEN_LAMINAR_CTL="$W/missing-laminar" \
        /usr/local/bin/atrium-moderamend </dev/null
    wait_sock "$WM_SOCK" && wait_sock "$ST_SOCK"
    chmod 0666 "$WM_SOCK" "$ST_SOCK" 2>/dev/null || true
    k=0
    MOD_PID=""
    while [ $k -lt 80 ]; do
        MOD_PID="$(cat "$LOGS/moderamend.pid" 2>/dev/null || true)"
        if [ -n "$MOD_PID" ] && kill -0 "$MOD_PID" 2>/dev/null \
           && /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json 2>/dev/null | grep -q '"reachable":true'; then
            return 0
        fi
        sleep 0.05
        k=$((k + 1))
    done
    return 1
}

start_forum_wm() {
    logf="$1"
    rm -f "$CTL_SOCK" "$SET_SOCK" "$FSTAT_SOCK" "$LOGS/forum-wm.pid"
    daemon -f -u alice -p "$LOGS/forum-wm.pid" -o "$logf" env \
        USER=alice \
        FRESCO_SOCKET="$FRE_SOCK" \
        FRESCO_WM_SOCKET="$FRE_WM_SOCK" \
        FORUM_CTL_SOCKET="$CTL_SOCK" \
        DISPLAY_SETTINGS_SOCKET="$SET_SOCK" \
        FORUM_STATUS_SOCKET="$FSTAT_SOCK" \
        FORUM_STATUS_APP_REGISTRY="$REG" \
        MODERAMEN_WM_SOCK="$WM_SOCK" \
        FORUM_WM_SEAT="$SEAT" \
        FORUM_CONFIG=/var/db/atrium/alice/forum.toml \
        FORUM_STATE=/var/db/atrium/alice/forum-spaces.state \
        FORUM_DISPLAYS=/var/db/atrium/alice/forum-displays.state \
        FORUM_SCREEN=1280x720 \
        FORUM_STUTTER_TELEMETRY="$STATS_JSON" \
        /usr/local/bin/forum-wm </dev/null
    wait_sock "$CTL_SOCK"
    chmod 0666 "$CTL_SOCK" 2>/dev/null || true
    k=0
    FWM_PID=""
    while [ $k -lt 80 ]; do
        FWM_PID="$(cat "$LOGS/forum-wm.pid" 2>/dev/null || true)"
        if [ -n "$FWM_PID" ] && kill -0 "$FWM_PID" 2>/dev/null \
           && FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.05
        k=$((k + 1))
    done
    return 1
}

# Step 1 & 2: Start jaild, portcullisd, real frescod, real atrium-moderamend, real forum-wm
log_step "starting jaild, portcullisd, frescod, moderamend, forum-wm"
/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 </dev/null &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 </dev/null &
PORT_PID=$!
wait_sock "$JAILD_SOCK"
wait_sock "$PORT_SOCK"
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

daemon -f -p "$LOGS/frescod.pid" -o "$LOGS/frescod.log" env \
    FRESCOD_SPLIT=0 \
    FRESCOD_DEV_CAPS=all \
    FRESCOD_RENDERER=compute \
    FRESCO_COMPUTE_CACHE=/tmp/frescod-kernels \
    FRESCOD_HEADLESS_OUTPUTS=1280x720 \
    FRESCOD_HEADLESS_PNG="$FR/screen" \
    FRESCOD_APP_REGISTRY="$REG" \
    FRESCOD_SEAT="$SEAT" \
    FRESCOD_SOCK="$FRE_SOCK" \
    FRESCOD_WM_SOCK="$FRE_WM_SOCK" \
    FRESCOD_INPUT_SOCK="$FRE_INJ_SOCK" \
    FRESCOD_ACTIVATION_SOCK="$FRE_ACT_SOCK" \
    FRESCOD_GAMEMODE_SOCK="$FRE_GM_SOCK" \
    FRESCOD_PEER_MODERAMEN_UID=65059 \
    FRESCOD_FRAME_STATS_JSON="$STATS_JSON" \
    /usr/local/bin/frescod </dev/null

i=0
while [ $i -lt 400 ]; do
    if [ -S "$FRE_SOCK" ] && [ -S "$FRE_WM_SOCK" ] && [ -S "$FRE_GM_SOCK" ] && [ -s "$FR/screen.png" ]; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done
chmod 0666 "$FRE_SOCK" "$FRE_WM_SOCK" "$FRE_GM_SOCK" "$FRE_ACT_SOCK" 2>/dev/null || true
FRESCOD_PID="$(cat "$LOGS/frescod.pid" 2>/dev/null || true)"

rm -f "$PRAECO_SOCK" "$LOGS/praecod.pid"
daemon -f -p "$LOGS/praecod.pid" -o "$LOGS/praecod.log" env \
    PRAECO_SOCKET="$PRAECO_SOCK" \
    PRAECO_APP_REGISTRY="$REG" \
    PRAECO_SEAT="$SEAT" \
    PRAECO_MODERAMEN_UID=65059 \
    PRAECO_SUBSCRIBERS=50001 \
    PRAECO_SYSTEM_POSTERS=0:sys \
    PRAECO_FRESCOD_ACTIVATION="$FRE_ACT_SOCK" \
    /usr/local/bin/praecod </dev/null
wait_sock "$PRAECO_SOCK"
chmod 0666 "$PRAECO_SOCK" 2>/dev/null || true

rm -f "$MEMFED_SOCK"
ATRIUM_MODERAMEN_UID=65059 /usr/local/bin/memfed \
    --interval 1 --budget 2048 --ctl-sock "$MEMFED_SOCK" \
    app-org-atrium-gm-u0:1:64 app-org-atrium-gm-u2:1:64 >"$LOGS/memfed.log" 2>&1 </dev/null &
MEMFED_PID=$!
wait_sock "$MEMFED_SOCK"
chmod 0666 "$MEMFED_SOCK" 2>/dev/null || true

rm -f "$LYRA_STUB_SOCK" "$CHO_APP_SOCK" "$CHO_SOCK"
/usr/local/bin/gm-e2e-probe --child-lyra-stub "$LYRA_STUB_SOCK" >"$LOGS/lyra-stub.log" 2>&1 </dev/null &
LYRA_STUB_PID=$!
wait_sock "$LYRA_STUB_SOCK"
/usr/local/bin/choragusd --daemon "$CHO_APP_SOCK" "$LYRA_STUB_SOCK" \
    --gamemode "$CHO_SOCK" --moderamen-uid 65059 --app-registry "$REG" \
    >"$LOGS/choragusd.log" 2>&1 </dev/null &
CHO_PID=$!
wait_sock "$CHO_SOCK"
chmod 0666 "$CHO_SOCK" 2>/dev/null || true

start_moderamend "$LOGS/moderamend-1.log" || true
MOD_PID1="${MOD_PID:-}"

start_forum_wm "$LOGS/forum-wm-1.log" || true
FWM_PID1="${FWM_PID:-}"

# Step 3: Open one real client window (uid=50010) on fresco.sock -> wait for forum-wm focus
log_step "opening uid=50010 client window on fresco.sock"
daemon -f -p "$LOGS/win.pid" -o "$LOGS/win.log" \
    /usr/local/bin/gm-desktop-probe --open-window "$FRE_SOCK" 50010 "$LOGS/win.ready" </dev/null

i=0
while [ $i -lt 100 ] && [ ! -f "$LOGS/win.ready" ]; do
    sleep 0.05
    i=$((i + 1))
done

WIN_FOCUSED=0
i=0
while [ $i -lt 80 ]; do
    FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces >"$LOGS/surfaces-1.log" 2>&1 || true
    if grep -q '^\*' "$LOGS/surfaces-1.log" 2>/dev/null; then
        WIN_FOCUSED=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

INIT_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-idle.log" 2>&1 || true
if [ -n "$FRESCOD_PID" ] && kill -0 "$FRESCOD_PID" 2>/dev/null \
   && [ -n "$MOD_PID1" ] && kill -0 "$MOD_PID1" 2>/dev/null \
   && [ -n "$FWM_PID1" ] && kill -0 "$FWM_PID1" 2>/dev/null \
   && [ -f "$LOGS/win.ready" ] && [ "$WIN_FOCUSED" -eq 1 ] \
   && [ "$INIT_CTL" = "game-mode inactive" ] \
   && grep -q '"reachable":true' "$LOGS/stutter-idle.log" \
   && grep -q '"active":false' "$LOGS/stutter-idle.log"; then
    ok_step desktop_daemons_and_real_window_ready "frescod=$FRESCOD_PID moderamend=$MOD_PID1 forum-wm=$FWM_PID1 + uid=50010 window focused; game-mode initially inactive"
else
    fail_step desktop_daemons_and_real_window_ready "pids=($FRESCOD_PID,$MOD_PID1,$FWM_PID1) focused=$WIN_FOCUSED init_ctl='$INIT_CTL' surfaces=$(cat "$LOGS/surfaces-1.log" 2>/dev/null) win=$(cat "$LOGS/win.log" 2>/dev/null)"
fi

# Step 4: `forum-ctl game-mode on` -> active across forum-ctl, atrium-stutter (--frame-stats --status-sock --json),
# real frescod (zero skipped), and non-empty FRESCOD_HEADLESS_PNG
log_step "enabling Game Mode via real forum-ctl game-mode on"
sleep 1.2
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-on-1.log" 2>&1
CTL_ON_RC=$?

ON_OK=0
i=0
while [ $i -lt 50 ]; do
    CTL_ST1="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    if [ -s "$STATS_JSON" ]; then
        /usr/local/bin/atrium-stutter --frame-stats "$STATS_JSON" --status-sock "$ST_SOCK" --json >"$LOGS/stutter-on-1.log" 2>&1 || true
    fi
    if [ "$CTL_ON_RC" -eq 0 ] \
       && printf '%s' "$CTL_ST1" | grep -q '^game-mode active (manual) ' \
       && grep -q '"game_mode_status":{"reachable":true,"active":true,"owner":"alice","game_jail":"app-org-atrium-gm-u0","game_jail_gen":101' "$LOGS/stutter-on-1.log" 2>/dev/null \
       && grep -q '"frame_stats":{' "$LOGS/stutter-on-1.log" 2>/dev/null \
       && ! grep -q '"total_vblanks":0,' "$LOGS/stutter-on-1.log" 2>/dev/null \
       && [ -s "$FR/screen.png" ] \
       && ! grep -q "frescod apply .* skipped" "$LOGS/moderamend-1.log" 2>/dev/null; then
        ON_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ "$ON_OK" -eq 1 ]; then
    cp "$STATS_JSON" "$LOGS/stutter-snapshot.json" 2>/dev/null || true
    ok_step forum_ctl_gamemode_on_and_stutter_active "forum-ctl status='$CTL_ST1'; atrium-stutter active=true + frame_stats; non-empty PNG; 0 frescod skipped"
else
    /usr/local/bin/gm-desktop-probe --wm-enum "$FRE_WM_SOCK" >"$LOGS/diag-wm-enum.log" 2>&1 || true
    /usr/local/bin/gm-desktop-probe --probe-acquire "$WM_SOCK" 50001 50010 >"$LOGS/diag-acquire.log" 2>&1 || true
    fail_step forum_ctl_gamemode_on_and_stutter_active "rc=$CTL_ON_RC status='$CTL_ST1' wm_enum=$(tr '\n' ' ' < "$LOGS/diag-wm-enum.log" 2>/dev/null) acq=$(cat "$LOGS/diag-acquire.log" 2>/dev/null) stutter=$(cat "$LOGS/stutter-on-1.log" 2>/dev/null)"
fi

# Step 5: `forum-ctl game-mode off` -> both forum-ctl and atrium-stutter revert to inactive
log_step "disabling Game Mode via real forum-ctl game-mode off"
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-off-1.log" 2>&1
CTL_OFF_RC=$?
OFF_OK=0
i=0
while [ $i -lt 40 ]; do
    CTL_ST_OFF="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-off-1.log" 2>&1 || true
    if [ "$CTL_OFF_RC" -eq 0 ] \
       && [ "$CTL_ST_OFF" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-off-1.log" \
       && grep -q '"active":false' "$LOGS/stutter-off-1.log"; then
        OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

if [ "$OFF_OK" -eq 1 ]; then
    ok_step forum_ctl_gamemode_off_reverts "forum-ctl game-mode off reverted both forum-ctl (inactive) and atrium-stutter (active=false)"
else
    fail_step forum_ctl_gamemode_off_reverts "rc=$CTL_OFF_RC ctl='$CTL_ST_OFF' stutter=$(cat "$LOGS/stutter-off-1.log" 2>/dev/null)"
fi

# Step 5b & 5c: Live Super+G hotkey toggle (frescod input -> forum-wm -> moderamend -> forum-ctl/stutter)
# + live forum-bar::game_mode subscriber tracking GAME_CONTROLLER chip state across Super+G ON -> OFF.
log_step "starting forum-bar subscriber and injecting Super+G hotkey toggle ON -> OFF"
rm -f "$LOGS/bar.ready" "$LOGS/bar.active" "$LOGS/bar.passed"
MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/gm-desktop-probe \
    --bar-chip-cycle "$LOGS" alice app-org-atrium-gm-u0 >"$LOGS/bar-chip.log" 2>&1 </dev/null &
BAR_PID=$!

i=0
while [ $i -lt 80 ] && [ ! -f "$LOGS/bar.ready" ]; do
    sleep 0.05
    i=$((i + 1))
done

# Wait for the 2s "Game Mode off" HUD pill window from Step 5 to dismiss so
# surface 1 (uid=50010) is focused cleanly before injecting Super+G.
i=0
while [ $i -lt 80 ]; do
    SURF_NOW="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null || true)"
    SURF_CNT="$(printf '%s\n' "$SURF_NOW" | sed '/^$/d' | wc -l | tr -d ' ')"
    if [ "$SURF_CNT" = "1" ] && printf '%s\n' "$SURF_NOW" | grep -q '^\* *1 '; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

# Inject Super+G press + release (HID KEY_G=0x0a, MOD_GUI=0x08) to toggle ON
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x0a 1 0x08" "KEY 0x0a 0 0x08" >"$LOGS/inject-sg-on.log" 2>&1 || true

SG_ON_OK=0
SG_ON_CTL=""
i=0
while [ $i -lt 60 ]; do
    SG_ON_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-sg-on.log" 2>&1 || true
    if printf '%s' "$SG_ON_CTL" | grep -q '^game-mode active (manual) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-sg-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-sg-on.log" \
       && [ -f "$LOGS/bar.active" ]; then
        SG_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

# Inject Super+G press + release again to toggle OFF
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x0a 1 0x08" "KEY 0x0a 0 0x08" >"$LOGS/inject-sg-off.log" 2>&1 || true

SG_OFF_OK=0
SG_OFF_CTL=""
i=0
while [ $i -lt 60 ]; do
    SG_OFF_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-sg-off.log" 2>&1 || true
    if [ "$SG_OFF_CTL" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-sg-off.log" \
       && grep -q '"active":false' "$LOGS/stutter-sg-off.log" \
       && [ -f "$LOGS/bar.passed" ]; then
        SG_OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait "$BAR_PID" 2>/dev/null
BAR_RC=$?
BAR_PID=""
if [ "$SG_ON_OK" -eq 1 ] && [ "$SG_OFF_OK" -eq 1 ]; then
    ok_step super_g_hotkey_toggles_on_and_off "Super+G (KEY 0x0a mod 0x08) toggled Game Mode ON ('$SG_ON_CTL', stutter active=true) -> OFF ('$SG_OFF_CTL', active=false)"
else
    fail_step super_g_hotkey_toggles_on_and_off "on_ok=$SG_ON_OK('$SG_ON_CTL') off_ok=$SG_OFF_OK('$SG_OFF_CTL') sg_on=$(cat "$LOGS/stutter-sg-on.log" 2>/dev/null) sg_off=$(cat "$LOGS/stutter-sg-off.log" 2>/dev/null)"
fi

if [ "$BAR_RC" -eq 0 ] && [ -f "$LOGS/bar.passed" ]; then
    ok_step forum_bar_game_controller_chip_live "real forum-bar::game_mode tracked GAME_CONTROLLER chip across Super+G toggle: $(cat "$LOGS/bar.passed")"
else
    fail_step forum_bar_game_controller_chip_live "bar_rc=$BAR_RC log=$(cat "$LOGS/bar-chip.log" 2>/dev/null)"
fi

# Step 5d: Auto-trigger via Super+F true fullscreen + immediate unzoom revoke
log_step "testing forum.toml auto-detect, Super+F fullscreen auto-trigger, and Super+F unzoom revoke"
wait_single_surface_focus || true
RELOAD_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
game_mode_hud = false
game_mode_auto_detect = true
game_mode_consented_hints = ["org.atrium.gm-u0"]
EOF
AUTO_RELOAD_OK=0
if wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_BASE" "$LOGS/forum-wm-1.log" 30; then
    AUTO_RELOAD_OK=1
fi

sleep 0.6
AUTO_STACK_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-auto-stack.log" 2>&1 || true
AUTO_STACK_OK=0
if [ "$AUTO_STACK_CTL" = "game-mode inactive" ] \
   && grep -q '"reachable":true' "$LOGS/stutter-auto-stack.log" \
   && grep -q '"active":false' "$LOGS/stutter-auto-stack.log"; then
    AUTO_STACK_OK=1
fi

wait_single_surface_focus || true
ZOOM_ON_BASE="$(count_log_matches 'forum-wm: zoom ON (fullscreen)' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-sf-on.log" 2>&1 || true

AUTO_ZOOM_ON_OK=0
if wait_log_matches_gt 'forum-wm: zoom ON (fullscreen)' "$ZOOM_ON_BASE" "$LOGS/forum-wm-1.log" 40; then
    AUTO_ZOOM_ON_OK=1
fi

AUTO_ON_OK=0
AUTO_ON_CTL=""
i=0
while [ $i -lt 60 ]; do
    AUTO_ON_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-sf-on.log" 2>&1 || true
    if printf '%s' "$AUTO_ON_CTL" | grep -q '^game-mode active (auto) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-sf-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-sf-on.log"; then
        AUTO_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait_single_surface_focus || true
AUTO_STILL_ON=0
AUTO_MID_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
if printf '%s' "$AUTO_MID_CTL" | grep -q '^game-mode active (auto) '; then
    AUTO_STILL_ON=1
fi

ZOOM_OFF_BASE="$(count_log_matches 'forum-wm: zoom OFF' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-sf-off.log" 2>&1 || true

AUTO_ZOOM_OFF_OK=0
if wait_log_matches_gt 'forum-wm: zoom OFF' "$ZOOM_OFF_BASE" "$LOGS/forum-wm-1.log" 40; then
    AUTO_ZOOM_OFF_OK=1
fi

AUTO_OFF_OK=0
AUTO_OFF_CTL=""
i=0
while [ $i -lt 40 ]; do
    AUTO_OFF_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-sf-off.log" 2>&1 || true
    if [ "$AUTO_OFF_CTL" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-sf-off.log" \
       && grep -q '"active":false' "$LOGS/stutter-sf-off.log"; then
        AUTO_OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

if [ "$AUTO_RELOAD_OK" -eq 1 ] && [ "$AUTO_STACK_OK" -eq 1 ] \
   && [ "$AUTO_ZOOM_ON_OK" -eq 1 ] && [ "$AUTO_ON_OK" -eq 1 ] \
   && [ "$AUTO_STILL_ON" -eq 1 ] && [ "$AUTO_ZOOM_OFF_OK" -eq 1 ] \
   && [ "$AUTO_OFF_OK" -eq 1 ]; then
    ok_step auto_trigger_super_f_fullscreen_and_unzoom_revoke "stacked='$AUTO_STACK_CTL' -> Super+F='$AUTO_ON_CTL' (stutter active=true) -> unzoom='$AUTO_OFF_CTL' (active=false)"
else
    fail_step auto_trigger_super_f_fullscreen_and_unzoom_revoke "reload=$AUTO_RELOAD_OK stack=$AUTO_STACK_OK('$AUTO_STACK_CTL') z_on=$AUTO_ZOOM_ON_OK on=$AUTO_ON_OK('$AUTO_ON_CTL') mid=$AUTO_STILL_ON('$AUTO_MID_CTL') z_off=$AUTO_ZOOM_OFF_OK off=$AUTO_OFF_OK('$AUTO_OFF_CTL')"
fi

# Step 5e: Hot-reload forum.toml [game_mode_apps] "never" and "always" policies
log_step "testing forum.toml hot-reload [game_mode_apps] never and always policies"
wait_single_surface_focus || true

RELOAD_NEVER_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
# policy never
game_mode_hud = false
game_mode_auto_detect = true
game_mode_consented_hints = ["org.atrium.gm-u0"]

[game_mode_apps]
"org.atrium.gm-u0" = "never"
EOF
NEVER_RELOAD_OK=0
if wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_NEVER_BASE" "$LOGS/forum-wm-1.log" 30; then
    NEVER_RELOAD_OK=1
fi

wait_single_surface_focus || true
NEVER_ZOOM_ON_BASE="$(count_log_matches 'forum-wm: zoom ON (fullscreen)' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-never-sf-on.log" 2>&1 || true
NEVER_ZOOM_ON_OK=0
if wait_log_matches_gt 'forum-wm: zoom ON (fullscreen)' "$NEVER_ZOOM_ON_BASE" "$LOGS/forum-wm-1.log" 40; then
    NEVER_ZOOM_ON_OK=1
fi

sleep 0.7
NEVER_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-never.log" 2>&1 || true
NEVER_BLOCKED_OK=0
if [ "$NEVER_CTL" = "game-mode inactive" ] \
   && grep -q '"reachable":true' "$LOGS/stutter-never.log" \
   && grep -q '"active":false' "$LOGS/stutter-never.log"; then
    NEVER_BLOCKED_OK=1
fi

NEVER_ZOOM_OFF_BASE="$(count_log_matches 'forum-wm: zoom OFF' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-never-sf-off.log" 2>&1 || true
NEVER_ZOOM_OFF_OK=0
if wait_log_matches_gt 'forum-wm: zoom OFF' "$NEVER_ZOOM_OFF_BASE" "$LOGS/forum-wm-1.log" 40; then
    NEVER_ZOOM_OFF_OK=1
fi
wait_single_surface_focus || true

RELOAD_ALWAYS_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
# policy always (distinct size)
game_mode_hud = false
game_mode_auto_detect = true
game_mode_consented_hints = ["org.atrium.gm-u0"]

[game_mode_apps]
"org.atrium.gm-u0" = "always"
EOF
ALWAYS_RELOAD_OK=0
if wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_ALWAYS_BASE" "$LOGS/forum-wm-1.log" 30; then
    ALWAYS_RELOAD_OK=1
fi

ALWAYS_ON_OK=0
ALWAYS_ON_CTL=""
i=0
while [ $i -lt 40 ]; do
    ALWAYS_ON_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-always-on.log" 2>&1 || true
    if printf '%s' "$ALWAYS_ON_CTL" | grep -q '^game-mode active (auto) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-always-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-always-on.log"; then
        ALWAYS_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait_single_surface_focus || true
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x0a 1 0x08" "KEY 0x0a 0 0x08" >"$LOGS/inject-always-sg-off.log" 2>&1 || true

ALWAYS_SUPPRESS_OK=0
ALWAYS_SUPPRESS_CTL=""
i=0
while [ $i -lt 40 ]; do
    ALWAYS_SUPPRESS_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-always-off.log" 2>&1 || true
    if [ "$ALWAYS_SUPPRESS_CTL" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-always-off.log" \
       && grep -q '"active":false' "$LOGS/stutter-always-off.log"; then
        ALWAYS_SUPPRESS_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait_single_surface_focus || true
RELOAD_RESTORE_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
game_mode_hud = true
EOF
wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_RESTORE_BASE" "$LOGS/forum-wm-1.log" 30 || true

if [ "$NEVER_RELOAD_OK" -eq 1 ] && [ "$NEVER_ZOOM_ON_OK" -eq 1 ] \
   && [ "$NEVER_BLOCKED_OK" -eq 1 ] && [ "$NEVER_ZOOM_OFF_OK" -eq 1 ] \
   && [ "$ALWAYS_RELOAD_OK" -eq 1 ] && [ "$ALWAYS_ON_OK" -eq 1 ] \
   && [ "$ALWAYS_SUPPRESS_OK" -eq 1 ]; then
    ok_step forum_toml_hot_reload_never_and_always_policies "never blocked Super+F fullscreen ('$NEVER_CTL'); always activated stacked ('$ALWAYS_ON_CTL'); Super+G suppressed ('$ALWAYS_SUPPRESS_CTL')"
else
    fail_step forum_toml_hot_reload_never_and_always_policies "never_reload=$NEVER_RELOAD_OK nz_on=$NEVER_ZOOM_ON_OK never_blocked=$NEVER_BLOCKED_OK('$NEVER_CTL') nz_off=$NEVER_ZOOM_OFF_OK always_reload=$ALWAYS_RELOAD_OK always_on=$ALWAYS_ON_OK('$ALWAYS_ON_CTL') suppress=$ALWAYS_SUPPRESS_OK('$ALWAYS_SUPPRESS_CTL')"
fi

# Step 5f: Multi-window transient focus loss + FocusRegained cancels 2.5 s debounce
log_step "testing multi-window Super+Tab focus loss + FocusRegained cancels 2.5 s debounce"
wait_single_surface_focus || true
RELOAD_MW_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
# multi-window debounce checks (no perf_hud Document surface under FRESCOD_SPLIT=0)
game_mode_hud = false
EOF
wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_MW_BASE" "$LOGS/forum-wm-1.log" 30 || true

daemon -f -p "$LOGS/win2.pid" -o "$LOGS/win2.log" \
    /usr/local/bin/gm-desktop-probe --open-window "$FRE_SOCK" 50012 "$LOGS/win2.ready" </dev/null
i=0
while [ $i -lt 100 ] && [ ! -f "$LOGS/win2.ready" ]; do
    sleep 0.05
    i=$((i + 1))
done
WIN2_PID="$(cat "$LOGS/win2.pid" 2>/dev/null || true)"
SURF2_ID="$(cut -f2 "$LOGS/win2.ready" 2>/dev/null || true)"

MW_OPEN_OK=0
if [ -n "$SURF2_ID" ] && wait_surfaces_count 2; then
    MW_OPEN_OK=1
fi

if ! FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q '^\* *1 '; then
    /usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-mw-prefoc1.log" 2>&1 || true
fi
MW_PREFOC1_OK=0
if wait_surfaces_focus 2 1; then
    MW_PREFOC1_OK=1
fi

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-mw-on1.log" 2>&1 || true
MW_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    C_MW1="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-mw-on1.log" 2>&1 || true
    if printf '%s' "$C_MW1" | grep -q '^game-mode active (manual) surface 1 ' \
       && grep -q '"reachable":true' "$LOGS/stutter-mw-on1.log" \
       && grep -q '"active":true' "$LOGS/stutter-mw-on1.log" \
       && grep -q '"game_jail":"app-org-atrium-gm-u0"' "$LOGS/stutter-mw-on1.log"; then
        MW_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MW_PILL_CLEAR_OK=0
if wait_surfaces_focus 2 1; then
    sleep 0.3
    MW_PILL_CLEAR_OK=1
fi

/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-mw-tab1.log" 2>&1 || true
MW_SW2_OK=0
if wait_surfaces_focus 2 "$SURF2_ID"; then
    MW_SW2_OK=1
fi
sleep 1.0
MW_HOLD_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-mw-hold.log" 2>&1 || true
MW_HOLD_OK=0
if printf '%s' "$MW_HOLD_CTL" | grep -q '^game-mode active (manual) surface 1 ' \
   && grep -q '"reachable":true' "$LOGS/stutter-mw-hold.log" \
   && grep -q '"active":true' "$LOGS/stutter-mw-hold.log" \
   && grep -q '"game_jail":"app-org-atrium-gm-u0"' "$LOGS/stutter-mw-hold.log"; then
    MW_HOLD_OK=1
fi

/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-mw-tab2.log" 2>&1 || true
MW_BACK1_OK=0
if wait_surfaces_focus 2 1; then
    MW_BACK1_OK=1
fi
sleep 2.0
MW_REG_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-mw-regained.log" 2>&1 || true
MW_REG_OK=0
if printf '%s' "$MW_REG_CTL" | grep -q '^game-mode active (manual) surface 1 ' \
   && grep -q '"reachable":true' "$LOGS/stutter-mw-regained.log" \
   && grep -q '"active":true' "$LOGS/stutter-mw-regained.log" \
   && grep -q '"game_jail":"app-org-atrium-gm-u0"' "$LOGS/stutter-mw-regained.log"; then
    MW_REG_OK=1
fi

if [ "$MW_OPEN_OK" -eq 1 ] && [ "$MW_PREFOC1_OK" -eq 1 ] && [ "$MW_ON_OK" -eq 1 ] \
   && [ "$MW_PILL_CLEAR_OK" -eq 1 ] && [ "$MW_SW2_OK" -eq 1 ] && [ "$MW_HOLD_OK" -eq 1 ] \
   && [ "$MW_BACK1_OK" -eq 1 ] && [ "$MW_REG_OK" -eq 1 ]; then
    ok_step multi_window_focus_lost_regained_within_debounce "2 windows active (1,$SURF2_ID); Super+Tab->$SURF2_ID held 1.0s ('$MW_HOLD_CTL'); Super+Tab->1 FocusRegained held past 3.0s ('$MW_REG_CTL')"
else
    fail_step multi_window_focus_lost_regained_within_debounce "surf2=$SURF2_ID open=$MW_OPEN_OK p1=$MW_PREFOC1_OK on=$MW_ON_OK pill=$MW_PILL_CLEAR_OK sw2=$MW_SW2_OK hold=$MW_HOLD_OK('$MW_HOLD_CTL') b1=$MW_BACK1_OK reg=$MW_REG_OK('$MW_REG_CTL')"
fi

# Step 5g: Multi-window sustained focus loss expires 2.5 s debounce and revokes
log_step "testing multi-window sustained focus loss past 2.5 s debounce expires lease"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-mw-tab-exp.log" 2>&1 || true
EXP_SW2_OK=0
if wait_surfaces_focus 2 "$SURF2_ID"; then
    EXP_SW2_OK=1
fi

sleep 0.5
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-mw-exp-early.log" 2>&1 || true
EXP_EARLY_OK=0
if grep -q '"reachable":true' "$LOGS/stutter-mw-exp-early.log" \
   && grep -q '"active":true' "$LOGS/stutter-mw-exp-early.log"; then
    EXP_EARLY_OK=1
fi

EXP_REVOKED_OK=0
EXP_CTL=""
i=0
while [ $i -lt 45 ]; do
    EXP_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-mw-exp-done.log" 2>&1 || true
    if [ "$EXP_CTL" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-mw-exp-done.log" \
       && grep -q '"active":false' "$LOGS/stutter-mw-exp-done.log"; then
        EXP_REVOKED_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ "$EXP_SW2_OK" -eq 1 ] && [ "$EXP_EARLY_OK" -eq 1 ] && [ "$EXP_REVOKED_OK" -eq 1 ]; then
    ok_step multi_window_focus_lost_debounce_expires "Super+Tab->$SURF2_ID held at +0.5s then auto-revoked after 2.5s debounce ('$EXP_CTL', stutter active=false)"
else
    fail_step multi_window_focus_lost_debounce_expires "sw2=$EXP_SW2_OK early=$EXP_EARLY_OK revoked=$EXP_REVOKED_OK('$EXP_CTL') early_st=$(cat "$LOGS/stutter-mw-exp-early.log" 2>/dev/null) done_st=$(cat "$LOGS/stutter-mw-exp-done.log" 2>/dev/null)"
fi

# Step 5g2: Fullscreen Super+Tab escape/restore + per-space zoom persistence across Super+2 / Super+1
log_step "testing fullscreen Super+Tab escape/restore and per-space zoom restore across Super+2 / Super+1"
wait_surfaces_count 2 || true
RELOAD_FS_BASE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
# multi-window fullscreen escape and per-space zoom restore check
game_mode_hud = false
game_mode_auto_detect = true
game_mode_consented_hints = ["org.atrium.gm-u0"]
EOF
FS_RELOAD_OK=0
if wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_FS_BASE" "$LOGS/forum-wm-1.log" 30; then
    FS_RELOAD_OK=1
fi

if ! FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q '^\* *1 '; then
    /usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-fs-prefoc1.log" 2>&1 || true
fi
wait_surfaces_focus 2 1 || true

FS_ZOOM_ON_BASE="$(count_log_matches 'forum-wm: zoom ON (fullscreen)' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-fs-sf-on.log" 2>&1 || true
FS_ZOOM_ON_OK=0
if wait_log_matches_gt 'forum-wm: zoom ON (fullscreen)' "$FS_ZOOM_ON_BASE" "$LOGS/forum-wm-1.log" 40; then
    FS_ZOOM_ON_OK=1
fi

FS_AUTO_ON_OK=0
FS_AUTO_ON_CTL=""
i=0
while [ $i -lt 40 ]; do
    FS_AUTO_ON_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-fs-on.log" 2>&1 || true
    if printf '%s' "$FS_AUTO_ON_CTL" | grep -q '^game-mode active (auto) surface 1 ' \
       && grep -q '"reachable":true' "$LOGS/stutter-fs-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-fs-on.log"; then
        FS_AUTO_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait_surfaces_focus 2 1 || true
sleep 0.3

# Super+Tab must escape fullscreen onto SURF2_ID while debounce holds active
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-fs-tab-esc.log" 2>&1 || true
FS_ESC_OK=0
if wait_surfaces_focus 2 "$SURF2_ID"; then
    FS_ESC_OK=1
fi
sleep 0.8
FS_ESC_HOLD_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-fs-esc.log" 2>&1 || true
FS_ESC_HOLD_OK=0
if printf '%s' "$FS_ESC_HOLD_CTL" | grep -q '^game-mode active (auto) surface 1 ' \
   && grep -q '"active":true' "$LOGS/stutter-fs-esc.log"; then
    FS_ESC_HOLD_OK=1
fi

# Super+Tab back must restore focus to surface 1 and keep auto fullscreen active
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-fs-tab-ret.log" 2>&1 || true
FS_RET_OK=0
if wait_surfaces_focus 2 1; then
    FS_RET_OK=1
fi
sleep 0.4
FS_RET_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-fs-ret.log" 2>&1 || true
FS_RET_HOLD_OK=0
if printf '%s' "$FS_RET_CTL" | grep -q '^game-mode active (auto) surface 1 ' \
   && grep -q '"active":true' "$LOGS/stutter-fs-ret.log"; then
    FS_RET_HOLD_OK=1
fi

# Super+2 immediately revokes (< 500 ms); Super+1 restores per-space zoom -> auto-acquires WITHOUT pressing Super+F again
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x1f 1 0x08" "KEY 0x1f 0 0x08" >"$LOGS/inject-fs-sp2.log" 2>&1 || true
/usr/local/bin/gm-desktop-probe --wait-inactive-ms "$ST_SOCK" 500 >"$LOGS/fs-sp2-wait.log" 2>&1
FS_SP2_RC=$?
FS_SP2_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"

/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x1e 1 0x08" "KEY 0x1e 0 0x08" >"$LOGS/inject-fs-sp1.log" 2>&1 || true
FS_SP1_RESTORE_OK=0
FS_SP1_CTL=""
i=0
while [ $i -lt 50 ]; do
    FS_SP1_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-fs-sp1.log" 2>&1 || true
    if printf '%s' "$FS_SP1_CTL" | grep -q '^game-mode active (auto) surface 1 ' \
       && grep -q '"reachable":true' "$LOGS/stutter-fs-sp1.log" \
       && grep -q '"active":true' "$LOGS/stutter-fs-sp1.log"; then
        FS_SP1_RESTORE_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

wait_surfaces_focus 2 1 || true
FS_ZOOM_OFF_BASE="$(count_log_matches 'forum-wm: zoom OFF' "$LOGS/forum-wm-1.log")"
/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x09 1 0x08" "KEY 0x09 0 0x08" >"$LOGS/inject-fs-sf-off.log" 2>&1 || true
FS_ZOOM_OFF_OK=0
if wait_log_matches_gt 'forum-wm: zoom OFF' "$FS_ZOOM_OFF_BASE" "$LOGS/forum-wm-1.log" 40; then
    FS_ZOOM_OFF_OK=1
fi
FS_OFF_OK=0
FS_OFF_CTL=""
i=0
while [ $i -lt 40 ]; do
    FS_OFF_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-fs-off.log" 2>&1 || true
    if [ "$FS_OFF_CTL" = "game-mode inactive" ] \
       && grep -q '"active":false' "$LOGS/stutter-fs-off.log"; then
        FS_OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

# Restore stacked multi-window config (game_mode_hud = false) before Step 5h; Step 5h restores game_mode_hud = true
RELOAD_FS_RESTORE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
# post-fullscreen multi-window checks
game_mode_hud = false
EOF
wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_FS_RESTORE" "$LOGS/forum-wm-1.log" 30 || true

if [ "$FS_RELOAD_OK" -eq 1 ] && [ "$FS_ZOOM_ON_OK" -eq 1 ] && [ "$FS_AUTO_ON_OK" -eq 1 ] \
   && [ "$FS_ESC_OK" -eq 1 ] && [ "$FS_ESC_HOLD_OK" -eq 1 ] && [ "$FS_RET_OK" -eq 1 ] && [ "$FS_RET_HOLD_OK" -eq 1 ] \
   && [ "$FS_SP2_RC" -eq 0 ] && [ "$FS_SP2_CTL" = "game-mode inactive" ] \
   && [ "$FS_SP1_RESTORE_OK" -eq 1 ] && [ "$FS_ZOOM_OFF_OK" -eq 1 ] && [ "$FS_OFF_OK" -eq 1 ]; then
    ok_step fullscreen_super_tab_escape_and_space_zoom_restore "Super+F->auto; Super+Tab->$SURF2_ID escaped & returned; Super+2 revoked ($(cat "$LOGS/fs-sp2-wait.log")); Super+1 restored zoom & auto-acquired ('$FS_SP1_CTL'); Super+F unzoomed ('$FS_OFF_CTL')"
else
    fail_step fullscreen_super_tab_escape_and_space_zoom_restore "rel=$FS_RELOAD_OK z_on=$FS_ZOOM_ON_OK a_on=$FS_AUTO_ON_OK('$FS_AUTO_ON_CTL') esc=$FS_ESC_OK esc_h=$FS_ESC_HOLD_OK('$FS_ESC_HOLD_CTL') ret=$FS_RET_OK ret_h=$FS_RET_HOLD_OK('$FS_RET_CTL') sp2_rc=$FS_SP2_RC('$FS_SP2_CTL') sp1=$FS_SP1_RESTORE_OK('$FS_SP1_CTL') z_off=$FS_ZOOM_OFF_OK off=$FS_OFF_OK('$FS_OFF_CTL')"
fi

# Step 5h: Space switch (Super+2) and leased window exit (SIGTERM -> window_destroy) revoke immediately
log_step "testing Super+2 Space-switch and SIGTERM leased-window exit immediate revocations"
wait_surfaces_count 2 || true
if ! FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q '^\* *1 '; then
    /usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-sp-prefoc1.log" 2>&1 || true
fi
wait_surfaces_focus 2 1 || true

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-sp-on1.log" 2>&1 || true
SP_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    if /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json 2>/dev/null | grep -q '"active":true'; then
        SP_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x1f 1 0x08" "KEY 0x1f 0 0x08" >"$LOGS/inject-sp2.log" 2>&1 || true
/usr/local/bin/gm-desktop-probe --wait-inactive-ms "$ST_SOCK" 500 >"$LOGS/sp2-wait.log" 2>&1
SP2_WAIT_RC=$?
SP2_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"

/usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x1e 1 0x08" "KEY 0x1e 0 0x08" >"$LOGS/inject-sp1.log" 2>&1 || true
wait_surfaces_count 2 || true
if ! FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q "^\* *${SURF2_ID} "; then
    /usr/local/bin/gm-desktop-probe --inject-keys "$FRE_INJ_SOCK" "KEY 0x2b 1 0x08" "KEY 0x2b 0 0x08" >"$LOGS/inject-w2-prefoc.log" 2>&1 || true
fi
W2_FOC_OK=0
if wait_surfaces_focus 2 "$SURF2_ID"; then
    W2_FOC_OK=1
fi

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-w2-on.log" 2>&1 || true
W2_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    C_W2="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-w2-on.log" 2>&1 || true
    if printf '%s' "$C_W2" | grep -q "^game-mode active (manual) surface ${SURF2_ID} " \
       && grep -q '"reachable":true' "$LOGS/stutter-w2-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-w2-on.log" \
       && grep -q '"game_jail":"app-org-atrium-gm-u2"' "$LOGS/stutter-w2-on.log"; then
        W2_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

kill -TERM "$WIN2_PID" 2>/dev/null || true
i=0
while [ $i -lt 40 ] && kill -0 "$WIN2_PID" 2>/dev/null; do
    sleep 0.05
    i=$((i + 1))
done
/usr/local/bin/gm-desktop-probe --wait-inactive-ms "$ST_SOCK" 500 >"$LOGS/w2-exit-wait.log" 2>&1
W2_EXIT_WAIT_RC=$?
W2_EXIT_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"

RELOAD_MW_RESTORE="$(count_log_matches 'forum-wm: reloaded config' "$LOGS/forum-wm-1.log")"
write_forum_toml <<'EOF'
game_mode_hud = true
EOF
wait_log_matches_gt 'forum-wm: reloaded config' "$RELOAD_MW_RESTORE" "$LOGS/forum-wm-1.log" 30 || true
SURF1_SOLE_OK=0
if wait_single_surface_focus; then
    SURF1_SOLE_OK=1
fi

if [ "$SP_ON_OK" -eq 1 ] && [ "$SP2_WAIT_RC" -eq 0 ] && [ "$SP2_CTL" = "game-mode inactive" ] \
   && [ "$W2_FOC_OK" -eq 1 ] && [ "$W2_ON_OK" -eq 1 ] \
   && [ "$W2_EXIT_WAIT_RC" -eq 0 ] && [ "$W2_EXIT_CTL" = "game-mode inactive" ] \
   && [ "$SURF1_SOLE_OK" -eq 1 ]; then
    ok_step space_switch_and_window_exit_revoke_immediately "Super+2 revoked ($(cat "$LOGS/sp2-wait.log")); surface 2 (gm-u2) SIGTERM revoked ($(cat "$LOGS/w2-exit-wait.log")); surface 1 sole focus restored"
else
    fail_step space_switch_and_window_exit_revoke_immediately "sp_on=$SP_ON_OK sp2_rc=$SP2_WAIT_RC('$SP2_CTL' $(cat "$LOGS/sp2-wait.log" 2>/dev/null)) w2_foc=$W2_FOC_OK w2_on=$W2_ON_OK w2_rc=$W2_EXIT_WAIT_RC('$W2_EXIT_CTL' $(cat "$LOGS/w2-exit-wait.log" 2>/dev/null)) s1=$SURF1_SOLE_OK"
fi

# Step 5i: Live praecod Tier 1 immediate alert, Tier 3 deferral, and Game Mode off deferred_summary
log_step "testing live praecod Tier 1 immediate delivery, Tier 3 deferral, and Game Mode off summary flush"
wait_single_surface_focus || true
rm -f "$LOGS/praeco-sub.pid" "$LOGS/praeco-sub.ready" "$LOGS/praeco-events.log"
daemon -f -p "$LOGS/praeco-sub.pid" -o "$LOGS/praeco-sub.log" \
    /usr/local/bin/gm-praeco-probe --subscribe "$PRAECO_SOCK" 50001 "$LOGS/praeco-sub.ready" "$LOGS/praeco-events.log" </dev/null

PSUB_READY=0
i=0
while [ $i -lt 80 ]; do
    if [ -f "$LOGS/praeco-sub.ready" ]; then
        PSUB_READY=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
PSUB_PID="$(cat "$LOGS/praeco-sub.pid" 2>/dev/null || true)"

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-praeco-on.log" 2>&1 || true
PR_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    C_PR="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-praeco-on.log" 2>&1 || true
    if printf '%s' "$C_PR" | grep -q '^game-mode active (manual) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-praeco-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-praeco-on.log"; then
        PR_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
sleep 0.2

/usr/local/bin/gm-praeco-probe --post "$PRAECO_SOCK" 50012 1 "Build finished" "crate ok" >"$LOGS/post-t3.log" 2>&1
POST_T3_RC=$?
/usr/local/bin/gm-praeco-probe --post "$PRAECO_SOCK" 0 2 "Battery critical" "3% remaining" >"$LOGS/post-t1.log" 2>&1
POST_T1_RC=$?

T1_IMMED_OK=0
i=0
while [ $i -lt 30 ]; do
    if grep -Fq 'POSTED app=sys urgency=2 title=Battery critical' "$LOGS/praeco-events.log" 2>/dev/null; then
        T1_IMMED_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

sleep 0.5
T3_HELD_OK=0
if ! grep -Fq 'Build finished' "$LOGS/praeco-events.log" 2>/dev/null; then
    T3_HELD_OK=1
fi

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-praeco-off.log" 2>&1 || true
SUMMARY_OK=0
i=0
while [ $i -lt 40 ]; do
    if grep -Eq '^POSTED app=org\.atrium\.praeco urgency=[0-9]+ title=1 notification held during Game Mode body=.*Build finished' "$LOGS/praeco-events.log" 2>/dev/null; then
        SUMMARY_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

if [ -n "$PSUB_PID" ]; then
    kill -TERM "$PSUB_PID" 2>/dev/null || true
    i=0
    while [ $i -lt 40 ] && kill -0 "$PSUB_PID" 2>/dev/null; do
        sleep 0.05
        i=$((i + 1))
    done
fi
wait_single_surface_focus || true

if [ "$PSUB_READY" -eq 1 ] && [ "$PR_ON_OK" -eq 1 ] && [ "$POST_T3_RC" -eq 0 ] && [ "$POST_T1_RC" -eq 0 ] \
   && [ "$T1_IMMED_OK" -eq 1 ] && [ "$T3_HELD_OK" -eq 1 ] && [ "$SUMMARY_OK" -eq 1 ]; then
    ok_step live_praecod_tier1_tier3_deferral_and_summary "Tier 1 sys urgency=2 delivered immediately while Tier 3 gm-u2 held; game-mode off flushed org.atrium.praeco summary ('1 notification held during Game Mode')"
else
    fail_step live_praecod_tier1_tier3_deferral_and_summary "ready=$PSUB_READY on=$PR_ON_OK t3_rc=$POST_T3_RC t1_rc=$POST_T1_RC t1_ok=$T1_IMMED_OK t3_held=$T3_HELD_OK summary=$SUMMARY_OK events='$(tr '\n' ';' < "$LOGS/praeco-events.log" 2>/dev/null)'"
fi

# Step 5k: Live Curia Tier 2 chime_only breakthrough (org.atrium.calls) without double-queuing
log_step "testing live Curia Tier 2 chime_only breakthrough vs Tier 3 deferral"
wait_single_surface_focus || true
rm -f "$LOGS/praeco-sub2.pid" "$LOGS/praeco-sub2.ready" "$LOGS/praeco-tier2-events.log"
daemon -f -p "$LOGS/praeco-sub2.pid" -o "$LOGS/praeco-sub2.log" \
    /usr/local/bin/gm-praeco-probe --subscribe "$PRAECO_SOCK" 50001 "$LOGS/praeco-sub2.ready" "$LOGS/praeco-tier2-events.log" </dev/null

PSUB2_READY=0
i=0
while [ $i -lt 80 ]; do
    if [ -f "$LOGS/praeco-sub2.ready" ]; then
        PSUB2_READY=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
PSUB2_PID="$(cat "$LOGS/praeco-sub2.pid" 2>/dev/null || true)"

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-tier2-on.log" 2>&1 || true
T2_GM_ON=0
i=0
while [ $i -lt 40 ]; do
    C_T2="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-tier2-on.log" 2>&1 || true
    if printf '%s' "$C_T2" | grep -q '^game-mode active (manual) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-tier2-on.log" \
       && grep -q '"active":true' "$LOGS/stutter-tier2-on.log"; then
        T2_GM_ON=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
sleep 0.2

/usr/local/bin/gm-praeco-probe --post "$PRAECO_SOCK" 50013 1 "Incoming call" "Alice calling" >"$LOGS/post-t2-call.log" 2>&1
POST_T2_RC=$?
/usr/local/bin/gm-praeco-probe --post "$PRAECO_SOCK" 50012 1 "Background sync" "done" >"$LOGS/post-t3-bg.log" 2>&1
POST_T3_BG_RC=$?

T2_CHIME_OK=0
i=0
while [ $i -lt 30 ]; do
    if grep -Fq 'CHIME app=org.atrium.calls urgency=1 title=Incoming call' "$LOGS/praeco-tier2-events.log" 2>/dev/null; then
        T2_CHIME_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

sleep 0.5
T2_NO_TOAST=0
if ! grep -Fq 'POSTED app=org.atrium.calls' "$LOGS/praeco-tier2-events.log" 2>/dev/null; then
    T2_NO_TOAST=1
fi
T3_BG_HELD=0
if ! grep -Fq 'Background sync' "$LOGS/praeco-tier2-events.log" 2>/dev/null; then
    T3_BG_HELD=1
fi

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-tier2-off.log" 2>&1 || true
T2_SUMMARY_OK=0
i=0
while [ $i -lt 40 ]; do
    if grep -Eq '^POSTED app=org\.atrium\.praeco urgency=[0-9]+ title=1 notification held during Game Mode body=org\.atrium\.gm-u2: Background sync$' "$LOGS/praeco-tier2-events.log" 2>/dev/null; then
        T2_SUMMARY_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
T2_NOT_IN_SUMMARY=0
if ! grep -F 'held during Game Mode' "$LOGS/praeco-tier2-events.log" 2>/dev/null | grep -Fq 'Incoming call'; then
    T2_NOT_IN_SUMMARY=1
fi

if [ -n "$PSUB2_PID" ]; then
    kill -TERM "$PSUB2_PID" 2>/dev/null || true
    i=0
    while [ $i -lt 40 ] && kill -0 "$PSUB2_PID" 2>/dev/null; do
        sleep 0.05
        i=$((i + 1))
    done
fi
wait_single_surface_focus || true

if [ "$PSUB2_READY" -eq 1 ] && [ "$T2_GM_ON" -eq 1 ] && [ "$POST_T2_RC" -eq 0 ] && [ "$POST_T3_BG_RC" -eq 0 ] \
   && [ "$T2_CHIME_OK" -eq 1 ] && [ "$T2_NO_TOAST" -eq 1 ] && [ "$T3_BG_HELD" -eq 1 ] \
   && [ "$T2_SUMMARY_OK" -eq 1 ] && [ "$T2_NOT_IN_SUMMARY" -eq 1 ]; then
    ok_step live_curia_tier2_chime_only_breakthrough "Tier 2 org.atrium.calls emitted CHIME without visual toast or summary double-queue while Tier 3 gm-u2 flushed cleanly"
else
    fail_step live_curia_tier2_chime_only_breakthrough "ready=$PSUB2_READY on=$T2_GM_ON t2_rc=$POST_T2_RC bg_rc=$POST_T3_BG_RC chime=$T2_CHIME_OK no_toast=$T2_NO_TOAST bg_held=$T3_BG_HELD summary=$T2_SUMMARY_OK no_dbl=$T2_NOT_IN_SUMMARY events='$(tr '\n' ';' < "$LOGS/praeco-tier2-events.log" 2>/dev/null)'"
fi

# Step 5l: Live memfed tier-weight lease apply (u0 w=10, u2 w=0.25) and revert (w=1)
log_step "testing live memfed tier-weight lease apply and revert"
wait_single_surface_focus || true
MEM_ALIVE=0
if [ -n "$MEMFED_PID" ] && kill -0 "$MEMFED_PID" 2>/dev/null \
   && grep -Fq 'listening for tier-weight leases on' "$LOGS/memfed.log" 2>/dev/null \
   && grep -Fq 'app-org-atrium-gm-u0 w=1 ' "$LOGS/memfed.log" 2>/dev/null \
   && grep -Fq 'app-org-atrium-gm-u2 w=1 ' "$LOGS/memfed.log" 2>/dev/null; then
    MEM_ALIVE=1
fi

MEM_BASE1="$(wc -l < "$LOGS/memfed.log" | tr -d ' ')"
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-memfed-on.log" 2>&1 || true
MEM_CTL_ON=0
i=0
while [ $i -lt 40 ]; do
    C_MF="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    if printf '%s' "$C_MF" | grep -q '^game-mode active (manual) '; then
        MEM_CTL_ON=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MEM_APPLY_OK=0
U0_LINE=""
U2_LINE=""
i=0
while [ $i -lt 40 ]; do
    NEW_ON="$(sed -n "$((MEM_BASE1 + 1)),\$p" "$LOGS/memfed.log" 2>/dev/null || true)"
    U0_LINE="$(printf '%s\n' "$NEW_ON" | grep -E 'jail app-org-atrium-gm-u0 w=10 ' | tail -n 1 || true)"
    U2_LINE="$(printf '%s\n' "$NEW_ON" | grep -E 'jail app-org-atrium-gm-u2 w=0\.25 ' | tail -n 1 || true)"
    if [ -n "$U0_LINE" ] && [ -n "$U2_LINE" ]; then
        MEM_APPLY_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MEM_BASE2="$(wc -l < "$LOGS/memfed.log" | tr -d ' ')"
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-memfed-off.log" 2>&1 || true
MEM_CTL_OFF=0
i=0
while [ $i -lt 40 ]; do
    C_MF_OFF="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    if [ "$C_MF_OFF" = "game-mode inactive" ]; then
        MEM_CTL_OFF=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MEM_REVERT_OK=0
i=0
while [ $i -lt 40 ]; do
    NEW_OFF="$(sed -n "$((MEM_BASE2 + 1)),\$p" "$LOGS/memfed.log" 2>/dev/null || true)"
    if printf '%s\n' "$NEW_OFF" | grep -Fq 'app-org-atrium-gm-u0 w=1 ' \
       && printf '%s\n' "$NEW_OFF" | grep -Fq 'app-org-atrium-gm-u2 w=1 '; then
        MEM_REVERT_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MEM_NO_SKIP=0
if ! grep -Eq 'memfed .* skipped|memfed .* error|memfed .* failed' "$LOGS/moderamend-1.log" 2>/dev/null; then
    MEM_NO_SKIP=1
fi
wait_single_surface_focus || true

if [ "$MEM_ALIVE" -eq 1 ] && [ "$MEM_CTL_ON" -eq 1 ] && [ "$MEM_APPLY_OK" -eq 1 ] \
   && [ "$MEM_CTL_OFF" -eq 1 ] && [ "$MEM_REVERT_OK" -eq 1 ] && [ "$MEM_NO_SKIP" -eq 1 ]; then
    ok_step live_memfed_tier_weights_apply_and_revert "memfed applied ($U0_LINE | $U2_LINE) and reverted both to w=1 cleanly"
else
    fail_step live_memfed_tier_weights_apply_and_revert "alive=$MEM_ALIVE on=$MEM_CTL_ON apply=$MEM_APPLY_OK('$U0_LINE'|'$U2_LINE') off=$MEM_CTL_OFF rev=$MEM_REVERT_OK no_skip=$MEM_NO_SKIP tail='$(tail -n 10 "$LOGS/memfed.log" 2>/dev/null | tr '\n' ';')'"
fi

# Step 5m: Live choragusd audio-gamemode peer auth + live moderamend lease connection
log_step "testing live choragusd audio-gamemode peer auth and moderamend lease path"
wait_single_surface_focus || true
CHO_ALIVE=0
if [ -n "$CHO_PID" ] && kill -0 "$CHO_PID" 2>/dev/null && [ -S "$CHO_SOCK" ]; then
    CHO_ALIVE=1
fi
CHO_SKIP_PAT='choragusd (apply|refresh) lease [0-9]+ skipped'
CHO_SKIPS_PRE="$(grep -Ec "$CHO_SKIP_PAT" "$LOGS/moderamend-1.log" 2>/dev/null || true)"
CHO_SKIPS_PRE="${CHO_SKIPS_PRE:-0}"

/usr/local/bin/gm-desktop-probe --probe-choragus-denied "$CHO_SOCK" 50010 >"$LOGS/choragus-denied.log" 2>&1
CHO_DENY_RC=$?
CHO_DENY_LOGGED=0
i=0
while [ $i -lt 20 ]; do
    if grep -Fq 'uid 50010 refused on audio-gamemode' "$LOGS/choragusd.log" 2>/dev/null; then
        CHO_DENY_LOGGED=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-cho-on.log" 2>&1 || true
CHO_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    C_CHO="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-cho-on.log" 2>&1 || true
    if printf '%s' "$C_CHO" | grep -q '^game-mode active (manual) ' \
       && grep -q '"active":true' "$LOGS/stutter-cho-on.log"; then
        CHO_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

# Positive control: choragusd's audio-gamemode listener (/var/run/atrium/chora...,
# sockstat truncates the path) holds a connected peer owned by moderamend's PID
# while the lease is active.
CHO_CONN_OK=0
i=0
while [ $i -lt 30 ]; do
    sockstat -u >"$LOGS/sockstat-cho.log" 2>&1 || true
    if grep -E "^[^ ]+ +choragusd +${CHO_PID} +[0-9]+ +stream +/var/run/atrium/chora[^ ]* +-> \[${MOD_PID1} [0-9]+\]" "$LOGS/sockstat-cho.log" >/dev/null 2>&1; then
        CHO_CONN_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-cho-off.log" 2>&1 || true
CHO_OFF_OK=0
i=0
while [ $i -lt 40 ]; do
    C_CHO_OFF="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-cho-off.log" 2>&1 || true
    if [ "$C_CHO_OFF" = "game-mode inactive" ] \
       && grep -q '"active":false' "$LOGS/stutter-cho-off.log"; then
        CHO_OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done
sleep 0.3

CHO_SKIPS_POST="$(grep -Ec "$CHO_SKIP_PAT" "$LOGS/moderamend-1.log" 2>/dev/null || true)"
CHO_SKIPS_POST="${CHO_SKIPS_POST:-0}"
CHO_STILL_ALIVE=0
if [ -n "$CHO_PID" ] && kill -0 "$CHO_PID" 2>/dev/null; then
    CHO_STILL_ALIVE=1
fi
wait_single_surface_focus || true

if [ "$CHO_ALIVE" -eq 1 ] && [ "$CHO_SKIPS_PRE" -eq 0 ] && [ "$CHO_DENY_RC" -eq 0 ] \
   && [ "$CHO_DENY_LOGGED" -eq 1 ] && [ "$CHO_ON_OK" -eq 1 ] && [ "$CHO_CONN_OK" -eq 1 ] \
   && [ "$CHO_OFF_OK" -eq 1 ] && [ "$CHO_SKIPS_POST" -eq 0 ] && [ "$CHO_STILL_ALIVE" -eq 1 ]; then
    ok_step live_choragusd_audio_lease_and_peer_auth "uid 50010 denied on audio-gamemode ($(tr '\n' ' ' < "$LOGS/choragus-denied.log")); moderamend held live choragusd connection during lease; 0 choragusd skips; choragusd alive"
else
    fail_step live_choragusd_audio_lease_and_peer_auth "alive=$CHO_ALIVE skips_pre=$CHO_SKIPS_PRE deny_rc=$CHO_DENY_RC deny_log=$CHO_DENY_LOGGED on=$CHO_ON_OK conn=$CHO_CONN_OK off=$CHO_OFF_OK skips_post=$CHO_SKIPS_POST still_alive=$CHO_STILL_ALIVE probe='$(tr '\n' ' ' < "$LOGS/choragus-denied.log" 2>/dev/null)' sockstat='$(grep -E 'choragusd|atrium-mod' "$LOGS/sockstat-cho.log" 2>/dev/null | tr '\n' ';')' cho='$(tail -n 5 "$LOGS/choragusd.log" 2>/dev/null | tr '\n' ';')'"
fi

# Step 5n: Live memoryd Tier U0 exemption while active, fail-open reap after release
log_step "testing live memoryd Tier U0 exemption and fail-open after release"
wait_single_surface_focus || true
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-memd-on.log" 2>&1 || true
MEMD_ON_OK=0
i=0
while [ $i -lt 40 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-memd-on.log" 2>&1 || true
    if grep -q '"active":true' "$LOGS/stutter-memd-on.log" \
       && grep -q '"game_jail":"app-org-atrium-gm-u0"' "$LOGS/stutter-memd-on.log"; then
        MEMD_ON_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

sleep 600 </dev/null >/dev/null 2>&1 &
MEMD_TARGET_PID=$!
printf '%s 100 app-org-atrium-gm-u0 101 app-org-atrium-gm-u0\n' "$MEMD_TARGET_PID" > "$MEMD_MEMBERS"
chmod 0644 "$MEMD_MEMBERS"
MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/memoryd --trip 0 --free-floor 999999 --posture 1 \
    --registry "$MEMD_MEMBERS" >"$LOGS/memoryd.log" 2>&1 </dev/null &
MEMD_PID=$!

# Positive control: memoryd reached its thrash tolerance and chose NOT to
# shed because the only member is the exempt Tier U0 game jail.
MEMD_EXEMPT_OK=0
i=0
while [ $i -lt 50 ]; do
    if grep -Fq 'thrash but all live members are Tier U0 Game Mode exempt' "$LOGS/memoryd.log" 2>/dev/null; then
        MEMD_EXEMPT_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done
# Hold active past memoryd's status read timeout (2 s) + reconnect (0.5 s) +
# one 1 s tick: an idle-but-connected status socket must keep the exemption.
sleep 4.0
MEMD_STILL_ACTIVE=0
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-memd-hold.log" 2>&1 || true
if grep -q '"active":true' "$LOGS/stutter-memd-hold.log" \
   && grep -q '"game_jail":"app-org-atrium-gm-u0"' "$LOGS/stutter-memd-hold.log"; then
    MEMD_STILL_ACTIVE=1
fi
MEMD_TARGET_ALIVE=0
if kill -0 "$MEMD_TARGET_PID" 2>/dev/null; then
    MEMD_TARGET_ALIVE=1
fi
MEMD_NO_REAP_ACTIVE=0
if ! grep -Eq "(REAP|ESCALATE|GAME_MODE PRE-TRIM) pid=$MEMD_TARGET_PID " "$LOGS/memoryd.log" 2>/dev/null; then
    MEMD_NO_REAP_ACTIVE=1
fi

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode off >"$LOGS/ctl-memd-off.log" 2>&1 || true
MEMD_OFF_OK=0
i=0
while [ $i -lt 40 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-memd-off.log" 2>&1 || true
    if grep -q '"reachable":true' "$LOGS/stutter-memd-off.log" \
       && grep -q '"active":false' "$LOGS/stutter-memd-off.log"; then
        MEMD_OFF_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

MEMD_REAP_OK=0
MEMD_REAP_LINE=""
i=0
while [ $i -lt 60 ]; do
    MEMD_REAP_LINE="$(grep -E "^REAP pid=$MEMD_TARGET_PID tier=100 name=app-org-atrium-gm-u0 " "$LOGS/memoryd.log" 2>/dev/null | head -n 1 || true)"
    if [ -n "$MEMD_REAP_LINE" ]; then
        MEMD_REAP_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

kill -TERM "$MEMD_PID" 2>/dev/null || true
kill -TERM "$MEMD_TARGET_PID" 2>/dev/null || true
wait "$MEMD_PID" 2>/dev/null || true
wait "$MEMD_TARGET_PID" 2>/dev/null || true
MEMD_REAPED_CLEAN=0
if ! kill -0 "$MEMD_PID" 2>/dev/null && ! kill -0 "$MEMD_TARGET_PID" 2>/dev/null; then
    MEMD_REAPED_CLEAN=1
fi
MEMD_PID=""
MEMD_TARGET_PID=""
wait_single_surface_focus || true

if [ "$MEMD_ON_OK" -eq 1 ] && [ "$MEMD_EXEMPT_OK" -eq 1 ] && [ "$MEMD_STILL_ACTIVE" -eq 1 ] && [ "$MEMD_TARGET_ALIVE" -eq 1 ] \
   && [ "$MEMD_NO_REAP_ACTIVE" -eq 1 ] && [ "$MEMD_OFF_OK" -eq 1 ] && [ "$MEMD_REAP_OK" -eq 1 ] \
   && [ "$MEMD_REAPED_CLEAN" -eq 1 ]; then
    ok_step live_memoryd_u0_exemption_and_fail_open_on_release "active: Tier U0 gm-u0 member exempt under forced thrash (no REAP); released: $MEMD_REAP_LINE"
else
    fail_step live_memoryd_u0_exemption_and_fail_open_on_release "on=$MEMD_ON_OK exempt=$MEMD_EXEMPT_OK still_active_after_hold=$MEMD_STILL_ACTIVE alive=$MEMD_TARGET_ALIVE no_reap_active=$MEMD_NO_REAP_ACTIVE off=$MEMD_OFF_OK reap=$MEMD_REAP_OK clean=$MEMD_REAPED_CLEAN tail='$(tail -n 8 "$LOGS/memoryd.log" 2>/dev/null | tr '\n' ';')'"
fi

# Step 5j: Live Ostiarius seat lock revokes active lease and refuses subsequent acquire
log_step "testing live seat lock (session-locked=alice) fail-closed revocation and acquire refusal"
wait_single_surface_focus || true
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-lock-on.log" 2>&1 || true
LOCK_PRE_OK=0
i=0
while [ $i -lt 40 ]; do
    C_LP="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-lock-pre.log" 2>&1 || true
    if printf '%s' "$C_LP" | grep -q '^game-mode active (manual) ' \
       && grep -q '"reachable":true' "$LOGS/stutter-lock-pre.log" \
       && grep -q '"active":true' "$LOGS/stutter-lock-pre.log"; then
        LOCK_PRE_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

printf 'alice\n' > "${LOCK_FILE}.tmp"
chmod 0644 "${LOCK_FILE}.tmp"
mv -f "${LOCK_FILE}.tmp" "$LOCK_FILE"

LOCK_REV_OK=0
LOCK_REV_CTL=""
i=0
while [ $i -lt 40 ]; do
    LOCK_REV_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-lock-rev.log" 2>&1 || true
    if [ "$LOCK_REV_CTL" = "game-mode inactive" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-lock-rev.log" \
       && grep -q '"active":false' "$LOGS/stutter-lock-rev.log"; then
        LOCK_REV_OK=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-lock-denied.log" 2>&1 || true
sleep 0.4
LOCK_DENY_CTL="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-lock-deny.log" 2>&1 || true
LOCK_DENY_OK=0
if [ "$LOCK_DENY_CTL" = "game-mode inactive" ] \
   && grep -q '"reachable":true' "$LOGS/stutter-lock-deny.log" \
   && grep -q '"active":false' "$LOGS/stutter-lock-deny.log"; then
    LOCK_DENY_OK=1
fi

: > "${LOCK_FILE}.tmp"
chmod 0644 "${LOCK_FILE}.tmp"
mv -f "${LOCK_FILE}.tmp" "$LOCK_FILE"
wait_single_surface_focus || true

if [ "$LOCK_PRE_OK" -eq 1 ] && [ "$LOCK_REV_OK" -eq 1 ] && [ "$LOCK_DENY_OK" -eq 1 ]; then
    ok_step live_seat_lock_revokes_and_refuses_acquire "session-locked='alice' revoked active lease ('$LOCK_REV_CTL') and blocked game-mode on ('$LOCK_DENY_CTL', stutter active=false)"
else
    fail_step live_seat_lock_revokes_and_refuses_acquire "pre=$LOCK_PRE_OK rev=$LOCK_REV_OK('$LOCK_REV_CTL') deny=$LOCK_DENY_OK('$LOCK_DENY_CTL')"
fi

# Step 6: Re-enable via `forum-ctl game-mode on`, `kill -9` real forum-wm ->
# moderamend-wm.sock EOF immediately revokes lease (< 500 ms)
log_step "re-enabling Game Mode and testing SIGKILL forum-wm EOF revocation (< 500 ms)"
FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-on-2.log" 2>&1 || true
i=0
while [ $i -lt 40 ]; do
    if /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json 2>/dev/null | grep -q '"active":true'; then
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

kill -9 "$FWM_PID1" 2>/dev/null || true
wait "$FWM_PID1" 2>/dev/null || true
/usr/local/bin/gm-desktop-probe --wait-inactive-ms "$ST_SOCK" 500 >"$LOGS/eof-wait.log" 2>&1
EOF_RC=$?
if [ "$EOF_RC" -eq 0 ]; then
    ok_step sigkill_forum_wm_eof_revokes_moderamend_fast "kill -9 forum-wm ($FWM_PID1) triggered immediate moderamend-wm.sock EOF revocation ($(cat "$LOGS/eof-wait.log"))"
else
    fail_step sigkill_forum_wm_eof_revokes_moderamend_fast "rc=$EOF_RC $(cat "$LOGS/eof-wait.log" 2>/dev/null)"
fi

# Step 7: Restart real forum-wm, re-enable via `forum-ctl game-mode on`,
# `kill -9` real atrium-moderamend -> wait <= 4 s -> Wave 15 Track 1 fail-closed fix live:
# forum-wm flips to `game-mode inactive` AND atrium-stutter reports `reachable=false, active=false`
log_step "restarting forum-wm, re-enabling Game Mode, and testing SIGKILL atrium-moderamend fail-closed (<= 4 s)"
start_forum_wm "$LOGS/forum-wm-2.log" || true
FWM_PID2="${FWM_PID:-}"

RE_FOC=0
i=0
while [ $i -lt 80 ]; do
    if FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q '^\*'; then
        RE_FOC=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode on >"$LOGS/ctl-on-3.log" 2>&1 || true
RE_ACTIVE=0
i=0
while [ $i -lt 40 ]; do
    C3="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    S3="$(/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json 2>&1 || true)"
    if printf '%s' "$C3" | grep -q '^game-mode active (manual) ' \
       && printf '%s' "$S3" | grep -q '"reachable":true' \
       && printf '%s' "$S3" | grep -q '"active":true'; then
        RE_ACTIVE=1
        break
    fi
    sleep 0.05
    i=$((i + 1))
done

kill -9 "$MOD_PID1" 2>/dev/null || true
wait "$MOD_PID1" 2>/dev/null || true

FC_OK=0
CTL_FC=""
i=0
while [ $i -lt 40 ]; do
    CTL_FC="$(FORUM_CTL_SOCKET="$CTL_SOCK" /usr/local/bin/forum-ctl game-mode status 2>&1 || true)"
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-after-mod-sigkill.log" 2>&1 || true
    if [ "$CTL_FC" = "game-mode inactive" ] \
       && grep -q '"reachable":false' "$LOGS/stutter-after-mod-sigkill.log" \
       && grep -q '"active":false' "$LOGS/stutter-after-mod-sigkill.log"; then
        FC_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ "$RE_FOC" -eq 1 ] && [ "$RE_ACTIVE" -eq 1 ] && [ "$FC_OK" -eq 1 ] \
   && [ "$FWM_PID2" != "$FWM_PID1" ]; then
    ok_step sigkill_moderamend_forum_wm_fails_closed "restarted forum-wm ($FWM_PID2 != $FWM_PID1) re-enabled Game Mode, and after kill -9 moderamend ($MOD_PID1) failed closed <= 4 s (forum-ctl='$CTL_FC', stutter reachable=false active=false)"
else
    fail_step sigkill_moderamend_forum_wm_fails_closed "re_foc=$RE_FOC re_active=$RE_ACTIVE fc_ok=$FC_OK ctl='$CTL_FC' stutter=$(cat "$LOGS/stutter-after-mod-sigkill.log" 2>/dev/null) wm2=$(tail -n 10 "$LOGS/forum-wm-2.log" 2>/dev/null)"
fi

# Step 8: Zero kernel panics / KASSERTs in dmesg
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics "zero kernel panics, fatal traps, or KASSERTs in dmesg"
else
    fail_step zero_kernel_panics "kernel panic/KASSERT detected in dmesg"
fi

# Step 9: Zero daemon panics across all 5 daemons/tools + helper logs
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across frescod, forum-wm, forum-ctl, atrium-moderamend, atrium-stutter, jaild, portcullisd, praecod, memfed, choragusd, memoryd, lyra stub, and probe logs"
else
    fail_step zero_daemon_panics "panic detected in guest logs"
fi

# Step 10: Clean guest teardown
cleanup_guest
trap - EXIT
LEFT_PROCS="$(pgrep -x 'frescod|forum-wm|atrium-moderamend|portcullisd|atrium-jaild|praecod|memfed|choragusd|memoryd|gm-e2e-probe|gm-desktop-probe|gm-praeco-probe' 2>/dev/null || true)"
LEFT_JAILS="$(jls name 2>/dev/null | grep -E '^(app-org-atrium-gm-u0|app-org-atrium-gm-u2|app-org-atrium-forum-wm)$' || true)"
if [ -z "$LEFT_PROCS" ] && [ -z "$LEFT_JAILS" ]; then
    ok_step guest_teardown_clean "frescod, forum-wm, moderamend, portcullisd, jaild, praecod, memfed, choragusd, memoryd, lyra stub, client probes, and test jails torn down cleanly"
else
    fail_step guest_teardown_clean "leftover procs=[$LEFT_PROCS] jails=[$LEFT_JAILS]"
fi
'''

class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return bytes(self.buf[start_pos:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout ({timeout_s}s) waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-desktop-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            os.chmod(dst, 0o755)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_FILES:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            os.chmod(dst, 0o644)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-desktop-e2e.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-desktop-e2e.sh")

sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

with open(EVIDENCE_RAW, "wb") as f:
    f.truncate(16 * 1024 * 1024)

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
guest_rows = []
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    cmd = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "4G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/gm-desktop && install -d -m 0755 /opt/gm-desktop", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-desktop; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "timeout 330 sh /opt/gm-desktop/run-desktop-e2e.sh; echo GATE_RC=$?", "GATE", 360)
        send_cmd(proc, reader, "tar -cf /dev/vtbd2 -C /opt/gm-desktop logs results.tsv; echo ev_rc=$?", "EV", 60)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    try:
        with tarfile.open(EVIDENCE_RAW, "r:") as tf:
            tf.extractall(EVIDENCE_DIR)
        res_tsv = os.path.join(EVIDENCE_DIR, "results.tsv")
        if os.path.exists(res_tsv):
            with open(res_tsv) as rf:
                for line in rf:
                    parts = line.rstrip("\n").split("\t", 3)
                    if len(parts) == 4 and parts[0] == "CHECK":
                        guest_rows.append((parts[1], int(parts[2]), parts[3]))
    except Exception as e:
        guest_rows.append(("evidence_extract", 1, str(e)))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    for p_rm in (STAGE_TAR,):
        if os.path.exists(p_rm):
            os.unlink(p_rm)
    subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        check=False,
    )
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if not any(os.path.exists(p) for p in (RUN_RAW, STAGE_TAR, EVIDENCE_RAW)) else 1
with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"poweroff\t{poweroff_rc}\tPSCI SYSTEM_OFF clean poweroff\n")
    rf.write(f"cleanup\t{cleanup_ok}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
