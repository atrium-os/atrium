#!/bin/sh
# Ludus on a FreeBSD guest, first step of M3 (docs/spec/ludus.md §9): the
# yard and its worker, cross-built on the host, run on a booted guest from
# its local disk. Not jailed yet: this finds a Vulkan the worker can use in
# the guest and proves the game, the worker and the cooked bundle run there.
#
# Run against a booted guest (VM_SSH_PORT), or on a disposable one:
#   ARCH=amd64 sh scripts/cloud-vm.sh test ludus [EVIDENCE_DIR]
# Needs on the host: the cross sysroot (SYSROOT, as cloud-vm.sh exports it),
# glslang (GLSLANG names it) and python3. The guest needs a Vulkan loader
# and driver; if it has none this installs the software one from packages
# (vulkan-loader, mesa-devel), which is a development guest's convenience
# and not what ships. LUDUS_GUEST_PKGS names the host's set of those
# packages (scripts/ludus-guest-pkgs.py), so the run needs no network;
# cloud-vm.sh checks it before it boots a guest.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin ludus-guest 9
evidence=${1:-$(mktemp -d "${TMPDIR:-/tmp}/ludus-guest.XXXXXX")}
mkdir -p "$evidence"
printf 'Evidence: %s\n' "$evidence"
target=${LUDUS_GUEST_TARGET:-x86_64-unknown-freebsd}
jobs=${LUDUS_BUILD_JOBS:-6}
VSSH_CONNECT_TIMEOUT=${VSSH_CONNECT_TIMEOUT:-30}
export VSSH_CONNECT_TIMEOUT
vssh() { "$root/scripts/vssh" "$@"; }

[ -f "${SYSROOT:-}/usr/lib/Scrt1.o" ] || gate_abort "SYSROOT does not name a FreeBSD sysroot"
S=$SYSROOT
cross="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"

