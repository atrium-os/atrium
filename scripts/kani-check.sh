#!/bin/sh
# Run Kani bounded model checking across the Atrium and Vaahana verification crates.
#
# Usage:
#   sh scripts/kani-check.sh [--only crate1,crate2] [--shard K/N] [--changed-from REF] [--list]
#
# Runs from a clean temporary working directory with --manifest-path so Cargo
# does not inherit the repo's cross-compile .cargo/config.toml (build-std /
# shared build-dir / codesign runner).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VAAHANA_ROOT="${VAAHANA_ROOT:-$(cd "$ROOT/../vaahana" 2>/dev/null && pwd || true)}"

. "$ROOT/scripts/lib/gate.sh"

ONLY_LIST=""
SHARD_IDX=0
SHARD_TOTAL=0
CHANGED_FROM=""
LIST_ONLY=0
FILTERED=0

kani_usage() {
    cat <<'EOF'
Usage: sh scripts/kani-check.sh [OPTIONS]

Options:
  --only LIST           Comma-separated crate names to verify (repeatable)
  --shard K/N           Run deterministic round-robin shard K of N (1 <= K <= N)
  --changed-from REF    Select crates affected since git ref REF (via verif-select.py)
  --list                Print selected crate names without running Kani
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
            kani_usage
            exit 0
            ;;
        *)
            gate_abort "unknown argument: $1"
            ;;
    esac
done

if [ -n "$CHANGED_FROM" ]; then
    command -v python3 >/dev/null 2>&1 || gate_abort "python3 not found for --changed-from"
    sel_out="$(python3 "$ROOT/scripts/verif-select.py" --tool kani --changed-from "$CHANGED_FROM" --format csv)" || gate_abort "verif-select.py failed"
    case "$sel_out" in
        NONE)
            if [ -z "$ONLY_LIST" ]; then
                echo "kani: 0 crates affected by changes since $CHANGED_FROM"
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

if [ "${SKIP_VAAHANA:-0}" = "1" ] || [ -z "$VAAHANA_ROOT" ] || [ ! -f "$VAAHANA_ROOT/crates/vaahana-x86-sys/Cargo.toml" ]; then
    RUN_VAAHANA=0
    gate_begin kani 568
else
    RUN_VAAHANA=1
    gate_begin kani 570
fi

WORK=""
cleanup_kani_work() {
    if [ -n "$WORK" ]; then
        rm -rf "$WORK"
    fi
}
trap cleanup_kani_work EXIT

if [ "$LIST_ONLY" -eq 0 ]; then
    if ! command -v cargo-kani >/dev/null 2>&1; then
        gate_abort "cargo-kani not found in PATH"
    fi

    WORK="$(mktemp -d "${TMPDIR:-/tmp}/kani-check.XXXXXX")"

    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${TMPDIR:-/tmp}/atrium-kani-target}"

    # Kani's bundled nightly-2026-08-21 rust-lld needs libLLVM.dylib from its
    # toolchain lib/ directory when vaahana-x86-sys/build.rs links C helpers.
    KANI_TOOLCHAIN_LINK="$(ls -d "${KANI_HOME:-$HOME/.kani}"/kani-*/toolchain 2>/dev/null | tail -1 || true)"
    if [ -n "$KANI_TOOLCHAIN_LINK" ]; then
        KANI_TOOLCHAIN_DIR="$(readlink "$KANI_TOOLCHAIN_LINK" 2>/dev/null || printf '%s' "$KANI_TOOLCHAIN_LINK")"
        if [ -d "$KANI_TOOLCHAIN_DIR/lib" ]; then
            export DYLD_LIBRARY_PATH="$KANI_TOOLCHAIN_DIR/lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
            export LD_LIBRARY_PATH="$KANI_TOOLCHAIN_DIR/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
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
        gate_abort "unknown crate(s) in --only: $missing"
    fi
}

run_kani_crate() {
    name=$1
    manifest=$2
    expect_count=$3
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

    echo "== cargo kani: $name ($manifest)"
    log="$WORK/$name.log"
    if (cd "$WORK" && cargo kani -j "${KANI_JOBS:-2}" --output-format=terse --manifest-path "$manifest" "$@" >"$log" 2>&1); then
        ok "$name exited 0"
    else
        cat "$log"
        bad "$name exited non-zero"
        return 0
    fi
    grep -E 'Checking harness|VERIFICATION:-|Verification Time:|Manual Harness Summary|Complete -' "$log" || true
    summary="$(grep -E "Complete - $expect_count successfully verified harnesses, 0 failures, $expect_count total\." "$log" || true)"
    if [ -n "$summary" ]; then
        ok "$name verified $expect_count/$expect_count harnesses"
    else
        cat "$log"
        bad "$name missing expected summary ($expect_count verified, 0 failures)"
    fi
}

