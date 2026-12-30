#!/bin/sh
# Ludus M2 gate (docs/spec/ludus.md §9): the runtime, the cooker and a game
# on a development host. A glTF scene is cooked, its authoring files are
# deleted, and the game runs from the cooked bundle against a ludus-worker
# process: physics, input, and a picture.
# Needs a Vulkan adapter (a software one will do), glslang and python3.
# EVIDENCE=<dir> keeps the worker's last frame of each run there.
#
#   sh scripts/ludus-m2-check.sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin ludus-m2 46
log=$(mktemp "${TMPDIR:-/tmp}/ludus-m2.XXXXXX")
trap 'rm -f "$log"' EXIT

sh "$root/ludus-render/shaders/build.sh" || gate_abort "shaders did not compile (is glslang installed?)"
ok "shaders compiled"

for crate in ludus-cook ludus-render ludus-yard; do
    (cd "$root/$crate" && cargo build --locked --release 2>&1) >"$log" || {
        grep -E '^error' -A8 "$log" | head -30
        gate_abort "$crate did not build"
    }
done
LUDUS_COOK="$root/ludus-cook/target/release/ludus-cook"
LUDUS_WORKER="$root/ludus-render/target/release/ludus-worker"
LUDUS_SHADERS="$root/ludus-render/shaders"
LUDUS_YARD_FIXTURE="$root/ludus-cook/fixtures/make-yard.py"
export LUDUS_COOK LUDUS_WORKER LUDUS_SHADERS LUDUS_YARD_FIXTURE
if [ -n "${EVIDENCE:-}" ]; then
    mkdir -p "$EVIDENCE"
    LUDUS_EVIDENCE=$(cd "$EVIDENCE" && pwd)
    export LUDUS_EVIDENCE
fi
[ -x "$LUDUS_COOK" ] && [ -x "$LUDUS_WORKER" ] || gate_abort "the cooker or the worker was not built"
ok "the cooker, the worker and the game built"

: >"$log"
# One thread: the tests share the adapter.
for crate in ludus-scene ludus-level ludus-cook ludus ludus-edit ludus-yard lamplighter; do
    (cd "$root/$crate" && cargo test --locked --release -- --test-threads=1 2>&1) >>"$log" || {
        grep -E 'FAILED|panicked|^error' -A6 "$log" | head -30
        gate_abort "$crate tests failed"
    }
done
# How the scene lies in the game's window is the compositor's and limend's.
for crate in fresco-scene-server limen; do
    (cd "$root/$crate" && cargo test --locked -- under the_focus_of 2>&1) >>"$log" || {
        grep -E 'FAILED|panicked|^error' -A6 "$log" | head -30
        gate_abort "$crate tests failed"
    }
done
# Several levels in a project are cargo-atrium's to cook and Artifex's to show.
for crate in sdk/cargo-atrium artifex/app; do
    (cd "$root/$crate" && cargo test --locked level 2>&1) >>"$log" || {
        grep -E 'FAILED|panicked|^error' -A6 "$log" | head -30
        gate_abort "$crate tests failed"
    }
done
ok "scene client, cooker, runtime and game tests pass"

# A test that was filtered out, renamed or never reached is a failure here:
# each gate item names the tests that must have printed "ok". A Vulkan
# driver may print between a test's name and its "ok", so the two need not
# share a line.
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
ran "a level under the editor is the game's own picture, looked round in and chosen from without a trace" \
    "the_editors_picture_of_a_level_is_the_games_and_nothing_in_it_falls a_click_chooses_the_piece_under_it_and_its_marks_leave_no_trace the_eye_turns_slides_and_comes_nearer_and_home_is_the_levels_own_view"
ran "a placing changes its own numbers in a level's text alone, and undone gives every byte back" "
    each_name_is_found_on_its_line
    an_edit_changes_one_placing_and_undone_gives_every_byte_back
    a_placing_the_level_cannot_hold_is_refused"
ran "a key given another value is that key in a level's text alone, however the level is written" "
    a_change_of_a_key_is_that_key_in_the_text_and_no_more
    it_holds_for_other_ways_to_write_a_level
    a_key_taken_away_leaves_the_comments_and_the_lines_around_it
    what_makes_no_level_is_refused"
