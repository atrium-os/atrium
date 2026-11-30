#!/bin/sh
# Boot FreeBSD 16.0-CURRENT under Vaahana (arm64 native HVF default on Apple
# Silicon macOS; ARCH=amd64 via `vaahana x86-sys`). Zero QEMU dependency.
#
# Usage:
#   run-vm.sh                         # arm64 HVF dev VM (ssh via VM_SSH_PORT=2222)
#   ARCH=amd64 run-vm.sh              # amd64 guest (`vaahana x86-sys`)
#   run-vm.sh --daemon                # background to $VMDIR/vaahana.log
#   run-vm.sh --extra-disk PATH       # attach an extra virtio raw/tar disk
#   run-vm.sh --hostfwd HOST:GUEST    # extra TCP forward (2222:22 is always added)
#   run-vm.sh --guestfwd SPEC         # forward guest TCP IP:PORT to host IP:PORT (repeatable)
#   run-vm.sh --pci                   # expose PCIe ECAM + GICv2m (default on amd64)
#   run-vm.sh --hda [none|wav:PATH]   # attach Intel HDA audio device (aliases: --audio)
#   run-vm.sh --xhci                  # attach PCIe xHCI 1.1 USB controller
#   run-vm.sh --usb SPEC              # attach virtual or host USB device (repeatable)
#   run-vm.sh --nvme PATH             # attach PCIe NVMe raw disk
#   run-vm.sh --gpu-2d [WxH]          # attach headless 2D virtio-gpu
#   run-vm.sh --gpu-dump PATH         # with --gpu-2d, write latest frame PPM
#   run-vm.sh --serial SPEC           # primary serial console (`stdio`, `unix:PATH`, `tcp:HOST:PORT`)
#   run-vm.sh --nic SPEC              # extra L2 UDP peer NIC (`socket:local=...,peer=...[,mac=...]`; repeatable)
#   run-vm.sh --net-restrict          # block outbound WAN while keeping --hostfwd
#   run-vm.sh --net-cidr SPEC         # custom user-mode NAT CIDR[,host=GW]
#   run-vm.sh --gdb [PORT]            # RSP debug stub on 127.0.0.1:PORT (alias: --kgdb, default 1234)
#   run-vm.sh --control SOCK          # control Unix socket (default: $VMDIR/ctl.sock; none disables)
#   ARCH=amd64 run-vm.sh --carillon   # attach ivshmem-doorbell on /tmp/carillon.sock
#   ARCH=amd64 run-vm.sh --gpu        # attach ivshmem-doorbell on /tmp/fresco-shmem.sock
#   ARCH=amd64 TPM=1 run-vm.sh        # attach software TPM 2.0 (state in $VMDIR/tpm-state)
#   ARCH=amd64 run-vm.sh --tpm-state D
#
# Environment:
#   ARCH         aarch64 (default) or amd64
#   SMP          vCPUs (default: 4 for arm64 and amd64)
#   MEM          RAM (default: 4G for arm64 and amd64;
#                plain integer treated as MiB)
#   VMDIR        default: $HOME/atrium-vm (aarch64) or $HOME/atrium-vm-amd64
#   TPM          1 to attach software TPM 2.0 on amd64 (fails on aarch64)
#   TPM_STATE_DIR TPM state directory when TPM=1 (default: $VMDIR/tpm-state)
#   VAAHANA_CTL  control Unix socket (default: $VMDIR/ctl.sock; 'none' disables)
#   VAAHANA_DISK explicit root disk raw image
#   VM_SSH_PORT  default: 2222
#   VAAHANA_BIN / VAAHANA_UEFI_ARM64 / VAAHANA_UEFI_X86 / VAAHANA_EXTRA
set -eu

BSD_DIR="$(cd "$(dirname "$0")/.." && pwd)"
HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
ARCH="${ARCH:-aarch64}"
case "$ARCH" in
    aarch64|arm64) ARCH=aarch64 ;;
    amd64|x86_64)  ARCH=amd64 ;;
    *) echo "error: ARCH must be aarch64 or amd64" >&2; exit 2 ;;
