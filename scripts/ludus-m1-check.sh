#!/bin/sh
# Ludus M1 gate (docs/spec/ludus.md §9): the real-time renderer and the
# long-lived worker on a development host, against the reference renderer.
# Needs a Vulkan adapter (a software one will do) and glslang; GLSLANG names
# the compiler. Timings it prints are from this host's adapter and are not
# product numbers.
#
#   sh scripts/ludus-m1-check.sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin ludus-m1 33
log=$(mktemp "${TMPDIR:-/tmp}/ludus-m1.XXXXXX")
trap 'rm -f "$log"' EXIT

# The probe's test needs the stages a measurement is made with; no other
# build has them, and nothing but the jailed gate's switch may give a
# worker's bundle the file that starts a probe.
PROBE=1 sh "$root/ludus-render/shaders/build.sh" || gate_abort "shaders did not compile (is glslang installed?)"
ok "shaders compiled"
check "only the jailed gate, asked to, makes a worker probe" \
    "scripts/ludus-jail-gate.sh:1 build:off" \
    "$(cd "$root" && grep -c '>"[^"]*scene-probe"' scripts/ludus*.sh scripts/cloud-vm.sh | grep -v ':0$' | tr '\n' ' ')build:$(
        sed -n 's/^\[ "${PROBE:-\([01]\)}" = 1 \] || exit 0$/\1/p' "$root/ludus-render/shaders/build.sh" | sed 's/0/off/; s/1/on/')"

(cd "$root/fresco-3d" && cargo test --locked --release 2>&1) >"$log" || {
    grep -E 'FAILED|panicked|^error' "$log" | head -20
    gate_abort "fresco-3d tests failed"
}
# One thread: the tests share the adapter, and the timings are per frame.
(cd "$root/ludus-render" && cargo test --locked --release -- --nocapture --test-threads=1 2>&1) >>"$log" || {
    grep -E 'FAILED|panicked|^error' "$log" | head -20
    gate_abort "ludus-render tests failed"
}
ok "scene contract and renderer tests pass"

# A test that was filtered out, renamed or never reached is a failure here:
# each gate item names the tests that must have printed "ok". With
# --nocapture a test's own lines sit between its name and its "ok".
ran() {
    want=0
    got=0
    for name in $2; do
        want=$((want + 1))
        if awk -v name="$name" '
            index($0, "test " name " ...") || index($0, "::" name " ...") { open = 1 }
            open && /(^| )ok$/ { found = 1; exit }
            open && /(^| )FAILED$/ { exit }
            END { exit !found }' "$log"; then
            got=$((got + 1))
        fi
    done
    check "$1" "$want" "$got"
}
ran "the scene contract takes a sun, textures, materials and models" "
    a_scene_takes_one_valid_sun_and_holds_its_direction_at_length_one
    the_sun_lights_by_the_cosine_and_a_blocker_casts_an_exact_shadow
    a_texture_samples_by_the_published_rule
    a_model_draws_its_material_and_its_texture_by_hash"
ran "visibility agrees with the reference on every fixture scene" "
    every_fixture_scene_sees_what_the_reference_sees
    the_comparison_fails_when_the_camera_is_nudged"
ran "sunlight, shadows and textures agree with the reference within tolerance" "
    sunlit_scenes_match_the_reference_lighting_and_its_shadows
    textured_surfaces_match_the_reference_in_light_and_shadow"
ran "what the scene holds reaches the device once" "
    held_geometry_is_not_sent_again_when_only_placements_change"
ran "a frame read back only to be shown is the drawn colour, encoded" "
    a_frame_read_back_as_shown_is_the_drawn_colour_encoded_and_nothing_else"
ran "a frame goes through memory the compositor has given back, or down the socket, and a wrong or no answer ends the window" "
    an_object_is_written_again_only_once_it_was_given_back
    frames_go_through_shared_memory_and_none_is_written_over_before_it_is_given_back
    a_compositor_that_gives_no_frame_back_or_the_wrong_one_ends_the_display
    frames_go_to_an_embedded_window_as_one_texture_updated_in_place"
ran "a frame timed in its parts is the same frame, the longest are named, and a scene's first makes all it draws with" "
    a_first_frame_makes_what_later_frames_draw_with_and_nothing_else
    a_timed_frame_is_the_same_frame_and_each_part_is_counted
    a_measurement_names_the_frame_its_pipelines_were_made_in"
ran "the shadow map is kept only while its pass would read the same" "
    the_shadow_map_is_kept_only_while_its_pass_would_read_the_same"
ran "a wide level is shadowed finely near the eye, and shadows end at their reach" "
    a_wide_level_is_shadowed_as_finely_as_a_small_one_near_the_eye"