run_kani_crate \
    "tessera-decode" \
    "$ROOT/atrium-tessera/rs/tessera-decode/Cargo.toml" \
    8

run_kani_crate \
    "atrium-ksig" \
    "$ROOT/atrium-ksig/Cargo.toml" \
    2 \
    --features no-panic-handler

if [ "$RUN_VAAHANA" -eq 1 ]; then
    run_kani_crate \
        "vaahana-x86-sys" \
        "$VAAHANA_ROOT/crates/vaahana-x86-sys/Cargo.toml" \
        3 \
        -Z unstable-options --ignore-global-asm
else
    if [ "$LIST_ONLY" -eq 0 ]; then
        echo "== cargo kani: skipping vaahana-x86-sys (SKIP_VAAHANA=${SKIP_VAAHANA:-0}, VAAHANA_ROOT=${VAAHANA_ROOT:-unset})"
    fi
fi

run_kani_crate \
    "jaild" \
    "$ROOT/portcullis/jaild/Cargo.toml" \
    6 \
    -Z stubbing

run_kani_crate \
    "aqueduct" \
    "$ROOT/aqueduct/Cargo.toml" \
    6

run_kani_crate \
    "arca-store" \
    "$ROOT/arca/arca-store/Cargo.toml" \
    2

run_kani_crate \
    "crypta-wg" \
    "$ROOT/crypta/crypta-wg/Cargo.toml" \
    3

run_kani_crate \
    "hospes-elf" \
    "$ROOT/hospes/hospes-elf/Cargo.toml" \
    6

run_kani_crate \
    "aqueduct-gpu" \
    "$ROOT/aqueduct-gpu/Cargo.toml" \
    3

run_kani_crate \
    "lyra-protocol" \
    "$ROOT/lyra-protocol/Cargo.toml" \
    4

run_kani_crate \
    "capsa-fat" \
    "$ROOT/capsa/capsa-fat/Cargo.toml" \
    12

run_kani_crate \
    "prelum-ipp-codec" \
    "$ROOT/prelum/prelum-ipp-codec/Cargo.toml" \
    6

run_kani_crate \
    "fresco-protocol" \
    "$ROOT/fresco-protocol/Cargo.toml" \
    12

run_kani_crate \
    "vinculum-hci-proto" \
    "$ROOT/vinculum/vinculum-hci-proto/Cargo.toml" \
    11

run_kani_crate \
    "crypta-proto" \
    "$ROOT/crypta/crypta-proto/Cargo.toml" \
    15

run_kani_crate \
    "atrium-devevents" \
    "$ROOT/atrium-devevents/Cargo.toml" \
    9

run_kani_crate \
    "prelum-dnssd" \
    "$ROOT/prelum/prelum-dnssd/Cargo.toml" \
    11

run_kani_crate \
    "prelum-raster" \
    "$ROOT/prelum/prelum-raster/Cargo.toml" \
    12

run_kani_crate \
    "vinculum-sdp" \
    "$ROOT/vinculum/vinculum-sdp/Cargo.toml" \
    8

run_kani_crate \
    "vinculum-gatt" \
    "$ROOT/vinculum/vinculum-gatt/Cargo.toml" \
    5

run_kani_crate \
    "crypta-ac" \
    "$ROOT/crypta/crypta-ac/Cargo.toml" \
    11

run_kani_crate \
    "crypta-gp" \
    "$ROOT/crypta/crypta-gp/Cargo.toml" \
    12

run_kani_crate \
    "mail-proto" \
    "$ROOT/mail/mail-proto/Cargo.toml" \
    9

run_kani_crate \
    "portcullis-sig" \
    "$ROOT/portcullis/portcullis-sig/Cargo.toml" \
    3

run_kani_crate \
    "portcullis-trust" \
    "$ROOT/portcullis/portcullis-trust/Cargo.toml" \
    4

run_kani_crate \
    "jaild-policy" \
    "$ROOT/portcullis/jaild-policy/Cargo.toml" \
    14

run_kani_crate \
    "portcullis-policy" \
    "$ROOT/portcullis/portcullis-policy/Cargo.toml" \
    9

run_kani_crate \
    "hospes-codec-wire" \
    "$ROOT/hospes/hospes-codec-wire/Cargo.toml" \
    5

run_kani_crate \
    "hospes-proto" \
    "$ROOT/hospes/hospes-proto/Cargo.toml" \
    17

run_kani_crate \
    "atrium-gpu-app" \
    "$ROOT/atrium-gpu-app/Cargo.toml" \
    11 \
    --lib

