#!/bin/bash
# vfio-run.sh — lock-guarded Vaahana KVM + VFIO runner for the Hostkey R9700 box.
#
# Enforces exclusive access to the R9700's IOMMU group(s), binds BOTH 0000:03:00.0
# (R9700) and 0000:03:00.1 (HDMI audio) to vfio-pci, boots a disposable clone
# of the FreeBSD guest under Vaahana KVM with --vfio 0000:03:00.0, stages the
# latest host-built kmods/tests with SHA-256 verification, runs the requested
# command inside the guest, pulls back /root/runs/* evidence, powers off
# cleanly, and restores original host PCI drivers + bridge bindings.
#
# Works on the Hostkey box (GPU + audio share one IOMMU group) and on
# girivs-ubuntu (each function has its own group). The upstream PCIe bridges
# are read from sysfs. It refuses to take the card while one of its display
# connectors is connected, so it never pulls the card out from under a desktop.
#
# Usage (on the R9700 box's Ubuntu as root):
#   vfio-run.sh --identify
#   vfio-run.sh render
#   vfio-run.sh 5f
#   vfio-run.sh guest-cmd '<shell command inside guest>'
set -euo pipefail

[ "$(id -u)" -eq 0 ] || { echo "vfio-run.sh: must run as root" >&2; exit 2; }

ATRIUM_ROOT="${ATRIUM_ROOT:-/root/atrium}"
VAAHANA_BIN="${VAAHANA_BIN:-/root/vaahana/target/release/vaahana}"
UEFI_FD="${UEFI_FD:-/root/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
BASE_RAW="${BASE_RAW:-/root/guest/atrium-r9700-base.raw}"
GUEST_KEY="${GUEST_KEY:-/root/.ssh/r9700_guest_ed25519}"
KERNCONF="${KERNCONF:-ATRIUM-NODEBUG}"
OUT_DIR="${OUT_DIR:-$ATRIUM_ROOT/atrium-gpu-amd/out}"
KMOD_DIR="${KMOD_DIR:-$OUT_DIR/amd64-$KERNCONF}"
LOCK_FILE="${LOCK_FILE:-/run/lock/r9700-vfio.lock}"
SSH_PORT="${SSH_PORT:-2224}"
MEM="${MEM:-8G}"
SMP="${SMP:-4}"
GPU_BDF="${GPU_BDF:-0000:03:00.0}"
AUDIO_BDF="${AUDIO_BDF:-0000:03:00.1}"
KEEP_VFIO="${KEEP_VFIO:-0}"
# The PCIe bridges above the GPU, from the root port down: the device's sysfs
# path, minus the root complex and the device itself.
mapfile -t BRIDGES < <(readlink -f "/sys/bus/pci/devices/$GPU_BDF" | tr '/' '\n' \
    | grep -E '^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$' | grep -vx "$GPU_BDF")

STAMP=$(date -u +%Y%m%dT%H%M%SZ)
EVIDENCE_DIR="${EVIDENCE_DIR:-/root/evidence/$STAMP}"
RUN_DIR=""
VAAHANA_PID=""
VM_UP=0
BOUND_VFIO=0
ORIG_GPU_DRV=""
ORIG_AUDIO_DRV=""

log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
die() { printf 'FAILED: %s\n' "$*" >&2; exit 1; }

pci_drv() {
    local bdf=$1
    if [ -L "/sys/bus/pci/devices/$bdf/driver" ]; then
        basename "$(readlink -f "/sys/bus/pci/devices/$bdf/driver")"
    else
        echo "none"
    fi
}

iommu_group() {
    basename "$(readlink -f "/sys/bus/pci/devices/$1/iommu_group")"
}

gssh() {
    ssh -i "$GUEST_KEY" -o BatchMode=yes -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
        -o ConnectTimeout=10 -p "$SSH_PORT" root@127.0.0.1 "$@"
}

gscp() {
    scp -q -i "$GUEST_KEY" -o BatchMode=yes -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
        -o ConnectTimeout=10 -P "$SSH_PORT" "$@"
}

