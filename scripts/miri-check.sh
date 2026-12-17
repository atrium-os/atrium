#!/bin/sh
# Run Miri undefined-behavior checks across pure-Rust and unsafe/FFI test suites.
#
# Usage:
#   sh scripts/miri-check.sh [--only crate1,crate2] [--shard K/N] [--changed-from REF] [--list]
#
# Notes:
#   - Root .cargo/config.toml sets build.build-dir and [unstable] build-std,
#     which conflict with Miri; every cargo invocation overrides them with:
#       --config 'build.build-dir="/tmp/atrium-build-miri"'
#       --config 'unstable.build-std=[]'
#   - vaahana-x86-sys (--lib paging) currently contains only #[cfg(kani)] proofs
#     and 0 #[test] unit tests, and its workspace (../vaahana) references
#     ../pptk (outside the bsd sandbox) plus target.aarch64-apple-darwin.runner
#     ("scripts/codesign-run.sh"). Add unit tests and a runner override before
#     enabling it in a host gate.

set -u

export GIT_CONFIG_GLOBAL="${GIT_CONFIG_GLOBAL:-/dev/null}"
export GIT_CONFIG_NOSYSTEM="${GIT_CONFIG_NOSYSTEM:-1}"

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

. "$SCRIPT_DIR/lib/gate.sh"

ONLY_LIST=""
SHARD_IDX=0
SHARD_TOTAL=0
CHANGED_FROM=""
LIST_ONLY=0
FILTERED=0

miri_usage() {
    cat <<'EOF'
Usage: sh scripts/miri-check.sh [OPTIONS]

Options:
  --only LIST           Comma-separated suite names to run (repeatable)
  --shard K/N           Run deterministic round-robin shard K of N (1 <= K <= N)
  --changed-from REF    Select suites affected since git ref REF (via verif-select.py)
  --list                Print selected suite names without running Miri
  -h, --help            Show this help message
EOF
}

append_only_list() {
    [ -n "$1" ] || gate_abort "--only requires a non-empty comma-separated list"
    ONLY_LIST="${ONLY_LIST:+$ONLY_LIST,}$1"
}

parse_shard_spec() {
    case "$1" in
        */*)
            k=${1%%/*}
            n=${1#*/}
            ;;
        *) gate_abort "invalid --shard spec: $1 (expected K/N)" ;;
    esac
    case "$k" in
        ''|*[!0-9]*) gate_abort "invalid --shard index: $1" ;;
    esac
    case "$n" in
        ''|*[!0-9]*) gate_abort "invalid --shard total: $1" ;;
    esac
    if [ "$n" -lt 1 ] || [ "$k" -lt 1 ] || [ "$k" -gt "$n" ]; then
        gate_abort "invalid --shard bounds: $1 (expected 1 <= K <= N)"
    fi
    SHARD_IDX=$k
    SHARD_TOTAL=$n
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --only)
            [ "$#" -ge 2 ] || gate_abort "--only requires an argument"
            append_only_list "$2"
            shift 2
            ;;
        --only=*)
            append_only_list "${1#*=}"
            shift
            ;;
        --shard)
            [ "$#" -ge 2 ] || gate_abort "--shard requires an argument"
            parse_shard_spec "$2"
            shift 2
            ;;
        --shard=*)
            parse_shard_spec "${1#*=}"
            shift
            ;;
        --changed-from)
            [ "$#" -ge 2 ] || gate_abort "--changed-from requires an argument"
            CHANGED_FROM=$2
            shift 2
            ;;
        --changed-from=*)
            CHANGED_FROM=${1#*=}
            shift
            ;;
        --list)
            LIST_ONLY=1
            shift
            ;;
        -h|--help)
            miri_usage
            exit 0
            ;;
        *)
            gate_abort "unknown argument: $1"
            ;;
    esac
done

if [ -n "$CHANGED_FROM" ]; then
    command -v python3 >/dev/null 2>&1 || gate_abort "python3 not found for --changed-from"
    sel_out=$(python3 "$SCRIPT_DIR/verif-select.py" --tool miri --changed-from "$CHANGED_FROM" --format csv) || gate_abort "verif-select.py failed"
    case "$sel_out" in
        NONE)
            if [ -z "$ONLY_LIST" ]; then
                echo "miri: 0 suites affected by changes since $CHANGED_FROM"
                exit 0
            fi
            ;;
        ALL)
            ;;
        *)
            append_only_list "$sel_out"
            ;;
    esac
fi

if [ -n "$ONLY_LIST" ] || [ "$SHARD_TOTAL" -gt 0 ]; then
    FILTERED=1
fi

MATCH_IDX=0
SELECTED_COUNT=0
SEEN_LIST=""

if [ -z "${MIRI_SYSROOT:-}" ]; then
    case "$(uname -s)" in
        Darwin) MIRI_SYSROOT="$HOME/Library/Caches/org.rust-lang.miri" ;;
        *)      MIRI_SYSROOT="${XDG_CACHE_HOME:-$HOME/.cache}/miri" ;;
    esac
fi
export MIRI_SYSROOT

WORK_TMP=""
cleanup_miri_tmp() {
    if [ -n "$WORK_TMP" ]; then
        rm -rf "$WORK_TMP"
    fi
}
trap cleanup_miri_tmp EXIT

gate_begin miri 293

if [ "$LIST_ONLY" -eq 0 ]; then
    WORK_TMP="${TMPDIR:-/tmp}/atrium-miri-check.$$"
    mkdir -p "$WORK_TMP" /tmp/atrium-build-miri

    if ! command -v cargo >/dev/null 2>&1; then
        gate_abort "cargo not found in PATH"
    fi
    if ! command -v rustup >/dev/null 2>&1; then
        gate_abort "rustup not found in PATH"
    fi
    if ! rustup +nightly component list --installed 2>/dev/null | grep -q '^miri'; then
        gate_abort "miri component missing on nightly toolchain (run: rustup component add miri --toolchain nightly)"
    fi

    if [ ! -d "$MIRI_SYSROOT" ]; then
        echo "== Building Miri sysroot at $MIRI_SYSROOT =="
        if ! (cd /tmp && cargo +nightly miri setup) >"$WORK_TMP/miri-setup.log" 2>&1; then
            tail -n 30 "$WORK_TMP/miri-setup.log" || true
            gate_abort "cargo +nightly miri setup failed"
        fi
    fi
fi

validate_only_seen() {
    [ -n "$ONLY_LIST" ] || return 0
    rem="$ONLY_LIST,"
    missing=""
    while [ -n "$rem" ]; do
        tok=${rem%%,*}
        rem=${rem#*,}
        [ -n "$tok" ] || continue
        case ",$SEEN_LIST," in
            *",$tok,"*) ;;
            *) missing="${missing:+$missing, }$tok" ;;
        esac
    done
    if [ -n "$missing" ]; then
        gate_abort "unknown suite(s) in --only: $missing"
    fi
}

# run_miri_crate NAME WORKDIR MIRIFLAGS_VAL [CARGO_MIRI_TEST_ARGS...]
run_miri_crate() {
    name=$1
    workdir=$2
    miriflags_val=$3
    shift 3

    if [ -n "$ONLY_LIST" ]; then
        case ",$ONLY_LIST," in
            *",$name,"*) SEEN_LIST="${SEEN_LIST:+$SEEN_LIST,}$name" ;;
            *) return 0 ;;
        esac
    fi

    MATCH_IDX=$((MATCH_IDX + 1))
    if [ "$SHARD_TOTAL" -gt 0 ]; then
        if [ "$(((MATCH_IDX - 1) % SHARD_TOTAL + 1))" -ne "$SHARD_IDX" ]; then
            return 0
        fi
    fi

    SELECTED_COUNT=$((SELECTED_COUNT + 1))
    if [ "$LIST_ONLY" -eq 1 ]; then
        printf '%s\n' "$name"
        return 0
    fi

    slug=$(printf '%s' "$name" | tr -cs 'A-Za-z0-9._-' '_')
    log_file="$WORK_TMP/$slug.log"

    echo "== Miri: $name =="
    if [ -n "$miriflags_val" ]; then
        (cd "$workdir" && env MIRIFLAGS="$miriflags_val" cargo +nightly miri test \
            --config 'build.build-dir="/tmp/atrium-build-miri"' \
            --config 'unstable.build-std=[]' \
            "$@") >"$log_file" 2>&1
    else
        (cd "$workdir" && cargo +nightly miri test \
            --config 'build.build-dir="/tmp/atrium-build-miri"' \
            --config 'unstable.build-std=[]' \
            "$@") >"$log_file" 2>&1
    fi
    rc=$?

    counts=$(awk '/^test result: / {
        for (i = 1; i <= NF; i++) {
            if ($i == "passed;") p += $(i - 1) + 0
            if ($i == "failed;") f += $(i - 1) + 0
        }
    }
    END { printf "%d %d\n", p + 0, f + 0 }' "$log_file")
    passed=${counts%% *}
    failed=${counts#* }

    if grep -q "Undefined Behavior:" "$log_file"; then
        bad "$name: Miri reported Undefined Behavior (see log below)"
        tail -n 40 "$log_file" || true
        return
    fi
    if [ "$rc" -ne 0 ]; then
        bad "$name: cargo miri test exited $rc"
        tail -n 40 "$log_file" || true
        return
    fi
    if [ "$failed" -ne 0 ]; then
        bad "$name: $failed test(s) failed"
        tail -n 40 "$log_file" || true
        return
    fi
    if [ "$passed" -le 0 ]; then
        bad "$name: 0 tests executed (empty filter)"
        tail -n 40 "$log_file" || true
        return
    fi

    ok "$name ($passed passed, 0 failed, 0 UB)"
}

# 1. tessera-decode (--features ffi): 15 tests; skip 5 slow sweep tests (>20s under Miri):
#    - btree::cmp_tests::matches_slice_order (156,800 key comparisons)
#    - btree::edit_tests::insert_and_split_every_position (exhaustive split loop over 4 KiB blocks)
#    - journal::tests::block_count_sweep (65,600 CRC32C block sweeps)
#    - journal::tests::sealed_payload_sweep (4,682 CRC32C block sweeps)
#    - pack::span_tests::entry_span_boundaries (40,803 boundary checks)
run_miri_crate "tessera-decode" "$REPO_ROOT/atrium-tessera/rs" "" \
    -p tessera-decode --features ffi -- \
    --skip matches_slice_order \
    --skip insert_and_split_every_position \
    --skip block_count_sweep \
    --skip sealed_payload_sweep \
    --skip entry_span_boundaries

# 2. atrium-ksig (--features std): exercises VerifyWorkspace::init_at, write_fields,
#    SpinMutex, C-ABI ffi entry points, envelope parsing, and real P-256 verification.
#    Skips the 5 other P-256 signing/verify tests (each takes 65-130s+ under Miri).
run_miri_crate "atrium-ksig" "$REPO_ROOT/atrium-ksig" "" \
    --features std -- ffi_set_boot_keys_and_verify_klp_round_trip

# 3. arca-store: run pure-Rust recipient/kind tests; skip secret::tests (2) and
#    the 18 Store/RootKey gate tests that call LockedBuf (libc::mlock, unsupported
#    by Miri on macOS).
run_miri_crate "arca-store" "$REPO_ROOT/arca/arca-store" "-Zmiri-disable-isolation" \
    --test gates -- non_canonical_recipients_are_refused device_bound_kinds_have_key_shape

# 4. portcullis-jail: lib + devfs + identity + instances + fast sysfil tests.
#    Skips the 2 sysfil tests that parse the 1306-line etc/jaild.policy.toml under Miri.
run_miri_crate "portcullis-jail" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-jail -- \
    --skip every_shipped_app_manifest_resolves_to_a_shipped_profile \
    --skip the_resolved_filter_is_set_in_the_config

# 5. portcullis-toml (--lib): 29 fast unit tests; skip 6 multi-parse TOML loops (>10-30s each).
run_miri_crate "portcullis-toml" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-toml --lib -- \
    --skip a_settings_pane_is_its_own_program_in_the_bundle \
    --skip bad_workers_are_errors \
    --skip editor_extension_section \
    --skip share_target_types \
    --skip game_mode_hints_parse_and_validate_strictly \
    --skip entries_are_plain_paths

