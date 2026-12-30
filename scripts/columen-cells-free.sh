#!/bin/sh
# Columen: cells that do as they like, on three cores, on a kernel that
# checks its whole state as it goes (docs/spec/columen-core.md §4z).
# Each boot has other random numbers.
#
# Usage: sh scripts/columen-cells-free.sh [BOOTS]     (1)
#   COLUMEN_FREE_MILLIS    how long the cells run, by the machine's clock
#                          (60000)
#   COLUMEN_FREE_SEED      the first boot's number (1)
#   COLUMEN_FREE_WITHOUT   methods no cell makes from its lists, by name with
#                          commas between (none)
#   COLUMEN_ACCEL=kvm      under KVM (default: soft)
#   VAAHANA_BIN, VAAHANA_UEFI_X86, COLUMEN_CELLS_DIR   as for
#                          scripts/columen-cells-measure.sh
#   COLUMEN_FREE_LOG       where the lines go, a file for each boot
#                          (default /tmp/columen-cells-free)
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/vaahana-env.sh"
. "$ROOT/scripts/lib/gate.sh"

BOOTS="${1:-1}"
gate_begin columen-cells-free $((BOOTS * 7))
ACCEL="${COLUMEN_ACCEL:-soft}"
case "$ACCEL" in kvm | soft) ;; *) gate_abort "COLUMEN_ACCEL is kvm or soft, not $ACCEL" ;; esac
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}" || gate_abort "no vaahana binary (VAAHANA_BIN)"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}" \
    || gate_abort "no vaahana-uefi-x86.fd (VAAHANA_UEFI_X86)"
LOG="${COLUMEN_FREE_LOG:-${TMPDIR:-/tmp}/columen-cells-free}"
export COLUMEN_FREE_MILLIS="${COLUMEN_FREE_MILLIS:-60000}"
SEED="${COLUMEN_FREE_SEED:-1}"
LIMIT=$((COLUMEN_FREE_MILLIS / 1000 + 60))

n=0
while [ "$n" -lt "$BOOTS" ]; do
    n=$((n + 1))
    COLUMEN_FREE_SEED=$((SEED + n - 1))
    export COLUMEN_FREE_SEED
    sh "$ROOT/scripts/columen-cells-measure.sh" build-free "$LOG.$n.efi" > "$LOG.$n.build" 2>&1 \
        || { cat "$LOG.$n.build" >&2; gate_abort "the image did not build"; }
    code=0
    timeout $((LIMIT + 10)) "$VAAHANA_BIN" x86-sys --accel "$ACCEL" --firmware "$VAAHANA_UEFI_X86" \
        --pci --smp 3 --mem 768M --serial stdio --esp "$LOG.$n.efi" --exit-port --no-reboot \
        --timeout "$LIMIT" --cpu=max,-la57 --amd-iommu=pins < /dev/null > "$LOG.$n.raw" 2>&1 || code=$?
    tr -d '\r' < "$LOG.$n.raw" | sed 's/\x1b\[[0-9;?=]*[a-zA-Z]//g' > "$LOG.$n"
    grep -a '^COLUMEN-TEST \(free\|not run\)\|^columen: TEST the state was swept' "$LOG.$n" || true
    seen() { echo $((0x$(sed -n "s/^COLUMEN-TEST free $1 \([0-9a-f]*\)\$/\1/p" "$LOG.$n" | grep . || echo 0))); }
    check "seed $COLUMEN_FREE_SEED: the run ended through the exit port" 33 "$code"
    check "every cell could be taken down, and nothing of them was left" 1 \
        "$(grep -a -c '^COLUMEN-TEST free-ended ok' "$LOG.$n" || true)"
    check "the kernel found nothing wrong" 0 \
        "$(grep -a -c '^columen.*\(STOP\|PANIC\|is stopped by\|the sweep found\)' "$LOG.$n" || true)"
    swept=$(sed -n 's/^columen: TEST the state was swept \([0-9]*\) times and is whole: .*/\1/p' "$LOG.$n")
    check "its state was swept more than a thousand times, and whole at the end" 1 "$([ "${swept:-0}" -gt 1000 ] && echo 1 || echo 0)"
    # A run in which little happened says little.
    check "the cells did a good deal: 5000 traps, 50 cells begun, 20 faults" 1 \
        "$([ "$(seen traps)" -ge 5000 ] && [ "$(seen begun)" -ge 50 ] && [ "$(seen faults)" -ge 20 ] && echo 1 || echo 0)"
    check "levels were given 100 times, times linked 20, and 50 traps were made by chance alone" 1 \
        "$([ "$(seen ranked)" -ge 100 ] && [ "$(seen linked)" -ge 20 ] && [ "$(seen raw)" -ge 50 ] && echo 1 || echo 0)"
    check "of the 45 methods they had an answer from 24 or more" 1 "$([ "$(seen methods)" -ge 24 ] && echo 1 || echo 0)"
done
gate_end