ran "a level whose text says another light, sky or finish is shown as its cook shows it, and undone is as it was" "
    surfaces_read_back_as_written_and_nothing_out_of_range_is_taken
    what_a_level_says_is_shown_as_its_cook_shows_it_and_undone_is_as_it_was"
ran "a thing dragged by its handles is drawn where its level cooked again has it" "
    an_arrow_moves_along_its_own_axis_by_as_much_as_the_pointer_goes
    a_ring_turns_about_its_axis
    a_size_grows_from_the_things_own_origin_and_never_to_nothing
    a_handle_that_points_at_the_eye_is_not_taken_and_a_miss_takes_none
    a_thing_dragged_is_drawn_where_its_level_cooked_again_has_it_and_undone_is_as_it_was"
ran "several things of a level are chosen and changed as one, and as their cook shows them" "
    many_are_changed_as_one_and_all_or_none
    what_is_carried_keeps_its_place_in_the_whole
    several_are_chosen_moved_turned_sized_copied_set_down_and_removed_as_one"
ran "a level is built of the project's art, and is shown before it is saved" "
    every_node_a_project_is_said_to_have_cooks_as_a_piece_as_large_as_it_says
    what_is_listed_is_what_a_level_can_name
    a_figure_is_one_piece_and_its_parts_are_none
    a_new_piece_goes_where_one_looks_and_stands_on_what_is_there
    a_text_that_is_not_saved_cooks_beside_the_levels_and_leaves_them
    levels_are_made_and_built_of_the_projects_art_and_shown_before_they_are_saved
    the_art_a_workspace_tells_of_is_bounded_and_a_piece_of_it_gets_a_plain_name_and_its_own_place"
ran "a new level is a new file, and a Run begins with the level on show" "
    what_is_new_reads_as_it_was_meant
    a_new_level_is_a_new_file_and_nothing_is_written_over_or_through
    a_new_level_is_named_and_a_piece_is_picked_from_the_art_in_the_level_view
    an_editor_says_where_the_game_begins_or_is_not_waited_for
    the_focus_of_a_window_that_goes_falls_to_no_slots_child
    the_focus_of_a_window_that_goes_falls_to_no_hidden_one"
ran "a running game that is followed is seen in the editor as it plays, and the level stands again once it is left" \
    "a_followed_game_is_seen_as_it_plays_and_the_level_stands_again_once_it_is_left"
ran "a cooked level is taken out of a workspace by its hashes, and no link, pipe or excess" \
    "a_level_is_taken_whole_once_and_nothing_put_in_its_place_is"
ran "the scene index reads back, and a damaged one is refused" "
    an_index_reads_back_as_written
    a_damaged_index_is_refused_wherever_it_is_cut_or_changed"
ran "the cooker turns glTF into blobs by hash and an index" "
    the_yard_cooks_to_what_its_author_wrote
    a_scene_without_indices_or_extras_cooks_plainly
    what_is_left_out_is_named_and_what_cannot_be_kept_is_refused
    every_material_cooks_to_its_finish_by_gltfs_defaults_and_within_range"
ran "a glTF scene's point lights and spots cook to an index's lights, and a level's lights are the lights set by hand" "
    an_indexs_lights_read_back_as_written_and_none_out_of_range_is_taken
    point_lights_and_spots_cook_to_watts_a_range_and_a_cone_and_no_more_than_a_scene_holds
    a_levels_lights_are_the_lights_set_by_hand_and_light_what_is_near_them"
ran "a level written as text cooks to the scene its glTF cooks to, plays the same, and its values reach the game" "
    a_level_reads_as_it_is_written_with_what_it_leaves_out_filled_in
    what_makes_no_sense_is_refused_and_says_where
    the_yard_written_as_a_level_cooks_to_the_scene_its_gltf_cooks_to
    a_piece_brings_what_is_under_its_node_and_takes_the_levels_changes
    a_skeleton_stands_where_its_piece_is_put_and_its_clips_move_it_there
    a_level_that_asks_for_what_is_not_there_is_refused_by_name
    a_view_straight_down_has_a_top_and_looks_where_it_says
    settings_read_back_in_order_and_none_out_of_order_or_range_is_taken
    a_value_is_read_as_what_it_is_and_as_nothing_else
    the_yard_written_as_a_level_plays_as_its_gltf_does_and_its_value_is_the_push"
