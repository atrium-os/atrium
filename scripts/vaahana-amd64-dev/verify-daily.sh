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
gate_begin vaahana-write 10
user=$(ssh -T -o BatchMode=yes "$ssh_name" id -un)
check 'key-authenticated development shell' atriumdev "$user"
ssh -T "$ssh_name" 'daemon -f -o /dev/null /usr/local/bin/portcullis launch --no-prompt org.atrium.write'
app_jail=$(ssh -T "$ssh_name" 'i=0; while [ $i -lt 30 ]; do id=$(ps -ax -o jid= -o uid= -o ucomm= | awk '"'"'$1>0 && $2>=50000 && $3=="atrium-write" {print $1; exit}'"'"'); [ -z "$id" ] || { echo "$id"; exit; }; sleep 1; i=$((i+1)); done; exit 1')
test "$app_jail" -gt 0 && ok "Write running in jail $app_jail" || bad 'Write jail missing'
view() {
    "$viewer" --headless --output 800x600 --transport tcp --connect "${FENESTRA_ADDR:-127.0.0.1:24300}" \
        --ssh "ssh -T -o BatchMode=yes $ssh_name env PATH=/usr/local/bin:/usr/bin:/bin" "$@"
}
view --out "$evidence/before" --run-secs 18 >"$evidence/before.log" 2>&1
# Permit Fenestra to reclaim this probe's session jail before the second mint.
# The program's grace period keeps the authenticated session available briefly.
ssh -T "$ssh_name" 'i=0; while ps -ax -o jid= -o ucomm= | awk '"'"'$1>0 && $2 ~ /^atrium-fenestra-s/ {found=1} END {exit !found}'"'"'; do i=$((i+1)); [ "$i" -lt 180 ] || exit 1; sleep 1; done'
# Identify Write by its rendered PDF toolbar button and choose a point on its page.
python3 - "$evidence/before" >"$evidence/document" <<'PYDOC'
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
    if re.search(r"\bPDF\b", title, re.I) and 0 <= x+180 < 800 and 0 <= y+210 < 600:
        print(wid, x+180, y+210)
        break
else:
    sys.exit("Write toolbar missing; inspect before/desktop.png")
PYDOC
read -r document page_x page_y <"$evidence/document"
ok "visible Write document window $document"
read_page() {
    arm=$1
    python3 - "$evidence/$arm" "$document" "$evidence/$arm-page.png" <<'PYPAGE'
from pathlib import Path
from PIL import Image
import sys
folder = Path(sys.argv[1])
with Image.open(folder / "desktop.png") as image:
    for line in (folder / "viewer.txt").read_text().splitlines():
        fields = line.split()
        if fields[:2] == ["placed", sys.argv[2]]:
            x, y, w, h = map(int, fields[2:6])
            area = image.crop((max(0, x), max(0, y+52), min(image.width, x+w), min(image.height, y+h-26)))
            area.resize((area.width*3, area.height*3)).convert("L").save(sys.argv[3])
            break
    else:
        sys.exit("Write document missing from the composition")
PYPAGE
    tesseract "$evidence/$arm-page.png" "$evidence/$arm-text" --psm 11 >/dev/null 2>&1
}
read_page before
# An insertion caret can hide the first letter in OCR. Choose a pair whose
# two individual words are both absent on the existing page.
first=
for pair in 'amber maple' 'silver birch' 'green cedar' 'red willow' 'blue spruce' 'gold oak'; do
    first=${pair% *}
    last=${pair#* }
    if ! grep -Eiq "$first|$last" "$evidence/before-text.txt"; then break; fi
    first=
done
if [ -z "$first" ]; then echo 'Use a fresh Write page for this edit check' >&2; exit 1; fi
printf '%s %s\n' "$first" "$last" >"$evidence/edit-phrase"
# Send ordinary HID input, with one word on each side of the reconnect.
python3 - "$evidence/input" "$page_x" "$page_y" "$first" "$last" <<'PYINPUT'
from pathlib import Path
import sys
events = [f"8 MOVE {int(sys.argv[2])} {int(sys.argv[3])}", "8.2 BTN 1 1", "8.4 BTN 1 0"]
for start, word in [(10, sys.argv[4] + " "), (31, sys.argv[5])]:
    for i, char in enumerate(word):
        usage = 44 if char == ' ' else 4 + ord(char) - ord('a')
        at = start + i * 0.3
        events.extend([f"{at:.1f} KEY {usage} 1", f"{at+0.1:.1f} KEY {usage} 0"])
events.extend(["34 KEY 40 1", "34.1 KEY 40 0"])
Path(sys.argv[1]).write_text("\n".join(events) + "\n")
PYINPUT
view --out "$evidence/after" --input "$evidence/input" --run-secs 45 --reconnect-after 21 >"$evidence/after.log" 2>&1
for arm in before after; do
    grep -qx 'mode desktop' "$evidence/$arm/viewer.txt" && ok "$arm desktop composition" || bad "$arm missing desktop"
    grep -qx 'errors 0' "$evidence/$arm/viewer.txt" && ok "$arm decoded without errors" || bad "$arm errors"
done
# Compare only the identified document; changes to the launcher or dock cannot pass.
for arm in before after; do
    awk -v id="$document" '$1=="window" && $2==id {print $4}' "$evidence/$arm/viewer.txt" >"$evidence/$arm-document"
done
if [ -s "$evidence/before-document" ] && [ -s "$evidence/after-document" ] && ! cmp -s "$evidence/before-document" "$evidence/after-document"; then
    ok 'edited document changed'
else bad 'document frame did not change'; fi
awk '$1=="connections" && $2>=2 {ok=1} END {exit !ok}' "$evidence/after/viewer.txt" && test -s "$evidence/after/desktop.png" && ok 'viewer saved the desktop after reconnect' || bad 'reconnected frame missing'
# OCR the page body from the received composition, excluding toolbar and status.
read_page after
phrase="${first}[[:space:]]+${last}"
if ! tr '\n' ' ' <"$evidence/before-text.txt" | grep -Eiq "$phrase" &&
    tr '\n' ' ' <"$evidence/after-text.txt" | grep -Eiq "$phrase"; then
    ok "$first $last appeared in the document across reconnect"
else bad 'inspect the two page images and recognized text'; fi
gate_end
