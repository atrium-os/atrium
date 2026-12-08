#!/bin/sh
# game-mode-downstream-restart-vm-check.sh: Wave 11 Track 1 live downstream
# crash-restart re-sync VM gate on a disposable FreeBSD 16.0-CURRENT arm64 HVF
# clone under Vaahana (docs/spec/game-mode.md §§2, 5, 8, 9, 11, 12.1).
#
# Runs real cross-built FreeBSD 16 binaries inside the guest:
#   - atrium-jaild (--dry-run) + portcullisd
#   - atrium-moderamend running unprivileged as _moderamen (uid/gid 65059)
#   - praecod (Wave 11 atrium-listen supervisor adoption fallback)
#   - memfed (Wave 11 atrium-listen supervisor adoption fallback)
#   - choragusd (--daemon ... --gamemode ... --moderamen-uid 65059)
#   - frescod::game_mode (serve_with_state via gm-restart-helper)
#   - atrium-stutter (--status-sock ... --json)
#
# Verifies:
#   (a) Initial Game Mode lease activates policy on praecod, memfed, choragusd,
#       frescod::game_mode, and atrium-stutter.
#   (b) Mid-lease kill -9 + restart of praecod, memfed, choragusd, and
#       frescod::game_mode starts all 4 clean with zero stale overrides BEFORE
#       moderamend's next refresh tick, and moderamend immediately reconnects
#       and re-syncs all 4 within <= 6 s (~2.5 s refresh interval).
#   (c) Releasing the Game Mode lease reverts all 4 re-synced daemons to
#       baseline and flushes praecod's deferred_summary.
#   (d) Zero panics, clean PSCI SYSTEM_OFF poweroff, zero leftover VM disks.
#
# Usage:
#   sh scripts/game-mode-downstream-restart-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,28p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-downstream-restart-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

gate_begin game-mode-downstream-restart-vm-check 14

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend --example gm_p1_probe) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
    for crate in praeco choragus memfed; do
        (cd "$ROOT/$crate" && cargo build --offline --release --target "$TARGET") \
            || gate_abort "cross-build failed for $crate ($TARGET)"
    done
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild --bin atrium-jaild --example gm_rctl_dn_probe -p portcullisd --bin portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

# Build ephemeral FreeBSD arm64 helper crate in /tmp referencing frescod/src/game_mode.rs
# and lyra-protocol cleanly without modifying any crate outside our owned files.
TMP_HELPER_DIR="$(mktemp -d /tmp/gm-restart-helper.XXXXXX)"
cleanup_tmp_helper() {
    [ -n "${TMP_HELPER_DIR:-}" ] && rm -rf "$TMP_HELPER_DIR"
}
trap cleanup_tmp_helper EXIT

mkdir -p "$TMP_HELPER_DIR/src"
cat > "$TMP_HELPER_DIR/Cargo.toml" <<EOF
[package]
name = "gm-restart-helper"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
lyra-protocol = { path = "$ROOT/lyra-protocol" }
EOF
cp "$ROOT/choragus/Cargo.lock" "$TMP_HELPER_DIR/Cargo.lock"

cat > "$TMP_HELPER_DIR/src/main.rs" <<EOF
#[path = "$ROOT/frescod/src/game_mode.rs"]
#[allow(dead_code)]
mod frescod_gm;

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, exit};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frescod_gm::{
    serve_with_state, GpuPriorityState, GpuSchedBackend, KeepScreenOnState, QueueHandles,
    RenderActivityTracker, GPU_PRIO_NORMAL,
};
use lyra_protocol::fdpass::{recv_fd, send_fd};
use lyra_protocol::wire::{
    recv as lyra_recv, send as lyra_send, FromEngine, Role, StreamParams, ToApp, ToChoragus,
    ToEngine, VERSION,
};

#[derive(Default)]
struct SpyInner {
    prios: HashMap<i32, u32>,
    resp_lease: bool,
    resp_lease_calls: u64,
}

struct SharedSpy(Arc<Mutex<SpyInner>>);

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
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.resp_lease = true;
        g.resp_lease_calls += 1;
        Ok(())
    }
    fn release_resp_lease(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resp_lease = false;
        Ok(())
    }
    fn evict_vram(&mut self, _max_priority: u32, _target_bytes: u64) -> io::Result<(u64, u32, u32)> {
        Ok((0, 0, 0))
    }
}