esac

if [ "$ARCH" = aarch64 ]; then
    VMDIR="${VMDIR:-$HOME/atrium-vm}"
    DEFAULT_BASE="$HOME/atrium-vm/vaahana-arm64/base.raw"
    SMP="${SMP:-4}"
    MEM="${MEM:-4G}"
else
    VMDIR="${VMDIR:-$HOME/atrium-vm-amd64}"
    DEFAULT_BASE="$HOME/atrium-vm/vaahana-amd64/base.raw"
    SMP="${SMP:-4}"
    MEM="${MEM:-4G}"
fi

# Backward compatibility for legacy numeric MiB MEM values (e.g. MEM=4096).
case "$MEM" in
    *[KkMmGg]) ;;
    *[!0-9]*|"") echo "error: invalid MEM value '$MEM'" >&2; exit 2 ;;
    *) MEM="${MEM}M" ;;
esac

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$HOME/girivs82/vaahana/target/release/vaahana"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
[ -x "$VAAHANA_BIN" ] || { echo "error: vaahana binary not found (set VAAHANA_BIN)" >&2; exit 1; }

VAAHANA_UEFI_ARM64="${VAAHANA_UEFI_ARM64:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
[ -f "$VAAHANA_UEFI_ARM64" ] || VAAHANA_UEFI_ARM64="$HOME/girivs82/vaahana/guest/uefi/vaahana-uefi.fd"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
[ -f "$VAAHANA_UEFI_X86" ] || VAAHANA_UEFI_X86="$HOME/girivs82/vaahana/guest/uefi/vaahana-uefi-x86.fd"

if [ "$ARCH" = aarch64 ]; then
    [ -f "$VAAHANA_UEFI_ARM64" ] || { echo "error: vaahana-uefi.fd not found (set VAAHANA_UEFI_ARM64)" >&2; exit 1; }
else
    [ -f "$VAAHANA_UEFI_X86" ] || { echo "error: vaahana-uefi-x86.fd not found (set VAAHANA_UEFI_X86)" >&2; exit 1; }
fi

VM_SSH_PORT="${VM_SSH_PORT:-2222}"
ALL_DISKS="${ALL_DISKS:-0}"
VAAHANA_CTL="${VAAHANA_CTL:-$VMDIR/ctl.sock}"
TPM="${TPM:-0}"
TPM_STATE_DIR="${TPM_STATE_DIR:-}"
DAEMON=0
EXTRA_DISK_ARGS=""
HOSTFWD_ARGS="--hostfwd ${VM_SSH_PORT}:22"
COMMON_EXTRA_ARGS=""
X86_EXTRA_ARGS=""
PCI_ADDED=0

