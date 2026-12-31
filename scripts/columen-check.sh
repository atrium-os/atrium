#!/bin/sh
# Check the Columen workspace (the microkernel research track): format,
# lints as errors, unit and random tests, and optionally the Kani proofs.
#
# Usage: sh scripts/columen-check.sh [--long] [--kani] [--verus]
#   --long   run the random tests for many more steps
#   --kani   also run the bounded proofs (needs cargo-kani)
#   --verus  also run the Verus proofs (needs Verus: scripts/columen-verus-setup.sh;
#            set VERUS to the binary if it is not in ~/verus-lang/verus)
#
# Not part of the regular Atrium build or gates. Runs Cargo from a clean
# directory with --manifest-path so the tree's cross-compile settings
# (.cargo/config.toml: build-std, shared build-dir) do not apply.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

LONG=0
KANI=0
VERUS_ON=0
for arg in "$@"; do
    case "$arg" in
        --long) LONG=1 ;;
        --kani) KANI=1 ;;
        --verus) VERUS_ON=1 ;;
        *) echo "usage: sh scripts/columen-check.sh [--long] [--kani] [--verus]" >&2; exit 2 ;;
    esac
done

MANIFEST="$ROOT/columen/Cargo.toml"
[ -f "$MANIFEST" ] || gate_abort "no columen workspace at $MANIFEST"
# What runs above the kernel is a workspace of its own, held to the
# same checks here and to its own smoke run (scripts/columen-cells-smoke.sh).
CELLS="$ROOT/columen/cells/Cargo.toml"
[ -f "$CELLS" ] || gate_abort "no cells workspace at $CELLS"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/columen-check.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM
export CARGO_TARGET_DIR="${COLUMEN_TARGET_DIR:-${TMPDIR:-/tmp}/columen-target}"
# LLVM since 17 can place a function's prologue after code that keeps a
# value in r11, and the stack probe of a frame over 8 pages then overwrites
# it (rust-lang/rust#165204, open). The model's states are that large.
# Keep the prologue at the entry until the fix is in the pinned compiler.
export RUSTFLAGS="${RUSTFLAGS:-} -C llvm-args=-enable-shrink-wrap=false"
# The harnesses that compare the kernel code with the model are built
# without optimisation here, and their frames (not the kernel's: those
# are checked where the image is built) grow with every call they
# learn: the 2 MiB a test thread has by default ran out with budgets.
# 8 MiB is what a main thread has.
export RUST_MIN_STACK="${RUST_MIN_STACK:-8388608}"
cd "$WORK"
# Outside the tree its toolchain file does not apply, and each machine
# would check with whatever its default is, another compiler than the
# one that builds the image (review finding C-K-1). Verus and Kani
# bring compilers of their own and are run without this.
. "$ROOT/scripts/lib/columen-toolchain.sh"
columen_toolchain || gate_abort "the pinned toolchain cannot be used"
# The builds here and the kernel's (scripts/columen-image.sh) turn
# shrink-wrapping off for a fault of the compiler (T-1 above). Whether a
# compiler still has the fault is found by running the reproducer
# (columen/TRUSTED.md, "Build flags"), and the pin it was last run on
# is written down: a moved pin stops here until it has been run again.
[ "$(cat "$ROOT/columen/t1-checked-pin" 2>/dev/null)" = "$COLUMEN_PIN" ] \
    || gate_abort "the pin moved to $COLUMEN_PIN: run the T-1 reproducer on it and write the pin in columen/t1-checked-pin"

EXPECT=12
[ "$KANI" = 1 ] && EXPECT=$((EXPECT + 1))
[ "$VERUS_ON" = 1 ] && EXPECT=$((EXPECT + 1))
gate_begin columen-check "$EXPECT"

run() {
    name=$1
    shift
    if "$@" >"$WORK/out.log" 2>&1; then
        ok "$name"
    else
        tail -40 "$WORK/out.log"
        bad "$name"
    fi
}

