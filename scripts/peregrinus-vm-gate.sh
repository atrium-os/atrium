#!/bin/sh
# peregrinus-vm-gate.sh: Track A end-to-end Vaahana VM gate for Peregrinus
# on FreeBSD 16 (aarch64 HVF).
#
# Verifies:
#   1. Host cross-builds & ELF contracts (`libperegrinus.so.1` < 32 MiB,
#      DT_SONAME == libperegrinus.so.1, no PT_INTERP; `launch` DT_NEEDED ==
#      libperegrinus.so.1).
#   2. Guest FreeBSD 16 kernel `sysfil` availability (nextboot ATRIUM_KERNEL if
#      base.raw lacks `security.jail.param.sysfil.mode`).
#   3. Guest `readelf -d` / `ldd` dynamic link resolution of `/usr/lib/libperegrinus.so.1`.
#   4. Opifex `kind = "runtime"` packing, signing, archiving, and unpacking for
#      `org.atrium.runtime.peregrinus` + `.insula` app bundles via `peregrinus-pack`
#      and `opifex`.
#   5. `launch` CLI mode under `jail-sysfil mode=2` (`etc/jaild.policy.toml` `app`
#      profile): exact stdout, exit code, local write, `sysfil.denied == 0`,
#      plus negative `sysfil` enforcement (`EPERM` + `sysfil.denied > 0`).
#   6. Real `frescod` + `tabulad` startup inside VM (`FRESCOD_SPLIT=0`,
#      `FRESCOD_RENDERER=compute`, `FRESCOD_INPUT_SOCK`, `FRESCOD_INJECT_ACTIVATION=1`).
#   7. `launch` GUI mode against real `frescod`: Path A window creation, RGBA
#      slot upload, dirty-rect damage present, 2 FEN1 ACKs, `sysfil mode=2`.
#   8. `> 16 MiB` (`2560x2048` = 20 MiB) BGRA->RGBA horizontal-band tiled frame
#      upload against real `frescod` without exceeding `aqueduct::MAX_PAYLOAD`.
#   9. HID key round-trip against real `frescod` (`KEY 0x04 1 0x02` -> Shift+'a'
#      -> `peregrinus-input` `VK=0x41`, `'A'`).
#  10. Tabula clipboard gating against real `frescod` + `tabulad`: refusal
#      without gesture token, success with active focused token, single-use
#      consumption, and paste-back round-trip.
#  11. Guest non-interference (`dmesg` panics/traps = 0, daemons healthy).
#  12. Clean `PSCI SYSTEM_OFF` poweroff.
#  13. Disposable `.raw` disk cleanup via `scripts/disposable-vm-cleanup.py`.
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
POL="$ROOT/etc/jaild.policy.toml"

LIB_BIN="$ROOT/peregrinus/peregrinus-runtime/target/$RUST_TARGET/release/libperegrinus.so.1"
LAUNCH_BIN="$ROOT/peregrinus/peregrinus-launch/target/$RUST_TARGET/release/launch"
PACK_BIN="$ROOT/peregrinus/peregrinus-pack/target/$RUST_TARGET/release/peregrinus-pack"
MOCK_GUEST_BIN="$ROOT/peregrinus/peregrinus-bridge/target/$RUST_TARGET/release/peregrinus-mock-guest"
OPIFEX_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/opifex"
TABULAD_BIN="$ROOT/tabula/target/$RUST_TARGET/release/tabulad"
FRESCOD_BIN="${FRESCOD_BIN:-$ROOT/frescod/target/$RUST_TARGET/release/frescod}"

# 14 checks:
#   1  prerequisites + cross-builds
#   2  host ELF contract (libperegrinus.so.1 < 32 MiB, DT_SONAME, launch DT_NEEDED)
#   3  guest kernel sysfil availability
#   4  guest readelf/ldd verification of /usr/lib/libperegrinus.so.1
#   5  opifex runtime pack/verify/unarchive (org.atrium.runtime.peregrinus + .insula)
#   6  launch CLI mode under jail-sysfil mode=2 (positive + EPERM negative)
#   7  frescod + tabulad startup inside VM
#   8  launch GUI mode against real frescod (Path A window, RGBA, damage present)
#   9  > 16 MiB (20 MiB) tiled frame upload against real frescod
#  10  HID key round-trip against real frescod
#  11  Tabula clipboard refusal without token vs success with active token
#  12  guest non-interference (dmesg panics/traps=0, daemons healthy)
#  13  clean PSCI SYSTEM_OFF poweroff
#  14  disposable .raw cleanup via disposable-vm-cleanup.py
gate_begin peregrinus-vm-gate 14

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$ATRIUM_KERNEL" ] || gate_abort "ATRIUM_KERNEL missing: $ATRIUM_KERNEL"
[ -f "$ATRIUM_NULLFS_KO" ] || gate_abort "ATRIUM_NULLFS_KO missing: $ATRIUM_NULLFS_KO"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$LLVM_READELF" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-readelf/llvm-strip missing"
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
EOF

