#!/bin/sh
# Top-level runner for the Atrium Stage 1 opaque-box 4-tier E2E test suite.
#
# Usage:
#   sh scripts/stage1-e2e/run.sh --tier <1|2|3|4|all> [--evidence <dir>] [--verbose]
#   sh scripts/stage1-e2e/run.sh --self-check [--verbose]

set -eu

E2E_DIR=$(cd "$(dirname "$0")" && pwd)
E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)

. "$E2E_ROOT/scripts/lib/gate.sh"
. "$E2E_DIR/lib/common.sh"

usage() {
    cat >&2 <<'EOF'
Usage:
  sh scripts/stage1-e2e/run.sh --tier <1|2|3|4|all> [--evidence <dir>] [--verbose]
  sh scripts/stage1-e2e/run.sh --self-check [--verbose]
EOF
}

mode=""
tier=""
evidence=""
verbose=0

while [ $# -gt 0 ]; do
    case "$1" in
        --tier)
            if [ $# -lt 2 ]; then
                printf 'error: --tier requires an argument\n' >&2
                usage
                exit 2
            fi
            if [ -n "$mode" ]; then
                printf 'error: specify only one of --tier or --self-check\n' >&2
                usage
                exit 2
            fi
            mode="tier"
            tier=$2
            shift 2
            ;;
        --self-check)
            if [ -n "$mode" ]; then
                printf 'error: specify only one of --tier or --self-check\n' >&2
                usage
                exit 2
            fi
            mode="self-check"
            shift
            ;;
        --evidence)
            if [ $# -lt 2 ] || [ -z "$2" ]; then
                printf 'error: --evidence requires a non-empty directory argument\n' >&2
                usage
                exit 2
            fi
            evidence=$2
            shift 2
            ;;
        --verbose)
            verbose=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'error: unknown argument: %s\n' "$1" >&2
            usage
            exit 2
            ;;
    esac
done

if [ -z "$mode" ]; then
    printf 'error: missing required mode (--tier <1|2|3|4|all> or --self-check)\n' >&2
    usage
    exit 2
fi

if [ "$mode" = "tier" ]; then
    case "$tier" in
        1|2|3|4|all) ;;
        *)
            printf 'error: invalid --tier value: %s (expected 1, 2, 3, 4, or all)\n' "$tier" >&2
            usage
            exit 2
            ;;
    esac
fi

if [ -n "$evidence" ]; then
    mkdir -p "$evidence"
    STAGE1_E2E_EVIDENCE=$(cd "$evidence" && pwd)
    export STAGE1_E2E_EVIDENCE
fi
STAGE1_E2E_VERBOSE=$verbose
export STAGE1_E2E_VERBOSE

tier_script_for() {
    case "$1" in
        1) printf '%s\n' "$E2E_DIR/tier1_features.sh" ;;
        2) printf '%s\n' "$E2E_DIR/tier2_boundaries.sh" ;;
        3) printf '%s\n' "$E2E_DIR/tier3_combinations.sh" ;;
        4) printf '%s\n' "$E2E_DIR/tier4_workloads.sh" ;;
        *) return 1 ;;
    esac
}

tier_expect_for() {
    case "$1" in
        1) printf '36\n' ;;
        2) printf '38\n' ;;
        3) printf '14\n' ;;
        4) printf '12\n' ;;
        *) return 1 ;;
    esac
}

# Execute one tier script in an isolated child POSIX sh process, capturing its
# combined output to a file, printing it on completion, and verifying BOTH
# exit code 0 AND the exact gate summary line.
run_single_tier() {
    _t=$1
    _script=$(tier_script_for "$_t")
    _expect=$(tier_expect_for "$_t")
    _gate="stage1-e2e-tier$_t"
    _out="$E2E_WORK/tier${_t}.out"

    if [ ! -f "$_script" ]; then
        printf 'error: missing tier script: %s\n' "$_script" >&2
        return 1
    fi

    _rc=0
    if sh "$_script" >"$_out" 2>&1; then
        _rc=0
    else
        _rc=$?
    fi
    cat "$_out"
    if [ -n "${STAGE1_E2E_EVIDENCE:-}" ]; then
        cp "$_out" "$STAGE1_E2E_EVIDENCE/tier${_t}.summary.log" 2>/dev/null || true
    fi

    if [ "$_rc" -ne 0 ]; then
        printf 'runner: %s exited non-zero (rc=%d)\n' "$_gate" "$_rc" >&2
        return "$_rc"
    fi
    if ! e2e_verify_gate_output "$_out" "$_gate" "$_expect"; then
        printf 'runner: %s exited 0 but failed gate summary reconciliation (expected >= %s ok, 0 failed)\n' "$_gate" "$_expect" >&2
        return 1
    fi
    return 0
}