run_kani_crate \
    "stoa-proto" \
    "$ROOT/stoa/stoa-proto/Cargo.toml" \
    6

run_kani_crate \
    "stoa-term" \
    "$ROOT/stoa/stoa-term/Cargo.toml" \
    13

run_kani_crate \
    "vinculum-smp" \
    "$ROOT/vinculum/vinculum-smp/Cargo.toml" \
    17

run_kani_crate \
    "vinculum-audio" \
    "$ROOT/vinculum/vinculum-audio/Cargo.toml" \
    13

run_kani_crate \
    "aura-eap" \
    "$ROOT/aura/aura-eap/Cargo.toml" \
    18

run_kani_crate \
    "atrium-links" \
    "$ROOT/atrium-links/Cargo.toml" \
    11

run_kani_crate \
    "conditor-proto" \
    "$ROOT/conditor/conditor-proto/Cargo.toml" \
    15

run_kani_crate \
    "prelum-proto" \
    "$ROOT/prelum/prelum-proto/Cargo.toml" \
    9

run_kani_crate \
    "forum-ctl" \
    "$ROOT/forum-ctl/Cargo.toml" \
    7

run_kani_crate \
    "tactus" \
    "$ROOT/tactus/Cargo.toml" \
    12

run_kani_crate \
    "mail-schema" \
    "$ROOT/mail/mail-schema/Cargo.toml" \
    6

run_kani_crate \
    "atrium-icon" \
    "$ROOT/sdk/atrium-icon/Cargo.toml" \
    5

run_kani_crate \
    "atrium-rdna4-isa" \
    "$ROOT/atrium-rdna4-isa/Cargo.toml" \
    6

run_kani_crate \
    "atrium-spv-ir" \
    "$ROOT/atrium-spv-ir/Cargo.toml" \
    5

run_kani_crate \
    "aqueduct-gpu-client" \
    "$ROOT/aqueduct-gpu-client/Cargo.toml" \
    8

run_kani_crate \
    "carillon-transport" \
    "$ROOT/carillon-transport/Cargo.toml" \
    6

run_kani_crate \
    "tabula" \
    "$ROOT/tabula/Cargo.toml" \
    6

run_kani_crate \
    "praeco" \
    "$ROOT/praeco/Cargo.toml" \
    9

run_kani_crate \
    "atrium-fonts" \
    "$ROOT/atrium-fonts/Cargo.toml" \
    8

run_kani_crate \
    "atrium-open" \
    "$ROOT/atrium-open/Cargo.toml" \
    7

run_kani_crate \
    "nuntius" \
    "$ROOT/nuntius/Cargo.toml" \
    8

run_kani_crate \
    "sigillum-cbor" \
    "$ROOT/sigillum/sigillum-cbor/Cargo.toml" \
    1

run_kani_crate \
    "sigillum-ctap" \
    "$ROOT/sigillum/sigillum-ctap/Cargo.toml" \
    10

run_kani_crate \
    "sigillum-ccid" \
    "$ROOT/sigillum/sigillum-ccid/Cargo.toml" \
    7

run_kani_crate \
    "sigillum-webauthn" \
    "$ROOT/sigillum/sigillum-webauthn/Cargo.toml" \
    9

run_kani_crate \
    "sigillum-proto" \
    "$ROOT/sigillum/sigillum-proto/Cargo.toml" \
    9

run_kani_crate \
    "aura-proto" \
    "$ROOT/aura/aura-proto/Cargo.toml" \
    7

run_kani_crate \
    "aura-rsn" \
    "$ROOT/aura/aura-rsn/Cargo.toml" \
    5

run_kani_crate \
    "aura-ipc" \
    "$ROOT/aura/aura-ipc/Cargo.toml" \
    4

run_kani_crate \
    "net-proto" \
    "$ROOT/atrium-net/net-proto/Cargo.toml" \
    10

run_kani_crate \
    "atrium-mdns" \
    "$ROOT/atrium-net/atrium-mdns/Cargo.toml" \
    2

run_kani_crate \
    "atrium-lease" \
    "$ROOT/atrium-net/atrium-lease/Cargo.toml" \
    2 \
    --lib

run_kani_crate \
    "peregrinus-wire" \
    "$ROOT/peregrinus/peregrinus-wire/Cargo.toml" \
    2

run_kani_crate \
    "peregrinus-input" \
    "$ROOT/peregrinus/peregrinus-input/Cargo.toml" \
    8

run_kani_crate \
    "fenestra-link" \
    "$ROOT/fenestra-link/Cargo.toml" \
    4

run_kani_crate \
    "atrium-fde" \
    "$ROOT/atrium-fde/Cargo.toml" \
    3

