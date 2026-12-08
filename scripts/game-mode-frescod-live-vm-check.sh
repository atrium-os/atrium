#!/bin/sh
# game-mode-frescod-live-vm-check.sh: Wave 14 Track 2 live REAL frescod VM gate
# on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/game-mode.md §§2.3, 7, 9.1, 10, 11, 13).
#
# Runs REAL cross-built FreeBSD 16 binaries inside the guest:
#   - /usr/local/bin/atrium-frescod in headless compute mode with
#     ATRIUM_LISTEN_FDS=1 / ATRIUM_LISTEN_PATHS=/var/run/atrium/fresco-gamemode/fresco-gamemode.sock
#     (fd 3 inherited pre-bound listener), FRESCOD_PEER_MODERAMEN_UID=65059, and
#     FRESCOD_FRAME_STATS_JSON=/var/run/atrium/fresco-stats/stutter.json
#   - atrium-moderamend running unprivileged as _moderamen (uid/gid 65059)
#   - atrium-jaild (--dry-run) + portcullisd + gm-rctl-dn-probe
#   - atrium-stutter (--frame-stats ... --status-sock ... --json)
#
# Verifies:
#   1. Real /usr/local/bin/atrium-frescod adopts pre-bound fresco-gamemode.sock via
#      ATRIUM_LISTEN_FDS/ATRIUM_LISTEN_PATHS (SO_ACCEPTCONN) keeping the exact inode.
#   2. getpeereid fail-closed rejection: unauthorized uid (50010, 50001) gets Denied.
#   3. Real atrium-moderamend acquires Game Mode lease via moderamend-wm.sock,
#      invokes KeepScreenOn + SetGpuPriority + EvictBackgroundVram on real
#      atrium-frescod cleanly, and atrium-stutter reports reachable=true active=true.
#   4. Real headless frame/damage tick writes /var/run/atrium/fresco-stats/stutter.json
#      and atrium-stutter --frame-stats ... --status-sock ... --json emits valid JSON.
#   5. kill -9 atrium-moderamend: real frescod observes EOF, stays alive/healthy with
#      zero panic, releases KeepScreenOn/GpuPriority, responds to direct probes, and
#      accepts a restarted atrium-moderamend cleanly.
#   6. Zero panics, clean PSCI SYSTEM_OFF poweroff, zero leftover VM disks.
#
# Usage:
#   sh scripts/game-mode-frescod-live-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,32p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-frescod-live-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

gate_begin game-mode-frescod-live-vm-check 12

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend ($TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$TARGET" --bin frescod) \
        || gate_abort "cross-build failed for frescod ($TARGET)"
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild --bin atrium-jaild --example gm_rctl_dn_probe -p portcullisd --bin portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

# Build ephemeral FreeBSD arm64 probe helper in /tmp (prebind+exec on fd 3,
# getpeereid denial check, direct gamemode socket probe, and input injection)
# without modifying any crate outside our owned path.
TMP_HELPER_DIR="$(mktemp -d /tmp/gm-frescod-helper.XXXXXX)"
cleanup_tmp_helper() {
    [ -n "${TMP_HELPER_DIR:-}" ] && rm -rf "$TMP_HELPER_DIR"
}
trap cleanup_tmp_helper EXIT

mkdir -p "$TMP_HELPER_DIR/src"
cat > "$TMP_HELPER_DIR/Cargo.toml" <<'EOF'
[package]
name = "gm-frescod-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
EOF
cp "$ROOT/atrium-inspect/Cargo.lock" "$TMP_HELPER_DIR/Cargo.lock"

cat > "$TMP_HELPER_DIR/src/main.rs" <<'EOF'
use std::env;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{exit, Command};
use std::time::{Duration, Instant};

const MAX_FRAME_BYTES: usize = 16 * 1024;

fn write_frame(stream: &mut UnixStream, json: &[u8]) -> io::Result<()> {
    let len = u32::try_from(json.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(json)?;
    stream.flush()
}

fn read_frame(stream: &mut UnixStream) -> io::Result<Option<String>> {
    let mut hdr = [0u8; 4];
    match stream.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "non-utf8 reply"))
}

