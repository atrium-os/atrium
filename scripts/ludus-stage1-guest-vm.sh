#!/bin/sh
# Wave 4 Stage 1 silicon runner on a disposable FreeBSD VFIO iGPU guest.
#
# Run via cloud-vm.sh on an Ubuntu Linux host with an AMD RDNA2 iGPU:
#   ARCH=amd64 LUDUS_GUEST_PKGS=/path/to/pkgs sh scripts/cloud-vm.sh test ludus-stage1-igpu [EVIDENCE_DIR]
#
# Optional overrides:
#   STAGE1_RUNS=3               (>= 3 alternating runs per arm)
#   STAGE1_EXTENT=1920x1080     (width x height)
#   STAGE1_FRAMES=600           (frames per arm)
#   STAGE1_READBACK=none        (none|shown|check; symmetric across Vulkan & Native)
#   STAGE1_ALLOW_BUSY=0         (1 to skip quiet-load check)
#   LUDUS_IGPU_KERNEL=...       (ATRIUM-NODEBUG kernel)
#   LUDUS_IGPU_MODULES=...      (matching modules directory)
#   LUDUS_IGPU_KMOD=...         (atrium_gpu_amd_rdna2.ko)
#   LUDUS_IGPU_FIRMWARE=...     (amdgpu firmware directory)
#   LUDUS_IGPU_PCI=0000:7c:00.0 (VFIO PCI address; consumed by cloud-vm.sh)
#
# Design:
#   - 100% host cross-build (zero cargo builds and zero python3 required inside
#     the FreeBSD guest).
#   - Gate 1.1 (overdraw A/B + GPU timestamps + parity) runs first and pulls all
#     evidence to the host immediately.
#   - Gate 1.3 Part A (alternating V1/N1/V2/N2/V3/N3, live procstat fd-audit,
#     hardware pixel-reference, si_quota, si_leftover, fuzz_wire, pre-reset
#     dmesg) runs next and pulls all pre-reset evidence to the host BEFORE
#     si_privreg triggers a real iGPU reset.
#   - Gate 1.3 Part B (si_privreg reset probe) runs LAST under a bounded host
#     timeout so that even if an iGPU reset hangs the guest, all Gate 1.1 and
#     Gate 1.3 pre-reset logs plus live si_privreg diagnostics are preserved.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin ludus-stage1-igpu 9

evidence=${1:-$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-igpu.XXXXXX")}
mkdir -p "$evidence" "$evidence/gate11" "$evidence/gate13"
printf 'Evidence: %s\n' "$evidence"

target=${LUDUS_GUEST_TARGET:-x86_64-unknown-freebsd}
jobs=${LUDUS_BUILD_JOBS:-6}
runs=${STAGE1_RUNS:-3}
extent=${STAGE1_EXTENT:-1920x1080}
frames=${STAGE1_FRAMES:-600}
readback=${STAGE1_READBACK:-none}
allow_busy=${STAGE1_ALLOW_BUSY:-0}

case "$runs" in ''|*[!0-9]*) gate_abort "STAGE1_RUNS must be an integer >= 3" ;; esac
[ "$runs" -ge 3 ] || gate_abort "STAGE1_RUNS must be >= 3 (got $runs)"
case "$frames" in ''|*[!0-9]*|0) gate_abort "STAGE1_FRAMES must be a positive integer" ;; esac
case "$readback" in
    none|shown|check) ;;
    *) gate_abort "STAGE1_READBACK must be none, shown, or check (got $readback)" ;;
esac
case "$extent" in
    *[!0-9x]*|''|x*|*x|*x*x*) gate_abort "STAGE1_EXTENT must be WIDTHxHEIGHT (got $extent)" ;;
    *x*) ;;
    *) gate_abort "STAGE1_EXTENT must be WIDTHxHEIGHT (got $extent)" ;;
esac

VSSH_CONNECT_TIMEOUT=${VSSH_CONNECT_TIMEOUT:-30}
export VSSH_CONNECT_TIMEOUT
vssh() { "$root/scripts/vssh" "$@"; }

[ -f "${SYSROOT:-}/usr/lib/Scrt1.o" ] || gate_abort "SYSROOT does not name a FreeBSD sysroot"
S=$SYSROOT
cross="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
shared="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"

# ------------------------------------------------------------------------------
# 1. Host cross-builds, 48-entry AOT archive, cooked lit yard, and C probes.
# ------------------------------------------------------------------------------
stage=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/kit/bin" "$stage/kit/lib" "$stage/kit/shaders"

PROBE=0 sh "$root/ludus-render/shaders/build.sh" >"$evidence/build-shaders.log" 2>&1 ||
    gate_abort "shaders did not compile (see $evidence/build-shaders.log)"
