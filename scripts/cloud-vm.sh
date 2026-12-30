#!/bin/sh
# Manage FreeBSD 16.0-CURRENT Atrium dev VMs under Vaahana (zero QEMU).
#
# Defaults to arm64 (`vaahana run` on Apple Silicon HVF, SMP=4, MEM=4G).
# Pass ARCH=amd64 for x86-64 (`vaahana x86-sys`: SMP=4, MEM=4G on Apple
# Silicon macOS; native KVM or `--accel soft` on x86-64 Linux).
#
#   sh scripts/cloud-vm.sh setup     # base raw image, first boot, ssh, sysroot, portcullis stack
#   sh scripts/cloud-vm.sh up        # boot an existing image, wait for ssh
#   ARCH=amd64 TPM=1 sh scripts/cloud-vm.sh up   # attach software TPM 2.0 (--tpm-state $TPM_STATE_DIR)
#   TESSERA_ROOT=1 sh scripts/cloud-vm.sh up   # boot from $VMDIR/devroot.img
#   sh scripts/cloud-vm.sh down      # clean poweroff
#   sh scripts/cloud-vm.sh test sheets|navigator-ui|navigator-live|mail|ludus
#                                    # run a gate on a disposable raw clone
#   sh scripts/cloud-vm.sh e2e       # navigator-jail-e2e.sh --quick on a synthetic page
#   . scripts/cloud-vm.sh env        # (sourced) export CROSS_RUSTFLAGS for cross-builds
#
# State lives in $VMDIR (default ~/atrium-vm, ~/atrium-vm-amd64 for amd64),
# never in the tree.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/vaahana-env.sh"
HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"

if [ -n "${ARCH:-}" ]; then
    ARCH_REQ="$ARCH"
elif [ "$HOST_ARCH" = arm64 ] || [ "$HOST_ARCH" = aarch64 ]; then
    ARCH_REQ=aarch64
else
    ARCH_REQ=amd64
fi

case "${VMM:-vaahana}" in
    vaahana) ;;
    *) echo "error: VMM='${VMM}' is no longer supported; QEMU has been removed (use Vaahana)" >&2; exit 2 ;;
esac

case "$ARCH_REQ" in
    aarch64|arm64)
        ARCH=aarch64
        VMDIR="${VMDIR:-$HOME/atrium-vm}"
        RUST_TRIPLE=aarch64-unknown-freebsd
        FBSD_IMG_ARCH=arm64-aarch64
        DEFAULT_BASE_RAW="$HOME/atrium-vm/vaahana-arm64/base.raw"
        ;;
    amd64|x86_64)
        ARCH=amd64
        VMDIR="${VMDIR:-$HOME/atrium-vm-amd64}"
        RUST_TRIPLE=x86_64-unknown-freebsd
        FBSD_IMG_ARCH=amd64
        DEFAULT_BASE_RAW="$HOME/atrium-vm/vaahana-amd64/base.raw"
        ;;
    *) echo "ARCH must be aarch64 or amd64" >&2; exit 2 ;;
esac

host_ncpu() {
    if command -v nproc >/dev/null 2>&1; then nproc
    elif command -v sysctl >/dev/null 2>&1; then sysctl -n hw.ncpu
    else echo 2; fi
}

host_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
    else shasum -a 256 "$1" | awk '{print $1}'; fi
}

clone_raw() {
    if [ "$HOST_OS" = Darwin ]; then
        cp -c "$1" "$2"
    else
        cp --reflink=auto --sparse=always "$1" "$2"
    fi
}

VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_UEFI_ARM64="${VAAHANA_UEFI_ARM64:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
if [ -z "${VAAHANA_UEFI_X86:-}" ]; then
    if [ -n "${VAAHANA_UEFI:-}" ]; then
        VAAHANA_UEFI_X86="$VAAHANA_UEFI"
    else
        VAAHANA_UEFI_X86="$(vaahana_resolve_uefi vaahana-uefi-x86.fd)"
    fi
fi

