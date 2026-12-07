#!/bin/sh
# peregrinus-vm-gate.sh: Track A + Track B + Track C + Track D end-to-end Vaahana VM gate for
# Peregrinus on FreeBSD 16 (aarch64 HVF).
#
# Verifies:
#   1. Host cross-builds (with `--features vaahana-engine`) + x86_64 Linux static
#      ELFs + freestanding Windows x86_64 PE32+ binaries (`win-x64-cli.exe`, `win-x64-gui.exe`).
#   2. Host ELF contract (`libperegrinus.so.1` < 32 MiB, DT_SONAME == libperegrinus.so.1,
#      no PT_INTERP, zero Liberation/Selawik/OFL/hidapi strings on stripped binary;
#      `launch` DT_NEEDED == libperegrinus.so.1).
#   3. Guest FreeBSD 16 kernel `sysfil` availability (nextboot ATRIUM_KERNEL if
#      base.raw lacks `security.jail.param.sysfil.mode`).
#   4. Guest `readelf -d` / `ldd` dynamic link resolution of `/usr/lib/libperegrinus.so.1`.
#   5. Opifex `kind = "runtime"` packing, signing, archiving, and unpacking for
#      `org.atrium.runtime.peregrinus` + `.insula` app bundles via `peregrinus-pack`
#      and `opifex`.
#   6. `launch` CLI mode under `jail-sysfil mode=2` (`etc/jaild.policy.toml` `app`
#      profile): exact stdout, exit code, local write, `sysfil.denied == 0`,
#      plus negative `sysfil` enforcement (`EPERM` + `sysfil.denied > 0`).
#   7. Real `frescod` + `tabulad` startup inside VM (`FRESCOD_SPLIT=0`,
#      `FRESCOD_RENDERER=compute`, `FRESCOD_INPUT_SOCK`, `FRESCOD_INJECT_ACTIVATION=1`).
#   8. `launch` GUI mode against real `frescod`: Path A window creation, RGBA
#      slot upload, dirty-rect damage present, 2 FEN1 ACKs, `sysfil mode=2`.
#   9. `> 16 MiB` (`2560x2048` = 20 MiB) BGRA->RGBA horizontal-band tiled frame
#      upload against real `frescod` without exceeding `aqueduct::MAX_PAYLOAD`.
#  10. HID key round-trip against real `frescod` (`KEY 0x04 1 0x02` -> Shift+'a'
#      -> `peregrinus-input` `VK=0x41`, `'A'`).
#  11. Tabula clipboard gating against real `frescod` + `tabulad`: refusal
#      without gesture token, success with active focused token, single-use
#      consumption, and paste-back round-trip.
#  12. Track B: Opifex `target = "linux-x86_64"` + `guest/rootfs.tar` `.insula`
#      pack/verify/unarchive for CLI & GUI bundles (zero Opifex ELF relaxation).
#  13. Track B: real Linux `x86_64` static CLI ELF (`linux-x64-cli.elf` inside
#      `guest/rootfs.tar`) through `launch` -> `libperegrinus.so.1` -> Vaahana
#      x86-64->arm64 JIT under `jail-sysfil mode=2`: ALU + SSE2 + `getpid`/
#      `clock_gettime`/`getrandom`/`openat`, `sysfil.denied == 0`, exit `42`.
#  14. Track B: real Linux `x86_64` static GUI ELF (`linux-x64-gui.elf` inside
#      `guest/rootfs.tar`) through `launch` -> `libperegrinus.so.1` -> Vaahana JIT
#      + `peregrinus-bridge` -> real `frescod` under `jail-sysfil mode=2`: live
#      `FEN1` upload, `ACK` (`0x81`), live HID `INPUT` (`0x82`) key delivery,
#      `sysfil.denied == 0`, clean exit `0`.
#  15. Track C: Opifex `target = "windows-x86_64"` + `guest/app.exe` `.insula`
#      pack/verify/unarchive for Windows x86_64 PE32+ CLI & GUI bundles (no `rootfs.tar`).
#  16. Track C: real Windows `x86_64` PE32+ CLI (`win-x64-cli.exe`) through
#      `launch` -> `libperegrinus.so.1` -> Vaahana JIT under `jail-sysfil mode=2`
#      + `PEREGRINUS_THEME=atrium-dark`: `VirtualAlloc` + `VirtualProtect`,
#      `GetSysColor(15) == 0x002e2822`, `sysfil.denied == 0`, exit `42`.
#  17. Track C: real Windows `x86_64` PE32+ GUI (`win-x64-gui.exe`) through
#      `launch` -> `libperegrinus.so.1` -> Vaahana JIT + `peregrinus-bridge` ->
#      real `frescod` under `jail-sysfil mode=2`: `WM_PAINT` + `BeginPaint`/
#      `FillRect`/`EndPaint`, live HID `KEY 0x04 1 0x02` -> `WM_KEYDOWN` `vk=0x41`,
#      `sysfil.denied == 0`, clean exit `0`.
#  18. Track D (Check 21): `peregrinus-wrap` (Capsicum-confined `peregrinus-wrap-inspect`)
#      on standalone PE32+ (`win-x64-cli.exe`) + Deflate `.zip` (`win-x64-gui.zip`),
#      refusing hostile traversal `.zip` (`../escape.exe`), and verifying local
#      `local-wrap.pub.pem` vs `plat.pub.pem` key separation.
#  19. Track D (Check 22): `peregrinus-pack --isolation worker` + `opifex unarchive`:
#      `isolation = "worker"`, `[[workers]]`, executable `bin/vaahana-worker` with
#      `DT_NEEDED == libperegrinus.so.1`.
#  20. Track D (Check 23): two-process worker isolation (`pg_d_parent` + zero-socket
#      `pg_d_worker` via `worker-broker`) running `win-x64-gui.exe` against real
#      `frescod`: `WM_PAINT` + live HID `KEY` -> `WM_KEYDOWN vk=0x41`, both jails
#      `sysfil.mode=2, sysfil.denied=0`.
#  21. Track D (Check 24): two-process Capsicum worker confinement
#      (`PEREGRINUS_ENGINE=mock`, `pg_d_cap_parent` + zero-socket `pg_d_cap_worker`
#      entering `cap_enter()`): clean `FEN1` round-trip, both jails `sysfil.mode=2,
#      sysfil.denied=0`.
#  22. Guest non-interference (`dmesg` panics/traps = 0, daemons healthy).
#  23. Clean `PSCI SYSTEM_OFF` poweroff.
#  24. Disposable `.raw` disk cleanup via `scripts/disposable-vm-cleanup.py`.
#
# Usage:
#   sh scripts/peregrinus-vm-gate.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   ATRIUM_KERNEL   default: $HOME/atrium-vm/klp-obj/.../ATRIUM-NODEBUG/kernel
#   SYSROOT         default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/peregrinus-vm-gate
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,43p' "$0"
            exit 0
            ;;
        *)
            printf 'peregrinus-vm-gate: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

RUST_TARGET="aarch64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
DEFAULT_KLP_KERN="$HOME/atrium-vm/klp-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG/kernel"
if [ -n "${ATRIUM_KERNEL:-}" ]; then
    :
elif [ -f "$DEFAULT_KLP_KERN" ]; then
    ATRIUM_KERNEL="$DEFAULT_KLP_KERN"
else
    ATRIUM_KERNEL="$HOME/atrium-vm/a5-kern/kernel/kernel"
fi
ATRIUM_NULLFS_KO="${ATRIUM_NULLFS_KO:-$HOME/atrium-vm/klp-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG/modules/Users/girivs/src/bsd/freebsd-src/usr/src/sys/modules/nullfs/nullfs.ko}"
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/peregrinus-vm-gate}"

LLVM_READELF="${LLVM_READELF:-/opt/homebrew/opt/llvm/bin/llvm-readelf}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
LLVM_CLANG="${LLVM_CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_DLLTOOL="${LLVM_DLLTOOL:-/opt/homebrew/opt/llvm/bin/llvm-dlltool}"
LLD_LINK="${LLD_LINK:-/opt/homebrew/bin/lld-link}"
POL="$ROOT/etc/jaild.policy.toml"

LIB_BIN="$ROOT/peregrinus/peregrinus-runtime/target/$RUST_TARGET/release/libperegrinus.so.1"
LAUNCH_BIN="$ROOT/peregrinus/peregrinus-launch/target/$RUST_TARGET/release/launch"
VA_WORKER_BIN="$ROOT/peregrinus/peregrinus-launch/target/$RUST_TARGET/release/vaahana-worker"
WRAP_BIN="$ROOT/peregrinus/peregrinus-wrap/target/$RUST_TARGET/release/peregrinus-wrap"
WRAP_INSPECT_BIN="$ROOT/peregrinus/peregrinus-wrap/target/$RUST_TARGET/release/peregrinus-wrap-inspect"
PACK_BIN="$ROOT/peregrinus/peregrinus-pack/target/$RUST_TARGET/release/peregrinus-pack"
MOCK_GUEST_BIN="$ROOT/peregrinus/peregrinus-bridge/target/$RUST_TARGET/release/peregrinus-mock-guest"
OPIFEX_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/opifex"
TABULAD_BIN="$ROOT/tabula/target/$RUST_TARGET/release/tabulad"
FRESCOD_BIN="${FRESCOD_BIN:-$ROOT/frescod/target/$RUST_TARGET/release/frescod}"

# 24 checks (11 Track A + 3 Track B + 3 Track C + 4 Track D + 3 teardown):
#   1  prerequisites + cross-builds (--features vaahana-engine) + x86_64 Linux ELFs + Windows PE32+ binaries
#   2  host ELF contract (libperegrinus.so.1 < 32 MiB, DT_SONAME, zero OFL/Selawik/hidapi on stripped lib, launch + vaahana-worker DT_NEEDED)
#   3  guest kernel sysfil availability
#   4  guest readelf/ldd verification of /usr/lib/libperegrinus.so.1
#   5  opifex runtime pack/verify/unarchive (org.atrium.runtime.peregrinus + .insula)
#   6  launch CLI mode under jail-sysfil mode=2 (positive + EPERM negative)
#   7  frescod + tabulad startup inside VM
#   8  launch GUI mode against real frescod (Path A window, RGBA, damage present)
#   9  > 16 MiB (20 MiB) tiled frame upload against real frescod
#  10  HID key round-trip against real frescod
#  11  Tabula clipboard refusal without token vs success with active token
#  12  Track B: Opifex linux-x86_64 + guest/rootfs.tar .insula pack/verify/unarchive
#  13  Track B: linux-x64-cli.elf (guest/rootfs.tar) Vaahana JIT + sysfil mode=2
#  14  Track B: linux-x64-gui.elf (guest/rootfs.tar) Vaahana JIT + FEN1 + frescod HID
#  15  Track C: Opifex windows-x86_64 + guest/app.exe .insula pack/verify/unarchive
#  16  Track C: win-x64-cli.exe Vaahana JIT + Atrium Dark theme + sysfil mode=2
#  17  Track C: win-x64-gui.exe Vaahana JIT + FEN1 + frescod HID + sysfil mode=2
#  18  Track D (Check 21): peregrinus-wrap PE32+ + Deflate .zip + traversal refusal + local-wrap key separation
#  19  Track D (Check 22): peregrinus-pack --isolation worker + [[workers]] + vaahana-worker DT_NEEDED
#  20  Track D (Check 23): two-process worker win-x64-gui.exe + frescod + HID + sysfil mode=2
#  21  Track D (Check 24): two-process Capsicum worker confinement (mock GUI + cap_enter + sysfil mode=2)
#  22  guest non-interference (dmesg panics/traps=0, daemons healthy)
#  23  clean PSCI SYSTEM_OFF poweroff
#  24  disposable .raw cleanup via disposable-vm-cleanup.py
gate_begin peregrinus-vm-gate 24

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$ATRIUM_KERNEL" ] || gate_abort "ATRIUM_KERNEL missing: $ATRIUM_KERNEL"
[ -f "$ATRIUM_NULLFS_KO" ] || gate_abort "ATRIUM_NULLFS_KO missing: $ATRIUM_NULLFS_KO"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$LLVM_READELF" ] && [ -x "$LLVM_STRIP" ] && [ -x "$LLVM_CLANG" ] \
    && [ -x "$LLVM_DLLTOOL" ] && [ -x "$LLD_LINK" ] \
    || gate_abort "llvm-readelf/llvm-strip/clang/llvm-dlltool/lld-link missing"
[ -f "$POL" ] || gate_abort "jaild policy missing: $POL"
[ -f "$ROOT/scripts/sysfil/resolve-profile.py" ] || gate_abort "resolve-profile.py missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"

WORK_DIR="$EVIDENCE_DIR/work"
PROBE_DIR="$WORK_DIR/vm-probe"
mkdir -p "$EVIDENCE_DIR" "$PROBE_DIR/src"

cat > "$PROBE_DIR/Cargo.toml" <<EOF
[package]
name = "peregrinus-vm-probe"
version = "0.1.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
fresco-client = { path = "$ROOT/fresco-client" }
fresco-protocol = { path = "$ROOT/fresco-protocol" }
libc = "0.2"
peregrinus-bridge = { path = "$ROOT/peregrinus/peregrinus-bridge" }
peregrinus-input = { path = "$ROOT/peregrinus/peregrinus-input" }
peregrinus-manifest = { path = "$ROOT/peregrinus/peregrinus-manifest" }
peregrinus-wire = { path = "$ROOT/peregrinus/peregrinus-wire" }
portcullis-ipc = { path = "$ROOT/portcullis/portcullis-ipc" }
portcullis-sig = { path = "$ROOT/portcullis/portcullis-sig" }
serde_json = "1"
EOF

cat > "$PROBE_DIR/src/main.rs" <<'RS'
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fresco_client::Connection as FrescoConn;
use fresco_protocol::{focus_cause, WmDeclareLayoutPayload, WmRect, WmSlot};
use peregrinus_bridge::{
    run_mock_guest_on_stream, ClipboardOutcome, FrescoBridge, FrescoBridgeConfig,
    MockGuestScenario, SliceGuestMemory, TabulaClient,
};
use peregrinus_wire::{
    Ack, FrameBegin, GuestMessage, GuestSgSeg, HostMessage, PixelFormat, ShmSurfaceDesc,
    WindowHeader, FEATURE_SHM_SURFACE,
};

fn send_inject(inject_sock: &str, cmds: &[&str]) -> Result<(), String> {
    let mut s = UnixStream::connect(inject_sock).map_err(|e| format!("connect {inject_sock}: {e}"))?;
    for c in cmds {
        writeln!(s, "{c}").map_err(|e| format!("write inject {c}: {e}"))?;
    }
    s.flush().map_err(|e| format!("flush inject: {e}"))?;
    Ok(())
}

fn cmd_sysfil_deny() -> Result<(), String> {
    // Both AF_ROUTE sockets (EAFNOSUPPORT) and ptrace(PT_TRACE_ME) (ENOSYS)
    // are forbidden in [sysfil.profiles.app] (matching scripts/sysfil/sysfil-enforce-test.c).
    // SAFETY: direct libc syscall probes with valid arguments; checks errno.
    let sock_rc = unsafe { libc::socket(libc::AF_ROUTE, libc::SOCK_RAW, 0) };
    let sock_err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if sock_rc >= 0 {
        unsafe { libc::close(sock_rc) };
        return Err("AF_ROUTE socket unexpectedly succeeded under sysfil".into());
    }
    if sock_err != libc::EAFNOSUPPORT {
        return Err(format!("AF_ROUTE expected EAFNOSUPPORT ({}), got {sock_err}", libc::EAFNOSUPPORT));
    }

    // SAFETY: ptrace(PT_TRACE_ME, 0, NULL, 0) is rejected by sysfil with ENOSYS.
    let pt_rc = unsafe { libc::ptrace(libc::PT_TRACE_ME, 0, std::ptr::null_mut(), 0) };
    let pt_err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if pt_rc == 0 {
        return Err("ptrace unexpectedly succeeded under sysfil".into());
    }
    if pt_err != libc::ENOSYS {
        return Err(format!("ptrace expected ENOSYS ({}), got {pt_err}", libc::ENOSYS));
    }
    println!("sysfil-deny ok: AF_ROUTE=EAFNOSUPPORT ptrace=ENOSYS");
    Ok(())
}

fn cmd_tiled() -> Result<(), String> {
    let width = 2560u32;
    let height = 2048u32;
    let total = (width as usize) * (height as usize) * 4;
    let mut backing = vec![0u8; total];
    for (i, px) in backing.chunks_exact_mut(4).enumerate() {
        px[0] = (i & 0xFF) as u8;
        px[1] = 0x40;
        px[2] = 0xC0;
        px[3] = 0xFF;
    }

    let fresco = FrescoConn::connect_default().map_err(|e| format!("fresco connect: {e}"))?;
    let mut bridge = FrescoBridge::new(
        fresco,
        FrescoBridgeConfig {
            title: "Peregrinus Tiled Probe".into(),
            client_decorations: false,
            hidpi_aware: true,
            translate_hid_to_evdev: false,
        },
    );

    let (guest_sock, mut host_sock) = UnixStream::pair().map_err(|e| e.to_string())?;
    host_sock
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    host_sock
        .set_write_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    guest_sock
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;

    let mem = SliceGuestMemory { bytes: backing };
    let mut host_writer = host_sock.try_clone().map_err(|e| e.to_string())?;
    let mut g = guest_sock;

    WindowHeader { window: 1, epoch: 1 }.write_to(&mut g).map_err(|e| e.to_string())?;
    GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width,
        height,
        features: FEATURE_SHM_SURFACE,
    })
    .write_to(&mut g)
    .map_err(|e| e.to_string())?;
    GuestMessage::ShmSurface(ShmSurfaceDesc {
        slot_id: 1,
        width,
        height,
        stride: width * 4,
        format: PixelFormat::Bgra8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: width,
        dmg_h: height,
        segments: vec![GuestSgSeg {
            gpa: 0,
            len: u32::try_from(total).map_err(|_| "total u32 overflow".to_string())?,
        }],
    })
    .write_to(&mut g)
    .map_err(|e| e.to_string())?;
    GuestMessage::End { version: 1 }.write_to(&mut g).map_err(|e| e.to_string())?;
    g.flush().map_err(|e| e.to_string())?;

    let _hdr = WindowHeader::read_from(&mut host_sock).map_err(|e| e.to_string())?;
    for _ in 0..3 {
        let msg = GuestMessage::read_from(&mut host_sock)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "unexpected EOF in tiled stream".to_string())?;
        bridge
            .handle_guest_message(msg, &mem, Some(&mut host_writer), Instant::now())
            .map_err(|e| format!("handle_guest_message: {e}"))?;
    }
    let used_while_open = bridge.texture_used_bytes();
    if used_while_open != total as u64 {
        return Err(format!("expected texture_used_bytes={total} while open, got {used_while_open}"));
    }
    match HostMessage::read_from(&mut g).map_err(|e| e.to_string())? {
        Some(HostMessage::Ack(Ack::Holds { window: 1, epoch: 1, version: 1 })) => {}
        other => return Err(format!("expected Ack for tiled frame, got {other:?}")),
    }

    GuestMessage::WindowClose { window: 1 }.write_to(&mut g).map_err(|e| e.to_string())?;
    g.flush().map_err(|e| e.to_string())?;
    if let Some(msg) = GuestMessage::read_from(&mut host_sock).map_err(|e| e.to_string())? {
        bridge
            .handle_guest_message(msg, &mem, Some(&mut host_writer), Instant::now())
            .map_err(|e| format!("WindowClose: {e}"))?;
    }
    let used_after_close = bridge.texture_used_bytes();
    if used_after_close != 0 {
        return Err(format!("expected texture_used_bytes=0 after close, got {used_after_close}"));
    }
    println!("tiled ok: 2560x2048 ({total} bytes > 16 MiB) used={used_while_open} released={used_after_close} acks=1");
    Ok(())
}