# Host side: shaders, the two guest programs, and the cooked yard.
# With the stages of a probe only for a run that measures by them
# (LUDUS_SCENE_PROBE=1) or runs the renderer's tests, one of which does.
probe_stages=0
[ "${LUDUS_SCENE_PROBE:-0}" != 1 ] && [ "${LUDUS_FIXTURES:-0}" != 1 ] || probe_stages=1
PROBE=$probe_stages sh "$root/ludus-render/shaders/build.sh" || gate_abort "shaders did not compile"
for crate in ludus-render ludus-yard; do
    (cd "$root/$crate" && RUSTFLAGS="$cross" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target") \
        >"$evidence/build-$crate.log" 2>&1 || gate_abort "$crate did not cross-build (see $evidence/build-$crate.log)"
done
(cd "$root/ludus-cook" && nice -n 19 cargo build --locked --release -j "$jobs") >"$evidence/build-ludus-cook.log" 2>&1 ||
    gate_abort "ludus-cook did not build"
stage=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/kit" "$stage/kit/shaders"
python3 "$root/ludus-cook/fixtures/make-yard.py" "$stage/authoring" >/dev/null
"$root/ludus-cook/target/release/ludus-cook" "$stage/authoring/yard.gltf" "$stage/kit/bundle" >"$evidence/cook.log" ||
    gate_abort "the yard did not cook"
# The yard with its waver, its fountain and its toon ball, for a big play
# that asks for them (LUDUS_BIG_FIGURE=1).
# LUDUS_BIG_LIT=1 lights it too: a lamp, a spot that casts shadows, a
# steel orb.
lit=
[ "${LUDUS_BIG_LIT:-0}" != 1 ] || lit=--lit
python3 "$root/ludus-cook/fixtures/make-yard.py" "$stage/authoring-figure" --figure --fountain --toon $lit >/dev/null
"$root/ludus-cook/target/release/ludus-cook" "$stage/authoring-figure/yard.gltf" "$stage/kit/bundle-figure" >"$evidence/cook-figure.log" ||
    gate_abort "the yard with its waver, fountain and toon ball did not cook: $(tail -3 "$evidence/cook-figure.log")"
# And the yard with its walker, felled by the ball on the way to the goal.
python3 "$root/ludus-cook/fixtures/make-yard.py" "$stage/authoring-walker" --walker >/dev/null
"$root/ludus-cook/target/release/ludus-cook" "$stage/authoring-walker/yard.gltf" "$stage/kit/bundle-walker" >"$evidence/cook-walker.log" ||
    gate_abort "the yard with its walker did not cook: $(tail -3 "$evidence/cook-walker.log")"
cp "$root/ludus-render/target/$target/release/ludus-worker" "$root/ludus-yard/target/$target/release/ludus-yard" "$stage/kit/"
cp "$root"/ludus-render/shaders/*.spv "$stage/kit/shaders/"
[ "$probe_stages" = 0 ] || cp -R "$root/ludus-render/shaders/probe" "$stage/kit/shaders/probe"
: >"$stage/kit/still.input"
printf '60 press right\n150 release right\n' >"$stage/kit/pushed.input"
printf '60 press left\n128 release left\n128 press right\n196 release right\n196 press down\n' >"$stage/kit/felled.input"
ok "shaders, guest programs and the cooked yard built on the host"

# Stage onto the guest's local disk, and check every byte arrived.
tar -C "$stage" -cf "$stage/kit.tar" kit
want=$(sha256sum "$stage/kit.tar" | awk '{ print $1 }')
vssh 'rm -rf /root/ludus-guest && mkdir -p /root/ludus-guest && cat >/root/ludus-guest/kit.tar' <"$stage/kit.tar"
got=$(vssh 'sha256 -q /root/ludus-guest/kit.tar && cd /root/ludus-guest && tar -xf kit.tar' | head -1)
check "the kit arrived on the guest whole" "$want" "$got"

# The software Vulkan from the package servers, into the log named. The
# host's resolver can be out for a while, so the guest first waits, two
# minutes at most, for the servers' name, and says how long it took.
from_servers() {
    vssh 'n=0
        until getent hosts pkg.freebsd.org >/dev/null 2>&1; do
            n=$((n + 1))
            [ "$n" -lt 24 ] || { echo "pkg.freebsd.org did not resolve in 120 s"; exit 1; }
            sleep 5
        done
        echo "pkg.freebsd.org resolved after $((n * 5)) s"
        env ASSUME_ALWAYS_YES=yes timeout 600 pkg install -y vulkan-loader mesa-devel' >"$1" 2>&1 || true
    grep -h 'pkg.freebsd.org \(resolved\|did not\)' "$1" | sed 's/^/  /' || true
}

# A Vulkan loader and at least one driver manifest in the guest.
vulkan='ls /usr/local/lib/libvulkan.so.1 >/dev/null 2>&1 && ls /usr/local/share/vulkan/icd.d/*.json /usr/local/etc/vulkan/icd.d/*.json 2>/dev/null | head -5'
drivers=$(vssh "$vulkan" || true)
if [ -z "$drivers" ]; then
    echo "  no Vulkan in the guest; installing the software one from packages"
    # The packages need about 2.5 GiB. If the disk is larger than its
    # partitions (cloud-vm.sh grows a disposable clone), take the space.
    vssh 'disk=$(gpart show | awk "/^=>/ { print \$4; exit }")
        gpart recover "$disk"
        part=$(gpart show "$disk" | awk "/freebsd-ufs/ { i = \$3 } END { print i }")
        gpart resize -i "$part" "$disk" && growfs -y /
        df -m /' >"$evidence/grow.log" 2>&1 || true
    free=$(vssh 'df -m / | awk "NR == 2 { print \$4 }"' || echo 0)
    [ "${free:-0}" -ge 3000 ] || gate_abort "the guest has ${free:-0} MiB free; the packages need 3000 (see $evidence/grow.log)"
    case "${LUDUS_GUEST_PKGS:-network}" in
    network)
        from_servers "$evidence/pkg.log"
        ;;
    *)
        # From the host's own set, with no network: checked here, checked
        # again on the guest, then added by pkg from the files alone. A
        # guest with no pkg yet takes pkg-static out of pkg's own package.
        python3 "$root/scripts/ludus-guest-pkgs.py" check "$LUDUS_GUEST_PKGS" >"$evidence/pkg-set.txt" ||
            gate_abort "the guest's package set at $LUDUS_GUEST_PKGS is not whole"
        tar -C "$LUDUS_GUEST_PKGS" -cf "$stage/pkgs.tar" .
        want=$(sha256sum "$stage/pkgs.tar" | awk '{ print $1 }')
        vssh 'rm -rf /var/tmp/ludus-pkgs && mkdir -p /var/tmp/ludus-pkgs && cat >/var/tmp/ludus-pkgs.tar' <"$stage/pkgs.tar"
        got=$(vssh 'sha256 -q /var/tmp/ludus-pkgs.tar && tar -C /var/tmp/ludus-pkgs -xf /var/tmp/ludus-pkgs.tar && rm /var/tmp/ludus-pkgs.tar' | head -1)
        [ "$want" = "$got" ] || gate_abort "the package set did not arrive on the guest whole"
        vssh 'cd /var/tmp/ludus-pkgs || exit 1
            # The set is the newest built for this ABI; a guest a little
            # older than the builders takes it all the same.
            export ASSUME_ALWAYS_YES=yes IGNORE_OSVERSION=yes
            freebsd-version -ku; pkg config abi 2>/dev/null || true
            if pkg -N >/dev/null 2>&1; then tool=pkg; else
                mkdir -p /var/tmp/ludus-pkg-static &&
                    tar -C /var/tmp/ludus-pkg-static -xf ./pkg-[0-9]*.pkg -s ",/.*/,,g" "*/pkg-static" || exit 1
                tool=/var/tmp/ludus-pkg-static/pkg-static
                timeout 300 "$tool" add ./pkg-[0-9]*.pkg || exit 1
            fi
            echo "adding with $tool"
            timeout 600 "$tool" add ./vulkan-loader-[0-9]*.pkg ./mesa-devel-[0-9]*.pkg' >"$evidence/pkg.log" 2>&1 || true
        # The files are the first way, not the only one: if adding them
        # failed, say so and ask the package servers.
        if [ -z "$(vssh "$vulkan" || true)" ]; then
            echo "  the package set did not install (see $evidence/pkg.log); trying the package servers"
            from_servers "$evidence/pkg-network.log"
        fi
        ;;
    esac
    drivers=$(vssh "$vulkan" || true)
fi
printf '%s\n' "$drivers" >"$evidence/vulkan-drivers.txt"
if [ -n "$drivers" ]; then ok "the guest has a Vulkan loader and driver: $(echo "$drivers" | tr '\n' ' ')"; else
    gate_abort "the guest has no Vulkan loader and driver (see $evidence/pkg.log)"
fi

# The game, from the guest's own disk: nothing held, right held, and the
# way over the ramp, where the walker stands.
for run in still pushed felled; do
    bundle=bundle
    [ "$run" != felled ] || bundle=bundle-walker
    vssh "cd /root/ludus-guest/kit && LUDUS_BACKEND=vulkan timeout 300 ./ludus-yard --bundle $bundle --worker ./ludus-worker --shaders shaders \
        --frames 300 --extent 640x360 --input $run.input --dump-last $run.frame >$run.out 2>$run.err; echo \$? >$run.rc" || true
    for part in out err rc frame; do
        vssh "cat /root/ludus-guest/kit/$run.$part" >"$evidence/$run.$part" 2>/dev/null || true
    done
done
check "the game ran to the end with nothing held" 0 "$(cat "$evidence/still.rc" 2>/dev/null || echo none)"
check "the game ran to the end with right held" 0 "$(cat "$evidence/pushed.rc" 2>/dev/null || echo none)"

# What the two runs say, read the same way the host test reads them.
verdict=$(python3 - "$evidence" <<'PY'
import sys
def read(path):
    at, counts = {}, {}
    for line in open(path):
        words = line.split()
        if words and words[0] == "at":
            at[words[1]] = [float(w) for w in words[2:5]]
        elif len(words) == 2:
            counts[words[0]] = int(words[1])
    return at, counts
try:
    (still, sc), (pushed, pc) = read(sys.argv[1] + "/still.out"), read(sys.argv[1] + "/pushed.out")
    physics = all(abs(r["ball"][1] - 0.5) < 0.01 and abs(r["crate-b"][1] - 1.375) < 0.01 for r in (still, pushed))
    moved = abs(still["ball"][0]) < 0.01 and pushed["ball"][0] > 1.5 and pushed["crate-a"][0] > 3.05
    retained = all(c["device-bytes-at-open"] == c["device-bytes-at-end"] > 0
                   and c["move-bytes"] == 64 * c["placements"] + 42 * (c["commits"] - 1) + 10
                   and c["commits"] / 2 <= c["presented"] <= c["commits"] == c["shown"] for c in (sc, pc))
    print(int(physics), int(moved), int(retained))
except Exception as e:
    print("0 0 0", e)
PY
)
set -- $verdict
check "bodies come to rest where they should on the guest" 1 "${1:-0}"
check "held input moves the ball and no input does not" 1 "${2:-0}"
check "moves send placements alone and the last commit is drawn" 1 "${3:-0}"
# The walker stood until the ball came, and 50 steps later its hips are
# lower by far than the 1.05 m they stood at and no bone is longer.
fell=$(python3 - "$evidence/felled.out" <<'PY'
import math, sys
try:
    lines = [line.split() for line in open(sys.argv[1])]
    at = {w[1]: [float(x) for x in w[2:5]] for w in lines if w and w[0] == "at"}
    step = [int(w[1]) for w in lines if w and w[0] == "fallen"]
    bones = [("hip", "knee", 0.42), ("knee", "ankle", 0.42), ("arm", "elbow", 0.28)]
    whole = all(abs(math.dist(at[f"walker-{a}.{side}"], at[f"walker-{b}.{side}"]) - long) < 1e-3
                for a, b, long in bones for side in "lr")
    print(int(len(step) == 1 and 196 < step[0] < 300), int(at["walker-hips"][1] < 0.9), int(whole))
except Exception as e:
    print("0 0 0", e)
PY
)
check "the walker stands on the ramp until the ball fells it, whole" "0 1 1 1" "$(cat "$evidence/felled.rc" 2>/dev/null || echo none) $fell"
vssh 'uname -srm; freebsd-version' >"$evidence/guest.txt" 2>&1 || true

# With LUDUS_GUEST_JAILS=1, go on to the jail gate: the same programs as
# signed bundles, each in its own jail, started by a supervisor.
if [ "${LUDUS_GUEST_JAILS:-0}" = 1 ]; then
    (cd "$root/ludus-gate" && RUSTFLAGS="$cross" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target") \
        >"$evidence/build-ludus-gate.log" 2>&1 || gate_abort "ludus-gate did not cross-build"
    mkdir "$stage/jail" "$stage/jail/bin"
    # The system call classes of the GPU executors, for a guest whose
    # image is older than they are.
    awk '/^\[sysfil\.profiles\.(gpu-executor|gpu-client|gpu-device-executor)\]/ { on = 1; print "" } on && /^$/ { on = 0 } on' \
        "$root/etc/jaild.policy.toml" >"$stage/jail/gpu-executor.profile"
    [ "$(grep -c '^\[sysfil' "$stage/jail/gpu-executor.profile")" = 3 ]
    test -s "$stage/jail/gpu-executor.profile"
    # With the GPU in the guest, the tree's launch broker too: the image's
    # may be older than a worker rule's descriptors.
    if [ "${LUDUS_GUEST_DRIVER:-}" = igpu ]; then
        (cd "$root/portcullis/portcullisd" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin portcullisd) \
            >"$evidence/build-portcullisd.log" 2>&1 || gate_abort "portcullisd did not cross-build"
        cp "$root/portcullis/target/$target/release/portcullisd" "$stage/jail/bin/"
        # What a minted client is held to: the driver's two probes, and a
        # tool that mints for them as the broker does.
        (cd "$root/aqueduct-gpu-host" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --example gpu_mint_exec) \
            >"$evidence/build-gpu-mint-exec.log" 2>&1 || gate_abort "gpu_mint_exec did not cross-build"
        cp "$root/aqueduct-gpu-host/target/$target/release/examples/gpu_mint_exec" "$stage/jail/bin/gpu-mint-exec"
        probe_cc=${CC:-$(command -v clang-19 || command -v clang || true)}
        [ -n "$probe_cc" ] || gate_abort "no clang to cross-build the driver's probes"
        for probe in si_quota si_privreg; do
            "$probe_cc" --target=x86_64-unknown-freebsd16.0 --sysroot="$S" -fuse-ld=lld -static -O2 -Wall \
                -I"$root/atrium-gpu-amd" -o "$stage/jail/bin/$(printf %s "$probe" | tr _ -)" \
                "$root/atrium-gpu-amd/tests/$probe.c" >"$evidence/build-$probe.log" 2>&1 ||
                gate_abort "$probe did not cross-build"
        done
    fi
    show=${LUDUS_GUEST_SHOW:-0}
    if [ "$show" = 1 ]; then
        (cd "$root/frescod" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin frescod --bin fresco-renderer) \
            >"$evidence/build-frescod.log" 2>&1 || gate_abort "frescod did not cross-build"
        cp "$root/frescod/target/$target/release/frescod" "$root/frescod/target/$target/release/fresco-renderer" "$stage/jail/bin/"
    fi
    # With LUDUS_GUEST_LAUNCH=1 as well, limend for the gate's last stage:
    # a game launched the ordinary way that asks the system for its scene.
    launch=0
    [ "$show" = 1 ] && [ "${LUDUS_GUEST_LAUNCH:-0}" = 1 ] && launch=1
    if [ "$launch" = 1 ]; then
        (cd "$root/limen" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin limend) \
            >"$evidence/build-limend.log" 2>&1 || gate_abort "limend did not cross-build"
        cp "$root/limen/target/$target/release/limend" "$stage/jail/bin/"
    fi
    # And, where the packaged Vulkan draws, a project fresh from the SDK's
    # game template for the gate to Run from a workspace: made, built, its
    # level cooked and bundled by cargo-atrium, with the tree's portcullisd,
    # which carries a project's assets, and that program's own tests.
    newgame=0
    [ "$launch" = 1 ] && [ -z "${LUDUS_GUEST_DRIVER:-}" ] && newgame=1
    if [ "$newgame" = 1 ]; then
        # The project is outside the tree, and so is told its toolchain.
        toolchain=$(cd "$root" && rustup show active-toolchain | awk '{ print $1 }')
        (cd "$root/sdk" && nice -n 19 cargo build --locked -j "$jobs" -p cargo-atrium &&
            cd "$stage" && "$root/sdk/target/debug/cargo-atrium" atrium new new-game --template game --sdk-path "$root" &&
            cd new-game && sed -i.bak 's/\.\.Settings::default()/size: (480, 270), ..Settings::default()/' src/main.rs && ! cmp -s src/main.rs src/main.rs.bak &&
            LUDUS_COOK="$root/ludus-cook/target/release/ludus-cook" CARGO_BUILD_JOBS="$jobs" RUSTUP_TOOLCHAIN="$toolchain" RUSTFLAGS= nice -n 19 \
                "$root/sdk/target/debug/cargo-atrium" atrium bundle --arch "${target%%-*}" --sysroot "$S" --out "$stage/new-game-bundle") \
            >"$evidence/build-new-game.log" 2>&1 || { tail -20 "$evidence/build-new-game.log"; gate_abort "the new game project did not build"; }
        # The tree's own whole game, the same way, from a copy: what it is
        # built with is named in full, and its window is as small.
        mkdir -p "$stage/lamplighter"
        cp -R "$root/lamplighter/Cargo.toml" "$root/lamplighter/Cargo.lock" "$root/lamplighter/atrium.toml" "$root/lamplighter/level.toml" \
            "$root/lamplighter/levels" "$root/lamplighter/art" "$root/lamplighter/src" "$stage/lamplighter/"
        (cd "$stage/lamplighter" && sed -i.bak "s#path = \"\.\./#path = \"$root/#" Cargo.toml && ! cmp -s Cargo.toml Cargo.toml.bak &&
            sed -i.bak 's/sound: true,/sound: true, size: (480, 270),/' src/main.rs && ! cmp -s src/main.rs src/main.rs.bak &&
            LUDUS_COOK="$root/ludus-cook/target/release/ludus-cook" CARGO_BUILD_JOBS="$jobs" RUSTUP_TOOLCHAIN="$toolchain" RUSTFLAGS= nice -n 19 \
                "$root/sdk/target/debug/cargo-atrium" atrium bundle --arch "${target%%-*}" --sysroot "$S" --out "$stage/lamplighter-bundle") \
            >"$evidence/build-lamplighter.log" 2>&1 || { tail -20 "$evidence/build-lamplighter.log"; gate_abort "Lamplighter did not build"; }
        mkdir -p "$stage/jail/lamplighter/bin"
        cp "$stage/lamplighter/atrium.toml" "$stage/lamplighter/level.toml" "$stage/jail/lamplighter/"
        cp -R "$stage/lamplighter/assets" "$stage/lamplighter/levels" "$stage/jail/lamplighter/"
        # The first level again, with the whole of it before the gate: a key
        # held down comes home, and the next one is from the game's bundle.
        mkdir "$stage/jail/lamplighter-near"
        python3 "$root/scripts/ludus-near-the-gate.py" "$stage/lamplighter/level.toml" "$stage/lamplighter/near.toml" &&
            "$root/ludus-cook/target/release/ludus-cook" "$stage/lamplighter/near.toml" "$stage/jail/lamplighter-near/level" \
                >>"$evidence/build-lamplighter.log" 2>&1 || gate_abort "Lamplighter's level before the gate did not cook"
        cp -R "$stage/lamplighter/assets/level/more" "$stage/jail/lamplighter-near/level/"
        cp "$stage/lamplighter-bundle/bin/lamplighter" "$stage/jail/lamplighter/bin/"
        # And as Run builds it, for a game Artifex follows: a dev build,
        # with what is slow in one made fast, for a guest whose processor
        # is emulated.
        (cd "$stage/new-game" && CARGO_BUILD_JOBS="$jobs" RUSTUP_TOOLCHAIN="$toolchain" RUSTFLAGS= CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_OPT_LEVEL=1 nice -n 19 \
            "$root/sdk/target/debug/cargo-atrium" atrium cross "${target%%-*}" --sysroot "$S") \
            >>"$evidence/build-new-game.log" 2>&1 || { tail -20 "$evidence/build-new-game.log"; gate_abort "the new game project's dev build failed"; }
        mkdir -p "$stage/jail/new-game/bin" "$stage/jail/new-game/dev"
        cp "$stage/new-game/target/$target/debug/new-game" "$stage/jail/new-game/dev/"
        cp "$stage/new-game/atrium.toml" "$stage/new-game/level.toml" "$stage/jail/new-game/"
        cp -R "$stage/new-game/assets" "$stage/jail/new-game/"
        cp "$stage/new-game-bundle/bin/new-game" "$stage/jail/new-game/bin/"
        (cd "$root/portcullis/portcullisd" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin portcullisd &&
            RUSTFLAGS="$cross" nice -n 19 cargo test --release -j "$jobs" --target "$target" --bin portcullisd --no-run --message-format=json \
                >"$evidence/build-portcullisd-tests.json") \
            >"$evidence/build-portcullisd.log" 2>&1 || { tail -20 "$evidence/build-portcullisd.log"; gate_abort "portcullisd did not cross-build"; }
        cp "$root/portcullis/target/$target/release/portcullisd" "$stage/jail/bin/"
        built=$(sed -n -E 's/.*"name":"portcullisd".*"executable":"([^"]+)".*/\1/p' "$evidence/build-portcullisd-tests.json" | tail -1)
        [ -n "$built" ] && [ -x "$built" ] || gate_abort "portcullisd's tests were not built"
        cp "$built" "$stage/jail/bin/portcullisd-tests"
        # frescod's tests of what a person saw when they pressed: it runs on
        # FreeBSD alone.
        (cd "$root/frescod" && RUSTFLAGS="$cross" nice -n 19 cargo test --release -j "$jobs" --target "$target" --bin frescod --no-run --message-format=json \
            >"$evidence/build-frescod-tests.json") \
            >"$evidence/build-frescod-tests.log" 2>&1 || { tail -20 "$evidence/build-frescod-tests.log"; gate_abort "frescod's tests did not cross-build"; }
        built=$(sed -n -E 's/.*"name":"frescod".*"executable":"([^"]+)".*/\1/p' "$evidence/build-frescod-tests.json" | tail -1)
        [ -n "$built" ] && [ -x "$built" ] || gate_abort "frescod's tests were not built"
        cp "$built" "$stage/jail/bin/frescod-tests"
        # Artifex, for that project's level in its Level view, and what the
        # workspace cooks it with.
        # Its grammars are C, built by a clang that knows the guest.
        guest_cc=${CC:-$(command -v clang-19 || command -v clang || true)}
        [ -n "$guest_cc" ] || gate_abort "no clang to cross-build Artifex's grammars"
        under=$(printf %s "$target" | tr - _)
        for build in "artifex artifex artifex" "sdk cargo-atrium cargo-atrium" "ludus-cook ludus-cook ludus-cook"; do
            set -- $build
            (cd "$root/$1" && env "CC_$under=$guest_cc" "CFLAGS_$under=--target=$target --sysroot=$S" RUSTFLAGS="$cross" \
                nice -n 19 cargo build --locked --release -j "$jobs" --target "$target" -p "$2" --bin "$3") \
                >"$evidence/build-guest-$3.log" 2>&1 || { tail -20 "$evidence/build-guest-$3.log"; gate_abort "$3 did not cross-build"; }
            cp "$root/$1/target/$target/release/$3" "$stage/jail/bin/"
        done
        cp "$root/artifex/app/atrium.toml" "$stage/jail/artifex.toml"
        cp -R "$stage/new-game/art" "$stage/jail/new-game/"
    fi
    # With LUDUS_GUEST_SOUND=1 too (the guest booted with a sound device,
    # `--hda none`), the audio service for the launched game.
    sound=0
    [ "$launch" = 1 ] && [ "${LUDUS_GUEST_SOUND:-0}" = 1 ] && sound=1
    if [ "$sound" = 1 ]; then
        (cd "$root/lyra" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin lyrad) \
            >"$evidence/build-lyrad.log" 2>&1 || gate_abort "lyrad did not cross-build"
        (cd "$root/choragus" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin choragusd) \
            >"$evidence/build-choragusd.log" 2>&1 || gate_abort "choragusd did not cross-build"
        cp "$root/lyra/target/$target/release/lyrad" "$root/choragus/target/$target/release/choragusd" "$stage/jail/bin/"
    fi
    # With LUDUS_GUEST_DRIVER=atrium, the workers draw with Atrium's own
    # Vulkan driver: its library for the worker's bundle, its host program
    # (broker and executor) and the shader compiler. The executor is the
    # driver's CPU backend, so frames are slow and the gate is given longer.
    own=0
    # Longer on a guest whose processor is emulated (LUDUS_GATE_SECONDS).
    gate_seconds=${LUDUS_GATE_SECONDS:-$((700 + 600 * newgame))}
    if [ "${LUDUS_GUEST_DRIVER:-}" = atrium ] || [ "${LUDUS_GUEST_DRIVER:-}" = igpu ]; then
        own=1
        gate_seconds=2400
        for crate in aqueduct-gpu-host atrium-spv-compile; do
            (cd "$root/$crate" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target") \
                >"$evidence/build-$crate.log" 2>&1 || gate_abort "$crate did not cross-build"
        done
        # The driver is a library the Vulkan loader opens: it is linked
        # without a program's start-up object and interpreter, or the
        # loader cannot open it and reports no driver at all.
        shared="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
        (cd "$root/atrium-vk-icd" && RUSTFLAGS="$shared" nice -n 19 cargo build --release -j "$jobs" --target "$target" --lib) \
            >"$evidence/build-atrium-vk-icd.log" 2>&1 || gate_abort "atrium-vk-icd did not cross-build"
        icd="$root/atrium-vk-icd/target/$target/release/libatrium_vk_icd.so"
        readelf -lW --dyn-syms "$icd" >"$evidence/icd-elf.txt" 2>&1 || gate_abort "the driver library cannot be read"
        if grep -q -E 'INTERP|UND (main|__libc_start1)(@|$)' "$evidence/icd-elf.txt" ||
            ! grep -q -E ' vk_icdNegotiateLoaderICDInterfaceVersion$' "$evidence/icd-elf.txt"; then
            gate_abort "the driver library was linked as a program, or lacks the loader's entry (see icd-elf.txt)"
        fi
        # The broker is run as the system runs it: its service file, by
        # the service supervisor, in a jail whose devfs ruleset and whose
        # clients' doors need the tree's jaild, its policy and its rules,
        # and the tree's launch broker.
        for build in "portcullis/jaild atrium-jaild" "portcullis/portcullisd portcullisd" "portcullis/portcullisd atrium-portcullisd-bootstrap"; do
            set -- $build
            (cd "$root/$1" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin "$2") \
                >"$evidence/build-$2.log" 2>&1 || { tail -20 "$evidence/build-$2.log"; gate_abort "$2 did not cross-build"; }
            cp "$root/portcullis/target/$target/release/$2" "$stage/jail/bin/"
        done
        (cd "$root/aqueduct-gpu-host" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --example gpu_doors_probe) \
            >"$evidence/build-gpu-doors-probe.log" 2>&1 || gate_abort "gpu_doors_probe did not cross-build"
        cp "$root/aqueduct-gpu-host/target/$target/release/examples/gpu_doors_probe" "$stage/jail/bin/gpu-doors-probe"
        cp "$root/etc/jaild.policy.toml" "$root/etc/atrium.devfs.rules" "$root/scripts/jaild-policy-merge.sh" \
            "$root/aqueduct-gpu-host/etc/services.d/45-atrium-aqueduct-gpu.toml" "$stage/jail/"
        mkdir "$stage/jail/lib"
        cp "$root/atrium-vk-icd/target/$target/release/libatrium_vk_icd.so" "$stage/jail/lib/"
        cp "$root/aqueduct-gpu-host/target/$target/release/aqueduct-gpu-host" \
            "$root/atrium-spv-compile/target/$target/release/atrium-spv-compile" "$stage/jail/bin/"
    fi
    # With LUDUS_GUEST_GAMEMODE=1 too, the window manager, its control
    # tool and the Game Mode daemon, for a play full screen.
    mode=0
    [ "$launch" = 1 ] && [ "${LUDUS_GUEST_GAMEMODE:-0}" = 1 ] && mode=1
    if [ "$mode" = 1 ]; then
        for build in "forum-wm forum-wm" "forum-ctl forum-ctl" "moderamen moderamend"; do
            set -- $build
            (cd "$root/$1" && RUSTFLAGS="$cross" nice -n 19 cargo build --release -j "$jobs" --target "$target" --bin "$2") \
                >"$evidence/build-$2.log" 2>&1 || { tail -20 "$evidence/build-$2.log"; gate_abort "$2 did not cross-build"; }
            cp "$root/$1/target/$target/release/$2" "$stage/jail/bin/"
        done
        cp "$root/moderamen/etc/services.d/60-atrium-moderamend.toml" "$stage/jail/"
    fi
    cp "$root/ludus-gate/target/$target/release/ludus-gate-host" "$stage/kit/ludus-worker" "$stage/jail/bin/"
    cp "$stage/kit/ludus-yard" "$stage/jail/bin/ludus-yard"
    cp -R "$stage/kit/shaders" "$stage/kit/bundle" "$stage/kit/bundle-figure" "$stage/jail/"
    # The renderer's device tests as programs of the kit (LUDUS_FIXTURES=1,
    # iGPU stage), and how many tests each file has, for the gate to
    # expect.
    if [ "${LUDUS_FIXTURES:-0}" = 1 ]; then
        # Time for them on top of the gate's own: a file's tests are
        # stopped after 1500 s, and three of the four take seconds.
        gate_seconds=$((gate_seconds + 1800))
        [ "${LUDUS_GUEST_DRIVER:-}" = igpu ] || gate_abort "LUDUS_FIXTURES needs LUDUS_GUEST_DRIVER=igpu"
        (cd "$root/ludus-render" && RUSTFLAGS="$cross" nice -n 19 cargo test --locked --release -j "$jobs" --target "$target" --no-run \
            --test reference --test blend --test rows --test skin --message-format=json) \
            >"$evidence/build-fixtures.json" 2>"$evidence/build-fixtures.log" ||
            { tail -20 "$evidence/build-fixtures.log"; gate_abort "the renderer's tests did not cross-build"; }
        : >"$stage/jail/fixtures.txt"
        for name in reference blend rows skin; do
            built=$(sed -n -E "s/.*\"name\":\"$name\".*\"executable\":\"([^\"]+)\".*/\1/p" "$evidence/build-fixtures.json" | tail -1)
            [ -n "$built" ] && [ -x "$built" ] || gate_abort "no test program was built for $name"
            cp "$built" "$stage/jail/bin/ludus-fixture-$name"
            echo "$name $(grep -c '^#\[test\]' "$root/ludus-render/tests/$name.rs")" >>"$stage/jail/fixtures.txt"
        done
        # Or only some of the reference tests, several times
        # (LUDUS_ONLY_TESTS=name,name with LUDUS_ONLY_RUNS and
        # LUDUS_ONLY_EXPECT=pass|fail): one arm of a comparison.
        rm -f "$stage/jail/only.txt" "$stage/jail/bin/ludus-fixture-only"
        if [ -n "${LUDUS_ONLY_TESTS:-}" ]; then
            case ${LUDUS_ONLY_RUNS:-} in [1-9] | 10) ;; *) gate_abort "LUDUS_ONLY_TESTS needs LUDUS_ONLY_RUNS, 1 to 10" ;; esac
            case ${LUDUS_ONLY_EXPECT:-} in pass | fail) ;; *) gate_abort "LUDUS_ONLY_TESTS needs LUDUS_ONLY_EXPECT=pass or fail" ;; esac
            printf 'fixture-reference\n%s\n' "$LUDUS_ONLY_RUNS" >"$stage/jail/only.txt"
            only_tests=0
            for t in $(echo "$LUDUS_ONLY_TESTS" | tr ',' ' '); do
                case "$t" in *[!a-z0-9_]*) gate_abort "LUDUS_ONLY_TESTS names '$t'" ;; esac
                grep -q -x "fn $t() {" "$root/ludus-render/tests/reference.rs" || gate_abort "the reference tests have no $t"
                echo "$t" >>"$stage/jail/only.txt"
                only_tests=$((only_tests + 1))
            done
            [ "$only_tests" -ge 1 ] || gate_abort "LUDUS_ONLY_TESTS names no test"
            (cd "$root/ludus-render" && RUSTFLAGS="$cross" nice -n 19 cargo build --locked --release -j "$jobs" --target "$target" --example fixture_only) \
                >"$evidence/build-fixture-only.log" 2>&1 ||
                { tail -20 "$evidence/build-fixture-only.log"; gate_abort "the runner of some tests did not cross-build"; }
            cp "$root/ludus-render/target/$target/release/examples/fixture_only" "$stage/jail/bin/ludus-fixture-only"
            echo "reference $only_tests" >"$stage/jail/fixtures.txt"
            cat "$stage/jail/only.txt"
        fi
        cat "$stage/jail/fixtures.txt"
    fi
    cp "$root/scripts/lib/gate.sh" "$root/scripts/ludus-jail-gate.sh" "$stage/jail/"
    tar -C "$stage" -cf "$stage/jail.tar" jail
    want=$(sha256sum "$stage/jail.tar" | awk '{ print $1 }')
    vssh 'cat >/root/ludus-guest/jail.tar' <"$stage/jail.tar"
    got=$(vssh 'sha256 -q /root/ludus-guest/jail.tar && cd /root/ludus-guest && tar -xf jail.tar' | head -1)
    [ "$want" = "$got" ] || gate_abort "the jail kit did not arrive whole"
    # With LUDUS_GUEST_DRIVER=igpu the guest was given a GPU (vfio) and is
    # rebooted once into Atrium's kernel, where Atrium's own kernel driver
    # takes it. The kernel, its modules, the driver module and the GPU's
    # firmware are named by the caller (defaults: where girivs-ubuntu
    # keeps them, docs/igpu-runs/igpu-20261225T055200Z/RECIPE.md).
    igpu=0
    if [ "${LUDUS_GUEST_DRIVER:-}" = igpu ] && [ "$launch" = 1 ]; then
        kernel=${LUDUS_IGPU_KERNEL:-$HOME/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM-NODEBUG/kernel}
        modules=${LUDUS_IGPU_MODULES:-$(dirname "$kernel")/modules}
        kmod=${LUDUS_IGPU_KMOD:-$HOME/atrium/atrium-gpu-amd/out/amd64-ATRIUM-NODEBUG/atrium_gpu_amd_rdna2.ko}
        firmware=${LUDUS_IGPU_FIRMWARE:-$HOME/atrium-vm-amd64/igpu-tools/fw}
        [ -f "$kernel" ] && [ -f "$kmod" ] && [ -d "$firmware" ] ||
            gate_abort "LUDUS_IGPU_KERNEL, LUDUS_IGPU_KMOD and LUDUS_IGPU_FIRMWARE must name the kernel, the driver module and the firmware"
        mkdir "$stage/igpu" "$stage/igpu/kernel" "$stage/igpu/fw"
        cp "$kernel" "$stage/igpu/kernel/"
        # Every module built with that kernel: the jail stack mounts with
        # some of them (nullfs is not in this kernel).
        # The kernel's own modules, but no GPU driver from that build
        # tree: it holds whatever was last built there, finished or not.
        # The one driver module is the file named, copied last, and the
        # guest says which bytes it got.
        [ ! -d "$modules" ] || find "$modules" -name '*.ko' ! -name 'atrium_gpu_*' -exec cp {} "$stage/igpu/kernel/" \;
        cp "$kmod" "$stage/igpu/kernel/atrium_gpu_amd_rdna2.ko"
        kmod_md5=$(md5sum "$kmod" | awk '{ print $1 }')
        [ -z "${LUDUS_IGPU_KMOD_MD5:-}" ] || [ "$kmod_md5" = "$LUDUS_IGPU_KMOD_MD5" ] ||
            gate_abort "the driver module is $kmod_md5, not the $LUDUS_IGPU_KMOD_MD5 asked for"
        cp "$firmware"/*.bin "$stage/igpu/fw/"
        ls "$stage/igpu/kernel" | wc -l >"$evidence/igpu-kernel-files.txt"
        tar -C "$stage/igpu" -cf - kernel fw | vssh 'mkdir -p /boot/kernel.atrium /boot/firmware/amdgpu /root/igpu &&
            tar -C /root/igpu -xf - && cp /root/igpu/kernel/* /boot/kernel.atrium/ && cp /root/igpu/fw/* /boot/firmware/amdgpu/ &&
            chmod 555 /boot/kernel.atrium/* && rm -rf /root/igpu && echo staged &&
            md5 -q /boot/kernel.atrium/atrium_gpu_amd_rdna2.ko' >"$evidence/igpu-stage.txt" 2>&1 ||
            gate_abort "the kernel did not reach the guest (see $evidence/igpu-stage.txt)"
        grep -qx "$kmod_md5" "$evidence/igpu-stage.txt" ||
            gate_abort "the driver module in the guest is not the one named ($kmod_md5; see $evidence/igpu-stage.txt)"
        echo "driver module $kmod $kmod_md5" >>"$evidence/igpu-stage.txt"
        # Optionally an older driver module too, one that does not charge
        # resets or keep per-jail accounts: loaded after the gate, to see
        # the broker's mint refuse it.
        old_kmod=${LUDUS_IGPU_OLD_KMOD:-}
        if [ -n "$old_kmod" ]; then
            [ -f "$old_kmod" ] || gate_abort "LUDUS_IGPU_OLD_KMOD names no file"
            old_md5=$(md5sum "$old_kmod" | awk '{ print $1 }')
            [ -z "${LUDUS_IGPU_OLD_KMOD_MD5:-}" ] || [ "$old_md5" = "$LUDUS_IGPU_OLD_KMOD_MD5" ] ||
                gate_abort "the older driver module is $old_md5, not the $LUDUS_IGPU_OLD_KMOD_MD5 asked for"
            [ "$old_md5" != "$kmod_md5" ] || gate_abort "the older driver module is the same file as the driver under test"
            vssh 'mkdir -p /root/igpu-old && cat >/root/igpu-old/atrium_gpu_amd_rdna2.ko && md5 -q /root/igpu-old/atrium_gpu_amd_rdna2.ko' \
                <"$old_kmod" >"$evidence/igpu-old-stage.txt" 2>&1 || gate_abort "the older driver module did not reach the guest"
            grep -qx "$old_md5" "$evidence/igpu-old-stage.txt" || gate_abort "the older driver module in the guest is not the one named"
        fi
        vssh 'pciconf -lv | grep -B1 -A3 -i "display\|vga"' >"$evidence/igpu-pci.txt" 2>&1 || true
        # An image older than the CPU executor's system call class gets it
        # from the tree; jaild reads it when the guest comes back.
        vssh 'grep -q "^\[sysfil\.profiles\.gpu-" /etc/atrium/jaild.policy.toml || cat >>/etc/atrium/jaild.policy.toml' \
            <"$stage/jail/gpu-executor.profile" || gate_abort "the guest's jaild policy could not be given the GPU executors' classes"
        vssh 'nextboot -k kernel.atrium >/dev/null && (sleep 1; reboot) >/dev/null 2>&1 &' >/dev/null 2>&1 || true
        sleep 20
        tries=0
        until VSSH_CONNECT_TIMEOUT=5 vssh 'uname -v' 2>/dev/null | grep -q ATRIUM; do
            tries=$((tries + 1))
            [ "$tries" -lt 40 ] || gate_abort "the guest did not come back on Atrium's kernel"
            sleep 3
        done
        # LUDUS_IGPU_GFXOFF=0 or 1 sets the driver's power saving; without it
        # the driver's own default holds.
        case "${LUDUS_IGPU_GFXOFF:-}" in ''|0|1) ;; *) gate_abort "LUDUS_IGPU_GFXOFF is 0 or 1" ;; esac
        [ -z "${LUDUS_IGPU_GFXOFF:-}" ] || vssh "kenv hw.atrium_rdna2.gfxoff=$LUDUS_IGPU_GFXOFF" ||
            gate_abort "the guest did not take the gfxoff setting"
        vssh 'uname -v; sysctl kern.sched.name; kenv hw.atrium_rdna2.psp=4; kenv hw.atrium_rdna2.gmc=1; kenv hw.atrium_rdna2.gfx=1; kenv hw.atrium_rdna2.client=1
            kldload /boot/kernel.atrium/atrium_gpu_amd_rdna2.ko; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
            sleep 2; ls -l /dev/atrium-gpu0; kldstat; dmesg | tail -40' >"$evidence/igpu-attach.txt" 2>&1 || true
        vssh 'test -c /dev/atrium-gpu0' || { tail -30 "$evidence/igpu-attach.txt"; gate_abort "Atrium's driver did not take the GPU"; }
        # The services of the jail stack come back with the boot.
        tries=0
        until vssh 'service atrium-jaild status >/dev/null 2>&1 && service atrium-portcullisd-daemon status >/dev/null 2>&1'; do
            tries=$((tries + 1))
            [ "$tries" -lt 20 ] || break
            sleep 3
        done
        igpu=1
    fi
    vssh "cd /root/ludus-guest/jail && LUDUS_GATE_DISPOSABLE=1 LUDUS_GATE_READBACK_COMPARE=${LUDUS_READBACK_COMPARE:-0} LUDUS_GATE_BIG_PLAY=${LUDUS_BIG_PLAY:-} LUDUS_GATE_BIG_CRATES=${LUDUS_BIG_CRATES:-} LUDUS_GATE_BIG_FIGURE=${LUDUS_BIG_FIGURE:-0} LUDUS_GATE_BIG_LIT=${LUDUS_BIG_LIT:-0} LUDUS_GATE_FIXTURES=${LUDUS_FIXTURES:-0} LUDUS_GATE_FIXTURE_SECONDS=${LUDUS_FIXTURE_SECONDS:-} LUDUS_GATE_ONLY_RUNS=${LUDUS_ONLY_TESTS:+${LUDUS_ONLY_RUNS:-0}} LUDUS_GATE_ONLY_EXPECT=${LUDUS_ONLY_EXPECT:-} LUDUS_GATE_NO_KILL_EXPORT=${LUDUS_NO_KILL_EXPORT:-0} LUDUS_GATE_SCENE_PROBE=${LUDUS_SCENE_PROBE:-0} LUDUS_GATE_DIRECT_MAP=${LUDUS_DIRECT_MAP:-0} LUDUS_GATE_SHADOW_SIDE=${LUDUS_SHADOW_SIDE:-} LUDUS_GATE_IGPU_BROKER=${LUDUS_IGPU_BROKER:-own} LUDUS_GATE_SHOW=$show LUDUS_GATE_LAUNCH=$launch LUDUS_GATE_SOUND=$sound LUDUS_GATE_GAMEMODE=$mode LUDUS_GATE_DRIVER=${LUDUS_GUEST_DRIVER:-} LUDUS_GATE_DRAW_CPU=${LUDUS_GUEST_DRAW_CPU:-} LUDUS_GATE_EXECUTOR_CPU=${LUDUS_GUEST_EXECUTOR_CPU:-} timeout $gate_seconds sh ludus-jail-gate.sh /root/ludus-guest/jail" >"$evidence/jail-gate.log" 2>&1 || true
    cat "$evidence/jail-gate.log"
    # What power saving did, read while the driver still has the GPU.
    [ "$igpu" = 0 ] || vssh 'kenv -q hw.atrium_rdna2.gfxoff; sysctl dev.atrium_gpu_amd_rdna2.0' >"$evidence/igpu-sysctl.txt" 2>&1 || true
    [ "$igpu" = 0 ] || vssh 'devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; kldunload atrium_gpu_amd_rdna2; dmesg' \
        >"$evidence/igpu-detach.txt" 2>&1 || true
    old_driver=0
    if [ "$igpu" = 1 ] && [ -n "${old_kmod:-}" ]; then
        # The driver under test is unloaded; the older one takes the GPU
        # and is asked for a client the way the broker asks.
        VSSH_CONNECT_TIMEOUT=30 vssh 'kldstat -q -n atrium_gpu_amd_rdna2 && echo STILL-LOADED
            kldload /root/igpu-old/atrium_gpu_amd_rdna2.ko; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
            sleep 2; ls /dev/atrium-gpu0ctl
            cd /root/ludus-guest/jail && rc=0; timeout 60 bin/gpu-mint-exec 5:2000 /usr/bin/true || rc=$?; echo "mint-rc $rc"
            devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; kldunload atrium_gpu_amd_rdna2; dmesg | tail -30' \
            >"$evidence/igpu-old-driver.txt" 2>&1 || true
        old_driver=1
    fi
    vssh 'cat /root/ludus-guest/jail/inventory.txt' >"$evidence/jail-inventory.txt" 2>/dev/null || true
    where=$(sed -n 's/^LUDUS_JAIL_EVIDENCE=//p' "$evidence/jail-gate.log" | head -1)
    case "$where" in
        /root/ludus-jail-gate.*) vssh "tar -C '$where' -cf - ." >"$evidence/jail-evidence.tar" 2>/dev/null || true ;;
    esac
    # The pile of crates is one more counted check, when the big play has one.
    crates=0
    [ -n "${LUDUS_BIG_PLAY:-}" ] && [ -n "${LUDUS_BIG_CRATES:-}" ] && crates=1
    # And the waver's, the fountain's and the toon ball's, when the big
    # play has them.
    [ -n "${LUDUS_BIG_PLAY:-}" ] && [ "${LUDUS_BIG_FIGURE:-0}" = 1 ] && crates=$((crates + 3 + ${LUDUS_BIG_LIT:-0}))
    # And one for each file of the renderer's tests run in the guest.
    # Or, when only some tests run, one for them and one for the
    # executor's word.
    if [ "${LUDUS_FIXTURES:-0}" = 1 ] && [ -n "${LUDUS_ONLY_TESTS:-}" ]; then
        crates=$((crates + 2))
    elif [ "${LUDUS_FIXTURES:-0}" = 1 ]; then
        crates=$((crates + 4))
    fi
    check "the jail gate passed in the guest" "ludus-jails: $((11 + 5 * show + 10 * launch + 39 * newgame + 2 * sound + newgame * sound + 4 * own + own * launch + 20 * igpu + 4 * mode + crates)) ok, 0 failed" "$(tail -1 "$evidence/jail-gate.log")"
    GATE_EXPECT=10
    if [ "$show" = 1 ]; then
        mkdir -p "$evidence/jail-evidence"
        tar -C "$evidence/jail-evidence" -xf "$evidence/jail-evidence.tar" 2>/dev/null || true
        verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" 2>&1 | tee "$evidence/screen-verdict.txt" | tail -1)
        cat "$evidence/screen-verdict.txt"
        check "both scenes are on the screen in their games' windows, and one goes with its game" "screen ok" "$verdict"
        GATE_EXPECT=11
        if [ "$launch" = 1 ]; then
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" launch 2>&1 | tee "$evidence/launch-verdict.txt" | tail -1)
            cat "$evidence/launch-verdict.txt"
            check "the launched game's scene is on the screen in its window" "launch ok" "$verdict"
            GATE_EXPECT=12
        fi
        if [ "$newgame" = 1 ]; then
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" newgame 2>&1 | tee "$evidence/newgame-verdict.txt" | tail -1)
            cat "$evidence/newgame-verdict.txt"
            check "the new project's game is on the screen, and its ball rolls away while the up arrow is held" "newgame ok" "$verdict"
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" lamplighter 2>&1 | tee "$evidence/lamplighter-verdict.txt" | tail -1)
            cat "$evidence/lamplighter-verdict.txt"
            check "Lamplighter is on the screen, and its figure walks on while the up arrow is held" "lamplighter ok" "$verdict"
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" menu 2>&1 | tee "$evidence/menu-verdict.txt" | tail -1)
            cat "$evidence/menu-verdict.txt"
            check "its title page and its pause stand beside the scene, and in the pause nothing moves" "menu ok" "$verdict"
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" levels 2>&1 | tee "$evidence/levels-verdict.txt" | tail -1)
            cat "$evidence/levels-verdict.txt"
            check "home in one level, the next is on the screen, and the figure walks there with the keys still the game's" "levels ok" "$verdict"
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" level 2>&1 | tee "$evidence/level-verdict.txt" | tail -1)
            cat "$evidence/level-verdict.txt"
            check "the level is on the screen in Artifex, and the ball is marked when it is chosen" "level ok" "$verdict"
            verdict=$(python3 "$root/scripts/ludus-screen-verdict.py" "$evidence/jail-evidence/run" live 2>&1 | tee "$evidence/live-verdict.txt" | tail -1)
            cat "$evidence/live-verdict.txt"
            check "Artifex shows its running game's ball where the game has it, and a value changed there is felt in the game" "live ok" "$verdict"
            GATE_EXPECT=$((GATE_EXPECT + 6))
        fi
        if [ "$sound" = 1 ]; then
            verdict=$(python3 "$root/scripts/ludus-sound-verdict.py" "$evidence/jail-evidence/lyra-mix.raw" \
                "$(cat "$evidence/jail-evidence/sound-before-bytes.txt" 2>/dev/null || echo 0)" 2>&1 |
                tee "$evidence/sound-verdict.txt" | tail -1)
            cat "$evidence/sound-verdict.txt"
            check "what reached the sound device is silence before the game and its knock after" "sound ok" "$verdict"
            GATE_EXPECT=$((GATE_EXPECT + 1))
        fi
    fi
    if [ "$igpu" = 1 ]; then
        # The setting took (the driver says so at attach), GFX went off and
        # came back during the run or never went off, every ping before an
        # allow was answered, no wake found RLC power gating on, no register
        # access met GFX down, and the GPU was not given up. Its resets are
        # the two that si-privreg makes on purpose: one on the game's
        # account in its fourth play, one on no account at the end.
        igpu_count() { sed -n "s/^dev\.atrium_gpu_amd_rdna2\.0\.$1: //p" "$evidence/igpu-sysctl.txt"; }
        wakes=$(igpu_count gfxoff_wakes)
        case "$wakes" in ''|*[!0-9]*) woke=unread ;; 0) woke=never ;; *) woke=yes ;; esac
        want="1 yes"
        [ "${LUDUS_IGPU_GFXOFF:-1}" = 1 ] || want="0 never"
        check "power saving did as it was set (said on at attach, GFX woken: $want); no ping lost, gating never on, no access refused, the GPU not given up, two resets" "$want 0 0 0 0 2" \
            "$(grep -c 'gfxoff: on;' "$evidence/igpu-attach.txt" || true) $woke $(igpu_count allow_ping_fails) $(igpu_count pg_found) $(igpu_count gfx_refused) $(igpu_count gpu_dead) $(igpu_count gpu_resets)"
        echo "power saving: wakes $wakes, allows $(igpu_count gfxoff_allows), off for $(igpu_count gfxoff_ms) ms, slowest ping $(igpu_count ping_max_us) us"
        GATE_EXPECT=$((GATE_EXPECT + 1))
    fi
    if [ "$old_driver" = 1 ]; then
        # Refused for the right reason: the node was there to ask, the
        # mint tool said why, and nothing was minted.
        check "a driver that does not isolate its clients gives no minted device" "1 2 1 0 0" \
            "$(grep -c '^/dev/atrium-gpu0ctl$' "$evidence/igpu-old-driver.txt") $(sed -n 's/^mint-rc //p' "$evidence/igpu-old-driver.txt") $(grep -c -E '^gpu_mint_exec: .*(lacks charged resets, per-jail accounts or isolated caches|does not say what it isolates)' "$evidence/igpu-old-driver.txt") $(grep -c '^minted for jail' "$evidence/igpu-old-driver.txt") $(grep -c -E 'STILL-LOADED|ATTACH-FAILED' "$evidence/igpu-old-driver.txt")"
        grep -E '^gpu_mint_exec|mint-rc' "$evidence/igpu-old-driver.txt" || true
        GATE_EXPECT=$((GATE_EXPECT + 1))
    fi
fi
gate_end