# The same command on the kernel's workspace and on the cells'. (No
# `cargo fmt --all` there: it would format the ABI crate twice.)
both() {
    for workspace in "$MANIFEST" "$CELLS"; do
        "$@" --manifest-path "$workspace" || return 1
    done
}
formats() {
    cargo fmt --manifest-path "$MANIFEST" --all -- --check || return 1
    cargo fmt --manifest-path "$CELLS" -- --check
}
lints() {
    for workspace in "$MANIFEST" "$CELLS"; do
        cargo clippy --manifest-path "$workspace" --workspace --all-targets -- -D warnings || return 1
    done
}
run "format" formats
run "lints as errors" lints
run "docs build without warnings" both env RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

if [ "$LONG" = 1 ]; then
    COLUMEN_FUZZ_STEPS=${COLUMEN_FUZZ_STEPS:-100000}
    export COLUMEN_FUZZ_STEPS
fi
# The model's cores test keeps every state of three cores in memory and
# peaks near 12 GB. Inside one run of the whole workspace the system has
# killed it on a machine of 16 GB, and Cargo then runs nothing after it.
# So it is a step of its own, one test at a time, after everything else.
tests_but_cores() {
    cargo test --manifest-path "$MANIFEST" --workspace --exclude columen-model || return 1
    cargo test --manifest-path "$MANIFEST" -p columen-model --lib || return 1
    cargo test --manifest-path "$MANIFEST" -p columen-model --doc || return 1
    for target in "$ROOT"/columen/model/tests/*.rs; do
        target=$(basename "$target" .rs)
        [ "$target" = cores ] && continue
        cargo test --manifest-path "$MANIFEST" -p columen-model --test "$target" || return 1
    done
    cargo test --manifest-path "$CELLS" --workspace || return 1
}
run "tests" tests_but_cores
cp "$WORK/out.log" "$WORK/all.log"
run "the model's cores test, alone and one test at a time" \
    cargo test --manifest-path "$MANIFEST" -p columen-model --test cores -- --test-threads=1
cat "$WORK/out.log" >>"$WORK/all.log"
# The kernel proper over arm64's translation tables, in the worlds that
# map, unmap and take tables out. (All of the crate runs that way with
# the same feature; it takes ten minutes.)
arm_tables() {
    cargo test --manifest-path "$MANIFEST" -p columen-lockstep --features aarch64 --test lockstep -- \
        page_tables executable a_table_goes three_cores_remove free::programs || return 1
    grep -q '^test result: ok. [1-9][0-9]* passed' "$WORK/out.log"
}
run "the kernel over arm64's tables" arm_tables

# A green run can hide tests that never ran. Every function marked #[test]
# in the sources must show up by name as passed.
grep -rhA2 --include='*.rs' '#\[test\]' "$ROOT/columen" \
    | sed -n 's/^ *fn \([a-z0-9_]*\)().*/\1/p' | sort -u >"$WORK/expected.txt"
sed -n 's/^test \(.*::\)\{0,1\}\([a-z0-9_]*\) \.\.\. ok$/\2/p' "$WORK/all.log" | sort -u >"$WORK/passed.txt"
missing=$(comm -23 "$WORK/expected.txt" "$WORK/passed.txt" | tr '\n' ' ')
expected=$(wc -l <"$WORK/expected.txt" | tr -d ' ')
if [ "$expected" -ge 1538 ] && [ -z "$missing" ]; then
    ok "all $expected tests in the sources ran and passed"
else
    bad "tests missing from the run (of $expected in the sources): ${missing:-none, but fewer than 655 exist}"
fi

# The safety rules are lints in the workspace manifest. Every crate takes
# them, except the seven that may hold unsafe code (the two architecture
# crates, the three images and the two first programs), which must instead
# refuse an unsafe block
# without its reason and one that does two things.
# The cells' three are the same, and are no part of the kernel's trusted
# base: a wrong line there harms the cell it runs in.
CELLS_UNSAFE="cells/probe cells/root cells/rt"
UNSAFE_CRATES="arch-aarch64 arch-x86_64 image/boot-x86_64 image/kernel-aarch64 image/kernel-x86_64 image/root-aarch64 image/root-x86_64"
: >"$WORK/lint.log"
for toml in $(find "$ROOT/columen" -name Cargo.toml -not -path '*/target/*'); do
    crate=${toml#"$ROOT/columen/"}
    crate=${crate%/Cargo.toml}
    case "$crate" in Cargo.toml | image | cells) continue ;; esac
    case " $UNSAFE_CRATES $CELLS_UNSAFE " in
        *" $crate "*)
            for lint in 'undocumented_unsafe_blocks = "deny"' 'multiple_unsafe_ops_per_block = "deny"' 'unsafe_op_in_unsafe_fn = "deny"'; do
                grep -q "^$lint" "$toml" || echo "$crate: lacks $lint" >>"$WORK/lint.log"
            done
            ;;
        *)
            # A cell crate with no unsafe code forbids it itself: the
            # cells' workspace has no lints to take.
            case "$crate" in cells/*)
                grep -q '^unsafe_code = "forbid"' "$toml" || echo "$crate: does not forbid unsafe code" >>"$WORK/lint.log"
                continue
                ;;
            esac
            awk '/^\[lints\]/ { getline; if ($0 == "workspace = true") found = 1 } END { exit !found }' "$toml" \
                || echo "$crate: does not take the workspace lints" >>"$WORK/lint.log"
            grep -nE 'unsafe_code|workspace *= *false' "$toml" >>"$WORK/lint.log" || true
            ;;
    esac
done
if [ -s "$WORK/lint.log" ]; then
    cat "$WORK/lint.log"
    bad "a crate is outside the safety lints"
else
    ok "every crate takes the safety lints; the seven of the kernel and the three of the cells with unsafe code refuse an unsafe block without its reason"
fi

# columen-core: the kernel has no memory of its own after boot (kernel
# spec §3.2; gate list items 5 and 8 in the findings register). No
# allocator, no static that can be written or that grows, no standard
# library, no dependency but the ABI crate, and no unsafe code.
CORE="$ROOT/columen/core"
BANNED='extern crate (alloc|std)|alloc::|std::|static mut|\bBox<|\bVec<|\bString\b|lazy_static|OnceCell|thread_local|UnsafeCell|\bunsafe\b'
# The pattern must be able to fire: three lines it has to find.
planted=$(printf 'static mut POOL: u8 = 0;\nuse alloc::vec::Vec;\nunsafe { x }\n' | grep -cE "$BANNED")
found=$(grep -rnE --include='*.rs' "$BANNED" "$CORE/src" | grep -vE '^[^:]*:[0-9]+: *//' || true)
deps=$(sed -n '/^\[dependencies\]/,/^\[/p' "$CORE/Cargo.toml" | grep -cE '^[a-z]' || true)
# The two circles of functions that call themselves keep their own
# bound: the count is passed on, never started again from inside
# (scripts/columen-rounds.py, which must also refuse three planted
# faults).
rounds=yes
python3 "$ROOT/scripts/columen-rounds.py" "$CORE/src" >"$WORK/rounds.log" 2>&1 || rounds=no
for kind in inside literal other; do
    if python3 "$ROOT/scripts/columen-rounds.py" "$CORE/src" --planted "$kind" >/dev/null 2>&1; then
        echo "the check of the recursion counts did not find a planted fault: $kind" >>"$WORK/rounds.log"
        rounds=no
    fi