fn setup_visible_window(bridge: &mut FrescoBridge, guest_win: u32, w: u32, h: u32) -> Result<(), String> {
    let mem = SliceGuestMemory::default();
    let mut sink = Vec::new();
    let now = Instant::now();
    let rgba = vec![0x33u8; (w as usize) * (h as usize) * 4];
    bridge
        .upload_rgba_surface(guest_win, 1, w, h, rgba, None)
        .map_err(|e| format!("upload_rgba_surface: {e}"))?;
    bridge
        .handle_guest_message(
            GuestMessage::Begin(FrameBegin {
                window: guest_win,
                epoch: 1,
                base: 0,
                version: 1,
                width: w,
                height: h,
                features: 0,
            }),
            &mem,
            Some(&mut sink),
            now,
        )
        .map_err(|e| format!("Begin: {e}"))?;
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut sink), now)
        .map_err(|e| format!("End: {e}"))?;
    Ok(())
}

fn cmd_hid_key(inject_sock: &str) -> Result<(), String> {
    let fresco = FrescoConn::connect_default().map_err(|e| format!("fresco connect: {e}"))?;
    let mut bridge = FrescoBridge::new(
        fresco,
        FrescoBridgeConfig {
            title: "Peregrinus HID Probe".into(),
            client_decorations: false,
            hidpi_aware: true,
            translate_hid_to_evdev: false,
        },
    );
    setup_visible_window(&mut bridge, 1, 640, 480)?;
    thread::sleep(Duration::from_millis(250));

    // Focus the window and inject Shift + 'a' (HID usage 0x04, mod 0x02 -> 'A' / VK 0x41).
    send_inject(inject_sock, &["MOVE 640 360", "BTN 1 1", "BTN 1 0"])?;
    thread::sleep(Duration::from_millis(150));
    send_inject(inject_sock, &["KEY 0x04 1 0x02", "KEY 0x04 0 0x02"])?;

    let (guest_sock, mut host_sock) = UnixStream::pair().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    let th = thread::spawn(move || {
        let res = run_mock_guest_on_stream(guest_sock, MockGuestScenario::HidKeyEcho, None);
        let _ = tx.send(res);
    });

    let _hdr = WindowHeader::read_from(&mut host_sock).map_err(|e| format!("hdr: {e}"))?;
    // Read Begin + End from HidKeyEcho guest and ACK it.
    for _ in 0..2 {
        let _ = GuestMessage::read_from(&mut host_sock).map_err(|e| format!("guest msg: {e}"))?;
    }
    HostMessage::Ack(Ack::Holds {
        window: 1,
        epoch: 1,
        version: 1,
    })
    .write_to(&mut host_sock)
    .map_err(|e| format!("write ack: {e}"))?;
    host_sock.flush().map_err(|e| e.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut report = None;
    while Instant::now() < deadline {
        let _ = bridge
            .poll_fresco_events(&mut host_sock, Instant::now())
            .map_err(|e| format!("poll_fresco_events: {e}"))?;
        if let Ok(res) = rx.try_recv() {
            report = Some(res.map_err(|e| format!("hid guest: {e}"))?);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let report = report.ok_or_else(|| "timed out waiting for HID key echo".to_string())?;
    let _ = th.join();
    if report.echoed_keys != vec![(0x04, 0x41, b'A' as u16)] {
        return Err(format!("unexpected echoed_keys: {:?}", report.echoed_keys));
    }
    println!("hid-key ok: echoed={:?}", report.echoed_keys);
    Ok(())
}

fn cmd_tabula(inject_sock: &str) -> Result<(), String> {
    let fresco = FrescoConn::connect_default().map_err(|e| format!("fresco connect: {e}"))?;
    let tab_path = peregrinus_bridge::tabula::default_socket_path();
    let tabula = TabulaClient::connect(&tab_path)
        .map_err(|e| format!("tabula connect {}: {e}", tab_path.display()))?;
    let mut bridge = FrescoBridge::new(
        fresco,
        FrescoBridgeConfig {
            title: "Peregrinus Tabula Probe".into(),
            client_decorations: false,
            hidpi_aware: true,
            translate_hid_to_evdev: false,
        },
    );
    bridge.set_tabula(tabula);
    setup_visible_window(&mut bridge, 1, 640, 480)?;
    let fresco_win = bridge
        .fresco_window_id(1)
        .ok_or_else(|| "missing fresco window id".to_string())?;
    let wm_sock = std::env::var("FRESCO_WM_SOCKET").unwrap_or_else(|_| "/var/tmp/pg-gui/wm.sock".into());
    let mut wm = FrescoConn::connect(&wm_sock).map_err(|e| format!("wm connect {wm_sock}: {e}"))?;
    wm.wm_declare_layout(&WmDeclareLayoutPayload {
        slots: vec![WmSlot {
            surface_id: fresco_win,
            rect: WmRect {
                x: 0,
                y: 0,
                w: 640,
                h: 480,
            },
            layer: 0,
        }],
        focus: fresco_win,
        focus_cause: focus_cause::PROGRAM,
    })
    .map_err(|e| format!("wm_declare_layout: {e}"))?;
    thread::sleep(Duration::from_millis(250));

    let mem = SliceGuestMemory::default();
    let mut fen_sink = Vec::new();

    // Wait for FocusChanged from wm_declare_layout (no BTN click, so no extra BUTTON token).
    let deadline = Instant::now() + Duration::from_secs(5);
    while bridge.focused_window() != Some(1) && Instant::now() < deadline {
        let _ = bridge
            .poll_fresco_events(&mut fen_sink, Instant::now())
            .map_err(|e| format!("poll focus: {e}"))?;
        thread::sleep(Duration::from_millis(20));
    }
    if bridge.focused_window() != Some(1) {
        return Err("window 1 did not receive FocusChanged from frescod".into());
    }
    bridge.ledger_mut().clear_window(1);

    // 1. Clipboard copy WITHOUT token must be refused fail-closed.
    let denied = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: "unsolicited-secret".into(),
            },
            &mem,
            None,
            Instant::now(),
        )
        .map_err(|e| format!("denied check err: {e}"))?;
    if denied != Some(ClipboardOutcome::DeniedNoGesture) {
        return Err(format!("expected DeniedNoGesture without token, got {denied:?}"));
    }

    // 2. Inject Ctrl+C (HID 0x06, mod 0x01) -> frescod mints activation token -> Tabula SET succeeds.
    send_inject(inject_sock, &["KEY 0x06 1 0x01", "KEY 0x06 0 0x01"])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = bridge
            .poll_fresco_events(&mut fen_sink, Instant::now())
            .map_err(|e| format!("poll copy key: {e}"))?;
        if !bridge.ledger().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if bridge.ledger().is_empty() {
        return Err("did not receive activation token for Ctrl+C from frescod".into());
    }

    let copied_text = "peregrinus-tabula-ok";
    let forwarded = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: copied_text.into(),
            },
            &mem,
            None,
            Instant::now(),
        )
        .map_err(|e| format!("clipboard forward err: {e}"))?;
    if forwarded != Some(ClipboardOutcome::Forwarded) {
        return Err(format!("expected ClipboardOutcome::Forwarded, got {forwarded:?}"));
    }

    // 3. Single-use check: second copy without new key press must fail closed.
    let reused = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: "replay".into(),
            },
            &mem,
            None,
            Instant::now(),
        )
        .map_err(|e| format!("reuse check err: {e}"))?;
    if reused != Some(ClipboardOutcome::DeniedNoGesture) {
        return Err(format!("expected DeniedNoGesture on token reuse, got {reused:?}"));
    }

    // 4. Inject Ctrl+V (HID 0x19, mod 0x01) -> paste_from_tabula retrieves copied_text from real tabulad.
    send_inject(inject_sock, &["KEY 0x19 1 0x01", "KEY 0x19 0 0x01"])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = bridge
            .poll_fresco_events(&mut fen_sink, Instant::now())
            .map_err(|e| format!("poll paste key: {e}"))?;
        if !bridge.ledger().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if bridge.ledger().is_empty() {
        return Err("did not receive activation token for Ctrl+V from frescod".into());
    }
    let mut paste_out = Vec::new();
    let pasted = bridge
        .paste_from_tabula(1, &mut paste_out, Instant::now())
        .map_err(|e| format!("paste_from_tabula: {e}"))?;
    if !pasted {
        return Err("paste_from_tabula returned false".into());
    }
    let mut cur = io::Cursor::new(paste_out);
    match HostMessage::read_from(&mut cur).map_err(|e| format!("read HostClipboard: {e}"))? {
        Some(HostMessage::HostClipboard { window: 1, text }) if text == copied_text => {}
        other => return Err(format!("unexpected pasted message: {other:?}")),
    }

    println!("tabula ok: denied_no_token=true, copied={copied_text:?}, single_use=true, pasted={copied_text:?}");
    Ok(())
}

fn cmd_inject(inject_sock: &str) -> Result<(), String> {
    thread::sleep(Duration::from_millis(300));
    send_inject(inject_sock, &["MOVE 640 360", "BTN 1 1", "BTN 1 0"])?;
    thread::sleep(Duration::from_millis(200));
    send_inject(inject_sock, &["KEY 0x04 1 0x02", "KEY 0x04 0 0x02"])?;
    println!("inject ok");
    Ok(())
}

fn read_json_line(stream: &mut UnixStream) -> Result<serde_json::Value, String> {
    const MAX_LINE_BYTES: usize = 64 * 1024;
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match stream.read(&mut b) {
            Ok(0) => return Err("unexpected EOF reading JSON line".into()),
            Ok(_) => {
                if b[0] == b'\n' {
                    break;
                }
                line.push(b[0]);
                if line.len() > MAX_LINE_BYTES {
                    return Err(format!("JSON line exceeds {MAX_LINE_BYTES} bytes"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read JSON line: {e}")),
        }
    }
    serde_json::from_slice(&line).map_err(|e| format!("parse JSON line: {e}"))
}

fn cmd_worker_broker(
    sock_path: &str,
    worker_jail: &str,
    stdout_log: &str,
    stderr_log: &str,
    cmd_path: &str,
) -> Result<(), String> {
    let sock = Path::new(sock_path);
    if let Some(parent) = sock.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
    }
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).map_err(|e| format!("bind {sock_path}: {e}"))?;
    fs::set_permissions(sock, Permissions::from_mode(0o666))
        .map_err(|e| format!("chmod 0666 {sock_path}: {e}"))?;

    let (mut stream, _) = listener
        .accept()
        .map_err(|e| format!("accept {sock_path}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;

    let hello = read_json_line(&mut stream)?;
    if hello.get("op").and_then(|v| v.as_str()) != Some("hello") {
        return Err(format!("expected hello op, got {hello}"));
    }
    stream
        .write_all(b"{\"kind\":\"hello\",\"version\":1}\n")
        .map_err(|e| format!("write hello: {e}"))?;
    stream.flush().map_err(|e| format!("flush hello: {e}"))?;

    let call = read_json_line(&mut stream)?;
    if call.get("op").and_then(|v| v.as_str()) != Some("worker_call") {
        return Err(format!("expected worker_call op, got {call}"));
    }
    let worker_name = call.get("worker").and_then(|v| v.as_str()).unwrap_or("");
    if worker_name.is_empty() {
        return Err(format!("worker_call missing worker name: {call}"));
    }
    stream
        .write_all(b"{\"kind\":\"ready_for_fds\"}\n")
        .map_err(|e| format!("write ready_for_fds: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush ready_for_fds: {e}"))?;

    let fds = portcullis_ipc::recv_fds(&stream, 3).map_err(|e| format!("recv_fds: {e}"))?;
    let mut fd_iter = fds.into_iter();
    let worker_sock = fd_iter
        .next()
        .ok_or_else(|| "missing worker_sock fd 0".to_string())?;
    let _err_out = fd_iter
        .next()
        .ok_or_else(|| "missing err_out fd 1".to_string())?;
    let _err_err = fd_iter
        .next()
        .ok_or_else(|| "missing err_err fd 2".to_string())?;
    drop(fd_iter);
    drop(_err_out);
    drop(_err_err);
    stream
        .set_read_timeout(None)
        .map_err(|e| format!("clear read timeout: {e}"))?;

    let out_file =
        File::create(stdout_log).map_err(|e| format!("create {stdout_log}: {e}"))?;
    let err_file =
        File::create(stderr_log).map_err(|e| format!("create {stderr_log}: {e}"))?;

    // Drop Command + owned fds immediately after spawn so parent sees EOF when child exits.
    let mut child = {
        let mut cmd = Command::new("jexec");
        cmd.arg(worker_jail)
            .arg(cmd_path)
            .env("HOME", "/overlay")
            .stdin(Stdio::from(worker_sock))
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));
        cmd.spawn()
            .map_err(|e| format!("spawn jexec {worker_jail} {cmd_path}: {e}"))?
    };

    let status = child.wait().map_err(|e| format!("wait jexec: {e}"))?;
    let code = status
        .code()
        .unwrap_or_else(|| status.signal().map_or(1, |s| 128 + s));
    let exit_msg = format!("{{\"kind\":\"launch_exit\",\"code\":{code}}}\n");
    stream
        .write_all(exit_msg.as_bytes())
        .map_err(|e| format!("write launch_exit: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush launch_exit: {e}"))?;

    println!("worker-broker ok: jail={worker_jail} cmd={cmd_path} code={code}");
    Ok(())
}

fn cmd_verify_sig(bundle_dir: &str, pub_pem_path: &str) -> Result<(), String> {
    let base = Path::new(bundle_dir);
    let manifest_bytes = fs::read(base.join("atrium.toml"))
        .map_err(|e| format!("read {bundle_dir}/atrium.toml: {e}"))?;
    let sig_b64 = fs::read_to_string(base.join("atrium.toml.sig"))
        .map_err(|e| format!("read {bundle_dir}/atrium.toml.sig: {e}"))?;
    let pub_pem = fs::read_to_string(pub_pem_path)
        .map_err(|e| format!("read {pub_pem_path}: {e}"))?;
    let der = portcullis_sig::sig_from_base64(&sig_b64)
        .map_err(|e| format!("sig_from_base64: {e:?}"))?;
    portcullis_sig::verify_one(&manifest_bytes, &der, &pub_pem)
        .map_err(|e| format!("verify_one: {e:?}"))?;
    println!("verify-sig ok: bundle={bundle_dir} key={pub_pem_path}");
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let res = match args.get(1).map(String::as_str) {
        Some("sysfil-deny") => cmd_sysfil_deny(),
        Some("tiled") => cmd_tiled(),
        Some("hid-key") => match args.get(2) {
            Some(s) => cmd_hid_key(s),
            None => Err("usage: peregrinus-vm-probe hid-key <inject.sock>".into()),
        },
        Some("tabula") => match args.get(2) {
            Some(s) => cmd_tabula(s),
            None => Err("usage: peregrinus-vm-probe tabula <inject.sock>".into()),
        },
        Some("inject") => match args.get(2) {
            Some(s) => cmd_inject(s),
            None => Err("usage: peregrinus-vm-probe inject <inject.sock>".into()),
        },
        Some("worker-broker") => {
            if args.len() < 6 {
                Err("usage: peregrinus-vm-probe worker-broker <workers.sock> <worker-jail> <stdout.log> <stderr.log> [cmd_path]".into())
            } else {
                let cmd_path = args.get(6).map(String::as_str).unwrap_or("/bin/vaahana-worker");
                cmd_worker_broker(&args[2], &args[3], &args[4], &args[5], cmd_path)
            }
        }
        Some("verify-sig") => match (args.get(2), args.get(3)) {
            (Some(bundle), Some(pub_pem)) => cmd_verify_sig(bundle, pub_pem),
            _ => Err("usage: peregrinus-vm-probe verify-sig <bundle_dir> <pub.pem>".into()),
        },
        _ => Err("usage: peregrinus-vm-probe <sysfil-deny|tiled|hid-key|tabula|inject|worker-broker|verify-sig> [args]".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("peregrinus-vm-probe FAIL: {e}");
            ExitCode::FAILURE
        }
    }
}
RS

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/peregrinus/peregrinus-runtime" && cargo build --offline --release --target "$RUST_TARGET" --features vaahana-engine) \
        || gate_abort "cross-build peregrinus-runtime --features vaahana-engine ($RUST_TARGET) failed"
    "$LLVM_STRIP" --strip-debug -o "$LIB_BIN" "$ROOT/peregrinus/peregrinus-runtime/target/$RUST_TARGET/release/libperegrinus.so" \
        || gate_abort "strip libperegrinus.so -> libperegrinus.so.1 failed"
    (cd "$ROOT/peregrinus/peregrinus-launch" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-launch ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-wrap" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-wrap ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-pack" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-pack ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-bridge" && cargo build --offline --release --target "$RUST_TARGET" --bin peregrinus-mock-guest) \
        || gate_abort "cross-build peregrinus-mock-guest ($RUST_TARGET) failed"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$RUST_TARGET" -p opifex --bin opifex --bin opifexd --bin opifex-check) \
        || gate_abort "cross-build opifex ($RUST_TARGET) failed"
    (cd "$ROOT/tabula" && cargo build --offline --release --target "$RUST_TARGET" --bin tabulad) \
        || gate_abort "cross-build tabulad ($RUST_TARGET) failed"
fi

# Build real Linux x86_64 static ELF guests on macOS host (zero Linux sysroot needed)
# and package each inside a clean USTAR guest/rootfs.tar.
X64_DIR="$WORK_DIR/x64-guests"
mkdir -p "$X64_DIR"

cat > "$X64_DIR/linux-x64-cli.c" <<'C'
#include <stdint.h>

#define SYS_write 1
#define SYS_close 3
#define SYS_getpid 39
#define SYS_clock_gettime 228
#define SYS_exit_group 231
#define SYS_openat 257
#define SYS_getrandom 318

#define AT_FDCWD (-100L)
#define O_WRONLY 1
#define O_CREAT 0100
#define O_TRUNC 01000
#define CLOCK_MONOTONIC 1

struct ktimespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};

