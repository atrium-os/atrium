#!/bin/sh
# Run on the host against a disposable arm64 FreeBSD VM with jaild running.
# Creates two signed test bundles and a temporary test publisher in the guest.
set -eu
cd "$(dirname "$0")/.."
. scripts/lib/gate.sh
gate_begin opifex-inventory 10
: "${VM_SSH_PORT:?set VM_SSH_PORT to the disposable guest SSH port}"
export VSSH_CONNECT_TIMEOUT=30
target=${TARGET:-aarch64-unknown-freebsd}
local_dir=$(mktemp -d)
guest_dir=$(scripts/vssh 'mktemp -d /var/tmp/opifex-inventory.XXXXXXXX')
trap 'rm -f "$local_dir"/build.json "$local_dir"/codec-1 "$local_dir"/codec-2 "$local_dir"/probe; rmdir "$local_dir"' EXIT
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
sheet_daemon_test=$(build_test --manifest-path opifex-sheet/Cargo.toml --bin opifex-sheetd) || gate_abort "sheet event loop test build"
sheet_test=$(build_test --manifest-path opifex-sheet/Cargo.toml --lib) || gate_abort "install sheet test build"
fresco_test=$(build_test --manifest-path frescod/Cargo.toml --bin frescod) || gate_abort "presentation receipt test build"
curia_test=$(build_test --manifest-path curia/Cargo.toml --lib) || gate_abort "Curia test build"
cargo build --offline --manifest-path portcullis/Cargo.toml --target "$target" --release -p portcullis-cli -p opifex --bin portcullis --bin opifex-check --bin opifex-fetch || gate_abort "worker and checker build"
stage "$fresco_test" fresco-test && stage "$sheet_daemon_test" sheet-daemon-test && stage "$sheet_test" sheet-test && stage "$daemon_test" daemon-test && stage "$curia_test" curia-test || gate_abort "stage integration tests"
for bin in opifex-check opifex-fetch portcullis; do
    stage "portcullis/target/$target/release/$bin" "$bin" || gate_abort "stage $bin"
done
run() {
    binary=$1 name=$2
    if output=$(scripts/vssh "cd '$guest_dir' && OPIFEX_TEST_PORTCULLIS=\$PWD/portcullis OPIFEX_RUNTIME_FIXTURES=\$PWD OPIFEX_GATE_MOUNTS=1 OPIFEX_TEST_CHECK=\$PWD/opifex-check OPIFEX_TEST_FETCH=\$PWD/opifex-fetch ./$binary --exact '$name' --nocapture" 2>&1) &&
        echo "$output" | grep -q '1 passed; 0 failed'; then ok "$name"
    else printf '%s\n' "$output"; bad "$name"; fi
}
scripts/vssh 'id opifexgate >/dev/null 2>&1 || pw useradd opifexgate -d /nonexistent -s /usr/sbin/nologin' || gate_abort "test worker account"
cc=${CLANG:-clang}
for version in 1 2; do
    echo "int codec_version(void) { return $version; }" | "$cc" --target="$target" --sysroot="$PWD/sysroot" -fuse-ld=lld -nostdlib -shared -fPIC -Wl,-soname,libopifexgate.so.1 -x c - -o "$local_dir/codec-$version" || gate_abort "build runtime $version"
    stage "$local_dir/codec-$version" "codec-$version" || gate_abort "stage runtime fixture"
done
echo 'extern int codec_version(void); int main(void) { return codec_version(); }' | "$cc" --target="$target" --sysroot="$PWD/sysroot" -fuse-ld=lld -x c - -x none "$local_dir/codec-1" -o "$local_dir/probe" || gate_abort "link runtime consumer"
stage "$local_dir/probe" probe || gate_abort "stage runtime consumer"
run daemon-test runtime_cases::a_private_runtime_pin_survives_rotation_and_stays_with_its_installer
run daemon-test runtime_cases::shared_runtimes_follow_each_apps_consent_and_revision
run daemon-test app_updates_follow_each_installed_and_mounted_build
run daemon-test activation_recovers_at_each_durable_rename_and_receipt_boundary
run fresco-test presentation::tests::display_info_cannot_release_a_held_consent_frame
run sheet-daemon-test tests::queued_presses_and_failed_frames_cannot_approve_the_next_page
run sheet-test sheet::tests::a_rebuilt_file_identifies_the_app_and_signer_at_the_same_version
run sheet-test sheet::tests::every_runtime_authority_is_visible_before_the_install_press
run curia-test view::tests::app_updates_renders_findings_and_the_sheet_action
cargo build --offline --manifest-path frescod/Cargo.toml --release --target "$target" --bin frescod --bin fresco-renderer || gate_abort "compositor build"
cargo build --offline --manifest-path opifex-sheet/Cargo.toml --release --target "$target" --bin opifex-sheetd || gate_abort "install sheet build"
for bin in frescod fresco-renderer; do
    stage "frescod/target/$target/release/$bin" "$bin" || gate_abort "stage $bin"
done
stage "opifex-sheet/target/$target/release/opifex-sheetd" opifex-sheetd || gate_abort "stage sheet daemon"
python3 -c 'import sys, tarfile
with tarfile.open(fileobj=sys.stdout.buffer, mode="w|") as archive:
    for name in ("atrium-core", "atrium-text"):
        archive.add("bundles/" + name, arcname=name)' | scripts/vssh "tar -xf - -C '$guest_dir'" || gate_abort "stage Fresco bundles"
if scripts/vssh "sh -s '$guest_dir'" <scripts/tests/opifex-runtime-consent.sh; then
    ok "live split sheet advances identical pages and waits for the final presentation"
else
    scripts/vssh "cat '$guest_dir/sheet.log'; tail -20 '$guest_dir/fresco.log'" || true
    bad "live split consent sheet"
fi
gate_end