# 6. jaild (--lib): 11 pure-Rust validator tests + 6 pure-Rust ffi tests.
#    Skips 68 validator tests calling Policy::load(etc/jaild.policy.toml) and
#    2 ffi tests calling libc::getgid() (unsupported by Miri on macOS).
run_miri_crate "jaild" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p jaild --lib -- \
    validator::tests::name_accepts_valid \
    validator::tests::name_rejects_bad_charset \
    validator::tests::name_rejects_bad_prefix \
    validator::tests::name_rejects_empty_or_long \
    validator::tests::glob_basics \
    validator::tests::listen_paths_must_lie_under_an_rw_nullfs_source \
    validator::tests::cidr_basics \
    validator::tests::glob_star_is_one_plain_segment_anywhere \
    validator::tests::an_app_uid_must_be_the_registrys_for_that_app_and_owner \
    validator::tests::who_may_run_in_a_classed_jail \
    validator::tests::files_groups_belong_to_their_owner \
    ffi::grant_name_tests::grant_names_are_plain \
    ffi::privilege_drop_tests::a_moved_cap_supersedes_every_other_amount_and_nothing_else \
    ffi::privilege_drop_tests::memory_use_and_cap_from_rctl_output \
    ffi::privilege_drop_tests::rctl_no_matching_rule_is_esrch_only \
    ffi::privilege_drop_tests::rctl_rules_are_exactly_these_strings \
    ffi::privilege_drop_tests::restore_preserves_permanent_ceilings_and_clears_only_transient_io

# 7. aqueduct (--lib): 10 pure-Rust envelope/CAS/class codec tests.
#    Skips connection::* tests that use UnixStream::pair(), threads, and fd passing.
run_miri_crate "aqueduct" "$REPO_ROOT/aqueduct" "" \
    --lib -- cas:: classes:: envelope::

# 8. crypta-wg (--lib): 10 pure-Rust crypto/messages/noise/replay/tunnel tests.
#    Skips replay::tests::matches_a_set_model (200,000-iteration BTreeSet walk).
run_miri_crate "crypta-wg" "$REPO_ROOT/crypta/crypta-wg" "-Zmiri-disable-isolation" \
    --lib -- --skip matches_a_set_model

# 9. hospes-elf (--lib): pure-Rust ELF64 parsing & refusal tests (skips clang-invoking fixtures).
run_miri_crate "hospes-elf" "$REPO_ROOT/hospes" "" \
    -p hospes-elf --lib -- pure_

# 10. aqueduct-gpu (--lib): pure-Rust frame/opcode/backend/pipeline/id tests.
run_miri_crate "aqueduct-gpu" "$REPO_ROOT/aqueduct-gpu" "" \
    --lib

# 11. capsa-fat (--lib): pure-Rust FAT/exFAT boot sector, FAT table, and dir parser tests.
run_miri_crate "capsa-fat" "$REPO_ROOT/capsa/capsa-fat" "" \
    --lib

# 12. prelum-ipp-codec (--lib): pure-Rust IPP binary message decode/validate tests.
run_miri_crate "prelum-ipp-codec" "$REPO_ROOT/prelum/prelum-ipp-codec" "" \
    --lib

# 13. fresco-protocol (--lib): pure-Rust display/mesh wire codec tests.
run_miri_crate "fresco-protocol" "$REPO_ROOT/fresco-protocol" "" \
    --lib

# 14. vinculum-hci-proto (--lib): pure-Rust H4/GAP/btsnoop parser tests.
run_miri_crate "vinculum-hci-proto" "$REPO_ROOT/vinculum/vinculum-hci-proto" "" \
    --lib

# 15. crypta-proto (--lib): pure-Rust WireGuard .conf & engine IPC codec tests.
run_miri_crate "crypta-proto" "$REPO_ROOT/crypta/crypta-proto" "" \
    --lib

# 16. atrium-devevents (--lib): pure-Rust devd/HID parser tests (skips 20k-iter junk sweep).
run_miri_crate "atrium-devevents" "$REPO_ROOT/atrium-devevents" "" \
    --lib -- --skip junk_never_panics

# 17. prelum-dnssd (--lib): pure-Rust DNS decompression, TXT, and mDNS RR tests (skips 400-pkt cache_is_bounded).
run_miri_crate "prelum-dnssd" "$REPO_ROOT/prelum" "" \
    -p prelum-dnssd --lib -- --skip cache_is_bounded

# 18. prelum-raster (--lib): pure-Rust PWG/URF header and packbits parser tests (skips slow page round_trip loops).
run_miri_crate "prelum-raster" "$REPO_ROOT/prelum" "" \
    -p prelum-raster --lib -- --skip round_trip

# 19. vinculum-sdp (--lib): pure-Rust Bluetooth SDP DES/DEA parser tests.
run_miri_crate "vinculum-sdp" "$REPO_ROOT/vinculum" "" \
    -p vinculum-sdp --lib

# 20. vinculum-gatt (--lib): pure-Rust ATT/GATT PDU and discovery ordering tests.
run_miri_crate "vinculum-gatt" "$REPO_ROOT/vinculum" "" \
    -p vinculum-gatt --lib

# 21. crypta-ac (--lib): pure-Rust CSTP, HTTP chunked, and XML parser tests.
run_miri_crate "crypta-ac" "$REPO_ROOT/crypta" "" \
    -p crypta-ac --lib

# 22. crypta-gp (--lib): pure-Rust ESP, SSL framing, and GlobalProtect config parser tests.
run_miri_crate "crypta-gp" "$REPO_ROOT/crypta" "" \
    -p crypta-gp --lib

# 23. mail-proto (--lib): pure-Rust IMAP, SMTP, and Sieve parser tests.
run_miri_crate "mail-proto" "$REPO_ROOT/mail/mail-proto" "" \
    --lib

# 24. portcullis-sig (--lib): pure-Rust PEM/format parser tests (skips P-256 curve arithmetic sweeps).
run_miri_crate "portcullis-sig" "$REPO_ROOT/portcullis" "" \
    -p portcullis-sig --lib -- \
    --skip sign_tests --skip a_signed --skip a_tampered --skip an_untrusted --skip the_signing_publisher

# 25. portcullis-trust (--lib): pure-Rust trust-config & fail-closed gate tests (skips P-256 verify tests).
run_miri_crate "portcullis-trust" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-trust --lib -- \
    --skip dev_bundles_take_the_dev_key_alone --skip third_party_catalog_apps_take_their_publishers_keys

# 26. capsa-fat-state-machine: fast FAT32 & exFAT stateful oracle + remount smoke tests.
run_miri_crate "capsa-fat-state-machine" "$REPO_ROOT/capsa" "" \
    -p capsa-fat --test state_machine -- miri_smoke

# 27. jaild-policy (--lib): pure-Rust ruleset/sysfil/attestation policy tests (skips full 1306-line TOML loads).
run_miri_crate "jaild-policy" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p jaild-policy --lib -- \
    --skip shipped --skip parses_shipped_sample --skip resource_control_defaults_off --skip fabrica --skip misconfigured_build_jails

# 28. portcullis-policy (--lib): capability/persona/link/open policy tests (skips chmod syscall test).
run_miri_crate "portcullis-policy" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-policy --lib -- --skip a_group_writable_system_policy_is_refused

# 29. hospes-codec-wire (--lib): pure-Rust wire codec framing tests.
run_miri_crate "hospes-codec-wire" "$REPO_ROOT/hospes" "" \
    -p hospes-codec-wire --lib

# 30. hospes-proto (--lib): pure-Rust sandbox IPC wire decode/encode tests.
run_miri_crate "hospes-proto" "$REPO_ROOT/hospes" "" \
    -p hospes-proto --lib

# 31. atrium-gpu-app (--lib): app GPU code-header & dispatch validator + 200-iter hostile-bytes fuzz.
APP_FUZZ_ITERS=200 run_miri_crate "atrium-gpu-app" "$REPO_ROOT/atrium-gpu-app" "-Zmiri-disable-isolation" \
    --lib

# 32. stoa-proto (--lib): pure-Rust session framing and replay-window tests.
run_miri_crate "stoa-proto" "$REPO_ROOT/stoa" "" \
    -p stoa-proto --lib

# 33. stoa-term (--lib): VT/CSI terminal grid & diff codec tests (skips 80k-iter noise_never_panics).
run_miri_crate "stoa-term" "$REPO_ROOT/stoa" "" \
    -p stoa-term --lib -- --skip noise_never_panics

# 34. vinculum-smp (--lib): BLE Security Manager PDU tests.
run_miri_crate "vinculum-smp" "$REPO_ROOT/vinculum" "" \
    -p vinculum-smp --lib

# 35. vinculum-audio (--lib): AVDTP/AVRCP/SBC signaling tests.
run_miri_crate "vinculum-audio" "$REPO_ROOT/vinculum" "" \
    -p vinculum-audio --lib

# 36. portcullis-peer-state-machine: fast seeded AppRegistry oracle & crash-recovery smoke test.
run_miri_crate "portcullis-peer-state-machine" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-peer --test state_machine -- miri_smoke

# 37. opifex-catalog-state-machine: fast CAS & Merkle catalog tamper/recovery smoke test.
run_miri_crate "opifex-catalog-state-machine" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p opifex-catalog --test state_machine -- miri_smoke

# 38. aura-eap (--lib): pure-Rust EAP/EAPOL/PEAP/TTLS/MSCHAPv2 framing & state tests.
run_miri_crate "aura-eap" "$REPO_ROOT/aura" "" \
    -p aura-eap --lib

# 39. atrium-links (--lib): pure-Rust URL/scheme classification and VPN boundary tests.
run_miri_crate "atrium-links" "$REPO_ROOT/atrium-links" "" \
    --lib

# 40. conditor-proto (--lib): pure-Rust installer plan & UTF-8 framing tests.
run_miri_crate "conditor-proto" "$REPO_ROOT/conditor" "" \
    -p conditor-proto --lib

# 41. prelum-proto (--lib): print broker framing & trailing-byte tests (skips 1 MiB frames loop).
run_miri_crate "prelum-proto" "$REPO_ROOT/prelum" "" \
    -p prelum-proto --lib -- --skip frame::tests::frames

# 42. forum-ctl (--lib): window-manager control frame cap & codec tests.
run_miri_crate "forum-ctl" "$REPO_ROOT/forum-ctl" "" \
    --lib

# 43. tactus (--lib): HID report descriptor, PS/2, touch/pad, and wire framing tests.
run_miri_crate "tactus" "$REPO_ROOT/tactus" "" \
    --lib

# 44. mail-schema (--lib): mail wire schema & verified-domain validation tests.
run_miri_crate "mail-schema" "$REPO_ROOT/mail/mail-schema" "" \
    --lib

# 45. atrium-icon (--lib): 24x24 icon bounds & CSS/SVG sanitizer tests.
run_miri_crate "atrium-icon" "$REPO_ROOT/sdk" "" \
    -p atrium-icon --lib

# 46. crypta-wg-state-machine: fast Noise/AEAD/replay/decapsulate smoke test.
run_miri_crate "crypta-wg-state-machine" "$REPO_ROOT/crypta/crypta-wg" "" \
    --test state_machine -- miri_smoke

# 47. atrium-calendar-state-machine: fast Fasti reminder/receipt/reload smoke test.
run_miri_crate "atrium-calendar-state-machine" "$REPO_ROOT/atrium-calendar" "-Zmiri-disable-isolation" \
    --no-default-features --test state_machine -- miri_smoke

# 48. atrium-rdna4-isa (--lib): pure RDNA4 encoding/decoding and bitfield bounds tests.
run_miri_crate "atrium-rdna4-isa" "$REPO_ROOT/atrium-rdna4-isa" "" \
    --lib

# 49. atrium-spv-ir (--lib): pure SPIR-V/Tier-2 IR validation and pass tests.
run_miri_crate "atrium-spv-ir" "$REPO_ROOT/atrium-spv-ir" "" \
    --lib

# 50. aqueduct-gpu-client (--lib): GPU client ID/handle/buffer framing and length checks.
run_miri_crate "aqueduct-gpu-client" "$REPO_ROOT/aqueduct-gpu-client" "" \
    --lib

# 51. carillon-transport (--lib): pure-Rust descriptor roundtrip, SHM stream wraparound & arena math.
run_miri_crate "carillon-transport" "$REPO_ROOT/carillon-transport" "" \
    --lib -- descriptors_roundtrip_bytes pure_tests::

# 52. tabula (--lib): clipboard broker MIME, store expiry, and framing tests.
run_miri_crate "tabula" "$REPO_ROOT/tabula" "" \
    --lib

# 53. tabula-state-machine: fast seeded clipboard isolation & expiry smoke test.
run_miri_crate "tabula-state-machine" "$REPO_ROOT/tabula" "" \
    --test state_machine -- miri_smoke

# 54. praeco (--lib): notification codec, quiet-hours, and policy tests (skips O_NONBLOCK|O_NOFOLLOW seat/reminder fds).
run_miri_crate "praeco" "$REPO_ROOT/praeco" "" \
    --lib -- --skip seat::tests --skip reminders::tests --skip parses_policy_and_fails_closed_on_malformed_or_unreadable_files

# 55. praeco-state-machine: fast seeded quiet-hours, seat redaction, and reply-grant smoke test.
run_miri_crate "praeco-state-machine" "$REPO_ROOT/praeco" "-Zmiri-disable-isolation" \
    --test state_machine -- miri_smoke

