#!/bin/sh
# game-mode-adversarial-vm-check.sh: Wave 12 Track 2 adversarial live-VM
# integration gate under FreeBSD 16.0-CURRENT ATRIUM + Laminar kernel
# (docs/spec/game-mode.md §§2, 11, 12.1, 13):
#   - Dual jailed services under real atrium-jaild + portcullisd +
#     atrium-portcullisd-bootstrap: atrium-moderamend (uid 65059, ruleset 34)
#     + atrium-memfed (uid 50091, ruleset 20) with cross-jail memfed-ctl.sock
#   - Adversarial Check A: 32 non-reading status-socket subscribers + rapid
#     Acquire/Revoke burst -> bounded drop (32/32) + atrium-stutter < 500 ms
#   - Adversarial Check B1/B2: seat lock, Person-B seat takeover, symlink on
#     session-locked, and FIFO (mkfifo) on session-locked fail closed < 1 s
#     without blocking moderamend (atrium-stutter < 500 ms)
#   - Adversarial Check C: recreated jail JID reuse with stale jail_gen
#     rejected by portcullisd/jaild (rctl.stale_generation); fresh gen succeeds
#
# Usage:
#   sh scripts/game-mode-adversarial-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,17p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-adversarial-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/vers.c}"
MOD_ROOT="${MOD_ROOT:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/modules$ROOT/freebsd-src/usr/src/sys/modules}"
KMOD_NULLFS="$MOD_ROOT/nullfs/nullfs.ko"
KMOD_TMPFS="$MOD_ROOT/tmpfs/tmpfs.ko"
KMOD_PF="$MOD_ROOT/pf/pf.ko"
KMOD_PFLOG="$MOD_ROOT/pflog/pflog.ko"
KMOD_DUMMYNET="$MOD_ROOT/dummynet/dummynet.ko"
KMOD_EPAIR="$MOD_ROOT/if_epair/if_epair.ko"

TMP_HELPER_DIR=""
cleanup_host() {
    if [ -n "$TMP_HELPER_DIR" ] && [ -d "$TMP_HELPER_DIR" ]; then
        rm -rf "$TMP_HELPER_DIR"
    fi
}
trap cleanup_host EXIT INT TERM

gate_begin game-mode-adversarial-vm-check 14

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend ($TARGET)"
    (cd "$ROOT/memfed" && cargo build --offline --release --target "$TARGET" --bin memfed) \
        || gate_abort "cross-build failed for memfed ($TARGET)"
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild --bin atrium-jaild --example gm_rctl_dn_probe) \
        || gate_abort "cross-build failed for jaild ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p portcullisd --bin portcullisd --bin atrium-portcullisd-bootstrap) \
        || gate_abort "cross-build failed for portcullisd ($TARGET)"
fi

# Build ephemeral guest adversarial probe crate in /tmp (zero repo changes).
TMP_HELPER_DIR="$(mktemp -d /tmp/gm-adv-helper.XXXXXX)" \
    || gate_abort "failed to create temp helper dir"
mkdir -p "$TMP_HELPER_DIR/src" "$TMP_HELPER_DIR/.cargo"
cp "$ROOT/portcullis/Cargo.lock" "$TMP_HELPER_DIR/Cargo.lock"
cp "$ROOT/.cargo/config.toml" "$TMP_HELPER_DIR/.cargo/config.toml"
cp "$ROOT/rust-toolchain.toml" "$TMP_HELPER_DIR/rust-toolchain.toml"

cat > "$TMP_HELPER_DIR/Cargo.toml" <<EOF
[package]
name = "gm-adv-helper"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
jaild = { path = "$ROOT/portcullis/jaild" }
portcullis-ipc = { path = "$ROOT/portcullis/portcullis-ipc" }
EOF

cat > "$TMP_HELPER_DIR/src/main.rs" <<'RS'
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{exit, Command};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jaild::client::Client as JaildClient;
use jaild::protocol::{
    CreateJailRequest, NetworkConfig, RctlLimits, Request as JaildReq, Response as JaildResp,
};
use portcullis_ipc::{Request as PortReq, Response as PortResp, PROTO_VERSION};
use serde::{Deserialize, Serialize};

const MAX_FRAME_BYTES: usize = 64 * 1024;
const FORUM_WM_UID: u32 = 50_001;
const MODERAMEN_UID: u32 = 65_059;

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WmReq {
    Acquire {
        lease_id: u64,
        focused_uid: u32,
        surface_id: u32,
        output_id: u32,
        profile: &'static str,
        target_period_us: u64,
        activated_by: &'static str,
    },
    Revoke {
        lease_id: u64,
    },
}