cp "$root"/ludus-render/shaders/*.spv "$stage/kit/shaders/"

# Host tools used to cook the lit yard and generate the 48-entry gfx1036 AOT archive.
for host_crate in ludus-cook atrium-shader-compile; do
    (cd "$root/$host_crate" && nice -n 19 cargo build --locked --release -j "$jobs") \
        >"$evidence/build-host-$host_crate.log" 2>&1 ||
        gate_abort "host $host_crate did not build (see $evidence/build-host-$host_crate.log)"
done
python3 "$root/ludus-cook/fixtures/make-yard.py" "$stage/yard-lit-src" --figure --fountain --toon --lit \
    >"$evidence/make-yard-lit.log" 2>&1 || gate_abort "make-yard.py failed"
"$root/ludus-cook/target/release/ludus-cook" "$stage/yard-lit-src/yard.gltf" "$stage/kit/bundle-lit" \
    >"$evidence/cook-lit.log" 2>&1 || gate_abort "ludus-cook failed"
"$root/atrium-shader-compile/target/release/atrium-shader-compile" \
    --aot-ludus --shaders "$root/ludus-render/shaders" --out "$stage/kit/ludus-gfx1036.aota" --target gfx1036 \
    >"$evidence/build-aot.log" 2>&1 || gate_abort "AOT archive build failed (see $evidence/build-aot.log)"
[ -s "$stage/kit/ludus-gfx1036.aota" ] || gate_abort "AOT archive is empty"

# FreeBSD cross-built binaries.
for spec in \
    "ludus-render ludus-worker" \
    "ludus-yard ludus-yard" \
    "atrium-shader-compile atrium-shader-compile" \
    "atrium-gpu-native-executor atrium-gpu-native-executor" \
    "aqueduct-gpu-host aqueduct-gpu-host"; do
    set -- $spec
    (cd "$root/$1" && RUSTFLAGS="$cross" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target" --bin "$2") \
        >"$evidence/build-cross-$2.log" 2>&1 ||
        gate_abort "$2 did not cross-build (see $evidence/build-cross-$2.log)"
    cp "$root/$1/target/$target/release/$2" "$stage/kit/bin/$2"
done

for ex in gpu_mint_exec gpu_mint_mux; do
    (cd "$root/aqueduct-gpu-host" && RUSTFLAGS="$cross" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target" --example "$ex") \
        >"$evidence/build-cross-$ex.log" 2>&1 ||
        gate_abort "$ex did not cross-build (see $evidence/build-cross-$ex.log)"
    cp "$root/aqueduct-gpu-host/target/$target/release/examples/$ex" "$stage/kit/bin/$(printf %s "$ex" | tr _ -)"
done

# FreeBSD Vulkan ICD shared library (must NOT have PT_INTERP or main).
(cd "$root/atrium-vk-icd" && RUSTFLAGS="$shared" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target" --lib) \
    >"$evidence/build-cross-atrium-vk-icd.log" 2>&1 ||
    gate_abort "atrium-vk-icd did not cross-build (see $evidence/build-cross-atrium-vk-icd.log)"
icd="$root/atrium-vk-icd/target/$target/release/libatrium_vk_icd.so"
readelf -lW --dyn-syms "$icd" >"$evidence/icd-elf.txt" 2>&1 || gate_abort "libatrium_vk_icd.so unreadable"
if grep -q -E 'INTERP|UND (main|__libc_start1)(@|$)' "$evidence/icd-elf.txt" \
    || ! grep -q -E ' vk_icdNegotiateLoaderICDInterfaceVersion$' "$evidence/icd-elf.txt"; then
    gate_abort "libatrium_vk_icd.so linked as a program or missing ICD entry (see $evidence/icd-elf.txt)"
fi
cp "$icd" "$stage/kit/lib/libatrium_vk_icd.so"

# FreeBSD cross-built integration & fuzz test binaries (never compiled in VM).
(cd "$root/ludus-render" && RUSTFLAGS="$cross" nice -n 19 cargo test --locked --release -j "$jobs" --target "$target" --no-run \
    --test stage1_overdraw --test native_backend --message-format=json) \
    >"$evidence/build-cross-ludus-tests.json" 2>"$evidence/build-cross-ludus-tests.log" ||
    gate_abort "ludus-render Stage 1 tests did not cross-build (see $evidence/build-cross-ludus-tests.log)"
for tpair in "stage1_overdraw ludus-stage1-overdraw-test" "native_backend ludus-stage1-native-test"; do
    set -- $tpair
    built=$(sed -n -E "s/.*\"name\":\"$1\".*\"executable\":\"([^\"]+)\".*/\1/p" "$evidence/build-cross-ludus-tests.json" | tail -1)
    [ -n "$built" ] && [ -x "$built" ] || gate_abort "missing cross-built test binary for $1"
    cp "$built" "$stage/kit/bin/$2"
done

(cd "$root/atrium-gpu-native-proto" && RUSTFLAGS="$cross" nice -n 19 cargo test --locked --release -j "$jobs" --target "$target" --no-run \
    --test fuzz_wire --message-format=json) \
    >"$evidence/build-cross-fuzz.json" 2>"$evidence/build-cross-fuzz.log" ||
    gate_abort "atrium-gpu-native-proto fuzz_wire did not cross-build (see $evidence/build-cross-fuzz.log)"
