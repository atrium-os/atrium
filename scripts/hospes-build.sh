#!/bin/sh
# Hospes H1: build the loader fixtures and the fixture runner, and run the fixtures.
#
#   sh scripts/hospes-build.sh fixtures            # rebuild hospes/fixtures/bin/{x86_64,aarch64}
#   sh scripts/hospes-build.sh focal               # fetch focal's libstdc++ (S5) into ~/.cache
#   sh scripts/hospes-build.sh cxxset              # rebuild the S5 C++ fixture against it
#   sh scripts/hospes-build.sh runner TRIPLE       # static no_std runner for TRIPLE
#   sh scripts/hospes-build.sh codec TRIPLE        # hospes-codec (OpenH264 host) for TRIPLE
#   sh scripts/hospes-build.sh test-linux          # x86_64 native + aarch64 under qemu-user
#   sh scripts/hospes-build.sh test RUNNER FIXDIR  # run every fixture with RUNNER (any OS)
#   sh scripts/hospes-build.sh conform CODEC LIB STREAMDIR REF.sha  # H2 conformance (any OS)
#   sh scripts/hospes-build.sh cdm TRIPLE          # hospes-cdm (CDM host) for TRIPLE
#   sh scripts/hospes-build.sh p11 TRIPLE          # sigillum-p11 (token PKCS#11 host)
#   sh scripts/hospes-build.sh p11-check           # sigillum-p11 over p11test.so (needs focal)
#   sh scripts/hospes-build.sh test-cdm            # H3: rebuild the test CDM, its vectors and
#                                                  #   the reference transcript (Linux)
#   sh scripts/hospes-build.sh cdm-check-linux     # H3: hospes-cdm vs the reference host,
#                                                  #   x86_64 native + aarch64 under qemu-user
#   sh scripts/hospes-build.sh cdm-check CHECK CDM ARCH  # H3 on any OS: run hospes-cdm-check
#                                                  #   and diff with the committed transcript
#
# conform: decode every stream in STREAMDIR with hospes-codec --file and compare the I420
# output's SHA-256 with REF.sha ("<sha256> <stream name>" lines), made by the H0 reference
# host (hospes/probe/h264host.c) running the same OpenH264 binary under real glibc.
#
# The fixtures are -nostdlib shared objects built with clang + lld for both machines; every
# import comes from the runner's host table, so they test the loader before the glibc shim
# exists (docs/spec/hospes.md §11.1). The built .so files are committed so the FreeBSD VMs
# run exactly what Linux ran.
#
# The runner is #![no_std] with its own _start: built static, non-PIE, with rust-lld and
# -Z build-std=core,alloc (the repo's .cargo/config asks for build-std of std, which a
# no_std binary does not want; the command line overrides it).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
H="$ROOT/hospes"

build_fixtures() {
    src="$H/fixtures/src"
    for arch in x86_64 aarch64; do
        out="$H/fixtures/bin/$arch"
        mkdir -p "$out"
        cc="clang --target=$arch-linux-gnu -fuse-ld=lld -nostdlib -ffreestanding -fPIC -O1 -g0"
        $cc -shared -Wl,--version-script="$src/host-stub.map" -Wl,-soname,libhost.so \
            -o "$out/libhost.so" "$src/host-stub.c"
        lk="-shared -Wl,-z,now -Wl,-z,relro -Wl,--hash-style=gnu -L$out -lhost -Wl,--build-id=none"
        $cc $lk -o "$out/reloc.so" "$src/reloc.c"
        $cc $lk -Wl,-z,pack-relative-relocs -Wl,--hash-style=sysv -o "$out/reloc-relr.so" "$src/reloc.c"
        $cc $lk -o "$out/tls.so" "$src/tls.c"
        $cc $lk -o "$out/ifunc.so" "$src/ifunc.c"
        $cc $lk -Wl,-init=fixture_dt_init -o "$out/init.so" "$src/init.c"
        $cc $lk -fstack-protector-all -o "$out/canary.so" "$src/canary.c"
        $cc $lk -o "$out/unknown.so" "$src/unknown.c"
        $cc $lk -o "$out/badversion.so" "$src/badversion.c"
        $cc $lk -o "$out/probe.so" "$src/probe.c"
        $cc $lk -o "$out/trap.so" "$src/trap.c"
        # Two libraries loaded as one set: user.so imports from dep.so.
        $cc $lk -Wl,-soname,libdep.so -o "$out/dep.so" "$src/dep.c"
        ln -sf dep.so "$out/libdep.so"
        $cc $lk -ldep -o "$out/user.so" "$src/user.c"
        rm -f "$out/libhost.so" "$out/libdep.so"
        # S5: a PKCS#11 module that reaches its token only through PC/SC (sigillum-p11's
        # check). x86_64 only, as the vendor module it stands in for.
        if [ "$arch" = x86_64 ]; then
            $cc -shared -Wall -Wextra -Wno-cast-function-type -Wl,-z,now -Wl,-z,relro -Wl,--build-id=none \
                -Wl,--allow-shlib-undefined -o "$out/p11test.so" "$src/p11test.c"
        fi
        # H4: a glibc-built C++ library shaped like Widevine: LLVM libc++abi linked in
        # statically, the unwinder imported from libgcc_s, old glibc symbol versions.
        clang++ --target=$arch-linux-gnu -fuse-ld=lld -O2 -fPIC -shared -nostdlib++ -std=c++17 \
            -fvisibility=hidden -Wall -Wl,--as-needed -Wl,-z,now -Wl,-z,relro -Wl,--build-id=none \
            -o "$out/glibc.so" "$src/glibc.cc" "$(cxxabi $arch)"
        echo "fixtures: $out"
    done
}

