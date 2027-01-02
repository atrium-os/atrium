#!/bin/sh
# Boot the cells' test image again and again on the same volume of files and
# end the machine without a word each time, somewhere in the middle of the
# changes (docs/spec/columen-store-writing.md section 9). After each the
# volume must be good, with every round of changes it had before.
#
# Usage: sh scripts/columen-cells-cuts.sh IMAGE MAKER FSCK [CUTS]
#   IMAGE   the test image, MAKER what makes the volume, FSCK Atrium's own
#           checker: columen-cells-smoke.sh builds all three (COLUMEN_CELLS_KEEP
#           says where it leaves them)
#   CUTS    how many times (6)
#   VAAHANA_BIN, VAAHANA_UEFI_X86, COLUMEN_ACCEL   as for the smoke test
#   COLUMEN_CUTS_WITHIN   the machine ends by chance within so many
#           milliseconds after the store's first write (20000)
#
# What the machine wrote before its end is on the disk, in the order it was
# written. A disk that loses or reorders what no flush followed is the
# business of the store's own tests (columen/cells/tessera/src/tests).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}" || gate_abort "no vaahana binary found (VAAHANA_BIN, VAAHANA_HOME)"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}" \
    || gate_abort "no vaahana-uefi-x86.fd found (VAAHANA_UEFI_X86, VAAHANA_UEFI_DIR)"
[ $# -ge 3 ] || gate_abort "usage: columen-cells-cuts.sh IMAGE MAKER FSCK [CUTS]"
CUTS="${4:-6}"
gate_begin columen-cells-cuts $((CUTS + 1))
RUN="$(mktemp -d "${TMPDIR:-/tmp}/columen-cells-cuts.XXXXXX")"
trap 'rm -rf "$RUN"' EXIT INT TERM
python3 "$ROOT/scripts/columen-cells-volume.py" make "$2" "$RUN/volume" || gate_abort "no volume"
cp --sparse=always "$RUN/volume" "$RUN/disk"
before=0
time=0
cut=1
while [ "$cut" -le "$CUTS" ]; do
    python3 "$ROOT/scripts/columen-cells-disk.py" make "$RUN/other"
    first=$(stat -c %y "$RUN/disk")
    "$VAAHANA_BIN" x86-sys --accel "${COLUMEN_ACCEL:-soft}" --firmware "$VAAHANA_UEFI_X86" \
        --pci --smp 3 --mem 768M --serial stdio --esp "$1" --disk "$RUN/other" --disk "$RUN/disk" --exit-port --no-reboot \
        --timeout 400 --cpu=max,-la57 --amd-iommu=pins --edu dma_mask=0xffffffff \
        < /dev/null > "$RUN/log" 2>&1 &
    machine=$!
    tries=0
    while [ "$(stat -c %y "$RUN/disk")" = "$first" ] && [ "$tries" -lt 3500 ] && kill -0 "$machine" 2>/dev/null; do
        sleep 0.1
        tries=$((tries + 1))
    done
    wrote=yes
    [ "$(stat -c %y "$RUN/disk")" != "$first" ] || wrote=no
    after=$(($(od -An -N4 -tu4 /dev/urandom) % ${COLUMEN_CUTS_WITHIN:-20000}))
    sleep "$(printf '%d.%03d' $((after / 1000)) $((after % 1000)))"
    ran=yes
    kill -9 "$machine" 2>/dev/null || ran=no
    wait "$machine" 2>/dev/null || true
    said=$(python3 "$ROOT/scripts/columen-cells-volume.py" look "$2" "$RUN/disk" "$3" 2>&1 || true)
    rounds=$(echo "$said" | sed -n 's/^good after \([0-9]*\) rounds$/\1/p')
    if [ "$wrote,$ran" = yes,yes ] && [ -n "$rounds" ] && [ "$rounds" -ge "$before" ]; then
        ok "ended $after ms after the first write, the volume is good after $rounds rounds of changes"
        before=$rounds
    else
        bad "ended $after ms after the first write (wrote: $wrote, still ran: $ran): $said"
        cp "$RUN/log" "${TMPDIR:-/tmp}/columen-cells-cuts.log"
        cp --sparse=always "$RUN/disk" "${TMPDIR:-/tmp}/columen-cells-cuts.volume"
    fi
    time=$((time + after))
    cut=$((cut + 1))
done
# Each boot went on where the last one ended: a changer that finds something
# wrong stops, and one that goes on makes about two rounds in a second.
if [ "$before" -gt "$CUTS" ] && [ $((before * 3000)) -gt "$time" ]; then
    ok "$before rounds were made in all, in $time ms"
else
    bad "only $before rounds were made in all, in $time ms"
fi
gate_end