VAAHANA_ACCEL="${VAAHANA_ACCEL:-auto}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
SNAPS="${SNAPS:-https://download.freebsd.org/snapshots/VM-IMAGES/16.0-CURRENT/$ARCH}"
FALLBACK_SNAPS="https://ftp.nl.freebsd.org/pub/FreeBSD/snapshots/VM-IMAGES/16.0-CURRENT/$ARCH/Latest"

if [ "$HOST_OS" = Darwin ]; then
    SMP="${SMP:-4}"
    MEM="${MEM:-4G}"
else
    SMP="${SMP:-$(host_ncpu)}"
    MEM="${MEM:-8G}"
fi

SYSROOT="${SYSROOT:-$VMDIR/sysroot}"
VM_SSH_PORT="${VM_SSH_PORT:-2222}"

say() { printf '\n=== %s\n' "$*"; }
die() { printf '\nFAILED: %s\n' "$*" >&2; exit 1; }

cross_env() {
    # fabrica-build reads it from the environment, not from the link arguments.
    export SYSROOT
    S="$SYSROOT"
    export CROSS_RUSTFLAGS="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
    export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
    export TARGET="$RUST_TRIPLE"
}

vaahana_cmd_args() {
    RAW_DISK="${VAAHANA_DISK:-$VMDIR/vm.raw}"
    [ -f "$RAW_DISK" ] || die "missing $RAW_DISK (run scripts/cloud-vm.sh setup)"
    [ -x "$VAAHANA_BIN" ] || die "VAAHANA_BIN not found or not executable: $VAAHANA_BIN"

    if [ -f "$VMDIR/devroot.img" ] && [ "${TESSERA_ROOT:-0}" = 1 ]; then
        VAAHANA_DISKS="--disk $VMDIR/devroot.img --disk $RAW_DISK"
    elif [ -f "$VMDIR/devroot.img" ]; then
        VAAHANA_DISKS="--disk $RAW_DISK --disk $VMDIR/devroot.img"
    else
        VAAHANA_DISKS="--disk $RAW_DISK"
    fi

    TPM_ARGS=""
    case "${TPM:-0}" in
        0|"") ;;
        1)
            [ "$ARCH" = amd64 ] || die "TPM=1 is not supported on aarch64 (vaahana run does not yet expose --tpm-state)"
            TPM_STATE_DIR="${TPM_STATE_DIR:-$VMDIR/tpm-state}"
            mkdir -p "$TPM_STATE_DIR" || die "failed to create TPM_STATE_DIR: $TPM_STATE_DIR"
            chmod 700 "$TPM_STATE_DIR" || die "failed to chmod 700 TPM_STATE_DIR: $TPM_STATE_DIR"
            TPM_ARGS="--tpm-state $TPM_STATE_DIR"
            ;;
        *)
            die "TPM must be 0 or 1 (got '${TPM}')"
            ;;
    esac

    if [ "$ARCH" = aarch64 ]; then
        [ -f "$VAAHANA_UEFI_ARM64" ] || die "VAAHANA_UEFI_ARM64 firmware not found: $VAAHANA_UEFI_ARM64"
        VAAHANA_CMD_MODE="run"
        VAAHANA_MODE_ARGS="--kernel $VAAHANA_UEFI_ARM64 --smp $SMP --mem $MEM $VAAHANA_DISKS --hostfwd $VM_SSH_PORT:22"
    else
        [ -f "$VAAHANA_UEFI_X86" ] || die "VAAHANA_UEFI_X86 firmware not found: $VAAHANA_UEFI_X86"
        VAAHANA_ACCEL_ARGS=""
        if [ "$HOST_OS" = Linux ] && [ "$HOST_ARCH" = x86_64 ]; then
            VAAHANA_ACCEL_ARGS="--accel $VAAHANA_ACCEL"
        fi
        VAAHANA_CMD_MODE="x86-sys"
        VAAHANA_MODE_ARGS="$VAAHANA_ACCEL_ARGS --firmware $VAAHANA_UEFI_X86 --pci --smp $SMP --mem $MEM $VAAHANA_DISKS --net --hostfwd $VM_SSH_PORT:22 $TPM_ARGS"
    fi
}