run_self_check() {
    e2e_setup_tier_trap
    gate_begin stage1-e2e-self-check 14

    # SC-01: File count invariant (exact 7 regular files <= 8 cap) + executable bits.
    _sc1_ok=0
    _file_count=$(find "$E2E_DIR" -type f ! -path '*/__pycache__/*' | wc -l | tr -d ' ')
    if [ "$_file_count" -eq 7 ] &&
       [ -x "$E2E_DIR/run.sh" ] &&
       [ -f "$E2E_DIR/lib/common.sh" ] &&
       [ -x "$E2E_DIR/lib/wire_probe.py" ] &&
       [ -x "$E2E_DIR/tier1_features.sh" ] &&
       [ -x "$E2E_DIR/tier2_boundaries.sh" ] &&
       [ -x "$E2E_DIR/tier3_combinations.sh" ] &&
       [ -x "$E2E_DIR/tier4_workloads.sh" ]; then
        _sc1_ok=1
    fi
    if [ "$_sc1_ok" -eq 1 ]; then
        ok "SC-01: file count is 7 (<= 8 cap) and permissions verified"
    else
        bad "SC-01: expected 7 regular files with +x runners, found count=$_file_count"
    fi

    # SC-02: POSIX sh -n syntax check on all 6 .sh files.
    _sc2_fail=""
    for _sf in run.sh lib/common.sh tier1_features.sh tier2_boundaries.sh tier3_combinations.sh tier4_workloads.sh; do
        if ! sh -n "$E2E_DIR/$_sf" 2>"$E2E_WORK/shn.err"; then
            _sc2_fail="$_sc2_fail $_sf"
        fi
    done
    if [ -z "$_sc2_fail" ]; then
        ok "SC-02: sh -n POSIX syntax check passed on all 6 .sh files"
    else
        bad "SC-02: sh -n failed on:$_sc2_fail"
    fi

    # SC-03: python3 -m py_compile on wire_probe.py (without writing __pycache__ into repo).
    if PYTHONPYCACHEPREFIX="$E2E_WORK/pycache" python3 -m py_compile "$E2E_DIR/lib/wire_probe.py" 2>"$E2E_WORK/pyc.err"; then
        ok "SC-03: python3 -m py_compile passed on lib/wire_probe.py"
    else
        _h=$(e2e_log_hint "$E2E_WORK/pyc.err")
        bad "SC-03: py_compile failed (${_h:-empty log})"
    fi

    # SC-04: Every tier*.sh sources scripts/lib/gate.sh, invokes exact gate_begin, ends with gate_end.
    _sc4_fail=""
    for _t in 1 2 3 4; do
        _ts=$(tier_script_for "$_t")
        _ex=$(tier_expect_for "$_t")
        if ! grep -q 'scripts/lib/gate\.sh' "$_ts"; then
            _sc4_fail="$_sc4_fail tier${_t}:no-gate.sh"
        fi
        if ! grep -q "^gate_begin stage1-e2e-tier${_t} ${_ex}\$" "$_ts"; then
            _sc4_fail="$_sc4_fail tier${_t}:bad-gate_begin"
        fi
        _last=$(awk 'NF { line = $0 } END { print line }' "$_ts")
        if [ "$_last" != "gate_end" ]; then
            _sc4_fail="$_sc4_fail tier${_t}:no-trailing-gate_end"
        fi
    done
    if [ -z "$_sc4_fail" ]; then
        ok "SC-04: all 4 tier scripts source gate.sh, declare exact gate_begin (36/38/14/12), end with gate_end"
    else
        bad "SC-04: gate contract violations:$_sc4_fail"
    fi

    # SC-05: Static check-ID reconciliation (# CHECK: T{1..4}-...) matches declared gate_begin counts.
    _sc5_fail=""
    for _t in 1 2 3 4; do
        _ts=$(tier_script_for "$_t")
        _ex=$(tier_expect_for "$_t")
        _cnt=$(grep -E "^# CHECK: T${_t}-[A-Z0-9-]+\$" "$_ts" | sort -u | wc -l | tr -d ' ')
        if [ "$_cnt" -ne "$_ex" ]; then
            _sc5_fail="$_sc5_fail tier${_t}:got=${_cnt}/expect=${_ex}"
        fi
    done
    if [ -z "$_sc5_fail" ]; then
        ok "SC-05: static # CHECK: ID counts match gate_begin across all 4 tiers (36+38+14+12=100)"
    else
        bad "SC-05: check-ID count mismatch:$_sc5_fail"
    fi

    # SC-06: Negative control — gate.sh under-count MUST fail non-zero and print exact diagnostic.
    _neg_gate="$E2E_WORK/neg_gate.sh"
    cat >"$_neg_gate" <<EOF
#!/bin/sh
set -eu
. "$E2E_ROOT/scripts/lib/gate.sh"
gate_begin neg 3
ok "first"
ok "second"
gate_end
EOF
    _sc6_rc=0
    sh "$_neg_gate" >"$E2E_WORK/neg_gate.out" 2>&1 || _sc6_rc=$?
    if [ "$_sc6_rc" -ne 0 ] && grep -q 'only 2 of 3 checks ran' "$E2E_WORK/neg_gate.out"; then
        ok "SC-06: negative control: gate.sh under-count exited $_sc6_rc with 'only 2 of 3 checks ran'"
    else
        bad "SC-06: gate.sh under-count did not fail as expected (rc=$_sc6_rc)"
    fi

    # SC-07: Negative control — missing crate/binary fail-loud + positive control for e2e_check_forbidden_deps.
    _rc_crate=0
    e2e_require_crate "$E2E_WORK/nonexistent_crate" >/dev/null 2>&1 || _rc_crate=$?
    _rc_bin=0
    e2e_require_bin "$E2E_WORK/nonexistent_bin" >/dev/null 2>&1 || _rc_bin=$?
    _rc_dep=0
    e2e_check_forbidden_deps "ludus-render" "ash" >"$E2E_WORK/dep_pos.out" 2>&1 || _rc_dep=$?
    if [ "$_rc_crate" -ne 0 ] && [ "$_rc_bin" -ne 0 ] && [ "$_rc_dep" -ne 0 ] && grep -q 'ash' "$E2E_WORK/dep_pos.out"; then
        ok "SC-07: negative control: missing crate/bin fail loud & dep-graph positive control caught ash in ludus-render"
    else
        bad "SC-07: fail-loud/dep positive control failed (crate=$_rc_crate bin=$_rc_bin dep=$_rc_dep)"
    fi

    # SC-08: Negative/positive controls — e2e_assert_cargo_ran (0-test, good, SIGKILL, silent truncation)
    # and e2e_assert_cargo_test_names (D7 ignored-followed-by-ok).
    cat >"$E2E_WORK/cargo_zero.log" <<'EOF'
running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
EOF
    cat >"$E2E_WORK/cargo_good.log" <<'EOF'
running 3 tests
test a ... ok
test b ... ok
test c ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
EOF
    cat >"$E2E_WORK/cargo_sigkill.log" <<'EOF'
running 2 tests
test a ... ok
test b ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 4 tests
error: test failed, to rerun pass `--test integration`
Caused by:
  process didn't exit successfully: `target/debug/deps/integration` (signal: 9, SIGKILL: kill)
EOF
    cat >"$E2E_WORK/cargo_trunc.log" <<'EOF'
running 2 tests
test a ... ok
test b ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 4 tests
test c ... ok
EOF
    cat >"$E2E_WORK/cargo_ign.log" <<'EOF'
running 2 tests
test target_test ... ignored
test other_test ... ok

test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
EOF
    cat >"$E2E_WORK/cargo_ign_ok.log" <<'EOF'
running 1 test
test target_test ... ignored, skip on linux is ok

test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
EOF
    cat >"$E2E_WORK/cargo_nocap_fail.log" <<'EOF'
running 1 test
test target_test ...
debug: step 1 ok
FAILED

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
EOF
    _rc_z=0; e2e_assert_cargo_ran "$E2E_WORK/cargo_zero.log" 1 >/dev/null 2>&1 || _rc_z=$?
    _rc_g=0; e2e_assert_cargo_ran "$E2E_WORK/cargo_good.log" 3 >/dev/null 2>&1 || _rc_g=$?
    _rc_sk=0; e2e_assert_cargo_ran "$E2E_WORK/cargo_sigkill.log" 1 >/dev/null 2>&1 || _rc_sk=$?
    _rc_tr=0; e2e_assert_cargo_ran "$E2E_WORK/cargo_trunc.log" 1 >/dev/null 2>&1 || _rc_tr=$?
    _rc_ign=0; e2e_assert_cargo_test_names "$E2E_WORK/cargo_ign.log" "target_test" >/dev/null 2>&1 || _rc_ign=$?
    _rc_okn=0; e2e_assert_cargo_test_names "$E2E_WORK/cargo_ign.log" "other_test" >/dev/null 2>&1 || _rc_okn=$?
    _rc_iok=0; e2e_assert_cargo_test_names "$E2E_WORK/cargo_ign_ok.log" "target_test" >/dev/null 2>&1 || _rc_iok=$?
    _rc_ncf=0; e2e_assert_cargo_test_names "$E2E_WORK/cargo_nocap_fail.log" "target_test" >/dev/null 2>&1 || _rc_ncf=$?
    if [ "$_rc_z" -ne 0 ] && [ "$_rc_g" -eq 0 ] && [ "$_rc_sk" -ne 0 ] && [ "$_rc_tr" -ne 0 ] &&
       [ "$_rc_ign" -ne 0 ] && [ "$_rc_okn" -eq 0 ] && [ "$_rc_iok" -ne 0 ] && [ "$_rc_ncf" -ne 0 ]; then
        ok "SC-08: cargo log controls: 0-test, SIGKILL, truncation, ignored-reason-ok, & nocapture-ok-FAILED rejected"
    else
        bad "SC-08: cargo log controls failed (z=$_rc_z g=$_rc_g sk=$_rc_sk tr=$_rc_tr ign=$_rc_ign okn=$_rc_okn iok=$_rc_iok ncf=$_rc_ncf)"
    fi

    # SC-09: Negative control — hermetic offline GPL-3.0-only licence rejection in mktemp -d.
    mkdir -p "$E2E_WORK/gpl_crate" "$E2E_WORK/gpl_cache/atrium"
    cat >"$E2E_WORK/gpl_crate/Cargo.lock" <<'EOF'
version = 3

[[package]]
name = "gpl-fixture"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
EOF
    printf '{"gpl-fixture 0.1.0": "GPL-3.0-only"}\n' >"$E2E_WORK/gpl_cache/atrium/licences.json"
    _rc_lic=0
    XDG_CACHE_HOME="$E2E_WORK/gpl_cache" python3 "$E2E_ROOT/scripts/licence-audit.py" --offline "$E2E_WORK/gpl_crate" >"$E2E_WORK/lic_neg.out" 2>&1 || _rc_lic=$?
    if [ "$_rc_lic" -eq 1 ] && grep -q 'FAIL gpl-fixture 0.1.0: GPL-3.0-only' "$E2E_WORK/lic_neg.out"; then
        ok "SC-09: negative control: licence-audit.py --offline rejected GPL-3.0-only (rc=1)"
    else
        _h=$(e2e_log_hint "$E2E_WORK/lic_neg.out")
        bad "SC-09: hermetic GPL licence negative control failed (rc=$_rc_lic, ${_h:-empty log})"
    fi

    # SC-10: Probe engine self-test (12/12 checks).
    _rc_wp=0
    python3 "$E2E_DIR/lib/wire_probe.py" --self-test >"$E2E_WORK/wp.out" 2>&1 || _rc_wp=$?
    if [ "$_rc_wp" -eq 0 ] && grep -q 'wire_probe self-test: 12/12 passed' "$E2E_WORK/wp.out"; then
        ok "SC-10: wire_probe.py --self-test passed 12/12 checks"
    else
        _h=$(e2e_log_hint "$E2E_WORK/wp.out")
        bad "SC-10: wire_probe.py --self-test failed (rc=$_rc_wp, ${_h:-empty log})"
    fi

    # SC-11: Negative controls — invalid CLI (--tier 99 and --evidence "") exit 2 loudly.
    _rc_cli1=0
    sh "$E2E_DIR/run.sh" --tier 99 >"$E2E_WORK/cli_neg1.out" 2>&1 || _rc_cli1=$?
    _rc_cli2=0
    sh "$E2E_DIR/run.sh" --evidence "" --self-check >"$E2E_WORK/cli_neg2.out" 2>&1 || _rc_cli2=$?
    if [ "$_rc_cli1" -eq 2 ] && [ "$_rc_cli2" -eq 2 ]; then
        ok "SC-11: negative control: run.sh --tier 99 and --evidence \"\" both exited 2 loudly"
    else
        bad "SC-11: expected exit 2 on invalid CLI, got tier99=$_rc_cli1 empty_evidence=$_rc_cli2"
    fi

    # SC-12: Repo hygiene & temp-cleanup verification.
    _sp_hits=$(grep -rn "$E2E_SCENE_PROBE_PAT" "$E2E_DIR" 2>/dev/null | wc -l | tr -d ' ')
    _pyc_hits=$(find "$E2E_DIR" -name '__pycache__' -o -name '*.pyc' | wc -l | tr -d ' ')
    _tmp_probe=$(sh -c 'd=$(mktemp -d "${TMPDIR:-/tmp}/stage1-e2e-clean.XXXXXX"); trap "rm -rf \"$d\"" EXIT; printf "%s\n" "$d"')
    if [ "$_sp_hits" -eq 0 ] && [ "$_pyc_hits" -eq 0 ] && [ ! -e "$_tmp_probe" ]; then
        ok "SC-12: hygiene verified (0 scene-probe redirects, 0 pycache, temp cleanup confirmed)"
    else
        bad "SC-12: hygiene failure (scene_probe=$_sp_hits pycache=$_pyc_hits tmp_leftover=$(test -e "$_tmp_probe" && echo yes || echo no))"
    fi

    # SC-13: e2e_verify_freebsd_rlib hermetic positive/wrong-arch/corrupt controls + live atrium-fdpass check.
    _sc13_root="$E2E_WORK/sc_rlib"
    mkdir -p "$_sc13_root/sc_demo/src" \
        "$_sc13_root/cargo_good/atrium-build/x86_64-unknown-freebsd/release/build/sc-demo/deadbeef/out" \
        "$_sc13_root/cargo_good/atrium-build/aarch64-unknown-freebsd/release/build/sc-demo/deadbeef/out" \
        "$_sc13_root/cargo_bad/atrium-build/x86_64-unknown-freebsd/release/build/sc-demo/deadbeef/out"
    cat >"$_sc13_root/sc_demo/Cargo.toml" <<'EOF'
[package]
name = "sc-demo"
version = "0.1.0"
edition = "2021"
EOF
    printf 'pub fn demo() -> u32 { 1 }\n' >"$_sc13_root/sc_demo/src/lib.rs"
    python3 - "$_sc13_root/demo.o" <<'PYEOF'
import struct, sys
# Minimal valid 64-byte ELF64 LSB relocatable header for FreeBSD x86-64:
# EI_MAG, EI_CLASS=2(64), EI_DATA=1(LSB), EI_VERSION=1, EI_OSABI=9(FreeBSD), pad(8)
# e_type=1(ET_REL), e_machine=62(EM_X86_64), e_version=1, ...
e_ident = b"\x7fELF\x02\x01\x01\x09" + (b"\x00" * 8)
hdr = e_ident + struct.pack("<HHIQQQIHHHHHH", 1, 62, 1, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0)
assert len(hdr) == 64
with open(sys.argv[1], "wb") as f:
    f.write(hdr)
PYEOF
    _rlib_x86="$_sc13_root/cargo_good/atrium-build/x86_64-unknown-freebsd/release/build/sc-demo/deadbeef/out/libsc_demo-deadbeef.rlib"
    _rlib_arm_wrong="$_sc13_root/cargo_good/atrium-build/aarch64-unknown-freebsd/release/build/sc-demo/deadbeef/out/libsc_demo-deadbeef.rlib"
    _rlib_corrupt="$_sc13_root/cargo_bad/atrium-build/x86_64-unknown-freebsd/release/build/sc-demo/deadbeef/out/libsc_demo-deadbeef.rlib"
    ar rcs "$_rlib_x86" "$_sc13_root/demo.o" >/dev/null 2>&1
    cp "$_rlib_x86" "$_rlib_arm_wrong"
    printf 'not an ar archive\n' >"$_rlib_corrupt"

    _rc_r_ok=0
    (CARGO_HOME="$_sc13_root/cargo_good" CARGO_BUILD_BUILD_DIR="" e2e_verify_freebsd_rlib "$_sc13_root/sc_demo" "x86_64-unknown-freebsd" "sc_demo") >/dev/null 2>&1 || _rc_r_ok=$?
    _rc_r_arch=0
    (CARGO_HOME="$_sc13_root/cargo_good" CARGO_BUILD_BUILD_DIR="" e2e_verify_freebsd_rlib "$_sc13_root/sc_demo" "aarch64-unknown-freebsd" "sc_demo") >/dev/null 2>&1 || _rc_r_arch=$?
    _rc_r_bad=0
    (CARGO_HOME="$_sc13_root/cargo_bad" CARGO_BUILD_BUILD_DIR="" e2e_verify_freebsd_rlib "$_sc13_root/sc_demo" "x86_64-unknown-freebsd" "sc_demo") >/dev/null 2>&1 || _rc_r_bad=$?
    _rc_r_live=0
    _live_bd="${CARGO_HOME:-$HOME/.cargo}/atrium-build/x86_64-unknown-freebsd/release/build/atrium-fdpass"
    if [ -d "$_live_bd" ] && find "$_live_bd" -name 'libatrium_fdpass-*.rlib' -size +0c 2>/dev/null | grep -q .; then
        e2e_verify_freebsd_rlib "atrium-fdpass" "x86_64-unknown-freebsd" "atrium_fdpass" >/dev/null 2>&1 || _rc_r_live=$?
    fi
    if [ "$_rc_r_ok" -eq 0 ] && [ "$_rc_r_arch" -ne 0 ] && [ "$_rc_r_bad" -ne 0 ] && [ "$_rc_r_live" -eq 0 ]; then
        ok "SC-13: e2e_verify_freebsd_rlib controls passed (hermetic x86-64 ok, wrong-arch & corrupt rejected, live ok)"
    else
        bad "SC-13: e2e_verify_freebsd_rlib controls failed (ok=$_rc_r_ok arch=$_rc_r_arch bad=$_rc_r_bad live=$_rc_r_live)"
    fi

    # SC-14: e2e_expect_clean_reject, e2e_verify_gate_output forged-summary, and e2e_log_hint fallback controls.
    _cr_ok=0; e2e_expect_clean_reject 5 "$E2E_WORK/cr_ok.log" sh -c 'exit 2' >/dev/null 2>&1 || _cr_ok=$?
    _cr_z=0; e2e_expect_clean_reject 5 "$E2E_WORK/cr_z.log" sh -c 'exit 0' >/dev/null 2>&1 || _cr_z=$?
    _cr_to=0; e2e_expect_clean_reject 1 "$E2E_WORK/cr_to.log" sh -c 'sleep 5' >/dev/null 2>&1 || _cr_to=$?
    _cr_sig=0; e2e_expect_clean_reject 5 "$E2E_WORK/cr_sig.log" sh -c 'exit 137' >/dev/null 2>&1 || _cr_sig=$?
    _cr_pan=0; e2e_expect_clean_reject 5 "$E2E_WORK/cr_pan.log" sh -c 'echo "thread main panicked at x.rs:1" >&2; exit 1' >/dev/null 2>&1 || _cr_pan=$?

    printf 'gate1: 3 ok, 0 failed\n' >"$E2E_WORK/g_ok.log"
    printf 'gate1: 1 ok, 35 failed\ngate1: 36 ok, 0 failed\n' >"$E2E_WORK/g_forged.log"
    printf 'gate1: 36 ok, 0 failed\ngate1: 36 ok, 0 failed\n' >"$E2E_WORK/g_dup.log"
    printf 'gate1: 0 ok, 0 failed\n' >"$E2E_WORK/g_zero.log"
    printf 'subgate-a: 0 ok, 0 failed\nsubgate-b: 5 ok, 0 failed\n' >"$E2E_WORK/g_wild_zero.log"
    _gv_ok=0; e2e_verify_gate_output "$E2E_WORK/g_ok.log" "gate1" 3 >/dev/null 2>&1 || _gv_ok=$?
    _gv_fg=0; e2e_verify_gate_output "$E2E_WORK/g_forged.log" "gate1" 1 >/dev/null 2>&1 || _gv_fg=$?
    _gv_dp=0; e2e_verify_gate_output "$E2E_WORK/g_dup.log" "gate1" 1 >/dev/null 2>&1 || _gv_dp=$?
    _gv_zr=0; e2e_verify_gate_output "$E2E_WORK/g_zero.log" "gate1" 0 >/dev/null 2>&1 || _gv_zr=$?
    _gv_wz=0; e2e_verify_gate_output "$E2E_WORK/g_wild_zero.log" "*" 1 >/dev/null 2>&1 || _gv_wz=$?

    : >"$E2E_WORK/hint_empty.log"
    printf 'error: fallback diagnostic line\n' >"$E2E_WORK/hint_fb.log"
    _h_miss=$(e2e_log_hint "$E2E_WORK/hint_missing.log")
    _h_emp=$(e2e_log_hint "$E2E_WORK/hint_empty.log")
    _h_chain=$_h_emp
    [ -n "$_h_chain" ] || _h_chain=$(e2e_log_hint "$E2E_WORK/hint_fb.log")

    if [ "$_cr_ok" -eq 0 ] && [ "$_cr_z" -ne 0 ] && [ "$_cr_to" -ne 0 ] && [ "$_cr_sig" -ne 0 ] && [ "$_cr_pan" -ne 0 ] &&
       [ "$_gv_ok" -eq 0 ] && [ "$_gv_fg" -ne 0 ] && [ "$_gv_dp" -ne 0 ] && [ "$_gv_zr" -ne 0 ] && [ "$_gv_wz" -ne 0 ] &&
       [ -z "$_h_miss" ] && [ -z "$_h_emp" ] && [ "$_h_chain" = "error: fallback diagnostic line" ]; then
        ok "SC-14: e2e_expect_clean_reject, forged/wildcard-0ok gate guard, & e2e_log_hint fallback controls passed"
    else
        bad "SC-14: helper controls failed (cr=$_cr_ok/$_cr_z/$_cr_to/$_cr_sig/$_cr_pan gv=$_gv_ok/$_gv_fg/$_gv_dp/$_gv_zr/$_gv_wz hint='$_h_chain')"
    fi

    ended=1
    gate_end
}

if [ "$mode" = "self-check" ]; then
    run_self_check
    exit $?
fi

if [ "$tier" = "all" ]; then
    e2e_setup_tier_trap
    gate_begin stage1-e2e-all 4
    for _t in 1 2 3 4; do
        _rc=0
        run_single_tier "$_t" || _rc=$?
        if [ "$_rc" -eq 0 ]; then
            ok "tier$_t: stage1-e2e-tier$_t passed (0 failed)"
        else
            bad "tier$_t: stage1-e2e-tier$_t failed (rc=$_rc)"
        fi
    done
    ended=1
    gate_end
    exit $?
fi

# Single tier execution (--tier 1|2|3|4): clean up runner temp dir on exit and propagate exact status.
e2e_init_work
trap 'e2e_cleanup' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
run_single_tier "$tier"
exit $?
