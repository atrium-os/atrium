#!/bin/sh
# Run in the disposable guest's private gate directory with the staged binaries.
set -eu
cd "$1"
dir=$PWD
export OPIFEX_SHEET_SOCKET=$dir/sheet.sock OPIFEX_SOCKET=$dir/opifex.sock
export OPIFEX_SHEET_ACTIVATION=$dir/activation.sock FRESCO_SOCKET=$dir/fresco.sock
export FRESCOD_SOCK=$FRESCO_SOCKET FRESCOD_WM_SOCK=$dir/wm.sock FRESCOD_INPUT_SOCK=$dir/input.sock
export FRESCOD_ACTIVATION_SOCK=$OPIFEX_SHEET_ACTIVATION FRESCOD_HEADLESS_PNG=$dir/screen
export FRESCOD_BUNDLES=$dir/atrium-core:$dir/atrium-text FRESCO_COMPUTE_CACHE=$dir/cache
export FRESCOD_RENDERER=compute FRESCOD_SPLIT=1 FRESCOD_SPLIT_PIXELS=1
export FRESCOD_RENDERER_LAUNCHER=unconfined FRESCOD_RENDERER_BIN=$dir/fresco-renderer
export FRESCOD_DEV_CAPS=all FRESCOD_INJECT_ACTIVATION=1

./frescod >fresco.log 2>&1 &
compositor=$!
sheet= preview_server= approval_server= asker=
cleanup() {
    for pid in "$asker" "$sheet" "$preview_server" "$approval_server" "$compositor"; do
        [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    done
}
trap cleanup EXIT
await() {
    n=0
    until "$@"; do
        n=$((n + 1))
        if [ "$n" -ge 80 ]; then echo "Timed out waiting for $*" >&2; return 1; fi
        sleep 0.25
    done
}
changed() { ! cmp -s "$1" screen.png; }
await test -s screen.png
# The description has four pages. Pages two and three draw exactly the same pixels.
rows=$(awk 'BEGIN { for (i=0;i<32;i++) printf "%s\"Shared codec\"", i ? "," : "" }')
cat >preview.json <<EOF
{"answer":"described","app":{"id":"org.atrium.consent","kind":"app","name":"Presentation check","description":"","latest":"1","publisher":"platform","catalog":"Atrium","capabilities":[],"archive_size":42,"installed":null,"runtime_updates":[$rows],"manifest_sha256":"presentation-check"}}
EOF
nc -lU opifex.sock <preview.json >described.request &
preview_server=$!
await test -S opifex.sock
./opifex-sheetd >sheet.log 2>&1 &
sheet=$!
await test -S sheet.sock
./opifex-sheetd ask org.atrium.consent >answer 2>&1 &
asker=$!
await grep -q 'install=' sheet.log
wait "$preview_server"
preview_server=
unlink opifex.sock
echo '{"answer":"done","id":"org.atrium.consent","version":"1"}' >approved.json
nc -lU opifex.sock <approved.json >approved.request &
approval_server=$!

point=$(sed -n 's/.*install=\([0-9]*\),\([0-9]*\) .*/\1 \2/p' sheet.log | tail -1)
set -- $point
x=$1
y=$(($2 + 24)) # The split compositor reserves a 24-pixel strip.
press() { printf 'MOVE %s %s\nBTN 1 1\nBTN 1 0\n' "$x" "$y" | nc -N -U input.sock >/dev/null; }
sleep 2 # Allow the first guard's stillness interval to elapse.
cp screen.png first.png
press
await changed first.png
cp screen.png middle.png
sleep 1
press
sleep 1
cmp middle.png screen.png

# Hold presentation while the renderer and input socket continue serving.
mkdir screen.png.new
press
sleep 1
press
await grep -q 'not counted' sheet.log
test ! -s approved.request
cmp middle.png screen.png
rmdir screen.png.new
# Changing keyboard focus requests the first capture after the hold ends.
printf 'KEY 43 1\nKEY 43 0\n' | nc -N -U input.sock >/dev/null
await changed middle.png
cp screen.png final.png
sleep 1
press
await grep -q '^Installed$' answer
grep -q 'install_approved.*presentation-check' approved.request