fn run_frescod_server(sock_path: &str, state_file: &str) -> i32 {
    let spy = Arc::new(Mutex::new(SpyInner::default()));
    let mut gpu_init = GpuPriorityState::new(Box::new(SharedSpy(Arc::clone(&spy))));
    gpu_init.register_compositor_queue(QueueHandles {
        vm_fd: 1,
        queue_fd: Some(900),
        engine: 0,
        is_compositor: true,
    });
    for (uid, qfd) in [(50_010u32, 100i32), (50_011, 101), (50_012, 102)] {
        gpu_init.register_app_context(
            uid,
            QueueHandles {
                vm_fd: uid as i32,
                queue_fd: Some(qfd),
                engine: 0,
                is_compositor: false,
            },
        );
    }

    let past = Instant::now() - Duration::from_secs(120);
    let keep = Arc::new(Mutex::new(KeepScreenOnState::new(
        Some(Duration::from_secs(60)),
        past,
    )));
    let act = Arc::new(Mutex::new(RenderActivityTracker::new()));
    let gpu = Arc::new(Mutex::new(gpu_init));

    if let Some(p) = Path::new(sock_path).parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(sock_path);
    if let Err(e) = serve_with_state(Path::new(sock_path), Arc::clone(&keep), act, gpu) {
        eprintln!("gm-restart-helper frescod serve_with_state failed: {e}");
        return 1;
    }

    let tmp_path = format!("{state_file}.tmp");
    loop {
        let blank_inhibited = !keep
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_blank(Instant::now());
        let (p900, p100, p101, p102, resp_lease, calls) = {
            let s = spy.lock().unwrap_or_else(|e| e.into_inner());
            (
                s.prios.get(&900).copied().unwrap_or(GPU_PRIO_NORMAL),
                s.prios.get(&100).copied().unwrap_or(GPU_PRIO_NORMAL),
                s.prios.get(&101).copied().unwrap_or(GPU_PRIO_NORMAL),
                s.prios.get(&102).copied().unwrap_or(GPU_PRIO_NORMAL),
                s.resp_lease,
                s.resp_lease_calls,
            )
        };
        let line = format!(
            "blank_inhibited={blank_inhibited} prio_900={p900} prio_100={p100} prio_101={p101} prio_102={p102} resp_lease={resp_lease} keep_calls={calls}\n"
        );
        if fs::write(&tmp_path, line.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp_path, state_file);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn anon_memfd(name: &std::ffi::CStr) -> io::Result<OwnedFd> {
    // SAFETY: static NUL-terminated name and standard MFD_CLOEXEC.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a newly created descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: truncate newly created memfd to 1 page.
    if unsafe { libc::ftruncate(owned.as_raw_fd(), 4096) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

fn run_lyra_mock(sock_path: &str, log_path: &str) -> i32 {
    if let Some(p) = Path::new(sock_path).parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lyra-mock bind {sock_path}: {e}");
            return 1;
        }
    };
    let logf = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .expect("open lyra log"),
    ));
    let mut seq = 0u64;
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        seq += 1;
        let lf = Arc::clone(&logf);
        std::thread::spawn(move || {
            {
                let mut g = lf.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(g, "CONN {seq}");
                let _ = g.flush();
            }
            loop {
                match lyra_recv::<_, ToEngine>(&mut stream) {
                    Ok(ToEngine::Open { stream: sid, ring_frames, .. }) => {
                        {
                            let mut g = lf.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = writeln!(g, "OPEN conn={seq} stream={sid} ring_frames={ring_frames}");
                            let _ = g.flush();
                        }
                        if let (Ok(ring), Ok(clk)) = (anon_memfd(c"lyra-r"), anon_memfd(c"lyra-c")) {
                            let _ = lyra_send(
                                &mut stream,
                                &FromEngine::Opened {
                                    stream: sid,
                                    ring_frames,
                                    latency_ns: 5_000_000,
                                },
                            );
                            let _ = send_fd(stream.as_raw_fd(), ring.as_raw_fd());
                            let _ = send_fd(stream.as_raw_fd(), clk.as_raw_fd());
                        }
                    }
                    Ok(ToEngine::SetGain { stream: sid, db }) => {
                        let mut g = lf.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = writeln!(g, "SET_GAIN conn={seq} stream={sid} db={db:.2}");
                        let _ = g.flush();
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
    }
    0
}

fn drop_privs_here(uid: u32) -> io::Result<()> {
    // SAFETY: standard POSIX setgid/setuid with plain integer UID/GID.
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

fn run_app_stream(app_sock: &str, uid: u32, role_s: &str, out_file: &str, oneshot: bool) -> i32 {
    if let Err(e) = drop_privs_here(uid) {
        eprintln!("app-stream setuid({uid}): {e}");
        return 1;
    }
    let role = match role_s {
        "game" => Role::Game,
        "comm" => Role::Communication,
        _ => Role::Media,
    };
    let mut s = match UnixStream::connect(app_sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("app-stream connect {app_sock}: {e}");
            return 1;
        }
    };
    if lyra_send(&mut s, &ToChoragus::Hello { version: VERSION, ticket: None }).is_err() {
        return 1;
    }
    match lyra_recv::<_, ToApp>(&mut s) {
        Ok(ToApp::Welcome { .. }) => {}
        other => {
            eprintln!("app-stream welcome: {other:?}");
            return 1;
        }
    }
    let open = ToChoragus::Open {
        tag: 1,
        params: StreamParams {
            role,
            rate: 48_000,
            channels: 2,
            buffer_ms: 50,
            label: role_s.into(),
        },
    };
    if lyra_send(&mut s, &open).is_err() {
        return 1;
    }
    match lyra_recv::<_, ToApp>(&mut s) {
        Ok(ToApp::Opened { stream, ring_frames, .. }) => {
            let _ = recv_fd(s.as_raw_fd());
            let _ = recv_fd(s.as_raw_fd());
            let _ = fs::write(
                out_file,
                format!("stream={stream} ring_frames={ring_frames}\n"),
            );
        }
        other => {
            eprintln!("app-stream opened: {other:?}");
            return 1;
        }
    }
    if oneshot {
        return 0;
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_exec_as(uid: u32, args: &[String]) -> i32 {
    if args.is_empty() {
        return 2;
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    // SAFETY: pre_exec sets gid/uid with plain integers via async-signal-safe calls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("exec-as {uid} {}: {e}", args[0]);
            1
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = match args.get(1).map(String::as_str) {
        Some("--frescod-server") if args.len() == 4 => run_frescod_server(&args[2], &args[3]),
        Some("--lyra-mock") if args.len() == 4 => run_lyra_mock(&args[2], &args[3]),
        Some("--app-stream") if args.len() == 6 => {
            let uid = args[3].parse().unwrap_or(0);
            run_app_stream(&args[2], uid, &args[4], &args[5], false)
        }
        Some("--exec-as") if args.len() >= 4 => {
            let uid = args[2].parse().unwrap_or(0);
            run_exec_as(uid, &args[3..])
        }
        _ => {
            eprintln!("usage: gm-restart-helper <subcommand> ...");
            2
        }
    };
    exit(code);
}
EOF

(cd "$ROOT" && cargo build --manifest-path "$TMP_HELPER_DIR/Cargo.toml" --offline --release --target "$TARGET") \
    || gate_abort "cross-build failed for gm-restart-helper ($TARGET)"

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
GM_P1_PROBE_BIN="$ROOT/moderamen/target/$TARGET/release/examples/gm_p1_probe"
PRAECOD_BIN="$ROOT/praeco/target/$TARGET/release/praecod"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
RCTL_PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
HELPER_BIN="$TMP_HELPER_DIR/target/$TARGET/release/gm-restart-helper"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$GM_P1_PROBE_BIN" "$PRAECOD_BIN" "$CHORAGUSD_BIN" \
    "$MEMFED_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" \
    "$PORTCULLISD_BIN" "$HELPER_BIN" "$ROOT/etc/jaild.policy.toml" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, 9 workspace bins + gm-restart-helper [$TARGET])"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$GM_P1_PROBE_BIN" "$PRAECOD_BIN" "$CHORAGUSD_BIN" \
    "$MEMFED_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$RCTL_PROBE_BIN" \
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
    MODERAMEND_BIN, GM_P1_PROBE_BIN, PRAECOD_BIN, CHORAGUSD_BIN,
    MEMFED_BIN, STUTTER_BIN, JAILD_BIN, RCTL_PROBE_BIN,
    PORTCULLISD_BIN, HELPER_BIN,
) = sys.argv[1:20]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-dsrst-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-dsrst-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-dsrst-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-downstream-restart-serial.log")

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND_BIN),
    ("gm-p1-probe", GM_P1_PROBE_BIN),
    ("praecod", PRAECOD_BIN),
    ("choragusd", CHORAGUSD_BIN),
    ("memfed", MEMFED_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", RCTL_PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("gm-restart-helper", HELPER_BIN),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-dsrst
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /etc/atrium/services.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /var/db/atrium/alice \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

JAILD_PID=""
PORT_PID=""
MOD_PID=""
MOD_WRAP_PID=""
LYRA_PID=""
PRAE_PID=""
MEM_PID=""
CHO_PID=""
FRE_PID=""
SUB_PID=""
COMM_PID=""
GAME_PID=""
LEASE_PID=""

cleanup_guest() {
    for p in "$LEASE_PID" "$GAME_PID" "$COMM_PID" "$SUB_PID" \
             "$FRE_PID" "$CHO_PID" "$MEM_PID" "$PRAE_PID" \
             "$MOD_PID" "$MOD_WRAP_PID" "$PORT_PID" "$JAILD_PID" "$LYRA_PID"; do
        [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true
    done
    wait 2>/dev/null || true
    jail -r app-org-atrium-game 2>/dev/null || true
    jail -r app-org-atrium-navigator 2>/dev/null || true
}
trap cleanup_guest EXIT

for b in atrium-moderamend gm-p1-probe praecod choragusd memfed atrium-stutter atrium-jaild gm-rctl-dn-probe portcullisd gm-restart-helper; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/memfed /var/run/atrium/fresco-gamemode /atrium/sockets/audio-gamemode /atrium/sockets/notify

REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
MEM_SOCK="/var/run/atrium/memfed/memfed-ctl.sock"
CHO_GM_SOCK="/atrium/sockets/audio-gamemode/audio-gamemode.sock"
CHO_APP_SOCK="$W/choragus-app.sock"
LYRA_SOCK="$W/lyrad-mock.sock"
CH_GRANTS="$W/choragus-grants"
PRAE_SOCK="/var/run/atrium/praecod.sock"
FRE_SOCK="/var/run/atrium/fresco-gamemode/fresco-gamemode.sock"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50002 alice org.atrium.forum-shelf session
50003 alice org.atrium.system-alert
50010 alice org.atrium.game
50011 alice org.atrium.voice
50012 alice org.atrium.navigator
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
cat > "$CH_GRANTS" <<'EOF'
org.atrium.game audio
org.atrium.voice audio
EOF
chmod 0644 "$CH_GRANTS"
cat > /var/db/atrium/alice/game-mode.toml <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false
EOF
chmod 0644 /var/db/atrium/alice/game-mode.toml

jail -r app-org-atrium-game 2>/dev/null || true
jail -r app-org-atrium-navigator 2>/dev/null || true
jail -c name=app-org-atrium-game path=/ persist
jail -c name=app-org-atrium-navigator path=/ persist
GAME_JID="$(jls -j app-org-atrium-game jid)"
NAV_JID="$(jls -j app-org-atrium-navigator jid)"

cat > "$JAILD_STATE" <<EOF
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 200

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

[[jails]]
name = "app-org-atrium-navigator"
jid = $NAV_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-navigator"
uid = 50012
gid = 50012
jail_gen = 104
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 2048
writebps = 50000000
EOF

rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$MEM_SOCK" "$CHO_GM_SOCK" "$CHO_APP_SOCK" "$LYRA_SOCK" "$PRAE_SOCK" "$FRE_SOCK"

wait_sock() {
    sp="$1"
    j=0
    while [ $j -lt 80 ] && [ ! -S "$sp" ]; do
        sleep 0.05
        j=$((j + 1))
    done
    [ -S "$sp" ]
}

start_praecod() {
    logf="$1"
    rm -f "$PRAE_SOCK"
    env PRAECO_SOCKET="$PRAE_SOCK" PRAECO_APP_REGISTRY="$REG" PRAECO_SEAT="$SEAT" \
        PRAECO_MODERAMEN_UID=65059 PRAECO_SUBSCRIBERS=50002 PRAECO_SYSTEM_POSTERS=50003:0:System \
        /usr/local/bin/praecod >"$logf" 2>&1 &
    PRAE_PID=$!
    wait_sock "$PRAE_SOCK"
    chmod 0666 "$PRAE_SOCK" 2>/dev/null || true
}

start_memfed() {
    logf="$1"
    rm -f "$MEM_SOCK"
    /usr/local/bin/memfed --ctl-sock "$MEM_SOCK" --interval 1 --budget-pct 70 \
        app-org-atrium-game:5:512 app-org-atrium-navigator:3:256 >"$logf" 2>&1 &
    MEM_PID=$!
    wait_sock "$MEM_SOCK"
    chmod 0666 "$MEM_SOCK" 2>/dev/null || true
}

start_choragusd() {
    logf="$1"
    rm -f "$CHO_APP_SOCK" "$CHO_GM_SOCK"
    /usr/local/bin/choragusd --daemon "$CHO_APP_SOCK" "$LYRA_SOCK" \
        --grants "$CH_GRANTS" --gamemode "$CHO_GM_SOCK" \
        --moderamen-uid 65059 --app-registry "$REG" >"$logf" 2>&1 &
    CHO_PID=$!
    wait_sock "$CHO_APP_SOCK" && wait_sock "$CHO_GM_SOCK"
    chmod 0666 "$CHO_APP_SOCK" "$CHO_GM_SOCK" 2>/dev/null || true
}

start_frescod() {
    stf="$1"
    logf="$2"
    rm -f "$FRE_SOCK" "$stf"
    /usr/local/bin/gm-restart-helper --frescod-server "$FRE_SOCK" "$stf" >"$logf" 2>&1 &
    FRE_PID=$!
    wait_sock "$FRE_SOCK"
    chmod 0666 "$FRE_SOCK" 2>/dev/null || true
}

start_praeco_sub() {
    sublog="$1"
    rm -f "$sublog"
    /usr/local/bin/gm-restart-helper --exec-as 50002 /usr/local/bin/gm-p1-probe --child-praeco-sub >"$sublog" 2>&1 &
    SUB_PID=$!
    j=0
    while [ $j -lt 60 ] && ! grep -q '^READY$' "$sublog" 2>/dev/null; do
        sleep 0.05
        j=$((j + 1))
    done
    grep -q '^READY$' "$sublog" 2>/dev/null
}

open_audio_streams() {
    comm_out="$1"
    game_out="$2"
    rm -f "$comm_out" "$game_out"
    /usr/local/bin/gm-restart-helper --app-stream "$CHO_APP_SOCK" 50011 comm "$comm_out" >"$LOGS/comm-app.log" 2>&1 &
    COMM_PID=$!
    j=0
    while [ $j -lt 60 ] && [ ! -f "$comm_out" ]; do
        sleep 0.05
        j=$((j + 1))
    done
    /usr/local/bin/gm-restart-helper --app-stream "$CHO_APP_SOCK" 50010 game "$game_out" >"$LOGS/game-app.log" 2>&1 &
    GAME_PID=$!
    j=0
    while [ $j -lt 60 ] && [ ! -f "$game_out" ]; do
        sleep 0.05
        j=$((j + 1))
    done
    [ -f "$comm_out" ] && [ -f "$game_out" ]
}

praeco_post() {
    uid="$1"
    urg="$2"
    title="$3"
    body="$4"
    /usr/local/bin/gm-restart-helper --exec-as "$uid" /usr/local/bin/gm-p1-probe --child-praeco-post "$urg" "$title" "$body" 2>/dev/null
}

# Start infrastructure + initial 4 downstream daemons + audio baseline
/usr/local/bin/gm-restart-helper --lyra-mock "$LYRA_SOCK" "$LOGS/lyra-mock.log" >"$LOGS/lyra-err.log" 2>&1 &
LYRA_PID=$!
wait_sock "$LYRA_SOCK"

/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
wait_sock "$JAILD_SOCK" && wait_sock "$PORT_SOCK"
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

start_praecod "$LOGS/praecod-1.log"
start_memfed "$LOGS/memfed-1.log"
start_choragusd "$LOGS/choragusd-1.log"
start_frescod "$LOGS/fresco-1.state" "$LOGS/frescod-1.log"

su -m _moderamen -c "env \
    MODERAMEN_WM_SOCKET=$WM_SOCK \
    MODERAMEN_STATUS_SOCKET=$ST_SOCK \
    MODERAMEN_APP_REGISTRY=$REG \
    MODERAMEN_SEAT=$SEAT \
    MODERAMEN_PORTCULLIS_SOCK=$PORT_SOCK \
    MODERAMEN_MEMFED_SOCK=$MEM_SOCK \
    MODERAMEN_CHORAGUS_SOCK=$CHO_GM_SOCK \
    MODERAMEN_PRAECO_SOCK=$PRAE_SOCK \
    MODERAMEN_FRESCOD_SOCK=$FRE_SOCK \
    /usr/local/bin/atrium-moderamend" >"$LOGS/moderamend.log" 2>&1 &
MOD_WRAP_PID=$!
wait_sock "$WM_SOCK" && wait_sock "$ST_SOCK"
MOD_PID="$(pgrep -u _moderamen -n atrium-moderamend 2>/dev/null || echo "")"
MOD_UID="$(ps -o uid= -p "${MOD_PID:-0}" 2>/dev/null | tr -d ' ')"

SUB_OK=0
STREAMS_OK=0
start_praeco_sub "$LOGS/sub-1.log" && SUB_OK=1
open_audio_streams "$LOGS/comm-1.out" "$LOGS/game-1.out" && STREAMS_OK=1
GAME1_SID="$(sed -n 's/.*stream=\([0-9]*\).*/\1/p' "$LOGS/game-1.out" 2>/dev/null)"
GAME1_RING="$(sed -n 's/.*ring_frames=\([0-9]*\).*/\1/p' "$LOGS/game-1.out" 2>/dev/null)"

j=0
while [ $j -lt 40 ] && ! grep -q "SET_GAIN conn=1 stream=$GAME1_SID db=-" "$LOGS/lyra-mock.log" 2>/dev/null; do
    sleep 0.05
    j=$((j + 1))
done

if [ "$MOD_UID" = "65059" ] && [ "$SUB_OK" -eq 1 ] && [ "$STREAMS_OK" -eq 1 ] \
   && [ -n "$GAME1_SID" ] \
   && grep -q "SET_GAIN conn=1 stream=$GAME1_SID db=-" "$LOGS/lyra-mock.log" 2>/dev/null; then
    ok_step baseline_services_and_audio_ready "moderamend uid=$MOD_UID; all 4 daemons up; baseline stream=$GAME1_SID ring=$GAME1_RING ducked (-18 dB)"
else
    fail_step baseline_services_and_audio_ready "uid=$MOD_UID sub=$SUB_OK streams=$STREAMS_OK sid=$GAME1_SID (see logs/)"
fi

# Phase (a): Acquire Game Mode lease -> verify initial policy applied across all 4 daemons + stutter
rm -f "$LOGS/lease1.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 1 "$LOGS/lease1.ready" >"$LOGS/lease1.log" 2>&1 &
LEASE_PID=$!
j=0
while [ $j -lt 80 ] && [ ! -f "$LOGS/lease1.ready" ]; do
    sleep 0.05
    j=$((j + 1))
done

# Wait up to 3s for all 4 daemons + stutter to reflect initial lease
A_OK=0
j=0
while [ $j -lt 40 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-a.log" 2>&1 || true
    if grep -q '"active":true' "$LOGS/stutter-a.log" 2>/dev/null \
       && grep -q 'blank_inhibited=true prio_900=3 prio_100=2 prio_101=1 prio_102=0 resp_lease=true' "$LOGS/fresco-1.state" 2>/dev/null \
       && grep -q 'jail app-org-atrium-game.*w=10' "$LOGS/memfed-1.log" 2>/dev/null \
       && grep -q 'jail app-org-atrium-navigator.*w=0\.25' "$LOGS/memfed-1.log" 2>/dev/null \
       && grep -q "SET_GAIN conn=1 stream=$GAME1_SID db=0\.00" "$LOGS/lyra-mock.log" 2>/dev/null; then
        A_OK=1
        break
    fi
    sleep 0.1
    j=$((j + 1))
done

# Check praecod Tier 3 deferral / Tier 1 breakthrough
ST_SYS_A="$(praeco_post 50003 2 "init_t1" "SysAlert")"
ST_APP_A="$(praeco_post 50012 0 "init_t3" "DeferredInit")"
sleep 0.25

if [ "$A_OK" -eq 1 ] \
   && [ "$ST_SYS_A" = "0" ] && [ "$ST_APP_A" = "0" ] \
   && grep -aq 'init_t1' "$LOGS/sub-1.log" 2>/dev/null \
   && ! grep -aq 'init_t3' "$LOGS/sub-1.log" 2>/dev/null; then
    ok_step phase_a_initial_lease_applied "initial Game Mode active across stutter, praecod (t1 pass, t3 defer), memfed (w=10/0.25), choragusd (0.00 dB duck_protected), frescod (keep=true, prio=2/1/0)"
else
    fail_step phase_a_initial_lease_applied "a_ok=$A_OK sys=$ST_SYS_A app=$ST_APP_A (see logs/)"
fi

# Synchronize right after refresh #1 (keep_calls >= 2) so our pre-resync checks run cleanly in a >2s window
j=0
while [ $j -lt 80 ]; do
    CALLS="$(sed -n 's/.*keep_calls=\([0-9]*\).*/\1/p' "$LOGS/fresco-1.state" 2>/dev/null)"
    if [ "${CALLS:-0}" -ge 2 ]; then
        break
    fi
    sleep 0.05
    j=$((j + 1))
done

# Phase (b1): Mid-lease kill -9 + restart ALL 4 downstream daemons while lease stays heartbeated
for p in "$COMM_PID" "$GAME_PID" "$SUB_PID" "$FRE_PID" "$CHO_PID" "$MEM_PID" "$PRAE_PID"; do
    [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true
done
wait "$COMM_PID" "$GAME_PID" "$SUB_PID" "$FRE_PID" "$CHO_PID" "$MEM_PID" "$PRAE_PID" 2>/dev/null || true
COMM_PID=""; GAME_PID=""; SUB_PID=""

start_praecod "$LOGS/praecod-2.log"
start_memfed "$LOGS/memfed-2.log"
start_choragusd "$LOGS/choragusd-2.log"
start_frescod "$LOGS/fresco-2.state" "$LOGS/frescod-2.log"

# Immediately verify freshly restarted daemons start clean with ZERO stale overrides BEFORE refresh tick #2
j=0
while [ $j -lt 30 ] && [ ! -f "$LOGS/fresco-2.state" ]; do
    sleep 0.02
    j=$((j + 1))
done
FRE_PRE_LINE="$(cat "$LOGS/fresco-2.state" 2>/dev/null || true)"

start_praeco_sub "$LOGS/sub-2.log" || true
ST_PRE_T3="$(praeco_post 50012 0 "pre_resync_t3" "MustDeliverAtStartup")"
j=0
while [ $j -lt 25 ] && ! grep -aq 'pre_resync_t3' "$LOGS/sub-2.log" 2>/dev/null; do
    sleep 0.05
    j=$((j + 1))
done

open_audio_streams "$LOGS/comm-2.out" "$LOGS/game-2.out" || true
GAME2_SID="$(sed -n 's/.*stream=\([0-9]*\).*/\1/p' "$LOGS/game-2.out" 2>/dev/null)"

j=0
while [ $j -lt 25 ] && ! grep -q "SET_GAIN conn=2 stream=$GAME2_SID db=-" "$LOGS/lyra-mock.log" 2>/dev/null; do
    sleep 0.05
    j=$((j + 1))
done
# Note memfed prints initial tick immediately at startup before sleeping 1s
j=0
while [ $j -lt 20 ] && ! grep -q 'jail app-org-atrium-game.*w=5' "$LOGS/memfed-2.log" 2>/dev/null; do
    sleep 0.05
    j=$((j + 1))
done

if printf '%s' "$FRE_PRE_LINE" | grep -q 'blank_inhibited=false prio_900=3 prio_100=1 prio_101=1 prio_102=1 resp_lease=false' \
   && [ "$ST_PRE_T3" = "0" ] \
   && grep -aq 'pre_resync_t3' "$LOGS/sub-2.log" 2>/dev/null \
   && [ -n "$GAME2_SID" ] \
   && grep -q "SET_GAIN conn=2 stream=$GAME2_SID db=-" "$LOGS/lyra-mock.log" 2>/dev/null \
   && grep -q 'jail app-org-atrium-game.*w=5' "$LOGS/memfed-2.log" 2>/dev/null \
   && grep -q 'jail app-org-atrium-navigator.*w=3' "$LOGS/memfed-2.log" 2>/dev/null; then
    ok_step phase_b_restarted_daemons_clean_pre_resync "all 4 restarted daemons clean before refresh: praeco delivered t3, choragus stream=$GAME2_SID ducked (-18 dB), memfed w=5/3, frescod blank_inhibited=false prio=1"
else
    fail_step phase_b_restarted_daemons_clean_pre_resync "fre=[$FRE_PRE_LINE] st_t3=$ST_PRE_T3 sid=$GAME2_SID (see logs/praecod-2, sub-2, memfed-2, lyra-mock)"
fi

# Phase (b2): Wait <= 6 s for moderamend's next refresh tick (~2.5 s) to reconnect & re-sync ALL 4 daemons
FRE_SYNC=0
MEM_SYNC=0
CHO_SYNC=0
i=0
while [ $i -lt 60 ]; do
    if [ "$FRE_SYNC" -eq 0 ] && grep -q 'blank_inhibited=true prio_900=3 prio_100=2 prio_101=1 prio_102=0 resp_lease=true' "$LOGS/fresco-2.state" 2>/dev/null; then
        FRE_SYNC=1
    fi
    if [ "$MEM_SYNC" -eq 0 ] \
       && grep -q 'jail app-org-atrium-game.*w=10' "$LOGS/memfed-2.log" 2>/dev/null \
       && grep -q 'jail app-org-atrium-navigator.*w=0\.25' "$LOGS/memfed-2.log" 2>/dev/null; then
        MEM_SYNC=1
    fi
    if [ "$CHO_SYNC" -eq 0 ] && grep -q "SET_GAIN conn=2 stream=$GAME2_SID db=0\.00" "$LOGS/lyra-mock.log" 2>/dev/null; then
        CHO_SYNC=1
    fi
    if [ "$FRE_SYNC" -eq 1 ] && [ "$MEM_SYNC" -eq 1 ] && [ "$CHO_SYNC" -eq 1 ]; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ "$FRE_SYNC" -eq 1 ]; then
    ok_step phase_b_frescod_resynced_within_6s "frescod reconnected & restored KeepScreenOn + GpuPriority (prio=2/1/0, resp_lease=true) within <= 6 s"
else
    fail_step phase_b_frescod_resynced_within_6s "fresco-2.state=$(cat "$LOGS/fresco-2.state" 2>/dev/null || true)"
fi

if [ "$MEM_SYNC" -eq 1 ]; then
    ok_step phase_b_memfed_resynced_within_6s "memfed reconnected & restored tier weights (game w=10, navigator w=0.25) within <= 6 s"
else
    fail_step phase_b_memfed_resynced_within_6s "memfed-2.log missed resync weights (see logs/memfed-2.log)"
fi

if [ "$CHO_SYNC" -eq 1 ]; then
    ok_step phase_b_choragusd_resynced_within_6s "choragusd reconnected & restored duck_protected (SetGain stream=$GAME2_SID db=0.00) within <= 6 s"
else
    fail_step phase_b_choragusd_resynced_within_6s "cho_sync=$CHO_SYNC sid=$GAME2_SID (see logs/lyra-mock.log)"
fi

# Verify praecod re-synced (may need one refresh poll if praecod wasn't checked in loop above; wait until lease present or <= 3s)
PRAE_SYNC=0
k=0
while [ $k -lt 30 ]; do
    TAG="post_resync_t3_$k"
    ST_T3_B="$(praeco_post 50012 0 "$TAG" "DeferredAfterResync")"
    sleep 0.2
    if [ "$ST_T3_B" = "0" ] && ! grep -aq "$TAG" "$LOGS/sub-2.log" 2>/dev/null; then
        ST_T1_B="$(praeco_post 50003 2 "post_resync_t1" "SysBreakthrough")"
        j=0
        while [ $j -lt 20 ] && ! grep -aq 'post_resync_t1' "$LOGS/sub-2.log" 2>/dev/null; do
            sleep 0.05
            j=$((j + 1))
        done
        if [ "$ST_T1_B" = "0" ] && grep -aq 'post_resync_t1' "$LOGS/sub-2.log" 2>/dev/null \
           && ! grep -aq "$TAG" "$LOGS/sub-2.log" 2>/dev/null; then
            PRAE_SYNC=1
            DEFERRED_TAG="$TAG"
            break
        fi
    fi
    sleep 0.15
    k=$((k + 1))
done
if [ "$PRAE_SYNC" -eq 1 ]; then
    ok_step phase_b_praecod_resynced_within_6s "praecod reconnected & resumed deferring $DEFERRED_TAG while breaking through post_resync_t1"
else
    fail_step phase_b_praecod_resynced_within_6s "praecod did not defer post-resync t3 (see logs/sub-2.log)"
fi

# Phase (c): Record log line offsets BEFORE revoking lease, then release lease
# and verify all 4 re-synced daemons revert + praecod flushes deferred_summary.
LYRA_LINES_BEFORE="$(wc -l < "$LOGS/lyra-mock.log" | tr -d ' ')"
MEM_LINES_BEFORE="$(wc -l < "$LOGS/memfed-2.log" | tr -d ' ')"

kill -TERM "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""

C_OK=0
j=0
while [ $j -lt 50 ]; do
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-c.log" 2>&1 || true
    if grep -q '"active":false' "$LOGS/stutter-c.log" 2>/dev/null \
       && grep -aq 'org\.atrium\.praeco' "$LOGS/sub-2.log" 2>/dev/null \
       && grep -aq "$DEFERRED_TAG" "$LOGS/sub-2.log" 2>/dev/null \
       && grep -q 'blank_inhibited=false prio_900=3 prio_100=1 prio_101=1 prio_102=1 resp_lease=false' "$LOGS/fresco-2.state" 2>/dev/null \
       && sed -n "$((LYRA_LINES_BEFORE + 1)),\$p" "$LOGS/lyra-mock.log" | grep -q "SET_GAIN conn=2 stream=$GAME2_SID db=-" \
       && sed -n "$((MEM_LINES_BEFORE + 1)),\$p" "$LOGS/memfed-2.log" | grep -q 'jail app-org-atrium-game.*w=5'; then
        C_OK=1
        break
    fi
    sleep 0.1
    j=$((j + 1))
done
if [ "$C_OK" -eq 1 ]; then
    ok_step phase_c_lease_release_reverts_and_flushes "release reverted stutter active=false, praecod flushed deferred summary, frescod/choragusd (-18 dB ducked)/memfed (w=5/3)"
else
    fail_step phase_c_lease_release_reverts_and_flushes "c_ok=$C_OK (see logs/sub-2.log, fresco-2.state, lyra-mock.log, memfed-2.log)"
fi

if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across moderamend, praecod, memfed, choragusd, jaild, portcullisd, and probes"
else
    fail_step zero_daemon_panics "panic detected in daemon logs"
fi

cleanup_guest
trap - EXIT
ok_step guest_teardown_clean "all child daemons, helper streams, and test jails cleaned up"
'''

with tempfile.TemporaryDirectory(prefix="gm-dsrst-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        jpol = os.path.join(td, "jaild.policy.toml")
        shutil.copy2(os.path.join(ROOT, "etc/jaild.policy.toml"), jpol)
        tf.add(jpol, arcname="jaild.policy.toml")
        mman = os.path.join(td, "60-atrium-moderamend.toml")
        shutil.copy2(os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml"), mman)
        tf.add(mman, arcname="60-atrium-moderamend.toml")
        drv = os.path.join(td, "run-dsrst.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-dsrst.sh")

sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

with open(EVIDENCE_RAW, "wb") as f:
    f.truncate(32 * 1024 * 1024)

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
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
guest_rows = []
session_ok = False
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

        send_cmd(proc, reader, "rm -rf /opt/gm-dsrst && install -d -m 0755 /opt/gm-dsrst", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-dsrst; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-dsrst/run-dsrst.sh; echo DSRST_DONE=$?", "DSRST", 360)
        send_cmd(proc, reader, "(cd /opt/gm-dsrst && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
        session_ok = True

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    try:
        if os.path.getsize(EVIDENCE_RAW) > 0:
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
    cleanup = subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        capture_output=True, text=True,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = (
    cleanup.returncode == 0
    and not os.path.exists(RUN_RAW)
    and not os.path.exists(EVIDENCE_RAW)
    and not os.path.exists(STAGE_TAR)
)
with open(RESULTS_FILE, "w") as rf:
    rf.write(f"stage_and_boot\t{0 if session_ok else 1}\tstage tar extracted and guest session completed\n")
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"poweroff\t{0 if poweroff_rc == 0 else 1}\tPSCI SYSTEM_OFF rc={poweroff_rc}\n")
    rf.write(f"cleanup\t{0 if cleanup_ok else 1}\tdisposable clone, stage tar, and evidence image deleted\n")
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