static inline long sys1(long n, long a1) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1) : "rcx", "r11", "memory");
    return ret;
}

static inline long sys2(long n, long a1, long a2) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2) : "rcx", "r11", "memory");
    return ret;
}

static inline long sys3(long n, long a1, long a2, long a3) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2), "d"(a3) : "rcx", "r11", "memory");
    return ret;
}

static inline long sys4(long n, long a1, long a2, long a3, long a4) {
    long ret;
    register long r10 __asm__("r10") = a4;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2), "d"(a3), "r"(r10) : "rcx", "r11", "memory");
    return ret;
}

static uint64_t c_strlen(const char *s) {
    uint64_t n = 0;
    while (s[n]) n++;
    return n;
}

static void write_all(int fd, const char *buf, uint64_t len) {
    uint64_t off = 0;
    while (off < len) {
        long w = sys3(SYS_write, fd, (long)(buf + off), (long)(len - off));
        if (w <= 0) break;
        off += (uint64_t)w;
    }
}

static uint64_t fmt_u64(char *dst, uint64_t v) {
    char tmp[32];
    uint64_t n = 0;
    if (v == 0) {
        dst[0] = '0';
        return 1;
    }
    while (v > 0) {
        tmp[n++] = (char)('0' + (v % 10));
        v /= 10;
    }
    for (uint64_t i = 0; i < n; i++) {
        dst[i] = tmp[n - 1 - i];
    }
    return n;
}

long cli_main(long argc, char **argv, char **envp) {
    uint64_t alu = 0;
    for (uint64_t i = 1; i <= 10; i++) {
        alu += i * 3;
    }

    uint64_t vec_a[2] = {100, 200};
    uint64_t vec_b[2] = {300, 400};
    uint64_t vec_out[2] = {0, 0};
    __asm__ volatile(
        "movdqu (%1), %%xmm0\n\t"
        "movdqu (%2), %%xmm1\n\t"
        "paddq %%xmm1, %%xmm0\n\t"
        "movdqu %%xmm0, (%0)\n\t"
        :
        : "r"(vec_out), "r"(vec_a), "r"(vec_b)
        : "xmm0", "xmm1", "memory"
    );
    double d = 12.5;
    double e = 4.0;
    double prod = 0.0;
    __asm__ volatile(
        "movsd %1, %%xmm0\n\t"
        "mulsd %2, %%xmm0\n\t"
        "movsd %%xmm0, %0\n\t"
        : "=m"(prod)
        : "m"(d), "m"(e)
        : "xmm0"
    );
    uint64_t sse_sum = alu + vec_out[0] + vec_out[1] + (uint64_t)(long)prod;

    long pid = sys1(SYS_getpid, 0);
    struct ktimespec ts = {0, 0};
    long clk = sys2(SYS_clock_gettime, CLOCK_MONOTONIC, (long)&ts);
    uint8_t rnd[16] = {0};
    long rnd_rc = sys3(SYS_getrandom, (long)rnd, sizeof(rnd), 0);

    uint64_t sum = sse_sum
        + (pid > 0 ? 1ULL : 0ULL)
        + (clk == 0 ? 2ULL : 0ULL)
        + (rnd_rc == (long)sizeof(rnd) ? 4ULL : 0ULL);

    char msg[128];
    const char prefix[] = "LINUX_X64_CLI_OK ";
    uint64_t pos = 0;
    for (uint64_t i = 0; i < sizeof(prefix) - 1; i++) msg[pos++] = prefix[i];
    pos += fmt_u64(msg + pos, sum);
    msg[pos++] = '\n';

    char path_buf[512];
    const char *out_path = "overlay/linux-cli-probe.txt";
    if (argc > 1 && argv[1] && argv[1][0] != '\0') {
        out_path = argv[1];
    } else if (envp) {
        for (uint64_t i = 0; envp[i]; i++) {
            const char *ev = envp[i];
            if (ev[0]=='H' && ev[1]=='O' && ev[2]=='M' && ev[3]=='E' && ev[4]=='=') {
                const char *home = ev + 5;
                uint64_t hlen = c_strlen(home);
                const char suffix[] = "/linux-cli-probe.txt";
                if (hlen > 0 && hlen + sizeof(suffix) < sizeof(path_buf)) {
                    for (uint64_t j = 0; j < hlen; j++) path_buf[j] = home[j];
                    for (uint64_t j = 0; j < sizeof(suffix); j++) path_buf[hlen + j] = suffix[j];
                    out_path = path_buf;
                }
                break;
            }
        }
    }

    long fd = sys4(SYS_openat, AT_FDCWD, (long)out_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        write_all((int)fd, msg, pos);
        sys1(SYS_close, fd);
    }

    write_all(1, msg, pos);
    return (fd >= 0 && pid > 0 && clk == 0 && rnd_rc == (long)sizeof(rnd)) ? 42 : 1;
}

__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "xor %rbp, %rbp\n\t"
        "mov (%rsp), %rdi\n\t"
        "lea 8(%rsp), %rsi\n\t"
        "lea 16(%rsp, %rdi, 8), %rdx\n\t"
        "and $-16, %rsp\n\t"
        "call cli_main\n\t"
        "mov %rax, %rdi\n\t"
        "mov $231, %rax\n\t"
        "syscall\n\t"
    );
}
C

cat > "$X64_DIR/linux-x64-gui.c" <<'C'
#include <stdint.h>

#define SYS_read 0
#define SYS_write 1
#define SYS_close 3
#define SYS_socket 41
#define SYS_connect 42
#define SYS_exit_group 231

#define AF_UNIX 1
#define SOCK_STREAM 1

#define WIN_W 640U
#define WIN_H 480U
#define BLOB_BYTES (WIN_W * WIN_H * 4U)

static uint8_t rgba_buf[BLOB_BYTES];

struct k_sockaddr_un {
    uint16_t sun_family;
    char sun_path[108];
};

static inline long sys1(long n, long a1) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1) : "rcx", "r11", "memory");
    return ret;
}

static inline long sys3(long n, long a1, long a2, long a3) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2), "d"(a3) : "rcx", "r11", "memory");
    return ret;
}

static uint64_t c_strlen(const char *s) {
    uint64_t n = 0;
    while (s[n]) n++;
    return n;
}

static int write_all(int fd, const void *buf, uint64_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    uint64_t off = 0;
    while (off < len) {
        long w = sys3(SYS_write, fd, (long)(p + off), (long)(len - off));
        if (w <= 0) return -1;
        off += (uint64_t)w;
    }
    return 0;
}

static int read_exact(int fd, void *buf, uint64_t len) {
    uint8_t *p = (uint8_t *)buf;
    uint64_t off = 0;
    while (off < len) {
        long r = sys3(SYS_read, fd, (long)(p + off), (long)(len - off));
        if (r <= 0) return -1;
        off += (uint64_t)r;
    }
    return 0;
}

static void put_u16_le(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xffU);
    p[1] = (uint8_t)((v >> 8) & 0xffU);
}

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffU);
    p[1] = (uint8_t)((v >> 8) & 0xffU);
    p[2] = (uint8_t)((v >> 16) & 0xffU);
    p[3] = (uint8_t)((v >> 24) & 0xffU);
}

static void put_u64_le(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)((v >> (8 * i)) & 0xffU);
}

static uint16_t get_u16_le(const uint8_t *p) {
    return (uint16_t)p[0] | ((uint16_t)p[1] << 8);
}

static uint32_t get_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static inline uint32_t rotr32(uint32_t x, uint32_t n) { return (x >> n) | (x << (32U - n)); }

static void sha256_block(uint32_t state[8], const uint8_t block[64]) {
    static const uint32_t K[64] = {
        0x428a2f98U,0x71374491U,0xb5c0fbcfU,0xe9b5dba5U,0x3956c25bU,0x59f111f1U,0x923f82a4U,0xab1c5ed5U,
        0xd807aa98U,0x12835b01U,0x243185beU,0x550c7dc3U,0x72be5d74U,0x80deb1feU,0x9bdc06a7U,0xc19bf174U,
        0xe49b69c1U,0xefbe4786U,0x0fc19dc6U,0x240ca1ccU,0x2de92c6fU,0x4a7484aaU,0x5cb0a9dcU,0x76f988daU,
        0x983e5152U,0xa831c66dU,0xb00327c8U,0xbf597fc7U,0xc6e00bf3U,0xd5a79147U,0x06ca6351U,0x14292967U,
        0x27b70a85U,0x2e1b2138U,0x4d2c6dfcU,0x53380d13U,0x650a7354U,0x766a0abbU,0x81c2c92eU,0x92722c85U,
        0xa2bfe8a1U,0xa81a664bU,0xc24b8b70U,0xc76c51a3U,0xd192e819U,0xd6990624U,0xf40e3585U,0x106aa070U,
        0x19a4c116U,0x1e376c08U,0x2748774cU,0x34b0bcb5U,0x391c0cb3U,0x4ed8aa4aU,0x5b9cca4fU,0x682e6ff3U,
        0x748f82eeU,0x78a5636fU,0x84c87814U,0x8cc70208U,0x90befffaU,0xa4506cebU,0xbef9a3f7U,0xc67178f2U
    };
    uint32_t w[64];
    for (int i = 0; i < 16; i++) {
        w[i] = ((uint32_t)block[i*4] << 24) | ((uint32_t)block[i*4+1] << 16) |
               ((uint32_t)block[i*4+2] << 8) | (uint32_t)block[i*4+3];
    }
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = rotr32(w[i-15], 7) ^ rotr32(w[i-15], 18) ^ (w[i-15] >> 3);
        uint32_t s1 = rotr32(w[i-2], 17) ^ rotr32(w[i-2], 19) ^ (w[i-2] >> 10);
        w[i] = w[i-16] + s0 + w[i-7] + s1;
    }
    uint32_t a=state[0], b=state[1], c=state[2], d=state[3];
    uint32_t e=state[4], f=state[5], g=state[6], h=state[7];
    for (int i = 0; i < 64; i++) {
        uint32_t S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t temp1 = h + S1 + ch + K[i] + w[i];
        uint32_t S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t temp2 = S0 + maj;
        h = g; g = f; f = e; e = d + temp1;
        d = c; c = b; b = a; a = temp1 + temp2;
    }
    state[0]+=a; state[1]+=b; state[2]+=c; state[3]+=d;
    state[4]+=e; state[5]+=f; state[6]+=g; state[7]+=h;
}

static void sha256_hash(const uint8_t *data, uint64_t len, uint8_t out[32]) {
    uint32_t state[8] = {
        0x6a09e667U, 0xbb67ae85U, 0x3c6ef372U, 0xa54ff53aU,
        0x510e527fU, 0x9b05688cU, 0x1f83d9abU, 0x5be0cd19U
    };
    uint64_t off = 0;
    while (off + 64 <= len) {
        sha256_block(state, data + off);
        off += 64;
    }
    uint8_t tail[128];
    for (int i = 0; i < 128; i++) tail[i] = 0;
    uint64_t rem = len - off;
    for (uint64_t i = 0; i < rem; i++) tail[i] = data[off + i];
    tail[rem] = 0x80;
    uint64_t pad_len = (rem < 56) ? 64 : 128;
    uint64_t bits = len * 8ULL;
    for (int i = 0; i < 8; i++) tail[pad_len - 1 - i] = (uint8_t)((bits >> (8 * i)) & 0xffU);
    sha256_block(state, tail);
    if (pad_len == 128) sha256_block(state, tail + 64);
    for (int i = 0; i < 8; i++) {
        out[i*4+0] = (uint8_t)(state[i] >> 24);
        out[i*4+1] = (uint8_t)(state[i] >> 16);
        out[i*4+2] = (uint8_t)(state[i] >> 8);
        out[i*4+3] = (uint8_t)(state[i]);
    }
}

static int send_record(int fd, uint8_t tag, const uint8_t *body, uint32_t body_len) {
    uint8_t hdr[5];
    put_u32_le(hdr, 1U + body_len);
    hdr[4] = tag;
    if (write_all(fd, hdr, 5) < 0) return -1;
    if (body_len > 0 && write_all(fd, body, body_len) < 0) return -1;
    return 0;
}

static const char *find_env(char **envp, const char *key) {
    if (!envp) return 0;
    uint64_t klen = c_strlen(key);
    for (uint64_t i = 0; envp[i]; i++) {
        const char *e = envp[i];
        uint64_t j = 0;
        while (j < klen && e[j] == key[j]) j++;
        if (j == klen && e[klen] == '=') return e + klen + 1;
    }
    return 0;
}

static void fmt_hex_byte(char *dst, uint8_t b) {
    const char hex[] = "0123456789abcdef";
    dst[0] = hex[(b >> 4) & 0xf];
    dst[1] = hex[b & 0xf];
}

long gui_main(long argc, char **argv, char **envp) {
    (void)argc; (void)argv;
    const char *sock_path = find_env(envp, "VAAHANA_FENESTRA_SOCK");
    if (!sock_path || sock_path[0] == '\0') {
        const char err[] = "missing VAAHANA_FENESTRA_SOCK\n";
        write_all(2, err, sizeof(err) - 1);
        return 1;
    }
    uint64_t plen = c_strlen(sock_path);
    if (plen >= 107) {
        const char err[] = "VAAHANA_FENESTRA_SOCK too long\n";
        write_all(2, err, sizeof(err) - 1);
        return 1;
    }

    int fd = (int)sys3(SYS_socket, AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        const char err[] = "socket(AF_UNIX) failed\n";
        write_all(2, err, sizeof(err) - 1);
        return 2;
    }
    struct k_sockaddr_un addr;
    for (uint64_t i = 0; i < sizeof(addr); i++) ((uint8_t *)&addr)[i] = 0;
    addr.sun_family = AF_UNIX;
    for (uint64_t i = 0; i < plen; i++) addr.sun_path[i] = sock_path[i];
    if (sys3(SYS_connect, fd, (long)&addr, (long)(2 + plen + 1)) < 0) {
        const char err[] = "connect(VAAHANA_FENESTRA_SOCK) failed\n";
        write_all(2, err, sizeof(err) - 1);
        sys1(SYS_close, fd);
        return 3;
    }

    for (uint32_t y = 0; y < WIN_H; y++) {
        for (uint32_t x = 0; x < WIN_W; x++) {
            uint32_t idx = (y * WIN_W + x) * 4U;
            rgba_buf[idx + 0] = (uint8_t)(x & 0xffU);
            rgba_buf[idx + 1] = (uint8_t)(y & 0xffU);
            rgba_buf[idx + 2] = 0x80U;
            rgba_buf[idx + 3] = 0xffU;
        }
    }
    uint8_t sha[32];
    sha256_hash(rgba_buf, BLOB_BYTES, sha);

    uint8_t whdr[16];
    put_u32_le(whdr + 0, 0x46454e31U);
    put_u32_le(whdr + 4, 1U);
    put_u64_le(whdr + 8, 1ULL);
    if (write_all(fd, whdr, 16) < 0) return 4;

    uint8_t begin_body[40];
    put_u32_le(begin_body + 0, 1U);
    put_u64_le(begin_body + 4, 1ULL);
    put_u64_le(begin_body + 12, 0ULL);
    put_u64_le(begin_body + 20, 1ULL);
    put_u32_le(begin_body + 28, WIN_W);
    put_u32_le(begin_body + 32, WIN_H);
    put_u32_le(begin_body + 36, 0U);
    if (send_record(fd, 1, begin_body, 40) < 0) return 5;

    if (send_record(fd, 3, rgba_buf, BLOB_BYTES) < 0) return 6;

    uint8_t slot_op[47];
    put_u16_le(slot_op + 0, 0x0001U);
    put_u32_le(slot_op + 2, 1U);
    put_u32_le(slot_op + 6, WIN_W);
    put_u32_le(slot_op + 10, WIN_H);
    slot_op[14] = 2U;
    for (int i = 0; i < 32; i++) slot_op[15 + i] = sha[i];
    if (send_record(fd, 2, slot_op, 47) < 0) return 7;

    uint8_t node_op[30];
    put_u16_le(node_op + 0, 0x0011U);
    put_u32_le(node_op + 2, 1U);
    put_u32_le(node_op + 6, 0U);
    put_u32_le(node_op + 10, 0U);
    put_u32_le(node_op + 14, 0U);
    put_u32_le(node_op + 18, WIN_W);
    put_u32_le(node_op + 22, WIN_H);
    put_u32_le(node_op + 26, 1U);
    if (send_record(fd, 2, node_op, 30) < 0) return 8;

    uint8_t end_body[8];
    put_u64_le(end_body, 1ULL);
    if (send_record(fd, 4, end_body, 8) < 0) return 9;

    int got_ack = 0;
    int got_key = 0;
    uint16_t key_usage = 0;
    uint8_t key_mods = 0;
    uint8_t rbuf[512];

    while (!(got_ack && got_key)) {
        uint8_t rhdr[5];
        if (read_exact(fd, rhdr, 5) < 0) {
            const char err[] = "EOF waiting for FEN1 ACK/INPUT\n";
            write_all(2, err, sizeof(err) - 1);
            sys1(SYS_close, fd);
            return 10;
        }
        uint32_t rlen = get_u32_le(rhdr);
        uint8_t rtag = rhdr[4];
        if (rlen == 0) { sys1(SYS_close, fd); return 11; }
        uint32_t blen = rlen - 1U;
        if (blen <= sizeof(rbuf)) {
            if (blen > 0 && read_exact(fd, rbuf, blen) < 0) { sys1(SYS_close, fd); return 12; }
        } else {
            uint32_t rem = blen;
            while (rem > 0) {
                uint32_t chunk = rem > sizeof(rbuf) ? (uint32_t)sizeof(rbuf) : rem;
                if (read_exact(fd, rbuf, chunk) < 0) { sys1(SYS_close, fd); return 12; }
                rem -= chunk;
            }
            continue;
        }

        if (rtag == 0x81U && blen == 21U && rbuf[0] == 1U) {
            if (!got_ack) {
                got_ack = 1;
                const char ack_msg[] = "FEN1_ACK_OK\n";
                write_all(1, ack_msg, sizeof(ack_msg) - 1);
            }
        } else if (rtag == 0x82U && blen == 9U && rbuf[0] == 1U) {
            uint16_t usage = get_u16_le(rbuf + 5);
            uint8_t pressed = rbuf[7];
            uint8_t mods = rbuf[8];
            if (pressed == 1U) {
                got_key = 1;
                key_usage = usage;
                key_mods = mods;
            }
        }
    }

    uint8_t close_body[4];
    put_u32_le(close_body, 1U);
    send_record(fd, 8, close_body, 4);
    sys1(SYS_close, fd);

    char out[128];
    const char p1[] = "LINUX_X64_GUI_OK usage=0x";
    const char p2[] = " mods=0x";
    uint64_t pos = 0;
    for (uint64_t i = 0; i < sizeof(p1) - 1; i++) out[pos++] = p1[i];
    fmt_hex_byte(out + pos, (uint8_t)(key_usage >> 8)); pos += 2;
    fmt_hex_byte(out + pos, (uint8_t)(key_usage & 0xffU)); pos += 2;
    for (uint64_t i = 0; i < sizeof(p2) - 1; i++) out[pos++] = p2[i];
    fmt_hex_byte(out + pos, key_mods); pos += 2;
    out[pos++] = '\n';
    write_all(1, out, pos);
    return 0;
}