#[derive(Deserialize)]
struct WmReplyHead {
    kind: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct StatusHead {
    active: bool,
}

fn write_len_json<T: Serialize>(stream: &mut UnixStream, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    let len = u32::try_from(body.len()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame too big"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_len_json<T: for<'de> Deserialize<'de>>(stream: &mut UnixStream) -> io::Result<T> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let len = usize::try_from(u32::from_le_bytes(hdr))
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame len overflow"))?;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, format!("bad frame len {len}")));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

fn drop_privs_cmd(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: `pre_exec` runs between `fork` and `exec`; only async-signal-safe
    // POSIX `setgid`/`setuid` syscalls are invoked.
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

fn verify_dropped(expected_uid: u32, expected_gid: u32) {
    // SAFETY: `geteuid` and `getegid` are thread-safe scalar syscalls.
    let (u, g) = unsafe { (libc::geteuid(), libc::getegid()) };
    if u != expected_uid || g != expected_gid {
        eprintln!("privilege drop verification failed: got uid={u} gid={g}, expected {expected_uid}:{expected_gid}");
        exit(2);
    }
}

fn run_wm_burst_child(wm_sock: &str, focused_uid: u32, cycles: u64) {
    verify_dropped(FORUM_WM_UID, FORUM_WM_UID);
    let mut wm = UnixStream::connect(wm_sock).expect("connect wm_sock as uid 50001");
    wm.set_read_timeout(Some(Duration::from_secs(5))).ok();
    wm.set_write_timeout(Some(Duration::from_secs(5))).ok();

    for i in 0..cycles {
        let lease_id = 1000 + i + 1;
        let acq = WmReq::Acquire {
            lease_id,
            focused_uid,
            surface_id: 1,
            output_id: 1,
            profile: "interactive_realtime",
            target_period_us: 16_667,
            activated_by: "manual",
        };
        write_len_json(&mut wm, &acq).expect("send Acquire");
        let rep: WmReplyHead = read_len_json(&mut wm).expect("read Acquire reply");
        if rep.kind != "granted" {
            eprintln!("cycle {i}: Acquire unexpected kind={} reason={:?}", rep.kind, rep.reason);
            exit(3);
        }

        let rev = WmReq::Revoke { lease_id };
        write_len_json(&mut wm, &rev).expect("send Revoke");
        let rep2: WmReplyHead = read_len_json(&mut wm).expect("read Revoke reply");
        if rep2.kind != "revoked" {
            eprintln!("cycle {i}: Revoke unexpected kind={} reason={:?}", rep2.kind, rep2.reason);
            exit(4);
        }
    }
}

fn is_socket_dropped(stream: &mut UnixStream) -> bool {
    stream.set_read_timeout(Some(Duration::from_millis(120))).ok();
    let mut buf = [0u8; 4096];
    let mut total = 0usize;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(n) => {
                total = total.saturating_add(n);
                if total >= 1024 * 1024 {
                    return false;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::NotConnected
                        | ErrorKind::UnexpectedEof
                ) =>
            {
                return true;
            }
            Err(_) => return false,
        }
    }
}

fn run_adv_status_burst(
    wm_sock: &str,
    status_sock: &str,
    focused_uid: u32,
    subs_count: usize,
    cycles: u64,
) {
    let mut slow_subs = Vec::with_capacity(subs_count);
    for idx in 0..subs_count {
        let s = UnixStream::connect(status_sock)
            .unwrap_or_else(|e| panic!("connect slow subscriber {idx}: {e}"));
        let fd = s.as_raw_fd();
        let sz: libc::c_int = 512;
        // SAFETY: `fd` is a valid open socket owned by `s`, and `sz` is a valid c_int.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const sz).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        slow_subs.push(s);
    }

    // Give moderamend poll loop one tick to accept all 32 slow subscribers.
    thread::sleep(Duration::from_millis(120));

    let self_exe = std::env::current_exe().expect("current_exe");
    let t0 = Instant::now();
    let mut cmd = Command::new(self_exe);
    cmd.args([
        "--wm-burst-child",
        wm_sock,
        &focused_uid.to_string(),
        &cycles.to_string(),
    ]);
    drop_privs_cmd(&mut cmd, FORUM_WM_UID, FORUM_WM_UID);
    let status = cmd.status().expect("spawn --wm-burst-child");
    if !status.success() {
        eprintln!("--wm-burst-child failed with {status}");
        exit(5);
    }
    let burst_ms = t0.elapsed().as_millis();

    let mut dropped = 0usize;
    for mut s in slow_subs {
        if is_socket_dropped(&mut s) {
            dropped += 1;
        }
    }

    let tp = Instant::now();
    let mut probe = UnixStream::connect(status_sock).expect("fresh status probe connect");
    probe.set_read_timeout(Some(Duration::from_millis(500))).ok();
    let snap: StatusHead = read_len_json(&mut probe).expect("fresh status probe read");
    let probe_ms = tp.elapsed().as_millis();

    println!(
        "cycles={cycles} subs={subs_count} dropped={dropped}/{subs_count} burst_ms={burst_ms} fresh_probe_ms={probe_ms} fresh_active={}",
        snap.active
    );
    if dropped != subs_count || snap.active || probe_ms >= 500 {
        exit(6);
    }
}

fn reused_jail_req() -> CreateJailRequest {
    CreateJailRequest {
        name: "app-gm-reused".into(),
        path: "/var/lib/atrium/jails/app-gm-reused".into(),
        children_max: 0,
        mounts: Vec::new(),
        devfs_ruleset: 22,
        network: NetworkConfig::Isolated,
        exec: None,
        rctl: Some(RctlLimits {
            memoryuse_mb: Some(256),
            pcpu: Some(100),
            ..Default::default()
        }),
        hostname: None,
        hostid: None,
        hostuuid: None,
        allow_mlock: false,
        allow_tessera_keys: false,
        syscall_profile: None,
        fuse: None,
        devfs_grant: None,
        devfs_grants: Vec::new(),
        devices: Vec::new(),
        class: None,
    }
}

fn portcullis_rpc(
    reader: &mut BufReader<UnixStream>,
    writer: &mut UnixStream,
    req: &PortReq,
) -> io::Result<PortResp> {
    let mut line = serde_json::to_string(req).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()?;
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line)?;
    if n == 0 {
        return Err(io::Error::new(ErrorKind::UnexpectedEof, "portcullis EOF"));
    }
    serde_json::from_str(&resp_line).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

fn run_portcullis_stale_gen_child(port_sock: &str, jail_name: &str, gen1: u64, gen2: u64) {
    verify_dropped(MODERAMEN_UID, MODERAMEN_UID);
    let stream = UnixStream::connect(port_sock).expect("connect portcullisd as uid 65059");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut writer = stream.try_clone().expect("clone portcullis stream");
    let mut reader = BufReader::new(stream);

    let hello = portcullis_rpc(
        &mut reader,
        &mut writer,
        &PortReq::Hello {
            version: PROTO_VERSION,
        },
    )
    .expect("Hello rpc");
    if !matches!(hello, PortResp::Hello { .. }) {
        eprintln!("unexpected Hello reply: {hello:?}");
        exit(7);
    }

    let stale_reply = portcullis_rpc(
        &mut reader,
        &mut writer,
        &PortReq::GovernGameModeRctl {
            jail_name: jail_name.into(),
            jail_gen: gen1,
            ttl_ms: 5_000,
            memoryuse_mb: Some(128),
            pcpu: Some(25),
            readbps: None,
            writebps: None,
            readiops: None,
            writeiops: None,
        },
    )
    .expect("stale GovernGameModeRctl rpc");
    let stale_msg = match stale_reply {
        PortResp::Error { message } if message.contains("rctl.stale_generation") => message,
        other => {
            eprintln!("expected rctl.stale_generation for stale gen1={gen1}, got {other:?}");
            exit(8);
        }
    };

    let fresh_reply = portcullis_rpc(
        &mut reader,
        &mut writer,
        &PortReq::GovernGameModeRctl {
            jail_name: jail_name.into(),
            jail_gen: gen2,
            ttl_ms: 5_000,
            memoryuse_mb: Some(128),
            pcpu: Some(25),
            readbps: None,
            writebps: None,
            readiops: None,
            writeiops: None,
        },
    )
    .expect("fresh GovernGameModeRctl rpc");
    if !matches!(fresh_reply, PortResp::Ok) {
        eprintln!("expected Ok for fresh gen2={gen2}, got {fresh_reply:?}");
        exit(9);
    }

    let clr = portcullis_rpc(
        &mut reader,
        &mut writer,
        &PortReq::GovernClearGameModeRctl {
            jail_name: jail_name.into(),
            jail_gen: gen2,
        },
    )
    .expect("clear GovernClearGameModeRctl rpc");
    if !matches!(clr, PortResp::Ok) {
        eprintln!("expected Ok on clear gen2={gen2}, got {clr:?}");
        exit(10);
    }

    println!("stale_msg={stale_msg}");
}

fn create_reused(client: &mut JaildClient) -> (i32, u64) {
    let (resp, _) = client
        .send(&JaildReq::CreateJail(reused_jail_req()))
        .expect("CreateJail app-gm-reused");
    match resp {
        JaildResp::JailCreated(r) if r.jid > 0 => (r.jid, r.jail_gen),
        other => {
            eprintln!("unexpected CreateJail response: {other:?}");
            exit(12);
        }
    }
}

fn run_adv_stale_gen(jaild_sock: &str, port_sock: &str) {
    let mut client = JaildClient::connect(jaild_sock).expect("connect jaild.sock");
    let _ = client.send(&JaildReq::RemoveJail {
        jid: None,
        name: Some("app-gm-reused".into()),
    });

    let (jid1, gen1) = create_reused(&mut client);
    let (rem1, _) = client
        .send(&JaildReq::RemoveJail {
            jid: None,
            name: Some("app-gm-reused".into()),
        })
        .expect("RemoveJail gen1");
    if !matches!(rem1, JaildResp::Ok) {
        eprintln!("RemoveJail gen1 unexpected: {rem1:?}");
        exit(12);
    }

    let (jid2, gen2) = create_reused(&mut client);
    if gen2 <= gen1 {
        eprintln!("expected gen2 ({gen2}) > gen1 ({gen1})");
        exit(12);
    }

    let self_exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(self_exe);
    cmd.args([
        "--portcullis-stale-gen-child",
        port_sock,
        "app-gm-reused",
        &gen1.to_string(),
        &gen2.to_string(),
    ]);
    drop_privs_cmd(&mut cmd, MODERAMEN_UID, MODERAMEN_UID);
    let out = cmd.output().expect("spawn --portcullis-stale-gen-child");

    let _ = client.send(&JaildReq::RemoveJail {
        jid: None,
        name: Some("app-gm-reused".into()),
    });

    if !out.status.success() {
        eprintln!(
            "--portcullis-stale-gen-child failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        exit(11);
    }
    let child_stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    println!("jid1={jid1} gen1={gen1} jid2={jid2} gen2={gen2} {child_stdout}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--now-ms") => {
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            println!("{ms}");
        }
        Some("--adv-status-burst") => {
            let wm = &args[2];
            let st = &args[3];
            let uid: u32 = args[4].parse().expect("focused_uid");
            let subs: usize = args[5].parse().expect("subs_count");
            let cycles: u64 = args[6].parse().expect("cycles");
            run_adv_status_burst(wm, st, uid, subs, cycles);
        }
        Some("--wm-burst-child") => {
            let wm = &args[2];
            let uid: u32 = args[3].parse().expect("focused_uid");
            let cycles: u64 = args[4].parse().expect("cycles");
            run_wm_burst_child(wm, uid, cycles);
        }
        Some("--adv-stale-gen") => {
            let js = &args[2];
            let ps = &args[3];
            run_adv_stale_gen(js, ps);
        }
        Some("--portcullis-stale-gen-child") => {
            let ps = &args[2];
            let jn = &args[3];
            let g1: u64 = args[4].parse().expect("gen1");
            let g2: u64 = args[5].parse().expect("gen2");
            run_portcullis_stale_gen_child(ps, jn, g1, g2);
        }
        other => {
            eprintln!("unknown subcommand: {other:?}");
            exit(2);
        }
    }
}
RS

(cd "$TMP_HELPER_DIR" && cargo build --offline --release --target "$TARGET") \
    || gate_abort "cross-build failed for ephemeral gm-adv-helper ($TARGET)"

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
BOOTSTRAP_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-portcullisd-bootstrap"
ADV_HELPER_BIN="$TMP_HELPER_DIR/target/$TARGET/release/gm-adv-helper"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$KERNEL_BIN" "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" \
    "$MODERAMEND_BIN" "$MEMFED_BIN" "$STUTTER_BIN" "$JAILD_BIN" \
    "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" "$ADV_HELPER_BIN" \
    "$ROOT/scripts/moderamen-service.sh" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/memfed/etc/services.d/51-atrium-memfed.toml" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" "$ROOT/etc/atrium.pf"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana arm64 HVF, base.raw, ATRIUM kernel [$EXPECTED_IDENT], 8 release bins + ephemeral helper)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" \
    "$EXPECTED_IDENT" "$MODERAMEND_BIN" "$MEMFED_BIN" "$STUTTER_BIN" \
    "$JAILD_BIN" "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" "$ADV_HELPER_BIN" \
    "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" <<'PY'
import fcntl
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, EXPECTED_IDENT,
    MODERAMEND_BIN, MEMFED_BIN, STUTTER_BIN,
    JAILD_BIN, PROBE_BIN, PORTCULLISD_BIN, BOOTSTRAP_BIN, ADV_HELPER_BIN,
    KMOD_NULLFS, KMOD_TMPFS, KMOD_PF, KMOD_PFLOG, KMOD_DUMMYNET, KMOD_EPAIR,
) = sys.argv[1:26]

KMOD_FILES = [
    ("kmods/nullfs.ko", KMOD_NULLFS),
    ("kmods/tmpfs.ko", KMOD_TMPFS),
    ("kmods/pf.ko", KMOD_PF),
    ("kmods/pflog.ko", KMOD_PFLOG),
    ("kmods/dummynet.ko", KMOD_DUMMYNET),
    ("kmods/if_epair.ko", KMOD_EPAIR),
]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-adv-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-adv-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-adv-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-adversarial-serial.log")

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-memfed", MEMFED_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("atrium-portcullisd-bootstrap", BOOTSTRAP_BIN),
    ("gm-adv-helper", ADV_HELPER_BIN),
]

STAGE_FILES = [
    ("scripts/moderamen-service.sh", os.path.join(ROOT, "scripts/moderamen-service.sh"), 0o755),
    ("moderamen/etc/services.d/60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml"), 0o644),
    ("memfed/etc/services.d/51-atrium-memfed.toml", os.path.join(ROOT, "memfed/etc/services.d/51-atrium-memfed.toml"), 0o644),
    ("etc/jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml"), 0o644),
    ("etc/atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules"), 0o644),
    ("etc/atrium.pf", os.path.join(ROOT, "etc/atrium.pf"), 0o644),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-adv