cat > "$PROBE_DIR/src/main.rs" <<'RS'
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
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
        _ => Err("usage: peregrinus-vm-probe <sysfil-deny|tiled|hid-key|tabula> [args]".into()),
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
    (cd "$ROOT/peregrinus/peregrinus-runtime" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-runtime ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-launch" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-launch ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-pack" && cargo build --offline --release --target "$RUST_TARGET") \
        || gate_abort "cross-build peregrinus-pack ($RUST_TARGET) failed"
    (cd "$ROOT/peregrinus/peregrinus-bridge" && cargo build --offline --release --target "$RUST_TARGET" --bin peregrinus-mock-guest) \
        || gate_abort "cross-build peregrinus-mock-guest ($RUST_TARGET) failed"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$RUST_TARGET" -p opifex --bin opifex --bin opifexd --bin opifex-check) \
        || gate_abort "cross-build opifex ($RUST_TARGET) failed"
    (cd "$ROOT/tabula" && cargo build --offline --release --target "$RUST_TARGET" --bin tabulad) \
        || gate_abort "cross-build tabulad ($RUST_TARGET) failed"
fi

(cd "$PROBE_DIR" && cargo build --offline --release --target "$RUST_TARGET") \
    || gate_abort "cross-build peregrinus-vm-probe ($RUST_TARGET) failed"
PROBE_BIN="$PROBE_DIR/target/$RUST_TARGET/release/peregrinus-vm-probe"

for f in "$LIB_BIN" "$LAUNCH_BIN" "$PACK_BIN" "$MOCK_GUEST_BIN" "$OPIFEX_BIN" "$TABULAD_BIN" "$FRESCOD_BIN" "$PROBE_BIN"; do
    [ -f "$f" ] || gate_abort "missing cross-built artifact: $f"
done
ok "prerequisites and cross-builds ($RUST_TARGET)"

# Check 2: Host ELF contract
LIB_SIZE=$(wc -c < "$LIB_BIN" | tr -d ' ')
[ "$LIB_SIZE" -lt 33554432 ] || gate_abort "libperegrinus.so.1 exceeds 32 MiB ($LIB_SIZE bytes)"
"$LLVM_READELF" -d "$LIB_BIN" | grep -q 'SONAME.*\[libperegrinus\.so\.1\]' \
    || gate_abort "libperegrinus.so.1 missing DT_SONAME == libperegrinus.so.1"
if "$LLVM_READELF" -l "$LIB_BIN" | grep -q 'INTERP'; then
    gate_abort "libperegrinus.so.1 unexpectedly has PT_INTERP"
fi
"$LLVM_READELF" -d "$LAUNCH_BIN" | grep -q 'NEEDED.*\[libperegrinus\.so\.1\]' \
    || gate_abort "launch missing DT_NEEDED libperegrinus.so.1"
ok "host ELF contract (libperegrinus.so.1=${LIB_SIZE}B < 32MiB, DT_SONAME=libperegrinus.so.1, launch DT_NEEDED)"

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
    "$LIB_BIN" "$LAUNCH_BIN" "$PACK_BIN" "$MOCK_GUEST_BIN" "$OPIFEX_BIN" "$TABULAD_BIN" "$FRESCOD_BIN" "$PROBE_BIN" "$PARAMS_FILE" <<'PY' || py_rc=$?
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
 LIB_BIN, LAUNCH_BIN, PACK_BIN, MOCK_GUEST_BIN, OPIFEX_BIN, TABULAD_BIN, FRESCOD_BIN, PROBE_BIN, PARAMS_FILE) = sys.argv[1:23]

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
            ("peregrinus-pack", PACK_BIN, True),
            ("peregrinus-mock-guest", MOCK_GUEST_BIN, True),
            ("opifex", OPIFEX_BIN, True),
            ("tabulad", TABULAD_BIN, True),
            ("frescod", FRESCOD_BIN, True),
            ("peregrinus-vm-probe", PROBE_BIN, True),
            ("resolved-params.sh", PARAMS_FILE, False),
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
            "chmod 755 /var/tmp/pg-stage/launch /var/tmp/pg-stage/peregrinus-pack /var/tmp/pg-stage/peregrinus-mock-guest "
            "/var/tmp/pg-stage/opifex /var/tmp/pg-stage/tabulad /var/tmp/pg-stage/frescod /var/tmp/pg-stage/peregrinus-vm-probe && "
            "chmod 644 /var/tmp/pg-stage/libperegrinus.so.1 && "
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
                "OUT=$(jexec pg_cli /bin/launch); LRC=$?; "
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
                "jexec pg_gui /bin/launch; GRC=$?; "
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
