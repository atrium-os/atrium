#!/bin/sh
# Target only a disposable arm64 FreeBSD guest and keep all executables on its local disk.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin fresco-renderer-mount 2
: "${VM_SSH_PORT:?select the disposable guest SSH port}"
case "$VM_SSH_PORT" in 2222|24223) gate_abort "a separate disposable guest is required";; esac
out=${1:?usage: fresco-renderer-mount-vm-check.sh NEW_EVIDENCE_DIR PUBLIC_F3X}
package=${2:?supply the compiled public artifact}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
export VSSH_CONNECT_TIMEOUT=30
target=${TARGET:-aarch64-unknown-freebsd}
cargo test --locked --offline --release --target "$target" --manifest-path "$root/portcullis/Cargo.toml" -p opifex --test daemon --no-run --message-format=json > "$out/build.json" || gate_abort "test build failed"
binary=$(python3 - "$out/build.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    found = [a["executable"] for line in f if (a := json.loads(line)).get("target", {}).get("name") == "daemon" and a.get("executable")]
if len(found) != 1: raise SystemExit("missing test executable")
print(found[0])
PY
) || gate_abort "test executable missing"
ok "cross-built the Opifex regression"
guest=$("$root/scripts/vssh" 'mktemp -d /root/fresco-mount.XXXXXXXX') || gate_abort "create private guest directory"
case "$guest" in /root/fresco-mount.*) ;; *) gate_abort "invalid guest directory";; esac
stage() {
    scp -q -i "$HOME/.ssh/fresco_bsd_ed25519" -P "$VM_SSH_PORT" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "$1" "root@127.0.0.1:$guest/$2"
}
stage "$binary" daemon-test && stage "$package" public.f3x || gate_abort "staging failed"
"$root/scripts/vssh" "cd '$guest' && chmod 700 daemon-test && uname -a && TMPDIR='$guest' OPIFEX_DISPOSABLE_MOUNT_TEST=1 FRESCO_TEST_PUBLIC='$guest/public.f3x' ./daemon-test renderer_cases::mounted::kernel_lower_mount_must_be_read_only_and_match_the_release --exact --ignored --nocapture" > "$out/guest.log" 2>&1 || gate_abort "mounted-title test failed"
grep -q '1 passed; 0 failed' "$out/guest.log" || gate_abort "test was skipped"
ok "kernel lower mount, write refusal, stale revision and replacement"
gate_end
