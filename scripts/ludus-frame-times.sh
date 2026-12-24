#!/bin/sh
# Ludus frame times on a development host (docs/spec/ludus.md §9.9): the
# yard is played RUNS times against a ludus-worker process and each play's
# frame times are printed, as the worker measured them: from taking a scene
# version to handing its frame over. One timing is not a measurement, so
# fewer than three runs is refused.
# Needs a Vulkan adapter, glslang and python3. LUDUS_VK_DEVICE picks the
# adapter by a part of its name; say which one a quoted number came from.
#
#   RUNS=3 EXTENT=1920x1080 FRAMES=600 sh scripts/ludus-frame-times.sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
runs=${RUNS:-3}
extent=${EXTENT:-1920x1080}
frames=${FRAMES:-600}
case "$runs" in ''|*[!0-9]*) echo "RUNS must be a number" >&2; exit 2 ;; esac
[ "$runs" -ge 3 ] || { echo "RUNS must be at least 3" >&2; exit 2; }
gate_begin ludus-frame-times $((runs + 2))
work=$(mktemp -d "${TMPDIR:-/tmp}/ludus-times.XXXXXX")
trap 'rm -rf "$work"' EXIT

sh "$root/ludus-render/shaders/build.sh" || gate_abort "shaders did not compile (is glslang installed?)"
for crate in ludus-cook ludus-render ludus-yard; do
    (cd "$root/$crate" && cargo build --locked --release 2>&1) >"$work/build.log" || {
        grep -E '^error' -A8 "$work/build.log" | head -30
        gate_abort "$crate did not build"
    }
done
ok "the cooker, the worker and the game built"

mkdir "$work/source"
python3 "$root/ludus-cook/fixtures/make-yard.py" "$work/source" >/dev/null
"$root/ludus-cook/target/release/ludus-cook" "$work/source/yard.gltf" "$work/bundle" >/dev/null \
    || gate_abort "the yard did not cook"
# The ball is pushed for most of the play, so nearly every frame changes.
printf '10 press right\n%s release right\n' $((frames - 10)) >"$work/input"
ok "the yard cooked"

echo "adapter: ${LUDUS_VK_DEVICE:-the first one Vulkan lists}, $extent, $frames frames a run"
echo "run  frames  median  p95  p99  longest   (microseconds)"
run=1
while [ "$run" -le "$runs" ]; do
    if "$root/ludus-yard/target/release/ludus-yard" --bundle "$work/bundle" \
        --worker "$root/ludus-render/target/release/ludus-worker" \
        --shaders "$root/ludus-render/shaders" \
        --frames "$frames" --extent "$extent" --input "$work/input" >"$work/out.$run" 2>"$work/err.$run"
    then
        line=$(awk '$1 == "frame-us" { print $2, $3, $4, $5, $6 }' "$work/out.$run")
        timed=${line%% *}
        echo "$run    $line"
        # A play that drew almost nothing measured nothing.
        if [ -n "$timed" ] && [ "$timed" -ge $((frames / 4)) ]; then
            ok "run $run timed $timed frames"
        else
            bad "run $run timed '${timed:-no}' frames of $frames"
        fi
    else
        tail -5 "$work/err.$run"
        bad "run $run did not finish"
    fi
    run=$((run + 1))
done
gate_end