# focal_libstdcxx: Ubuntu focal's libstdc++ 6.0.28 (the InnaIT PKCS#11 module's) and gcc 9's
# headers, unpacked once into ~/.cache, each deb pinned by SHA-256. Never committed.
FOCAL="$HOME/.cache/hospes-focal-libstdcxx"
focal_libstdcxx() {
    [ -f "$FOCAL/root/usr/lib/x86_64-linux-gnu/libstdc++.so.6.0.28" ] && return 0
    mkdir -p "$FOCAL"
    for e in \
        "7f9222342d3551d063bf651319ec397c39278eeeb9ab5950ae0e8c28ef0af431 pool/main/g/gcc-10/libstdc++6_10.5.0-1ubuntu1~20.04_amd64.deb" \
        "e8c637e8f5a87f05b3f1dad0e020cc3763c384f5bb0fc159f69277645a2444df pool/main/g/gcc-9/libstdc++-9-dev_9.4.0-1ubuntu1~20.04.2_amd64.deb"; do
        sha="${e%% *}"; url="${e#* }"
        f="$FOCAL/$(basename "$url")"
        [ -f "$f" ] || curl -sSfL -o "$f" "http://archive.ubuntu.com/ubuntu/$url"
        echo "$sha  $f" | sha256sum -c --quiet || { rm -f "$f"; echo "focal deb checksum mismatch: $url" >&2; exit 1; }
        dpkg-deb -x "$f" "$FOCAL/root"
    done
}

# S5: the C++ fixture against focal's libstdc++ (x86_64 only, like the vendor module).
build_cxxset() {
    focal_libstdcxx
    r="$FOCAL/root/usr"
    clang++ --target=x86_64-linux-gnu -fuse-ld=lld -O2 -fPIC -shared -std=c++17 -nostdinc++ -nostdlib \
        -isystem "$r/include/c++/9" -isystem "$r/include/x86_64-linux-gnu/c++/9" \
        -Wall -Wl,-z,now -Wl,-z,relro -Wl,--build-id=none \
        -o "$H/fixtures/bin/x86_64/cxxset.so" "$H/fixtures/src/cxxset.cc" "$r/lib/x86_64-linux-gnu/libstdc++.so.6"
    echo "$H/fixtures/bin/x86_64/cxxset.so"
}

# cxxabi ARCH: a static LLVM libc++abi for ARCH. x86_64: the host's libc++abi-18-dev
# (apt). aarch64: the same package's arm64 build, unpacked once into ~/.cache (Ubuntu
# ports; only the archive is used, nothing from it runs on the host).
cxxabi() {
    case "$1" in
        x86_64) a=/usr/lib/llvm-18/lib/libc++abi.a
            [ -f "$a" ] || { echo "need libc++abi-18-dev (apt install libc++abi-18-dev)" >&2; exit 1; } ;;
        aarch64) c="$HOME/.cache/hospes-cxxabi-arm64"; a="$c/usr/lib/llvm-18/lib/libc++abi.a"
            if [ ! -f "$a" ]; then
                mkdir -p "$c"
                curl -sSfL -o "$c/d.deb" "http://ports.ubuntu.com/ubuntu-ports/pool/universe/l/llvm-toolchain-18/libc++abi-18-dev_18.1.3-1ubuntu1_arm64.deb"
                dpkg-deb -x "$c/d.deb" "$c"
            fi ;;
    esac
    echo "$a"
}