boot() {
    [ "${GPUSIM:-0}" = 0 ] || die "GPUSIM=1 requires QEMU, which has been retired"
    if [ -f "$VMDIR/vaahana.pid" ] && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
        echo "  already running"
        return
    fi
    vaahana_cmd_args
    CTL_SOCK="${VAAHANA_CTL:-$VMDIR/ctl.sock}"
    CTL_ARGS=""
    if [ "$CTL_SOCK" != none ]; then
        rm -f "$CTL_SOCK"
        CTL_ARGS="--control $CTL_SOCK"
    fi
    # shellcheck disable=SC2086
    "$VAAHANA_BIN" "$VAAHANA_CMD_MODE" \
        $VAAHANA_MODE_ARGS \
        $CTL_ARGS \
        ${VAAHANA_EXTRA:-} \
        < /dev/null > "$VMDIR/vaahana.log" 2>&1 &
    vmm_pid=$!
    printf '%s\n' "$vmm_pid" > "$VMDIR/vaahana.pid"
    sleep 2
    kill -0 "$vmm_pid" 2>/dev/null || die "vaahana did not start: $(cat "$VMDIR/vaahana.log")"
}

wait_ssh() {
    w0=$(date +%s)
    until "$ROOT/scripts/vssh" true >/dev/null 2>&1; do
        [ $(( $(date +%s) - w0 )) -gt 900 ] && die "no ssh after 15 min"
        sleep 5
    done
}

