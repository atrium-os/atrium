#!/bin/sh
# Run on the host against a disposable arm64 FreeBSD VM with jaild running.
# Creates two signed test bundles and a temporary test publisher in the guest.
set -eu
cd "$(dirname "$0")/.."
. scripts/lib/gate.sh
gate_begin opifex-inventory 3
: "${VM_SSH_PORT:?set VM_SSH_PORT to the disposable guest SSH port}"
export VSSH_CONNECT_TIMEOUT=30
target=${TARGET:-aarch64-unknown-freebsd}
local_dir=$(mktemp -d)
guest_dir=$(scripts/vssh 'mktemp -d /var/tmp/opifex-inventory.XXXXXXXX')
trap 'rm -f "$local_dir"/build.json; rmdir "$local_dir"' EXIT
test -n "$guest_dir" || gate_abort "guest staging directory missing"

build_test() {
    cargo test --offline --target "$target" --release --no-run --message-format=json "$@" > "$local_dir/build.json" || return 1
    python3 - "$local_dir/build.json" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    artifact = json.loads(line)
    if artifact.get('profile', {}).get('test') and artifact.get('executable'):
        print(artifact['executable'])
PY
}
stage() {
    scripts/vssh "cat > '$guest_dir/$2' && chmod 700 '$guest_dir/$2'" < "$1"
}

daemon_test=$(build_test --manifest-path portcullis/Cargo.toml -p opifex --test daemon) || gate_abort "Opifex test build"
curia_test=$(build_test --manifest-path curia/Cargo.toml --lib) || gate_abort "Curia test build"
cargo build --offline --manifest-path portcullis/Cargo.toml --target "$target" --release -p portcullis-cli -p opifex --bin portcullis --bin opifex-check --bin opifex-fetch || gate_abort "worker and checker build"
stage "$daemon_test" daemon-test && stage "$curia_test" curia-test || gate_abort "stage integration tests"
for bin in opifex-check opifex-fetch portcullis; do
    stage "portcullis/target/$target/release/$bin" "$bin" || gate_abort "stage $bin"
done
run() {
    binary=$1 name=$2
    if output=$(scripts/vssh "cd '$guest_dir' && OPIFEX_TEST_PORTCULLIS=\$PWD/portcullis OPIFEX_GATE_MOUNTS=1 OPIFEX_TEST_CHECK=\$PWD/opifex-check OPIFEX_TEST_FETCH=\$PWD/opifex-fetch ./$binary --exact '$name' --nocapture" 2>&1) &&
        echo "$output" | grep -q '1 passed; 0 failed'; then ok "$name"
    else printf '%s\n' "$output"; bad "$name"; fi
}
scripts/vssh 'id opifexgate >/dev/null 2>&1 || pw useradd opifexgate -d /nonexistent -s /usr/sbin/nologin' || gate_abort "test worker account"
run daemon-test app_updates_follow_each_installed_and_mounted_build
run daemon-test activation_recovers_at_each_durable_rename_and_receipt_boundary
run curia-test view::tests::app_updates_renders_findings_and_the_sheet_action
gate_end