ran "the runtime simulates once its level is on show, takes input and draws by placements alone" "
    no_step_runs_before_the_level_is_on_show
    a_press_too_quick_for_any_step_is_met_by_one_and_only_one
    a_scene_never_shown_is_not_a_lost_worker
    a_ball_falls_rests_and_is_drawn_by_placements_alone
    held_input_moves_the_ball_and_no_input_does_not
    a_level_naming_an_asset_the_title_lacks_is_refused
    a_lost_worker_ends_the_game_with_an_error"
ran "ten thousand crates go as one batch, a moved one costs its row, and a pile of them falls in the yard" "
    ten_thousand_crates_go_as_one_batch_and_a_moved_one_costs_one_row
    a_batch_of_crates_is_the_picture_of_as_many_models
    a_pile_of_crates_falls_as_one_batch"
ran "a glTF skin cooks to joints in order, and a rig the game poses is the mesh bent by hand at the cost of its joints" "
    a_scene_with_a_skin_reads_back_and_one_without_is_written_as_before
    a_skin_cooks_to_joints_in_order_and_a_mesh_that_rests_where_it_was_drawn
    a_rig_posed_by_the_game_is_the_mesh_bent_by_hand_and_costs_its_joints"
ran "animations cook to clips, two clips blend to values worked by hand, and a clip played on a rig is the mesh bent by hand" "
    a_clip_reads_back_as_written_and_a_damaged_one_is_refused
    a_track_holds_steps_goes_straight_between_keys_and_turns_the_shorter_way
    animations_cook_to_clips_keyed_for_the_cooked_joints
    two_clips_blend_to_values_worked_by_hand
    a_levels_clips_are_bounded_together
    clips_move_on_loop_or_hold_and_cross_fade_by_the_clock
    a_clip_played_on_a_rig_is_the_mesh_bent_by_hand_at_that_time
    the_waver_sways_by_its_cooked_clip_and_costs_its_joints"
ran "a face's targets cook, are weighed by the game or a clip, and are the mesh changed by hand" "
    morph_targets_cook_to_the_vertices_they_move_with_names_weights_and_clips
    two_pieces_of_one_face_share_its_targets_and_clips
    clips_of_weights_blend_by_their_shares_and_rest_where_they_say_nothing
    a_morph_weighed_by_the_game_is_the_mesh_changed_by_hand_and_costs_its_weights"
ran "a limb reaches where a drawing puts it, feet stand on a slope, and the yard's walker stands on its ramp" "
    two_bones_go_where_a_drawing_puts_them
    a_limb_reaches_its_target_and_its_end_keeps_its_turn
    feet_stand_on_a_slope_as_the_pose_stands_on_level_ground
    the_walker_stands_with_both_feet_on_the_ramp_and_falls_when_the_ball_comes"
ran "a rig let go falls, bends no farther than its joints, hangs or lies at rest, and leaves nothing behind" "
    a_chain_let_go_hangs_straight_down_from_its_hook
    a_knee_bends_as_far_as_its_limit_and_no_farther
    a_fall_ends_on_the_floor_at_rest_and_leaves_with_its_component
    parts_that_start_inside_one_another_are_not_thrown_apart
    a_limp_rig_may_go_in_any_order
    a_ragdoll_that_is_none_changes_nothing"
ran "a figure walks where it is asked, climbs what it may, jumps as high as its speed says, shoves what is loose and rises where it fell" "
    it_goes_as_fast_as_asked_the_way_asked_and_turns_there
    a_jump_is_as_high_as_its_speed_says_and_lands
    it_still_jumps_a_moment_after_the_edge_and_once
    it_climbs_steps_and_slopes_it_may_and_no_others
    it_shoves_what_is_loose_and_stops_at_what_is_not_and_falls_off_edges
    a_ball_rolled_at_it_strikes_it_at_the_balls_speed_and_a_still_crate_does_not
    it_is_placed_by_its_feet_and_leaves_with_its_component
    a_walker_may_go_in_any_order
    a_figure_the_level_turned_faces_where_it_is_drawn
    a_body_put_back_stands_and_is_turned_as_it_was_and_is_at_rest"
ran "a pad's cross and stick go the way the keys do" "
    a_pads_cross_and_stick_go_the_way_the_keys_do_and_are_let_go_with_it"