__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "xor %rbp, %rbp\n\t"
        "mov (%rsp), %rdi\n\t"
        "lea 8(%rsp), %rsi\n\t"
        "lea 16(%rsp, %rdi, 8), %rdx\n\t"
        "and $-16, %rsp\n\t"
        "call gui_main\n\t"
        "mov %rax, %rdi\n\t"
        "mov $231, %rax\n\t"
        "syscall\n\t"
    );
}
C

X64_CLI_ELF="$X64_DIR/linux-x64-cli.elf"
X64_GUI_ELF="$X64_DIR/linux-x64-gui.elf"
X64_CLI_TAR="$X64_DIR/linux-x64-cli-rootfs.tar"
X64_GUI_TAR="$X64_DIR/linux-x64-gui-rootfs.tar"

"$LLVM_CLANG" --target=x86_64-unknown-linux-gnu -nostdlib -ffreestanding -fno-builtin \
    -static -fuse-ld=lld -Wl,-Ttext=0x400000 -O2 -Wall -Wextra \
    "$X64_DIR/linux-x64-cli.c" -o "$X64_CLI_ELF" \
    || gate_abort "compile linux-x64-cli.elf failed"
"$LLVM_CLANG" --target=x86_64-unknown-linux-gnu -nostdlib -ffreestanding -fno-builtin \
    -static -fuse-ld=lld -Wl,-Ttext=0x400000 -O2 -Wall -Wextra \
    "$X64_DIR/linux-x64-gui.c" -o "$X64_GUI_ELF" \
    || gate_abort "compile linux-x64-gui.elf failed"

for elf in "$X64_CLI_ELF" "$X64_GUI_ELF"; do
    "$LLVM_READELF" -h "$elf" | grep -q 'Advanced Micro Devices X86-64' \
        || gate_abort "$elf is not x86_64 ELF"
    if "$LLVM_READELF" -l "$elf" | grep -q 'INTERP'; then
        gate_abort "$elf unexpectedly has PT_INTERP"
    fi
done

python3 - "$X64_CLI_ELF" "$X64_CLI_TAR" "guest/bin/linux-x64-cli.elf" \
           "$X64_GUI_ELF" "$X64_GUI_TAR" "guest/bin/linux-x64-gui.elf" <<'TARPY' \
    || gate_abort "create USTAR rootfs.tar images failed"
import sys, tarfile

for src, tar_out, arc in (
    (sys.argv[1], sys.argv[2], sys.argv[3]),
    (sys.argv[4], sys.argv[5], sys.argv[6]),
):
    with tarfile.open(tar_out, "w", format=tarfile.USTAR_FORMAT) as tf:
        for d in ("guest", "guest/bin"):
            di = tarfile.TarInfo(d)
            di.type = tarfile.DIRTYPE
            di.mode = 0o755
            di.uid = 0
            di.gid = 0
            di.uname = "root"
            di.gname = "wheel"
            tf.addfile(di)
        ti = tf.gettarinfo(src, arcname=arc)
        ti.mode = 0o755
        ti.uid = 0
        ti.gid = 0
        ti.uname = "root"
        ti.gname = "wheel"
        with open(src, "rb") as f:
            tf.addfile(ti, f)
TARPY

(cd "$PROBE_DIR" && cargo build --offline --release --target "$RUST_TARGET") \
    || gate_abort "cross-build peregrinus-vm-probe ($RUST_TARGET) failed"
PROBE_BIN="$PROBE_DIR/target/$RUST_TARGET/release/peregrinus-vm-probe"

# Build freestanding Windows x86_64 PE32+ guests on macOS host (zero external SDKs).
WIN64_DIR="$WORK_DIR/win64-guests"
mkdir -p "$WIN64_DIR"

cat > "$WIN64_DIR/kernel32.def" <<'DEF'
LIBRARY kernel32.dll
EXPORTS
ExitProcess
GetStdHandle
WriteFile
VirtualAlloc
VirtualProtect
DEF

cat > "$WIN64_DIR/user32.def" <<'DEF'
LIBRARY user32.dll
EXPORTS
GetSysColor
GetSysColorBrush
RegisterClassExW
CreateWindowExW
DestroyWindow
ShowWindow
UpdateWindow
BeginPaint
EndPaint
FillRect
GetMessageW
TranslateMessage
DispatchMessageW
PostQuitMessage
DefWindowProcW
SetTimer
KillTimer
DEF

"$LLVM_DLLTOOL" -m i386:x86-64 -d "$WIN64_DIR/kernel32.def" -l "$WIN64_DIR/kernel32.lib" \
    || gate_abort "llvm-dlltool kernel32.lib failed"
"$LLVM_DLLTOOL" -m i386:x86-64 -d "$WIN64_DIR/user32.def" -l "$WIN64_DIR/user32.lib" \
    || gate_abort "llvm-dlltool user32.lib failed"

cat > "$WIN64_DIR/win-x64-cli.c" <<'C'
#include <stdint.h>

__declspec(dllimport) void *GetStdHandle(uint32_t nStdHandle);
__declspec(dllimport) int WriteFile(void *hFile, const void *lpBuffer, uint32_t nNumberOfBytesToWrite, uint32_t *lpNumberOfBytesWritten, void *lpOverlapped);
__declspec(dllimport) __attribute__((noreturn)) void ExitProcess(uint32_t uExitCode);
__declspec(dllimport) void *VirtualAlloc(void *lpAddress, uint64_t dwSize, uint32_t flAllocationType, uint32_t flProtect);
__declspec(dllimport) int VirtualProtect(void *lpAddress, uint64_t dwSize, uint32_t flNewProtect, uint32_t *lpflOldProtect);
__declspec(dllimport) uint32_t GetSysColor(int nIndex);

#define STD_OUTPUT_HANDLE ((uint32_t)-11)
#define MEM_COMMIT  0x1000U
#define MEM_RESERVE 0x2000U
#define PAGE_NOACCESS  1U
#define PAGE_READONLY  2U
#define PAGE_READWRITE 4U
#define COLOR_BTNFACE  15

static uint32_t fmt_hex32(char *dst, uint32_t v) {
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 8; i++) {
        dst[i] = hex[(v >> ((7 - i) * 4)) & 0xFU];
    }
    return 8U;
}

static uint32_t fmt_u32(char *dst, uint32_t v) {
    char tmp[16];
    uint32_t n = 0;
    if (v == 0) {
        dst[0] = '0';
        return 1U;
    }
    while (v > 0) {
        tmp[n++] = (char)('0' + (v % 10U));
        v /= 10U;
    }
    for (uint32_t i = 0; i < n; i++) {
        dst[i] = tmp[n - 1U - i];
    }
    return n;
}

void mainCRTStartup(void) {
    void *res = VirtualAlloc(0, 4096ULL, MEM_RESERVE, PAGE_NOACCESS);
    if (!res) ExitProcess(10U);
    void *com = VirtualAlloc(res, 4096ULL, MEM_COMMIT, PAGE_READWRITE);
    if (com != res) ExitProcess(11U);

    volatile uint32_t *slot = (volatile uint32_t *)com;
    *slot = 1222U;
    uint32_t old_prot = 0;
    if (!VirtualProtect(com, 4096ULL, PAGE_READONLY, &old_prot)) ExitProcess(12U);
    uint32_t mem_val = *slot;

    uint32_t color = GetSysColor(COLOR_BTNFACE);

    char msg[128];
    const char p1[] = "WIN_X64_CLI_OK color=0x";
    const char p2[] = " mem=";
    uint32_t pos = 0;
    for (uint32_t i = 0; i < (uint32_t)(sizeof(p1) - 1U); i++) msg[pos++] = p1[i];
    pos += fmt_hex32(msg + pos, color);
    for (uint32_t i = 0; i < (uint32_t)(sizeof(p2) - 1U); i++) msg[pos++] = p2[i];
    pos += fmt_u32(msg + pos, mem_val);
    msg[pos++] = '\n';

    void *hOut = GetStdHandle(STD_OUTPUT_HANDLE);
    uint32_t written = 0;
    WriteFile(hOut, msg, pos, &written, 0);
    ExitProcess(42U);
}
C

cat > "$WIN64_DIR/win-x64-gui.c" <<'C'
#include <stdint.h>

typedef struct {
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
} RECT;

typedef struct {
    int32_t x;
    int32_t y;
} POINT;

typedef struct {
    uint32_t cbSize;
    uint32_t style;
    void    *lpfnWndProc;
    int32_t  cbClsExtra;
    int32_t  cbWndExtra;
    void    *hInstance;
    void    *hIcon;
    void    *hCursor;
    void    *hbrBackground;
    const uint16_t *lpszMenuName;
    const uint16_t *lpszClassName;
    void    *hIconSm;
} WNDCLASSEXW;

typedef struct {
    void    *hdc;
    int32_t  fErase;
    RECT     rcPaint;
    int32_t  fRestore;
    int32_t  fIncUpdate;
    uint8_t  rgbReserved[32];
} PAINTSTRUCT;

typedef struct {
    void    *hwnd;
    uint32_t message;
    uint64_t wParam;
    int64_t  lParam;
    uint32_t time;
    POINT    pt;
} MSG;

__declspec(dllimport) void *GetStdHandle(uint32_t nStdHandle);
__declspec(dllimport) int WriteFile(void *hFile, const void *lpBuffer, uint32_t nNumberOfBytesToWrite, uint32_t *lpNumberOfBytesWritten, void *lpOverlapped);
__declspec(dllimport) __attribute__((noreturn)) void ExitProcess(uint32_t uExitCode);

__declspec(dllimport) void *GetSysColorBrush(int nIndex);
__declspec(dllimport) uint16_t RegisterClassExW(const WNDCLASSEXW *lpWndClass);
__declspec(dllimport) void *CreateWindowExW(uint32_t dwExStyle, const uint16_t *lpClassName, const uint16_t *lpWindowName, uint32_t dwStyle, int32_t X, int32_t Y, int32_t nWidth, int32_t nHeight, void *hWndParent, void *hMenu, void *hInstance, void *lpParam);
__declspec(dllimport) int DestroyWindow(void *hWnd);
__declspec(dllimport) int ShowWindow(void *hWnd, int nCmdShow);
__declspec(dllimport) int UpdateWindow(void *hWnd);
__declspec(dllimport) void *BeginPaint(void *hWnd, PAINTSTRUCT *lpPaint);
__declspec(dllimport) int EndPaint(void *hWnd, const PAINTSTRUCT *lpPaint);
__declspec(dllimport) int FillRect(void *hDC, const RECT *lprc, void *hbr);
__declspec(dllimport) int GetMessageW(MSG *lpMsg, void *hWnd, uint32_t wMsgFilterMin, uint32_t wMsgFilterMax);
__declspec(dllimport) int TranslateMessage(const MSG *lpMsg);
__declspec(dllimport) int64_t DispatchMessageW(const MSG *lpMsg);
__declspec(dllimport) void PostQuitMessage(int32_t nExitCode);
__declspec(dllimport) int64_t DefWindowProcW(void *hWnd, uint32_t Msg, uint64_t wParam, int64_t lParam);
__declspec(dllimport) uint64_t SetTimer(void *hWnd, uint64_t nIDEvent, uint32_t uElapse, void *lpTimerFunc);
__declspec(dllimport) int KillTimer(void *hWnd, uint64_t uIDEvent);

#define STD_OUTPUT_HANDLE ((uint32_t)-11)
#define WS_OVERLAPPEDWINDOW 0x00CF0000U
#define SW_SHOW 5
#define COLOR_BTNFACE 15
#define WM_DESTROY 0x0002U
#define WM_PAINT   0x000FU
#define WM_KEYDOWN 0x0100U
#define WM_TIMER   0x0113U

static int g_paint_reported = 0;

static void write_str(const char *s, uint32_t len) {
    void *hOut = GetStdHandle(STD_OUTPUT_HANDLE);
    uint32_t written = 0;
    WriteFile(hOut, s, len, &written, 0);
}

static uint32_t fmt_hex64_min(char *dst, uint64_t v) {
    static const char hex[] = "0123456789abcdef";
    char tmp[16];
    uint32_t n = 0;
    if (v == 0) {
        dst[0] = '0';
        return 1U;
    }
    while (v > 0) {
        tmp[n++] = hex[v & 0xFULL];
        v >>= 4;
    }
    for (uint32_t i = 0; i < n; i++) {
        dst[i] = tmp[n - 1U - i];
    }
    return n;
}

static int64_t WndProc(void *hwnd, uint32_t msg, uint64_t wParam, int64_t lParam) {
    switch (msg) {
        case WM_PAINT: {
            PAINTSTRUCT ps;
            for (uint64_t i = 0; i < sizeof(ps); i++) ((volatile uint8_t *)&ps)[i] = 0;
            void *hdc = BeginPaint(hwnd, &ps);
            if (hdc) {
                FillRect(hdc, &ps.rcPaint, GetSysColorBrush(COLOR_BTNFACE));
                EndPaint(hwnd, &ps);
                if (!g_paint_reported) {
                    g_paint_reported = 1;
                    const char m[] = "WIN_X64_GUI_PAINT_OK\n";
                    write_str(m, (uint32_t)(sizeof(m) - 1U));
                }
            }
            return 0;
        }
        case WM_KEYDOWN: {
            char buf[64];
            const char p[] = "WIN_X64_GUI_KEY_OK vk=0x";
            uint32_t pos = 0;
            for (uint32_t i = 0; i < (uint32_t)(sizeof(p) - 1U); i++) buf[pos++] = p[i];
            pos += fmt_hex64_min(buf + pos, wParam);
            buf[pos++] = '\n';
            write_str(buf, pos);
            if (wParam == 0x41ULL) {
                KillTimer(hwnd, 1ULL);
                PostQuitMessage(0);
            }
            return 0;
        }
        case WM_TIMER: {
            if (wParam == 1ULL) {
                KillTimer(hwnd, 1ULL);
                PostQuitMessage(2);
            }
            return 0;
        }
        case WM_DESTROY: {
            PostQuitMessage(0);
            return 0;
        }
        default:
            return DefWindowProcW(hwnd, msg, wParam, lParam);
    }
}