LOGS=$W/logs
EXPECTED_IDENT="$1"

mkdir -p "$LOGS" /usr/local/bin /usr/local/lib /usr/local/etc/atrium \
    /var/log/atrium /etc/atrium/services.d /var/run/atrium \
    /var/run/atrium/memfed /var/db/atrium/alice \
    /var/db/atrium/fabrica/gm1/root/lib /var/db/atrium/fabrica/gm1/root/libexec \
    /var/db/atrium/fabrica/gm1/root/usr/lib /var/db/atrium/fabrica/gm1/root/usr/bin \
    /var/db/atrium/fabrica/gm1/root/bin /var/db/atrium/fabrica/gm1/root/build/work \
    /var/db/atrium/fabrica/gm1/root/dev /var/db/atrium/fabrica/gm1/work \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify \
    /var/run/atrium/fresco-gamemode /var/run/atrium/opifex
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets /atrium/sockets/portcullis \
    /atrium/sockets/ostiarius /var/log/atrium /etc/atrium /etc/atrium/services.d
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

BOOT_PID=""
PORT_PID=""
JAILD_PID=""
SETUP_PID=""
LEASE_PID=""
EG_EPAIR_A=""

cleanup_guest() {
    [ -n "$LEASE_PID" ] && kill "$LEASE_PID" 2>/dev/null || true
    [ -n "$BOOT_PID" ] && kill "$BOOT_PID" 2>/dev/null || true
    [ -n "$PORT_PID" ] && kill "$PORT_PID" 2>/dev/null || true
    [ -n "$SETUP_PID" ] && kill "$SETUP_PID" 2>/dev/null || true
    [ -n "$JAILD_PID" ] && kill "$JAILD_PID" 2>/dev/null || true
    sleep 0.5
    for p in "$LEASE_PID" "$BOOT_PID" "$PORT_PID" "$SETUP_PID" "$JAILD_PID"; do
        [ -n "$p" ] && wait "$p" 2>/dev/null || true
    done
    rm -f /atrium/sockets/ostiarius/session-locked
    jail -r atrium-moderamend 2>/dev/null || true
    jail -r atrium-memfed 2>/dev/null || true
    jail -r app-gm-u0 2>/dev/null || true
    jail -r app-gm-u2 2>/dev/null || true
    jail -r app-org-atrium-forum-wm 2>/dev/null || true
    jail -r system-fabrica-gm1 2>/dev/null || true
    jail -r app-gm-reused 2>/dev/null || true
    for m in \
        /var/lib/atrium/jails/moderamend/* \
        /var/lib/atrium/jails/moderamend/*/* \
        /var/lib/atrium/jails/moderamend/*/*/* \
        /var/lib/atrium/jails/memfed/* \
        /var/lib/atrium/jails/memfed/*/* \
        /var/lib/atrium/jails/app-gm-*/* \
        /var/lib/atrium/jails/app-gm-*/*/* \
        /var/lib/atrium/jails/app-org-atrium-forum-wm/* \
        /var/lib/atrium/jails/app-org-atrium-forum-wm/*/* \
        /var/db/atrium/fabrica/gm1/root/* \
        /var/db/atrium/fabrica/gm1/root/*/*
    do
        [ -d "$m" ] && umount -f "$m" 2>/dev/null || true
    done
    if [ -n "$EG_EPAIR_A" ]; then
        ifconfig "$EG_EPAIR_A" destroy 2>/dev/null || true
    fi
    rm -rf /var/lib/atrium/jails/app-gm-reused
}
trap cleanup_guest EXIT