run_kani_crate \
    "moderamen" \
    "$ROOT/moderamen/Cargo.toml" \
    7

run_kani_crate \
    "atrium-volumes" \
    "$ROOT/portcullis/atrium-volumes/Cargo.toml" \
    6

run_kani_crate \
    "portcullis-ipc" \
    "$ROOT/portcullis/portcullis-ipc/Cargo.toml" \
    4

run_kani_crate \
    "portcullis-mounts" \
    "$ROOT/portcullis/portcullis-mounts/Cargo.toml" \
    4

run_kani_crate \
    "portcullis-token" \
    "$ROOT/portcullis/portcullis-token/Cargo.toml" \
    4

run_kani_crate \
    "portcullis-identity" \
    "$ROOT/portcullis/portcullis-identity/Cargo.toml" \
    2

run_kani_crate \
    "portcullis-overlay" \
    "$ROOT/portcullis/portcullis-overlay/Cargo.toml" \
    2

run_kani_crate \
    "atrium-fdpass" \
    "$ROOT/atrium-fdpass/Cargo.toml" \
    2

run_kani_crate \
    "stoa-net" \
    "$ROOT/stoa/stoa-net/Cargo.toml" \
    2

run_kani_crate \
    "arca-ssh-agent" \
    "$ROOT/arca/arca-ssh-agent/Cargo.toml" \
    4

run_kani_crate \
    "vinculum-hid-wire" \
    "$ROOT/vinculum/vinculum-hid-wire/Cargo.toml" \
    2

run_kani_crate \
    "navigator-image" \
    "$ROOT/navigator-image/Cargo.toml" \
    4

run_kani_crate \
    "navigator-svg" \
    "$ROOT/navigator-svg/Cargo.toml" \
    2

run_kani_crate \
    "navigator-control" \
    "$ROOT/navigator-control/Cargo.toml" \
    5

run_kani_crate \
    "officina-core" \
    "$ROOT/officina-core/Cargo.toml" \
    5

run_kani_crate \
    "atrium-image-decode" \
    "$ROOT/atrium-image-decode/Cargo.toml" \
    1

run_kani_crate \
    "atrium-colr" \
    "$ROOT/atrium-colr/Cargo.toml" \
    2

run_kani_crate \
    "folium-doc" \
    "$ROOT/folium-doc/Cargo.toml" \
    2

run_kani_crate \
    "atrium-media-demux" \
    "$ROOT/atrium-player/demux/Cargo.toml" \
    5

run_kani_crate \
    "scrinium" \
    "$ROOT/scrinium/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "portcullis-jail" \
    "$ROOT/portcullis/Cargo.toml" \
    2 \
    -p portcullis-jail

run_kani_crate \
    "portcullis-toml" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p portcullis-toml

run_kani_crate \
    "peregrinus-manifest" \
    "$ROOT/peregrinus/peregrinus-manifest/Cargo.toml" \
    2

run_kani_crate \
    "portcullis-peer" \
    "$ROOT/portcullis/Cargo.toml" \
    2 \
    -p portcullis-peer --lib

run_kani_crate \
    "fenestra-wire" \
    "$ROOT/fenestra-wire/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-media" \
    "$ROOT/dispensator/media/Cargo.toml" \
    2

run_kani_crate \
    "folium-syntax" \
    "$ROOT/folium-syntax/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "atrium-spv-blob" \
    "$ROOT/atrium-spv-blob/Cargo.toml" \
    2

run_kani_crate \
    "atrium-spv-pcmap" \
    "$ROOT/atrium-spv-pcmap/Cargo.toml" \
    3

run_kani_crate \
    "atrium-bootfb-rs" \
    "$ROOT/atrium-bootfb-rs/Cargo.toml" \
    5

run_kani_crate \
    "fresco-bundle" \
    "$ROOT/fresco-bundle/Cargo.toml" \
    3

run_kani_crate \
    "aura-wlan-core" \
    "$ROOT/aura/Cargo.toml" \
    4 \
    -p aura-wlan-core

run_kani_crate \
    "aura-regdb" \
    "$ROOT/aura/Cargo.toml" \
    2 \
    -p aura-regdb

run_kani_crate \
    "atrium-netconf" \
    "$ROOT/atrium-net/Cargo.toml" \
    3 \
    -p atrium-netconf --lib

run_kani_crate \
    "tabellarius-relay" \
    "$ROOT/tabellarius-relay/Cargo.toml" \
    2 \
    --lib

run_kani_crate \
    "mail-parse" \
    "$ROOT/mail/mail-parse/Cargo.toml" \
    4 \
    --no-default-features --lib