provision_firstboot_serial() {
    vaahana_cmd_args
    K=$(cut -d' ' -f1,2 "$KEY.pub")
    ARCH="$ARCH" python3 - "$VMDIR/firstboot.log" "$K" "$VAAHANA_BIN" "$VAAHANA_CMD_MODE" $VAAHANA_MODE_ARGS ${VAAHANA_EXTRA:-} <<'EOF'
import os
import re
import subprocess
import sys
import threading
import time

log_path, pubkey = sys.argv[1], sys.argv[2]
cmd = sys.argv[3:]

class Reader:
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

    def wait_for(self, pat, timeout_s, start_pos=0):
        rx = re.compile(pat)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pat!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"serial timeout waiting for {pat!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send(proc, reader, line, marker, timeout_s=120):
    p0 = reader.pos()
    full = f"{line}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)

with open(log_path, "wb") as logf:
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        r = Reader(proc, logf)
        p = r.wait_for(rb"login:", 600)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r.wait_for(rb"root@.*#", 60, start_pos=p)
        for idx, line in enumerate([
            "sysrc sshd_enable=YES",
            "mkdir -p /root/.ssh && chmod 700 /root/.ssh",
            f"printf '%s\\n' '{pubkey}' > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys",
            "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config || printf '\\nPermitRootLogin prohibit-password\\nPubkeyAuthentication yes\\n' >> /etc/ssh/sshd_config",
            "grep -q '^kern.racct.enable' /boot/loader.conf || echo 'kern.racct.enable=1' >> /boot/loader.conf",
            "grep -q '^hw.dmar.enable' /boot/loader.conf || echo 'hw.dmar.enable=\"1\"' >> /boot/loader.conf" if os.environ.get("ARCH") == "amd64" else "grep -q '^tpm_load' /boot/loader.conf || echo 'tpm_load=\"YES\"' >> /boot/loader.conf",
            "service sshd keygen",
        ]):
            send(proc, r, line, f"P{idx}", 120)
        proc.stdin.write(b"sync; shutdown -p now\r")
        proc.stdin.flush()
        rc = proc.wait(timeout=180)
        if rc != 0:
            raise RuntimeError(f"vaahana exited with {rc}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
EOF
}

setup() {
    mkdir -p "$VMDIR"
    say "prerequisites"
    [ -x "$VAAHANA_BIN" ] || die "VAAHANA_BIN not found or not executable: $VAAHANA_BIN"
    command -v ssh >/dev/null || die "missing ssh"
    command -v ssh-keygen >/dev/null || die "missing ssh-keygen"
    command -v xz >/dev/null || die "missing xz"
    command -v curl >/dev/null || die "missing curl"
    command -v python3 >/dev/null || die "missing python3"
    [ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEY"

    say "image"
    if [ ! -f "$VMDIR/vm.raw" ]; then
        LOCAL_BASE="${VAAHANA_BASE_RAW:-$DEFAULT_BASE_RAW}"
        if [ -f "$LOCAL_BASE" ]; then
            echo "  cloning local base image $LOCAL_BASE"
            clone_raw "$LOCAL_BASE" "$VMDIR/vm.raw" || die "clone $LOCAL_BASE"
        else
            IMG_URL=""
            SUM_URL=""
            IMG_NAME=""
            if D=$(curl -fsS "$SNAPS/" 2>/dev/null | grep -oE 'href="[0-9]{8}/"' | tr -dc '0-9\n' | sort | tail -1) && [ -n "$D" ]; then
                IDX=$(curl -fsS "$SNAPS/$D/")
                IMG_NAME=$(echo "$IDX" | grep -oE "FreeBSD-[^\"]*${FBSD_IMG_ARCH}[^\"]*-ufs[^\"]*\\.raw\\.xz" | grep -v CLOUDINIT | head -1)
                SUM_NAME=$(echo "$IDX" | grep -oE 'CHECKSUM\.SHA256-[^"]*' | head -1)
                [ -n "$IMG_NAME" ] && [ -n "$SUM_NAME" ] && IMG_URL="$SNAPS/$D/$IMG_NAME" && SUM_URL="$SNAPS/$D/$SUM_NAME"
            fi
            if [ -z "$IMG_URL" ]; then
                IDX=$(curl -fsS "$FALLBACK_SNAPS/") || die "cannot list $SNAPS or $FALLBACK_SNAPS"
                IMG_NAME=$(echo "$IDX" | grep -oE "FreeBSD-[^\"]*${FBSD_IMG_ARCH}[^\"]*-ufs\\.raw\\.xz" | grep -v CLOUDINIT | head -1)
                [ -n "$IMG_NAME" ] || die "no raw ufs snapshot found at $FALLBACK_SNAPS"
                IMG_URL="$FALLBACK_SNAPS/$IMG_NAME"
                SUM_URL="$FALLBACK_SNAPS/CHECKSUM.SHA256"
            fi
            echo "  downloading $IMG_URL"
            curl -fsSL -o "$VMDIR/$IMG_NAME" "$IMG_URL" || die "download $IMG_URL"
            SUM_TEXT=$(curl -fsSL "$SUM_URL") || die "download $SUM_URL"
            want=$(echo "$SUM_TEXT" | grep -E "${FBSD_IMG_ARCH}.*ufs(-[0-9]{8}-[^.)]+)?\\.raw\\.xz" | grep -v CLOUDINIT | head -1 | awk '{print $NF}')
            got=$(host_sha256 "$VMDIR/$IMG_NAME")
            [ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch: $IMG_NAME ($want vs $got)"
            xz -dT0 -c "$VMDIR/$IMG_NAME" > "$VMDIR/vm.raw" || die "xz decompress"
            rm -f "$VMDIR/$IMG_NAME"
        fi
    else
        echo "  $VMDIR/vm.raw exists, kept"
    fi

    say "first boot (Vaahana $ARCH)"
    t0=$(date +%s)
    provision_firstboot_serial || die "serial setup (see $VMDIR/firstboot.log)"
    boot
    wait_ssh
    echo "  provisioned + rebooted + ssh in $(( $(date +%s) - t0 )) s"

    say "guest prep"
    "$ROOT/scripts/vssh" 'mkdir -p /usr/local/bin /usr/local/etc/rc.d /usr/local/lib
        id navtest >/dev/null 2>&1 || pw useradd navtest -m
        grep -q "^kern.racct.enable" /boot/loader.conf || echo "kern.racct.enable=1" >> /boot/loader.conf' || die "guest prep"
    if [ "$ARCH" = amd64 ]; then
        "$ROOT/scripts/vssh" 'grep -q "^hw.dmar.enable" /boot/loader.conf || echo "hw.dmar.enable=\"1\"" >> /boot/loader.conf' || die "guest prep dmar"
    else
        "$ROOT/scripts/vssh" 'grep -q "^tpm_load" /boot/loader.conf || echo "tpm_load=\"YES\"" >> /boot/loader.conf' || die "guest prep tpm"
    fi
    echo "  /usr/local dirs, broker user navtest, kern.racct.enable=1 enabled"

    say "cross sysroot from the guest"
    mkdir -p "$SYSROOT"
    "$ROOT/scripts/vssh" 'tar czf - -C / lib usr/lib usr/include libexec/ld-elf.so.1 2>/dev/null' | tar xzf - -C "$SYSROOT" 2>/dev/null
    [ -f "$SYSROOT/usr/lib/Scrt1.o" ] || die "sysroot has no Scrt1.o"
    echo "  $(du -sh "$SYSROOT" | cut -f1) in $SYSROOT"

    [ "${SETUP_VM_ONLY:-0}" = 1 ] && return

    say "portcullis stack (deploy-portcullis.sh)"
    cross_env
    RUSTFLAGS="$CROSS_RUSTFLAGS" sh "$ROOT/scripts/deploy-portcullis.sh" 2>&1 \
        | grep -v -e '^warning' -e '^ *|' -e '^ \+= ' || true
    "$ROOT/scripts/vssh" 'pgrep -f atrium-jaild >/dev/null' || die "jaild is not running"
}

e2e() {
    cross_env
    mkdir -p "$VMDIR/rec-src" "$VMDIR/rec"
    cat > "$VMDIR/rec-src/e2e-fixture.html" <<'EOF'
<!doctype html><html><head><title>Atrium e2e fixture</title>
<style>body{font-family:sans-serif;margin:2em} h1{color:#234} nav.shut{display:none}</style></head>
<body><h1>Atrium jail e2e</h1><p>A small synthetic document for <a href="https://example.org/">the quick lane</a>.</p>
<button id="menu">Menu</button><nav id="nav" class="shut"><a href="/one">one</a></nav>
<ul><li>one</li><li>two</li></ul><script>document.querySelector('p').textContent += ' (script ran)';
document.getElementById('menu').addEventListener('click', function () { var n = document.getElementById('nav'); n.className = n.className === 'shut' ? 'open' : 'shut'; });</script></body></html>
EOF
    (cd "$ROOT/navigator-prerender" && cargo build --quiet --release --bin prerender 2>/dev/null) || die "prerender build"
    PRERENDER_EXPLORE=1 PRERENDER_EMIT_DIR="$VMDIR/rec" "$ROOT/navigator-prerender/target/release/prerender" \
        "$VMDIR/rec-src/e2e-fixture.html" >/dev/null 2>&1
    [ -f "$VMDIR/rec/e2e-fixture.json" ] || die "prerender wrote no recording"
    sh "$ROOT/scripts/navigator-jail-e2e.sh" --quick --recordings "$VMDIR/rec"
}

disposable_test() {
    case "${1:-}" in
        sheets) gate=sheets-vm.sh ;;
        navigator-ui) gate=navigator-ui-vm.sh ;;
        navigator-live) gate=navigator-live-vm.sh ;;
        mail) gate=mail-vm-check.sh ;;
        ludus) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}" ;;
        ludus-jails) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; export LUDUS_GUEST_JAILS ;;
        ludus-show) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; export LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW ;;
        ludus-launch) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; LUDUS_GUEST_LAUNCH=1; export LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW LUDUS_GUEST_LAUNCH ;;
        ludus-sound) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; LUDUS_GUEST_LAUNCH=1; LUDUS_GUEST_SOUND=1; VAAHANA_EXTRA="${VAAHANA_EXTRA:-} --hda none"; export LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW LUDUS_GUEST_LAUNCH LUDUS_GUEST_SOUND VAAHANA_EXTRA ;;
        ludus-driver) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; LUDUS_GUEST_LAUNCH=1; LUDUS_GUEST_SOUND=1; LUDUS_GUEST_DRIVER=atrium; VAAHANA_EXTRA="${VAAHANA_EXTRA:-} --hda none"; export LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW LUDUS_GUEST_LAUNCH LUDUS_GUEST_SOUND LUDUS_GUEST_DRIVER VAAHANA_EXTRA ;;
        ludus-gamemode) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; LUDUS_GUEST_LAUNCH=1; LUDUS_GUEST_SOUND=1; LUDUS_GUEST_DRIVER=atrium; LUDUS_GUEST_GAMEMODE=1; VAAHANA_EXTRA="${VAAHANA_EXTRA:-} --hda none"; export LUDUS_GUEST_GAMEMODE LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW LUDUS_GUEST_LAUNCH LUDUS_GUEST_SOUND LUDUS_GUEST_DRIVER VAAHANA_EXTRA ;;
        ludus-igpu) gate=ludus-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_JAILS=1; LUDUS_GUEST_SHOW=1; LUDUS_GUEST_LAUNCH=1; LUDUS_GUEST_SOUND=1; LUDUS_GUEST_DRIVER=igpu; LUDUS_GUEST_GAMEMODE=1; VAAHANA_EXTRA="${VAAHANA_EXTRA:-} --hda none --vfio ${LUDUS_IGPU_PCI:-0000:7c:00.0}"; export LUDUS_GUEST_GAMEMODE LUDUS_GUEST_JAILS LUDUS_GUEST_SHOW LUDUS_GUEST_LAUNCH LUDUS_GUEST_SOUND LUDUS_GUEST_DRIVER VAAHANA_EXTRA ;;
        ludus-stage1-igpu) gate=ludus-stage1-guest-vm.sh; DISPOSABLE_GROW="${DISPOSABLE_GROW:-6G}"; LUDUS_GUEST_DRIVER=igpu; VAAHANA_EXTRA="${VAAHANA_EXTRA:-} --vfio ${LUDUS_IGPU_PCI:-0000:7c:00.0}"; export LUDUS_GUEST_DRIVER VAAHANA_EXTRA ;;
        *) die "usage: $0 test sheets|navigator-ui|navigator-live|mail|ludus|ludus-jails|ludus-show|ludus-launch|ludus-sound|ludus-driver|ludus-gamemode|ludus-igpu|ludus-stage1-igpu [gate arguments]" ;;
    esac
    shift
    if [ "$HOST_OS" = Darwin ] && [ "${_VAAHANA_LOCKED:-0}" != 1 ]; then
        exec python3 - "$0" "${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}" "$@" <<'PY'