# The H3 test CDM (C++, test-only) and the Linux reference host. The .so files, vectors and
# the reference transcript are committed, so the FreeBSD VMs check against what Linux ran.
T="$H/test-cdm"
build_test_cdm() {
    f="-O2 -fPIC -shared -fno-exceptions -fno-rtti -fvisibility=hidden -fstack-protector-strong -std=c++17 -Wall -Wextra"
    f="$f -I$H/probe/third_party -nostdlib++ -Wl,--version-script=$T/exports.map -Wl,--build-id=none"
    mkdir -p "$T/bin" "$T/vectors"
    clang++ --target=x86_64-linux-gnu -fuse-ld=lld $f -o "$T/bin/x86_64-clearkey.so" "$T/clearkey.cc" "$T/aes.cc"
    clang++ --target=aarch64-linux-gnu -fuse-ld=lld $f -o "$T/bin/aarch64-clearkey.so" "$T/clearkey.cc" "$T/aes.cc"
    python3 "$T/make-vectors.py" "$T/vectors"
    tmp=$(mktemp -d)
    g++ -O1 -std=c++17 -Wall -I"$H/probe/third_party" -o "$tmp/refhost" "$T/refhost.cc" -ldl
    aarch64-linux-gnu-g++ -O1 -std=c++17 -I"$H/probe/third_party" -o "$tmp/refhost-arm64" "$T/refhost.cc" -ldl
    "$tmp/refhost" "$T/bin/x86_64-clearkey.so" "$T/vectors" > "$T/vectors/transcript.txt"
    qemu-aarch64-static -L /usr/aarch64-linux-gnu "$tmp/refhost-arm64" "$T/bin/aarch64-clearkey.so" "$T/vectors" > "$tmp/arm.txt"
    diff "$T/vectors/transcript.txt" "$tmp/arm.txt" >&2 || { echo "reference transcripts differ between machines" >&2; exit 1; }
    rm -rf "$tmp"
    echo "test CDM, vectors and transcript: $T" >&2
}

# cdm_check CHECK CDM ARCH [WRAPPER]: run the scenario, diff with the reference transcript.
cdm_check() {
    check="$1"; cdm="$2"; arch="$3"; wrap="${4:-}"
    out="${TMPDIR:-/tmp}/hospes-cdm-check.$$"
    mkdir -p "$out"
    if [ -n "$wrap" ]; then
        printf '#!/bin/sh\nexec %s %s "$@"\n' "$wrap" "$cdm" > "$out/cdm.sh"; chmod +x "$out/cdm.sh"; cdm="$out/cdm.sh"
    fi
    if "$check" "$cdm" "$T/bin/$arch-clearkey.so" "$T/vectors" > "$out/transcript.txt" 2> "$out/err.txt" &&
        diff "$T/vectors/transcript.txt" "$out/transcript.txt" >&2; then
        echo "hospes-cdm ($arch): transcript equals the reference host's ($(wc -l < "$out/transcript.txt") lines)" >&2
        rm -rf "$out"
    else
        echo "hospes-cdm ($arch): MISMATCH; see $out" >&2; cat "$out/err.txt" >&2; return 1
    fi
}

