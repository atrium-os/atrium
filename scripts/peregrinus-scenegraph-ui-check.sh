#!/bin/sh
# peregrinus-scenegraph-ui-check.sh — Atrium Scenegraph UI parity & wire gate (M3 / F10b).
#
# Verifies:
#   - Pergola Atrium Light/Dark token parity, §14/§17 control metrics, WCAG floors,
#     exhaustive IEC 61966-2-1 sRGB->linear parity, and zero #0078D7 regression.
#   - Peregrinus Bridge Scene v2 UI acceptance tests across all 6 required scenes
#     (rounded buttons, keyboard-only focus ring, textbox + 1.5px caret, live
#     Light->Dark appearance switch, anchored popup menu, hybrid vector+TEXTURE_XF).
#   - Full peregrinus-bridge regression suite under RUSTFLAGS="-D warnings" with
#     strict test-name and test-count reconciliation.
#   - Optional opt-in headless frescod PNG rendering check when FRESCOD_BIN or
#     --frescod PATH is provided (not built by default because frescod depends on
#     FreeBSD-only EventWatch/kqueue).
#
# Usage:
#   sh scripts/peregrinus-scenegraph-ui-check.sh
#   FRESCOD_BIN=/path/to/frescod sh scripts/peregrinus-scenegraph-ui-check.sh
#   sh scripts/peregrinus-scenegraph-ui-check.sh --frescod /path/to/frescod

set -u

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
SCRIPT_PATH="$SCRIPT_DIR/$(basename -- "$0")"
ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"

# shellcheck source=scripts/lib/gate.sh
. "$ROOT/scripts/lib/gate.sh"

usage() {
    cat <<'EOF'
Usage: sh scripts/peregrinus-scenegraph-ui-check.sh [OPTIONS]

Options:
  --frescod PATH    Run optional headless frescod PNG verification using PATH
                    (same as setting FRESCOD_BIN=PATH).
  -h, --help        Show this help and exit 0.
EOF
}

FRESCOD_BIN="${FRESCOD_BIN:-}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --frescod)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                printf 'error: --frescod requires a non-empty PATH argument\n' >&2
                usage >&2
                exit 2
            fi
            FRESCOD_BIN="$2"
            shift 2
            ;;
        --frescod=*)
            _frescod_val="${1#--frescod=}"
            if [ -z "$_frescod_val" ]; then
                printf 'error: --frescod= requires a non-empty PATH argument\n' >&2
                usage >&2
                exit 2
            fi
            FRESCOD_BIN="$_frescod_val"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'error: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

MOCK_GUEST_TIMEOUT_S="${MOCK_GUEST_TIMEOUT_S:-30}"
case "$MOCK_GUEST_TIMEOUT_S" in
    ''|*[!0-9]*|0*|????*)
        printf 'error: MOCK_GUEST_TIMEOUT_S must be a positive integer (1..300)\n' >&2
        exit 2
        ;;
esac
if [ "$MOCK_GUEST_TIMEOUT_S" -lt 1 ] || [ "$MOCK_GUEST_TIMEOUT_S" -gt 300 ]; then
    printf 'error: MOCK_GUEST_TIMEOUT_S must be between 1 and 300\n' >&2
    exit 2
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/peregrinus-scenegraph-ui.XXXXXX")" || exit 1
FRESCOD_PID=""
MOCK_GUEST_PID=""

kill_pid_bounded() {
    _pid="$1"
    if [ -z "$_pid" ]; then
        return 0
    fi
    kill "$_pid" 2>/dev/null || true
    _i=0
    while [ "$_i" -lt 20 ] && kill -0 "$_pid" 2>/dev/null; do
        sleep 0.1
        _i=$((_i + 1))
    done
    kill -9 "$_pid" 2>/dev/null || true
    wait "$_pid" 2>/dev/null || true
}