done
[ "$rounds" = yes ] || cat "$WORK/rounds.log"
if [ "$planted" = 3 ] && [ -z "$found" ] && [ "$deps" = 1 ] && [ "$rounds" = yes ] \
    && grep -q '^#!\[no_std\]' "$CORE/src/lib.rs" \
    && grep -q '^columen-abi' "$CORE/Cargo.toml"; then
    ok "columen-core: no allocation, no writable statics, no std, no unsafe, one dependency, recursion counted"
else
    [ -z "$found" ] || echo "$found"
    bad "columen-core breaks a rule of the kernel's memory (planted $planted of 3, dependencies $deps)"
fi

# columen-hal: the part of the hardware layer that decides (hardware
# layer design, decision H-D1). The same rules as the core, for its code
# outside the tests: its tests are host programs and may use the standard
# library. It depends on the ABI crate, the core and the reader of
# program files, and on nothing else. That reader (columen-elf) is linked
# into the loader cell too: the same rules, and no dependency at all.
HAL="$ROOT/columen/hal"
ELF="$ROOT/columen/elf"
found=$(for f in $(find "$HAL/src" "$ELF/src" -name '*.rs'); do
    awk -v f="$f" '/^#\[cfg\(test\)\]/ { exit } { print f ":" FNR ": " $0 }' "$f"
done | grep -E "$BANNED" | grep -vE '^[^:]*:[0-9]+: *//' || true)
# The cut at the tests must not hide code: nothing but one module may
# follow the mark, and the mark stands at most once in a file.
after=$(for f in $(find "$HAL/src" "$ELF/src" -name '*.rs'); do
    awk '/^#\[cfg\(test\)\]/ { n++ } n && /^(pub |fn |impl |struct |enum |const |static |use )/ { print FILENAME ":" FNR }
         END { if (n > 1) print FILENAME ": more than one test mark" }' "$f"
done)
deps=$(sed -n '/^\[dependencies\]/,/^\[/p' "$HAL/Cargo.toml" | grep -cE '^[a-z]' || true)
if [ "$planted" = 3 ] && [ -z "$found" ] && [ -z "$after" ] && [ "$deps" = 3 ] \
    && [ "$(sed -n '/^\[dependencies\]/,$p' "$ELF/Cargo.toml" | grep -cE '^[a-z]' || true)" = 0 ] \
    && grep -q '^#!\[no_std\]' "$ELF/src/lib.rs" && grep -q '^columen-elf' "$HAL/Cargo.toml" \
    && grep -q '^#!\[no_std\]' "$HAL/src/lib.rs" \
    && grep -q '^columen-abi' "$HAL/Cargo.toml" && grep -q '^columen-core' "$HAL/Cargo.toml"; then
    ok "columen-hal and columen-elf: no allocation, no writable statics, no std, no unsafe outside their tests, three dependencies and none"