# build_bin TRIPLE PACKAGE: a static no_std Hospes binary.
# Shipping FreeBSD binaries (hospes-codec, hospes-cdm, sigillum-p11) build
# hermetically via Fabrica (recipes/org.atrium.system.hospes/recipe.toml) and
# are staged into hospes/target/<TRIPLE>/release/ for downstream callers.
# Linux test targets and the test-only hospes-fixture-runner use direct cargo.
build_bin() {
    triple="$1"; pkg="$2"
    case "$triple:$pkg" in
        aarch64-unknown-freebsd:hospes-codec|x86_64-unknown-freebsd:hospes-codec|\
        aarch64-unknown-freebsd:hospes-cdm|x86_64-unknown-freebsd:hospes-cdm|\
        aarch64-unknown-freebsd:sigillum-p11|x86_64-unknown-freebsd:sigillum-p11)
            . "$ROOT/scripts/lib/fabrica-build.sh"
            _hb_stage="$H/target/$triple/release"
            (
                _hb_work="$(mktemp -d "${TMPDIR:-/tmp}/hospes-fabrica.XXXXXX")" || exit 1
                trap 'rm -rf "$_hb_work"' EXIT INT TERM
                chmod 0700 "$_hb_work" || exit 1
                fabrica_build_recipe "$ROOT" \
                    "$ROOT/recipes/org.atrium.system.hospes/recipe.toml" \
                    "$triple" none "$_hb_work/out" "$_hb_stage" >&2
            ) || return $?
            if [ ! -x "$_hb_stage/$pkg" ]; then
                echo "hospes-build: Fabrica did not stage $_hb_stage/$pkg" >&2
                return 1
            fi
            echo "$_hb_stage/$pkg"
            return 0
            ;;
    esac
    (
        cd "$H"
        RUSTFLAGS="-C relocation-model=static -C force-unwind-tables=yes -C target-feature=+crt-static -C linker=rust-lld -C linker-flavor=ld.lld -C link-arg=-static -C link-arg=--no-dynamic-linker -C link-arg=-z -C link-arg=noexecstack" \
            cargo build --release -p "$pkg" --target "$triple" \
            -Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem \
            --config 'profile.release.panic="abort"' >&2
    )
    echo "$H/target/$triple/release/$pkg"
}

build_runner() { build_bin "$1" hospes-fixture-runner; }

# run_all RUNNER FIXDIR [WRAPPER]
run_all() {
    r="$1"; d="$2"; w="${3:-}"
    fails=0
    for f in reloc reloc-relr tls ifunc init canary; do
        $w "$r" run "$d/$f.so" || fails=$((fails + 1))
    done
    for f in unknown badversion; do
        $w "$r" refuse "$d/$f.so" || fails=$((fails + 1))
    done
    $w "$r" probe "$d/probe.so" || fails=$((fails + 1))
    # Two libraries as one set: functions, data and TLS across modules.
    $w "$r" set "$d/user.so" "$d/dep.so" || fails=$((fails + 1))
    # K1: raw Linux calls from the library, under the trap; on Linux also the reference run
    # where the kernel answers them.
    $w "$r" trap "$d/trap.so" || fails=$((fails + 1))
    if [ "$(uname -s)" = Linux ]; then
        $w "$r" raw "$d/trap.so" || fails=$((fails + 1))
    fi
    # H4: a glibc-built C++ library against the real shim (exceptions through the unwinder).
    $w "$r" glibc "$d/glibc.so" || fails=$((fails + 1))
    # S5: a C++ library with the real focal libstdc++, loaded as a set (when it is fetched:
    # sh scripts/hospes-build.sh focal).
    lsc="$HOME/.cache/hospes-focal-libstdcxx/root/usr/lib/x86_64-linux-gnu/libstdc++.so.6.0.28"
    if [ -f "$d/cxxset.so" ] && [ -f "$lsc" ]; then
        $w "$r" cxx-set "$d/cxxset.so" "$lsc" || fails=$((fails + 1))
    fi
    for m in relro-write text-write; do
        set +e
        $w "$r" "$m" "$d/reloc.so" 2>/dev/null
        st=$?
        set -e
        # (st, not rc: callers keep their own rc.) SIGSEGV (139) or SIGBUS (138) through the shell.
        if [ "$st" -eq 139 ] || [ "$st" -eq 138 ]; then
            echo "PASS $m (faulted, status $st)" >&2
        else
            echo "FAIL $m: status $st, expected a fault" >&2
            fails=$((fails + 1))
        fi
    done
    echo "hospes fixtures: $fails failed" >&2
    [ "$fails" -eq 0 ]
}

