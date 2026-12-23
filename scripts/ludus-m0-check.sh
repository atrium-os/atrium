#!/bin/sh
# Ludus M0 gate (docs/spec/ludus.md §9): the scene contract in fresco-3d, on a
# build host. With GODOT set to a Godot 4.6 stable executable it also runs the
# older two-owner Godot check into NEW_EVIDENCE_DIR, which must not exist.
#
#   sh scripts/ludus-m0-check.sh [NEW_EVIDENCE_DIR]
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
if [ -n "${GODOT:-}" ]; then
    out=${1:?usage: GODOT=... ludus-m0-check.sh NEW_EVIDENCE_DIR}
    gate_begin ludus-m0 7
else
    gate_begin ludus-m0 6
fi
log=$(mktemp "${TMPDIR:-/tmp}/ludus-m0.XXXXXX")
trap 'rm -f "$log"' EXIT

(cd "$root/fresco-3d" && cargo test --locked --release 2>&1) >"$log" || {
    grep -E 'FAILED|panicked|^error' "$log" | head -20
    gate_abort "fresco-3d tests failed"
}
ok "fresco-3d tests pass"

# A test that was filtered out, renamed or never reached is a failure here:
# each gate item names the tests that must have printed "ok".
ran() {
    want=0
    got=0
    for name in $2; do
        want=$((want + 1))
        got=$((got + $(grep -c "^test .*${name} \.\.\. ok\$" "$log" || true)))
    done
    check "$1" "$want" "$got"
}
ran "the older records and both owners' isolation still hold" "
    failed_edits_preserve_versions_and_pixels
    worker_wire_enforces_title_boundary_public_only_and_generation_roll
    hierarchy_finds_the_same_hit_as_testing_every_triangle"
ran "a mesh of more than 100,000 triangles loads in records and draws" "
    a_hundred_thousand_triangle_geometry_loads_in_records_and_renders
    a_geometry_draws_the_same_pixels_as_the_small_mesh_it_copies
    incomplete_out_of_range_and_late_data_never_publish
    worker_wire_reports_limits_and_loads_a_mesh_past_the_old_caps"
ran "limits are reported per connection" "
    limits_report_the_grant_and_the_fixed_bounds"
ran "a commit is acknowledged before its frame" "
    accept_publishes_nothing_and_present_draws_only_the_newest_version
    worker_wire_acknowledges_an_accept_before_its_frame"
ran "assets load by hash, and a bad or over-grant one keeps the old frame" "
    a_geometry_named_by_hash_draws_like_the_same_mesh_sent_in_records
    a_bad_missing_or_oversized_asset_is_refused_and_the_old_frame_stays
    worker_wire_loads_a_geometry_by_hash_from_its_asset_directory"

if [ -n "${GODOT:-}" ]; then
    if sh "$root/scripts/fresco-godot-host-check.sh" "$out" >>"$log" 2>&1; then
        ok "the two-owner Godot check still passes"
    else
        tail -5 "$log"
        bad "the two-owner Godot check failed"
    fi
fi
gate_end