import fcntl, os, sys
lock_fd = os.open(sys.argv[2], os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
os.set_inheritable(lock_fd, True)
os.environ["_VAAHANA_LOCKED"] = "1"
os.execvp("sh", ["sh", sys.argv[1], "test", *sys.argv[3:]])
PY
    fi
    VM_SSH_PORT="${ATRIUM_TEST_SSH_PORT:-6222}"
    python3 - "$VM_SSH_PORT" <<'PY' || die "disposable VM needs a free port other than 2222"
import socket
import sys
port = int(sys.argv[1])
if not 1024 <= port <= 65535 or port == 2222:
    sys.exit(1)
with socket.socket() as sock:
    sock.bind(("127.0.0.1", port))
PY
    base=$(cd "$VMDIR" && pwd -P) || die "cannot find the prepared VM directory"
    for input in vm.raw sysroot; do
        [ -e "$base/$input" ] || die "missing prepared VM input $base/$input"
    done
    command -v timeout >/dev/null || die "missing host tool: timeout"
    # A Ludus gate installs the guest's software Vulkan. It must have the
    # packages on the host, every sum right, before a guest is booted;
    # LUDUS_GUEST_PKGS=network asks for the package servers instead.
    case "$gate" in
        ludus-guest-vm.sh|ludus-stage1-guest-vm.sh)
            case "${LUDUS_GUEST_PKGS:-}" in
                network) ;;
                "") die "LUDUS_GUEST_PKGS must name the guest's package set (scripts/ludus-guest-pkgs.py fetch DIR), or be 'network'" ;;
                *) python3 "$(dirname "$0")/ludus-guest-pkgs.py" check "$LUDUS_GUEST_PKGS" || die "the guest's package set at $LUDUS_GUEST_PKGS is not whole; not booting" ;;
            esac
            export LUDUS_GUEST_PKGS
            # On the iGPU every shader goes through its executor's
            # compiler. One it refuses is found here, on the host,
            # before a guest is booted (ludus-render/examples/igpu_shaders.rs),
            # those a probe draws with among them.
            if [ "${LUDUS_GUEST_DRIVER:-}" = igpu ]; then
                tree=$(cd "$(dirname "$0")/.." && pwd)
                PROBE=1 sh "$tree/ludus-render/shaders/build.sh" || die "the renderer's shaders did not compile"
                (cd "$tree/ludus-render" && nice -n 19 cargo run --locked --release --example igpu_shaders) ||
                    die "the iGPU's compiler refuses a shader of the renderer; not booting"
            fi ;;
    esac
    VMDIR=$(mktemp -d "${TMPDIR:-/tmp}/atrium-gate.XXXXXX") || die "mktemp"
    SYSROOT="$base/sysroot"
    export VMDIR VM_SSH_PORT SYSROOT
    printf 'Gate evidence: %s\n' "$VMDIR"
    vmm_pid=
    trap disposable_cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    clone_raw "$base/vm.raw" "$VMDIR/vm.raw" || die "clone base raw"
    # A gate that installs packages in the guest can ask for a larger
    # clone; the guest grows its own root into the space.
    if [ -n "${DISPOSABLE_GROW:-}" ]; then
        truncate -s "+$DISPOSABLE_GROW" "$VMDIR/vm.raw" || die "grow the clone"
    fi
    ln -s "$base/sysroot" "$VMDIR/" || die "link sysroot"
    boot
    wait_ssh
    if [ "$#" -eq 0 ]; then
        case "$gate" in
            sheets-vm.sh) set -- "$VMDIR/sheets.png" ;;
            navigator-*) set -- "$VMDIR/screenshots" ;;
            ludus-guest-vm.sh|ludus-stage1-guest-vm.sh) set -- "$VMDIR/ludus" ;;
        esac
    fi
    sh "$ROOT/scripts/$gate" "$@" >"$VMDIR/gate.log" 2>&1
}