# p11_check: sigillum-p11 (x86_64) over the p11test fixture and a fake CCID token.
LSC="$HOME/.cache/hospes-focal-libstdcxx/root/usr/lib/x86_64-linux-gnu/libstdc++.so.6.0.28"
p11_check() {
    [ -f "$LSC" ] || focal_libstdcxx >/dev/null
    host=$(build_bin x86_64-unknown-linux-gnu sigillum-p11)
    (cd "$H" && cargo build --release -p sigillum-p11-check >&2)
    "$H/target/release/sigillum-p11-check" "$host" "$H/fixtures/bin/x86_64/p11test.so" "$LSC" >&2
}

sha() { if command -v sha256sum >/dev/null; then sha256sum < "$1" | cut -d' ' -f1; else sha256 -q "$1"; fi; }

conform() {
    codec="$1"; lib="$2"; dir="$3"; ref="$4"
    out="${TMPDIR:-/tmp}/hospes-conform.$$"
    mkdir -p "$out"
    fails=0; n=0
    while read -r want name; do
        n=$((n + 1))
        if ! $codec --file "$lib" "$dir/$name" "$out/$name.yuv" 2>"$out/$name.log"; then
            echo "FAIL $name: $(tail -1 "$out/$name.log")" >&2; fails=$((fails + 1)); continue
        fi
        got=$(sha "$out/$name.yuv")
        if [ "$got" = "$want" ]; then
            echo "MATCH $name ($(tail -1 "$out/$name.log" | sed 's/hospes-codec: //'))" >&2
        else
            echo "DIFF $name" >&2; fails=$((fails + 1))
        fi
    done < "$ref"
    rm -rf "$out"
    echo "hospes conformance: $((n - fails))/$n match" >&2
    [ "$fails" -eq 0 ]
}

case "${1:-}" in
    fixtures) build_fixtures ;;
    focal) focal_libstdcxx; echo "$FOCAL" ;;
    cxxset) build_cxxset ;;
    runner) build_runner "$2" ;;
    codec) build_bin "$2" hospes-codec ;;
    cdm) build_bin "$2" hospes-cdm ;;
    p11) build_bin "$2" sigillum-p11 ;;
    p11-check) p11_check ;;
    test-cdm) build_test_cdm ;;
    cdm-check) cdm_check "$2" "$3" "$4" ;;
    cdm-check-linux)
        x=$(build_bin x86_64-unknown-linux-gnu hospes-cdm)
        a=$(build_bin aarch64-unknown-linux-gnu hospes-cdm)
        (cd "$H" && cargo build --release -p hospes-cdm-check >&2)
        rc=0
        cdm_check "$H/target/release/hospes-cdm-check" "$x" x86_64 || rc=1
        cdm_check "$H/target/release/hospes-cdm-check" "$a" aarch64 qemu-aarch64-static || rc=1
        # As portcullisd's OpenCdm starts it: no arguments, the descriptors on stdin.
        HOSPES_CDM_CHECK_FDS_FROM=1 cdm_check "$H/target/release/hospes-cdm-check" "$x" x86_64 || rc=1
        exit $rc ;;
    test) run_all "$2" "$3" ;;
    conform) conform "$2" "$3" "$4" "$5" ;;
    test-linux)
        x=$(build_runner x86_64-unknown-linux-gnu)
        a=$(build_runner aarch64-unknown-linux-gnu)
        echo "== x86_64 (native)" >&2
        rc=0
        run_all "$x" "$H/fixtures/bin/x86_64" || rc=1
        echo "== aarch64 (qemu-aarch64-static)" >&2
        run_all "$a" "$H/fixtures/bin/aarch64" qemu-aarch64-static || rc=1
        # The H4 fixture's reference run: the same .so under real glibc.
        tmp=$(mktemp -d)
        cc -O1 -o "$tmp/host" "$H/fixtures/src/glibc-host.c" -ldl
        aarch64-linux-gnu-gcc -O1 -o "$tmp/host-arm64" "$H/fixtures/src/glibc-host.c" -ldl
        "$tmp/host" "$H/fixtures/bin/x86_64/glibc.so" >&2 || rc=1
        qemu-aarch64-static -L /usr/aarch64-linux-gnu "$tmp/host-arm64" "$H/fixtures/bin/aarch64/glibc.so" >&2 || rc=1
        rm -rf "$tmp"
        # S5: the token host, when focal's libstdc++ is fetched.
        if [ -f "$LSC" ]; then p11_check || rc=1; fi
        exit $rc ;;
    *) sed -n '2,8p' "$0"; exit 2 ;;
esac