fn drop_privs(uid: u32) -> io::Result<()> {
    // SAFETY: `setgid` and `setuid` drop this short-lived probe process to an
    // explicit test UID/GID using plain integers with no pointers.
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

fn cmd_prebind_exec(
    sock_path: &str,
    ready_path: &str,
    go_path: &str,
    target_bin: &str,
    target_args: &[String],
) -> i32 {
    if let Some(parent) = Path::new(sock_path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("gm-frescod-probe: bind {sock_path}: {e}");
            return 1;
        }
    };
    if let Err(e) = fs::set_permissions(sock_path, PermissionsExt::from_mode(0o666)) {
        eprintln!("gm-frescod-probe: chmod 0666 {sock_path}: {e}");
        return 1;
    }
    let ino = match fs::symlink_metadata(sock_path) {
        Ok(m) => m.ino(),
        Err(e) => {
            eprintln!("gm-frescod-probe: stat {sock_path}: {e}");
            return 1;
        }
    };
    let tmp_ready = format!("{ready_path}.tmp");
    let pid = std::process::id();
    if let Err(e) = fs::write(&tmp_ready, format!("{pid}\t{ino}\n").as_bytes()) {
        eprintln!("gm-frescod-probe: write {tmp_ready}: {e}");
        return 1;
    }
    if let Err(e) = fs::rename(&tmp_ready, ready_path) {
        eprintln!("gm-frescod-probe: rename {ready_path}: {e}");
        return 1;
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    while !Path::new(go_path).exists() {
        if Instant::now() >= deadline {
            eprintln!("gm-frescod-probe: timed out waiting for {go_path}");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let raw = listener.as_raw_fd();
    if raw != 3 {
        // SAFETY: `raw` is a live listening Unix socket fd owned by `listener`;
        // duplicating onto fd 3 prepares `ATRIUM_LISTEN_FDS=1` inheritance across `exec`.
        let rc = unsafe { libc::dup2(raw, 3) };
        if rc != 3 {
            eprintln!("gm-frescod-probe: dup2({raw}, 3) failed: {}", io::Error::last_os_error());
            return 1;
        }
    }
    // SAFETY: fd 3 is open (either originally or from `dup2` above); clearing
    // `FD_CLOEXEC` ensures fd 3 remains open across `exec`.
    let flags = unsafe { libc::fcntl(3, libc::F_GETFD) };
    if flags < 0 {
        eprintln!("gm-frescod-probe: F_GETFD(3) failed: {}", io::Error::last_os_error());
        return 1;
    }
    // SAFETY: fd 3 is valid and `flags & !FD_CLOEXEC` clears only close-on-exec.
    if unsafe { libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } != 0 {
        eprintln!("gm-frescod-probe: F_SETFD(3) failed: {}", io::Error::last_os_error());
        return 1;
    }
    if raw != 3 {
        // Only drop `listener` once fd 3 holds its own duplicated descriptor.
        drop(listener);
    } else {
        std::mem::forget(listener);
    }

    let mut cmd = Command::new(target_bin);
    cmd.args(target_args);
    cmd.env("ATRIUM_LISTEN_FDS", "1");
    cmd.env("ATRIUM_LISTEN_PATHS", sock_path);
    let err = cmd.exec();
    eprintln!("gm-frescod-probe: exec {target_bin}: {err}");
    1
}

fn cmd_check_denied(sock_path: &str, uid: u32) -> i32 {
    if let Err(e) = drop_privs(uid) {
        eprintln!("check-denied uid={uid}: {e}");
        return 1;
    }
    let mut stream = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            println!("uid={uid} connect_err={e}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = write_frame(&mut stream, br#"{"op":"query_activity"}"#);
    match read_frame(&mut stream) {
        Ok(Some(rep)) => {
            println!("uid={uid} reply={rep}");
            if rep.contains("\"denied\"") && rep.contains("unauthorized peer uid") {
                0
            } else {
                1
            }
        }
        Ok(None) => {
            println!("uid={uid} reply=EOF");
            0
        }
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
            println!("uid={uid} reply={e}");
            0
        }
        Err(e) => {
            eprintln!("uid={uid} read_err={e}");
            1
        }
    }
}

fn cmd_probe_gamemode(sock_path: &str, uid: u32) -> i32 {
    if let Err(e) = drop_privs(uid) {
        eprintln!("probe-gamemode uid={uid}: {e}");
        return 1;
    }
    let mut stream = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("probe-gamemode connect {sock_path}: {e}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let checks: [(&[u8], &str); 3] = [
        (br#"{"op":"query_activity"}"#, "\"activity\""),
        (br#"{"op":"keep_screen_on","lease_id":999,"ttl_ms":2000}"#, "\"lease_ok\""),
        (br#"{"op":"release_keep_screen_on","lease_id":999}"#, "\"released\""),
    ];
    for (req, want) in checks {
        if let Err(e) = write_frame(&mut stream, req) {
            eprintln!("probe-gamemode write {}: {e}", String::from_utf8_lossy(req));
            return 1;
        }
        match read_frame(&mut stream) {
            Ok(Some(rep)) => {
                println!("probe reply={rep}");
                if !rep.contains(want) {
                    eprintln!("probe-gamemode expected {want} in {rep}");
                    return 1;
                }
            }
            Ok(None) => {
                eprintln!("probe-gamemode unexpected EOF waiting for {want}");
                return 1;
            }
            Err(e) => {
                eprintln!("probe-gamemode read error waiting for {want}: {e}");
                return 1;
            }
        }
    }
    0
}

fn cmd_inject_line(sock_path: &str, line: &str) -> i32 {
    let mut stream = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("inject-line connect {sock_path}: {e}");
            return 1;
        }
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    if let Err(e) = stream.write_all(&payload) {
        eprintln!("inject-line write {sock_path}: {e}");
        return 1;
    }
    let _ = stream.flush();
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match args.get(1).map(String::as_str) {
        Some("--prebind-exec") if args.len() >= 7 && args.get(5).map(String::as_str) == Some("--") => {
            cmd_prebind_exec(&args[2], &args[3], &args[4], &args[6], &args[7..])
        }
        Some("--check-denied") if args.len() == 4 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            cmd_check_denied(&args[2], uid)
        }
        Some("--probe-gamemode") if args.len() == 4 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            cmd_probe_gamemode(&args[2], uid)
        }
        Some("--inject-line") if args.len() == 4 => cmd_inject_line(&args[2], &args[3]),
        _ => {
            eprintln!("usage: gm-frescod-probe <--prebind-exec|--check-denied|--probe-gamemode|--inject-line>");
            2
        }
    };
    exit(code);
}
EOF

(cd "$ROOT" && cargo build --manifest-path "$TMP_HELPER_DIR/Cargo.toml" --offline --release --target "$TARGET") \
    || gate_abort "cross-build failed for ephemeral gm-frescod-probe ($TARGET)"

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
FRESCOD_BIN="$ROOT/frescod/target/$TARGET/release/frescod"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
RCTL_PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
HELPER_BIN="$TMP_HELPER_DIR/target/$TARGET/release/gm-frescod-probe"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$FRESCOD_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" \
    "$PORTCULLISD_BIN" "$HELPER_BIN" \
    "$ROOT/etc/jaild.policy.toml" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/frescod/etc/services.d/40-atrium-frescod.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, FreeBSD release bins: frescod, moderamend, atrium-stutter, jaild, portcullisd, probes)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$FRESCOD_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" \
    "$PORTCULLISD_BIN" "$HELPER_BIN" <<'PY'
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
    MODERAMEND_BIN, FRESCOD_BIN, STUTTER_BIN, JAILD_BIN, RCTL_PROBE_BIN,
    PORTCULLISD_BIN, HELPER_BIN,
) = sys.argv[1:17]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-frescod-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-frescod-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-frescod-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-frescod-live-serial.log")

STAGE_BINS = [
    ("atrium-frescod", FRESCOD_BIN),
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", RCTL_PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("gm-frescod-probe", HELPER_BIN),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
    ("40-atrium-frescod.toml", os.path.join(ROOT, "frescod/etc/services.d/40-atrium-frescod.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-frescod
LOGS=$W/logs
FR=/tmp/fresco-headless
mkdir -p "$LOGS" "$FR" /tmp/frescod-kernels /usr/local/bin /etc/atrium/services.d \
    /var/run/atrium /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats \
    /var/run/atrium/memfed /var/db/atrium/alice \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/fresco /atrium/sockets/fresco-wm /atrium/sockets/fresco-activation \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" "$FR" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets \
    /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats /var/run/atrium/memfed \
    /atrium/sockets/fresco /atrium/sockets/fresco-wm /atrium/sockets/fresco-activation \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 1777 "$LOGS" /tmp/frescod-kernels
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

JAILD_PID=""
PORT_PID=""
MOD_PID=""
MOD_WRAP_PID=""
FRESCOD_PID=""
LEASE_PID=""

log_step() {
    printf '[frescod-live] %s\n' "$1"
}

cleanup_guest() {
    for p in "$LEASE_PID" "$MOD_PID" "$MOD_WRAP_PID" "$FRESCOD_PID" "$PORT_PID" "$JAILD_PID"; do
        [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true
    done
    if [ -f "$LOGS/frescod.pid" ]; then
        fp="$(cat "$LOGS/frescod.pid" 2>/dev/null || true)"
        [ -n "$fp" ] && kill -9 "$fp" 2>/dev/null || true
    fi
    pkill -9 -x atrium-moderamend 2>/dev/null || true
    pkill -9 -x atrium-frescod 2>/dev/null || true
    pkill -9 -x portcullisd 2>/dev/null || true
    pkill -9 -x atrium-jaild 2>/dev/null || true
    wait 2>/dev/null || true
    jail -r app-org-atrium-game 2>/dev/null || true
    jail -r app-org-atrium-forum-wm 2>/dev/null || true
}
trap cleanup_guest EXIT

for b in atrium-frescod atrium-moderamend atrium-stutter atrium-jaild gm-rctl-dn-probe portcullisd gm-frescod-probe; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/atrium-gm-sleeper
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/40-atrium-frescod.toml" /etc/atrium/services.d/40-atrium-frescod.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
pw groupshow _frescod >/dev/null 2>&1 || pw groupadd _frescod -g 65010
pw usershow _frescod >/dev/null 2>&1 || pw useradd _frescod -u 65010 -g 65010 -d /nonexistent -s /usr/sbin/nologin

chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK_FILE="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
FRE_GM_SOCK="/var/run/atrium/fresco-gamemode/fresco-gamemode.sock"
STATS_JSON="/var/run/atrium/fresco-stats/stutter.json"
FRE_SOCK="/atrium/sockets/fresco/fresco.sock"
FRE_WM_SOCK="/atrium/sockets/fresco-wm/fresco-wm.sock"
FRE_ACT_SOCK="/atrium/sockets/fresco-activation/fresco-activation.sock"
FRE_INJ_SOCK="$FR/inject.sock"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.game
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
: > "$LOCK_FILE"
chmod 0644 "$SEAT" "$LOCK_FILE"
cat > /var/db/atrium/alice/game-mode.toml <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false
EOF
chmod 0644 /var/db/atrium/alice/game-mode.toml

jail -r app-org-atrium-game 2>/dev/null || true
jail -r app-org-atrium-forum-wm 2>/dev/null || true
jail -c name=app-org-atrium-forum-wm path=/ persist
jail -c name=app-org-atrium-game path=/ persist
WM_JID="$(jls -j app-org-atrium-forum-wm jid)"
GAME_JID="$(jls -j app-org-atrium-game jid)"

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
name = "app-org-atrium-game"
jid = $GAME_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096
EOF

rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" \
    "$FRE_GM_SOCK" "$STATS_JSON" "$FRE_SOCK" "$FRE_WM_SOCK" "$FRE_ACT_SOCK" "$FRE_INJ_SOCK" \
    "$FR/screen.png" "$LOGS/prebind.ready" "$LOGS/prebind.go" "$LOGS/frescod.pid"

wait_sock() {
    sp="$1"
    j=0
    while [ $j -lt 120 ] && [ ! -S "$sp" ]; do
        sleep 0.05
        j=$((j + 1))
    done
    [ -S "$sp" ]
}

log_step "starting atrium-jaild + portcullisd"
/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 </dev/null &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 </dev/null &
PORT_PID=$!
wait_sock "$JAILD_SOCK"
wait_sock "$PORT_SOCK"
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

# Step 1 & 2: Pre-bind fresco-gamemode.sock, record inode BEFORE exec, inherit fd 3 into real /usr/local/bin/atrium-frescod
log_step "pre-binding fresco-gamemode.sock and launching real atrium-frescod"
daemon -f -o "$LOGS/frescod.log" -p "$LOGS/frescod.pid" env \
    FRESCOD_HEADLESS_OUTPUTS=1280x720 \
    FRESCOD_HEADLESS_PNG="$FR/screen" \
    FRESCOD_RENDERER=compute \
    FRESCO_COMPUTE_CACHE=/tmp/frescod-kernels \
    FRESCOD_APP_REGISTRY="$REG" \
    FRESCOD_SEAT="$SEAT" \
    FRESCOD_SOCK="$FRE_SOCK" \
    FRESCOD_WM_SOCK="$FRE_WM_SOCK" \
    FRESCOD_INPUT_SOCK="$FRE_INJ_SOCK" \
    FRESCOD_ACTIVATION_SOCK="$FRE_ACT_SOCK" \
    FRESCOD_GAMEMODE_SOCK="$FRE_GM_SOCK" \
    FRESCOD_PEER_MODERAMEN_UID=65059 \
    FRESCOD_FRAME_STATS_JSON="$STATS_JSON" \
    /usr/local/bin/gm-frescod-probe --prebind-exec "$FRE_GM_SOCK" "$LOGS/prebind.ready" "$LOGS/prebind.go" \
    -- /usr/local/bin/atrium-frescod </dev/null

i=0
while [ $i -lt 100 ] && [ ! -f "$LOGS/prebind.ready" ]; do
    sleep 0.05
    i=$((i + 1))
done
INO_BEFORE="$(stat -f '%i' "$FRE_GM_SOCK" 2>/dev/null || echo "")"
log_step "prebind ready (ino_before=$INO_BEFORE); signalling exec"
touch "$LOGS/prebind.go"

i=0
while [ $i -lt 400 ]; do
    if [ -S "$FRE_SOCK" ] && [ -S "$FRE_INJ_SOCK" ] && [ -s "$FR/screen.png" ] \
       && grep -q "game-mode socket on $FRE_GM_SOCK (inherited)" "$LOGS/frescod.log" 2>/dev/null; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

FRESCOD_PID="$(cat "$LOGS/frescod.pid" 2>/dev/null || echo "")"
INO_AFTER="$(stat -f '%i' "$FRE_GM_SOCK" 2>/dev/null || echo "")"
log_step "frescod check pid=$FRESCOD_PID ino_after=$INO_AFTER"
if [ -n "$FRESCOD_PID" ] && kill -0 "$FRESCOD_PID" 2>/dev/null \
   && [ -n "$INO_BEFORE" ] && [ "$INO_BEFORE" = "$INO_AFTER" ] \
   && grep -q "game-mode socket on $FRE_GM_SOCK (inherited)" "$LOGS/frescod.log" 2>/dev/null \
   && [ -s "$FR/screen.png" ]; then
    ok_step prebound_gamemode_sock_and_frescod_started "real atrium-frescod pid=$FRESCOD_PID running headless; fresco-gamemode.sock inherited fd 3 keeping exact inode=$INO_AFTER"
else
    fail_step prebound_gamemode_sock_and_frescod_started "pid=$FRESCOD_PID ino_before=$INO_BEFORE ino_after=$INO_AFTER png=$(ls -l "$FR/screen.png" 2>/dev/null || echo missing) (see frescod.log)"
fi

# Step 3: getpeereid fail-closed rejection on unauthorized UIDs (50010, 50001)
log_step "testing getpeereid unauthorized rejection"
/usr/local/bin/gm-frescod-probe --check-denied "$FRE_GM_SOCK" 50010 >"$LOGS/check-denied-50010.log" 2>&1
RC_D1=$?
/usr/local/bin/gm-frescod-probe --check-denied "$FRE_GM_SOCK" 50001 >"$LOGS/check-denied-50001.log" 2>&1
RC_D2=$?
if [ "$RC_D1" -eq 0 ] && [ "$RC_D2" -eq 0 ] \
   && grep -q 'unauthorized peer uid' "$LOGS/check-denied-50010.log" \
   && grep -q 'unauthorized peer uid' "$LOGS/check-denied-50001.log"; then
    ok_step frescod_getpeereid_rejects_unauthorized_uid "real atrium-frescod rejected uid 50010 & uid 50001 via getpeereid (unauthorized peer uid)"
else
    fail_step frescod_getpeereid_rejects_unauthorized_uid "rc=($RC_D1,$RC_D2) d1=$(cat "$LOGS/check-denied-50010.log" 2>/dev/null) d2=$(cat "$LOGS/check-denied-50001.log" 2>/dev/null)"
fi

# Step 4: Start unprivileged atrium-moderamend (uid=65059), acquire Game Mode lease ->
# real frescod handles KeepScreenOn + SetGpuPriority + EvictBackgroundVram cleanly
start_moderamend() {
    logf="$1"
    rm -f "$WM_SOCK" "$ST_SOCK"
    su -m _moderamen -c "env \
        MODERAMEN_WM_SOCKET=$WM_SOCK \
        MODERAMEN_STATUS_SOCKET=$ST_SOCK \
        MODERAMEN_APP_REGISTRY=$REG \
        MODERAMEN_SEAT=$SEAT \
        MODERAMEN_PORTCULLIS_SOCK=$PORT_SOCK \
        MODERAMEN_MEMFED_SOCK=$W/missing-memfed.sock \
        MODERAMEN_PRAECO_SOCK=$W/missing-praeco.sock \
        MODERAMEN_CHORAGUS_SOCK=$W/missing-choragus.sock \
        MODERAMEN_FRESCOD_SOCK=$FRE_GM_SOCK \
        MODERAMEN_LAMINAR_CTL=$W/missing-laminar \
        /usr/local/bin/atrium-moderamend" >"$logf" 2>&1 </dev/null &
    MOD_WRAP_PID=$!
    wait_sock "$WM_SOCK" && wait_sock "$ST_SOCK"
    chmod 0666 "$WM_SOCK" "$ST_SOCK" 2>/dev/null || true
    k=0
    MOD_PID=""
    while [ $k -lt 60 ]; do
        MOD_PID="$(pgrep -u _moderamen -n atrium-moderamend 2>/dev/null || echo "")"
        if [ -n "$MOD_PID" ] && /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json 2>/dev/null | grep -q '"reachable":true'; then
            break
        fi
        sleep 0.05
        k=$((k + 1))
    done
    [ -n "$MOD_PID" ]
}

log_step "starting atrium-moderamend (uid 65059) and acquiring lease 1"
start_moderamend "$LOGS/moderamend-1.log"
MOD_PID1="$MOD_PID"
MOD_WRAP_PID1="$MOD_WRAP_PID"
chmod 0666 "$WM_SOCK" "$ST_SOCK" 2>/dev/null || true

rm -f "$LOGS/lease1.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 1 "$LOGS/lease1.ready" >"$LOGS/lease1.log" 2>&1 </dev/null &
LEASE_PID=$!

ACT_OK=0
i=0
while [ $i -lt 80 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-active1.log" 2>&1 || true
    sockstat -u >"$LOGS/sockstat-active1.log" 2>&1 || true
    if [ -f "$LOGS/lease1.ready" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-active1.log" \
       && grep -q '"active":true' "$LOGS/stutter-active1.log" \
       && grep -qF -e "-> [${MOD_PID1} " "$LOGS/sockstat-active1.log" \
       && ! grep -q "frescod apply .* skipped" "$LOGS/moderamend-1.log"; then
        ACT_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ "$ACT_OK" -eq 1 ]; then
    ok_step moderamend_started_and_gamemode_lease_active "atrium-moderamend pid=$MOD_PID1 (uid=65059) acquired lease 1, connected to real atrium-frescod on fresco-gamemode.sock, stutter reachable=true active=true"
else
    fail_step moderamend_started_and_gamemode_lease_active "ready=$(cat "$LOGS/lease1.ready" 2>/dev/null || echo no) stutter=$(cat "$LOGS/stutter-active1.log" 2>/dev/null) mod=$(tail -n 10 "$LOGS/moderamend-1.log" 2>/dev/null)"
fi

# Step 5: Drive real headless frame/damage tick -> verify stutter.json is written by real frescod
# and atrium-stutter --frame-stats ... --status-sock ... --json outputs valid combined JSON.
log_step "driving headless frame/damage tick for stutter.json"
sleep 1.2
/usr/local/bin/gm-frescod-probe --inject-line "$FRE_INJ_SOCK" "MOVE 120 120" >"$LOGS/inject1.log" 2>&1 || true
/usr/local/bin/gm-frescod-probe --inject-line "$FRE_INJ_SOCK" "MOVE 240 240" >>"$LOGS/inject1.log" 2>&1 || true

STATS_OK=0
i=0
while [ $i -lt 50 ]; do
    if [ -s "$STATS_JSON" ]; then
        /usr/local/bin/atrium-stutter --frame-stats "$STATS_JSON" --status-sock "$ST_SOCK" --json >"$LOGS/stutter-combined.log" 2>&1
        ST_COMB_RC=$?
        if [ "$ST_COMB_RC" -eq 0 ] \
           && grep -q '"frame_stats":{' "$LOGS/stutter-combined.log" \
           && grep -q '"game_mode_status":{"reachable":true,"active":true' "$LOGS/stutter-combined.log" \
           && ! grep -q '"total_vblanks":0,' "$LOGS/stutter-combined.log"; then
            STATS_OK=1
            break
        fi
    fi
    sleep 0.15
    i=$((i + 1))
done

if [ "$STATS_OK" -eq 1 ]; then
    cp "$STATS_JSON" "$LOGS/stutter-snapshot.json" 2>/dev/null || true
    ok_step headless_frame_stats_json_and_stutter_combined "real atrium-frescod exported $STATS_JSON; atrium-stutter --frame-stats --status-sock --json exited 0 w/ active=true"
else
    cp "$STATS_JSON" "$LOGS/stutter-snapshot.json" 2>/dev/null || true
    fail_step headless_frame_stats_json_and_stutter_combined "stats_json=$(cat "$STATS_JSON" 2>/dev/null || echo missing) combined=$(cat "$LOGS/stutter-combined.log" 2>/dev/null)"
fi

# Step 6: kill -9 atrium-moderamend -> verify real frescod observes EOF, stays alive/healthy
# (same PID, zero panic), status socket fails open, and direct KeepScreenOn/QueryActivity
# probe succeeds (proving EOF cleared prior leases without hanging or locking state).
log_step "sending SIGKILL to atrium-moderamend pid=$MOD_PID1 (wrap=$MOD_WRAP_PID1)"
[ -n "$MOD_PID1" ] && kill -9 "$MOD_PID1" 2>/dev/null || true
[ -n "$MOD_WRAP_PID1" ] && kill -9 "$MOD_WRAP_PID1" 2>/dev/null || true
pkill -9 -x atrium-moderamend 2>/dev/null || true
wait "$MOD_WRAP_PID1" 2>/dev/null || true
MOD_PID=""
MOD_WRAP_PID=""
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""

/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-after-sigkill.log" 2>&1 || true
EOF_GONE=0
i=0
while [ $i -lt 30 ]; do
    sockstat -u >"$LOGS/sockstat-after-sigkill.log" 2>&1 || true
    if [ -n "$MOD_PID1" ] && ! grep -q "[[:space:]]${MOD_PID1}[[:space:]]" "$LOGS/sockstat-after-sigkill.log"; then
        EOF_GONE=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

/usr/local/bin/gm-frescod-probe --probe-gamemode "$FRE_GM_SOCK" 65059 >"$LOGS/probe-after-sigkill.log" 2>&1
PROBE_RC=$?
if kill -0 "$FRESCOD_PID" 2>/dev/null \
   && [ "$EOF_GONE" -eq 1 ] \
   && [ "$PROBE_RC" -eq 0 ] \
   && grep -q '"reachable":false' "$LOGS/stutter-after-sigkill.log" \
   && grep -q '"active":false' "$LOGS/stutter-after-sigkill.log" \
   && grep -q '"lease_ok"' "$LOGS/probe-after-sigkill.log" \
   && grep -q '"released"' "$LOGS/probe-after-sigkill.log"; then
    ok_step sigkill_moderamend_frescod_eof_healthy_and_releases "SIGKILL on moderamend pid=$MOD_PID1 left real atrium-frescod pid=$FRESCOD_PID healthy on EOF; direct QueryActivity/KeepScreenOn/ReleaseKeepScreenOn succeeded"
else
    fail_step sigkill_moderamend_frescod_eof_healthy_and_releases "frescod_alive=$(kill -0 "$FRESCOD_PID" 2>/dev/null && echo yes || echo no) eof_gone=$EOF_GONE probe_rc=$PROBE_RC probe=$(cat "$LOGS/probe-after-sigkill.log" 2>/dev/null) stutter=$(cat "$LOGS/stutter-after-sigkill.log" 2>/dev/null)"
fi

# Step 7: Restart atrium-moderamend -> verify restarted daemon acquires lease 2,
# talks to the surviving real atrium-frescod cleanly, and revoking returns active=false.
log_step "restarting atrium-moderamend and acquiring lease 2"
start_moderamend "$LOGS/moderamend-2.log"
MOD_PID2="$MOD_PID"
MOD_WRAP_PID2="$MOD_WRAP_PID"
chmod 0666 "$WM_SOCK" "$ST_SOCK" 2>/dev/null || true

rm -f "$LOGS/lease2.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 2 "$LOGS/lease2.ready" >"$LOGS/lease2.log" 2>&1 </dev/null &
LEASE_PID=$!

RST_OK=0
i=0
while [ $i -lt 80 ]; do
    /usr/local/bin/atrium-stutter --frame-stats "$STATS_JSON" --status-sock "$ST_SOCK" --json >"$LOGS/stutter-active2.log" 2>&1 || true
    if [ -f "$LOGS/lease2.ready" ] \
       && grep -q '"reachable":true' "$LOGS/stutter-active2.log" \
       && grep -q '"active":true' "$LOGS/stutter-active2.log" \
       && ! grep -q "frescod apply .* skipped" "$LOGS/moderamend-2.log"; then
        RST_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

kill -TERM "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""

REL_OK=0
i=0
while [ $i -lt 50 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-released2.log" 2>&1 || true
    if grep -q '"reachable":true' "$LOGS/stutter-released2.log" \
       && grep -q '"active":false' "$LOGS/stutter-released2.log"; then
        REL_OK=1
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

INO_FINAL="$(stat -f '%i' "$FRE_GM_SOCK" 2>/dev/null || echo "")"
if [ "$RST_OK" -eq 1 ] && [ "$REL_OK" -eq 1 ] \
   && [ "$MOD_PID2" != "$MOD_PID1" ] \
   && kill -0 "$FRESCOD_PID" 2>/dev/null \
   && [ "$INO_FINAL" = "$INO_BEFORE" ]; then
    ok_step moderamend_restart_resyncs_real_frescod "restarted moderamend pid=$MOD_PID2 (was $MOD_PID1) synced lease 2 with surviving atrium-frescod pid=$FRESCOD_PID (inode=$INO_FINAL) & released to active=false"
else
    fail_step moderamend_restart_resyncs_real_frescod "rst=$RST_OK rel=$REL_OK pid1=$MOD_PID1 pid2=$MOD_PID2 ino=($INO_BEFORE->$INO_FINAL) mod2=$(tail -n 10 "$LOGS/moderamend-2.log" 2>/dev/null)"
fi

# Step 8: Zero kernel panics / KASSERTs in dmesg
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics "zero kernel panics, fatal traps, or KASSERTs in dmesg"
else
    fail_step zero_kernel_panics "kernel panic/KASSERT detected in dmesg"
fi

# Step 9: Zero daemon/probe panics
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across atrium-frescod, atrium-moderamend, portcullisd, jaild, and probe logs"
else
    fail_step zero_daemon_panics "panic detected in guest logs"
fi

# Step 10: Clean guest teardown
cleanup_guest
trap - EXIT
LEFT_PROCS="$(pgrep -x 'atrium-frescod|atrium-moderamend|portcullisd|atrium-jaild' 2>/dev/null || true)"
LEFT_JAILS="$(jls name 2>/dev/null | grep -E '^(app-org-atrium-game|app-org-atrium-forum-wm)$' || true)"
if [ -z "$LEFT_PROCS" ] && [ -z "$LEFT_JAILS" ]; then
    ok_step guest_teardown_clean "real atrium-frescod, moderamend, portcullisd, jaild, and test jails torn down cleanly"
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

with tempfile.TemporaryDirectory(prefix="gm-frescod-stage-") as td:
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
        drv = os.path.join(td, "run-frescod-live.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-frescod-live.sh")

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

        send_cmd(proc, reader, "rm -rf /opt/gm-frescod && install -d -m 0755 /opt/gm-frescod", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-frescod; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "timeout 210 sh /opt/gm-frescod/run-frescod-live.sh; echo GATE_RC=$?", "GATE", 240)
        send_cmd(proc, reader, "tar -cf /dev/vtbd2 -C /opt/gm-frescod logs results.tsv; echo ev_rc=$?", "EV", 60)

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