ran "a game with a menu begins, is paused and ended from it, keeps the volume and keys its player chose, and stands still meanwhile" "
    a_play_begins_is_paused_and_goes_on_begins_again_or_ends
    a_volume_and_a_key_are_chosen_and_kept_for_the_next_play
    a_key_taken_from_another_leaves_none_without_one
    kept_choices_that_are_none_are_not_believed
    a_stick_pushed_and_held_is_one_step_and_a_pointer_chooses_what_it_is_on
    a_page_fits_any_window
    a_menu_names_only_what_a_key_does
    the_menus_keys_never_reach_the_game_nor_the_games_the_menu
    a_game_nobody_looks_at_is_paused_and_one_an_editor_follows_is_not
    the_level_stands_a_moment_behind_the_title_and_then_time_does
    what_is_held_goes_on_where_it_stopped_and_the_volume_is_over_all
    a_game_that_stands_still_draws_on_and_makes_up_for_none_of_it"
ran "a scene asked for so lies right below its game's window, is seen and pressed where that is clear, and no other slot does" "
    a_slot_under_its_parent_shows_and_is_pressed_only_through_it
    a_scene_under_a_window_is_in_its_picture_and_a_slot_over_it_is_not
    nothing_but_a_games_scene_goes_under_its_parent
    a_scene_goes_under_its_window_only_when_asked_for_so"
ran "Lamplighter opens in the editor, is played from its first lantern to its gate, its water and its restart lead back, and its best time is kept" "
    it_is_played_from_the_first_lantern_to_the_gate
    a_whole_games_level_opens_and_a_lantern_moved_in_it_is_where_it_cooks
    the_water_costs_time_and_leads_back_to_the_last_lantern
    their_steps_are_heard
    a_best_time_that_is_none_is_not_believed"
ran "its marsh and its mountain are played from the first lantern to the gate, and a rotten plank gives way and is back" "
    the_marsh_is_crossed_on_planks_that_give_way
    the_mountain_is_climbed_under_the_boulders
    a_rotten_plank_holds_a_moment_sinks_and_is_back"
ran "a game's levels cook all or none, come in the order of their names, are chosen in its menu, and each opens in the editor" "
    a_level_in_a_folder_of_its_own_names_its_files_from_another
    further_levels_are_cooked_with_the_first_all_or_none
    a_folder_two_make_at_once_is_there_for_both
    levels_are_in_the_order_of_their_names_and_a_broken_one_is_said_at_once
    levels_the_player_came_to_can_be_gone_back_to_in_the_next_play_too
    a_level_the_player_chose_is_waited_for_and_begins_with_nothing_held
    a_level_that_does_not_open_leaves_the_one_that_is_played
    further_levels_are_found_by_their_names_and_gone_through_in_order
    a_further_level_is_opened_changed_in_its_own_file_and_followed_while_it_is_played"
ran "a spray run by the game is its emitter set by hand, and the yard's fountain costs one emitter a step" "
    a_spray_run_by_the_game_is_the_emitter_of_that_age_and_costs_only_its_numbers
    the_fountain_sprays_from_its_basin_and_costs_one_emitter_a_step"
ran "a material's surface function cooks to a stage a worker admits, a look set by the game is the stage set by hand, and the yard's toon ball costs no step a byte" "
    a_look_is_kept_for_a_material_the_index_has_once_and_never_under_a_skin
    a_finish_is_kept_for_a_material_once_with_textures_the_index_has_and_numbers_in_range
    a_levels_finish_is_the_finish_set_by_hand_and_no_plain_material
    a_materials_surface_function_cooks_to_a_stage_a_worker_admits
    a_stage_built_with_the_optimiser_is_admitted_too
    a_look_set_by_the_game_is_the_stage_set_by_hand_and_costs_only_its_numbers
    the_toon_ball_is_drawn_by_the_yards_own_stage_and_costs_no_step_a_byte"
ran "the yard lit by a lamp and a spot that casts shadows, with a steel orb, costs no step a byte" "
    the_lit_yard_has_its_lamp_its_spot_and_its_steel_orb_and_they_cost_no_step_a_byte"
ran "a pick finds the entity, the batch's row or the rig drawn there, and a worker is let send input a batch at a time" "
    a_pick_finds_the_entity_a_level_put_there_and_the_row_of_a_batch
    a_pick_finds_a_rig_where_its_pose_puts_it
    a_worker_is_let_send_one_batch_at_a_time_and_none_it_was_not_let"