restore_pci() {
    local bdf orig cur pair
    for pair in "$GPU_BDF=$ORIG_GPU_DRV" "$AUDIO_BDF=$ORIG_AUDIO_DRV"; do
        bdf=${pair%%=*}
        orig=${pair#*=}
        echo on > "/sys/bus/pci/devices/$bdf/power/control" 2>/dev/null || true
        cur=$(pci_drv "$bdf")
        echo "" > "/sys/bus/pci/devices/$bdf/driver_override" || true
        if [ "$cur" = "vfio-pci" ]; then
            echo "$bdf" > /sys/bus/pci/drivers/vfio-pci/unbind || true
        fi
        if [ -n "$orig" ] && [ "$orig" != "none" ] && [ -d "/sys/bus/pci/drivers/$orig" ]; then
            echo "$bdf" > "/sys/bus/pci/drivers/$orig/bind" 2>/dev/null || echo "$bdf" > /sys/bus/pci/drivers_probe || true
        fi
    done
    local b
    for b in "${BRIDGES[@]}"; do
        [ "$(pci_drv "$b")" = "pcieport" ] || echo "WARNING: bridge $b driver=$(pci_drv "$b")" >&2
    done
    if command -v fuser >/dev/null 2>&1; then
        fuser -v /dev/vfio/* 2>/dev/null || true
    fi
    log "PCI restored: $GPU_BDF=$(pci_drv "$GPU_BDF") $AUDIO_BDF=$(pci_drv "$AUDIO_BDF")"
}

cleanup() {
    local rc=$?
    set +e
    if [ "$VM_UP" = 1 ] && [ -n "$VAAHANA_PID" ] && kill -0 "$VAAHANA_PID" 2>/dev/null; then
        log "Shutting down FreeBSD guest..."
        gssh 'sync; shutdown -p now' >/dev/null 2>&1 || true
        for _ in $(seq 1 45); do
            kill -0 "$VAAHANA_PID" 2>/dev/null || break
            sleep 1
        done
        if kill -0 "$VAAHANA_PID" 2>/dev/null; then
            log "WARNING: guest did not exit in 45s; killing Vaahana PID $VAAHANA_PID"
            kill -TERM "$VAAHANA_PID" 2>/dev/null || true
            sleep 3
            kill -KILL "$VAAHANA_PID" 2>/dev/null || true
        fi
        wait "$VAAHANA_PID" 2>/dev/null || true
    fi
    if [ "$BOUND_VFIO" = 1 ]; then
        if [ "$KEEP_VFIO" = 1 ]; then
            log "KEEP_VFIO=1: leaving $GPU_BDF and $AUDIO_BDF bound to vfio-pci"
        else
            restore_pci
        fi
    fi
    if [ -n "$RUN_DIR" ] && [ -d "$RUN_DIR" ]; then
        if [ -f "$RUN_DIR/serial.log" ]; then
            mkdir -p "$EVIDENCE_DIR"
            cp -f "$RUN_DIR/serial.log" "$EVIDENCE_DIR/" 2>/dev/null || true
        fi
        rm -f "$RUN_DIR/guest.raw"
        rmdir "$RUN_DIR" 2>/dev/null || rm -rf "$RUN_DIR"
    fi
    exit "$rc"
}

[ -x "$VAAHANA_BIN" ] || die "missing VAAHANA_BIN=$VAAHANA_BIN"
[ -f "$UEFI_FD" ] || die "missing UEFI_FD=$UEFI_FD"
[ -f "$BASE_RAW" ] || die "missing BASE_RAW=$BASE_RAW"
[ -f "$GUEST_KEY" ] || die "missing GUEST_KEY=$GUEST_KEY"

MODE="${1:-}"
[ -n "$MODE" ] || { sed -n '2,20p' "$0"; exit 2; }
shift || true

mkdir -p "$(dirname "$LOCK_FILE")" "$EVIDENCE_DIR"
exec 9>"$LOCK_FILE"
flock -x 9

ulimit -l unlimited || die "cannot raise RLIMIT_MEMLOCK"

[ "${#BRIDGES[@]}" -ge 1 ] || die "no PCIe bridges found above $GPU_BDF"
GROUPS_SEEN=""
for f in "$GPU_BDF" "$AUDIO_BDF"; do
    GRP=$(iommu_group "$f")
    case " $GROUPS_SEEN " in *" $GRP "*) continue ;; esac
    GROUPS_SEEN="$GROUPS_SEEN $GRP"
    for d in "/sys/kernel/iommu_groups/$GRP/devices"/*; do
        n=$(basename "$d")
        ok=0
        for allowed in "$GPU_BDF" "$AUDIO_BDF" "${BRIDGES[@]}"; do
            [ "$n" = "$allowed" ] && ok=1
        done
        [ "$ok" = 1 ] || die "unexpected device $n in IOMMU group $GRP"
    done
    if [ -e "/dev/vfio/$GRP" ] && lsof "/dev/vfio/$GRP" >/dev/null 2>&1; then
        die "/dev/vfio/$GRP already open by another process"
    fi
done
log "IOMMU groups:$GROUPS_SEEN; bridges: ${BRIDGES[*]}"

# Never take the card while it drives a monitor: unbinding amdgpu would kill
# the host's desktop session.
for st in "/sys/bus/pci/devices/$GPU_BDF"/drm/card*/card*-*/status; do
    [ -e "$st" ] || continue
    if [ "$(cat "$st")" = "connected" ]; then
        die "$GPU_BDF drives a connected display ($(basename "$(dirname "$st")")); move the monitor to another GPU first"
    fi
done

ORIG_GPU_DRV=$(pci_drv "$GPU_BDF")
ORIG_AUDIO_DRV=$(pci_drv "$AUDIO_BDF")
log "IOMMU group $GRP pre-bind: $GPU_BDF=$ORIG_GPU_DRV $AUDIO_BDF=$ORIG_AUDIO_DRV"

trap cleanup EXIT INT TERM

modprobe vfio_pci_core disable_idle_d3=1 2>/dev/null || true
modprobe vfio-pci disable_idle_d3=1 2>/dev/null || modprobe vfio-pci
for f in "$GPU_BDF" "$AUDIO_BDF"; do
    cur=$(pci_drv "$f")
    if [ "$cur" != "vfio-pci" ]; then
        echo vfio-pci > "/sys/bus/pci/devices/$f/driver_override"
        [ "$cur" = "none" ] || echo "$f" > "/sys/bus/pci/devices/$f/driver/unbind"
        echo "$f" > /sys/bus/pci/drivers_probe
    fi
    [ "$(pci_drv "$f")" = "vfio-pci" ] || die "failed to bind $f to vfio-pci"
    echo on > "/sys/bus/pci/devices/$f/power/control" 2>/dev/null || true
done
BOUND_VFIO=1
log "Bound $GPU_BDF and $AUDIO_BDF to vfio-pci"

RUN_DIR=$(mktemp -d "/root/run-r9700-$STAMP.XXXXXX")
log "Cloning $BASE_RAW -> $RUN_DIR/guest.raw"
cp --reflink=auto --sparse=always "$BASE_RAW" "$RUN_DIR/guest.raw"

log "Starting Vaahana KVM with --vfio $GPU_BDF"
"$VAAHANA_BIN" x86-sys \
    --firmware "$UEFI_FD" \
    --pci --smp "$SMP" --mem "$MEM" \
    --net --hostfwd "$SSH_PORT:22" \
    --disk "$RUN_DIR/guest.raw" \
    --vfio "$GPU_BDF" \
    < /dev/null > "$RUN_DIR/serial.log" 2>&1 &
VAAHANA_PID=$!
VM_UP=1

SSH_OK=0
for _ in $(seq 1 90); do
    if ! kill -0 "$VAAHANA_PID" 2>/dev/null; then
        tail -n 40 "$RUN_DIR/serial.log" >&2 || true
        die "Vaahana exited before SSH became reachable"
    fi
    if gssh 'true' >/dev/null 2>&1; then
        SSH_OK=1
        break
    fi
    sleep 1
done
[ "$SSH_OK" = 1 ] || { tail -n 40 "$RUN_DIR/serial.log" >&2 || true; die "SSH timeout on 127.0.0.1:$SSH_PORT"; }
log "Guest SSH ready ($(gssh 'uname -a'))"

PCI_KO="$KMOD_DIR/atrium_gpu_amd_pci.ko"
GPU_KO="$KMOD_DIR/atrium_gpu_amd.ko"
TEST_BIN="$OUT_DIR/si-client-test"
SUITE_BIN="$OUT_DIR/atrium-gpu-test"
ISO_BIN="$OUT_DIR/test-gpu-isolation"
PROBE_BIN="$OUT_DIR/atrium-gpu-probe"
RUNNER_BIN="$OUT_DIR/atrium-gpu-runner"

sha() { sha256sum "$1" | awk '{print $1}'; }

gssh 'mkdir -p /root/kmod /root/runs'

stage_file() {
    local src=$1 dst=$2 want got
    [ -f "$src" ] || die "missing artifact $src"
    want=$(sha "$src")
    gscp "$src" "root@127.0.0.1:$dst"
    got=$(gssh "sha256 -q '$dst'")
    [ "$want" = "$got" ] || die "sha256 mismatch staging $dst ($got != $want)"
}

case "$MODE" in
--identify)
    stage_file "$ATRIUM_ROOT/scripts/r9700/gpu-stage-run.sh" /root/gpu-stage-run.sh
    gssh 'chmod 755 /root/gpu-stage-run.sh && sh /root/gpu-stage-run.sh --identify' | tee "$EVIDENCE_DIR/identify.txt"
    ;;
render)
    stage_file "$ATRIUM_ROOT/scripts/r9700/gpu-stage-run.sh" /root/gpu-stage-run.sh
    stage_file "$PCI_KO" /root/kmod/atrium_gpu_amd_pci.ko
    stage_file "$GPU_KO" /root/kmod/atrium_gpu_amd.ko
    stage_file "$PROBE_BIN" /root/atrium-gpu-probe
    stage_file "$TEST_BIN" /root/si-client-test
    gssh "chmod 755 /root/gpu-stage-run.sh /root/atrium-gpu-probe /root/si-client-test"
    gssh "sh /root/gpu-stage-run.sh $(sha "$PCI_KO"),$(sha "$GPU_KO"),$(sha "$TEST_BIN") render" \
        | tee "$EVIDENCE_DIR/render.log"
    ;;