# 56. atrium-fonts (--lib): catalog, Han script, and extra font table tests (skips mmap tests).
run_miri_crate "atrium-fonts" "$REPO_ROOT/atrium-fonts" "-Zmiri-disable-isolation -Zmiri-ignore-leaks" \
    --lib -- --skip catalog_matches_files --skip script_faces_cover_their_blocks --skip a_changed_file_is_refused

# 57. atrium-open (--lib): pure URI/link/crossed-link framing & sanitization tests (skips UnixStream fd tests).
run_miri_crate "atrium-open" "$REPO_ROOT/atrium-open" "-Zmiri-disable-isolation" \
    --lib -- --skip opens_arrive_with_their_files --skip links_come_on_the_same_channel

# 58. nuntius (--lib): pure wire framing, CORS sanitization, and site-list tests.
run_miri_crate "nuntius" "$REPO_ROOT/nuntius" "" \
    --lib

# 59. sigillum-cbor (--lib): canonical CBOR decoder/encoder & nesting bounds.
run_miri_crate "sigillum-cbor" "$REPO_ROOT/sigillum" "" \
    -p sigillum-cbor --lib

# 60. sigillum-ctap (--lib): CTAP2/HID/U2F framing & authdata (skips PIN/COSE ring RNG tests).
run_miri_crate "sigillum-ctap" "$REPO_ROOT/sigillum" "" \
    -p sigillum-ctap --lib -- --skip pin::tests --skip cose::tests

# 61. sigillum-ccid (--lib): CCID descriptors, ATR, APDU, and message framing.
run_miri_crate "sigillum-ccid" "$REPO_ROOT/sigillum" "" \
    -p sigillum-ccid --lib

# 62. sigillum-webauthn (--lib): WebAuthn origin/RP/clientData/assertion validation.
run_miri_crate "sigillum-webauthn" "$REPO_ROOT/sigillum" "" \
    -p sigillum-webauthn --lib

# 63. sigillum-proto (--lib): Sigillum wire protocol, RP domain checks, and driver framing.
run_miri_crate "sigillum-proto" "$REPO_ROOT/sigillum" "" \
    -p sigillum-proto --lib

# 64. aura-proto (--lib): Aura wire framing and TLV validation (skips heavy mutation fuzz loop).
run_miri_crate "aura-proto" "$REPO_ROOT/aura" "" \
    -p aura-proto --lib -- --skip mutations_never_panic_and_encoding_is_canonical

# 65. aura-rsn (--lib): RSNE/EAPOL/supplicant pure state transitions (skips heavy crypto/fuzz tests).
run_miri_crate "aura-rsn" "$REPO_ROOT/aura" "" \
    -p aura-rsn --lib -- --skip sae_ --skip psk_vectors --skip four_way_ --skip parsers_total --skip msg3_rules

# 66. aura-ipc (--lib): Aura IPC line kv escaping/parsing and MAC formatting.
run_miri_crate "aura-ipc" "$REPO_ROOT/aura" "" \
    -p aura-ipc --lib

# 67. net-proto (--lib): Atrium net protocol & tunnel framing.
run_miri_crate "net-proto" "$REPO_ROOT/atrium-net" "" \
    -p net-proto --lib

# 68. atrium-mdns (--lib): mDNS packet codec and net allowlists (skips long fuzz/resolver loops).
run_miri_crate "atrium-mdns" "$REPO_ROOT/atrium-net" "-Zmiri-disable-isolation" \
    -p atrium-mdns --lib -- --skip hostile_messages_are_bounded --skip resolver_flow

# 69. atrium-lease (--lib): DHCPv4/v6/RA/frame codecs (skips slow fuzz & socket probe tests).
run_miri_crate "atrium-lease" "$REPO_ROOT/atrium-net" "-Zmiri-disable-isolation" \
    -p atrium-lease --lib -- --skip _fuzz --skip ::fuzz --skip lan_py_ra_parses --skip probe_http --skip probe_dns --skip renew_then_rebind_then_expire --skip solicit_advertise_request_reply

# 70. peregrinus-wire (--lib): Peregrinus wire envelope & capability encoding.
run_miri_crate "peregrinus-wire" "$REPO_ROOT/peregrinus/peregrinus-wire" "" \
    --lib

# 71. peregrinus-manifest (--lib): Peregrinus bundle manifest parser and rel-path validator.
run_miri_crate "peregrinus-manifest" "$REPO_ROOT/peregrinus/peregrinus-manifest" "" \
    --lib

# 72. peregrinus-input (--lib): Activation ledger, HiDPI scaling, and keymap tables.
run_miri_crate "peregrinus-input" "$REPO_ROOT/peregrinus/peregrinus-input" "" \
    --lib

# 73. fenestra-link (--lib): Fenestra browser IPC wire codec and chrome layout.
run_miri_crate "fenestra-link" "$REPO_ROOT/fenestra-link" "" \
    --lib

# 74. atrium-fde (--lib): FDE client wire codec and volume math (skips boot_guard tempfile tests).
run_miri_crate "atrium-fde" "$REPO_ROOT/atrium-fde" "-Zmiri-disable-isolation" \
    --lib -- --skip boot_guard::tests

# 75. moderamen (--lib): Moderamen protocol & identity rules (skips Unix socket/seat/config/server/status IO tests).
run_miri_crate "moderamen" "$REPO_ROOT/moderamen" "" \
    --lib -- --skip downstream::tests --skip seat::tests --skip user_config::tests --skip server::tests --skip status::tests

# 76. moderamen-state-machine: fast seeded lease/seat/laminar_ctl model-checking smoke test.
run_miri_crate "moderamen-state-machine" "$REPO_ROOT/moderamen" "-Zmiri-disable-isolation" \
    --test state_machine -- miri_smoke

# 77. atrium-volumes (--lib): Volume protocol, policy, and plugin helpers (skips filesystem persona/plugin IO tests).
run_miri_crate "atrium-volumes" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p atrium-volumes --lib -- --skip persona::tests --skip plugin::tests::plugin_dispatch --skip plugin::tests::dedup_policy_precedence --skip plugin::tests::plain_ --skip plugin::tests::tmpfs_returns_sentinel --skip plugin::tests::provision_idempotent

# 78. atrium-volumes-state-machine: fast seeded state/protocol model-checking smoke test.
run_miri_crate "atrium-volumes-state-machine" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p atrium-volumes --test state_machine -- miri_smoke

# 79. portcullis-ipc (--lib): Portcullis IPC framing & calendar requests (skips SCM_RIGHTS fdpass tests).
run_miri_crate "portcullis-ipc" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-ipc --lib -- --skip fdpass::tests

# 80. portcullis-mounts (--lib): Mount specification validation and fstab rendering.
run_miri_crate "portcullis-mounts" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-mounts --lib

# 81. portcullis-token (--lib): capability token wire parsing and ECDSA signature checks (skips Unix domain socket agent test).
run_miri_crate "portcullis-token" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p portcullis-token --lib -- --skip signs_a_manifest_through_the_agent_and_the_platform_verifies_it

# 82. portcullis-identity (--lib): identity/UUIDv8/hostid/MAC derivation (skips root-only file secret test).
run_miri_crate "portcullis-identity" "$REPO_ROOT/portcullis" "" \
    -p portcullis-identity --lib -- --skip a_secret_that_is_not_root_only_is_refused

# 83. portcullis-overlay (--lib): app overlay path segment and persona validation (skips filesystem IO tests).
run_miri_crate "portcullis-overlay" "$REPO_ROOT/portcullis" "" \
    -p portcullis-overlay --lib -- --skip a_person_with_a_home_gets_theirs --skip moving_a_folder_keeps_its_contents --skip paths_are_per_app

# 84. atrium-fdpass (--lib): checked cmsg header fd-count parsing (SCM_RIGHTS socketpair requires real kernel).
run_miri_crate "atrium-fdpass" "$REPO_ROOT/atrium-fdpass" "" \
    --lib -- cmsg_fd_count_bounds_malformed_and_truncated_headers

# 85. lyra-protocol (--lib): pure audio control/codec helpers (skips socket/shm/mmap tests).
run_miri_crate "lyra-protocol" "$REPO_ROOT/lyra-protocol" "" \
    --lib -- --skip peer::tests --skip clock::tests --skip device::tests --skip a_header_that_does_not_fit_its_mapping_is_refused --skip consumer_ignores_a_rewritten_tail --skip producer_ignores_a_wild_tail --skip discard_drops_what_is_queued --skip write_then_read_round_trips_frames --skip write_is_bounded --skip read_is_bounded --skip wraps_around_the_ring --skip concurrent_producer_consumer

# 86. stoa-net (--lib): session sequence and replay window (skips real UDP socket loopback test).
run_miri_crate "stoa-net" "$REPO_ROOT/stoa" "" \
    -p stoa-net --lib -- --skip real_udp_loopback_round_trip

# 87. arca-ssh-agent (--lib): SSH agent wire/credential/ECDSA slice parsers (skips Unix socket tests).
run_miri_crate "arca-ssh-agent" "$REPO_ROOT/arca/arca-ssh-agent" "" \
    --lib -- --skip p256_keys_list_and_sign_as_ecdsa_sha2_nistp256 --skip lists_and_signs_only_granted_keys

# 88. vinculum-hid-wire (--lib): HID wire packet codec and descriptor checks (skips AF_UNIX SOCK_SEQPACKET fd tests).
run_miri_crate "vinculum-hid-wire" "$REPO_ROOT/vinculum" "" \
    -p vinculum-hid-wire --lib -- --skip fd_passing --skip recv_with_fd_rejects_ctrunc

# 89. navigator-image (--lib): image sniffing, header dimension checks, pixel_bytes overflow guards, and resample fit.
run_miri_crate "navigator-image" "$REPO_ROOT/navigator-image" "" \
    --lib

# 90. navigator-svg (--lib): strict SVG sanitization profile, CSS filtering, and vector clip helpers.
run_miri_crate "navigator-svg" "$REPO_ROOT/navigator-svg" "" \
    --lib

# 91. navigator-control (--lib): page/ticket/cookie/youtube bounds (skips fd-passing and large-frame mmap IO tests).
run_miri_crate "navigator-control" "$REPO_ROOT/navigator-control" "-Zmiri-disable-isolation" \
    --lib -- --skip a_descriptor_follows_its_frame --skip large_appends_round_trip_and_bad_frames_are_refused

# 92. officina-core (--lib): container, CRC-32, wire, journal, and undo/redo history (skips 5 KB byte-sweep stress test).
run_miri_crate "officina-core" "$REPO_ROOT/officina-core" "" \
    --lib -- --skip damage_is_caught

# 93. atrium-image-decode (--lib): SVG render & fit_box_dims guards (skips png crc32fast aarch64 intrinsic test).
run_miri_crate "atrium-image-decode" "$REPO_ROOT/atrium-image-decode" "" \
    --lib -- --skip a_raster_picture_is_fitted_and_never_enlarged

# 94. atrium-colr (--lib): canvas bounds overflow guards and gradient math (skips host font file IO test).
run_miri_crate "atrium-colr" "$REPO_ROOT/atrium-colr" "" \
    --lib -- --skip noto_color_emoji_draws_in_colour

# 95. folium-doc (--lib): PDFDocEncoding table and page-label formatting.
run_miri_crate "folium-doc" "$REPO_ROOT/folium-doc" "" \
    --lib

# 96. atrium-media-demux (--lib): safe WebM/MP4/DASH EBML and box demuxer parsers.
run_miri_crate "atrium-media-demux" "$REPO_ROOT/atrium-player" "" \
    -p atrium-media-demux --lib

# 97. portcullis-peer (--lib): pure persona and publisher parser helpers (skips filesystem/seat-lock registry tests).
run_miri_crate "portcullis-peer" "$REPO_ROOT/portcullis" "" \
    -p portcullis-peer --lib -- --skip seat_lock_names_its_user --skip registry_records_the_publisher --skip persona_instances_have_their_own_uids --skip seat_binds_and_reads_back_the_active_session --skip a_bad_registry_fails_closed --skip username_is_reentrant_across_threads --skip kept_registry_tests

# 98. fenestra-wire (--lib): Fenestra wire framing and control header codecs.
run_miri_crate "fenestra-wire" "$REPO_ROOT/fenestra-wire" "" \
    --lib

# 99. atrium-media (--lib): dispensator media state, grant, and subpath validators (skips Unix socket tests).
run_miri_crate "atrium-media" "$REPO_ROOT/dispensator/media" "" \
    --lib -- --skip over_a_socket --skip open_hands_over_a_file

# 100. folium-syntax (--lib): PDF lexer, filters, predictor row guards, and object writer (skips 64 MiB level-9 deflate test).
run_miri_crate "folium-syntax" "$REPO_ROOT/folium-syntax" "" \
    --lib -- --skip round_trip_raw_and_bomb