add_pci_once() {
    if [ "$ARCH" = aarch64 ] && [ "$PCI_ADDED" = 0 ]; then
        COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --pci"
        PCI_ADDED=1
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --daemon) DAEMON=1 ;;
        --all-disks) ALL_DISKS=1 ;;
        --extra-disk)
            [ "$#" -ge 2 ] || { echo "error: --extra-disk requires PATH" >&2; exit 2; }
            EXTRA_DISK_ARGS="$EXTRA_DISK_ARGS --disk $2"
            shift
            ;;
        --hostfwd)
            [ "$#" -ge 2 ] || { echo "error: --hostfwd requires HOST:GUEST" >&2; exit 2; }
            HOSTFWD_ARGS="$HOSTFWD_ARGS --hostfwd $2"
            shift
            ;;
        --guestfwd)
            [ "$#" -ge 2 ] || { echo "error: --guestfwd requires GUEST_IP:PORT:HOST_IP:PORT" >&2; exit 2; }
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --guestfwd $2"
            shift
            ;;
        --pci)
            add_pci_once
            ;;
        --hda)
            add_pci_once
            if [ "$#" -ge 2 ] && [ "${2#-}" = "$2" ]; then
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --hda $2"
                shift
            else
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --hda none"
            fi
            ;;
        --audio)
            add_pci_once
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --hda none"
            ;;
        --xhci)
            add_pci_once
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --xhci"
            ;;
        --usb)
            [ "$#" -ge 2 ] || { echo "error: --usb requires SPEC" >&2; exit 2; }
            add_pci_once
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --usb $2"
            shift
            ;;
        --nvme)
            [ "$#" -ge 2 ] || { echo "error: --nvme requires PATH" >&2; exit 2; }
            add_pci_once
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --nvme $2"
            shift
            ;;
        --gpu-2d)
            if [ "$#" -ge 2 ] && [ "${2#-}" = "$2" ]; then
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --gpu $2"
                shift
            else
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --gpu"
            fi
            ;;
        --gpu-dump)
            [ "$#" -ge 2 ] || { echo "error: --gpu-dump requires PATH" >&2; exit 2; }
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --gpu-dump $2"
            shift
            ;;
        --serial)
            [ "$#" -ge 2 ] || { echo "error: --serial requires SPEC" >&2; exit 2; }
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --serial $2"
            shift
            ;;
        --nic)
            [ "$#" -ge 2 ] || { echo "error: --nic requires SPEC" >&2; exit 2; }
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --nic $2"
            shift
            ;;
        --net-restrict)
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --net-restrict"
            ;;
        --net-cidr)
            [ "$#" -ge 2 ] || { echo "error: --net-cidr requires CIDR[,host=GW]" >&2; exit 2; }
            COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --net-cidr $2"
            shift
            ;;
        --gpu)
            [ "$ARCH" = amd64 ] || { echo "error: --gpu (ivshmem) requires ARCH=amd64 (use --gpu-2d for virtio-gpu)" >&2; exit 2; }
            SOCK="/tmp/fresco-shmem.sock"
            [ -S "$SOCK" ] || { echo "error: $SOCK not found" >&2; exit 1; }
            X86_EXTRA_ARGS="$X86_EXTRA_ARGS --ivshmem $SOCK"
            ;;
        --carillon)
            [ "$ARCH" = amd64 ] || { echo "error: --carillon (ivshmem) requires ARCH=amd64" >&2; exit 2; }
            SOCK="/tmp/carillon.sock"
            [ -S "$SOCK" ] || { echo "error: $SOCK not found" >&2; exit 1; }
            X86_EXTRA_ARGS="$X86_EXTRA_ARGS --ivshmem $SOCK"
            ;;
        --gdb|--kgdb)
            if [ "$#" -ge 2 ] && [ "${2#-}" = "$2" ]; then
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --debug $2"
                shift
            else
                COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --debug 1234"
            fi
            ;;
        --control)
            [ "$#" -ge 2 ] || { echo "error: --control requires SOCKET" >&2; exit 2; }
            VAAHANA_CTL="$2"
            shift
            ;;
        --tpm-state)
            [ "$ARCH" = amd64 ] || { echo "error: --tpm-state is not supported on aarch64 (vaahana run does not yet expose --tpm-state)" >&2; exit 2; }
            [ "$#" -ge 2 ] || { echo "error: --tpm-state requires DIR" >&2; exit 2; }
            TPM=1
            TPM_STATE_DIR="$2"
            shift
            ;;
        --venus|--bochs|--ramfb|--display|--tablet|--gpusim|--virtio-gpu)
            echo "error: '$1' was a QEMU-specific flag; Vaahana does not support it" >&2
            exit 2
            ;;
        -h|--help)
            sed -n '2,41p' "$0"
            exit 0
            ;;
        *)
            echo "error: unknown arg '$1'" >&2
            exit 2
            ;;
    esac
    shift
done

case "$TPM" in
    0|"") ;;
    1)
        if [ "$ARCH" = aarch64 ]; then
            echo "error: TPM=1 is not supported on aarch64 (vaahana run does not yet expose --tpm-state)" >&2
            exit 2
        fi
        TPM_STATE_DIR="${TPM_STATE_DIR:-$VMDIR/tpm-state}"
        mkdir -p "$TPM_STATE_DIR"
        chmod 700 "$TPM_STATE_DIR"
        X86_EXTRA_ARGS="$X86_EXTRA_ARGS --tpm-state $TPM_STATE_DIR"
        ;;
    *)
        echo "error: TPM must be 0 or 1 (got '$TPM')" >&2
        exit 2
        ;;