5f)
    stage_file "$ATRIUM_ROOT/scripts/r9700/gpu-stage-run.sh" /root/gpu-stage-run.sh
    stage_file "$PCI_KO" /root/kmod/atrium_gpu_amd_pci.ko
    stage_file "$GPU_KO" /root/kmod/atrium_gpu_amd.ko
    stage_file "$PROBE_BIN" /root/atrium-gpu-probe
    stage_file "$TEST_BIN" /root/si-client-test
    stage_file "$SUITE_BIN" /root/atrium-gpu-test
    stage_file "$ISO_BIN" /root/test-gpu-isolation
    gssh "chmod 755 /root/gpu-stage-run.sh /root/atrium-gpu-probe /root/si-client-test /root/atrium-gpu-test /root/test-gpu-isolation"
    gssh "sh /root/gpu-stage-run.sh $(sha "$PCI_KO"),$(sha "$GPU_KO"),$(sha "$TEST_BIN"),$(sha "$SUITE_BIN"),$(sha "$ISO_BIN") 5f" \
        | tee "$EVIDENCE_DIR/5f.log"
    ;;
guest-cmd)
    [ "$#" -ge 1 ] || die "guest-cmd requires a command string"
    stage_file "$PCI_KO" /root/kmod/atrium_gpu_amd_pci.ko
    stage_file "$GPU_KO" /root/kmod/atrium_gpu_amd.ko
    [ -f "$PROBE_BIN" ] && stage_file "$PROBE_BIN" /root/atrium-gpu-probe
    [ -f "$RUNNER_BIN" ] && stage_file "$RUNNER_BIN" /root/atrium-gpu-runner
    [ -f "$TEST_BIN" ] && stage_file "$TEST_BIN" /root/si-client-test
    [ -f "$SUITE_BIN" ] && stage_file "$SUITE_BIN" /root/atrium-gpu-test
    [ -f "$ISO_BIN" ] && stage_file "$ISO_BIN" /root/test-gpu-isolation
    for extra in ${EXTRA_BINS:-}; do
        [ -f "$extra" ] || die "missing EXTRA_BINS entry: $extra"
        stage_file "$extra" "/root/$(basename "$extra")"
        gssh "chmod 755 '/root/$(basename "$extra")'"
    done
    gssh "chmod 755 /root/atrium-gpu-probe /root/atrium-gpu-runner /root/si-client-test /root/atrium-gpu-test /root/test-gpu-isolation 2>/dev/null || true"
    gssh "$1" | tee "$EVIDENCE_DIR/guest-cmd.log"
    ;;