disposable_cleanup() {
    result=$?
    trap - EXIT
    if [ -n "${vmm_pid:-}" ] && kill -0 "$vmm_pid" 2>/dev/null; then
        timeout 20 "$ROOT/scripts/vssh" 'sync; shutdown -p now' >"$VMDIR/shutdown.log" 2>&1 || :
        elapsed=0
        while kill -0 "$vmm_pid" 2>/dev/null && [ "$elapsed" -lt 120 ]; do
            sleep 2
            elapsed=$((elapsed + 2))
        done
        if kill -0 "$vmm_pid" 2>/dev/null; then
            echo "Vaahana is still running (PID $vmm_pid); VM state kept in $VMDIR" >&2
            exit 1
        fi
    fi
    if [ -n "${vmm_pid:-}" ] && ! wait "$vmm_pid"; then
        echo "Vaahana exited abnormally; VM state kept in $VMDIR" >&2
        exit 1
    fi
    rm -f "$VMDIR/vaahana.pid" "${VAAHANA_CTL:-$VMDIR/ctl.sock}"
    if ! python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VMDIR" vm.raw; then
        result=1
    fi
    exit "$result"
}

case "${1:-}" in
    setup) setup ;;
    up)    mkdir -p "$VMDIR"; boot; wait_ssh
           # A cloud guest is thrown away with its container. Gates that change a guest's trust
           # configuration (scripts/peregrinus-window-vm-check.sh) refuse to run without this.
           VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" 'touch /etc/atrium-disposable-guest' >/dev/null 2>&1 || true ;;
    down)  "$ROOT/scripts/vssh" 'sync; shutdown -p now' >/dev/null 2>&1 || true
           t0=$(date +%s)
           if [ -f "$VMDIR/vaahana.pid" ]; then
               vpid=$(cat "$VMDIR/vaahana.pid")
               while kill -0 "$vpid" 2>/dev/null; do
                   [ $(( $(date +%s) - t0 )) -gt 180 ] && { kill "$vpid" 2>/dev/null || :; break; }
                   sleep 2
               done
               rm -f "$VMDIR/vaahana.pid" "${VAAHANA_CTL:-$VMDIR/ctl.sock}"
           fi
           echo "  down" ;;
    e2e)   e2e ;;
    test)  shift; disposable_test "$@" ;;
    env)   cross_env ;;
    *)     sed -n '2,18p' "$0"; exit 2 ;;
esac