# 101. atrium-spv-blob (--lib): tier-2 shader executable-blob header and offset validator.
run_miri_crate "atrium-spv-blob" "$REPO_ROOT/atrium-spv-blob" "" \
    --lib

# 102. atrium-spv-pcmap (--lib): tier-2 SPIR-V PC-map sidecar parser and binary-search lookup.
run_miri_crate "atrium-spv-pcmap" "$REPO_ROOT/atrium-spv-pcmap" "" \
    --lib

# 103. atrium-bootfb-rs (--lib): boot framebuffer ABI geometry, mask parser, and bounds-clamped blit.
run_miri_crate "atrium-bootfb-rs" "$REPO_ROOT/atrium-bootfb-rs" "" \
    --lib

# 104. fresco-bundle (--lib): Fresco bundle physical-op table and negotiation framing (skips disk/spirv-val Command tests).
run_miri_crate "fresco-bundle" "$REPO_ROOT/fresco-bundle" "" \
    --lib -- --skip load_atrium_core --skip load_rejects_duplicate_op_id_instead_of_last_wins

# 105. aura-wlan-core (--lib): 802.11 data headers, A-MSDU FragAttacks, KRACK keys, and regulatory checks (skips rx mutation sweep).
run_miri_crate "aura-wlan-core" "$REPO_ROOT/aura" "" \
    -p aura-wlan-core --lib -- --skip rx_mutations_never_panic

# 106. aura-regdb (--lib): regulatory country table lookup and tighten-only rule intersection.
run_miri_crate "aura-regdb" "$REPO_ROOT/aura" "" \
    -p aura-regdb --lib

# 107. atrium-netconf (--lib): DoT hostname validator, signal bars, and network line decoders (skips Unix socket tests).
run_miri_crate "atrium-netconf" "$REPO_ROOT/atrium-net" "" \
    -p atrium-netconf --lib -- --skip over_sockets --skip a_hung_service_times_out

# 108. tabellarius-relay (--lib): CBOR frame reader/writer and routing core (skips ring/TCP tls::tests).
run_miri_crate "tabellarius-relay" "$REPO_ROOT/tabellarius-relay" "-Zmiri-disable-isolation" \
    --lib -- --skip tls::tests

# 109. mail-parse (--no-default-features --lib): RFC 5322 headers, transfer decoders, iCal, TNEF, and DKIM (skips 300 KB canon & ring digest tests).
run_miri_crate "mail-parse" "$REPO_ROOT/mail/mail-parse" "" \
    --no-default-features --lib -- --skip body_canonicalization_preserves_internal_blank_lines --skip body_hashes_reuse_only_full_hashes_in_the_same_mode --skip streamed_hash_can_stop_at_any_prefix_boundary --skip streamed_hash_handles_partial_and_full_digest_buffers

# 110. opifex-catalog (--lib): release index, manifest, and metadata validators (skips ring/gzip/symlink/merkle tests).
run_miri_crate "opifex-catalog" "$REPO_ROOT/portcullis" "-Zmiri-disable-isolation" \
    -p opifex-catalog --lib -- --skip decompression_bomb_and_tamper_rejected --skip open_rel_regular_file_nofollow_refuses_intermediate_dir_symlink --skip delta_reassembly_reuses_seed_handles_bitrot_and_dedups_repeated_chunks --skip fastcdc_gear_table_matches_cdc_c_and_streaming_parity --skip boot --skip check_release_validates_optional_cas_fields --skip client_refuses_tampering --skip klp_merkle --skip os_catalog_merkle --skip publish_and_sync --skip publishing_refuses --skip retired_platform_key --skip root_rotation --skip source_provenance --skip third_party

# 111. portcullis-protocol (--lib): portcullis IPC request/reply codec and bounds.
run_miri_crate "portcullis-protocol" "$REPO_ROOT/portcullis" "" \
    -p portcullis-protocol --lib

# 112. sockmux (--lib): socket multiplexer stream framing and table invariants.
run_miri_crate "sockmux" "$REPO_ROOT/portcullis" "" \
    -p sockmux --lib

# 113. atrium-klp (--lib): live-patch ELF build-id note, denylist, and signature parser.
run_miri_crate "atrium-klp" "$REPO_ROOT/atrium-klp" "" \
    --lib

# 114. atrium-liveupd (--lib): live update token, build-id note, and phys interval validators (skips socket/symlink/Argon2id tests).
run_miri_crate "atrium-liveupd" "$REPO_ROOT/atrium-liveupd" "" \
    --lib -- --skip game_mode::tests::unattended_deferral --skip game_mode::tests::check_and_record_deferral --skip game_mode::tests::status_socket_fail_open --skip ensure_owned_dir_handles_exact_repair_and_symlink --skip upsert_fde_volume_entry_inserts_and_replaces_role_with_valid_re_mac

# 115. atrium-tpm (--lib): TPM wire header, DER TLV bounds, and FDE label validators (skips Argon2id/swtpm tests).
run_miri_crate "atrium-tpm" "$REPO_ROOT/arca/atrium-tpm" "" \
    --lib -- --skip argon2id_matches_loader_c_kat --skip header_hwm_roundtrip_and_tamper --skip boot_policy_pcr11_split_enforces_pre_and_post

# 116. prelum-ipp (--lib): IPP URI splitter, TLV tag bounds, and request-id wrapping (skips TCP loopback/rcgen tests).
run_miri_crate "prelum-ipp" "$REPO_ROOT/prelum" "" \
    -p prelum-ipp --lib -- --skip conn::tests:: --skip tls::tests::spki_matches_rcgen

# 117. vinculum-hci (--lib): Bluetooth HCI USB/RTL firmware and device policy allowlist validators.
run_miri_crate "vinculum-hci" "$REPO_ROOT/vinculum" "-Zmiri-disable-isolation" \
    -p vinculum-hci --lib

# 118. atrium-devices (--lib): dispensator device reply framing and generation wrapping (skips Unix socket test).
run_miri_crate "atrium-devices" "$REPO_ROOT/dispensator/devices" "" \
    --lib -- --skip over_a_socket

# 119. peregrinus-bridge (--lib): X11/Wayland bridge budget reserve and raster band geometry.
run_miri_crate "peregrinus-bridge" "$REPO_ROOT/peregrinus/peregrinus-bridge" "" \
    --lib

# 120. atrium-types (--lib): MIME, file extension, and checked magic-bytes detectors.
run_miri_crate "atrium-types" "$REPO_ROOT/atrium-types" "" \
    --lib

# 121. atrium-schema (--lib): schema range-bound classifier and C identifier validators.
run_miri_crate "atrium-schema" "$REPO_ROOT/sdk" "" \
    -p atrium-schema --lib

# 122. atrium-message (--lib): variable-length int, zigzag, and bounded container reader/writer.
run_miri_crate "atrium-message" "$REPO_ROOT/sdk" "" \
    -p atrium-message --lib

# 123. navigator-live-origins (--lib): origin list parsing and HTTPS origin validation (skips flock/file tests).
run_miri_crate "navigator-live-origins" "$REPO_ROOT/navigator-live-origins" "" \
    --lib -- --skip an_origin_is_remembered --skip changes_from_two_navigatords --skip a_change_keeps_the_file --skip a_list_that_does_not_read --skip the_list_is_bounded_and_the_oldest_goes

# 124. navigator-fetch (--lib): URL/IP/range/chunk-advance SSRF and HTTP framing guards (skips socket/policy tests).
run_miri_crate "navigator-fetch" "$REPO_ROOT/navigator-fetch" "" \
    --lib -- --skip dns::tests::over_a_socket --skip dns::tests::a_sign_in_window_never_reaches_the_machine --skip http::tests::headers_that_never_end_are_refused --skip local::tests::a_post_carries_its_type --skip local::tests::one_exchange_per_socket --skip local::tests::a_request_without_a_socket --skip policy_tests::

# 125. mail-compose (--lib): RFC 5322 writer, S/MIME gossip budget, reply quoting, and HTML sanitizer.
run_miri_crate "mail-compose" "$REPO_ROOT/mail/mail-compose" "" \
    --lib

# 126. aura-mlme (--lib): 802.11 MLME management frame, IE, and capability validators (skips OS random/socket beacon test).
run_miri_crate "aura-mlme" "$REPO_ROOT/aura" "" \
    -p aura-mlme --lib -- --skip beacon_parsing_and_security

# 127. crypta-ctl (--lib): VPN privilege-separation grant lattice, name/key validators (skips Unix socket test).
run_miri_crate "crypta-ctl" "$REPO_ROOT/crypta" "" \
    -p crypta-ctl --lib -- --skip over_sockets

# 128. portcullis-oneshot (--lib): uid/limit containment and checked MiB parser (skips process/display socket tests).
run_miri_crate "portcullis-oneshot" "$REPO_ROOT/portcullis" "" \
    -p portcullis-oneshot --lib -- --skip the_uncapped_warning_reaches_the_callers_stderr --skip socket_only_display_translates_through_the_one_shot_lane_and_jaild_policy

# 129. atrium-listen (--lib): socket activation fd-slot bounds, colon matcher, and backoff saturation (skips pipe/Unix socket tests).
run_miri_crate "atrium-listen" "$REPO_ROOT/atrium-listen" "" \
    --lib -- --skip binds_when_nothing_was_handed_over --skip takes_the_inherited_socket_once_and_only_if_it_listens --skip ready_writes_once_to_the_pipe --skip connect_waits_for_a_late_bind_and_honours_its_deadline --skip bind_socket_replaces_stale_but_not_live_or_files

# 130. atrium-inspect (--lib): frame length bounds, I/O throttle basis points, and token validation (skips Unix socket/FIFO tests).
run_miri_crate "atrium-inspect" "$REPO_ROOT/atrium-inspect" "" \
    --lib -- --skip the_link_says_hello_hears_asks_and_notices_the_ide_go --skip bounded_regular_file_rejects_symlinks_and_fifo_without_blocking

# 131. prelum-render (--lib): preview RGB capacity, sheet window, and sheet-count arithmetic (skips Ghostscript/PDF subprocess tests).
run_miri_crate "prelum-render" "$REPO_ROOT/prelum" "" \
    -p prelum-render --lib -- --skip actual_size_lands_where_the_pdf_says --skip fit_grows_and_shrink_does_not --skip landscape_page_is_turned_onto_portrait_paper --skip two_per_sheet_uses_both_halves --skip back_of_sheet_follows_the_printer --skip urf_and_colour --skip rewrite_keeps_drawing_and_nothing_else --skip rewrite_lays_out_like_the_raster_path --skip previews_are_small_and_laid_out_like_the_print

# 132. prelum-status (--lib): saturated offline deadline calculation and job action button routing.
run_miri_crate "prelum-status" "$REPO_ROOT/prelum-status" "" \
    --lib

# 133. vinculum-host (--lib): HCI ACL credit accounting, L2CAP header sizing, and command timeouts.
run_miri_crate "vinculum-host" "$REPO_ROOT/vinculum" "" \
    -p vinculum-host --lib

# 134. vinculum-control (--lib): Bluetooth control frame parser, safe-name check, and BD_ADDR parser.
run_miri_crate "vinculum-control" "$REPO_ROOT/vinculum" "" \
    -p vinculum-control --lib

# 135. vinculum-keys (--lib): Bluetooth bond key record validation and duplicate splitting.
run_miri_crate "vinculum-keys" "$REPO_ROOT/vinculum" "" \
    -p vinculum-keys --lib

# 136. mail-smime (--lib): BER TLV length/header bounds and implicit octet chunk assembly.
run_miri_crate "mail-smime" "$REPO_ROOT/mail/mail-smime" "" \
    --lib

# 137. mail-pgp (--lib): checked OpenPGP expiry timestamps and key usability checks (skips slow keygen under Miri).
run_miri_crate "mail-pgp" "$REPO_ROOT/mail/mail-pgp" "-Zmiri-disable-isolation" \
    --lib -- --skip keys_autocrypt_verify_encrypt

# 138. folium-content (--lib): inline-image span bounds, indexed color lookup offset, and miter limit clamp.
run_miri_crate "folium-content" "$REPO_ROOT/folium-content" "" \
    --lib

# 139. navigator-style (--lib): CSS tokenizer, hex color parser, selector paren depth, and value grammar (skips slow HTML cascade & huge-sheet tests).
run_miri_crate "navigator-style" "$REPO_ROOT/navigator-style" "" \
    --lib -- --skip cascade::tests:: --skip sheet::tests::ceilings_refuse_the_whole_sheet

# 140. navigator-dom (--lib): island URL allowlist, image ceiling checks, and parent-chain cycle bounds (skips html5ever string_cache wildcard test).
run_miri_crate "navigator-dom" "$REPO_ROOT/navigator-dom" "-Zmiri-permissive-provenance" \
    --lib -- --skip an_island_attribute_is_read_back_through_the_list