else
    [ -z "$found" ] || echo "$found"
    [ -z "$after" ] || echo "code after the tests: $after"
    bad "columen-hal or columen-elf breaks a rule of the kernel's memory (dependencies $deps)"
fi

# columen-kernel: the boot, as safe code over the hardware layer's
# traits. The same rules again (its tests are in tests/, so the whole
# of src counts), three dependencies, and it never boots the kernel
# without the memory of the cores (review finding C-H-1).
KERNEL="$ROOT/columen/kernel"
found=$(grep -rnE --include='*.rs' "$BANNED" "$KERNEL/src" | grep -vE '^[^:]*:[0-9]+: *//' || true)
deps=$(sed -n '/^\[dependencies\]/,/^\[/p' "$KERNEL/Cargo.toml" | grep -cE '^[a-z]' || true)
with=$(grep -rhE 'cores: *Some\(' "$KERNEL/src" | grep -vcE '^ *//' || true)
without=$(grep -rhE 'cores: *None' "$KERNEL/src" | grep -vcE '^ *//' || true)
# Frames are written without a mapping only while the first cell is
# built: the right to do so is asked for in one file, and nothing on
# the way of a trap or in an image names it (review of H3 step (d)).
writers() {
    grep -rlE --include='*.rs' 'write_frame|first_cell\(' "$@" 2>/dev/null \
        | grep -vE '/kernel/src/first\.rs$|/target/' || true
}
first=$(writers "$KERNEL/src" "$HAL/src" "$ROOT/columen/arch-x86_64/src" "$ROOT/columen/image")
mkdir -p "$WORK/planted/src" && echo 'fn f(k: K) { k.write_frame(); }' >"$WORK/planted/src/trap.rs"
planted_writer=$(writers "$WORK/planted" | wc -l | tr -d ' ')
# Every read of a time counter by the kernel is ordered, for the
# processor (LFENCE, or RDTSCP with one after it; ISB) and for the
# compiler (never `nomem`): it is set beside a lock, or a word another
# core wrote (review findings C-T-14, C-T-15).
clocks() {
    grep -rnE --include='*.rs' '"[^"]*(rdtsc|cntvct_el0|cntpct_el0)|[^y]_rdtscp?\(' "$@" \
        | grep -vE '^[^:]*:[0-9]+: *//' \
        | grep -vE 'asm!\(("lfence", "rdtsc"|"rdtscp"), "lfence", |asm!\("isb", "mrs \{\}, cntvct_el0", ' \
        || true
    grep -rnE --include='*.rs' 'asm!.*(rdtsc|cntvct_el0).*nomem' "$@" || true
}
clock=$(clocks "$ROOT/columen/arch-x86_64/src" "$ROOT/columen/arch-aarch64/src" \
    "$ROOT/columen/image/kernel-x86_64/src" "$ROOT/columen/image/kernel-aarch64/src" "$KERNEL/src")
