#!/bin/sh
# Rerun the VM checks that launch as alice with `portcullis launch
# --no-prompt` (changed by 38a62b8cc, LB-M2: the bypass now needs
# developer mode, which each check turns on with /etc/atrium/developer-mode).
# Runs on the HOST after `vm-automount-check.sh` on the amd64 cloud VM (users,
# jaild); checks that boot the VM again do so themselves. Each check's output
# goes to $EVIDENCE/<check>.log; ends "dev-mode-rerun: N failed of M".
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-automount-check.sh
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-dev-mode-rerun.sh [check ...]
set -u
here=$(cd "$(dirname "$0")" && pwd)
EVIDENCE=${EVIDENCE:-$HOME/atrium-vm/evidence/dev-mode-rerun-$(date -u +%Y-%m-%d-%H%M)}
mkdir -p "$EVIDENCE"
ALL="apps-access personas console workspace duplicate objects ide run terminal workspaces-app bundle debug artifex player-jail contacts-mail terminal-apps photos"
[ $# -gt 0 ] && ALL="$*"
failed=0 total=0
for c in $ALL; do
    total=$((total + 1))
    log="$EVIDENCE/$c.log"
    start=$(date -u +%s)
    timeout 3600 sh "$here/vm-$c-check.sh" >"$log" 2>&1
    rc=$?
    secs=$(( $(date -u +%s) - start ))
    last=$(grep -E "^[a-z-]+: [0-9]+ failed|passed|FAILED" "$log" | tail -1)
    if [ $rc -ne 0 ]; then
        failed=$((failed + 1))
        echo "FAIL $c (exit $rc, ${secs}s): ${last:-no summary line}"
    else
        echo "ok   $c (${secs}s): ${last:-no summary line}"
    fi
done
echo "dev-mode-rerun: $failed failed of $total (logs in $EVIDENCE)"
[ $failed -eq 0 ]
