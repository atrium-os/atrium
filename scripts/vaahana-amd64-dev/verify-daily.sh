#!/bin/sh
# Run on the viewer Mac after the private Linux host forwards TCP to the guest.
set -eu
ssh_name=${1:?SSH config alias of the developer account on the guest}
evidence=${2:?new evidence directory}
viewer=${3:?path to the window-enabled fenestra-view on the viewer}
case "$ssh_name" in ''|-*|*[!A-Za-z0-9._-]*) echo 'Expected a simple SSH host alias'; exit 2;; esac
mkdir -m 0700 "$evidence"
evidence=$(cd "$evidence" && pwd)
. "$(dirname "$0")/../lib/gate.sh"
gate_begin vaahana-daily 10
user=$(ssh -T -o BatchMode=yes "$ssh_name" id -un)
check 'key-authenticated development shell' atriumdev "$user"
ssh -T "$ssh_name" 'daemon -f -o /dev/null /usr/local/bin/portcullis launch --no-prompt org.atrium.sheets'
app_jail=$(ssh -T "$ssh_name" 'i=0; while [ $i -lt 30 ]; do id=$(ps -ax -o jid= -o uid= -o ucomm= | awk '"'"'$1>0 && $2>=50000 && $3=="atrium-sheets" {print $1; exit}'"'"'); [ -z "$id" ] || { echo "$id"; exit; }; sleep 1; i=$((i+1)); done; exit 1')
test "$app_jail" -gt 0 && ok "Sheets running in jail $app_jail" || bad 'Sheets jail missing'
view() {
    "$viewer" --headless --output 800x600 --transport tcp --connect "${FENESTRA_ADDR:-127.0.0.1:24300}" \
        --ssh "ssh -T -o BatchMode=yes $ssh_name env PATH=/usr/local/bin:/usr/bin:/bin" "$@"
}
# At 800×600 Forum places the dedicated Sheets launcher's New button at (128,86).
cat >"$evidence/create-workbook" <<'INPUT'
10 MOVE 128 86
10.2 BTN 1 1
10.4 BTN 1 0
INPUT
view --input "$evidence/create-workbook" --out "$evidence/before" --run-secs 28 >"$evidence/before.log" 2>&1
# Permit Fenestra to reclaim this probe's session jail before the second mint.
# The program's grace period keeps the authenticated session available briefly.
ssh -T "$ssh_name" 'i=0; while ps -ax -o jid= -o ucomm= | awk '"'"'$1>0 && $2 ~ /^atrium-fenestra-s/ {found=1} END {exit !found}'"'"'; do i=$((i+1)); [ "$i" -lt 180 ] || exit 1; sleep 1; done'
# Locate the document from its rendered toolbar; the launcher lacks Save.
# Read its compositor placement so the same grid cell works in a tiled window.
python3 - "$evidence/before" >"$evidence/workbook" <<'PYDOC'
from pathlib import Path
from PIL import Image
import io, re, subprocess, sys

folder = Path(sys.argv[1])
for line in (folder / "viewer.txt").read_text().splitlines():
    fields = line.split()
    if fields[0] != "placed":
        continue
    wid, x, y, w, h, parent, kind = map(int, fields[1:])
    if parent or kind or w < 200 or h < 180:
        continue
    with Image.open(folder / f"window-{wid}.png") as win:
        header = win.crop((0, 0, w, 46)).resize((3*w, 138))
        buf = io.BytesIO()
        header.save(buf, format="PNG")
    title = subprocess.run(["tesseract", "stdin", "stdout", "--psm", "6"],
                           input=buf.getvalue(), capture_output=True, check=True).stdout.decode()
    if re.search(r"\bSave\b", title, re.I) and 0 <= x+108 < 800 and 0 <= y+143 < 600:
        print(wid, x+108, y+143)
        break
else:
    sys.exit("Workbook toolbar missing after New; inspect before/desktop.png")
PYDOC
read -r workbook cell_x cell_y <"$evidence/workbook"
ok "visible workbook window $workbook with Save toolbar"
cat >"$evidence/input" <<INPUT
10 MOVE $cell_x $cell_y
10.1 BTN 1 1
10.2 BTN 1 0
11 KEY 30 1
11.1 KEY 30 0
11.2 KEY 31 1
11.3 KEY 31 0
11.4 KEY 32 1
11.5 KEY 32 0
12 KEY 40 1
12.1 KEY 40 0
31 KEY 79 1
31.1 KEY 79 0
32 KEY 33 1
32.1 KEY 33 0
32.2 KEY 34 1
32.3 KEY 34 0
33 KEY 40 1
33.1 KEY 40 0
INPUT
view --out "$evidence/after" --input "$evidence/input" --run-secs 45 --reconnect-after 21 >"$evidence/after.log" 2>&1
for arm in before after; do
    grep -qx 'mode desktop' "$evidence/$arm/viewer.txt" && ok "$arm desktop composition" || bad "$arm missing desktop"
    grep -qx 'errors 0' "$evidence/$arm/viewer.txt" && ok "$arm decoded without errors" || bad "$arm errors"
done
# Compare only the identified document; changes to the launcher or dock cannot pass.
for arm in before after; do
    awk -v id="$workbook" '$1=="window" && $2==id {print $4}' "$evidence/$arm/viewer.txt" >"$evidence/$arm-sheet"
done
if [ -s "$evidence/before-sheet" ] && [ -s "$evidence/after-sheet" ] && ! cmp -s "$evidence/before-sheet" "$evidence/after-sheet"; then
    ok 'edited workbook changed'
else bad 'workbook frame did not change'; fi
awk '$1=="connections" && $2>=2 {ok=1} END {exit !ok}' "$evidence/after/viewer.txt" && test -s "$evidence/after/desktop.png" && ok 'viewer saved the desktop after reconnect' || bad 'reconnected frame missing'
# The cell contents must be readable in the remote image. Check both edits.
python3 - "$evidence/after/desktop.png" "$evidence/cells.png" "$cell_x" "$cell_y" <<'PYIMAGE'
from PIL import Image
import sys
x, y = map(int, sys.argv[3:])
with Image.open(sys.argv[1]) as image:
    area = image.crop((max(0, x-70), y-32, min(image.width, x+230), min(image.height, y+88)))
    area.resize((area.width*4, area.height*4)).convert("L").save(sys.argv[2])
PYIMAGE
tesseract "$evidence/cells.png" "$evidence/visible" --psm 11 >/dev/null 2>&1
if grep -Eq '(^|[^0-9])123([^0-9]|$)' "$evidence/visible.txt" && grep -Eq '(^|[^0-9])45([^0-9]|$)' "$evidence/visible.txt"; then
    ok 'both typed cell values are visible'
else bad 'inspect cells.png and visible.txt for 123 and 45'; fi
gate_end