cat >"$WORK/planted/src/clock.rs" <<'EOF'
asm!("rdtsc", "lfence", out("eax") low, options(nostack));
asm!("lfence", "rdtsc", "lfence", out("eax") low, options(nomem, nostack));
asm!("mrs {}, cntvct_el0", out(reg) value, options(nostack));
asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nomem, nostack));
EOF
planted_clock=$(clocks "$WORK/planted" | wc -l | tr -d ' ')
if [ -z "$found" ] && [ "$deps" = 3 ] && [ "$with" = 1 ] && [ "$without" = 0 ] \
    && [ -z "$first" ] && [ "$planted_writer" = 1 ] \
    && [ -z "$clock" ] && [ "$planted_clock" = 4 ] \
    && grep -q '^#!\[no_std\]' "$KERNEL/src/lib.rs"; then
    ok "columen-kernel: no allocation, no writable statics, no std, no unsafe, three dependencies, never boots without the cores' memory, writes frames only where the first cell is built, reads no time counter unordered"
else
    [ -z "$found" ] || echo "$found"
    [ -z "$clock" ] || echo "a counter read without its order: $clock"
    [ -z "$first" ] || echo "writes frames outside kernel/src/first.rs: $first"
    bad "columen-kernel breaks a rule (dependencies $deps, boots with cores $with, without $without, planted writer found $planted_writer of 1)"
fi

# Unsafe code is counted against the ledger, crate by crate, and is
# nowhere else. A count is of the lines outside comments that hold the
# word.
unsafe_in() {
    grep -rhE --include='*.rs' '\bunsafe\b' "$1" 2>/dev/null | grep -vcE '^ *//' || true
}
total=0
for crate in $UNSAFE_CRATES; do
    ledger=$(sed -n "s|^\*\*Unsafe in \`columen/$crate\`: \([0-9][0-9]*\)\*\*.*|\1|p" "$ROOT/columen/TRUSTED.md" | head -1)
    found=$(unsafe_in "$ROOT/columen/$crate/src")
    total=$((total + found))
    [ "${ledger:-missing}" = "$found" ] || echo "columen/$crate: ledger ${ledger:-missing}, found $found" >>"$WORK/unsafe.log"
done
kernels=$total
# Of a cell crate the whole directory is counted, its tests with it.
for crate in $CELLS_UNSAFE; do
    ledger=$(sed -n "s|^\*\*Unsafe in \`columen/$crate\`: \([0-9][0-9]*\)\*\*.*|\1|p" "$ROOT/columen/TRUSTED.md" | head -1)
    found=$(unsafe_in "$ROOT/columen/$crate")
    total=$((total + found))
    [ "${ledger:-missing}" = "$found" ] || echo "columen/$crate: ledger ${ledger:-missing}, found $found" >>"$WORK/unsafe.log"