now_ms() {
    /usr/local/bin/gm-adv-helper --now-ms
}

poll_stutter_inactive() {
    max_checks="$1"
    t0=$(now_ms)
    i=0
    while [ "$i" -lt "$max_checks" ]; do
        /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-poll.log" 2>&1 || true
        if grep -q '"reachable":true' "$LOGS/stutter-poll.log" \
           && grep -q '"active":false' "$LOGS/stutter-poll.log"; then
            t1=$(now_ms)
            echo "$((t1 - t0))"
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

poll_stutter_active() {
    max_checks="$1"
    i=0
    while [ "$i" -lt "$max_checks" ]; do
        /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-poll.log" 2>&1 || true
        if grep -q '"reachable":true' "$LOGS/stutter-poll.log" \
           && grep -q '"active":true' "$LOGS/stutter-poll.log"; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

# Check 1: Booted ATRIUM + Laminar + racct=1 + /dev/pressure
KIDENT="$(sysctl -n kern.ident 2>/dev/null || echo unknown)"
KVER="$(sysctl -n kern.version 2>/dev/null || echo unknown)"
SCHED="$(sysctl -n kern.sched.name 2>/dev/null || echo unknown)"
RACCT="$(sysctl -n kern.racct.enable 2>/dev/null || echo unknown)"
if [ "$KIDENT" = "ATRIUM" ] && printf '%s\n' "$KVER" | grep -qF "$EXPECTED_IDENT" \
   && [ "$SCHED" = "Laminar" ] && [ "$RACCT" = "1" ] && [ -c /dev/pressure ]; then
    ok_step atrium_laminar_racct_live "kern.ident=$KIDENT sched=$SCHED racct=$RACCT /dev/pressure present ($EXPECTED_IDENT)"
else
    fail_step atrium_laminar_racct_live "ident=$KIDENT sched=$SCHED racct=$RACCT expected=[$EXPECTED_IDENT] ver=[$KVER] pressure=$(ls -l /dev/pressure 2>/dev/null || echo missing)"
fi

# Install binaries & policies
install -m 0755 "$W/atrium-moderamend" /usr/local/bin/atrium-moderamend
install -m 0755 "$W/atrium-memfed" /usr/local/bin/atrium-memfed
install -m 0755 "$W/atrium-stutter" /usr/local/bin/atrium-stutter
install -m 0755 "$W/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 "$W/portcullisd" /usr/local/bin/portcullisd
install -m 0755 "$W/atrium-portcullisd-bootstrap" /usr/local/bin/atrium-portcullisd-bootstrap
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/gm-rctl-dn-probe
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/atrium-gm-sleeper
install -m 0755 "$W/gm-adv-helper" /usr/local/bin/gm-adv-helper

cp "$W/etc/jaild.policy.toml" /etc/atrium/jaild.policy.toml
if ! grep -q '^\[resource_control\]' /etc/atrium/jaild.policy.toml; then
    printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> /etc/atrium/jaild.policy.toml
fi
chmod 0644 /etc/atrium/jaild.policy.toml
install -m 0644 "$W/etc/atrium.pf" /usr/local/etc/atrium/pf.conf

install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /etc/devfs.rules
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >"$LOGS/devfs-init.log" 2>&1 || true

if [ -z "$(devfs rule -s 22 show 2>/dev/null)" ]; then
    devfs rule -s 22 add include 1 >>"$LOGS/devfs-init.log" 2>&1 || true
    for node in null zero random urandom 'pts/*' pty fd 'fd/*'; do
        devfs rule -s 22 add path "$node" unhide >>"$LOGS/devfs-init.log" 2>&1 || true
    done
fi

kldstat -q -m nullfs || kldload nullfs >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m tmpfs || kldload tmpfs >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m pf || kldload pf >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m dummynet || kldload dummynet >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m if_epair || kldload if_epair >>"$LOGS/kmod.log" 2>&1 || true
sysctl -w net.inet.ip.forwarding=1 >>"$LOGS/kmod.log" 2>&1 || true
EG_EPAIR_A="$(ifconfig epair create)"
ifconfig "$EG_EPAIR_A" description gmadv_egress inet 192.0.2.1/30 up group atrium_egress >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -e >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -f /usr/local/etc/atrium/pf.conf >>"$LOGS/pf-setup.log" 2>&1 || true

# Check 2: Commission BOTH _moderamen (65059) and _memfed (50091) cleanly with devfs 20 + 34
rm -f /etc/atrium/services.d/*.toml
mkdir -p /var/lib/atrium/jails/frescod /var/lib/atrium/jails/choragusd
sh "$W/scripts/moderamen-service.sh" \
    "$W/atrium-moderamend" "$W/atrium-stutter" \
    "$W/moderamen/etc/services.d/60-atrium-moderamend.toml" >"$LOGS/service-moderamen.log" 2>&1
SVC_MOD_RC=$?

pw groupshow _memfed >/dev/null 2>&1 || pw groupadd _memfed -g 50091
pw usershow _memfed >/dev/null 2>&1 || pw useradd _memfed -u 50091 -g 50091 -d /nonexistent -s /usr/sbin/nologin
install -d -o _memfed -g _memfed -m 0755 /var/run/atrium/memfed
install -m 0644 "$W/memfed/etc/services.d/51-atrium-memfed.toml" /etc/atrium/services.d/51-atrium-memfed.toml
for mp in dev libexec lib usr/lib usr/local/lib usr/local/bin atrium/sockets var/run/atrium/memfed; do
    install -d -m 0755 "/var/lib/atrium/jails/memfed/$mp"
done

/usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1
CP_RC=$?
devfs rule -s 20 show >"$LOGS/devfs-20.log" 2>&1
D20_RC=$?
devfs rule -s 34 show >"$LOGS/devfs-34.log" 2>&1
D34_RC=$?
SVC_COUNT="$(find /etc/atrium/services.d -maxdepth 1 -name '*.toml' | wc -l | tr -d ' ')"

if [ "$SVC_MOD_RC" -eq 0 ] && [ "$CP_RC" -eq 0 ] && [ "$D20_RC" -eq 0 ] && [ "$D34_RC" -eq 0 ] \
   && [ "$(id -u _moderamen 2>/dev/null || echo X)" = "65059" ] \
   && [ "$(id -u _memfed 2>/dev/null || echo X)" = "50091" ] \
   && [ "$SVC_COUNT" = "2" ] \
   && grep -q 'pressure' "$LOGS/devfs-20.log" \
   && grep -q 'laminar-ctl' "$LOGS/devfs-34.log"; then
    ok_step devfs_and_services_commissioned "devfs 20 (/dev/pressure) + 34 (laminar-ctl) + _moderamen(65059) + _memfed(50091) commissioned"
else
    fail_step devfs_and_services_commissioned "mod_rc=$SVC_MOD_RC cp=$CP_RC d20=$D20_RC d34=$D34_RC svc=$SVC_COUNT"
fi

# Prepare app-registry, seat, Curia config, sockets, child jails, and daemons
REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
MEM_SOCK="/var/run/atrium/memfed/memfed-ctl.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.gm-u0
50012 alice org.atrium.gm-u2
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$MEM_SOCK" "$PORT_SOCK" /atrium/sockets/portcullis.sock "$JAILD_SOCK" "$JAILD_STATE"

cat > /var/db/atrium/alice/game-mode.toml <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false
EOF
chmod 0644 /var/db/atrium/alice/game-mode.toml

pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin
chown _fabrica:_fabrica /var/db/atrium/fabrica/gm1/work

for j in app-org-atrium-forum-wm app-gm-u0 app-gm-u2; do
    mkdir -p "/var/lib/atrium/jails/$j/lib" "/var/lib/atrium/jails/$j/libexec" \
        "/var/lib/atrium/jails/$j/usr/lib" "/var/lib/atrium/jails/$j/usr/local/bin" \
        "/var/lib/atrium/jails/$j/dev"
done
for j in app-gm-u0 app-gm-u2 app-org-atrium-forum-wm system-fabrica-gm1 app-gm-reused; do
    rctl -r "jail:$j" >/dev/null 2>&1 || true
done

/usr/local/bin/atrium-jaild serve \
    --policy /etc/atrium/jaild.policy.toml \
    --socket "$JAILD_SOCK" \
    --state "$JAILD_STATE" >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
i=0
while [ $i -lt 80 ] && [ ! -S "$JAILD_SOCK" ]; do
    sleep 0.1
    i=$((i + 1))
done

# Run portcullisd on default SERVICE_SOCKET_PATH so it ALSO creates
# /atrium/sockets/portcullis.sock symlink needed inside memfed's jail.
/usr/local/bin/portcullisd >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
i=0
while [ $i -lt 80 ] && [ ! -S "$PORT_SOCK" ]; do
    sleep 0.1
    i=$((i + 1))
done
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

rm -f "$W/jails.json" "$W/jails.ready"
/usr/local/bin/gm-rctl-dn-probe --setup-jails "$W/jails.json" "$W/jails.ready" >"$LOGS/setup-jails.log" 2>&1 &
SETUP_PID=$!
i=0
while [ $i -lt 100 ] && [ ! -f "$W/jails.ready" ]; do
    sleep 0.1
    i=$((i + 1))
done

# Clear memfed log before starting bootstrap
rm -f /var/log/atrium/atrium-memfed.log /var/log/atrium/atrium-moderamend.log
/usr/local/bin/atrium-portcullisd-bootstrap \
    --socket "$JAILD_SOCK" \
    --volumes-socket "" \
    --services-dir /etc/atrium/services.d \
    >"$LOGS/bootstrap.log" 2>&1 &
BOOT_PID=$!

MOD_JID=""
MEM_JID=""
MOD_PID=""
MEM_PID=""
i=0
while [ $i -lt 120 ]; do
    MOD_JID="$(jls -j atrium-moderamend jid 2>/dev/null || true)"
    MEM_JID="$(jls -j atrium-memfed jid 2>/dev/null || true)"
    if [ -n "$MOD_JID" ] && [ -n "$MEM_JID" ] && [ -S "$WM_SOCK" ] && [ -S "$ST_SOCK" ] && [ -S "$MEM_SOCK" ]; then
        MOD_PID="$(pgrep -j "$MOD_JID" -n atrium-moderamend 2>/dev/null || true)"
        MEM_PID="$(pgrep -j "$MEM_JID" -n atrium-memfed 2>/dev/null || true)"
        if [ -n "$MOD_PID" ] && [ -n "$MEM_PID" ]; then
            break
        fi
    fi
    sleep 0.15
    i=$((i + 1))
done

MOD_IDS="$(ps -o uid= -o gid= -o jid= -p "${MOD_PID:-0}" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
MEM_IDS="$(ps -o uid= -o gid= -o jid= -p "${MEM_PID:-0}" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"

# Check 3: Verify cross-jail moderamend -> memfed-ctl.sock live tier-weight update
CROSS_MEM_OK=0
if [ -n "$MOD_PID" ] && [ -n "$MEM_PID" ] \
   && [ "$MOD_IDS" = "65059 65059 $MOD_JID" ] \
   && [ "$MEM_IDS" = "50091 50091 $MEM_JID" ]; then
    rm -f "$LOGS/lease-cross.ready"
    /usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 1 "$LOGS/lease-cross.ready" >"$LOGS/lease-cross.log" 2>&1 &
    LEASE_PID=$!
    if poll_stutter_active 60; then
        i=0
        while [ $i -lt 60 ]; do
            if grep -q 'app-gm-u0' /var/log/atrium/atrium-memfed.log 2>/dev/null \
               && grep -E 'app-gm-u0[[:space:]]+w=10([[:space:]]|$)' /var/log/atrium/atrium-memfed.log 2>/dev/null \
               && grep -E 'app-gm-u2[[:space:]]+w=0\.25([[:space:]]|$)' /var/log/atrium/atrium-memfed.log 2>/dev/null; then
                CROSS_MEM_OK=1
                break
            fi
            sleep 0.1
            i=$((i + 1))
        done
    fi
    kill "$LEASE_PID" 2>/dev/null || true
    wait "$LEASE_PID" 2>/dev/null || true
    LEASE_PID=""
    poll_stutter_inactive 40 >/dev/null || true
fi

if [ "$CROSS_MEM_OK" -eq 1 ]; then
    ok_step dual_jails_and_cross_jail_memfed "dual jails live (moderamend jid=$MOD_JID uid=65059, memfed jid=$MEM_JID uid=50091) + cross-jail memfed-ctl.sock weights applied (u0 w=10, u2 w=0.25)"
else
    fail_step dual_jails_and_cross_jail_memfed "mod=($MOD_IDS vs $MOD_JID) mem=($MEM_IDS vs $MEM_JID) cross=$CROSS_MEM_OK (see bootstrap.log, atrium-memfed.log)"
fi

# Check 4 (Adversarial Check A): Status-socket Slow-Reader DoS (32 slow subscribers + burst)
ADV_A_OUT="$(/usr/local/bin/gm-adv-helper --adv-status-burst "$WM_SOCK" "$ST_SOCK" 50010 32 200 2>&1)"
ADV_A_RC=$?
printf '%s\n' "$ADV_A_OUT" > "$LOGS/adv-check-a.log"
T_ST0=$(now_ms)
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-after-a.log" 2>&1
ST_A_RC=$?
T_ST1=$(now_ms)
ST_A_MS=$((T_ST1 - T_ST0))

if [ "$ADV_A_RC" -eq 0 ] && [ "$ST_A_RC" -eq 0 ] && [ "$ST_A_MS" -lt 500 ] \
   && printf '%s\n' "$ADV_A_OUT" | grep -q 'dropped=32/32' \
   && grep -q '"reachable":true' "$LOGS/stutter-after-a.log" \
   && grep -q '"active":false' "$LOGS/stutter-after-a.log"; then
    ok_step adv_check_a_slow_status_subscribers "32 slow subscribers dropped cleanly ($ADV_A_OUT); atrium-stutter=${ST_A_MS}ms (<500ms)"
else
    fail_step adv_check_a_slow_status_subscribers "rc=$ADV_A_RC st_rc=$ST_A_RC st_ms=$ST_A_MS out=[$ADV_A_OUT]"
fi

# Check 5 (Adversarial Check B1): Seat lock (alice -> session-locked) + Person-B takeover (bob)
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK"
rm -f "$LOGS/lease-b1a.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 11 "$LOGS/lease-b1a.ready" >"$LOGS/lease-b1a.log" 2>&1 &
LEASE_PID=$!
B1A_OK=0
B1A_MS="fail"
if poll_stutter_active 60; then
    printf 'alice\n' > "$LOCK"
    chmod 0644 "$LOCK"
    if B1A_MS="$(poll_stutter_inactive 20)"; then
        B1A_OK=1
    fi
fi
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""
rm -f "$LOCK"

rm -f "$LOGS/lease-b1b.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 12 "$LOGS/lease-b1b.ready" >"$LOGS/lease-b1b.log" 2>&1 &
LEASE_PID=$!
B1B_OK=0
B1B_MS="fail"
if poll_stutter_active 60; then
    printf 'bob\n' > "$SEAT"
    chmod 0644 "$SEAT"
    if B1B_MS="$(poll_stutter_inactive 20)"; then
        B1B_OK=1
    fi
fi
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""

if [ "$B1A_OK" -eq 1 ] && [ "$B1B_OK" -eq 1 ] && [ "$B1A_MS" -lt 1000 ] && [ "$B1B_MS" -lt 1000 ]; then
    ok_step adv_check_b1_seat_lock_and_user_takeover "seat session-locked revoked in ${B1A_MS}ms (<1s); Person-B (bob) takeover revoked in ${B1B_MS}ms (<1s)"
else
    fail_step adv_check_b1_seat_lock_and_user_takeover "b1a_ok=$B1A_OK (${B1A_MS}ms) b1b_ok=$B1B_OK (${B1B_MS}ms)"
fi

# Check 6 (Adversarial Check B2): Symlink + FIFO on session-locked fail closed non-blockingly
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK"

rm -f "$LOGS/lease-b2a.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 13 "$LOGS/lease-b2a.ready" >"$LOGS/lease-b2a.log" 2>&1 &
LEASE_PID=$!
B2A_OK=0
B2A_MS="fail"
if poll_stutter_active 60; then
    ln -s /etc/passwd "$LOCK"
    if B2A_MS="$(poll_stutter_inactive 20)"; then
        B2A_OK=1
    fi
fi
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""
rm -f "$LOCK"

rm -f "$LOGS/lease-b2b.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 14 "$LOGS/lease-b2b.ready" >"$LOGS/lease-b2b.log" 2>&1 &
LEASE_PID=$!
B2B_OK=0
B2B_MS="fail"
ST_B2B_MS=9999
if poll_stutter_active 60; then
    mkfifo -m 0644 "$LOCK"
    if B2B_MS="$(poll_stutter_inactive 20)"; then
        T_B0=$(now_ms)
        /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-after-fifo.log" 2>&1
        if [ $? -eq 0 ] && grep -q '"reachable":true' "$LOGS/stutter-after-fifo.log"; then
            T_B1=$(now_ms)
            ST_B2B_MS=$((T_B1 - T_B0))
            B2B_OK=1
        fi
    fi
fi
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""
rm -f "$LOCK"

if [ "$B2A_OK" -eq 1 ] && [ "$B2B_OK" -eq 1 ] \
   && [ "$B2A_MS" -lt 1000 ] && [ "$B2B_MS" -lt 1000 ] && [ "$ST_B2B_MS" -lt 500 ]; then
    ok_step adv_check_b2_symlink_and_fifo_session_locked "symlink failed closed in ${B2A_MS}ms; FIFO failed closed non-blockingly in ${B2B_MS}ms (atrium-stutter=${ST_B2B_MS}ms)"
else
    fail_step adv_check_b2_symlink_and_fifo_session_locked "b2a=$B2A_OK (${B2A_MS}ms) b2b=$B2B_OK (${B2B_MS}ms) stutter_ms=$ST_B2B_MS"
fi

# Check 7 (Adversarial Check C): Stale jail_gen JID-Reuse TOCTOU
for sub in lib libexec usr/lib usr/local/bin dev; do
    mkdir -p "/var/lib/atrium/jails/app-gm-reused/$sub"
done
ADV_C_OUT="$(/usr/local/bin/gm-adv-helper --adv-stale-gen "$JAILD_SOCK" "$PORT_SOCK" 2>&1)"
ADV_C_RC=$?
printf '%s\n' "$ADV_C_OUT" > "$LOGS/adv-check-c.log"
if [ "$ADV_C_RC" -eq 0 ] && printf '%s\n' "$ADV_C_OUT" | grep -q 'rctl.stale_generation'; then
    ok_step adv_check_c_stale_jail_gen_toctou "reused app-gm-reused stale jail_gen rejected & fresh jail_gen accepted ($ADV_C_OUT)"
else
    fail_step adv_check_c_stale_jail_gen_toctou "rc=$ADV_C_RC out=[$ADV_C_OUT]"
fi

# Check 8: Zero kernel panics / KASSERTs / Laminar WITNESS LORs in dmesg
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && awk '/lock order reversal/{flag=1} flag{buf=buf $0 "\n"; if (/^$/){if (buf ~ /laminar|pressure/) bad=1; buf=""; flag=0}} END{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics_and_witness "zero kernel panics, KASSERTs, or laminar/pressure WITNESS LORs in dmesg"
else
    fail_step zero_kernel_panics_and_witness "kernel panic, KASSERT, or laminar/pressure WITNESS LOR detected in dmesg"
fi

# Check 9: Zero daemon panics (including per-jail stdio logs under /var/log/atrium)
cp /var/log/atrium/*.log "$LOGS"/ 2>/dev/null || true
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across jaild, portcullisd, bootstrap, moderamend, memfed, and probes"
else
    fail_step zero_daemon_panics "panic detected in daemon/probe logs"
fi

# Check 10: Clean guest teardown
cleanup_guest
trap - EXIT
LEFT_JAILS="$(jls name 2>/dev/null | grep -E '^(atrium-moderamend|atrium-memfed|app-gm-|app-org-atrium-forum-wm|system-fabrica-gm1|app-gm-reused)$' || true)"
if [ -z "$LEFT_JAILS" ]; then
    ok_step guest_teardown_clean "bootstrap, dual jails, child jails, mounts, and epair torn down cleanly"
else
    fail_step guest_teardown_clean "leftover jails: $LEFT_JAILS"
fi
'''

with tempfile.TemporaryDirectory(prefix="gm-adv-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        kdst = os.path.join(td, "kernel")
        shutil.copy2(KERNEL_BIN, kdst)
        subprocess.run([LLVM_STRIP, "--strip-debug", kdst], check=True)
        tf.add(kdst, arcname="kernel")
        for arcname, hostpath in KMOD_FILES:
            dst = os.path.join(td, os.path.basename(arcname))
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath, mode in STAGE_FILES:
            dst = os.path.join(td, os.path.basename(arcname))
            shutil.copy2(hostpath, dst)
            os.chmod(dst, mode)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-adversarial.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-adversarial.sh")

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
boot_ok = False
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

        # Boot 1: extract stage tar, install ATRIUM kernel + enable Laminar + racct=1, nextboot, reboot
        send_cmd(proc, reader, "rm -rf /opt/gm-adv && install -d -m 0755 /opt/gm-adv", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-adv; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.laminar && "
            "cp /opt/gm-adv/kernel /boot/kernel.laminar/kernel && "
            "cp /opt/gm-adv/kmods/*.ko /boot/kernel.laminar/ && "
            "chmod 555 /boot/kernel.laminar/kernel /boot/kernel.laminar/*.ko && "
            "kldxref /boot/kernel.laminar && "
            "(grep -q '^kern.sched.name=' /boot/loader.conf || printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf) && "
            "(grep -q '^kern.racct.enable=' /boot/loader.conf || printf 'kern.racct.enable=\"1\"\\n' >> /boot/loader.conf) && "
            "nextboot -k kernel.laminar && echo NEXTBOOT_OK",
            "NB", 120,
        )
        if "NEXTBOOT_OK" not in nb:
            raise RuntimeError(f"Boot 1 nextboot setup failed: {nb.strip()}")

        p_reb = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p2)
        boot_ok = True

        # Boot 2: run live adversarial tests and pack evidence tar
        qident = shlex.quote(EXPECTED_IDENT)
        send_cmd(proc, reader, f"sh /opt/gm-adv/run-adversarial.sh {qident}; echo ADV_DONE=$?", "ADV", 420)
        send_cmd(proc, reader, "(cd /opt/gm-adv && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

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
    rf.write(f"stage_and_boot2\t{0 if boot_ok else 1}\tstage tar extracted, Boot 1 -> Boot 2 ATRIUM+Laminar reboot, guest checks finished\n")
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