esac

ROOT_DISK="${VAAHANA_DISK:-}"
if [ -z "$ROOT_DISK" ]; then
    if [ "${VM:-}" = devroot ] || { [ "${VM:-}" != atrium-vm ] && [ -f "$BSD_DIR/vm/tessera-devroot.img" ] && [ ! -f "$VMDIR/vm.raw" ]; }; then
        ROOT_DISK="$BSD_DIR/vm/tessera-devroot.img"
    elif [ -f "$VMDIR/vm.raw" ]; then
        ROOT_DISK="$VMDIR/vm.raw"
    elif [ -f "$DEFAULT_BASE" ]; then
        ROOT_DISK="$DEFAULT_BASE"
    else
        echo "error: no disk found (set VAAHANA_DISK or provision $VMDIR/vm.raw)" >&2
        exit 1
    fi
fi
[ -f "$ROOT_DISK" ] || { echo "error: disk not found: $ROOT_DISK" >&2; exit 1; }

if [ "$ALL_DISKS" = 1 ]; then
    [ -f "$BSD_DIR/vm/crash-test.img" ] && EXTRA_DISK_ARGS="$EXTRA_DISK_ARGS --disk $BSD_DIR/vm/crash-test.img"
    [ -f "$BSD_DIR/vm/tessera-storage.img" ] && EXTRA_DISK_ARGS="$EXTRA_DISK_ARGS --disk $BSD_DIR/vm/tessera-storage.img"
fi

mkdir -p "$VMDIR"
if [ -f "$VMDIR/vaahana.pid" ] && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
    echo "error: vaahana already running (pid $(cat "$VMDIR/vaahana.pid"))" >&2
    exit 1
fi

if [ "$VAAHANA_CTL" != none ]; then
    rm -f "$VAAHANA_CTL"
    COMMON_EXTRA_ARGS="$COMMON_EXTRA_ARGS --control $VAAHANA_CTL"
fi

taskpolicy -B -p $$ 2>/dev/null || true

set --
if [ "$ARCH" = aarch64 ]; then
    set -- "$VAAHANA_BIN" run \
        --kernel "$VAAHANA_UEFI_ARM64" \
        --smp "$SMP" --mem "$MEM" \
        --disk "$ROOT_DISK"
else
    ACCEL_ARGS=""
    if [ "$HOST_OS" = Linux ] && [ "$HOST_ARCH" = x86_64 ]; then
        ACCEL_ARGS="--accel ${VAAHANA_ACCEL:-auto}"
    fi
    # shellcheck disable=SC2086
    set -- "$VAAHANA_BIN" x86-sys $ACCEL_ARGS \
        --firmware "$VAAHANA_UEFI_X86" --pci \
        --smp "$SMP" --mem "$MEM" \
        --disk "$ROOT_DISK" --net
fi

if [ "$DAEMON" = 1 ]; then
    # shellcheck disable=SC2086
    "$@" $EXTRA_DISK_ARGS $HOSTFWD_ARGS $COMMON_EXTRA_ARGS $X86_EXTRA_ARGS ${VAAHANA_EXTRA:-} \
        < /dev/null > "$VMDIR/vaahana.log" 2>&1 &
    vpid=$!
    printf '%s\n' "$vpid" > "$VMDIR/vaahana.pid"
    sleep 1
    kill -0 "$vpid" 2>/dev/null || { echo "error: vaahana failed to start (see $VMDIR/vaahana.log)" >&2; exit 1; }
    echo "vaahana started (pid $vpid, arch=$ARCH, log=$VMDIR/vaahana.log)"
else
    printf '%s\n' "$$" > "$VMDIR/vaahana.pid"
    # shellcheck disable=SC2086
    exec "$@" $EXTRA_DISK_ARGS $HOSTFWD_ARGS $COMMON_EXTRA_ARGS $X86_EXTRA_ARGS ${VAAHANA_EXTRA:-}
fi