void mainCRTStartup(void) {
    static const uint16_t cls_name[] = u"WinX64GateClass";
    static const uint16_t win_title[] = u"WinX64Gate";

    WNDCLASSEXW wc;
    for (uint64_t i = 0; i < sizeof(wc); i++) ((volatile uint8_t *)&wc)[i] = 0;
    wc.cbSize = (uint32_t)sizeof(WNDCLASSEXW);
    wc.lpfnWndProc = (void *)WndProc;
    wc.hbrBackground = GetSysColorBrush(COLOR_BTNFACE);
    wc.lpszClassName = cls_name;

    if (!RegisterClassExW(&wc)) ExitProcess(10U);
    void *hwnd = CreateWindowExW(
        0U, cls_name, win_title, WS_OVERLAPPEDWINDOW,
        100, 100, 320, 240, 0, 0, 0, 0
    );
    if (!hwnd) ExitProcess(11U);

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetTimer(hwnd, 1ULL, 15000U, 0);

    MSG msg;
    for (uint64_t i = 0; i < sizeof(msg); i++) ((volatile uint8_t *)&msg)[i] = 0;
    while (GetMessageW(&msg, 0, 0U, 0U) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    ExitProcess((uint32_t)msg.wParam);
}
C

WIN_CLI_EXE="$WIN64_DIR/win-x64-cli.exe"
WIN_GUI_EXE="$WIN64_DIR/win-x64-gui.exe"

"$LLVM_CLANG" --target=x86_64-pc-windows-msvc -ffreestanding -fno-builtin \
    -fno-stack-protector -mno-stack-arg-probe -O2 -Wall -Wextra \
    -c "$WIN64_DIR/win-x64-cli.c" -o "$WIN64_DIR/win-x64-cli.obj" \
    || gate_abort "compile win-x64-cli.c failed"
"$LLD_LINK" /subsystem:console /entry:mainCRTStartup /nodefaultlib \
    "$WIN64_DIR/win-x64-cli.obj" "$WIN64_DIR/kernel32.lib" "$WIN64_DIR/user32.lib" \
    /out:"$WIN_CLI_EXE" \
    || gate_abort "link win-x64-cli.exe failed"

"$LLVM_CLANG" --target=x86_64-pc-windows-msvc -ffreestanding -fno-builtin \
    -fno-stack-protector -mno-stack-arg-probe -O2 -Wall -Wextra \
    -c "$WIN64_DIR/win-x64-gui.c" -o "$WIN64_DIR/win-x64-gui.obj" \
    || gate_abort "compile win-x64-gui.c failed"
"$LLD_LINK" /subsystem:windows /entry:mainCRTStartup /nodefaultlib \
    "$WIN64_DIR/win-x64-gui.obj" "$WIN64_DIR/kernel32.lib" "$WIN64_DIR/user32.lib" \
    /out:"$WIN_GUI_EXE" \
    || gate_abort "link win-x64-gui.exe failed"

python3 - "$WIN_CLI_EXE" "$WIN_GUI_EXE" <<'PEPY' || gate_abort "PE32+ header check failed"
import struct, sys

for path in sys.argv[1:]:
    with open(path, "rb") as f:
        data = f.read()
    if data[:2] != b"MZ":
        raise SystemExit(f"{path}: missing MZ signature")
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe_off:pe_off+4] != b"PE\0\0":
        raise SystemExit(f"{path}: missing PE signature")
    machine = struct.unpack_from("<H", data, pe_off + 4)[0]
    if machine != 0x8664:
        raise SystemExit(f"{path}: expected machine 0x8664, got {machine:#x}")
    magic = struct.unpack_from("<H", data, pe_off + 24)[0]
    if magic != 0x20B:
        raise SystemExit(f"{path}: expected PE32+ magic 0x20B, got {magic:#x}")
PEPY

WIN_GUI_ZIP="$WIN64_DIR/win-x64-gui.zip"
BAD_TRAV_ZIP="$WIN64_DIR/bad-traversal.zip"
python3 - "$WIN_GUI_EXE" "$WIN_GUI_ZIP" "$BAD_TRAV_ZIP" <<'ZIPPY' || gate_abort "create Track D ZIP fixtures failed"
import sys, zipfile

win_gui_exe, win_gui_zip, bad_trav_zip = sys.argv[1:4]
with zipfile.ZipFile(win_gui_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    zf.write(win_gui_exe, arcname="app/win-x64-gui.exe")
with zipfile.ZipFile(bad_trav_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    zf.writestr("../escape.exe", b"MZ\x00\x00bad")
with zipfile.ZipFile(bad_trav_zip, "r") as zf:
    assert "../escape.exe" in zf.namelist(), f"traversal name altered: {zf.namelist()}"
ZIPPY

for f in "$LIB_BIN" "$LAUNCH_BIN" "$VA_WORKER_BIN" "$WRAP_BIN" "$WRAP_INSPECT_BIN" "$PACK_BIN" "$MOCK_GUEST_BIN" "$OPIFEX_BIN" "$TABULAD_BIN" "$FRESCOD_BIN" "$PROBE_BIN" "$X64_CLI_TAR" "$X64_GUI_TAR" "$WIN_CLI_EXE" "$WIN_GUI_EXE" "$WIN_GUI_ZIP" "$BAD_TRAV_ZIP"; do
    [ -f "$f" ] || gate_abort "missing cross-built artifact: $f"
done
ok "prerequisites, cross-builds (--features vaahana-engine), x86_64 ELFs, and Windows PE32+ binaries ($RUST_TARGET)"

# Check 2: Host ELF contract
LIB_SIZE=$(wc -c < "$LIB_BIN" | tr -d ' ')
[ "$LIB_SIZE" -lt 33554432 ] || gate_abort "libperegrinus.so.1 exceeds 32 MiB ($LIB_SIZE bytes)"
"$LLVM_READELF" -d "$LIB_BIN" | grep -q 'SONAME.*\[libperegrinus\.so\.1\]' \
    || gate_abort "libperegrinus.so.1 missing DT_SONAME == libperegrinus.so.1"
if "$LLVM_READELF" -l "$LIB_BIN" | grep -q 'INTERP'; then
    gate_abort "libperegrinus.so.1 unexpectedly has PT_INTERP"
fi
LIB_STRIPPED="$WORK_DIR/libperegrinus.so.1.stripped"
cp "$LIB_BIN" "$LIB_STRIPPED"
"$LLVM_STRIP" --strip-debug "$LIB_STRIPPED" || gate_abort "strip libperegrinus.so.1 failed"
if strings -n 4 "$LIB_STRIPPED" | grep -qiE 'LiberationSans|LiberationMono|LiberationSerif|Selawik-Regular|Selawik-Bold|Selawik-OFL|Open Font License|hidapi'; then
    gate_abort "stripped libperegrinus.so.1 contains disallowed OFL/Liberation/Selawik/hidapi marker"
fi
"$LLVM_READELF" -d "$LAUNCH_BIN" | grep -q 'NEEDED.*\[libperegrinus\.so\.1\]' \
    || gate_abort "launch missing DT_NEEDED libperegrinus.so.1"
"$LLVM_READELF" -d "$VA_WORKER_BIN" | grep -q 'NEEDED.*\[libperegrinus\.so\.1\]' \
    || gate_abort "vaahana-worker missing DT_NEEDED libperegrinus.so.1"
ok "host ELF contract (libperegrinus.so.1=${LIB_SIZE}B < 32MiB, DT_SONAME=libperegrinus.so.1, zero OFL/Selawik/hidapi, launch + vaahana-worker DT_NEEDED)"

# Resolve jail-sysfil app profile parameters on host
PARAMS_FILE="$WORK_DIR/resolved-params.sh"
APP_SYSFIL=$(python3 -I "$ROOT/scripts/sysfil/resolve-profile.py" "$POL" app) \
    || gate_abort "resolve-profile.py app failed"
printf "PARAMS_app='%s'\n" "$APP_SYSFIL" > "$PARAMS_FILE"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="peregrinus-gate-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/peregrinus-gate-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$ATRIUM_KERNEL" "$ATRIUM_NULLFS_KO" "$VAAHANA_LOCK" \
    "$LLVM_STRIP" "$EVIDENCE_DIR" "$RESULTS_FILE" "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" \
    "$LIB_BIN" "$LAUNCH_BIN" "$VA_WORKER_BIN" "$WRAP_BIN" "$WRAP_INSPECT_BIN" \
    "$PACK_BIN" "$MOCK_GUEST_BIN" "$OPIFEX_BIN" "$TABULAD_BIN" "$FRESCOD_BIN" "$PROBE_BIN" "$PARAMS_FILE" \
    "$X64_CLI_TAR" "$X64_GUI_TAR" "$WIN_CLI_EXE" "$WIN_GUI_EXE" "$WIN_GUI_ZIP" "$BAD_TRAV_ZIP" <<'PY' || py_rc=$?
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

(ROOT, VAAHANA, UEFI, BASE_RAW, ATRIUM_KERNEL, ATRIUM_NULLFS_KO, LOCK_PATH,
 LLVM_STRIP, EVIDENCE_DIR, RESULTS_FILE, VM_DIR, RUN_RAW_NAME, STAGE_TAR,
 LIB_BIN, LAUNCH_BIN, VA_WORKER_BIN, WRAP_BIN, WRAP_INSPECT_BIN,
 PACK_BIN, MOCK_GUEST_BIN, OPIFEX_BIN, TABULAD_BIN, FRESCOD_BIN, PROBE_BIN, PARAMS_FILE,
 X64_CLI_TAR, X64_GUI_TAR, WIN_CLI_EXE, WIN_GUI_EXE, WIN_GUI_ZIP, BAD_TRAV_ZIP) = sys.argv[1:32]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "vaahana-peregrinus-serial.log")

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

def send_cmd(proc, reader, cmd, marker, timeout_s=180):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="pg-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arc, src, do_strip in (
            ("libperegrinus.so.1", LIB_BIN, False),
            ("launch", LAUNCH_BIN, True),
            ("vaahana-worker", VA_WORKER_BIN, True),
            ("peregrinus-wrap", WRAP_BIN, True),
            ("peregrinus-wrap-inspect", WRAP_INSPECT_BIN, True),
            ("peregrinus-pack", PACK_BIN, True),
            ("peregrinus-mock-guest", MOCK_GUEST_BIN, True),
            ("opifex", OPIFEX_BIN, True),
            ("tabulad", TABULAD_BIN, True),
            ("frescod", FRESCOD_BIN, True),
            ("peregrinus-vm-probe", PROBE_BIN, True),
            ("resolved-params.sh", PARAMS_FILE, False),
            ("linux-x64-cli-rootfs.tar", X64_CLI_TAR, False),
            ("linux-x64-gui-rootfs.tar", X64_GUI_TAR, False),
            ("win-x64-cli.exe", WIN_CLI_EXE, False),
            ("win-x64-gui.exe", WIN_GUI_EXE, False),
            ("win-x64-gui.zip", WIN_GUI_ZIP, False),
            ("bad-traversal.zip", BAD_TRAV_ZIP, False),
            ("atrium-kernel/kernel", ATRIUM_KERNEL, False),
            ("atrium-kernel/nullfs.ko", ATRIUM_NULLFS_KO, False),
        ):
            dst = os.path.join(td, os.path.basename(arc))
            shutil.copy2(src, dst)
            if do_strip:
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arc)
sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