ran "a game gets its scene from limend, its frames reach the window bound into its own, and a click there reaches it" "
    a_game_gets_its_scene_from_limend_and_its_frames_reach_the_bound_window"
ran "the game runs from its cooked bundle with the authoring files gone" "
    the_yard_runs_from_its_cooked_bundle_alone
    a_bundle_with_a_blob_missing_or_changed_does_not_open
    a_game_handed_its_scene_channel_runs_against_a_supervised_worker"
ran "a save is whole or refused, and the next play starts where the last left the ball" "
    a_save_reads_back_and_the_next_replaces_it_whole
    a_damaged_or_overlong_save_and_a_bad_name_are_refused
    the_next_play_starts_where_the_last_one_left_the_ball"
ran "the camera follows the ball, and the course is timed to its goal with the best time kept" "
    a_view_turned_to_a_target_looks_at_it_and_stays_level
    the_course_is_timed_to_its_goal_and_only_a_better_time_replaces_the_best"
ran "clips mix into one stream, and the ball landing is heard" "
    clips_sum_at_the_outputs_rate_and_silence_fills_the_rest
    the_sum_is_held_to_full_scale_and_voices_are_bounded
    a_clip_that_is_not_sound_is_refused
    the_ball_landing_is_heard_and_nothing_is_heard_before_it"
ran "a new project's level cooks without a remark, plays by the template's rules, and feels a value an editor changes in the next frame" "
    a_new_projects_level_cooks_and_plays_by_its_rules"

# A new project as its author has it: made, built and asked to Run by
# cargo-atrium alone, with an atrium-run that says what it was handed.
new_game() {
    new=$(mktemp -d "${TMPDIR:-/tmp}/ludus-new.XXXXXX")
    mkdir -p "$new/work" "$new/bin"
    cat >"$new/bin/atrium-run" <<'T'
#!/bin/sh
cd "$HOME/work/$1" && [ -x bin/new-game ] && [ -s assets/level/scene.ludus ] && [ -n "$(ls assets/level/assets)" ] && echo "run: $1"
T
    chmod +x "$new/bin/atrium-run"
    (
        CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
        export CARGO_HOME RUSTUP_HOME
        cd "$root/sdk" && cargo build --locked -q -p cargo-atrium &&
            cd "$new/work" && "$root/sdk/target/debug/cargo-atrium" atrium new new-game --template game --sdk-path "$root" &&
            cd new-game && HOME="$new" PATH="$new/bin:$PATH" "$root/sdk/target/debug/cargo-atrium" atrium run --release
    ) >"$log.new" 2>&1 || tail -20 "$log.new" >&2
    grep '^run: ' "$log.new"
    rm -rf "$new" "$log.new"
}
check "a new game project builds, its level is cooked, and Run is handed both" "run: new-game" "$(new_game)"

# What a game links. The names are the crates that read glTF, JSON, PNG and
# JPEG in the cooker, and a level's text; none may be in the runtime's or the game's tree, but
# for the JSON reader inside the system's own client libraries, which a game
# that asks limend for its scene links (see `json_users`).
parsers='gltf|gltf-json|serde_json|image|png|zune-jpeg|base64|ludus-level'
links() {
    (cd "$root/$1" && cargo tree --locked -e normal --prefix none 2>/dev/null) |
        awk '{ print $1 }' | sort -u | grep -c -x -E "$parsers" || true
}
# Who uses the JSON reader in a tree: its direct dependents, one a line.
json_users() {
    (cd "$root/$1" && cargo tree --locked -e normal --prefix none --depth 1 -i serde_json 2>/dev/null) |
        awk 'NR > 1 { print $1 }' | sort -u | tr '\n' ' '
}
parsers_all=$parsers
parsers='gltf|gltf-json|image|png|zune-jpeg|base64|ludus-level'
found=0
for crate in ludus-scene ludus ludus-yard lamplighter; do
    found=$((found + $(links "$crate")))
done
check "the runtime and the game link no parser of an authoring format, a level's among them" 0 "$found"
check "the scene client links no JSON reader at all" "" "$(json_users ludus-scene)"
check "the game's only JSON reader is the system's own, for its launch and address wires" \
    "navigator-control portcullis-ipc " "$(json_users ludus-yard)"
parsers=$parsers_all
# The same probe on the cooker, which links every one of them.
check "the probe finds all eight parsers in the cooker" 8 "$(links ludus-cook)"
gate_end