# 141. capsa-ssh (--lib): SSH-2 binary packet padding, nonce counter bump, wire reader, and AEAD round-trip.
run_miri_crate "capsa-ssh" "$REPO_ROOT/capsa" "" \
    -p capsa-ssh --lib

# 142. capsa-fuse (--no-default-features --lib): FUSE wire header parsing, reply formatting, and aligned dirent lengths (skips filesystem mount test).
run_miri_crate "capsa-fuse" "$REPO_ROOT/capsa" "" \
    -p capsa-fuse --no-default-features --lib -- --skip serves_a_directory_and_nothing_outside_it

# 143. capsa-share (--lib): HTTP chunk bounds, NTLM offset decoding, and SFTP filename invariants (skips TLS/dialer/cert tests).
run_miri_crate "capsa-share" "$REPO_ROOT/capsa" "" \
    -p capsa-share --lib -- --skip the_dialer_connects_and_passes_back --skip tls::tests:: --skip reads_a_generated_certificate

# 144. sigillum-fido (--lib): FIDO2/CTAP2 authdata flag/RP-ID verification and PIN retry saturation.
run_miri_crate "sigillum-fido" "$REPO_ROOT/sigillum" "" \
    -p sigillum-fido --lib

# 145. fresco-render-core (--lib): scenegraph stream framing bounds, pending byte ceiling, and sprite rects (skips slow atlas packing stress suites).
run_miri_crate "fresco-render-core" "$REPO_ROOT/fresco-render-core" "" \
    --lib -- --skip pack::budget_tests:: --skip pack::group_tests::

# 146. sigillumd (--lib): attested credential u16/length checks, DER TLV bounds, and user-store validation (skips filesystem/keychain tests).
run_miri_crate "sigillumd" "$REPO_ROOT/sigillum" "" \
    -p sigillumd --lib -- --skip resolve::tests::labels --skip keys::tests::file_store_round_trips_and_refuses_bad_names

# 147. arca-courier (--lib): HTTP request body byte ceiling, port parsing, and header/URI control guards (skips OAuth HTTP redirect/token listener tests).
run_miri_crate "arca-courier" "$REPO_ROOT/arca/arca-courier" "" \
    --lib -- --skip sign_in_url_and_redirect --skip token_answers

# 148. prelum-browse (--lib): saturated DNS-SD query backoff and deadline monotonic clamping.
run_miri_crate "prelum-browse" "$REPO_ROOT/prelum" "" \
    -p prelum-browse --lib

# 149. prelumd (--lib): checked spool/PDF byte budgets, retry backoff saturation, and caller privilege ACL (skips socket/tempdir tests).
run_miri_crate "prelumd" "$REPO_ROOT/prelum" "" \
    -p prelumd --lib -- --skip sharing_stays_private_until_sigillum_verifies_and_unshare_needs_no_prompt --skip an_unnamed_file_has_no_name --skip work_cannot_list_or_submit_to_a_private_personal_printer --skip store::tests::round_trip

# 150. conditord (--lib): 1 MiB alignment, clamped free-region spans, and fail-closed TPM tier classification (skips slow Argon2id FDE tests).
run_miri_crate "conditord" "$REPO_ROOT/conditor" "" \
    -p conditord --lib -- --skip install::tests::fde_

# 151. dispensator (--lib): zero-alloc SHA-256 base64 fingerprint decode, SSRF dialable check, and username validation (skips tempdir/dir-load tests).
run_miri_crate "dispensator" "$REPO_ROOT/dispensator" "" \
    -p dispensator --lib -- --skip media::tests::session_files --skip plan::tests::a_driver_in_the_catalog --skip rules::tests::load_dir_order_and_strictness

# 152. choragus (--lib): NaN/Inf-safe volume/balance clamps, Game Mode fill bounds, username filter, and frame cap (skips UnixStream/tempdir/getpwuid tests).
run_miri_crate "choragus" "$REPO_ROOT/choragus" "" \
    --lib -- --skip daemon::gamemode_tests::ring_fill_target_and_anti_ducking_apply_and_revert_on_ttl_and_eof --skip volumes::tests::levels_survive_a_restart --skip volumes::tests::a_damaged_file_cannot_amplify --skip volumes::tests::an_outputs_volume_mode_is_kept_and_auto_forgets_it --skip volumes::tests::balance_is_kept_and_clamped --skip volumes::tests::a_user_name_never_escapes_the_directory --skip identity::tests::

# 153. stoa (--lib): control datagram decode, checked hex decode, predictor queue cap, and component validation (skips UnixDatagram/openat/arc4random tests).
run_miri_crate "stoa" "$REPO_ROOT/stoa" "" \
    -p stoa --lib -- --skip link::tests:: --skip persist::tests::save_then_load_is_identity --skip persist::tests::missing_dir_is_empty_state --skip persist::tests::wrong_version_is_empty_state --skip persist::tests::garbage_file_is_empty_state_not_error --skip persist::tests::scrollback_round_trips_and_caps --skip persist::tests::scrollback_retention_drops_oldest --skip persist::tests::remove_scrollback_clears_session --skip persist::tests::a_link_in_the_store_is_not_followed --skip tests::hex_round_trips --skip tests::keys_differ

# 154. stoa-spawn (--lib): checked POSIX PTY read/write errno handling, wait-status decoding, and jail target refusal (skips forkpty tests).
run_miri_crate "stoa-spawn" "$REPO_ROOT/stoa" "" \
    -p stoa-spawn --lib -- --skip runs_a_command_on_a_pty --skip env_override_reaches_the_child --skip cwd_is_honored --skip resize_succeeds

# 155. folium-font (--lib): SFNT table directory pre-allocation/span bounds and Type 1 PFB/charstring offset guards.
run_miri_crate "folium-font" "$REPO_ROOT/folium-font" "" \
    --lib

# 156. mail-store (--lib): checked retry backoff/due addition, descending date_key, and zoned OccurrenceSlot matching (skips redb/tempdir tests).
run_miri_crate "mail-store" "$REPO_ROOT/mail/mail-store" "" \
    --lib -- --skip removal::tests:: --skip drafts::tests:: --skip imports::tests:: --skip people::tests:: --skip calendar::tests::upgrade_indexes_old_cancellations_and_weekly_requests_without_replaying_deliveries --skip dns::tests:: --skip migration_tests:: --skip outbox::tests::

# 157. mail-sync (--lib): UTF-8-safe ASCII timezone parsing, overflow-checked internal_date, UID range caps, and remote frame bounds.
run_miri_crate "mail-sync" "$REPO_ROOT/mail/mail-sync" "" \
    --lib

# 158. arcad (--lib): checked frame lengths, reply bounds, and SSH workspace validation (skips tempdir/TPM/symlink tests).
run_miri_crate "arcad" "$REPO_ROOT/arca/arcad" "" \
    --lib -- \
    --skip courier::tests::labels_retire_and_a_live_duplicate_voids \
    --skip share::tests::retire_and_duplicates_follow_the_courier_rule \
    --skip tpm::tests::discover_slot_boot_files_prefers_slot_and_rejects_symlinks \
    --skip recovery::tests::a_slot_opens_with_its_code_only

# 159. arca-courierd (--lib): checked request length, candidate admission, and pool slot indexing.
run_miri_crate "arca-courierd" "$REPO_ROOT/arca/arca-courierd" "" \
    --lib

# 160. opifex (--lib): linear byte relative-path and link-containment validation plus archive entry/take caps (skips tempdir/socket/exec tests).
run_miri_crate "opifex" "$REPO_ROOT/portcullis" "" \
    -p opifex --lib -- \
    --skip runtime::tests:: \
    --skip archive::tests:: \
    --skip font::tests:: \
    --skip driver::tests::driver_and_firmware_install \
    --skip driver::tests::install_refuses_symlinked_top_files \
    --skip driver::tests::devices_claim_only_what_is_shown \
    --skip moderamen::tests::should_defer_unattended_tick \
    --skip moderamen::tests::socket_fails_open \
    --skip fdpass::tests:: \
    --skip fetch::tests::serve_ \
    --skip app::tests:: \
    --skip sign::tests:: \
    --skip layer::tests::pack \
    --skip layer::tests::install \
    --skip layer::tests::what_ \
    --skip layer::tests::unsigned_needs_the_flag \
    --skip daemon::rebuild_security_tests::validate_exec_bin \
    --skip daemon::rebuild_security_tests::tick_defers \
    --skip daemon::rebuild_security_tests::run_fabrica_bounded \
    --skip daemon::rebuild_security_tests::derive_rebuild_fetch_args

# 161. ostiarius (--lib): lockout duration saturation, GPU trial token/reason validators, and Crockford decode (skips tempdir/socket tests).
run_miri_crate "ostiarius" "$REPO_ROOT/portcullis" "" \
    -p ostiarius --lib -- \
    --skip gpu_trial::tests:: \
    --skip verify::tests:: \
    --skip recovery::tests::crockford_encode_decode_matches_arcad_and_tolerates_formatting \
    --skip tests::a_refused_key \
    --skip tests::background_apps \
    --skip tests::boot_requests \
    --skip tests::cli_login \
    --skip tests::control_handle \
    --skip tests::control_lock \
    --skip tests::control_unlock \
    --skip tests::fus_keeps \
    --skip tests::lock_shows \
    --skip tests::login_binds \
    --skip tests::logout_ \
    --skip tests::no_lock \
    --skip tests::only_forum \
    --skip tests::oobe_ \
    --skip tests::ostiarius_gpu_trial \
    --skip tests::session_apps \
    --skip tests::switching_back \
    --skip tests::the_lock_socket

# 162. sigillum-softkey (--lib): non-zero CTAP CID allocation, U2F APDU bounds, and CTAP2 PIN retry consumption.
run_miri_crate "sigillum-softkey" "$REPO_ROOT/sigillum" "" \
    -p sigillum-softkey --lib

# 163. peregrinus-pack (--lib): runtime arch/app name/version validators and guest file mode sanitization.
run_miri_crate "peregrinus-pack" "$REPO_ROOT/peregrinus/peregrinus-pack" "" \
    --lib

# 164. peregrinus-wrap (--lib): zero-alloc PE32+/ELF64 header field validation, ZIP path/EOCD bounds, and checked tar packing.
run_miri_crate "peregrinus-wrap" "$REPO_ROOT/peregrinus/peregrinus-wrap" "" \
    --lib

# 165. atrium-worker (--lib): checked wire/answer/call header decoding and SCM_RIGHTS fd-count clamping (skips socketpair test).
run_miri_crate "atrium-worker" "$REPO_ROOT/sdk" "" \
    -p atrium-worker --lib -- \
    --skip wire::tests::recv_exact_rejects_msg_ctrunc_when_peer_sends_too_many_fds

# 166. peregrinus-runtime (--lib): checked tar octal/path/symlink-target validation and FFI argc bounds.
run_miri_crate "peregrinus-runtime" "$REPO_ROOT/peregrinus/peregrinus-runtime" "" \
    --lib

# 167. navigator-prerender (--lib): checked peek range/bounds, saturating selector/srcset depth, and bounded report lines (skips process/tempdir/socket tests).
run_miri_crate "navigator-prerender" "$REPO_ROOT/navigator-prerender" "" \
    --lib -- \
    --skip fetch::fetchd_tests:: \
    --skip timing::tests:: \
    --skip serve::tests::this_test_process_is_not_jailed \
    --skip serve::tests::a_blob_ \
    --skip serve::tests::a_child_ \
    --skip serve::tests::a_fetch_ \
    --skip serve::tests::a_report_ \
    --skip serve::tests::fetches_ \
    --skip serve::tests::hints_ \
    --skip serve::tests::images_ \
    --skip serve::tests::launcher_ \
    --skip serve::tests::peeks_ \
    --skip serve::tests::progressive_ \
    --skip serve::tests::stated_

# 168. atrium-net (--lib): DNS name, flap backoff hold-ms, and port validation (skips mDNS/process spawn tests).
run_miri_crate "atrium-net" "$REPO_ROOT/atrium-net" "" \
    -p atrium-net --lib -- \
    --skip spawn::tests::

# 169. fresco-scene-server (--lib): checked texture/grid dimensions, crop overflow guards, and saturating ledger/dedup counters (skips socket/font/window tests).
run_miri_crate "fresco-scene-server" "$REPO_ROOT/fresco-scene-server" "" \
    --lib -- \
    --skip command::envelope_frontend::tests::f0_forum_wm_reconcile_against_frescod \
    --skip text::tests:: \
    --skip window::notification_tests::an_embed_shows_only_while_bound_in_its_parent