fuzz_bin=$(sed -n -E 's/.*"name":"fuzz_wire".*"executable":"([^"]+)".*/\1/p' "$evidence/build-cross-fuzz.json" | tail -1)
[ -n "$fuzz_bin" ] && [ -x "$fuzz_bin" ] || gate_abort "missing cross-built fuzz_wire binary"
cp "$fuzz_bin" "$stage/kit/bin/atrium-gpu-native-proto-fuzz"

# Static FreeBSD C isolation probes (si_quota, si_privreg, si_leftover).
probe_cc=${CC:-$(command -v clang-19 || command -v clang || true)}
[ -n "$probe_cc" ] || gate_abort "no clang available to cross-build C probes"
for probe in si_quota si_privreg si_leftover; do
    "$probe_cc" --target=x86_64-unknown-freebsd16.0 --sysroot="$S" -fuse-ld=lld -static -O2 -Wall \
        -I"$root/atrium-gpu-amd" -o "$stage/kit/bin/$(printf %s "$probe" | tr _ -)" \
        "$root/atrium-gpu-amd/tests/$probe.c" >"$evidence/build-$probe.log" 2>&1 ||
        gate_abort "$probe did not cross-build (see $evidence/build-$probe.log)"
done

ok "Stage 1 host artifacts, cross-binaries, 48-entry AOT, lit yard, and C probes built"

# ------------------------------------------------------------------------------
# 2. Stage kit onto the guest's local disk and verify SHA-256.
# ------------------------------------------------------------------------------
tar -C "$stage" -cf "$stage/kit.tar" kit
want=$(sha256sum "$stage/kit.tar" | awk '{ print $1 }')
vssh 'rm -rf /root/ludus-stage1 && mkdir -p /root/ludus-stage1/out && cat >/root/ludus-stage1/kit.tar' <"$stage/kit.tar"
got=$(vssh 'sha256 -q /root/ludus-stage1/kit.tar && cd /root/ludus-stage1 && tar -xf kit.tar' | head -1)
check "Stage 1 kit arrived on the guest whole" "$want" "$got"

# ------------------------------------------------------------------------------
# 3. Ensure libvulkan.so.1 exists in the guest (needed by Vulkan loader).
# ------------------------------------------------------------------------------
from_servers() {
    vssh 'n=0
        until getent hosts pkg.freebsd.org >/dev/null 2>&1; do
            n=$((n + 1))
            [ "$n" -lt 24 ] || { echo "pkg.freebsd.org did not resolve in 120 s"; exit 1; }
            sleep 5
        done
        env ASSUME_ALWAYS_YES=yes timeout 600 pkg install -y vulkan-loader' >"$1" 2>&1 || true
}
if ! vssh 'test -f /usr/local/lib/libvulkan.so.1' >/dev/null 2>&1; then
    vssh 'disk=$(gpart show | awk "/^=>/ { print \$4; exit }")
        gpart recover "$disk"
        part=$(gpart show "$disk" | awk "/freebsd-ufs/ { i = \$3 } END { print i }")
        gpart resize -i "$part" "$disk" && growfs -y /
        df -m /' >"$evidence/grow.log" 2>&1 || true
    case "${LUDUS_GUEST_PKGS:-network}" in
        network)
            from_servers "$evidence/pkg.log"
            ;;
        *)
            python3 "$root/scripts/ludus-guest-pkgs.py" check "$LUDUS_GUEST_PKGS" >"$evidence/pkg-set.txt" ||
                gate_abort "guest package set at $LUDUS_GUEST_PKGS is not whole"
            tar -C "$LUDUS_GUEST_PKGS" -cf "$stage/pkgs.tar" .
            p_want=$(sha256sum "$stage/pkgs.tar" | awk '{ print $1 }')
            vssh 'rm -rf /var/tmp/ludus-pkgs && mkdir -p /var/tmp/ludus-pkgs && cat >/var/tmp/ludus-pkgs.tar' <"$stage/pkgs.tar"
            p_got=$(vssh 'sha256 -q /var/tmp/ludus-pkgs.tar && tar -C /var/tmp/ludus-pkgs -xf /var/tmp/ludus-pkgs.tar && rm /var/tmp/ludus-pkgs.tar' | head -1)
            [ "$p_want" = "$p_got" ] || gate_abort "package set did not arrive whole"
            vssh 'cd /var/tmp/ludus-pkgs || exit 1
                export ASSUME_ALWAYS_YES=yes IGNORE_OSVERSION=yes
                if pkg -N >/dev/null 2>&1; then tool=pkg; else
                    mkdir -p /var/tmp/ludus-pkg-static &&
                        tar -C /var/tmp/ludus-pkg-static -xf ./pkg-[0-9]*.pkg -s ",/.*/,,g" "*/pkg-static" || exit 1
                    tool=/var/tmp/ludus-pkg-static/pkg-static
                    timeout 300 "$tool" add ./pkg-[0-9]*.pkg || exit 1
                fi
                timeout 600 "$tool" add ./vulkan-loader-[0-9]*.pkg ./mesa-devel-[0-9]*.pkg' >"$evidence/pkg.log" 2>&1 || true
            if ! vssh 'test -f /usr/local/lib/libvulkan.so.1' >/dev/null 2>&1; then
                from_servers "$evidence/pkg-network.log"
            fi
            ;;
    esac