run_kani_crate \
    "opifex-catalog" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p opifex-catalog --lib

run_kani_crate \
    "portcullis-protocol" \
    "$ROOT/portcullis/Cargo.toml" \
    2 \
    -p portcullis-protocol --lib

run_kani_crate \
    "sockmux" \
    "$ROOT/portcullis/Cargo.toml" \
    2 \
    -p sockmux --lib

run_kani_crate \
    "atrium-klp" \
    "$ROOT/atrium-klp/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-liveupd" \
    "$ROOT/atrium-liveupd/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "atrium-tpm" \
    "$ROOT/arca/atrium-tpm/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "prelum-ipp" \
    "$ROOT/prelum/Cargo.toml" \
    3 \
    -p prelum-ipp --lib

run_kani_crate \
    "vinculum-hci" \
    "$ROOT/vinculum/Cargo.toml" \
    4 \
    -p vinculum-hci --lib

run_kani_crate \
    "atrium-devices" \
    "$ROOT/dispensator/devices/Cargo.toml" \
    2 \
    --lib

run_kani_crate \
    "peregrinus-bridge" \
    "$ROOT/peregrinus/peregrinus-bridge/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "atrium-types" \
    "$ROOT/atrium-types/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-schema" \
    "$ROOT/sdk/Cargo.toml" \
    2 \
    -p atrium-schema --lib

run_kani_crate \
    "atrium-message" \
    "$ROOT/sdk/Cargo.toml" \
    3 \
    -p atrium-message --lib

run_kani_crate \
    "navigator-live-origins" \
    "$ROOT/navigator-live-origins/Cargo.toml" \
    2 \
    --lib

run_kani_crate \
    "navigator-fetch" \
    "$ROOT/navigator-fetch/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-compose" \
    "$ROOT/mail/mail-compose/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "aura-mlme" \
    "$ROOT/aura/Cargo.toml" \
    3 \
    -p aura-mlme --lib

run_kani_crate \
    "crypta-ctl" \
    "$ROOT/crypta/Cargo.toml" \
    3 \
    -p crypta-ctl --lib

run_kani_crate \
    "portcullis-oneshot" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p portcullis-oneshot --lib

run_kani_crate \
    "atrium-listen" \
    "$ROOT/atrium-listen/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-inspect" \
    "$ROOT/atrium-inspect/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "prelum-render" \
    "$ROOT/prelum/Cargo.toml" \
    3 \
    -p prelum-render --lib

run_kani_crate \
    "prelum-status" \
    "$ROOT/prelum-status/Cargo.toml" \
    2 \
    --lib

run_kani_crate \
    "vinculum-host" \
    "$ROOT/vinculum/Cargo.toml" \
    3 \
    -p vinculum-host --lib

run_kani_crate \
    "vinculum-control" \
    "$ROOT/vinculum/Cargo.toml" \
    3 \
    -p vinculum-control --lib

run_kani_crate \
    "vinculum-keys" \
    "$ROOT/vinculum/Cargo.toml" \
    3 \
    -p vinculum-keys --lib

run_kani_crate \
    "mail-smime" \
    "$ROOT/mail/mail-smime/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-pgp" \
    "$ROOT/mail/mail-pgp/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "folium-content" \
    "$ROOT/folium-content/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-style" \
    "$ROOT/navigator-style/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-dom" \
    "$ROOT/navigator-dom/Cargo.toml" \
    4 \
    --lib

run_kani_crate \
    "capsa-ssh" \
    "$ROOT/capsa/Cargo.toml" \
    4 \
    -p capsa-ssh --lib

run_kani_crate \
    "capsa-fuse" \
    "$ROOT/capsa/Cargo.toml" \
    3 \
    -p capsa-fuse --no-default-features --lib

run_kani_crate \
    "capsa-share" \
    "$ROOT/capsa/Cargo.toml" \
    3 \
    -p capsa-share --lib

run_kani_crate \
    "sigillum-fido" \
    "$ROOT/sigillum/Cargo.toml" \
    3 \
    -p sigillum-fido --lib

run_kani_crate \
    "fresco-render-core" \
    "$ROOT/fresco-render-core/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "sigillumd" \
    "$ROOT/sigillum/Cargo.toml" \
    3 \
    -p sigillumd --lib

run_kani_crate \
    "arca-courier" \
    "$ROOT/arca/arca-courier/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "prelum-browse" \
    "$ROOT/prelum/Cargo.toml" \
    3 \
    -p prelum-browse --lib

run_kani_crate \
    "prelumd" \
    "$ROOT/prelum/Cargo.toml" \
    3 \
    -p prelumd --lib

run_kani_crate \
    "conditord" \
    "$ROOT/conditor/Cargo.toml" \
    3 \
    -p conditord --lib