scratch)
    SCRATCH_DIR="${SCRATCH_DIR:-/root/scratch-jobs}"
    [ -d "$SCRATCH_DIR" ] || die "missing SCRATCH_DIR=$SCRATCH_DIR"
    stage_file "$PCI_KO" /root/kmod/atrium_gpu_amd_pci.ko
    stage_file "$GPU_KO" /root/kmod/atrium_gpu_amd.ko
    stage_file "$PROBE_BIN" /root/atrium-gpu-probe
    stage_file "$RUNNER_BIN" /root/atrium-gpu-runner
    tar -C "$SCRATCH_DIR" -cf /tmp/scratch-jobs-stage.tar .
    gscp /tmp/scratch-jobs-stage.tar root@127.0.0.1:/tmp/scratch-jobs-stage.tar
    rm -f /tmp/scratch-jobs-stage.tar
    gssh 'mkdir -p /root/scratch-jobs && tar -xf /tmp/scratch-jobs-stage.tar -C /root/scratch-jobs && rm -f /tmp/scratch-jobs-stage.tar && chmod 755 /root/atrium-gpu-probe /root/atrium-gpu-runner'
    gssh 'set -u
        devices=$(pciconf -l)
        GPU_SEL=$(printf "%s\n" "$devices" | awk "/vendor=0x1002/ && /device=0x7551/ && /class=0x03/ {sub(/:$/, \"\", \$1); sub(/^.*@/, \"\", \$1); print \$1; exit}")
        [ -n "$GPU_SEL" ] || { echo "NO_GPU" >&2; exit 1; }
        for k in psp_bootload psp_ipfw gc_up_ok attach client; do kenv -q hw.atrium_gpu.$k=1 >/dev/null; done
        kldload /root/kmod/atrium_gpu_amd_pci.ko
        kldload /root/kmod/atrium_gpu_amd.ko
        devctl set driver -f "$GPU_SEL" atrium_gpu_amd_pci
        rc=0
        for d in /root/scratch-jobs/*; do
            [ -f "$d/job.txt" ] || continue
            j=$(basename "$d")
            echo "=== JOB $j ==="
            /root/atrium-gpu-runner "$d" || rc=$?
            cat "$d/result.txt" || true
        done
        for _ in 1 2 3 4 5; do
            devctl set driver -f "$GPU_SEL" vgapci && break
            sleep 2
        done
        for k in psp_bootload psp_ipfw gc_up_ok attach client; do kenv -q -u hw.atrium_gpu.$k 2>/dev/null || true; done
        kldunload atrium_gpu_amd
        kldunload atrium_gpu_amd_pci
        exit "$rc"
    ' | tee "$EVIDENCE_DIR/scratch.log" || true
    gscp -r 'root@127.0.0.1:/root/scratch-jobs' "$EVIDENCE_DIR/"
    ;;
*)
    die "unknown mode: $MODE"
    ;;
esac

gssh 'ls /root/runs' >/dev/null 2>&1 && gscp -r 'root@127.0.0.1:/root/runs/*' "$EVIDENCE_DIR/" 2>/dev/null || true
log "Evidence saved in $EVIDENCE_DIR"
