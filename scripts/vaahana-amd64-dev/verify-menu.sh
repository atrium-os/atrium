#!/bin/sh
# Run with Write focused and the Network button's x coordinate from its 800x600 frame.
set -eu
alias_name=${1:?guest SSH alias}
out=${2:?new evidence directory}
viewer=${3:?path to fenestra-view}
x=${4:?x coordinate of the Network button in the top Forum bar}
case "$alias_name" in ''|-*|*[!A-Za-z0-9._-]*) exit 2;; esac
case "$x" in ''|*[!0-9]*) exit 2;; esac
test "$x" -lt 800
mkdir -m 0700 "$out"
. "$(dirname "$0")/../lib/gate.sh"
gate_begin vaahana-menu 5
for arm in before after; do
    ssh -T -o BatchMode=yes "$alias_name" 'i=0; while ps -ax -o jid= -o ucomm= | awk '"'"'$1>0 && $2 ~ /^atrium-fenestra-s/ {found=1} END {exit !found}'"'"'; do i=$((i+1)); [ "$i" -lt 180 ] || exit 1; sleep 1; done'
    set --
    click=10
    if [ "$arm" = after ]; then
        set -- --reconnect-after 12
        click=25
    fi
    # A click inside the visible Write page dismisses any popup and focuses the document.
    cat >"$out/$arm-input" <<INPUT
6 MOVE 390 255
6.2 BTN 1 1
6.4 BTN 1 0
$click MOVE $x 43
$click.2 BTN 1 1
$click.4 BTN 1 0
INPUT
    "$viewer" --headless --output 800x600 --transport tcp --connect "${FENESTRA_ADDR:-127.0.0.1:24300}" \
        --ssh "ssh -T -o BatchMode=yes $alias_name env PATH=/usr/local/bin:/usr/bin:/bin" \
        --out "$out/$arm" --input "$out/$arm-input" --run-secs "$((click+9))" "$@" >"$out/$arm.log" 2>&1
    # The popup must be owned by the top bar, and the composition must show its label.
    if python3 - "$out/$arm" <<'PY'
from pathlib import Path
from PIL import Image
import re, subprocess, sys

folder = Path(sys.argv[1])
report = (folder / "viewer.txt").read_text().splitlines()
rects = [tuple(map(int, line.split()[1:])) for line in report if line.startswith("placed ")]
parents = {wid for wid, x, y, w, h, parent, kind in rects
           if not parent and kind == 0 and (x, y, w, h) == (0, 24, 800, 38)}
with Image.open(folder / "desktop.png") as desktop:
    for wid, x, y, w, h, parent, kind in rects:
        if parent not in parents or kind != 2 or y > 72:
            continue
        piece = desktop.crop((max(0, x), max(0, y), min(desktop.width, x+w), min(desktop.height, y+h)))
        if not piece.width or not piece.height:
            continue
        png = folder / f"popup-{wid}.png"
        piece.resize((piece.width*4, piece.height*4)).save(png)
        words = subprocess.check_output(["tesseract", str(png), "stdout", "--psm", "6"],
                                        stderr=subprocess.DEVNULL, text=True)
        (folder / f"popup-{wid}.txt").write_text(words)
        if re.search(r"network\s+settings\s+unavailable|not\s+connected|ethernet|wi-fi", words, re.I):
            break
    else:
        sys.exit("no readable Network menu belonging to the Forum bar")
PY
    then ok "$arm Network popup"; else bad "$arm Network popup"; fi
    grep -qx 'errors 0' "$out/$arm/viewer.txt" && ok "$arm decode" || bad "$arm decode"
done
awk '$1=="connections" && $2>=2 {yes=1} END {exit !yes}' "$out/after/viewer.txt" && ok 'popup opened after reconnect' || bad 'reconnect missing'
gate_end
