#!/bin/sh
# peregrinus-e2e-runner.sh — Opaque-box 4-tier E2E suite runner for Peregrinus
# Native Scenegraph, Atrium Look-and-Feel, Custom Canvas & GTK4 GSK (F11: 129 tests).
#
# Usage:
#   sh scripts/peregrinus-e2e-runner.sh [--tier 1|2|3|4|all] [--compile-only] [-h|--help]

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MANIFEST="$ROOT/peregrinus/e2e-scenegraph/Cargo.toml"

TIER="all"
COMPILE_ONLY=0

usage() {
    cat <<'EOF'
Usage: sh scripts/peregrinus-e2e-runner.sh [OPTIONS]

Run the opaque-box 4-tier E2E suite for Peregrinus Native Scenegraph & GTK4 GSK (F11, 129 tests).

Options:
  --tier 1|2|3|4|all   Select tier to run sequentially (default: all)
  --compile-only       Only verify -D warnings compilation (--no-run)
  -h, --help           Show this help and exit 0
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --tier)
            if [ "$#" -lt 2 ]; then
                printf '%s: --tier requires an argument (1|2|3|4|all)\n' "$0" >&2
                exit 2
            fi
            TIER="$2"
            shift
            ;;
        --tier=*)
            TIER="${1#--tier=}"
            ;;
        --compile-only)
            COMPILE_ONLY=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf '%s: unknown argument: %s\n' "$0" "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

case "$TIER" in
    1|2|3|4|all) ;;
    *)
        printf '%s: invalid --tier value: %s (expected 1|2|3|4|all)\n' "$0" "$TIER" >&2
        exit 2
        ;;
esac

. "$ROOT/scripts/lib/gate.sh"

# Compute dynamic expected check count before gate_begin.
# 1 check for compile (-D warnings --no-run), plus 2 checks per selected tier
# (exit status + passed-count >= minimum threshold) when not --compile-only.
EXPECT=1
if [ "$COMPILE_ONLY" -eq 0 ]; then
    if [ "$TIER" = "all" ]; then
        EXPECT=$((EXPECT + 8))
    else
        EXPECT=$((EXPECT + 2))
    fi
fi

TMP_LOG="$(mktemp "${TMPDIR:-/tmp}/peregrinus-e2e.XXXXXX")"
cleanup() {
    rm -f "$TMP_LOG"
}
trap cleanup EXIT HUP INT TERM

gate_begin peregrinus-e2e "$EXPECT"

printf '==> Compiling peregrinus-e2e-scenegraph with RUSTFLAGS="-D warnings"\n'
if RUSTFLAGS="-D warnings" cargo test --manifest-path "$MANIFEST" --no-run >"$TMP_LOG" 2>&1; then
    ok "compile peregrinus-e2e-scenegraph (-D warnings, 0 errors)"
else
    cat "$TMP_LOG" >&2
    bad "compile peregrinus-e2e-scenegraph failed"
fi

run_tier() {
    tier_label="$1"
    test_target="$2"
    min_passed="$3"

    printf '==> Running %s (%s, min_passed=%s)\n' "$tier_label" "$test_target" "$min_passed"
    if RUSTFLAGS="-D warnings" cargo test --manifest-path "$MANIFEST" --test "$test_target" >"$TMP_LOG" 2>&1; then
        ok "$tier_label ($test_target) exited 0"
    else
        cat "$TMP_LOG" >&2
        bad "$tier_label ($test_target) failed"
    fi

    # Parse `test result: ok. N passed; M failed; K ignored; ... F filtered out;` safely.
    summary_line="$(grep '^test result: ' "$TMP_LOG" | tail -n 1 || true)"
    passed="$(printf '%s\n' "$summary_line" | sed -n 's/^test result: [^.]*\. \([0-9][0-9]*\) passed;.*/\1/p')"
    failed="$(printf '%s\n' "$summary_line" | sed -n 's/.*; \([0-9][0-9]*\) failed;.*/\1/p')"
    ignored="$(printf '%s\n' "$summary_line" | sed -n 's/.*; \([0-9][0-9]*\) ignored;.*/\1/p')"
    filtered="$(printf '%s\n' "$summary_line" | sed -n 's/.*; \([0-9][0-9]*\) filtered out.*/\1/p')"
    status_ok=0
    case "$summary_line" in
        "test result: ok. "*) status_ok=1 ;;
    esac

    if [ "$status_ok" -eq 1 ] && [ -n "$passed" ] && [ -n "$failed" ] && [ -n "$ignored" ] && [ -n "$filtered" ] \
        && [ "$passed" -ge "$min_passed" ] && [ "$failed" -eq 0 ] && [ "$ignored" -eq 0 ] && [ "$filtered" -eq 0 ]; then
        ok "$tier_label count reconciled ($passed passed >= $min_passed, 0 failed, 0 ignored, 0 filtered)"
    else
        bad "$tier_label count check failed (status_ok=$status_ok passed=${passed:-missing} min=$min_passed failed=${failed:-missing} ignored=${ignored:-missing} filtered=${filtered:-missing}; summary=[$summary_line])"
    fi
}

MIN_T1=51
MIN_T2=51
MIN_T3=15
MIN_T4=12

if [ "$COMPILE_ONLY" -eq 0 ]; then
    case "$TIER" in
        1)
            run_tier "tier1" "tier1_features" "$MIN_T1"
            ;;
        2)
            run_tier "tier2" "tier2_boundaries" "$MIN_T2"
            ;;
        3)
            run_tier "tier3" "tier3_pairwise" "$MIN_T3"
            ;;
        4)
            run_tier "tier4" "tier4_scenarios" "$MIN_T4"
            ;;
        all)
            run_tier "tier1" "tier1_features" "$MIN_T1"
            run_tier "tier2" "tier2_boundaries" "$MIN_T2"
            run_tier "tier3" "tier3_pairwise" "$MIN_T3"
            run_tier "tier4" "tier4_scenarios" "$MIN_T4"
            ;;
    esac
fi

gate_end
rc=$?
exit "$rc"
