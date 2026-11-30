#!/bin/sh
# Does Vaahana's xHCI carry USB audio accurately? (qemu-xhci-isoch.md §4 A)
#
# No real USB: Vaahana's usb-audio device (full speed, UAC1, 48 kHz S16) on
# the guest's xHCI, and the Intel HDA card, each writing what the guest
# played to a wav file on the host. lyra-play's counter signal goes through
# lyrad bit-perfect to each card in turn; every frame must come out exactly
# (scripts/lib/audio-counter-check.py), on lyrad's side and on the device's.
#
#   VAAHANA_EXTRA="$(sh scripts/qemu-xhci-audio-check.sh vaahana-args)" sh scripts/run-vm.sh
#   sh scripts/qemu-xhci-audio-check.sh            # with the VM up (ask first: shared VM)
#
# SECS (default 30) per card. OUT (default ~/atrium-vm/xhci-audio) holds the
# wav files; vaahana writes them, so the run must be on the Mac that runs it.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-$HOME/atrium-vm/xhci-audio}"
if [ "${1:-}" = vaahana-args ] || [ "${1:-}" = qemu-args ]; then
    mkdir -p "$OUT"
    rm -f "$OUT/usb-audio.wav" "$OUT/hda.wav"
    echo "--pci --hda wav:$OUT/hda.wav --xhci --usb audio:wav:$OUT/usb-audio.wav"
    exit 0
fi
VSSH="$ROOT/scripts/vssh"
"$VSSH" true >/dev/null 2>&1 || { echo "the VM is not up (see the usage above)" >&2; exit 1; }
"$VSSH" 'kldload -n snd_hda snd_uaudio; sleep 3' >/dev/null 2>&1
units=$("$VSSH" 'for p in $(sysctl -N dev.pcm 2>/dev/null | sed -n "s/^dev\.pcm\.\([0-9]*\)\.%parent$/\1/p" | sort -un); do
    echo "$p $(sysctl -n dev.pcm.$p.%parent)"; done')
echo "$units"
# Which controller each USB card hangs off: pcm -> uaudio -> uhub -> usbus -> xhci.
ctl() { "$VSSH" "p=\$(sysctl -n dev.pcm.$1.%parent); u=\$(sysctl -n dev.\${p%%[0-9]*}.\${p##*[a-z]}.%parent);
    b=\$(sysctl -n dev.uhub.\${u##*[a-z]}.%parent); sysctl -n dev.usbus.\${b##*[a-z]}.%parent"; }
hda=$(echo "$units" | awk '$2 ~ /^hdaa/ {print $1; exit}')
usb=""
for p in $(echo "$units" | awk '$2 ~ /^uaudio/ {print $1}'); do
    case $(ctl "$p") in xhci*) usb=$p ;; esac
done
[ -n "$hda" ] && [ -n "$usb" ] || { echo "want HDA and xHCI cards (boot with vaahana-args)" >&2; exit 1; }
fails=0
echo "=== control: HDA (pcm$hda) -> $OUT/hda.wav"
SIGNAL=counter DAC_UNITS=$hda WAV="$OUT/hda.wav" TONE_SECS="${SECS:-30}" sh "$ROOT/scripts/usb-dac-check.sh" || fails=$((fails + 1))
echo "=== Vaahana usb-audio on xHCI (pcm$usb) -> $OUT/usb-audio.wav"
SIGNAL=counter DAC_UNITS=$usb WAV="$OUT/usb-audio.wav" TONE_SECS="${SECS:-30}" sh "$ROOT/scripts/usb-dac-check.sh" || fails=$((fails + 1))
[ $fails = 0 ] && echo "PASS: every path carried every frame" || { echo "FAIL: $fails path(s)"; exit 1; }