fi
if vssh 'test -f /usr/local/lib/libvulkan.so.1' >/dev/null 2>&1; then
    ok "the guest has /usr/local/lib/libvulkan.so.1"
else
    gate_abort "the guest lacks /usr/local/lib/libvulkan.so.1 (see $evidence/pkg.log)"
fi

# ------------------------------------------------------------------------------
# 4. Stage Atrium kernel, RDNA2 kmod, firmware; reboot and attach vgapci0.
# ------------------------------------------------------------------------------
kernel=${LUDUS_IGPU_KERNEL:-$HOME/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM-NODEBUG/kernel}
modules=${LUDUS_IGPU_MODULES:-$(dirname "$kernel")/modules}
kmod=${LUDUS_IGPU_KMOD:-$HOME/atrium/atrium-gpu-amd/out/amd64-ATRIUM-NODEBUG/atrium_gpu_amd_rdna2.ko}
firmware=${LUDUS_IGPU_FIRMWARE:-$HOME/atrium-vm-amd64/igpu-tools/fw}
[ -f "$kernel" ] && [ -f "$kmod" ] && [ -d "$firmware" ] ||
    gate_abort "LUDUS_IGPU_KERNEL, LUDUS_IGPU_KMOD and LUDUS_IGPU_FIRMWARE must name existing files/dirs"

mkdir -p "$stage/igpu/kernel" "$stage/igpu/fw"
cp "$kernel" "$stage/igpu/kernel/"
[ ! -d "$modules" ] || find "$modules" -name '*.ko' ! -name 'atrium_gpu_*' -exec cp {} "$stage/igpu/kernel/" \;
cp "$kmod" "$stage/igpu/kernel/atrium_gpu_amd_rdna2.ko"
kmod_md5=$(md5sum "$kmod" | awk '{ print $1 }')
[ -z "${LUDUS_IGPU_KMOD_MD5:-}" ] || [ "$kmod_md5" = "$LUDUS_IGPU_KMOD_MD5" ] ||
    gate_abort "driver module md5 $kmod_md5 != requested $LUDUS_IGPU_KMOD_MD5"