ran "the fitted shadow map keeps its size in a turn, moves by texels, and draws what can cast" "
    a_slow_full_turn_never_changes_the_maps_size_and_moves_it_by_whole_texels
    the_map_stays_where_it_is_while_the_eye_moves_less_than_a_texel
    what_can_cast_into_the_map_is_drawn_and_nothing_else
    the_maps_radius_holds_through_noise_and_follows_a_real_change
    a_caster_that_runs_out_of_the_window_towards_the_sun_keeps_its_depth"
ran "a batch's rows are drawn as its placements, follow a rewrite, and are refused where they do not fit" "
    a_batch_is_drawn_as_its_placements_one_at_a_time_and_follows_its_rows
    rows_are_refused_where_they_do_not_fit"
ran "a batch is seen, lit and shadowed as the reference sees its rows, ten thousand crates among them" "
    a_batch_is_its_rows_as_placements_and_takes_new_rows_only_at_a_commit
    a_batch_counts_every_row_against_the_triangle_limit
    a_batch_is_seen_lit_and_shadowed_as_its_rows_placed_one_by_one
    a_batch_with_parts_left_out_is_seen_as_the_reference_sees_it
    meshes_with_normals_are_lit_by_them_blended_as_the_reference_lights_them
    a_normal_of_nothing_and_a_placement_squashed_flat_put_nothing_unreal_in_a_frame
    ten_thousand_crates_in_one_batch_are_seen_as_the_reference_sees_them"
ran "a skinned mesh is the mesh moved by hand by the same joints, follows a rewrite, and joints are refused where they do not fit" "
    a_skinned_strip_is_the_strip_moved_by_hand_and_follows_its_joints
    joints_are_refused_where_they_do_not_fit"
ran "a jointed arm is seen, lit and shadowed as the reference poses it, folded back and carried off among its poses" "
    a_skinned_model_is_its_mesh_where_its_pose_puts_it
    skins_and_poses_are_refused_where_they_do_not_fit
    a_jointed_arm_is_seen_lit_and_shadowed_as_the_reference_poses_it"
ran "a blending pipeline adds to what is drawn, is hidden by what is nearer and hides nothing, and the show pass shows the finished colour" "
    a_blending_pipeline_adds_to_what_is_drawn_and_hides_nothing
    the_show_pass_shows_the_finished_colour"
ran "a fountain and its smoke are where the formula puts them, and seen as the reference sees them at three ages" "
    a_jet_is_where_the_formula_worked_by_hand_puts_it
    a_spray_stays_in_its_cone_at_its_speeds_and_is_the_same_every_time
    covering_particles_are_drawn_from_the_farthest
    an_emitter_out_of_range_is_refused_and_has_no_particles
    an_emitter_is_taken_charged_for_its_ceiling_and_moved_by_setting_it_again
    particles_join_the_colour_behind_them_where_nothing_is_nearer
    a_fountain_and_its_smoke_are_seen_as_the_reference_sees_them_at_three_ages"
ran "what particles cover is bounded whatever their count and sizes, and a device that cannot show them shows the scene without them" "
    what_particles_cover_is_bounded_whatever_their_count_and_sizes
    particles_far_too_large_are_drawn_within_the_bound_as_the_reference_draws_them
    a_device_that_cannot_show_particles_shows_the_scene_without_them_and_counts_it"
ran "a game's own surface stage is admitted only within its interface, and a ball drawn by a toon stage is the stage written again" "
    the_smallest_stage_is_admitted_and_its_own_numbers_are_read_by_constant_indices
    a_stage_that_is_not_a_module_is_refused
    a_stage_that_could_run_without_end_is_refused
    work_is_counted_at_every_call_and_not_once_a_function
    a_stage_that_reaches_past_its_interface_is_refused
    a_stage_with_an_instruction_outside_the_list_is_refused
    a_model_is_drawn_by_a_stage_from_the_titles_store_if_the_stage_is_admitted
    a_ball_drawn_by_a_games_toon_stage_is_seen_as_the_stage_written_again"
ran "a material with a finish is lit by the published formula, with each texture in its place, alone, in a batch and under a skin" "
    a_white_metal_never_sends_back_more_light_than_reaches_it
    a_white_dielectric_sends_back_what_gltfs_mix_does_and_no_more
    a_finish_is_lit_by_the_published_formula_with_each_texture_in_its_place
    surfaces_with_a_finish_are_lit_as_the_reference_lights_them
    a_normal_texture_stretched_to_a_line_is_left_out_and_nothing_unreal_is_drawn
    one_image_is_read_as_colour_where_it_is_colour_and_as_numbers_where_it_is_measures
    a_textures_levels_are_halves_averaged_by_its_reading_and_read_between_by_their_footprint
    a_finishs_textures_far_off_are_read_at_their_smaller_levels_as_the_reference_reads_them
    a_texture_whose_levels_are_not_its_halves_is_refused
    a_finish_that_names_no_texture_is_drawn_as_one_whose_textures_are_all_white
    a_batch_and_a_skinned_mesh_with_a_finish_are_lit_as_the_reference_lights_them"