run_kani_crate \
    "dispensator" \
    "$ROOT/dispensator/Cargo.toml" \
    3 \
    -p dispensator --lib

run_kani_crate \
    "choragus" \
    "$ROOT/choragus/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "stoa" \
    "$ROOT/stoa/Cargo.toml" \
    3 \
    -p stoa --lib

run_kani_crate \
    "stoa-spawn" \
    "$ROOT/stoa/Cargo.toml" \
    3 \
    -p stoa-spawn --lib

run_kani_crate \
    "folium-font" \
    "$ROOT/folium-font/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-store" \
    "$ROOT/mail/mail-store/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-sync" \
    "$ROOT/mail/mail-sync/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "arcad" \
    "$ROOT/arca/arcad/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "arca-courierd" \
    "$ROOT/arca/arca-courierd/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "opifex" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p opifex --lib

run_kani_crate \
    "ostiarius" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p ostiarius --lib

run_kani_crate \
    "sigillum-softkey" \
    "$ROOT/sigillum/Cargo.toml" \
    3 \
    -p sigillum-softkey --lib

run_kani_crate \
    "peregrinus-pack" \
    "$ROOT/peregrinus/peregrinus-pack/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "peregrinus-wrap" \
    "$ROOT/peregrinus/peregrinus-wrap/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-worker" \
    "$ROOT/sdk/Cargo.toml" \
    3 \
    -p atrium-worker --lib

run_kani_crate \
    "peregrinus-runtime" \
    "$ROOT/peregrinus/peregrinus-runtime/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-prerender" \
    "$ROOT/navigator-prerender/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-net" \
    "$ROOT/atrium-net/Cargo.toml" \
    3 \
    -p atrium-net --lib

run_kani_crate \
    "fresco-scene-server" \
    "$ROOT/fresco-scene-server/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "forum-wm" \
    "$ROOT/forum-wm/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "limen" \
    "$ROOT/limen/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "monstrator" \
    "$ROOT/monstrator/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fabrica" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p fabrica --lib

run_kani_crate \
    "peregrinus-launch" \
    "$ROOT/peregrinus/peregrinus-launch/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "portcullisd" \
    "$ROOT/portcullis/Cargo.toml" \
    3 \
    -p portcullisd --lib

run_kani_crate \
    "sigillum-pcsc" \
    "$ROOT/sigillum/Cargo.toml" \
    3 \
    -p sigillum-pcsc --lib

run_kani_crate \
    "fresco-compute" \
    "$ROOT/fresco-compute/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-3d" \
    "$ROOT/fresco-3d/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "tessera-tools" \
    "$ROOT/atrium-tessera/rs/Cargo.toml" \
    3 \
    -p tessera-tools --lib

run_kani_crate \
    "lyra" \
    "$ROOT/lyra/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "libatrium" \
    "$ROOT/libatrium/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-cookies" \
    "$ROOT/navigator-cookies/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-engine" \
    "$ROOT/mail/mail-engine/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fenestra-session" \
    "$ROOT/fenestra-session/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fenestra-view" \
    "$ROOT/fenestra-view/Cargo.toml" \
    3 \
    --no-default-features --lib

run_kani_crate \
    "atrium-storage" \
    "$ROOT/sdk/Cargo.toml" \
    3 \
    -p atrium-storage --lib

run_kani_crate \
    "cargo-atrium" \
    "$ROOT/sdk/Cargo.toml" \
    3 \
    -p cargo-atrium --lib