# 170. forum-wm (--lib): pure layout, status, media, swipe, and geometry invariants (skips Fresco/socket/tempdir tests).
run_miri_crate "forum-wm" "$REPO_ROOT/forum-wm" "" \
    --lib -- game_mode::tests:: media::tests:: status::tests:: swipe_tests:: w16_tests:: \
    --skip game_mode::tests::telemetry_fifo \
    --skip game_mode::tests::moderamen_socket \
    --skip game_mode::tests::perf_hud \
    --skip game_mode::tests::e2e_frescod

# 171. limen (--lib): checked message rate, placement rect, and workspace name bounds (skips handoff/manifest/share/viewer/ext/idb tests).
run_miri_crate "limen" "$REPO_ROOT/limen" "" \
    --lib -- \
    --skip launch::handoff_tests:: \
    --skip launch::usage_tests:: \
    --skip manifests::tests:: \
    --skip share_target::tests::a_target_waits_for_the_whole_item \
    --skip doc_viewer::tests::thumbnail_messages_have_bounded_rgba \
    --skip editor_ext::tests::a_big_message_goes_in_parts_and_comes_back_whole \
    --skip web_island::idb::tests::every_change_goes_through_the_c_fields_and_back \
    --skip web_island::tests::generated_

# 172. monstrator (--lib): bounded ask reply line, overflow-free sheet cycling, and finite guard geometry (skips UnixStream draw tests).
run_miri_crate "monstrator" "$REPO_ROOT/monstrator" "" \
    --lib -- \
    --skip view::tests::draw_

# 173. fabrica (--lib): zero-alloc safe relative path, checked tar octal/padding, and jaild frame length cap (skips tempdir/filesystem tests).
run_miri_crate "fabrica" "$REPO_ROOT/portcullis" "" \
    -p fabrica --lib -- \
    --skip audit::tests::elf64_auditor \
    --skip fetch::tests:: \
    --skip build::tests::commit_staged_bundle \
    --skip build::tests::cargo_target_cache \
    --skip build::tests::host_cross_config \
    --skip build::tests::lib_soname \
    --skip fleet::tests::stage_file_excl \
    --skip fleet::tests::deterministic_tar_gz \
    --skip rebuild::tests::

# 174. peregrinus-launch (--lib): fail-closed FFI exit-code mapping and bounded CArgv validation.
run_miri_crate "peregrinus-launch" "$REPO_ROOT/peregrinus/peregrinus-launch" "" \
    --lib

# 175. portcullisd (-p portcullisd --lib): checked concurrency, token-bucket step, reload protocol tokens/timeouts, and link line validation (skips filesystem/jail tests).
run_miri_crate "portcullisd" "$REPO_ROOT/portcullis" "" \
    -p portcullisd --lib -- \
    background::tests:: \
    boot_graph::tests:: \
    cdm::tests:: \
    host_mount::tests:: \
    links::tests::the_look_at_a_link \
    ratelimit::tests:: \
    reload_protocol::tests:: \
    w17_tests::

# 176. sigillum-pcsc (-p sigillum-pcsc --lib): bounded transmit/autoalloc sizes and reader-state counts.
run_miri_crate "sigillum-pcsc" "$REPO_ROOT/sigillum" "" \
    -p sigillum-pcsc --lib

# 177. fresco-compute (--lib): checked mask/target words and validated Frame header bounds (skips tier2 JIT fn-ptr provenance/tempdir tests).
run_miri_crate "fresco-compute" "$REPO_ROOT/fresco-compute" "" \
    --lib -- \
    --skip tier2::tests::

# 178. fresco-3d (--lib): bounded op descriptors, mesh span byte lengths, and saturated mesh charging.
run_miri_crate "fresco-3d" "$REPO_ROOT/fresco-3d" "" \
    --lib

# 179. tessera-tools (-p tessera-tools --lib): checked sector offsets, gap/bump allocators, and JSON cursor bounds (skips socket_fails_open).
run_miri_crate "tessera-tools" "$REPO_ROOT/atrium-tessera/rs" "" \
    -p tessera-tools --lib -- \
    --skip game_mode::tests::socket_fails_open

# 180. lyra (--lib): checked graph budget arithmetic, empty channel-map div0 guard, and finite gain ramp coeff (runs fast pure + w17 suites).
run_miri_crate "lyra" "$REPO_ROOT/lyra" "" \
    --lib -- \
    graph::tests:: \
    channels::tests:: \
    gain::tests::steady_gain_just_scales \
    oss::tests:: \
    passthrough::tests:: \
    w17_tests:: \
    --skip oss::tests::open_degrades_cleanly_without_a_device

# 181. libatrium (--lib): bounded keychain sign payload lengths, slice byte checks, and glyph run caps.
run_miri_crate "libatrium" "$REPO_ROOT/libatrium" "" \
    --lib

# 182. navigator-cookies (--lib): bounded content-type bytes, secret splice indices, and redirect steps.
run_miri_crate "navigator-cookies" "$REPO_ROOT/navigator-cookies" "" \
    --lib

# 183. mail-engine (--lib): saturated overdue duration, push counter, and clamped undo/follow-up scheduling (skips clock localtime_r, tempdir, and redb suites).
run_miri_crate "mail-engine" "$REPO_ROOT/mail/mail-engine" "" \
    --lib -- \
    attachments::tests:: \
    dns::tests:: \
    dns_boundary_tests:: \
    export::tests:: \
    lanes::tests:: \
    later::tests:: \
    quick::tests:: \
    search::tests::quick_filters_as_operators \
    w17_tests::

# 184. fenestra-session (--lib): checked unacked byte budgets, finite input rate refills, and bounded link diffs.
run_miri_crate "fenestra-session" "$REPO_ROOT/fenestra-session" "" \
    --lib

# 185. fenestra-view (--no-default-features --lib): clamped output params, checked surface pixel dimensions, and control-free colour host names (skips tempdir and wall-clock rate tests).
run_miri_crate "fenestra-view" "$REPO_ROOT/fenestra-view" "" \
    --no-default-features --lib -- \
    --skip colours::tests::a_picked_colour_is_kept_per_host_and_can_be_forgotten \
    --skip tests::a_host_changing_its_chrome_every_frame_is_redrawn_at_most_the_budget

# 186. atrium-storage (-p atrium-storage --lib): zero-alloc ATRIUM_APP_DATA byte parser and fail-closed Sealed guard.
run_miri_crate "atrium-storage" "$REPO_ROOT/sdk" "" \
    -p atrium-storage --lib

# 187. cargo-atrium (-p cargo-atrium --lib): overflow-safe ELF64 slice bounds, vaddr translation, and PT_DYNAMIC stepping (skips filesystem/tempdir/process tests).
run_miri_crate "cargo-atrium" "$REPO_ROOT/sdk" "" \
    -p cargo-atrium --lib -- \
    bundle::tests::reads_dynamic \
    check::tests:: \
    fuzz::tests:: \
    w17_tests::

# 188. vinculum-atrium-audio (--lib): saturating initial delay frames, checked stereo PCM length, and non-zero sample-rate duration bounds (skips UnixListener socket tests).
run_miri_crate "vinculum-atrium-audio" "$REPO_ROOT/vinculum-atrium-audio" "" \
    --lib -- \
    w17_tests::

# 189. atrium-gpu-rs (--lib): NUL-free cdev path checks, checked page-aligned BO map lengths, and non-negative mmap offsets.
run_miri_crate "atrium-gpu-rs" "$REPO_ROOT/atrium-gpu-rs" "" \
    --lib

# 190. fresco-split (--lib): overflow-safe frame/pixel slot byte sizes and OUTPUT_IMPORT stride/cap validation.
run_miri_crate "fresco-split" "$REPO_ROOT/fresco-split" "" \
    --lib

# 191. officina-pict (--lib): checked WMF/EMF u16/u32 reads, DIB stride/byte bounds, and render dim guards.
run_miri_crate "officina-pict" "$REPO_ROOT/officina-pict" "" \
    --lib

# 192. officina-draw (--lib): finite chart box bounds, safe series palette indexing, and bounded legend/bin counts (skips 1M-point benchmark).
run_miri_crate "officina-draw" "$REPO_ROOT/officina-draw" "" \
    --lib -- \
    --skip a_million_points_stay_a_few_hundred_shapes

# 193. officina-shapes (--lib): i128 adjust scaling without overflow and finite preset coordinate clamping (skips full 187-preset table build).
run_miri_crate "officina-shapes" "$REPO_ROOT/officina-shapes" "" \
    --lib -- \
    --skip presets::tests::

# 194. officina-spell (--lib): bounded COMPOUNDMIN, checked compound slicing range, and u32 token spans (skips SCOWL en_US.dic / exhaustive edit-2 suggest tests).
run_miri_crate "officina-spell" "$REPO_ROOT/officina-spell" "" \
    --lib -- \
    --skip english_words_check \
    --skip suggestions \
    --skip words_in_text \
    --skip hostile_files_load_or_fail_cleanly

# 195. officina-grid (--lib): underflow-safe Rect spans, saturating cell counts, and bounded byte A1 col/row parsing (fast subset).
run_miri_crate "officina-grid" "$REPO_ROOT/officina-grid" "" \
    --lib -- \
    addr::w18_tests \
    axis_ids:: \
    column::tests::sizes

# 196. folium-render (--lib): checked RGBA buffer sizes, alpha-mask compatibility, and div-zero-safe downsample dims.
run_miri_crate "folium-render" "$REPO_ROOT/folium-render" "" \
    --lib

# 197. atrium-pdf (--lib): finite zoom scale quantization, bounded viewport tile grid, and total-order tile sorting (skips simd-adler32 compressed export tests).
run_miri_crate "atrium-pdf" "$REPO_ROOT/atrium-pdf" "" \
    --lib -- \
    tile_cache_keeps_budget \
    layout_fits_and_finds_pages \
    w18_tests

# 198. atrium-rdna4-cmd (--lib): validated PM4 type-3 headers, div-zero/oversize-safe NOP padding, and VA-overflow-safe DMA chunking.
run_miri_crate "atrium-rdna4-cmd" "$REPO_ROOT/atrium-rdna4-cmd" "" \
    --lib

# 199. atrium-spv-frontend (--lib): aligned SPIR-V header/step walking and checked inlining budgets.
run_miri_crate "atrium-spv-frontend" "$REPO_ROOT/atrium-spv-frontend" "" \
    --lib

# 200. atrium-rdna4-compiler (--lib): bounded branch patch sites/offsets and overflow-safe DS address offsets (fast asm + coalesce subset).
run_miri_crate "atrium-rdna4-compiler" "$REPO_ROOT/atrium-rdna4-compiler" "" \
    --lib -- \
    asm::w18_tests \
    coalesce::tests::

# 201. atrium-spv-runtime (--lib): unaligned texel load/store safety, i64 wrap math for n<=0/MAX, and checked table/texel bounds (skips Miri fn-ptr-int & powi jitter tests).
run_miri_crate "atrium-spv-runtime" "$REPO_ROOT/atrium-spv-runtime" "" \
    --lib -- \
    --skip descriptor_table_layout_round_trips \
    --skip image_table_builder_round_trips \
    --skip ssbo_table_header_populates_sink_and_num_workgroups_helper \
    --skip f32_to_f16_special_cases

# 202. atrium-rdna4-rt (--lib): 1024-bit BVH node bit-span guards and power-of-two SBT alignment without overflow.
run_miri_crate "atrium-rdna4-rt" "$REPO_ROOT/atrium-rdna4-rt" "" \
    --lib

# 203. fresco-text (--lib): positive finite font scale, checked shelf packing, and u16 glyph-quad index bounds.
run_miri_crate "fresco-text" "$REPO_ROOT/fresco-text" "" \
    --lib

# 204. pergola-gamepad (--lib): nonfinite and dz>=1.0 deadzone guards plus clamped axis normalization.
run_miri_crate "pergola-gamepad" "$REPO_ROOT/pergola-gamepad" "" \
    --lib

# 205. fresco-client (--lib): bounded UI scale sanitization and clamped MonoAtlas subrects.
run_miri_crate "fresco-client" "$REPO_ROOT/fresco-client" "" \
    --lib

# 206. atrium-workspaces (--lib): workspace name & RFC-1123 host byte validation plus finite row layout coordinates.
run_miri_crate "atrium-workspaces" "$REPO_ROOT/atrium-workspaces" "" \
    --lib

# 207. atrium-gir (--lib): bounds-checked ValueId types in verify() and checked image dims/coords in interp.
run_miri_crate "atrium-gir" "$REPO_ROOT/atrium-gir" "" \
    --lib

# 208. atrium-rdna4 (--lib): CODE_ALIGN code/scratch alignment, waves>0, VA range overflow, and 3D grid overflow guards.
run_miri_crate "atrium-rdna4" "$REPO_ROOT/atrium-rdna4" "" \
    --lib