ran "a finish's alpha cuts its surface out or blends it with what is behind, alone, in a batch and under a skin, shadow and all" "
    blended_objects_are_ordered_from_the_farthest_a_batch_as_one_and_no_more_than_the_most
    a_cut_out_surface_is_absent_where_its_alpha_is_low_and_a_blended_one_joins_what_is_behind
    cut_out_and_blended_surfaces_are_seen_lit_and_shadowed_as_the_reference_draws_them
    a_batch_and_a_skinned_mesh_cut_out_or_blended_are_drawn_as_the_reference_draws_them
    a_cut_outs_shadow_pipeline_is_a_shadow_pipeline_with_a_fragment_stage_and_coordinates_or_refused"
ran "point lights and spots light plain and finished surfaces cell by cell, to the most a scene holds" "
    a_scene_takes_lights_within_their_limits_and_holds_a_spots_direction_at_length_one
    a_lights_strength_falls_by_distance_its_window_and_its_cone
    every_light_is_in_each_cell_it_lights_and_a_crowded_cell_keeps_its_strongest
    the_most_lights_each_reaching_every_cell_are_sorted_to_full_cells
    a_quad_is_lit_by_the_lights_before_it_as_worked_by_hand
    point_lights_and_spots_light_plain_and_finished_surfaces_as_the_reference_lights_them
    a_small_lamp_is_lit_where_it_is_after_the_view_steps_aside_and_draws_back
    a_scene_full_of_lights_is_lit_cell_by_cell_as_the_reference_lights_it"
ran "a spot that casts shadows is kept from what is hidden from it, four to a scene, each by a map of its own" "
    a_scene_takes_four_spots_that_cast_shadows_and_no_fifth
    a_spot_that_casts_shadows_is_kept_from_what_a_panel_hides_and_one_that_casts_none_is_not
    spots_that_cast_shadows_are_kept_from_what_is_hidden_as_the_reference_keeps_them"
ran "a frame only shown, which keeps one target of three, is the frame a check draws" "
    every_kind_of_surface_is_shown_as_a_check_draws_it"
ran "a renderer told to probe leaves each part of its stages out in turn, and no other does" "
    a_probing_renderer_leaves_each_part_out_in_turn_and_no_other_renderer_does"
ran "the sun's further maps shadow what is past the first, to ten times the shadow distance, and are made with the level" "
    boards_far_down_a_long_floor_cast_the_references_shadows_by_the_suns_further_maps
    a_further_map_of_the_sun_is_made_with_the_level_and_not_when_something_falls_away
    what_lies_far_behind_the_eye_draws_no_further_map_and_changes_nothing_seen"
ran "an unsupported feature, and a stage no pipeline can be made of, is refused by name" "
    a_games_stage_no_device_pipeline_is_made_of_is_named_by_its_hash
    a_device_without_a_needed_feature_is_refused_by_that_features_name"
ran "the long-lived worker carries a game loop over one connection" "
    three_hundred_frames_of_moving_models_over_one_connection
    the_worker_binary_serves_its_standard_input_and_dumps_its_last_frame"
ran "a pick names the node and the row the reference sees at every pixel, past what is cut away and not past a pane" "
    a_pick_names_what_the_reference_sees_at_every_pixel
    a_pick_passes_through_what_is_cut_away_or_wholly_clear_and_stops_at_a_pane
    an_owner_asks_what_lies_at_a_point_and_a_question_refused_leaves_the_scene_as_it_is"
ran "what the player does in the worker's window reaches an owner that asked, one batch at a time, and no other" "
    input_and_hits_cross_the_wire_whole_and_nothing_else_is_taken
    input_is_kept_once_wanted_with_moves_merged_and_never_past_the_most
    an_owner_that_asks_is_told_what_the_player_does_in_the_frames_pixels_a_batch_at_a_time
    a_window_that_goes_ends_the_worker_at_its_next_frame_and_not_before"

# Three timed frames for each of the eight scene runs, and the adapter they
# came from: a timing without its adapter means nothing.
adapter=$(sed -n 's/.*adapter: //p' "$log" | head -1)
timed=$(grep -c 'frame ms [0-9.]* [0-9.]* [0-9.]* ' "$log" || true)
check "three timed frames for each of eight scene runs" 8 "$timed"
printf '  adapter: %s\n' "${adapter:-unknown}"
grep -o '^.*frame ms [0-9.]* [0-9.]* [0-9.]*' "$log" | sed 's/^test [a-z_]* \.\.\. //; s/^/  /'
gate_end