run_kani_crate \
    "vinculum-atrium-audio" \
    "$ROOT/vinculum-atrium-audio/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-gpu-rs" \
    "$ROOT/atrium-gpu-rs/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-split" \
    "$ROOT/fresco-split/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-pict" \
    "$ROOT/officina-pict/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-draw" \
    "$ROOT/officina-draw/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-shapes" \
    "$ROOT/officina-shapes/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-spell" \
    "$ROOT/officina-spell/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-grid" \
    "$ROOT/officina-grid/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "folium-render" \
    "$ROOT/folium-render/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-pdf" \
    "$ROOT/atrium-pdf/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-rdna4-cmd" \
    "$ROOT/atrium-rdna4-cmd/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-spv-frontend" \
    "$ROOT/atrium-spv-frontend/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-rdna4-compiler" \
    "$ROOT/atrium-rdna4-compiler/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-spv-runtime" \
    "$ROOT/atrium-spv-runtime/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-rdna4-rt" \
    "$ROOT/atrium-rdna4-rt/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-text" \
    "$ROOT/fresco-text/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "pergola-gamepad" \
    "$ROOT/pergola-gamepad/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-client" \
    "$ROOT/fresco-client/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-workspaces" \
    "$ROOT/atrium-workspaces/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-gir" \
    "$ROOT/atrium-gir/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-rdna4" \
    "$ROOT/atrium-rdna4/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-vulkan" \
    "$ROOT/fresco-vulkan/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "pergola" \
    "$ROOT/pergola/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-chrome" \
    "$ROOT/atrium-chrome/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "forum-shelf" \
    "$ROOT/forum-shelf/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "prelum-sheet" \
    "$ROOT/prelum-sheet/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "opifex-sheet" \
    "$ROOT/opifex-sheet/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "share-sheet" \
    "$ROOT/share-sheet/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "sigillum-ui" \
    "$ROOT/sigillum/sigillum-ui/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "arca-ui" \
    "$ROOT/arca/arca-ui/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "curia" \
    "$ROOT/curia/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-oobe" \
    "$ROOT/atrium-oobe/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-calendar" \
    "$ROOT/atrium-calendar/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-install-tui" \
    "$ROOT/conditor/atrium-install-tui/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-artifex-ext" \
    "$ROOT/sdk/atrium-artifex-ext/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "forum-bar" \
    "$ROOT/forum-bar/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "forum-dock" \
    "$ROOT/forum-dock/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-chrome" \
    "$ROOT/officina-chrome/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-ui" \
    "$ROOT/navigator-ui/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-install" \
    "$ROOT/conditor/atrium-install/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "artifex" \
    "$ROOT/artifex/app/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "artifex-syntax" \
    "$ROOT/artifex/syntax/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "md-links" \
    "$ROOT/artifex/plugins/md-links/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "todo-lens" \
    "$ROOT/artifex/plugins/todo-lens/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-assets" \
    "$ROOT/sdk/atrium-assets/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "aqueduct-conformance" \
    "$ROOT/aqueduct-conformance/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-spv-backend-bespoke-x86" \
    "$ROOT/atrium-spv-backend-bespoke-x86/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-gpu-amd-rs-host-tests" \
    "$ROOT/atrium-gpu-amd/rs-host-tests/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-spv-tests" \
    "$ROOT/atrium-spv-tests/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-fontset" \
    "$ROOT/navigator-fontset/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-page" \
    "$ROOT/navigator-page/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "pergola-richtext" \
    "$ROOT/pergola-richtext/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-pdf" \
    "$ROOT/officina-pdf/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-slides" \
    "$ROOT/officina-slides/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-diagram" \
    "$ROOT/officina-diagram/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-mail" \
    "$ROOT/mail/atrium-mail/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-media-decode" \
    "$ROOT/atrium-player/decode/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-player" \
    "$ROOT/atrium-player/player/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-write" \
    "$ROOT/atrium-write/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-slides" \
    "$ROOT/atrium-slides/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-diagram" \
    "$ROOT/atrium-diagram/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-sheets" \
    "$ROOT/atrium-sheets/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "cryptad" \
    "$ROOT/crypta/cryptad/Cargo.toml" \
    3 \
    --bin atrium-cryptad

run_kani_crate \
    "crypta-engine" \
    "$ROOT/crypta/crypta-engine/Cargo.toml" \
    3 \
    --bin atrium-crypta-ac

run_kani_crate \
    "fenestrad" \
    "$ROOT/fenestrad/Cargo.toml" \
    3 \
    --bin fenestrad

run_kani_crate \
    "memfed" \
    "$ROOT/memfed/Cargo.toml" \
    3 \
    --bin memfed

run_kani_crate \
    "memoryd" \
    "$ROOT/memoryd/Cargo.toml" \
    3 \
    --bin memoryd

run_kani_crate \
    "vinculumd" \
    "$ROOT/vinculum/vinculumd/Cargo.toml" \
    3 \
    --bin vinculumd

run_kani_crate \
    "portcullis-cli" \
    "$ROOT/portcullis/portcullis-cli/Cargo.toml" \
    3 \
    --bin portcullis

run_kani_crate \
    "aura-air" \
    "$ROOT/aura/aura-air/Cargo.toml" \
    3 \
    --bin aura-air

run_kani_crate \
    "aura-keys" \
    "$ROOT/aura/aura-keys/Cargo.toml" \
    3 \
    --bin aura-keys

run_kani_crate \
    "atrium-player-decode" \
    "$ROOT/atrium-player/worker/Cargo.toml" \
    3 \
    --bin atrium-player-decode

run_kani_crate \
    "memprobe" \
    "$ROOT/memprobe/Cargo.toml" \
    3 \
    --no-default-features --bin memprobe