cleanup() {
    _mg="$MOCK_GUEST_PID"
    MOCK_GUEST_PID=""
    kill_pid_bounded "$_mg"
    _fp="$FRESCOD_PID"
    FRESCOD_PID=""
    kill_pid_bounded "$_fp"
    _td="$TMP_DIR"
    TMP_DIR=""
    if [ -n "$_td" ] && [ -d "$_td" ]; then
        rm -rf "$_td"
    fi
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

dump_log_tail() {
    _log="$1"
    if [ -f "$_log" ]; then
        printf -- '--- tail of %s ---\n' "$_log" >&2
        tail -n 40 "$_log" >&2
        printf -- '--- end tail ---\n' >&2
    fi
}

# Reconcile cargo test output: every `test result:` line must report `ok.`,
# failed == 0, ignored == 0, filtered == 0, passed >= MIN_PASSED, AND the exact
# count of `^test .+ \.\.\. ok$` lines must equal the summed `passed` count.
reconcile_cargo_log() {
    _log="$1"
    _min_passed="$2"
    _min_summaries="$3"
    awk -v min_p="$_min_passed" -v min_s="$_min_summaries" '
        /^test .+ \.\.\. ok$/ { ok_lines++ }
        /^test result: / {
            summaries++
            if ($3 != "ok.") bad_status++
            for (i = 1; i <= NF; i++) {
                if ($i ~ /^passed;?$/) passed += $(i - 1)
                else if ($i ~ /^failed;?$/) failed += $(i - 1)
                else if ($i ~ /^ignored;?$/) ignored += $(i - 1)
                else if ($i ~ /^filtered$/) filtered += $(i - 1)
            }
        }
        END {
            printf "summaries=%d ok_lines=%d passed=%d failed=%d ignored=%d filtered=%d bad_status=%d\n",
                summaries, ok_lines, passed, failed, ignored, filtered, bad_status
            if (summaries < min_s || bad_status != 0 || failed != 0 || ignored != 0 || filtered != 0 || passed < min_p || ok_lines != passed) {
                exit 1
            }
            exit 0
        }
    ' "$_log"
}

require_test_ok() {
    _log="$1"
    _test_name="$2"
    _label="$3"
    _suite_ok="$4"
    if [ "$_suite_ok" -ne 1 ]; then
        bad "$_label: scenegraph_ui_tests suite did not pass cleanly"
        return 1
    fi
    if grep -Eq "^test (.*::)?${_test_name} \.\.\. ok$" "$_log"; then
        ok "$_label ($_test_name)"
        return 0
    else
        bad "$_label: missing passing test $_test_name"
        return 1
    fi
}

EXPECT=11
if [ -n "$FRESCOD_BIN" ]; then
    EXPECT=14
fi

gate_begin peregrinus-scenegraph-ui "$EXPECT"

if [ -n "$FRESCOD_BIN" ]; then
    if [ ! -f "$FRESCOD_BIN" ] || [ ! -x "$FRESCOD_BIN" ]; then
        gate_abort "FRESCOD_BIN is not an executable file: $FRESCOD_BIN"
    fi
    if ! python3 -c 'import PIL' 2>/dev/null; then
        gate_abort "python3 with Pillow (PIL) is required for headless frescod PNG verification"
    fi
else
    printf 'note: FRESCOD_BIN not set; running host mock-frescod wire gate only (frescod does not compile on Linux due to FreeBSD-only EventWatch)\n'
fi

# Check 1: Self POSIX-sh syntax check.
SYNTAX_LOG="$TMP_DIR/syntax.log"
if sh -n "$SCRIPT_PATH" >"$SYNTAX_LOG" 2>&1; then
    ok "POSIX sh syntax check (sh -n)"
else
    bad "POSIX sh syntax check failed"
    dump_log_tail "$SYNTAX_LOG"
fi

# Check 2: Compile pergola atrium_token_parity under -D warnings.
PERGOLA_BUILD_LOG="$TMP_DIR/pergola-build.log"
if RUSTFLAGS="-D warnings" cargo test \
    --manifest-path "$ROOT/pergola/Cargo.toml" \
    --test atrium_token_parity \
    --no-run >"$PERGOLA_BUILD_LOG" 2>&1; then
    ok "pergola atrium_token_parity compiles cleanly (-D warnings)"
else
    bad "pergola atrium_token_parity failed to compile (-D warnings)"
    dump_log_tail "$PERGOLA_BUILD_LOG"
fi

# Check 3: Run pergola atrium_token_parity and reconcile all 7 parity tests.
PERGOLA_RUN_LOG="$TMP_DIR/pergola-parity.log"
if RUSTFLAGS="-D warnings" cargo test \
    --manifest-path "$ROOT/pergola/Cargo.toml" \
    --test atrium_token_parity >"$PERGOLA_RUN_LOG" 2>&1; then
    PARITY_SUMMARY="$(reconcile_cargo_log "$PERGOLA_RUN_LOG" 7 1)"
    PARITY_RC=$?
    PARITY_NAMES_OK=1
    for _t in \
        all_37_semantic_tokens_match_canonical_light_and_dark_values \
        semantic_token_list_is_exhaustive \
        all_palette_ramps_and_shell_tokens_match_canonical_hex \
        section_14_and_17_control_metrics_match_visual_language \
        iec_61966_2_1_srgb_to_linear_exact_bit_parity_all_256_values \
        wcag_contrast_floor_holds_in_light_and_dark \
        zero_tech_blue_regression_and_warm_bronze_accent_invariant
    do
        if ! grep -Eq "^test (.*::)?${_t} \.\.\. ok$" "$PERGOLA_RUN_LOG"; then
            PARITY_NAMES_OK=0
            printf '  missing pergola parity test: %s\n' "$_t" >&2
        fi
    done
    if [ "$PARITY_RC" -eq 0 ] && [ "$PARITY_NAMES_OK" -eq 1 ]; then
        ok "pergola atrium_token_parity reconciled ($PARITY_SUMMARY)"
    else
        bad "pergola atrium_token_parity reconciliation failed ($PARITY_SUMMARY)"
        dump_log_tail "$PERGOLA_RUN_LOG"
    fi
else
    bad "pergola atrium_token_parity execution failed"
    dump_log_tail "$PERGOLA_RUN_LOG"
fi

# Check 4: Compile peregrinus-bridge (all targets) under -D warnings.
BRIDGE_BUILD_LOG="$TMP_DIR/bridge-build.log"
if RUSTFLAGS="-D warnings" cargo test \
    --manifest-path "$ROOT/peregrinus/peregrinus-bridge/Cargo.toml" \
    --no-run >"$BRIDGE_BUILD_LOG" 2>&1; then
    ok "peregrinus-bridge compiles cleanly (-D warnings)"
else
    bad "peregrinus-bridge failed to compile (-D warnings)"
    dump_log_tail "$BRIDGE_BUILD_LOG"
fi

# Checks 5-10: Run scenegraph_ui_tests once, reconcile all 9 tests, and verify
# each of the 6 canonical acceptance scenes individually.
SCENE_LOG="$TMP_DIR/scenegraph-ui.log"
SCENE_SUITE_OK=0
if RUSTFLAGS="-D warnings" cargo test \
    --manifest-path "$ROOT/peregrinus/peregrinus-bridge/Cargo.toml" \
    --test scenegraph_ui_tests >"$SCENE_LOG" 2>&1; then
    SCENE_SUMMARY="$(reconcile_cargo_log "$SCENE_LOG" 9 1)"
    SCENE_RC=$?
    EXTRA_OK=1
    for _t in \
        scenegraph_ui_full_six_scene_end_to_end_session \
        scenegraph_ui_serve_fen1_stream_v2_single_pass_smoke \
        srgb_to_linear_iec_61966_2_1_exhaustive_256_bytes_and_pergola_parity
    do
        if ! grep -Eq "^test (.*::)?${_t} \.\.\. ok$" "$SCENE_LOG"; then
            EXTRA_OK=0
            printf '  missing scenegraph_ui_tests test: %s\n' "$_t" >&2
        fi
    done
    if [ "$SCENE_RC" -eq 0 ] && [ "$EXTRA_OK" -eq 1 ]; then
        SCENE_SUITE_OK=1
    else
        printf '  scenegraph_ui_tests reconciliation failed: %s\n' "$SCENE_SUMMARY" >&2
        dump_log_tail "$SCENE_LOG"
    fi
else
    dump_log_tail "$SCENE_LOG"
fi

require_test_ok "$SCENE_LOG" "scene_1_rounded_buttons_atrium_light" \
    "Scene 1: rounded buttons (Atrium Light, <= 1 CTA, zero #0078D7)" "$SCENE_SUITE_OK"
require_test_ok "$SCENE_LOG" "scene_2_keyboard_only_focus_ring" \
    "Scene 2: keyboard-only focus ring (suppressed on pointer)" "$SCENE_SUITE_OK"
require_test_ok "$SCENE_LOG" "scene_3_textbox_caret_and_text_run" \
    "Scene 3: textbox + 1.5px accent_fg caret + TEXT_RUN" "$SCENE_SUITE_OK"
require_test_ok "$SCENE_LOG" "scene_4_live_light_to_dark_appearance_switch" \
    "Scene 4: live Light -> Dark appearance switch" "$SCENE_SUITE_OK"
require_test_ok "$SCENE_LOG" "scene_5_anchored_popup_menu" \
    "Scene 5: anchored popup menu + HiDPI + default_window preservation" "$SCENE_SUITE_OK"
require_test_ok "$SCENE_LOG" "scene_6_hybrid_vector_and_texture_xf_fallback" \
    "Scene 6: hybrid vector + NODE_SET_TEXTURE_XF UV-slice Z-order" "$SCENE_SUITE_OK"

# Check 11: Full peregrinus-bridge suite reconciled (>= 58 passed, 0 failed/ignored/filtered).
BRIDGE_FULL_LOG="$TMP_DIR/bridge-full.log"
if RUSTFLAGS="-D warnings" cargo test \
    --manifest-path "$ROOT/peregrinus/peregrinus-bridge/Cargo.toml" >"$BRIDGE_FULL_LOG" 2>&1; then
    FULL_SUMMARY="$(reconcile_cargo_log "$BRIDGE_FULL_LOG" 58 5)"
    FULL_RC=$?
    if [ "$FULL_RC" -eq 0 ]; then
        ok "peregrinus-bridge full test suite reconciled ($FULL_SUMMARY)"
    else
        bad "peregrinus-bridge full test suite reconciliation failed ($FULL_SUMMARY)"
        dump_log_tail "$BRIDGE_FULL_LOG"
    fi
else
    bad "peregrinus-bridge full test suite execution failed"
    dump_log_tail "$BRIDGE_FULL_LOG"
fi

# Checks 12-14 (optional opt-in): Real headless frescod PNG rendering verification.
if [ -n "$FRESCOD_BIN" ]; then
    FRESCOD_SOCK_PATH="$TMP_DIR/fresco.sock"
    FRESCOD_WM_SOCK_PATH="$TMP_DIR/wm.sock"
    FRESCOD_PNG_PREFIX="$TMP_DIR/screen"
    FRESCOD_LOG="$TMP_DIR/frescod.log"

    FRESCOD_SPLIT=0 \
    FRESCOD_RENDERER=compute \
    FRESCOD_HEADLESS_PNG="$FRESCOD_PNG_PREFIX" \
    FRESCOD_SOCK="$FRESCOD_SOCK_PATH" \
    FRESCOD_WM_SOCK="$FRESCOD_WM_SOCK_PATH" \
    ATRIUM_FONT_PATH="$ROOT/fonts/ibm-plex:$ROOT/fonts/phosphor" \
        "$FRESCOD_BIN" >"$FRESCOD_LOG" 2>&1 &
    FRESCOD_PID=$!

    SOCK_READY=0
    _w=0
    while [ "$_w" -lt 100 ]; do
        if ! kill -0 "$FRESCOD_PID" 2>/dev/null; then
            break
        fi
        if [ -S "$FRESCOD_SOCK_PATH" ]; then
            SOCK_READY=1
            break
        fi
        sleep 0.1
        _w=$((_w + 1))
    done

    if [ "$SOCK_READY" -eq 1 ]; then
        ok "headless frescod started and bound $FRESCOD_SOCK_PATH"
    else
        bad "headless frescod failed to bind $FRESCOD_SOCK_PATH within 10s"
        dump_log_tail "$FRESCOD_LOG"
    fi

    # Check 13: Drive peregrinus-mock-guest showcase against headless frescod
    # with a bounded runtime timeout so a hung frescod cannot stall the gate.
    MOCK_TOML="$TMP_DIR/peregrinus.toml"
    cat >"$MOCK_TOML" <<'EOF'
schema = 1
target = "windows-x86_64"
mode = "gui"
entrypoint = "mock-scenegraph-ui.exe"
EOF

    MOCK_BUILD_LOG="$TMP_DIR/mock-guest-build.log"
    MOCK_RUN_LOG="$TMP_DIR/mock-guest.log"
    if [ "$SOCK_READY" -eq 0 ]; then
        bad "peregrinus-mock-guest scenegraph_ui showcase skipped: frescod socket never became ready"
    else
        _bridge_target="${CARGO_TARGET_DIR:-$ROOT/peregrinus/peregrinus-bridge/target}"
        MOCK_GUEST_BIN="$_bridge_target/debug/peregrinus-mock-guest"
        if RUSTFLAGS="-D warnings" cargo build --quiet \
            --manifest-path "$ROOT/peregrinus/peregrinus-bridge/Cargo.toml" \
            --bin peregrinus-mock-guest >"$MOCK_BUILD_LOG" 2>&1 \
            && [ -f "$MOCK_GUEST_BIN" ] && [ -x "$MOCK_GUEST_BIN" ]; then
            MOCK_TIMED_OUT=0
            MOCK_RC=1
            if command -v timeout >/dev/null 2>&1; then
                FRESCO_SOCKET="$FRESCOD_SOCK_PATH" \
                PEREGRINUS_MOCK_SCENARIO=scenegraph_ui \
                PEREGRINUS_MOCK_HOLD_MS=400 \
                    timeout -k 2 "$MOCK_GUEST_TIMEOUT_S" \
                    "$MOCK_GUEST_BIN" "$MOCK_TOML" >"$MOCK_RUN_LOG" 2>&1 &
                MOCK_GUEST_PID=$!
                wait "$MOCK_GUEST_PID"
                MOCK_RC=$?
                MOCK_GUEST_PID=""
                if [ "$MOCK_RC" -eq 124 ] || [ "$MOCK_RC" -eq 137 ]; then
                    MOCK_TIMED_OUT=1
                fi
            else
                FRESCO_SOCKET="$FRESCOD_SOCK_PATH" \
                PEREGRINUS_MOCK_SCENARIO=scenegraph_ui \
                PEREGRINUS_MOCK_HOLD_MS=400 \
                    "$MOCK_GUEST_BIN" "$MOCK_TOML" >"$MOCK_RUN_LOG" 2>&1 &
                MOCK_GUEST_PID=$!
                _mt=0
                _max_ticks=$((MOCK_GUEST_TIMEOUT_S * 10))
                while kill -0 "$MOCK_GUEST_PID" 2>/dev/null; do
                    if [ "$_mt" -ge "$_max_ticks" ]; then
                        MOCK_TIMED_OUT=1
                        _mg_kill="$MOCK_GUEST_PID"
                        MOCK_GUEST_PID=""
                        kill_pid_bounded "$_mg_kill"
                        break
                    fi
                    sleep 0.1
                    _mt=$((_mt + 1))
                done
                if [ "$MOCK_TIMED_OUT" -eq 0 ]; then
                    wait "$MOCK_GUEST_PID"
                    MOCK_RC=$?
                    MOCK_GUEST_PID=""
                fi
            fi

            if [ "$MOCK_TIMED_OUT" -eq 1 ]; then
                bad "peregrinus-mock-guest scenegraph_ui showcase timed out after ${MOCK_GUEST_TIMEOUT_S}s against headless frescod"
                dump_log_tail "$MOCK_RUN_LOG"
                dump_log_tail "$FRESCOD_LOG"
            elif [ "$MOCK_RC" -eq 0 ]; then
                ok "peregrinus-mock-guest scenegraph_ui showcase completed against headless frescod"
            else
                bad "peregrinus-mock-guest scenegraph_ui showcase failed against headless frescod (rc=$MOCK_RC)"
                dump_log_tail "$MOCK_RUN_LOG"
                dump_log_tail "$FRESCOD_LOG"
            fi
        else
            bad "peregrinus-mock-guest binary build failed before headless frescod showcase"
            dump_log_tail "$MOCK_BUILD_LOG"
        fi
    fi

    # Check 14: Verify rendered screen.png via Pillow.
    PNG_PATH="${FRESCOD_PNG_PREFIX}.png"
    PNG_CHECK_LOG="$TMP_DIR/png-check.log"
    if [ "$SOCK_READY" -eq 0 ]; then
        bad "headless frescod PNG verification skipped: frescod socket never became ready"
    else
        PNG_READY=0
        _p=0
        while [ "$_p" -lt 50 ]; do
            if [ -s "$PNG_PATH" ]; then
                PNG_READY=1
                break
            fi
            sleep 0.1
            _p=$((_p + 1))
        done

        if [ "$PNG_READY" -eq 1 ] && python3 - "$PNG_PATH" >"$PNG_CHECK_LOG" 2>&1 <<'PYEOF'
import sys
from PIL import Image

path = sys.argv[1]
img = Image.open(path).convert("RGB")
w, h = img.size
if w < 640 or h < 480:
    raise SystemExit(f"unexpected PNG dimensions: {w}x{h}")

color_counts = img.getcolors(maxcolors=w * h)
if color_counts is None:
    raise SystemExit(f"failed to enumerate RGB colors for {w}x{h} image")
unique_colors = {rgb for (_count, rgb) in color_counts}
if len(unique_colors) < 4:
    raise SystemExit(f"rendered PNG looks blank/flat: only {len(unique_colors)} unique RGB colors")

# Verify zero Windows #0078D7 tech-blue pixels and presence of Atrium warm bronze or canvas tones.
has_win_blue = any(r < 12 and abs(g - 0x78) < 12 and abs(b - 0xD7) < 12 for (r, g, b) in unique_colors)
if has_win_blue:
    raise SystemExit("rendered PNG contains forbidden Windows #0078D7 tech-blue")

has_bronze = any(r > g and g > b and r >= 110 and b <= 100 for (r, g, b) in unique_colors)
if not has_bronze:
    raise SystemExit("rendered PNG missing expected Atrium warm amber-bronze accent pixels")

print(f"verified {path}: {w}x{h}, {len(unique_colors)} unique colors, bronze present, zero #0078D7")
PYEOF
        then
            ok "headless frescod PNG verified ($(cat "$PNG_CHECK_LOG"))"
        else
            bad "headless frescod PNG verification failed for $PNG_PATH"
            dump_log_tail "$PNG_CHECK_LOG"
            dump_log_tail "$FRESCOD_LOG"
        fi
    fi
fi

gate_end
rc=$?
exit "$rc"