cp "$firmware"/*.bin "$stage/igpu/fw/"

tar -C "$stage/igpu" -cf - kernel fw | vssh 'mkdir -p /boot/kernel.atrium /boot/firmware/amdgpu /root/igpu &&
    tar -C /root/igpu -xf - && cp /root/igpu/kernel/* /boot/kernel.atrium/ && cp /root/igpu/fw/* /boot/firmware/amdgpu/ &&
    chmod 555 /boot/kernel.atrium/* && rm -rf /root/igpu && echo staged &&
    md5 -q /boot/kernel.atrium/atrium_gpu_amd_rdna2.ko' >"$evidence/igpu-stage.txt" 2>&1 ||
    gate_abort "kernel/kmod did not reach guest (see $evidence/igpu-stage.txt)"
grep -qx "$kmod_md5" "$evidence/igpu-stage.txt" ||
    gate_abort "guest kmod md5 mismatch (expected $kmod_md5; see $evidence/igpu-stage.txt)"
echo "driver module $kmod $kmod_md5" >>"$evidence/igpu-stage.txt"

vssh 'pciconf -lv | grep -B1 -A3 -i "display\|vga"' >"$evidence/igpu-pci.txt" 2>&1 || true
vssh 'nextboot -k kernel.atrium >/dev/null && (sleep 1; reboot) >/dev/null 2>&1 &' >/dev/null 2>&1 || true
sleep 20
tries=0
until VSSH_CONNECT_TIMEOUT=5 vssh 'uname -v' 2>/dev/null | grep -q ATRIUM; do
    tries=$((tries + 1))
    [ "$tries" -lt 40 ] || gate_abort "guest did not come back on Atrium kernel"
    sleep 3
done

vssh 'uname -v; sysctl kern.sched.name; kenv hw.atrium_rdna2.psp=4; kenv hw.atrium_rdna2.gmc=1; kenv hw.atrium_rdna2.gfx=1; kenv hw.atrium_rdna2.client=1
    kldload /boot/kernel.atrium/atrium_gpu_amd_rdna2.ko; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
    sleep 2; ls -l /dev/atrium-gpu0 /dev/atrium-gpu0ctl; kldstat; dmesg | tail -40' >"$evidence/igpu-attach.txt" 2>&1 || true
vssh 'test -c /dev/atrium-gpu0 && test -c /dev/atrium-gpu0ctl' || {
    tail -30 "$evidence/igpu-attach.txt"
    gate_abort "Atrium RDNA2 driver did not attach /dev/atrium-gpu0"
}
ok "Atrium kernel booted and atrium_gpu_amd_rdna2 attached to vgapci0 (kmod md5 $kmod_md5)"

# ------------------------------------------------------------------------------
# 5. Gate 1.1 (overdraw A/B + GPU timestamps + parity) in guest (zero python3),
#    followed immediately by host-side pull and --analyze-logs grading.
# ------------------------------------------------------------------------------
g11_rc=0
timeout 2400 "$root/scripts/vssh" "STAGE1_RUNS=$runs STAGE1_EXTENT=$extent STAGE1_FRAMES=$frames STAGE1_ALLOW_BUSY=$allow_busy sh -s" >"$evidence/gate11.log" 2>&1 <<'GUEST_G11' || g11_rc=$?
set -eu
kit=/root/ludus-stage1/kit
out=/root/ludus-stage1/out/gate11
rm -rf "$out"
mkdir -p "$out/run" "$out/vk-cache"
chmod 0700 "$out/run" "$out/vk-cache"

mux_pid=
cleanup() {
    if [ -n "$mux_pid" ]; then
        kill "$mux_pid" 2>/dev/null || true
        wait "$mux_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

if [ "${STAGE1_ALLOW_BUSY:-0}" != 1 ]; then
    w=0
    while :; do
        load1=$(sysctl -n vm.loadavg | awk '{ gsub(/[{}]/, ""); print $1 }')
        if awk -v l="$load1" 'BEGIN { exit !(l + 0 <= 1.0) }'; then
            echo "gate11-load1=$load1 (settled after $((w * 5))s)"
            break
        fi
        if [ "$w" -ge 36 ]; then
            echo "gate11-load1=$load1"
            echo "FAIL: guest load $load1 > 1.0 after 180s (set STAGE1_ALLOW_BUSY=1 to override)" >&2
            exit 1
        fi
        sleep 5
        w=$((w + 1))
    done
fi

if [ "$STAGE1_FRAMES" -gt 12 ]; then
    printf '5 press right\n%s release right\n' $((STAGE1_FRAMES - 5)) >"$out/input"
else
    printf '1 press right\n' >"$out/input"
fi

vk_sock="$out/run/vk-gpu.sock"
vk_ready="$out/run/vk-mux.ready"
"$kit/bin/gpu-mint-mux" \
    --mint-exec "$kit/bin/gpu-mint-exec" \
    --vk-sock "$vk_sock" \
    --vk-exec "$kit/bin/aqueduct-gpu-host" \
    --vk-cache-dir "$out/vk-cache" \
    --log "$out/vk-mux.log" \
    --ready-file "$vk_ready" &
mux_pid=$!
i=0
while [ ! -f "$vk_ready" ] && [ "$i" -lt 200 ]; do
    kill -0 "$mux_pid" 2>/dev/null || break
    sleep 0.05
    i=$((i + 1))
done
[ -S "$vk_sock" ] || { echo "FAIL: gpu-mint-mux failed to bind $vk_sock" >&2; cat "$out/vk-mux.log" >&2 || true; exit 1; }

printf '{"file_format_version": "1.0.0", "ICD": {"library_path": "%s/lib/libatrium_vk_icd.so", "api_version": "1.3.0"}}\n' \
    "$kit" >"$out/run/atrium_icd.json"
VK_ICD_FILENAMES="$out/run/atrium_icd.json"
ATRIUM_VK_ICD_SOCKET="$vk_sock"
export VK_ICD_FILENAMES ATRIUM_VK_ICD_SOCKET

r=1
while [ "$r" -le "$STAGE1_RUNS" ]; do
    echo "gate11: run $r arm off"
    LUDUS_BACKEND=vulkan LUDUS_TIME_PARTS=1 LUDUS_DEPTH_PREPASS=0 \
        "$kit/bin/ludus-yard" \
        --bundle "$kit/bundle-lit" \
        --worker "$kit/bin/ludus-worker" \
        --shaders "$kit/shaders" \
        --frames "$STAGE1_FRAMES" \
        --extent "$STAGE1_EXTENT" \
        --input "$out/input" >"$out/arm-off-$r.log.out" 2>"$out/arm-off-$r.log"
    echo "gate11: run $r arm on"
    LUDUS_BACKEND=vulkan LUDUS_TIME_PARTS=1 LUDUS_DEPTH_PREPASS=1 \
        "$kit/bin/ludus-yard" \
        --bundle "$kit/bundle-lit" \
        --worker "$kit/bin/ludus-worker" \
        --shaders "$kit/shaders" \
        --frames "$STAGE1_FRAMES" \
        --extent "$STAGE1_EXTENT" \
        --input "$out/input" >"$out/arm-on-$r.log.out" 2>"$out/arm-on-$r.log"
    r=$((r + 1))
done

echo "gate11: A/B depth pre-pass pixel parity test"
LUDUS_SHADERS="$kit/shaders" "$kit/bin/ludus-stage1-overdraw-test" \
    depth_prepass_matches_forward_across_all_surface_kinds --exact --test-threads=1 >"$out/parity.log" 2>&1
grep -q 'test result: ok\. 1 passed; 0 failed' "$out/parity.log"
sync 2>/dev/null || true
echo "gate11: done"
GUEST_G11

cat "$evidence/gate11.log"
vssh 'tar -C /root/ludus-stage1/out/gate11 -cf - .' 2>/dev/null | tar -C "$evidence/gate11" -xf - 2>/dev/null || true
if [ "$g11_rc" -eq 0 ] && grep -q 'test result: ok\. 1 passed; 0 failed' "$evidence/gate11/parity.log" 2>/dev/null; then
    ok "Gate 1.1 silicon capture + depth pre-pass parity completed"
else
    bad "Gate 1.1 silicon capture failed (rc=$g11_rc; see $evidence/gate11.log)"
fi

if sh "$root/scripts/ludus-stage1-overdraw-check.sh" --analyze-logs "$evidence/gate11" >"$evidence/gate11-analyze.log" 2>&1; then
    cat "$evidence/gate11-analyze.log"
    ok "Gate 1.1 offline --analyze-logs verdict passed"
else
    cat "$evidence/gate11-analyze.log" >&2 || true
    bad "Gate 1.1 offline --analyze-logs verdict failed"
fi

# ------------------------------------------------------------------------------
# 6. Gate 1.3 Part A (all pre-reset measurements & probes, zero python3 in guest),
#    followed immediately by host-side pull BEFORE si_privreg triggers reset.
# ------------------------------------------------------------------------------
g13a_rc=0
timeout 2400 "$root/scripts/vssh" "STAGE1_RUNS=$runs STAGE1_EXTENT=$extent STAGE1_FRAMES=$frames STAGE1_READBACK=$readback STAGE1_ALLOW_BUSY=$allow_busy sh -s" >"$evidence/gate13-partA.log" 2>&1 <<'GUEST_G13A' || g13a_rc=$?
set -eu
kit=/root/ludus-stage1/kit
out=/root/ludus-stage1/out/gate13
rm -rf "$out"
mkdir -p "$out/run" "$out/vk-cache" "$out/native-cache"
chmod 0700 "$out/run" "$out/vk-cache" "$out/native-cache"

mux_pid=
cleanup() {
    if [ -n "$mux_pid" ]; then
        kill "$mux_pid" 2>/dev/null || true
        wait "$mux_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

if [ "${STAGE1_ALLOW_BUSY:-0}" != 1 ]; then
    # Wait for the 1-minute EWMA loadavg from Gate 1.1 to decay back <= 1.0.
    w=0
    while :; do
        load1=$(sysctl -n vm.loadavg | awk '{ gsub(/[{}]/, ""); print $1 }')
        if awk -v l="$load1" 'BEGIN { exit !(l + 0 <= 1.0) }'; then
            echo "gate13-load1=$load1 (settled after $((w * 5))s)"
            break
        fi
        if [ "$w" -ge 36 ]; then
            echo "gate13-load1=$load1"
            echo "FAIL: guest load $load1 > 1.0 after 180s (set STAGE1_ALLOW_BUSY=1 to override)" >&2
            exit 1
        fi
        sleep 5
        w=$((w + 1))
    done
fi

attest_key="$out/run/attest.key"
(umask 077 && dd if=/dev/urandom bs=32 count=1 of="$attest_key" >/dev/null 2>&1)
vk_sock="$out/run/vk-gpu.sock"
native_sock="$out/run/native-gpu.sock"
mux_ready="$out/run/gpu-mux.ready"

"$kit/bin/gpu-mint-mux" \
    --mint-exec "$kit/bin/gpu-mint-exec" \
    --vk-sock "$vk_sock" \
    --vk-exec "$kit/bin/aqueduct-gpu-host" \
    --vk-cache-dir "$out/vk-cache" \
    --native-sock "$native_sock" \
    --native-exec "$kit/bin/atrium-gpu-native-executor" \
    --native-aot "$kit/ludus-gfx1036.aota" \
    --native-cache-dir "$out/native-cache" \
    --attest-key-file "$attest_key" \
    --log "$out/silicon-gpu-mux.log" \
    --ready-file "$mux_ready" &
mux_pid=$!
i=0
while [ ! -f "$mux_ready" ] && [ "$i" -lt 200 ]; do
    kill -0 "$mux_pid" 2>/dev/null || break
    sleep 0.05
    i=$((i + 1))
done
[ -S "$vk_sock" ] && [ -S "$native_sock" ] || {
    echo "FAIL: gpu-mint-mux failed to bind sockets" >&2
    cat "$out/silicon-gpu-mux.log" >&2 || true
    exit 1
}

printf '{"file_format_version": "1.0.0", "ICD": {"library_path": "%s/lib/libatrium_vk_icd.so", "api_version": "1.3.0"}}\n' \
    "$kit" >"$out/run/atrium_icd.json"
VK_ICD_FILENAMES="$out/run/atrium_icd.json"
ATRIUM_VK_ICD_SOCKET="$vk_sock"
export VK_ICD_FILENAMES ATRIUM_VK_ICD_SOCKET

read_cleans() {
    when=$1
    c=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.cleans 2>/dev/null || echo unread)
    m=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.clean_ms_max 2>/dev/null || echo unread)
    echo "LUDUS_GATE big-play cleans $when: $c longest-ms $m" >>"$out/big-play-cleans.txt"
}
: >"$out/big-play-cleans.txt"
: >"$out/run-order.txt"
: >"$out/fd-audit.txt"
read_cleans before

run_arm() {
    tag=$1
    backend=$2
    echo "gate13: arm $tag ($backend, readback=$STAGE1_READBACK)"
    rc=0
    vk_direct_map=0
    if [ "$backend" = vulkan ] && [ "$STAGE1_READBACK" != none ]; then
        vk_direct_map=1
    fi
    LUDUS_BACKEND="$backend" \
    LUDUS_READBACK="$STAGE1_READBACK" \
    ATRIUM_VK_DIRECT_MAP="$vk_direct_map" \
    LUDUS_TIME_PARTS=1 \
    LUDUS_NATIVE_GPU_SOCK="$native_sock" \
    LUDUS_NATIVE_SOCKET="$native_sock" \
    ATRIUM_SHADER_COMPILE_BIN="$kit/bin/atrium-shader-compile" \
    ATRIUM_SHADER_COMPILE="$kit/bin/atrium-shader-compile" \
    ATRIUM_SHADER_ATTEST_KEY_FILE="$attest_key" \
    /usr/bin/time -l \
        "$kit/bin/ludus-yard" \
        --bundle "$kit/bundle-lit" \
        --worker "$kit/bin/ludus-worker" \
        --shaders "$kit/shaders" \
        --extent "$STAGE1_EXTENT" \
        --frames "$STAGE1_FRAMES" >"$out/arm-$tag.log" 2>&1 || rc=$?
    echo "$tag" >>"$out/run-order.txt"
    return "$rc"
}

arm_fail=0
r=1
while [ "$r" -le "$STAGE1_RUNS" ]; do
    run_arm "V$r" vulkan || arm_fail=1
    run_arm "N$r" native || arm_fail=1
    r=$((r + 1))
done
read_cleans after

echo "gate13: fd audit (atrium-shader-compile + live ludus-worker --backend native)"
if "$kit/bin/atrium-shader-compile" --sandbox-check /etc/passwd >"$out/comp-fd.log" 2>&1; then
    echo "atrium-shader-compile gpu-fds 0" >>"$out/fd-audit.txt"
else
    echo "FAIL: atrium-shader-compile --sandbox-check failed" >>"$out/fd-audit.txt"
fi
if fd_line=$("$kit/bin/gpu-mint-mux" --audit-worker-fds \
    --worker "$kit/bin/ludus-worker" \
    --shaders "$kit/shaders" \
    --native-sock "$native_sock" \
    --compiler "$kit/bin/atrium-shader-compile" \
    --attest-key-file "$attest_key" 2>&1); then
    printf '%s\n' "$fd_line" >>"$out/fd-audit.txt"
else
    printf 'FAIL: live ludus-worker fd audit failed (%s)\n' "$fd_line" >>"$out/fd-audit.txt"
fi

echo "gate13: hardware native pixel-reference tests"
pix_rc=0
LUDUS_SHADERS="$kit/shaders" \
LUDUS_NATIVE_GPU_SOCK="$native_sock" \
LUDUS_NATIVE_SOCKET="$native_sock" \
LUDUS_NATIVE_REQUIRE_HW=1 \
ATRIUM_SHADER_COMPILE_BIN="$kit/bin/atrium-shader-compile" \
ATRIUM_SHADER_COMPILE="$kit/bin/atrium-shader-compile" \
ATRIUM_SHADER_ATTEST_KEY_FILE="$attest_key" \
"$kit/bin/ludus-stage1-native-test" \
    native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle \
    native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler \
    native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket \
    native_timing_calibration_and_invalid_call_resilience \
    --exact --nocapture --test-threads=1 >"$out/pixel-reference.txt" 2>&1 || pix_rc=$?
echo "gate13: pixel-reference rc=$pix_rc"

# Stop serialized mux cleanly so no executor holds a GPU fd during probes.
kill "$mux_pid" 2>/dev/null || true
wait "$mux_pid" 2>/dev/null || true
mux_pid=

echo "gate13: si_quota probe"
q_rc=0
timeout 120 "$kit/bin/gpu-mint-exec" 0 "$kit/bin/si-quota" >"$out/si-quota.txt" 2>&1 || q_rc=$?
if [ "$q_rc" -eq 124 ] || [ "$q_rc" -ge 128 ]; then
    echo "FAIL: si-quota terminated by timeout or signal (rc=$q_rc)" >>"$out/si-quota.txt"
fi

echo "gate13: si_leftover isolation modes (excl, dummy, slots)"
: >"$out/si-leftover.txt"
l_rc=0
for lmode in excl dummy slots; do
    echo "=== si-leftover SI_LEFT_ONLY=$lmode ===" >>"$out/si-leftover.txt"
    m_rc=0
    SI_LEFT_ONLY="$lmode" timeout 60 "$kit/bin/si-leftover" >>"$out/si-leftover.txt" 2>&1 || m_rc=$?
    if [ "$m_rc" -eq 124 ] || [ "$m_rc" -ge 128 ]; then
        echo "FAIL: si-leftover ($lmode) terminated by timeout or signal (rc=$m_rc)" >>"$out/si-leftover.txt"
    fi
    if [ "$m_rc" -ne 0 ]; then
        l_rc=$m_rc
    fi
done

echo "gate13: fuzz_wire"
f_rc=0
"$kit/bin/atrium-gpu-native-proto-fuzz" >"$out/fuzz.log" 2>&1 || f_rc=$?

dmesg >"$out/dmesg-before-privreg.txt" 2>&1 || true
sync 2>/dev/null || true
echo "gate13: partA done (arm_fail=$arm_fail pix_rc=$pix_rc q_rc=$q_rc l_rc=$l_rc f_rc=$f_rc)"
[ "$arm_fail" -eq 0 ] && [ "$pix_rc" -eq 0 ] && [ "$f_rc" -eq 0 ]
GUEST_G13A

cat "$evidence/gate13-partA.log"
# Pull ALL pre-reset Gate 1.3 evidence to host BEFORE triggering si_privreg reset!
vssh 'tar -C /root/ludus-stage1/out/gate13 -cf - .' 2>/dev/null | tar -C "$evidence/gate13" -xf - 2>/dev/null || true
if [ "$g13a_rc" -eq 0 ]; then
    ok "Gate 1.3 Part A (alternating V/N, pixel-ref, fd-audit, si_quota, si_leftover, fuzz) captured and synced to host"
else
    bad "Gate 1.3 Part A failed (rc=$g13a_rc; pre-reset logs saved in $evidence/gate13)"
fi

# ------------------------------------------------------------------------------
# 7. Gate 1.3 Part B: si_privreg intentional iGPU reset probe (run LAST!).
#    Streamed directly to host under a bounded timeout so any reset hang is
#    diagnosed cleanly without losing Gate 1.1 or Gate 1.3 Part A evidence.
# ------------------------------------------------------------------------------
echo "=== Running si_privreg reset probe (last step; all pre-reset evidence already pulled) ==="
priv_rc=0
timeout 180 "$root/scripts/vssh" 'timeout 120 /root/ludus-stage1/kit/bin/gpu-mint-exec 0 /root/ludus-stage1/kit/bin/si-privreg' \
    >"$evidence/gate13/si-privreg.txt" 2>&1 || priv_rc=$?
if [ "$priv_rc" -eq 124 ] || [ "$priv_rc" -ge 128 ]; then
    echo "FAIL: si-privreg terminated by host/guest timeout or signal (rc=$priv_rc)" >>"$evidence/gate13/si-privreg.txt"
fi
cat "$evidence/gate13/si-privreg.txt" || true

# Capture post-reset dmesg if the guest survived the reset!
if timeout 20 "$root/scripts/vssh" 'dmesg' >"$evidence/gate13/dmesg-after-privreg.txt" 2>&1; then
    ok "guest remained responsive after si_privreg reset (dmesg captured)"
    timeout 60 "$root/scripts/vssh" 'devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; kldunload atrium_gpu_amd_rdna2; dmesg | tail -40' \
        >"$evidence/igpu-detach.txt" 2>&1 || true
else
    bad "guest became unresponsive after si_privreg reset (rc=$priv_rc; pre-reset dmesg in $evidence/gate13/dmesg-before-privreg.txt)"
fi

# ------------------------------------------------------------------------------
# 8. Host-side strict Gate 1.3 --analyze-logs verdict (D8 + all isolation checks).
# ------------------------------------------------------------------------------
if sh "$root/scripts/ludus-stage1-native-gate.sh" --analyze-logs "$evidence/gate13" >"$evidence/gate13-analyze.log" 2>&1; then
    cat "$evidence/gate13-analyze.log"
    ok "Gate 1.3 offline --analyze-logs verdict passed (D8 + pixel-ref + si_quota + si_leftover + si_privreg + 0 GPU fds)"
else
    cat "$evidence/gate13-analyze.log" >&2 || true
    bad "Gate 1.3 offline --analyze-logs verdict failed (see $evidence/gate13-analyze.log)"
fi

gate_end