done
everywhere=$(unsafe_in "$ROOT/columen")
planted=$(printf 'unsafe { x }\n// unsafe in a comment\n#[unsafe(no_mangle)]\n' >"$WORK/planted.rs"; unsafe_in "$WORK/planted.rs")
if [ ! -s "$WORK/unsafe.log" ] && [ "$everywhere" = "$total" ] && [ "$total" -gt 0 ] && [ "$planted" = 2 ]; then
    ok "unsafe code matches columen/TRUSTED.md ($kernels lines in the kernel's seven crates, $((total - kernels)) in the cells' three, none elsewhere)"
else
    [ ! -f "$WORK/unsafe.log" ] || cat "$WORK/unsafe.log"
    bad "unsafe code differs from columen/TRUSTED.md (in the named crates $total, in all of columen $everywhere, planted $planted of 2)"
fi

# Proof assumptions are counted against the ledger, so one cannot slip in.
ledger=$(sed -n 's/^\*\*Count: \([0-9][0-9]*\)\*\*.*/\1/p' "$ROOT/columen/TRUSTED.md" | head -1)
found=$(grep -rhoE --include='*.rs' '\b(assume|admit)\(|assume_specification|external_body|verifier::(external|trusted)' "$ROOT/columen/proofs" 2>/dev/null | wc -l | tr -d ' ')
check "proof assumptions match columen/TRUSTED.md" "${ledger:-missing}" "$found"

if [ "$VERUS_ON" = 1 ]; then
    VERUS=${VERUS:-"$HOME/verus-lang/verus/source/target-verus/release/verus"}
    if [ -x "$VERUS" ]; then
        fail=0
        proofs=0
        for f in "$ROOT"/columen/proofs/*.rs; do
            proofs=$((proofs + 1))
            env -u RUSTUP_TOOLCHAIN "$VERUS" "$f" >"$WORK/verus.log" 2>&1 || fail=1
            # Verus must say it verified something and found no errors.
            grep -Eq 'verification results:: [1-9][0-9]* verified, 0 errors' "$WORK/verus.log" || fail=1
            [ "$fail" = 0 ] || tail -20 "$WORK/verus.log"
        done
        if [ "$fail" = 0 ] && [ "$proofs" -gt 0 ]; then ok "verus proofs ($proofs files)"; else bad "verus proofs"; fi
    else
        bad "verus proofs: no Verus at $VERUS (run scripts/columen-verus-setup.sh)"
    fi
fi

if [ "$KANI" = 1 ]; then
    if env -u RUSTUP_TOOLCHAIN cargo kani --version >/dev/null 2>&1; then
        # Run from outside the tree (its toolchain file and build-std break
        # cargo kani inside it), with a cap on memory and on time for each
        # harness, so a proof that blows up fails the gate and does not take
        # the machine down with it.
        if (
            ulimit -v "${COLUMEN_KANI_MEM_KB:-12000000}"
            CARGO_TARGET_DIR="$CARGO_TARGET_DIR/kani" env -u RUSTUP_TOOLCHAIN cargo kani \
                --manifest-path "$MANIFEST" -p columen-model \
                -Z unstable-options --harness-timeout "${COLUMEN_KANI_TIMEOUT:-20m}"
        ) >"$WORK/kani.log" 2>&1 \
            && grep -Eq 'Complete - [1-9][0-9]* successfully verified harnesses, 0 failures' "$WORK/kani.log"; then
            ok "kani proofs ($(sed -n 's/^Complete - \([0-9]*\) successfully.*/\1/p' "$WORK/kani.log") harnesses)"
        else
            tail -40 "$WORK/kani.log"
            bad "kani proofs"
        fi
    else
        bad "kani proofs: cargo-kani is not installed (cargo install --locked kani-verifier && cargo kani setup)"
    fi
fi

gate_end