# 209. fresco-vulkan (--lib): checked op/glyph buffer sizes, bounded memory_type_count<=32, and region offset guards (skips dlopen & leak-by-design timeout tests).
run_miri_crate "fresco-vulkan" "$REPO_ROOT/fresco-vulkan" "" \
    --lib -- \
    --skip 'headless::tests::' \
    --skip pending_fence_device_loss_and_timeout_isolate_sibling_and_allow_clean_recovery

# 210. pergola (--lib): scroll physics/viewport finite clock & positive zoom guards without i64 overflow (pure scroll suite under Miri).
run_miri_crate "pergola" "$REPO_ROOT/pergola" "" \
    --lib -- \
    scroll::

# 211. atrium-chrome (--lib): command palette saturating selection, finite width truncation, and finite segment floors (skips UnixStream tests).
run_miri_crate "atrium-chrome" "$REPO_ROOT/atrium-chrome" "" \
    --lib -- \
    w19_tests

# 212. forum-shelf (--lib): finite clock/snooze deadline guards and bounded queue trim (skips O_NOFOLLOW praeco seat file tests).
run_miri_crate "forum-shelf" "$REPO_ROOT/forum-shelf" "" \
    --lib -- \
    --skip locked_seat_redacts_reminder_title_location_body_and_actions \
    --skip quiet_hours_suppress_intrusive_alerts_preserve_silent_review_and_isolate_personas \
    --skip shelf_starts_fail_closed_and_denies_missing_unreadable_or_inactive_seat

# 213. prelum-sheet (--lib): checked PWG paper_pt bounds, dest index clamping, and step_sheet_index (pure sheet suite).
run_miri_crate "prelum-sheet" "$REPO_ROOT/prelum-sheet" "" \
    --lib -- \
    sheet::

# 214. opifex-sheet (--lib): overflow-safe runtime pagination and row focus stepping (skips UnixStream view::tests).
run_miri_crate "opifex-sheet" "$REPO_ROOT/opifex-sheet" "" \
    --lib -- \
    --skip 'view::tests::'

# 215. share-sheet (--lib): person path-traversal rejection, valid app choices, and bounded pending embed admission.
run_miri_crate "share-sheet" "$REPO_ROOT/share-sheet" "" \
    --lib

# 216. sigillum-ui (--lib): bounded row focus stepping and NUL-free secret byte admission (pure sheet + keymap suites).
run_miri_crate "sigillum-ui" "$REPO_ROOT/sigillum/sigillum-ui" "" \
    --lib -- \
    sheet:: keymap::

# 217. arca-ui (--lib): overflow-safe offer selection, NUL-free secret typing, and clamped slice zeroizing (pure field + keymap suites).
run_miri_crate "arca-ui" "$REPO_ROOT/arca/arca-ui" "" \
    --lib -- \
    field:: keymap::

# 218. curia (--lib): bounds-safe EAP TLS lookup, method cycling, and cert username validation (pure network suite).
run_miri_crate "curia" "$REPO_ROOT/curia" "" \
    --lib -- \
    network::

# 219. atrium-oobe (--lib): strict RFC-1123 hostname label validation, username checks, and file read cap (oobe_config suite).
run_miri_crate "atrium-oobe" "$REPO_ROOT/atrium-oobe" "" \
    --lib -- \
    oobe_config::

# 220. atrium-calendar (--lib): checked snooze deadlines, trigger windows, and revision increments (pure store::reminders suite).
run_miri_crate "atrium-calendar" "$REPO_ROOT/atrium-calendar" "" \
    --lib -- \
    store::reminders::

# 221. atrium-install-tui (-p atrium-install-tui --lib): bounded MAX_PROMPT_LINE_BYTES line reads and FDE secret/fd limits.
run_miri_crate "atrium-install-tui" "$REPO_ROOT/conditor" "" \
    -p atrium-install-tui --lib

# 222. atrium-artifex-ext (-p atrium-artifex-ext --lib): pre-extend MAX_FRAMER_BUF cap, overflow-safe Content-Length total, and safe workspace relative URIs (skips slow 200KB LSP split test).
run_miri_crate "atrium-artifex-ext" "$REPO_ROOT/sdk" "" \
    -p atrium-artifex-ext --lib -- \
    --skip a_session_reads_lsp_and_commands_and_answers

# 223. forum-bar (--lib): bounded control-stripped owner labels, pluralization, and focused surface lookup.
run_miri_crate "forum-bar" "$REPO_ROOT/forum-bar" "" \
    --lib

# 224. forum-dock (--lib): pin ID byte validation rejecting comments/control chars and MAX_PINS admission bounds (skips disk save test).
run_miri_crate "forum-dock" "$REPO_ROOT/forum-dock" "" \
    --lib -- \
    pins:: --skip saved_pins_load_back

# 225. officina-chrome (--lib): finite non-negative ribbon widths, tab index clamping, and bounded title widths (pure ribbon::w20_tests).
run_miri_crate "officina-chrome" "$REPO_ROOT/officina-chrome" "" \
    --lib -- \
    ribbon::w20_tests

# 226. navigator-ui (--lib): history row caps, trail place bounds, and checked day-age subtraction (pure history::w20_tests; skips SystemTime tests).
run_miri_crate "navigator-ui" "$REPO_ROOT/navigator-ui" "" \
    --lib -- \
    history::w20_tests

# 227. atrium-install (-p atrium-install --lib): WizardStep 1-based bounds, log ring cap, and clamped install percentage (pure state::w20_tests).
run_miri_crate "atrium-install" "$REPO_ROOT/conditor" "" \
    -p atrium-install --lib -- \
    state::w20_tests

# 228. artifex (-p artifex --lib): pre-extend MAX_DECODER_BUF OOM guard, checked LSP frame end, and bounded UTF-32 columns (pure lsp suite).
run_miri_crate "artifex" "$REPO_ROOT/artifex" "" \
    -p artifex --lib -- \
    lsp::

# 229. artifex-syntax (-p artifex-syntax --lib): clamped highlight line/byte windows and checked chunk offsets (pure w20_tests; avoids C tree-sitter FFI).
run_miri_crate "artifex-syntax" "$REPO_ROOT/artifex" "" \
    -p artifex-syntax --lib -- \
    w20_tests

# 230. md-links (-p md-links --lib): MAX_DISTANCE_CHARS distance cap, MAX_HEADINGS bound, per-line MAX_PROBLEMS break, and checked anchor spans.
run_miri_crate "md-links" "$REPO_ROOT/artifex" "" \
    -p md-links --lib

# 231. todo-lens (-p todo-lens --lib): checked word windows, MAX_WALK_DEPTH recursion guard, and MAX_TODOS cap (skips temp-dir tree walk).
run_miri_crate "todo-lens" "$REPO_ROOT/artifex" "" \
    -p todo-lens --lib -- \
    --skip a_tree_without_hidden_folders_targets_or_links

# 232. atrium-assets (-p atrium-assets --lib): non-zero decode box bounds, checked_rgba_len overflow guard, and byte-level asset name validation (skips /dev/null open).
run_miri_crate "atrium-assets" "$REPO_ROOT/sdk" "" \
    -p atrium-assets --lib -- \
    --skip answers_are_checked

# 233. aqueduct-conformance (--lib): disjoint control/scene opcode ranges and wire header encode/decode roundtrip invariants.
run_miri_crate "aqueduct-conformance" "$REPO_ROOT/aqueduct-conformance" "" \
    --lib

# 234. atrium-spv-backend-bespoke-x86 (--lib): empty-VCode intervals safety, bounds-checked BitSet access, and reserved scratch/rsp exclusions (regalloc::w20_tests).
run_miri_crate "atrium-spv-backend-bespoke-x86" "$REPO_ROOT/atrium-spv-backend-bespoke-x86" "" \
    --lib -- \
    regalloc::w20_tests

# 235. atrium-gpu-amd-rs-host-tests (--lib): overflow-safe firmware le16/le32 & Region bounds and pure GPU kmod parsers (skips 4K-prefix r9700_ipinfo loop).
run_miri_crate "atrium-gpu-amd-rs-host-tests" "$REPO_ROOT/atrium-gpu-amd/rs-host-tests" "" \
    --lib -- \
    --skip tests::r9700_ipinfo

# 236. atrium-spv-tests (--lib): finite non-negative AbsEpsilon tolerance validation and checked pixel buffer length (pixels suite).
run_miri_crate "atrium-spv-tests" "$REPO_ROOT/atrium-spv-tests" "" \
    --lib -- \
    pixels::

# 237. navigator-fontset (--lib): weight_for_bold mapping, 71-byte blake3 pinned address validation, and SOURCES count.
run_miri_crate "navigator-fontset" "$REPO_ROOT/navigator-fontset" "" \
    --lib

# 238. navigator-page (--lib): finite fit_picture guards, UTF-8 char-boundary prefix clamp, and scaled_axis_target bounds (w21_tests).
run_miri_crate "navigator-page" "$REPO_ROOT/navigator-page" "" \
    --lib -- \
    w21_tests

# 239. pergola-richtext (--lib): document-ordered selection, UTF-8 caret clamping, and bounded review_at indexing (editor::w21_tests).
run_miri_crate "pergola-richtext" "$REPO_ROOT/pergola-richtext" "" \
    --lib -- \
    editor::w21_tests

# 240. officina-pdf (--lib): MAX_SELECTED_PAGES span DoS cap, channel extraction bounds, and finite pt conversion (w21_tests).
run_miri_crate "officina-pdf" "$REPO_ROOT/officina-pdf" "" \
    --lib -- \
    w21_tests

# 241. officina-slides (--lib): overflow-safe Rect::contains, MAX_SLIDES/MAX_SHAPES admission checks, and Slot roundtrip (model::w21_tests).
run_miri_crate "officina-slides" "$REPO_ROOT/officina-slides" "" \
    --lib -- \
    model::w21_tests

# 242. officina-diagram (--lib): finite arrowhead length/style bounds and Visio dash none predicate (arrows::w21_tests).
run_miri_crate "officina-diagram" "$REPO_ROOT/officina-diagram" "" \
    --lib -- \
    arrows::w21_tests

# 243. atrium-mail (--lib): ASCII hex decode, allocation-free scanner subdomain match, and PEEL_MAX depth check (links::w21_tests).
run_miri_crate "atrium-mail" "$REPO_ROOT/mail/atrium-mail" "" \
    --lib -- \
    links::w21_tests

# 244. atrium-media-decode (-p atrium-media-decode --lib): checked strided plane lengths, bit-depth shift bounds, and saturating 8-bit quantization (convert::w21_tests).
run_miri_crate "atrium-media-decode" "$REPO_ROOT/atrium-player" "" \
    -p atrium-media-decode --lib -- \
    convert::w21_tests

# 245. atrium-player (-p atrium-player --lib): overflow-safe PCM ring byte capacity, cursor validation, and finite clamped sample sanitization (ring::w21_tests).
run_miri_crate "atrium-player" "$REPO_ROOT/atrium-player" "" \
    -p atrium-player --lib -- \
    ring::w21_tests

# 246. atrium-write (--lib): autocorrect token ASCII-control/length bounds, entry capacity, and delimiter mapping invariant (autocorrect::w21_tests).
run_miri_crate "atrium-write" "$REPO_ROOT/atrium-write" "" \
    --lib -- \
    autocorrect::w21_tests

# 247. atrium-slides (--lib): MAX_MEDIA length bound, journal Record tag 1..=6 validation, and UNDO_LIMIT clamp (doc::w21_tests).
run_miri_crate "atrium-slides" "$REPO_ROOT/atrium-slides" "" \
    --lib -- \
    doc::w21_tests

# 248. atrium-diagram (--lib): overflow-safe cyclic find-match stepping and checked shape-text byte budget (find::w21_tests).
run_miri_crate "atrium-diagram" "$REPO_ROOT/atrium-diagram" "" \
    --lib -- \
    find::w21_tests

# 249. atrium-sheets (--lib): overflow-safe mention slot indexing, MAX_TEXT comment validation, and slot resolution (comment::w21_tests).
run_miri_crate "atrium-sheets" "$REPO_ROOT/atrium-sheets" "" \
    --lib -- \
    comment::w21_tests

# 250. cryptad (-p cryptad --bin atrium-cryptad): validated VPN profile name, host label, and traversal-free path bytes (profile::w22_tests).
run_miri_crate "cryptad" "$REPO_ROOT/crypta" "" \
    -p cryptad --bin atrium-cryptad -- \
    profile::w22_tests

# 251. crypta-engine (-p crypta-engine --bin atrium-crypta-ac): IPv4 header length, one's-complement checksum fold, and bounded probe-reply check (gp_esp::w22_tests).
run_miri_crate "crypta-engine" "$REPO_ROOT/crypta" "" \
    -p crypta-engine --bin atrium-crypta-ac -- \
    gp_esp::w22_tests