rows = []
proc = None
lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    vmm_cmd = [
        VAAHANA, "run",
        "--kernel", UEFI,
        "--smp", "4",
        "--mem", "2G",
        "--disk", RUN_RAW,
        "--disk", STAGE_TAR,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        # Stage to guest local disk first; check sysfil kernel support.
        prep = send_cmd(
            proc, reader,
            "mkdir -p /var/tmp/pg-stage && tar xf /dev/vtbd1 -C /var/tmp/pg-stage && "
            "chmod 755 /var/tmp/pg-stage/launch /var/tmp/pg-stage/vaahana-worker "
            "/var/tmp/pg-stage/peregrinus-wrap /var/tmp/pg-stage/peregrinus-wrap-inspect "
            "/var/tmp/pg-stage/peregrinus-pack /var/tmp/pg-stage/peregrinus-mock-guest "
            "/var/tmp/pg-stage/opifex /var/tmp/pg-stage/tabulad /var/tmp/pg-stage/frescod /var/tmp/pg-stage/peregrinus-vm-probe && "
            "chmod 644 /var/tmp/pg-stage/libperegrinus.so.1 /var/tmp/pg-stage/win-x64-cli.exe /var/tmp/pg-stage/win-x64-gui.exe "
            "/var/tmp/pg-stage/win-x64-gui.zip /var/tmp/pg-stage/bad-traversal.zip && "
            "SYSFIL_M=$(sysctl -n security.jail.param.sysfil.mode 2>&1); "
            "echo \"SYSFIL_M=$SYSFIL_M\"",
            "PREP", 180,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-prep.log"), "w") as f:
            f.write(prep)

        sysfil_ready = bool(re.search(r"^SYSFIL_M=\d+\r?$", prep, re.M))
        if not sysfil_ready:
            nb = send_cmd(
                proc, reader,
                "mkdir -p /boot/kernel.atrium && "
                "cp /var/tmp/pg-stage/atrium-kernel/kernel /boot/kernel.atrium/kernel && "
                "chmod 555 /boot/kernel.atrium/kernel && "
                "nextboot -k kernel.atrium && echo NEXTBOOT_OK",
                "NB", 120,
            )
            if "NEXTBOOT_OK" not in nb:
                rows.append(("guest_kernel_sysfil", 1, "failed to nextboot ATRIUM_KERNEL"))
            else:
                p_reb = reader.pos()
                proc.stdin.write(b"shutdown -r now\r")
                proc.stdin.flush()
                _, p2 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
                proc.stdin.write(b"root\r")
                proc.stdin.flush()
                reader.wait_for(rb"root@.*#", 60, start_pos=p2)
                k2 = send_cmd(proc, reader, "uname -a; sysctl -n security.jail.param.sysfil.mode", "K2", 60)
                if re.search(r"^\d+\r?$", k2, re.M):
                    sysfil_ready = True
                    rows.append(("guest_kernel_sysfil", 0, "booted ATRIUM_KERNEL with security.jail.param.sysfil.mode"))
                else:
                    rows.append(("guest_kernel_sysfil", 1, f"rebooted kernel lacks sysfil.mode: {k2.strip()}"))
        else:
            rows.append(("guest_kernel_sysfil", 0, "native kernel has security.jail.param.sysfil.mode"))

        if sysfil_ready:
            send_cmd(proc, reader, "kldstat -q -m nullfs || kldload /var/tmp/pg-stage/atrium-kernel/nullfs.ko || kldload -n nullfs", "KLDN", 30)

        # Check 4: Install /usr/lib/libperegrinus.so.1, verify readelf + ldd.
        elf_out = send_cmd(
            proc, reader,
            "install -m 644 /var/tmp/pg-stage/libperegrinus.so.1 /usr/lib/libperegrinus.so.1 && "
            "SZ=$(stat -f %z /usr/lib/libperegrinus.so.1) && "
            "readelf -d /usr/lib/libperegrinus.so.1 | grep -E 'SONAME|NEEDED' && "
            "ldd /var/tmp/pg-stage/launch && "
            "echo \"ELF_OK size=$SZ\"",
            "ELF", 60,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-elf.log"), "w") as f:
            f.write(elf_out)
        m_sz = re.search(r"ELF_OK size=(\d+)", elf_out)
        if (m_sz and int(m_sz.group(1)) < 33554432
                and "libperegrinus.so.1" in elf_out
                and "/usr/lib/libperegrinus.so.1" in elf_out):
            rows.append(("guest_elf_ldd_readelf", 0, f"/usr/lib/libperegrinus.so.1 ({m_sz.group(1)}B) SONAME + ldd verified"))
        else:
            rows.append(("guest_elf_ldd_readelf", 1, elf_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

        # Check 5: Opifex kind="runtime" pack/verify/unarchive + app .insula bundles.
        pack_out = send_cmd(
            proc, reader,
            "rm -rf /var/tmp/pg-pack && mkdir -p /var/tmp/pg-pack && cd /var/tmp/pg-pack && "
            "openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out plat.pem && "
            "/var/tmp/pg-stage/peregrinus-pack runtime --lib /usr/lib/libperegrinus.so.1 --out rt-dir --arch aarch64 "
            "--archive org.atrium.runtime.peregrinus.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive org.atrium.runtime.peregrinus.insula rt-unpacked && "
            "cmp -s /usr/lib/libperegrinus.so.1 rt-unpacked/libperegrinus.so.1 && "
            "grep -q 'kind = \"runtime\"' rt-unpacked/atrium.toml && "
            "grep -q 'id = \"org.atrium.runtime.peregrinus\"' rt-unpacked/atrium.toml && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.pgcli --name \"Peregrinus CLI\" "
            "--launch /var/tmp/pg-stage/launch --mode cli --entrypoint guest/tool --out cli-app "
            "--archive cli-app.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive cli-app.insula cli-unpacked && "
            "grep -q 'id = \"org.atrium.runtime.peregrinus\"' cli-unpacked/atrium.toml && "
            "echo PACK_VERIFY_OK",
            "PACK", 120,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-opifex-pack.log"), "w") as f:
            f.write(pack_out)
        if "PACK_VERIFY_OK" in pack_out:
            rows.append(("opifex_runtime_pack_and_verify", 0, "org.atrium.runtime.peregrinus runtime + .insula verified"))
        else:
            rows.append(("opifex_runtime_pack_and_verify", 1, pack_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

        # Check 6: CLI mode under jail-sysfil mode=2.
        if sysfil_ready:
            cli_cmd = (
                "J=/var/tmp/pg-jail-cli; "
                "jail -r pg_cli >/dev/null 2>&1 || true; "
                "umount $J/libexec $J/lib $J/usr/lib >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/out && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "install -m 755 /var/tmp/pg-stage/launch $J/bin/launch && "
                "install -m 755 /var/tmp/pg-stage/peregrinus-vm-probe $J/bin/vm-probe && "
                "printf 'schema = 1\\ntarget = \"windows-x86_64\"\\nmode = \"cli\"\\nentrypoint = \"guest/cli.exe\"\\nargs = [\"--print=PEREGRINUS_CLI_OK\", \"--write=out/cli-probe.txt\", \"--exit=7\"]\\n' > $J/peregrinus.toml && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_cli path=$J persist $PARAMS_app >/dev/null && "
                "SMODE=$(jls -j pg_cli -h sysfil.mode | tail -1) && "
                "OUT=$(PEREGRINUS_ENGINE=mock jexec pg_cli /bin/launch); LRC=$?; "
                "DEN1=$(jls -j pg_cli -h sysfil.denied | tail -1) && "
                "WRITE=$(cat $J/out/cli-probe.txt 2>&1 || true) && "
                "jexec pg_cli /bin/vm-probe sysfil-deny; DRC=$?; "
                "DEN2=$(jls -j pg_cli -h sysfil.denied | tail -1) && "
                "jail -r pg_cli >/dev/null 2>&1 || true; "
                "umount $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "echo \"CLI_RES mode=$SMODE lrc=$LRC den1=$DEN1 drc=$DRC den2=$DEN2 out=$OUT write=$WRITE\""
            )
            cli_out = send_cmd(proc, reader, cli_cmd, "CLI", 120)
            with open(os.path.join(EVIDENCE_DIR, "guest-cli-sysfil.log"), "w") as f:
                f.write(cli_out)
            m_cli = re.search(r"CLI_RES mode=(\d+) lrc=(\d+) den1=(\d+) drc=(\d+) den2=(\d+) out=([^\r\n]*) write=([^\r\n]*)", cli_out)
            if (m_cli and m_cli.group(1) == "2" and m_cli.group(2) == "7"
                    and m_cli.group(3) == "0" and m_cli.group(4) == "0"
                    and int(m_cli.group(5)) >= 2
                    and "PEREGRINUS_CLI_OK" in m_cli.group(6)
                    and "PEREGRINUS_CLI_OK" in m_cli.group(7)):
                rows.append(("launch_cli_mode_and_sysfil_enforce", 0, f"sysfil.mode=2, exit=7, stdout+write ok, denied 0->{m_cli.group(5)}"))
            else:
                rows.append(("launch_cli_mode_and_sysfil_enforce", 1, cli_out.strip().replace("\r", "").replace("\n", " | ")[-260:]))
        else:
            rows.append(("launch_cli_mode_and_sysfil_enforce", 1, "skipped because guest sysfil kernel unavailable"))

        # Check 7: Start real frescod + tabulad inside VM.
        gui_boot = send_cmd(
            proc, reader,
            "id _tabula >/dev/null 2>&1 || pw useradd _tabula -u 65039 -d /nonexistent -s /usr/sbin/nologin -c 'Tabula' && "
            "mkdir -p /atrium/sockets/fresco /atrium/sockets/fresco-activation /atrium/sockets/clipboard /var/tmp/pg-gui && "
            "chown _tabula /atrium/sockets/clipboard && chmod 777 /var/tmp/pg-gui && "
            "rm -f /atrium/sockets/fresco/fresco.sock /atrium/sockets/fresco-activation/fresco-activation.sock /atrium/sockets/clipboard/clipboard.sock /var/tmp/pg-gui/inject.sock && "
            "env FRESCOD_SPLIT=0 FRESCOD_RENDERER=compute FRESCOD_HEADLESS_PNG=/var/tmp/pg-gui/screen "
            "FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=/var/tmp/pg-gui/wm.sock "
            "FRESCOD_INPUT_SOCK=/var/tmp/pg-gui/inject.sock FRESCOD_INJECT_ACTIVATION=1 FRESCOD_TOKEN_LIFE_MS=15000 "
            "FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock "
            "daemon -f -o /var/tmp/pg-gui/frescod.log /var/tmp/pg-stage/frescod </dev/null && "
            "i=0; while [ $i -lt 30 ] && ! { test -S /atrium/sockets/fresco/fresco.sock && test -S /atrium/sockets/fresco-activation/fresco-activation.sock && test -S /var/tmp/pg-gui/inject.sock; }; do sleep 1; i=$((i+1)); done && "
            "chmod 666 /atrium/sockets/fresco/fresco.sock /var/tmp/pg-gui/inject.sock && "
            "env TABULA_SOCKET=/atrium/sockets/clipboard/clipboard.sock "
            "TABULA_FRESCOD_ACTIVATION=/atrium/sockets/fresco-activation/fresco-activation.sock "
            "daemon -f -o /var/tmp/pg-gui/tabulad.log -u _tabula /var/tmp/pg-stage/tabulad </dev/null && "
            "i=0; while [ $i -lt 20 ] && ! test -S /atrium/sockets/clipboard/clipboard.sock; do sleep 1; i=$((i+1)); done && "
            "pgrep -x frescod >/dev/null && pgrep -x tabulad >/dev/null && "
            "test -S /atrium/sockets/fresco/fresco.sock && test -S /atrium/sockets/clipboard/clipboard.sock && echo GUI_DAEMONS_OK",
            "DAEMONS", 120,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-daemons-boot.log"), "w") as f:
            f.write(gui_boot)
        daemons_up = "GUI_DAEMONS_OK" in gui_boot
        if daemons_up:
            rows.append(("frescod_and_tabulad_boot", 0, "frescod (headless compute) + tabulad (_tabula) listening"))
        else:
            rows.append(("frescod_and_tabulad_boot", 1, gui_boot.strip().replace("\r", "").replace("\n", " | ")[-240:]))

        if daemons_up:
            # Check 8: launch GUI mode against real frescod (in jail with sysfil.mode=2 if ready).
            gui_launch_cmd = (
                "J=/var/tmp/pg-jail-gui; "
                "jail -r pg_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/atrium/sockets/fresco && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "mount_nullfs -o ro /atrium/sockets/fresco $J/atrium/sockets/fresco && "
                "install -m 755 /var/tmp/pg-stage/launch $J/bin/launch && "
                "printf 'schema = 1\\ntarget = \"windows-x86_64\"\\nmode = \"gui\"\\nentrypoint = \"guest/demo.exe\"\\n[display]\\nlogical_width = 320\\nlogical_height = 240\\n' > $J/peregrinus.toml && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_gui path=$J persist $PARAMS_app >/dev/null && "
                "PEREGRINUS_ENGINE=mock jexec pg_gui /bin/launch; GRC=$?; "
                "DEN=$(jls -j pg_gui -h sysfil.denied | tail -1); "
                "jail -r pg_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "echo \"GUI_LAUNCH grc=$GRC den=$DEN\""
            )
            gl_out = send_cmd(proc, reader, gui_launch_cmd, "GLAUNCH", 120)
            with open(os.path.join(EVIDENCE_DIR, "guest-gui-launch.log"), "w") as f:
                f.write(gl_out)
            m_gl = re.search(r"GUI_LAUNCH grc=(\d+) den=(\d+)", gl_out)
            if m_gl and m_gl.group(1) == "0" and m_gl.group(2) == "0":
                rows.append(("launch_gui_mode_path_a_rgba_and_damage", 0, "launch GUI Path A RGBA+damage ok against real frescod (sysfil.denied=0)"))
            else:
                rows.append(("launch_gui_mode_path_a_rgba_and_damage", 1, gl_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

            # Check 9: > 16 MiB tiled frame upload against real frescod.
            tiled_out = send_cmd(
                proc, reader,
                "FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock /var/tmp/pg-stage/peregrinus-vm-probe tiled; echo TILED_RC=$?",
                "TILED", 120,
            )
            with open(os.path.join(EVIDENCE_DIR, "guest-gui-tiled.log"), "w") as f:
                f.write(tiled_out)
            if "TILED_RC=0" in tiled_out and "tiled ok:" in tiled_out:
                rows.append(("gui_large_tiled_frame_gt_16mib", 0, "2560x2048 (20 MiB > 16 MiB) tiled upload ok on real frescod"))
            else:
                rows.append(("gui_large_tiled_frame_gt_16mib", 1, tiled_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

            # Check 10: HID key round-trip against real frescod.
            hid_out = send_cmd(
                proc, reader,
                "FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock /var/tmp/pg-stage/peregrinus-vm-probe hid-key /var/tmp/pg-gui/inject.sock; echo HID_RC=$?",
                "HID", 120,
            )
            with open(os.path.join(EVIDENCE_DIR, "guest-gui-hid.log"), "w") as f:
                f.write(hid_out)
            if "HID_RC=0" in hid_out and "hid-key ok:" in hid_out:
                rows.append(("gui_hid_key_roundtrip", 0, "real frescod KEY 0x04+Shift -> FEN1 -> [(0x04, 0x41, 0x41)]"))
            else:
                rows.append(("gui_hid_key_roundtrip", 1, hid_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

            # Check 11: Tabula clipboard gating against real frescod + tabulad.
            tab_out = send_cmd(
                proc, reader,
                "FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock TABULA_SOCKET=/atrium/sockets/clipboard/clipboard.sock "
                "/var/tmp/pg-stage/peregrinus-vm-probe tabula /var/tmp/pg-gui/inject.sock; echo TAB_RC=$?",
                "TAB", 120,
            )
            with open(os.path.join(EVIDENCE_DIR, "guest-gui-tabula.log"), "w") as f:
                f.write(tab_out)
            if "TAB_RC=0" in tab_out and "tabula ok:" in tab_out:
                rows.append(("gui_tabula_clipboard_token_gating", 0, "Tabula refused without token, succeeded+single-use with frescod token"))
            else:
                rows.append(("gui_tabula_clipboard_token_gating", 1, tab_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))
        else:
            for name in (
                "launch_gui_mode_path_a_rgba_and_damage",
                "gui_large_tiled_frame_gt_16mib",
                "gui_hid_key_roundtrip",
                "gui_tabula_clipboard_token_gating",
            ):
                rows.append((name, 1, "skipped because frescod/tabulad did not start"))

        # Check 12 (Track B): Opifex target="linux-x86_64" + guest/rootfs.tar .insula pack/verify/unarchive.
        tb_pack_out = send_cmd(
            proc, reader,
            "rm -rf /var/tmp/pg-pack-b && mkdir -p /var/tmp/pg-pack-b && cd /var/tmp/pg-pack-b && "
            "cp /var/tmp/pg-pack/plat.pem plat.pem && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.linuxcli --name \"Linux x64 CLI\" "
            "--launch /var/tmp/pg-stage/launch --target linux-x86_64 --mode cli "
            "--entrypoint guest/bin/linux-x64-cli.elf --guest-image guest/rootfs.tar "
            "--guest /var/tmp/pg-stage/linux-x64-cli-rootfs.tar --out linux-cli-app "
            "--archive linux-cli-app.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive linux-cli-app.insula linux-cli-unpacked && "
            "grep -q 'target = \"linux-x86_64\"' linux-cli-unpacked/peregrinus.toml && "
            "grep -q 'guest_image = \"guest/rootfs.tar\"' linux-cli-unpacked/peregrinus.toml && "
            "grep -q 'id = \"org.atrium.runtime.peregrinus\"' linux-cli-unpacked/atrium.toml && "
            "test -f linux-cli-unpacked/guest/rootfs.tar && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.linuxgui --name \"Linux x64 GUI\" "
            "--launch /var/tmp/pg-stage/launch --target linux-x86_64 --mode gui "
            "--entrypoint guest/bin/linux-x64-gui.elf --guest-image guest/rootfs.tar "
            "--guest /var/tmp/pg-stage/linux-x64-gui-rootfs.tar --out linux-gui-app "
            "--archive linux-gui-app.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive linux-gui-app.insula linux-gui-unpacked && "
            "grep -q 'target = \"linux-x86_64\"' linux-gui-unpacked/peregrinus.toml && "
            "grep -q 'guest_image = \"guest/rootfs.tar\"' linux-gui-unpacked/peregrinus.toml && "
            "grep -q 'graphics = \"fresco\"' linux-gui-unpacked/atrium.toml && "
            "test -f linux-gui-unpacked/guest/rootfs.tar && "
            "echo TRACK_B_PACK_OK",
            "PACKB", 120,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-trackb-pack.log"), "w") as f:
            f.write(tb_pack_out)
        tb_packed = "TRACK_B_PACK_OK" in tb_pack_out
        if tb_packed:
            rows.append(("track_b_opifex_linux_rootfs_pack_and_verify", 0, "linux-x86_64 CLI + GUI .insula bundles (guest/rootfs.tar) packed & unarchived cleanly"))
        else:
            rows.append(("track_b_opifex_linux_rootfs_pack_and_verify", 1, tb_pack_out.strip().replace("\r", "").replace("\n", " | ")[-260:]))

        # Check 13 (Track B): linux-x64-cli.elf (guest/rootfs.tar) through launch -> libperegrinus.so.1 -> Vaahana JIT under sysfil.mode=2.
        if sysfil_ready and tb_packed:
            tb_cli_cmd = (
                "J=/var/tmp/pg-jail-linux-cli; "
                "jail -r pg_linux_cli >/dev/null 2>&1 || true; "
                "umount $J/libexec $J/lib $J/usr/lib >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/overlay && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "cp -R /var/tmp/pg-pack-b/linux-cli-unpacked/* $J/ && "
                "chmod 755 $J/bin/launch && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_linux_cli path=$J persist $PARAMS_app >/dev/null && "
                "SMODE=$(jls -j pg_linux_cli -h sysfil.mode | tail -1) && "
                "OUT=$(HOME=/overlay jexec pg_linux_cli /bin/launch overlay/linux-cli-probe.txt 2>$J/overlay/cli.err); LRC=$?; "
                "DEN=$(jls -j pg_linux_cli -h sysfil.denied | tail -1) && "
                "WRITE=$(cat $J/overlay/linux-cli-probe.txt 2>&1 || true) && "
                "ERR=$(cat $J/overlay/cli.err 2>&1 | tr '\\n' ' ' || true) && "
                "jail -r pg_linux_cli >/dev/null 2>&1 || true; "
                "umount $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "echo \"TB_CLI mode=$SMODE lrc=$LRC den=$DEN out=$OUT write=$WRITE err=$ERR\""
            )
            tb_cli_out = send_cmd(proc, reader, tb_cli_cmd, "TBCLI", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackb-cli.log"), "w") as f:
                f.write(tb_cli_out)
            m_tb_cli = re.search(
                r"TB_CLI mode=(\d+) lrc=(\d+) den=(\d+) out=([^\r\n]*) write=([^\r\n]*) err=([^\r\n]*)",
                tb_cli_out,
            )
            if (m_tb_cli and m_tb_cli.group(1) == "2" and m_tb_cli.group(2) == "42"
                    and m_tb_cli.group(3) == "0"
                    and "LINUX_X64_CLI_OK 1222" in m_tb_cli.group(4)
                    and "LINUX_X64_CLI_OK 1222" in m_tb_cli.group(5)):
                rows.append(("track_b_linux_x64_cli_vaahana_jit", 0, "linux-x64-cli.elf (guest/rootfs.tar) Vaahana JIT exit=42, sysfil.denied=0, LINUX_X64_CLI_OK 1222 + overlay write"))
            else:
                rows.append(("track_b_linux_x64_cli_vaahana_jit", 1, tb_cli_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))
        else:
            rows.append(("track_b_linux_x64_cli_vaahana_jit", 1, "skipped because sysfil kernel or Track B pack unavailable"))

        # Check 14 (Track B): linux-x64-gui.elf (guest/rootfs.tar) through launch -> libperegrinus.so.1 -> Vaahana JIT + FEN1 + real frescod HID.
        if sysfil_ready and daemons_up and tb_packed:
            tb_gui_cmd = (
                "J=/var/tmp/pg-jail-linux-gui; "
                "jail -r pg_linux_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/atrium/sockets/fresco $J/overlay $J/out && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "mount_nullfs -o ro /atrium/sockets/fresco $J/atrium/sockets/fresco && "
                "cp -R /var/tmp/pg-pack-b/linux-gui-unpacked/* $J/ && "
                "chmod 755 $J/bin/launch && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_linux_gui path=$J persist $PARAMS_app >/dev/null && "
                "SMODE=$(jls -j pg_linux_gui -h sysfil.mode | tail -1) && "
                "HOME=/overlay jexec pg_linux_gui /bin/launch >$J/out/gui.stdout 2>$J/out/gui.stderr & "
                "LPID=$!; "
                "i=0; while [ $i -lt 150 ]; do "
                "if grep -q 'FEN1_ACK_OK' $J/out/gui.stdout 2>/dev/null; then break; fi; "
                "if ! kill -0 $LPID 2>/dev/null; then break; fi; "
                "sleep 0.2; i=$((i+1)); "
                "done; "
                "if grep -q 'FEN1_ACK_OK' $J/out/gui.stdout 2>/dev/null; then "
                "/var/tmp/pg-stage/peregrinus-vm-probe inject /var/tmp/pg-gui/inject.sock || true; "
                "fi; "
                "w=0; while [ $w -lt 100 ] && kill -0 $LPID 2>/dev/null; do sleep 0.2; w=$((w+1)); done; "
                "if kill -0 $LPID 2>/dev/null; then kill -TERM $LPID 2>/dev/null || true; sleep 0.5; kill -KILL $LPID 2>/dev/null || true; fi; "
                "wait $LPID; GRC=$?; "
                "DEN=$(jls -j pg_linux_gui -h sysfil.denied | tail -1) && "
                "jail -r pg_linux_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "OUT=$(tr '\\n' ' ' < $J/out/gui.stdout 2>/dev/null || true); "
                "ERR=$(tail -20 $J/out/gui.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "echo \"TB_GUI mode=$SMODE grc=$GRC den=$DEN out=$OUT err=$ERR\""
            )
            tb_gui_out = send_cmd(proc, reader, tb_gui_cmd, "TBGUI", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackb-gui.log"), "w") as f:
                f.write(tb_gui_out)
            m_tb_gui = re.search(
                r"TB_GUI mode=(\d+) grc=(\d+) den=(\d+) out=([^\r\n]*) err=([^\r\n]*)",
                tb_gui_out,
            )
            if (m_tb_gui and m_tb_gui.group(1) == "2" and m_tb_gui.group(2) == "0"
                    and m_tb_gui.group(3) == "0"
                    and "FEN1_ACK_OK" in m_tb_gui.group(4)
                    and "LINUX_X64_GUI_OK usage=0x0004 mods=0x02" in m_tb_gui.group(4)):
                rows.append(("track_b_linux_x64_gui_fresco_hid_roundtrip", 0, "linux-x64-gui.elf (guest/rootfs.tar) Vaahana JIT + FEN1 ACK + live frescod HID (usage=0x0004 mods=0x02), sysfil.denied=0, exit=0"))
            else:
                rows.append(("track_b_linux_x64_gui_fresco_hid_roundtrip", 1, tb_gui_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))
        else:
            rows.append(("track_b_linux_x64_gui_fresco_hid_roundtrip", 1, "skipped because sysfil/daemons/pack unavailable"))

        # Check 18 (Track C): Opifex target="windows-x86_64" + guest/app.exe .insula pack/verify/unarchive (no rootfs.tar).
        tc_pack_out = send_cmd(
            proc, reader,
            "rm -rf /var/tmp/pg-pack-c && mkdir -p /var/tmp/pg-pack-c && cd /var/tmp/pg-pack-c && "
            "cp /var/tmp/pg-pack/plat.pem plat.pem && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.wincli --name \"Win x64 CLI\" "
            "--launch /var/tmp/pg-stage/launch --target windows-x86_64 --mode cli "
            "--entrypoint guest/app.exe --guest /var/tmp/pg-stage/win-x64-cli.exe "
            "--out win-cli-app --archive win-cli-app.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive win-cli-app.insula win-cli-unpacked && "
            "grep -q 'target = \"windows-x86_64\"' win-cli-unpacked/peregrinus.toml && "
            "grep -q 'entrypoint = \"guest/app.exe\"' win-cli-unpacked/peregrinus.toml && "
            "grep -q 'id = \"org.atrium.runtime.peregrinus\"' win-cli-unpacked/atrium.toml && "
            "test -f win-cli-unpacked/guest/app.exe && "
            "! test -e win-cli-unpacked/guest/rootfs.tar && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.wingui --name \"Win x64 GUI\" "
            "--launch /var/tmp/pg-stage/launch --target windows-x86_64 --mode gui "
            "--entrypoint guest/app.exe --guest /var/tmp/pg-stage/win-x64-gui.exe "
            "--out win-gui-app --archive win-gui-app.insula --sign plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive win-gui-app.insula win-gui-unpacked && "
            "grep -q 'target = \"windows-x86_64\"' win-gui-unpacked/peregrinus.toml && "
            "grep -q 'entrypoint = \"guest/app.exe\"' win-gui-unpacked/peregrinus.toml && "
            "grep -q 'graphics = \"fresco\"' win-gui-unpacked/atrium.toml && "
            "test -f win-gui-unpacked/guest/app.exe && "
            "! test -e win-gui-unpacked/guest/rootfs.tar && "
            "echo TRACK_C_PACK_OK",
            "PACKC", 120,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-trackc-pack.log"), "w") as f:
            f.write(tc_pack_out)
        tc_packed = "TRACK_C_PACK_OK" in tc_pack_out
        if tc_packed:
            rows.append(("track_c_opifex_windows_pe_pack_and_verify", 0, "windows-x86_64 CLI + GUI .insula bundles (guest/app.exe, no rootfs.tar) packed & unarchived cleanly"))
        else:
            rows.append(("track_c_opifex_windows_pe_pack_and_verify", 1, tc_pack_out.strip().replace("\r", "").replace("\n", " | ")[-260:]))

        # Check 19 (Track C): win-x64-cli.exe through launch -> libperegrinus.so.1 -> Vaahana JIT + Atrium Dark theme under sysfil.mode=2.
        if sysfil_ready and tc_packed:
            tc_cli_cmd = (
                "J=/var/tmp/pg-jail-win-cli; "
                "jail -r pg_win_cli >/dev/null 2>&1 || true; "
                "umount $J/libexec $J/lib $J/usr/lib >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/overlay && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "cp -R /var/tmp/pg-pack-c/win-cli-unpacked/* $J/ && "
                "chmod 755 $J/bin/launch && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_win_cli path=$J persist $PARAMS_app >/dev/null && "
                "SMODE=$(jls -j pg_win_cli -h sysfil.mode | tail -1) && "
                "OUT=$(HOME=/overlay PEREGRINUS_THEME=atrium-dark jexec pg_win_cli /bin/launch 2>$J/overlay/cli.err); LRC=$?; "
                "DEN=$(jls -j pg_win_cli -h sysfil.denied | tail -1) && "
                "ERR=$(cat $J/overlay/cli.err 2>&1 | tr '\\n' ' ' || true) && "
                "jail -r pg_win_cli >/dev/null 2>&1 || true; "
                "umount $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "echo \"TC_CLI mode=$SMODE lrc=$LRC den=$DEN out=$OUT err=$ERR\""
            )
            tc_cli_out = send_cmd(proc, reader, tc_cli_cmd, "TCCLI", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackc-cli.log"), "w") as f:
                f.write(tc_cli_out)
            m_tc_cli = re.search(
                r"TC_CLI mode=(\d+) lrc=(\d+) den=(\d+) out=([^\r\n]*) err=([^\r\n]*)",
                tc_cli_out,
            )
            if (m_tc_cli and m_tc_cli.group(1) == "2" and m_tc_cli.group(2) == "42"
                    and m_tc_cli.group(3) == "0"
                    and "WIN_X64_CLI_OK color=0x002e2822 mem=1222" in m_tc_cli.group(4)):
                rows.append(("track_c_win_x64_cli_vaahana_jit_and_theme", 0, "win-x64-cli.exe Vaahana JIT exit=42, sysfil.denied=0, WIN_X64_CLI_OK color=0x002e2822 mem=1222"))
            else:
                rows.append(("track_c_win_x64_cli_vaahana_jit_and_theme", 1, tc_cli_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))
        else:
            rows.append(("track_c_win_x64_cli_vaahana_jit_and_theme", 1, "skipped because sysfil kernel or Track C pack unavailable"))

        # Check 20 (Track C): win-x64-gui.exe through launch -> libperegrinus.so.1 -> Vaahana JIT + FEN1 + real frescod HID.
        if sysfil_ready and daemons_up and tc_packed:
            tc_gui_cmd = (
                "J=/var/tmp/pg-jail-win-gui; "
                "jail -r pg_win_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "rm -rf $J && mkdir -p $J/bin $J/libexec $J/lib $J/usr/lib $J/atrium/sockets/fresco $J/overlay $J/out && "
                "mount_nullfs -o ro /libexec $J/libexec && "
                "mount_nullfs -o ro /lib $J/lib && "
                "mount_nullfs -o ro /usr/lib $J/usr/lib && "
                "mount_nullfs -o ro /atrium/sockets/fresco $J/atrium/sockets/fresco && "
                "cp -R /var/tmp/pg-pack-c/win-gui-unpacked/* $J/ && "
                "chmod 755 $J/bin/launch && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_win_gui path=$J persist $PARAMS_app >/dev/null && "
                "SMODE=$(jls -j pg_win_gui -h sysfil.mode | tail -1) && "
                "HOME=/overlay PEREGRINUS_THEME=atrium-dark jexec pg_win_gui /bin/launch >$J/out/gui.stdout 2>$J/out/gui.stderr & "
                "LPID=$!; "
                "i=0; while [ $i -lt 150 ]; do "
                "if grep -q 'WIN_X64_GUI_PAINT_OK' $J/out/gui.stdout 2>/dev/null; then break; fi; "
                "if ! kill -0 $LPID 2>/dev/null; then break; fi; "
                "sleep 0.2; i=$((i+1)); "
                "done; "
                "if grep -q 'WIN_X64_GUI_PAINT_OK' $J/out/gui.stdout 2>/dev/null; then "
                "sleep 0.5; "
                "/var/tmp/pg-stage/peregrinus-vm-probe inject /var/tmp/pg-gui/inject.sock || true; "
                "fi; "
                "w=0; while [ $w -lt 100 ] && kill -0 $LPID 2>/dev/null; do sleep 0.2; w=$((w+1)); done; "
                "if kill -0 $LPID 2>/dev/null; then kill -TERM $LPID 2>/dev/null || true; sleep 0.5; kill -KILL $LPID 2>/dev/null || true; fi; "
                "wait $LPID; GRC=$?; "
                "DEN=$(jls -j pg_win_gui -h sysfil.denied | tail -1) && "
                "jail -r pg_win_gui >/dev/null 2>&1 || true; "
                "umount $J/atrium/sockets/fresco $J/usr/lib $J/lib $J/libexec >/dev/null 2>&1 || true; "
                "OUT=$(tr '\\n' ' ' < $J/out/gui.stdout 2>/dev/null || true); "
                "ERR=$(tail -20 $J/out/gui.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "echo \"TC_GUI mode=$SMODE grc=$GRC den=$DEN out=$OUT err=$ERR\""
            )
            tc_gui_out = send_cmd(proc, reader, tc_gui_cmd, "TCGUI", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackc-gui.log"), "w") as f:
                f.write(tc_gui_out)
            m_tc_gui = re.search(
                r"TC_GUI mode=(\d+) grc=(\d+) den=(\d+) out=([^\r\n]*) err=([^\r\n]*)",
                tc_gui_out,
            )
            if (m_tc_gui and m_tc_gui.group(1) == "2" and m_tc_gui.group(2) == "0"
                    and m_tc_gui.group(3) == "0"
                    and "WIN_X64_GUI_PAINT_OK" in m_tc_gui.group(4)
                    and "WIN_X64_GUI_KEY_OK vk=0x41" in m_tc_gui.group(4)):
                rows.append(("track_c_win_x64_gui_fresco_hid_roundtrip", 0, "win-x64-gui.exe Vaahana JIT + WM_PAINT + live frescod HID (WM_KEYDOWN vk=0x41), sysfil.denied=0, exit=0"))
            else:
                rows.append(("track_c_win_x64_gui_fresco_hid_roundtrip", 1, tc_gui_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))
        else:
            rows.append(("track_c_win_x64_gui_fresco_hid_roundtrip", 1, "skipped because sysfil/daemons/pack unavailable"))

        # Track D Check 21: peregrinus-wrap PE32+ + Deflate .zip + traversal refusal + local-wrap key separation.
        td_wrap_cmd = (
            "rm -rf /var/tmp/pg-wrap && mkdir -p /var/tmp/pg-wrap && "
            "test -f /var/tmp/pg-pack/plat.pem && "
            "openssl pkey -in /var/tmp/pg-pack/plat.pem -pubout -out /var/tmp/pg-pack/plat.pub.pem && "
            "CLI_W=$(/var/tmp/pg-stage/peregrinus-wrap /var/tmp/pg-stage/win-x64-cli.exe "
            "--inspector /var/tmp/pg-stage/peregrinus-wrap-inspect "
            "--launch /var/tmp/pg-stage/launch "
            "--key-dir /var/tmp/pg-wrap/keys "
            "--out /var/tmp/pg-wrap/cli-bundle "
            "--archive /var/tmp/pg-wrap/cli.insula) && "
            "echo \"$CLI_W\" | grep -q 'cap_entered=true' && "
            "GUI_W=$(/var/tmp/pg-stage/peregrinus-wrap /var/tmp/pg-stage/win-x64-gui.zip "
            "--inspector /var/tmp/pg-stage/peregrinus-wrap-inspect "
            "--launch /var/tmp/pg-stage/launch "
            "--key-dir /var/tmp/pg-wrap/keys "
            "--out /var/tmp/pg-wrap/gui-bundle "
            "--archive /var/tmp/pg-wrap/gui.insula) && "
            "echo \"$GUI_W\" | grep -q 'cap_entered=true' && "
            "/var/tmp/pg-stage/opifex unarchive /var/tmp/pg-wrap/cli.insula /var/tmp/pg-wrap/cli-unpacked && "
            "/var/tmp/pg-stage/opifex unarchive /var/tmp/pg-wrap/gui.insula /var/tmp/pg-wrap/gui-unpacked && "
            "grep -q 'syscalls = \"app\"' /var/tmp/pg-wrap/cli-unpacked/atrium.toml && "
            "! grep -qE '^(network|audio|files|graphics)[[:space:]]*=' /var/tmp/pg-wrap/cli-unpacked/atrium.toml && "
            "grep -q 'syscalls = \"app\"' /var/tmp/pg-wrap/gui-unpacked/atrium.toml && "
            "grep -q 'graphics = \"fresco\"' /var/tmp/pg-wrap/gui-unpacked/atrium.toml && "
            "! grep -qE '^(network|audio|files)[[:space:]]*=' /var/tmp/pg-wrap/gui-unpacked/atrium.toml && "
            "grep -q 'entrypoint = \"guest/win-x64-cli.exe\"' /var/tmp/pg-wrap/cli-unpacked/peregrinus.toml && "
            "grep -q 'entrypoint = \"guest/app/win-x64-gui.exe\"' /var/tmp/pg-wrap/gui-unpacked/peregrinus.toml && "
            "test -f /var/tmp/pg-wrap/cli-unpacked/guest/win-x64-cli.exe && "
            "test -f /var/tmp/pg-wrap/gui-unpacked/guest/app/win-x64-gui.exe && "
            "/var/tmp/pg-stage/peregrinus-vm-probe verify-sig /var/tmp/pg-wrap/cli-unpacked /var/tmp/pg-wrap/keys/local-wrap.pub.pem && "
            "/var/tmp/pg-stage/peregrinus-vm-probe verify-sig /var/tmp/pg-wrap/gui-unpacked /var/tmp/pg-wrap/keys/local-wrap.pub.pem && "
            "! /var/tmp/pg-stage/peregrinus-vm-probe verify-sig /var/tmp/pg-wrap/cli-unpacked /var/tmp/pg-pack/plat.pub.pem 2>/dev/null && "
            "! /var/tmp/pg-stage/peregrinus-vm-probe verify-sig /var/tmp/pg-wrap/gui-unpacked /var/tmp/pg-pack/plat.pub.pem 2>/dev/null && "
            "! /var/tmp/pg-stage/peregrinus-wrap /var/tmp/pg-stage/bad-traversal.zip "
            "--inspector /var/tmp/pg-stage/peregrinus-wrap-inspect "
            "--launch /var/tmp/pg-stage/launch "
            "--key-dir /var/tmp/pg-wrap/keys "
            "--out /var/tmp/pg-wrap/bad-bundle 2>/var/tmp/pg-wrap/bad-zip.err && "
            "! /var/tmp/pg-stage/peregrinus-wrap /var/tmp/pg-stage/win-x64-cli.exe "
            "--inspector /var/tmp/pg-stage/peregrinus-wrap-inspect "
            "--launch /var/tmp/pg-stage/launch "
            "--key-dir /etc/atrium/publishers "
            "--out /var/tmp/pg-wrap/bad-key-bundle 2>/var/tmp/pg-wrap/bad-key.err && "
            "echo TRACK_D_WRAP_OK"
        )
        td_wrap_out = send_cmd(proc, reader, td_wrap_cmd, "TDWRAP", 120)
        with open(os.path.join(EVIDENCE_DIR, "guest-trackd-wrap.log"), "w") as f:
            f.write(td_wrap_out)
        if "TRACK_D_WRAP_OK" in td_wrap_out:
            rows.append(("track_d_peregrinus_wrap_pe_zip_and_local_key_sep", 0, "Capsicum wrap PE32+ + Deflate .zip + traversal/.etc refusal + local-wrap.pub.pem key separation"))
        else:
            rows.append(("track_d_peregrinus_wrap_pe_zip_and_local_key_sep", 1, td_wrap_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))

        # Track D Check 22: worker split pack + manifest validate + vaahana-worker DT_NEEDED.
        td_pack_cmd = (
            "rm -rf /var/tmp/pg-pack-d && mkdir -p /var/tmp/pg-pack-d && "
            "test -f /var/tmp/pg-pack/plat.pem && test -f /var/tmp/pg-pack/plat.pub.pem && "
            "/var/tmp/pg-stage/peregrinus-pack app --id org.example.winguiw --name \"Win x64 GUI Worker\" "
            "--launch /var/tmp/pg-stage/launch --worker /var/tmp/pg-stage/vaahana-worker --isolation worker "
            "--target windows-x86_64 --mode gui --entrypoint guest/app.exe --guest /var/tmp/pg-stage/win-x64-gui.exe "
            "--out /var/tmp/pg-pack-d/win-gui-w --archive /var/tmp/pg-pack-d/win-gui-w.insula --sign /var/tmp/pg-pack/plat.pem && "
            "/var/tmp/pg-stage/opifex unarchive /var/tmp/pg-pack-d/win-gui-w.insula /var/tmp/pg-pack-d/win-gui-w-unpacked && "
            "grep -q 'isolation = \"worker\"' /var/tmp/pg-pack-d/win-gui-w-unpacked/peregrinus.toml && "
            "grep -q '\\[\\[workers\\]\\]' /var/tmp/pg-pack-d/win-gui-w-unpacked/atrium.toml && "
            "test -x /var/tmp/pg-pack-d/win-gui-w-unpacked/bin/vaahana-worker && "
            "readelf -d /var/tmp/pg-pack-d/win-gui-w-unpacked/bin/vaahana-worker | grep -q 'NEEDED.*\\[libperegrinus\\.so\\.1\\]' && "
            "/var/tmp/pg-stage/peregrinus-vm-probe verify-sig /var/tmp/pg-pack-d/win-gui-w-unpacked /var/tmp/pg-pack/plat.pub.pem && "
            "echo TRACK_D_PACK_OK"
        )
        td_pack_out = send_cmd(proc, reader, td_pack_cmd, "TDPACK", 120)
        with open(os.path.join(EVIDENCE_DIR, "guest-trackd-pack.log"), "w") as f:
            f.write(td_pack_out)
        td_packed = "TRACK_D_PACK_OK" in td_pack_out
        if td_packed:
            rows.append(("track_d_worker_split_pack_and_manifest_validate", 0, "worker-isolated win-gui-w.insula unpacked: isolation=worker, [[workers]], executable vaahana-worker DT_NEEDED"))
        else:
            rows.append(("track_d_worker_split_pack_and_manifest_validate", 1, td_pack_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))

        # Track D Check 23: Two-process worker Win64 GUI + real frescod + live HID.
        if sysfil_ready and daemons_up and td_packed:
            td_gui_cmd = (
                "J_P=/var/tmp/pg-jail-d-parent; "
                "J_W=/var/tmp/pg-jail-d-worker; "
                "jail -r pg_d_parent >/dev/null 2>&1 || true; "
                "jail -r pg_d_worker >/dev/null 2>&1 || true; "
                "umount $J_P/atrium/sockets/workers $J_P/atrium/sockets/fresco $J_P/usr/lib $J_P/lib $J_P/libexec >/dev/null 2>&1 || true; "
                "umount $J_W/dev $J_W/usr/lib $J_W/lib $J_W/libexec >/dev/null 2>&1 || true; "
                "rm -rf $J_P $J_W /var/tmp/pg-d-workers /var/tmp/pg-d-worker.stdout /var/tmp/pg-d-worker.stderr /var/tmp/pg-d-broker.log && "
                "mkdir -p $J_P/bin $J_P/libexec $J_P/lib $J_P/usr/lib $J_P/atrium/sockets/fresco $J_P/atrium/sockets/workers $J_P/overlay $J_P/out /var/tmp/pg-d-workers && "
                "mkdir -p $J_W/bin $J_W/libexec $J_W/lib $J_W/usr/lib $J_W/dev $J_W/guest $J_W/overlay && "
                "chmod 755 /var/tmp/pg-d-workers && "
                "cp -R /var/tmp/pg-pack-d/win-gui-w-unpacked/* $J_P/ && "
                "install -m 755 /var/tmp/pg-pack-d/win-gui-w-unpacked/bin/vaahana-worker $J_W/bin/vaahana-worker && "
                "install -m 644 /var/tmp/pg-pack-d/win-gui-w-unpacked/guest/app.exe $J_W/guest/app.exe && "
                "install -m 644 /var/tmp/pg-pack-d/win-gui-w-unpacked/peregrinus.toml $J_W/peregrinus.toml && "
                "chmod 755 $J_P/bin/launch && "
                "mount_nullfs -o ro /libexec $J_P/libexec && "
                "mount_nullfs -o ro /lib $J_P/lib && "
                "mount_nullfs -o ro /usr/lib $J_P/usr/lib && "
                "mount_nullfs -o ro /atrium/sockets/fresco $J_P/atrium/sockets/fresco && "
                "mount_nullfs -o ro /var/tmp/pg-d-workers $J_P/atrium/sockets/workers && "
                "mount_nullfs -o ro /libexec $J_W/libexec && "
                "mount_nullfs -o ro /lib $J_W/lib && "
                "mount_nullfs -o ro /usr/lib $J_W/usr/lib && "
                "mount -t devfs devfs $J_W/dev && "
                "devfs -m $J_W/dev rule apply hide && "
                "devfs -m $J_W/dev rule apply path null unhide && "
                "devfs -m $J_W/dev rule apply path zero unhide && "
                "devfs -m $J_W/dev rule apply path urandom unhide && "
                "! test -e $J_W/atrium/sockets && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_d_parent path=$J_P persist $PARAMS_app >/dev/null && "
                "jail -c name=pg_d_worker path=$J_W persist $PARAMS_app >/dev/null && "
                "SMODE_P=$(jls -j pg_d_parent -h sysfil.mode | tail -1) && "
                "SMODE_W=$(jls -j pg_d_worker -h sysfil.mode | tail -1); "
                "/var/tmp/pg-stage/peregrinus-vm-probe worker-broker /var/tmp/pg-d-workers/workers.sock pg_d_worker /var/tmp/pg-d-worker.stdout /var/tmp/pg-d-worker.stderr >/var/tmp/pg-d-broker.log 2>&1 & "
                "BPID=$!; "
                "s=0; while [ $s -lt 50 ] && ! test -S /var/tmp/pg-d-workers/workers.sock; do "
                "if ! kill -0 $BPID 2>/dev/null; then break; fi; "
                "sleep 0.2; s=$((s+1)); "
                "done; "
                "HOME=/overlay PEREGRINUS_THEME=atrium-dark jexec pg_d_parent /bin/launch >$J_P/out/p.stdout 2>$J_P/out/p.stderr & "
                "LPID=$!; "
                "i=0; while [ $i -lt 150 ]; do "
                "if grep -q 'WIN_X64_GUI_PAINT_OK' /var/tmp/pg-d-worker.stdout 2>/dev/null; then break; fi; "
                "if ! kill -0 $LPID 2>/dev/null; then break; fi; "
                "sleep 0.2; i=$((i+1)); "
                "done; "
                "if grep -q 'WIN_X64_GUI_PAINT_OK' /var/tmp/pg-d-worker.stdout 2>/dev/null; then "
                "sleep 0.5; "
                "/var/tmp/pg-stage/peregrinus-vm-probe inject /var/tmp/pg-gui/inject.sock || true; "
                "fi; "
                "w=0; while [ $w -lt 100 ] && kill -0 $LPID 2>/dev/null; do sleep 0.2; w=$((w+1)); done; "
                "if kill -0 $LPID 2>/dev/null; then kill -TERM $LPID 2>/dev/null || true; sleep 0.5; kill -KILL $LPID 2>/dev/null || true; fi; "
                "wait $LPID; PRC=$?; "
                "wb=0; while [ $wb -lt 50 ] && kill -0 $BPID 2>/dev/null; do sleep 0.2; wb=$((wb+1)); done; "
                "if kill -0 $BPID 2>/dev/null; then kill -TERM $BPID 2>/dev/null || true; sleep 0.2; kill -KILL $BPID 2>/dev/null || true; fi; "
                "wait $BPID; BRC=$?; "
                "DEN_P=$(jls -j pg_d_parent -h sysfil.denied | tail -1) && "
                "DEN_W=$(jls -j pg_d_worker -h sysfil.denied | tail -1) && "
                "jail -r pg_d_parent >/dev/null 2>&1 || true; "
                "jail -r pg_d_worker >/dev/null 2>&1 || true; "
                "umount $J_P/atrium/sockets/workers $J_P/atrium/sockets/fresco $J_P/usr/lib $J_P/lib $J_P/libexec >/dev/null 2>&1 || true; "
                "umount $J_W/dev $J_W/usr/lib $J_W/lib $J_W/libexec >/dev/null 2>&1 || true; "
                "WOUT=$(tr '\\n' ' ' < /var/tmp/pg-d-worker.stdout 2>/dev/null || true); "
                "WERR=$(tail -20 /var/tmp/pg-d-worker.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "PERR=$(tail -20 $J_P/out/p.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "BERR=$(tail -20 /var/tmp/pg-d-broker.log 2>/dev/null | tr '\\n' ' ' || true); "
                "echo \"TD_GUI mode_p=$SMODE_P mode_w=$SMODE_W prc=$PRC brc=$BRC den_p=$DEN_P den_w=$DEN_W wout=$WOUT werr=$WERR perr=$PERR berr=$BERR\""
            )
            td_gui_out = send_cmd(proc, reader, td_gui_cmd, "TDGUI", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackd-gui.log"), "w") as f:
                f.write(td_gui_out)
            m_td_gui = re.search(
                r"TD_GUI mode_p=(\d+) mode_w=(\d+) prc=(\d+) brc=(\d+) den_p=(\d+) den_w=(\d+) wout=([^\r\n]*) werr=([^\r\n]*) perr=([^\r\n]*) berr=([^\r\n]*)",
                td_gui_out,
            )
            if (m_td_gui and m_td_gui.group(1) == "2" and m_td_gui.group(2) == "2"
                    and m_td_gui.group(3) == "0" and m_td_gui.group(4) == "0"
                    and m_td_gui.group(5) == "0" and m_td_gui.group(6) == "0"
                    and "WIN_X64_GUI_PAINT_OK" in m_td_gui.group(7)
                    and "WIN_X64_GUI_KEY_OK vk=0x41" in m_td_gui.group(7)):
                rows.append(("track_d_two_process_worker_win_gui_fresco_hid", 0, "two-process pg_d_parent + zero-socket pg_d_worker Win64 GUI + live HID vk=0x41, both sysfil.mode=2 denied=0, exit=0"))
            else:
                rows.append(("track_d_two_process_worker_win_gui_fresco_hid", 1, td_gui_out.strip().replace("\r", "").replace("\n", " | ")[-320:]))
        else:
            rows.append(("track_d_two_process_worker_win_gui_fresco_hid", 1, "skipped because sysfil/daemons/Track D pack unavailable"))

        # Track D Check 24: Two-process Capsicum worker confinement (mock GUI guest after cap_enter()).
        if sysfil_ready and daemons_up:
            td_cap_cmd = (
                "mkdir -p /var/tmp/pg-pack-d && "
                "/var/tmp/pg-stage/peregrinus-pack app --id org.example.capmockw --name \"Capsicum Mock Worker\" "
                "--launch /var/tmp/pg-stage/launch --worker /var/tmp/pg-stage/vaahana-worker --isolation worker "
                "--target windows-x86_64 --mode gui --entrypoint guest/app.exe "
                "--out /var/tmp/pg-pack-d/cap-mock-w --sign /var/tmp/pg-pack/plat.pem && "
                "J_CP=/var/tmp/pg-jail-d-cap-parent; "
                "J_CW=/var/tmp/pg-jail-d-cap-worker; "
                "jail -r pg_d_cap_parent >/dev/null 2>&1 || true; "
                "jail -r pg_d_cap_worker >/dev/null 2>&1 || true; "
                "umount $J_CP/atrium/sockets/workers $J_CP/atrium/sockets/fresco $J_CP/usr/lib $J_CP/lib $J_CP/libexec >/dev/null 2>&1 || true; "
                "umount $J_CW/dev $J_CW/usr/lib $J_CW/lib $J_CW/libexec >/dev/null 2>&1 || true; "
                "rm -rf $J_CP $J_CW /var/tmp/pg-d-cap /var/tmp/pg-d-cap-worker.stdout /var/tmp/pg-d-cap-worker.stderr /var/tmp/pg-d-cap-broker.log && "
                "mkdir -p $J_CP/bin $J_CP/libexec $J_CP/lib $J_CP/usr/lib $J_CP/atrium/sockets/fresco $J_CP/atrium/sockets/workers $J_CP/overlay $J_CP/out /var/tmp/pg-d-cap && "
                "mkdir -p $J_CW/bin $J_CW/libexec $J_CW/lib $J_CW/usr/lib $J_CW/dev $J_CW/guest $J_CW/overlay && "
                "chmod 755 /var/tmp/pg-d-cap && "
                "cp -R /var/tmp/pg-pack-d/cap-mock-w/* $J_CP/ && "
                "install -m 755 /var/tmp/pg-pack-d/cap-mock-w/bin/vaahana-worker $J_CW/bin/vaahana-worker && "
                "install -m 644 /var/tmp/pg-pack-d/cap-mock-w/guest/app.exe $J_CW/guest/app.exe && "
                "install -m 644 /var/tmp/pg-pack-d/cap-mock-w/peregrinus.toml $J_CW/peregrinus.toml && "
                "chmod 755 $J_CP/bin/launch && "
                "mount_nullfs -o ro /libexec $J_CP/libexec && "
                "mount_nullfs -o ro /lib $J_CP/lib && "
                "mount_nullfs -o ro /usr/lib $J_CP/usr/lib && "
                "mount_nullfs -o ro /atrium/sockets/fresco $J_CP/atrium/sockets/fresco && "
                "mount_nullfs -o ro /var/tmp/pg-d-cap $J_CP/atrium/sockets/workers && "
                "mount_nullfs -o ro /libexec $J_CW/libexec && "
                "mount_nullfs -o ro /lib $J_CW/lib && "
                "mount_nullfs -o ro /usr/lib $J_CW/usr/lib && "
                "mount -t devfs devfs $J_CW/dev && "
                "devfs -m $J_CW/dev rule apply hide && "
                "devfs -m $J_CW/dev rule apply path null unhide && "
                "devfs -m $J_CW/dev rule apply path zero unhide && "
                "devfs -m $J_CW/dev rule apply path urandom unhide && "
                "! test -e $J_CW/atrium/sockets && "
                ". /var/tmp/pg-stage/resolved-params.sh && "
                "jail -c name=pg_d_cap_parent path=$J_CP persist $PARAMS_app >/dev/null && "
                "jail -c name=pg_d_cap_worker path=$J_CW persist $PARAMS_app >/dev/null && "
                "SMODE_P=$(jls -j pg_d_cap_parent -h sysfil.mode | tail -1) && "
                "SMODE_W=$(jls -j pg_d_cap_worker -h sysfil.mode | tail -1); "
                "/var/tmp/pg-stage/peregrinus-vm-probe worker-broker /var/tmp/pg-d-cap/workers.sock pg_d_cap_worker /var/tmp/pg-d-cap-worker.stdout /var/tmp/pg-d-cap-worker.stderr >/var/tmp/pg-d-cap-broker.log 2>&1 & "
                "CBPID=$!; "
                "s=0; while [ $s -lt 50 ] && ! test -S /var/tmp/pg-d-cap/workers.sock; do "
                "if ! kill -0 $CBPID 2>/dev/null; then break; fi; "
                "sleep 0.2; s=$((s+1)); "
                "done; "
                "HOME=/overlay PEREGRINUS_ENGINE=mock jexec pg_d_cap_parent /bin/launch >$J_CP/out/p.stdout 2>$J_CP/out/p.stderr & "
                "CLPID=$!; "
                "w=0; while [ $w -lt 150 ] && kill -0 $CLPID 2>/dev/null; do sleep 0.2; w=$((w+1)); done; "
                "if kill -0 $CLPID 2>/dev/null; then kill -TERM $CLPID 2>/dev/null || true; sleep 0.5; kill -KILL $CLPID 2>/dev/null || true; fi; "
                "wait $CLPID; PRC=$?; "
                "wb=0; while [ $wb -lt 50 ] && kill -0 $CBPID 2>/dev/null; do sleep 0.2; wb=$((wb+1)); done; "
                "if kill -0 $CBPID 2>/dev/null; then kill -TERM $CBPID 2>/dev/null || true; sleep 0.2; kill -KILL $CBPID 2>/dev/null || true; fi; "
                "wait $CBPID; BRC=$?; "
                "DEN_P=$(jls -j pg_d_cap_parent -h sysfil.denied | tail -1) && "
                "DEN_W=$(jls -j pg_d_cap_worker -h sysfil.denied | tail -1) && "
                "jail -r pg_d_cap_parent >/dev/null 2>&1 || true; "
                "jail -r pg_d_cap_worker >/dev/null 2>&1 || true; "
                "umount $J_CP/atrium/sockets/workers $J_CP/atrium/sockets/fresco $J_CP/usr/lib $J_CP/lib $J_CP/libexec >/dev/null 2>&1 || true; "
                "umount $J_CW/dev $J_CW/usr/lib $J_CW/lib $J_CW/libexec >/dev/null 2>&1 || true; "
                "WERR=$(tail -20 /var/tmp/pg-d-cap-worker.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "PERR=$(tail -20 $J_CP/out/p.stderr 2>/dev/null | tr '\\n' ' ' || true); "
                "BERR=$(tail -20 /var/tmp/pg-d-cap-broker.log 2>/dev/null | tr '\\n' ' ' || true); "
                "echo \"TD_CAP mode_p=$SMODE_P mode_w=$SMODE_W prc=$PRC brc=$BRC den_p=$DEN_P den_w=$DEN_W werr=$WERR perr=$PERR berr=$BERR\""
            )
            td_cap_out = send_cmd(proc, reader, td_cap_cmd, "TDCAP", 180)
            with open(os.path.join(EVIDENCE_DIR, "guest-trackd-capsicum.log"), "w") as f:
                f.write(td_cap_out)
            m_td_cap = re.search(
                r"TD_CAP mode_p=(\d+) mode_w=(\d+) prc=(\d+) brc=(\d+) den_p=(\d+) den_w=(\d+) werr=([^\r\n]*) perr=([^\r\n]*) berr=([^\r\n]*)",
                td_cap_out,
            )
            if (m_td_cap and m_td_cap.group(1) == "2" and m_td_cap.group(2) == "2"
                    and m_td_cap.group(3) == "0" and m_td_cap.group(4) == "0"
                    and m_td_cap.group(5) == "0" and m_td_cap.group(6) == "0"
                    and "worker-broker ok:" in m_td_cap.group(9)):
                rows.append(("track_d_two_process_capsicum_worker_confinement", 0, "two-process Capsicum cap_enter() mock worker + zero sockets -> FEN1 round-trip, both sysfil.mode=2 denied=0, exit=0"))
            else:
                rows.append(("track_d_two_process_capsicum_worker_confinement", 1, td_cap_out.strip().replace("\r", "").replace("\n", " | ")[-320:]))
        else:
            rows.append(("track_d_two_process_capsicum_worker_confinement", 1, "skipped because sysfil or daemons unavailable"))

        # Capture daemon logs & check non-interference before shutdown.
        ni_out = send_cmd(
            proc, reader,
            "echo '=== FRESCOD LOG ==='; tail -30 /var/tmp/pg-gui/frescod.log 2>&1; "
            "echo '=== TABULAD LOG ==='; tail -30 /var/tmp/pg-gui/tabulad.log 2>&1; "
            "PANICS=$(dmesg | grep -cE 'panic:|fatal kernel trap|vm_fault' || true); "
            "pgrep -x frescod >/dev/null && pgrep -x tabulad >/dev/null && ALIVE=1 || ALIVE=0; "
            "echo \"NI panics=$PANICS alive=$ALIVE\"",
            "NI", 60,
        )
        with open(os.path.join(EVIDENCE_DIR, "guest-noninterference.log"), "w") as f:
            f.write(ni_out)
        if "NI panics=0 alive=1" in ni_out:
            rows.append(("guest_non_interference", 0, "dmesg panics/traps=0, frescod & tabulad healthy"))
        else:
            rows.append(("guest_non_interference", 1, ni_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
        rows.append(("clean_poweroff", 0 if poweroff_rc == 0 else 1, f"PSCI SYSTEM_OFF rc={poweroff_rc}"))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    cl = subprocess.run(["python3", os.path.join(ROOT, "scripts/disposable-vm-cleanup.py"), VM_DIR, RUN_RAW_NAME],
                        capture_output=True, text=True)
    if cl.stdout.strip():
        print(cl.stdout.strip())
    if cl.stderr.strip():
        print(cl.stderr.strip(), file=sys.stderr)
    cleanup_rc = 0 if (cl.returncode == 0 and not os.path.exists(RUN_RAW)) else 1
    rows.append(("disposable_cleanup", cleanup_rc, f"{RUN_RAW_NAME} cleaned up via disposable-vm-cleanup.py"))
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

with open(RESULTS_FILE, "w") as rf:
    for name, rc, detail in rows:
        rf.write(f"{name}\t{rc}\t{detail}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc detail; do
    if [ "$rc" = "0" ]; then
        ok "$name ($detail)"
    else
        bad "$name ($detail)"
    fi
done < "$RESULTS_FILE"

gate_end