run_kani_crate \
    "carillon-guest" \
    "$ROOT/carillon-guest/Cargo.toml" \
    3 \
    --bin carillon-guest

run_kani_crate \
    "navigator-settings" \
    "$ROOT/navigator-settings/Cargo.toml" \
    3 \
    --bin navigator-settings

run_kani_crate \
    "atrium-vk-icd" \
    "$ROOT/atrium-vk-icd/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "vestibulum" \
    "$ROOT/vestibulum/Cargo.toml" \
    3 \
    --bin vestibulum

run_kani_crate \
    "atrium-edit-socket" \
    "$ROOT/atrium-edit-socket/Cargo.toml" \
    3 \
    --bin atrium-edit-socket

run_kani_crate \
    "atrium-find-socket" \
    "$ROOT/atrium-find-socket/Cargo.toml" \
    3 \
    --bin atrium-find-socket

run_kani_crate \
    "forum-overview" \
    "$ROOT/forum-overview/Cargo.toml" \
    3 \
    --bin forum-overview

run_kani_crate \
    "atrium-splash" \
    "$ROOT/atrium-splash/Cargo.toml" \
    3 \
    --bin atrium-splash

run_kani_crate \
    "vinculum-ctl" \
    "$ROOT/vinculum/vinculum-ctl/Cargo.toml" \
    3 \
    --bin vinculum-ctl

run_kani_crate \
    "aura-sim-check" \
    "$ROOT/aura/aura-sim-check/Cargo.toml" \
    3 \
    --bin aura-sim-check

run_kani_crate \
    "vinculum-probe" \
    "$ROOT/vinculum/vinculum-probe/Cargo.toml" \
    3 \
    --bin vinculum-probe

run_kani_crate \
    "aura-ctl" \
    "$ROOT/aura/aura-ctl/Cargo.toml" \
    3 \
    --bin aura-ctl

run_kani_crate \
    "aqueduct-echo" \
    "$ROOT/aqueduct-echo/Cargo.toml" \
    3 \
    --bin aqueduct-echo-server

run_kani_crate \
    "navigator-forms" \
    "$ROOT/navigator-page/forms/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-paint" \
    "$ROOT/atrium-paint/Cargo.toml" \
    3 \
    --bin atrium-paint

run_kani_crate \
    "sysfil-probe" \
    "$ROOT/scripts/sysfil/sysfil-probe/Cargo.toml" \
    3 \
    --bin sysfil-probe

run_kani_crate \
    "officina-convert" \
    "$ROOT/officina-convert/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "officina-text" \
    "$ROOT/officina-text/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "atrium-rdna4-oracle" \
    "$ROOT/atrium-rdna4-oracle/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "vestibulum-macos" \
    "$ROOT/vestibulum-macos/Cargo.toml" \
    3 \
    --bin vestibulum-macos

run_kani_crate \
    "atrium-tier2-fresco-bridge" \
    "$ROOT/atrium-tier2-fresco-bridge/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "fresco-aqueduct-bridge" \
    "$ROOT/fresco-aqueduct-bridge/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "praeco-macos" \
    "$ROOT/praeco-macos/Cargo.toml" \
    3 \
    --bin praeco-macos

run_kani_crate \
    "forum-demo" \
    "$ROOT/forum-demo/Cargo.toml" \
    3 \
    --bin forum-demo

run_kani_crate \
    "atrium-trace" \
    "$ROOT/atrium-trace/rust/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "hospes-cdm-check" \
    "$ROOT/hospes/Cargo.toml" \
    3 \
    -p hospes-cdm-check --bin hospes-cdm-check

run_kani_crate \
    "atrium-test-client" \
    "$ROOT/atrium-test-client/Cargo.toml" \
    3 \
    --bin atrium-test-client

run_kani_crate \
    "tabellarius-macos" \
    "$ROOT/tabellarius-macos/Cargo.toml" \
    3 \
    --bin tabellarius-macos

run_kani_crate \
    "navigator-backend" \
    "$ROOT/navigator-backend/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "navigator-media" \
    "$ROOT/navigator-media/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "pergola-document" \
    "$ROOT/pergola-document/Cargo.toml" \
    3 \
    --lib

run_kani_crate \
    "mail-office-copy" \
    "$ROOT/mail/mail-office-copy/Cargo.toml" \
    3 \
    --no-default-features --lib

validate_only_seen
if [ "$LIST_ONLY" -eq 1 ]; then
    exit 0
fi
if [ "$FILTERED" -eq 1 ]; then
    if [ "$SELECTED_COUNT" -eq 0 ]; then
        echo "kani: 0 crates matched filters"
        exit 0
    fi
    GATE_EXPECT=$((SELECTED_COUNT * 2))
fi

gate_end