# 252. fenestrad (--bin fenestrad): non-root uid/gid checks, privsep message bounds, and supplementary group invariant (privsep::w22_tests).
run_miri_crate "fenestrad" "$REPO_ROOT/fenestrad" "" \
    --bin fenestrad -- \
    privsep::w22_tests

# 253. memfed (--bin memfed): pressure saturation, lease capacity guard, and control frame length bounds (w22_tests).
run_miri_crate "memfed" "$REPO_ROOT/memfed" "" \
    --bin memfed -- \
    w22_tests

# 254. memoryd (--bin memoryd): overflow-safe free_mib accounting, posture clamping, and member PID validation (w22_tests).
run_miri_crate "memoryd" "$REPO_ROOT/memoryd" "" \
    --bin memoryd -- \
    w22_tests

# 255. vinculumd (-p vinculumd --bin vinculumd): saturating pairable deadline, bond upgrade policy, and keyboard bond rules (policy::w22_tests).
run_miri_crate "vinculumd" "$REPO_ROOT/vinculum" "" \
    -p vinculumd --bin vinculumd -- \
    policy::w22_tests

# 256. portcullis-cli (-p portcullis-cli --bin portcullis): exit code clamping, exec mode allowlist, and positive CPU percentage parser (piped::w22_tests).
run_miri_crate "portcullis-cli" "$REPO_ROOT/portcullis" "" \
    -p portcullis-cli --bin portcullis -- \
    piped::w22_tests

# 257. aura-air (-p aura-air --bin aura-air): empty-slice-safe management/QoS frame classification, CCMP header decode, and BIP key ID check (crypt::w22_tests).
run_miri_crate "aura-air" "$REPO_ROOT/aura" "" \
    -p aura-air --bin aura-air -- \
    crypt::w22_tests

# 258. aura-keys (-p aura-keys --bin aura-keys): checked Arca request/reply lengths and SSID byte-length bounds (creds::w22_tests).
run_miri_crate "aura-keys" "$REPO_ROOT/aura" "" \
    -p aura-keys --bin aura-keys -- \
    creds::w22_tests

# 259. atrium-player-decode (-p atrium-player-decode --bin atrium-player-decode): saturating decode cursor advance, remaining ahead, and gap checks (store::w22_tests).
run_miri_crate "atrium-player-decode" "$REPO_ROOT/atrium-player" "" \
    -p atrium-player-decode --bin atrium-player-decode -- \
    store::w22_tests

# 260. memprobe (--no-default-features --bin memprobe): trailing-byte-complete same_filled check, saturating packed cost, and histogram binning (analysis::w22_tests).
run_miri_crate "memprobe" "$REPO_ROOT/memprobe" "" \
    --no-default-features --bin memprobe -- \
    analysis::w22_tests

# 261. carillon-guest (--bin carillon-guest): ioctl encoding fields, checked scanout byte length, and BO allocation size guard (scanout::w22_tests).
run_miri_crate "carillon-guest" "$REPO_ROOT/carillon-guest" "" \
    --bin carillon-guest -- \
    scanout::w22_tests

# 262. navigator-settings (--bin navigator-settings): pagination slice bounds, store path byte validation, and scheme stripping (w22_tests).
run_miri_crate "navigator-settings" "$REPO_ROOT/navigator-settings" "" \
    --bin navigator-settings -- \
    w22_tests

# 263. atrium-vk-icd (--lib): pipeline cache header validation, overflow-safe entry bounds, and bounded resource tracking (residency::w23_tests).
run_miri_crate "atrium-vk-icd" "$REPO_ROOT/atrium-vk-icd" "" \
    --lib -- \
    residency::w23_tests

# 264. vestibulum (--bin vestibulum): lock-mode exit guard, credential checks, and bounded ostiarius reply lengths (w23_tests).
run_miri_crate "vestibulum" "$REPO_ROOT/vestibulum" "" \
    --bin vestibulum -- \
    w23_tests

# 265. atrium-edit-socket (--bin atrium-edit-socket): UTF-8 char-boundary clamping and overflow-safe scroll offsets (buffer::w23_tests).
run_miri_crate "atrium-edit-socket" "$REPO_ROOT/atrium-edit-socket" "" \
    --bin atrium-edit-socket -- \
    buffer::w23_tests

# 266. atrium-find-socket (--bin atrium-find-socket): zero-visible/overflow-safe selection stepping and NUL preview detection (w23_tests).
run_miri_crate "atrium-find-socket" "$REPO_ROOT/atrium-find-socket" "" \
    --bin atrium-find-socket -- \
    w23_tests

# 267. forum-overview (--bin forum-overview): bounded overview card count, focus index lookup, and widget key separation (w23_tests).
run_miri_crate "forum-overview" "$REPO_ROOT/forum-overview" "" \
    --bin forum-overview -- \
    w23_tests

# 268. atrium-splash (--bin atrium-splash): bounded splash dimensions, stride/row slice bounds, and RGBA->BGRA swizzle (w23_tests).
run_miri_crate "atrium-splash" "$REPO_ROOT/atrium-splash" "" \
    --bin atrium-splash -- \
    w23_tests

# 269. vinculum-ctl (-p vinculum-ctl --bin vinculum-ctl): clamped scan/wait timeouts, 6-digit passkey range, and confirmation policy (w23_tests).
run_miri_crate "vinculum-ctl" "$REPO_ROOT/vinculum" "" \
    -p vinculum-ctl --bin vinculum-ctl -- \
    w23_tests

# 270. aura-sim-check (-p aura-sim-check --bin aura-sim-check): short-frame-safe sim header decode, checked body len, and checksum (w23_tests).
run_miri_crate "aura-sim-check" "$REPO_ROOT/aura" "" \
    -p aura-sim-check --bin aura-sim-check -- \
    w23_tests

# 271. vinculum-probe (-p vinculum-probe --bin vinculum-probe): clamped scan seconds, MSB-first BT addr bytes, and RSSI sign cast (w23_tests).
run_miri_crate "vinculum-probe" "$REPO_ROOT/vinculum" "" \
    -p vinculum-probe --bin vinculum-probe -- \
    w23_tests

# 272. aura-ctl (-p aura-ctl --bin aura-ctl): printable ASCII SSID check, security mode selection, and ISO country code check (w23_tests).
run_miri_crate "aura-ctl" "$REPO_ROOT/aura" "" \
    -p aura-ctl --bin aura-ctl -- \
    w23_tests

# 273. aqueduct-echo (--bin aqueduct-echo-server): class filtering, exact CAS hash payload check, and BYE dispatch (w23_tests).
run_miri_crate "aqueduct-echo" "$REPO_ROOT/aqueduct-echo" "" \
    --bin aqueduct-echo-server -- \
    w23_tests

# 274. navigator-forms (-p navigator-forms --lib): strict hex decoding (no %+X), UTF-8 prefix bound, and HTTPS origin authority guard (w23_tests).
run_miri_crate "navigator-forms" "$REPO_ROOT/navigator-page" "" \
    -p navigator-forms --lib -- \
    w23_tests

# 275. atrium-paint (--bin atrium-paint): clamped poll duration, NUL-free CString byte sanitization, and window close filter (w23_tests).
run_miri_crate "atrium-paint" "$REPO_ROOT/atrium-paint" "" \
    --bin atrium-paint -- \
    w23_tests

# 276. sysfil-probe (--bin sysfil-probe): temp dir name validation, 4-byte ping check, and worker token invariant (w23_tests).
run_miri_crate "sysfil-probe" "$REPO_ROOT/scripts/sysfil/sysfil-probe" "" \
    --bin sysfil-probe -- \
    w23_tests

# 277. atrium-rdna4-oracle (--lib): zero-record-size rejection and permutation-independent record sorting (w24_tests).
run_miri_crate "atrium-rdna4-oracle" "$REPO_ROOT/atrium-rdna4-oracle" "" \
    --lib -- \
    w24_tests

# 278. vestibulum-macos (--bin vestibulum-macos): service-name validation, bounded sign-request framing, and keyfile format constants (w24_tests).
run_miri_crate "vestibulum-macos" "$REPO_ROOT/vestibulum-macos" "" \
    --bin vestibulum-macos -- \
    w24_tests

# 279. atrium-tier2-fresco-bridge (--lib): overflow-safe RGBA sizing and bounded damage-rect checks (w24_tests).
run_miri_crate "atrium-tier2-fresco-bridge" "$REPO_ROOT/atrium-tier2-fresco-bridge" "" \
    --lib -- \
    w24_tests

# 280. fresco-aqueduct-bridge (--lib): bounded glyph-run payload allocation and finite bearing offset folding (w24_tests).
run_miri_crate "fresco-aqueduct-bridge" "$REPO_ROOT/fresco-aqueduct-bridge" "" \
    --lib -- \
    w24_tests

# 281. praeco-macos (--bin praeco-macos): bounded LP-strings/envelopes, overflow-safe civil dates, and AppleScript sanitization (w24_tests).
run_miri_crate "praeco-macos" "$REPO_ROOT/praeco-macos" "" \
    --bin praeco-macos -- \
    w24_tests

# 282. forum-demo (--bin forum-demo): strict dark-mode CLI match, bounded socket paths, and validated window dimensions (w24_tests).
run_miri_crate "forum-demo" "$REPO_ROOT/forum-demo" "" \
    --bin forum-demo -- \
    w24_tests

# 283. atrium-trace (--lib): JSON-safe trace name/phase sanitization and checked ThreadId parsing (w24_tests).
run_miri_crate "atrium-trace" "$REPO_ROOT/atrium-trace/rust" "" \
    --lib -- \
    w24_tests

# 284. hospes-cdm-check (-p hospes-cdm-check --bin hospes-cdm-check): overflow-safe take_slice, subsample/blob caps, and checked vector parsing (w25_tests).
run_miri_crate "hospes-cdm-check" "$REPO_ROOT/hospes" "" \
    -p hospes-cdm-check --bin hospes-cdm-check -- \
    w25_tests

# 285. atrium-test-client (--bin atrium-test-client): bounded socket path validation and finite positive rect/path param checks (w25_tests).
run_miri_crate "atrium-test-client" "$REPO_ROOT/atrium-test-client" "" \
    --bin atrium-test-client -- \
    w25_tests

# 286. tabellarius-macos (--bin tabellarius-macos): token validation, checked subscribe payload slicing, and checked wire caps (w25_tests).
run_miri_crate "tabellarius-macos" "$REPO_ROOT/tabellarius-macos" "" \
    --bin tabellarius-macos -- \
    w25_tests

# 287. navigator-backend (--lib): URL scheme length/allowlist cap and case-insensitive javascript/vbscript scheme blocking (w25_tests).
run_miri_crate "navigator-backend" "$REPO_ROOT/navigator-backend" "" \
    --lib -- \
    w25_tests

# 288. navigator-media (--lib): control-byte rejection, empty/slash net authority rejection, and http(s)-only scheme checks (w25_tests).
run_miri_crate "navigator-media" "$REPO_ROOT/navigator-media" "" \
    --lib -- \
    w25_tests

# 289. pergola-document (--lib): face index partitioning, saturating Skipped counters, and overflow-safe clip bounds (w25_tests).
run_miri_crate "pergola-document" "$REPO_ROOT/pergola-document" "" \
    --lib -- \
    w25_tests

# 290. scrinium (--test state_machine -- miri_smoke): valid_name/natural invariants, Proto/address checks, shares::parse_list bounds, and workbook grant-ring invariants.
run_miri_crate "scrinium" "$REPO_ROOT/scrinium" "" \
    --test state_machine -- \
    miri_smoke

# 291. officina-convert (--lib -- zip::tests::w24_tests): overflow-safe LE readers, entry compression caps, and raw_slice header bounds.
run_miri_crate "officina-convert" "$REPO_ROOT/officina-convert" "" \
    --lib -- \
    zip::tests::w24_tests

# 292. officina-text (--lib -- tree::tests::w24_tests): bounds-clamped Fenwick prefix, saturating Fenwick updates, and empty-tree OOB lookup safety.
run_miri_crate "officina-text" "$REPO_ROOT/officina-text" "" \
    --lib -- \
    tree::tests::w24_tests

# 293. mail-office-copy (--no-default-features --lib -- w26_tests): bounded page count and checked twips/pixel/RGB sizing.
run_miri_crate "mail-office-copy" "$REPO_ROOT/mail/mail-office-copy" "" \
    --no-default-features --lib -- \
    w26_tests

# Note: `atrium-message-derive` (`proc-macro = true`) is host-tested (`w25_tests`) since
# Miri and Kani do not execute proc-macro crate targets directly.

validate_only_seen
if [ "$LIST_ONLY" -eq 1 ]; then
    exit 0
fi
if [ "$FILTERED" -eq 1 ]; then
    if [ "$SELECTED_COUNT" -eq 0 ]; then
        echo "miri: 0 suites matched filters"
        exit 0
    fi
    GATE_EXPECT=$SELECTED_COUNT
fi

gate_end
