#!/bin/sh
# The Atrium catalog's publishing step (docs/spec/opifex.md §10.1, §10.4, §10.5;
# docs/spec/fabrica.md §6 M2), run by .github/workflows/publish.yml in
# atrium-os/catalog, or by hand:
#
#   OPIFEX=<opifex binary> sh publish.sh check            # a pull request: check every request
#   OPIFEX=… CATALOG_KEY=<catalog.pem> sh publish.sh publish   # main: append, sign the head
#
# Optional environment controls:
#   REQUIRE_SOURCE=1 (default)  Fail closed if a release request omits source
#                               provenance. Set REQUIRE_SOURCE=0 explicitly only
#                               for non-source packages (font/firmware) or legacy
#                               rehearsal.
#   EXPECT_LIST=<path>          Path to a 4-field `opifex sign --list` output
#                               (`id version content manifest`) from an independent
#                               second build. Every incoming release must match on
#                               all 4 fields before it is added to the catalog.
#
# A release request is a file incoming/<name>.toml:
#
#   archive       = "https://github.com/atrium-os/catalog-blobs/releases/download/<tag>/<file>.insula"
#   sha256        = "<64 lowercase hex of the archive>"
#   arch          = "aarch64"            # or amd64; "any" for a font package
#   source        = "https://..."        # optional if incoming/<name>.source.toml exists
#   source_sha256 = "<64 lowercase hex>" # required whenever `source` is set
#
# Source provenance is provided either remotely via `source` + `source_sha256`
# in incoming/<name>.toml, OR as a checked-in sibling incoming/<name>.source.toml
# (never both). Either way it is passed to `opifex catalog add --source`, which
# parses and validates `opifex_catalog::SourceProvenance` fail-closed.
#
# The archive must already be uploaded. Each request is downloaded, checked
# against its sha256, unpacked, checked against EXPECT_LIST (when set), and
# added with `opifex catalog add`, which refuses anything the publisher's key
# and scopes in site/root.toml don't allow (and a manifest whose files aren't
# all in its signed content index). `publish` then moves the request (and any
# sibling .source.toml) to done/, signs a new head with the catalog key (the
# only key CI holds: it can order and delay, not forge), and checks the SDK
# registry under sdk/ (signed by the platform key at release, never here)
# before it is copied into the site.
#
# The head expires after 14 days, so `publish` also runs weekly to re-sign it.
set -eu
LC_ALL=C
export LC_ALL

MODE=${1:-check}
case "$MODE" in
    check|publish) ;;
    *) echo "publish: mode must be 'check' or 'publish'" >&2; exit 1 ;;
esac

REQUIRE_SOURCE=${REQUIRE_SOURCE:-1}
case "$REQUIRE_SOURCE" in
    0|1) ;;
    *) echo "publish: REQUIRE_SOURCE must be 0 or 1" >&2; exit 1 ;;
esac

EXPECT_LIST=${EXPECT_LIST:-}
OPIFEX=${OPIFEX:-opifex}
SITE=site
MAX_REQ_BYTES=16384
MAX_SOURCE_BYTES=8192
MAX_EXPECT_BYTES=1048576

file_size() {
    wc -c < "$1" | tr -d '[:space:]'
}

reject_nul() {
    nul_file=$1
    nul_label=$2
    raw_sz=$(file_size "$nul_file")
    clean_sz=$(LC_ALL=C tr -d '\000' < "$nul_file" | wc -c | tr -d '[:space:]')
    if [ "$raw_sz" != "$clean_sz" ]; then
        echo "publish: $nul_label: NUL bytes are refused" >&2
        exit 1
    fi
}

is_sha256() {
    [ "${#1}" -eq 64 ] || return 1
    case "$1" in
        *[!0-9a-f]*) return 1 ;;
    esac
    return 0
}

is_https_url() {
    url_in=$1
    [ "${#url_in}" -le 512 ] || return 1
    case "$url_in" in
        https://*) ;;
        *) return 1 ;;
    esac
    rest=${url_in#https://}
    [ -n "$rest" ] || return 1
    # Strict ASCII URL token allowlist: refuses whitespace, quotes, backslash,
    # shell metacharacters, control chars, userinfo '@', and fragments '#'.
    case "$rest" in
        *[!A-Za-z0-9._~:/?'&'=%+-]*) return 1 ;;
    esac
    auth=${rest%%/*}
    auth=${auth%%\?*}
    [ -n "$auth" ] || return 1
    host=${auth%%:*}
    [ -n "$host" ] || return 1
    case "$host" in
        .*|-*|*.|*-|*..*|*[!A-Za-z0-9.-]*) return 1 ;;
    esac
    # Optional :port on authority must be digits only, non-zero, no leading zero.
    case "$auth" in
        *:*)
            port=${auth#*:}
            [ -n "$port" ] || return 1
            case "$port" in
                0*|*[!0-9]*) return 1 ;;
            esac
            [ "$port" -ge 1 ] && [ "$port" -le 65535 ] || return 1
            ;;
    esac
    # Reject empty path segments, dot-segment traversal (including before '?'),
    # and percent-encoded dots/slashes/backslashes/control bytes.
    case "$rest" in
        *//*|*/../*|*/..|*/..?*|*/./*|*/.|*/.?*|*%0*|*%1*|*%7[fF]*|*%2[eEfF]*|*%5[cC]*) return 1 ;;
    esac
    return 0
}

file_sha256() {
    (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | awk '{print $1}'
}

validate_req_file() {
    req_file=$1
    if [ -L "$req_file" ] || [ ! -f "$req_file" ]; then
        echo "publish: $req_file: release request must be a regular file (not a symlink)" >&2
        exit 1
    fi
    sz=$(file_size "$req_file")
    if [ "$sz" -gt "$MAX_REQ_BYTES" ]; then
        echo "publish: $req_file: exceeds $MAX_REQ_BYTES bytes" >&2
        exit 1
    fi
    reject_nul "$req_file" "$req_file"
    if ! awk '
        BEGIN { bad = 0 }
        {
            if ($0 ~ /[\r\001-\010\013-\037\177]/) { bad = 1; exit 1 }
            line = $0
            sub(/^[ \t]+/, "", line)
            if (line == "" || substr(line, 1, 1) == "#") next
            if (line !~ /^[a-z0-9_]+[ \t]*=[ \t]*"[^"\\]*"([ \t]*(#.*)?)?$/) {
                bad = 1; exit 1
            }
            key = line
            sub(/[ \t]*=.*/, "", key)
            if (key != "archive" && key != "sha256" && key != "arch" && key != "source" && key != "source_sha256") {
                bad = 1; exit 1
            }
            if (seen[key]++) {
                bad = 1; exit 1
            }
        }
        END { if (bad) exit 1 }
    ' "$req_file"; then
        echo "publish: $req_file: malformed, unknown, or duplicate key in release request" >&2
        exit 1
    fi
}

val() {
    KEY_NAME="$1" awk '
        {
            line = $0
            sub(/^[ \t]+/, "", line)
            if (line == "" || substr(line, 1, 1) == "#") next
            key = line
            sub(/[ \t]*=.*/, "", key)
            if (key == ENVIRON["KEY_NAME"]) {
                sub(/^[^"]*"/, "", line)
                sub(/".*/, "", line)
                print line
                exit 0
            }
        }
    ' "$2"
}

validate_expect_list() {
    list_file=$1
    if [ -L "$list_file" ] || [ ! -f "$list_file" ]; then
        echo "publish: EXPECT_LIST ($list_file): must be an existing regular file (not a symlink)" >&2
        exit 1
    fi
    sz=$(file_size "$list_file")
    if [ "$sz" -gt "$MAX_EXPECT_BYTES" ]; then
        echo "publish: EXPECT_LIST ($list_file): exceeds $MAX_EXPECT_BYTES bytes" >&2
        exit 1
    fi
    reject_nul "$list_file" "EXPECT_LIST ($list_file)"
    if ! awk '
        BEGIN { bad = 0; entries = 0 }
        {
            if ($0 ~ /[\r\001-\010\013-\037\177]/) { bad = 1; exit 1 }
            line = $0
            sub(/^[ \t]+/, "", line)
            sub(/[ \t]+$/, "", line)
            if (line == "" || substr(line, 1, 1) == "#") next
            n = split(line, f, /[ \t]+/)
            if (n != 4) { bad = 1; exit 1 }
            if (length(f[1]) < 1 || length(f[1]) > 255 || f[1] !~ /^[!-~]+$/) { bad = 1; exit 1 }
            if (length(f[2]) < 1 || length(f[2]) > 128 || f[2] !~ /^[!-~]+$/) { bad = 1; exit 1 }
            if (length(f[3]) != 71 || substr(f[3], 1, 7) != "sha256:" || substr(f[3], 8) !~ /^[0-9a-f]+$/) { bad = 1; exit 1 }
            if (length(f[4]) != 71 || substr(f[4], 1, 7) != "sha256:" || substr(f[4], 8) !~ /^[0-9a-f]+$/) { bad = 1; exit 1 }
            pair = f[1] "\034" f[2]
            if (seen[pair]++) { bad = 1; exit 1 }
            entries++
        }
        END { if (bad || entries == 0) exit 1 }
    ' "$list_file"; then
        echo "publish: EXPECT_LIST ($list_file): must contain valid non-duplicate 4-field 'id version sha256:<content> sha256:<manifest>' lines" >&2
        exit 1
    fi
}

check_expect_list() {
    req_name=$1
    got_line=$2
    list_file=$3
    if ! REQ_NAME="$req_name" GOT_LINE="$got_line" awk '
        BEGIN {
            if (ENVIRON["GOT_LINE"] ~ /[\r\n\001-\010\013-\037\177]/) {
                printf "publish: %s: invalid opifex sign --list output\n", ENVIRON["REQ_NAME"] > "/dev/stderr"
                found = 1
                exit 1
            }
            gn = split(ENVIRON["GOT_LINE"], g, /[ \t]+/)
            if (gn != 4 ||
                length(g[3]) != 71 || substr(g[3], 1, 7) != "sha256:" || substr(g[3], 8) !~ /^[0-9a-f]+$/ ||
                length(g[4]) != 71 || substr(g[4], 1, 7) != "sha256:" || substr(g[4], 8) !~ /^[0-9a-f]+$/) {
                printf "publish: %s: opifex sign --list did not return 4 valid fields\n", ENVIRON["REQ_NAME"] > "/dev/stderr"
                found = 1
                exit 1
            }
            found = 0
        }
        {
            line = $0
            sub(/^[ \t]+/, "", line)
            sub(/[ \t]+$/, "", line)
            if (line == "" || substr(line, 1, 1) == "#") next
            split(line, f, /[ \t]+/)
            if (f[1] == g[1] && f[2] == g[2]) {
                found = 1
                if (f[3] != g[3] || f[4] != g[4]) {
                    printf "publish: %s: EXPECT_LIST mismatch for %s %s: got content=%s manifest=%s, expected content=%s manifest=%s\n",
                        ENVIRON["REQ_NAME"], g[1], g[2], g[3], g[4], f[3], f[4] > "/dev/stderr"
                    exit 1
                }
                exit 0
            }
        }
        END {
            if (!found) {
                printf "publish: %s: %s %s is not listed in EXPECT_LIST\n",
                    ENVIRON["REQ_NAME"], g[1], g[2] > "/dev/stderr"
                exit 1
            }
        }
    ' "$list_file"; then
        exit 1
    fi
}

[ -f "$SITE/root.toml" ] || { echo "publish: no $SITE/root.toml (the signed root, from the key ceremony)" >&2; exit 1; }
"$OPIFEX" catalog verify-root "$SITE" --sha256 "${ATRIUM_ROOT_SHA256:?set the digest approved at the root ceremony}"

if [ -n "$EXPECT_LIST" ]; then
    validate_expect_list "$EXPECT_LIST"
fi

# Reject symlinked, nested, or orphaned sibling provenance files under incoming/.
for orphan in incoming/*.source.toml; do
    [ -e "$orphan" ] || [ -L "$orphan" ] || continue
    if [ -L "$orphan" ] || [ ! -f "$orphan" ]; then
        echo "publish: $orphan: provenance file must be a regular file (not a symlink)" >&2
        exit 1
    fi
    req_for_orphan="${orphan%.source.toml}.toml"
    case "$req_for_orphan" in
        *.source.toml)
            echo "publish: $orphan: nested .source.toml filenames are refused" >&2
            exit 1
            ;;
    esac
    if [ -L "$req_for_orphan" ] || [ ! -f "$req_for_orphan" ]; then
        echo "publish: $orphan: orphan provenance file without matching $req_for_orphan" >&2
        exit 1
    fi
done

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
if [ "$MODE" = check ]; then
    cp -R "$SITE" "$WORK/site"
    TARGET="$WORK/site"
else
    TARGET="$SITE"
fi

n=0
for req in incoming/*.toml; do
    [ -e "$req" ] || [ -L "$req" ] || continue
    case "$req" in
        *.source.toml) continue ;;
    esac
    validate_req_file "$req"

    url=$(val archive "$req")
    sha=$(val sha256 "$req")
    arch=$(val arch "$req")
    source_url=$(val source "$req")
    source_sha=$(val source_sha256 "$req")

    is_https_url "$url" || { echo "publish: $req: archive must be a valid https URL" >&2; exit 1; }
    is_sha256 "$sha" || { echo "publish: $req: sha256 must be 64 lowercase hex characters" >&2; exit 1; }
    case "$arch" in
        amd64|aarch64|any) ;;
        *) echo "publish: $req: arch is amd64, aarch64 or any" >&2; exit 1 ;;
    esac

    sibling_source="${req%.toml}.source.toml"
    if [ -L "$sibling_source" ]; then
        echo "publish: $sibling_source: symlinks are refused" >&2
        exit 1
    fi
    has_sibling=0
    if [ -f "$sibling_source" ]; then
        has_sibling=1
    fi

    has_remote_source=0
    if [ -n "$source_url" ] || [ -n "$source_sha" ]; then
        has_remote_source=1
        if [ -z "$source_url" ] || [ -z "$source_sha" ]; then
            echo "publish: $req: 'source' and 'source_sha256' must both be set together" >&2
            exit 1
        fi
        is_https_url "$source_url" || { echo "publish: $req: source must be a valid https URL" >&2; exit 1; }
        is_sha256 "$source_sha" || { echo "publish: $req: source_sha256 must be 64 lowercase hex characters" >&2; exit 1; }
    fi

    if [ "$has_sibling" -eq 1 ] && [ "$has_remote_source" -eq 1 ]; then
        echo "publish: $req: specify either remote 'source'+'source_sha256' OR sibling $sibling_source, not both" >&2
        exit 1
    fi

    src_arg=""
    move_source=""
    if [ "$has_remote_source" -eq 1 ]; then
        src_file="$WORK/$n.source.toml"
        curl -fsSL --proto '=https' --proto-redir '=https' --max-filesize "$MAX_SOURCE_BYTES" -o "$src_file" -- "$source_url"
        src_sz=$(file_size "$src_file")
        if [ "$src_sz" -gt "$MAX_SOURCE_BYTES" ]; then
            echo "publish: $req: downloaded source provenance exceeds $MAX_SOURCE_BYTES bytes" >&2
            exit 1
        fi
        got_src_sha=$(file_sha256 "$src_file")
        if ! is_sha256 "$got_src_sha" || [ "$got_src_sha" != "$source_sha" ]; then
            echo "publish: $req: source provenance sha256 is $got_src_sha (expected $source_sha)" >&2
            exit 1
        fi
        reject_nul "$src_file" "$req remote source provenance"
        src_arg="$src_file"
    elif [ "$has_sibling" -eq 1 ]; then
        src_sz=$(file_size "$sibling_source")
        if [ "$src_sz" -gt "$MAX_SOURCE_BYTES" ]; then
            echo "publish: $sibling_source: exceeds $MAX_SOURCE_BYTES bytes" >&2
            exit 1
        fi
        reject_nul "$sibling_source" "$sibling_source"
        src_arg="$sibling_source"
        move_source="$sibling_source"
    elif [ "$REQUIRE_SOURCE" = "1" ]; then
        echo "publish: $req: missing source provenance (set 'source'+'source_sha256' or check in $sibling_source; set REQUIRE_SOURCE=0 only for non-source kinds)" >&2
        exit 1
    fi

    a="$WORK/$n.insula"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$a" -- "$url"
    got=$(file_sha256 "$a")
    if ! is_sha256 "$got" || [ "$got" != "$sha" ]; then
        echo "publish: $req: the archive's sha256 is $got (expected $sha)" >&2
        exit 1
    fi

    "$OPIFEX" unarchive "$a" "$WORK/pkg$n" >/dev/null

    if [ -n "$EXPECT_LIST" ]; then
        got_list=$("$OPIFEX" sign --list "$WORK/pkg$n")
        check_expect_list "$req" "$got_list" "$EXPECT_LIST"
    fi

    if [ -n "$src_arg" ]; then
        "$OPIFEX" catalog add "$TARGET" "$WORK/pkg$n" --arch "$arch" --archive "$a" --url "$url" --source "$src_arg"
    else
        "$OPIFEX" catalog add "$TARGET" "$WORK/pkg$n" --arch "$arch" --archive "$a" --url "$url"
    fi

    if [ "$MODE" = publish ]; then
        mkdir -p done
        git mv -- "$req" done/ 2>/dev/null || mv -- "$req" done/
        if [ -n "$move_source" ]; then
            git mv -- "$move_source" done/ 2>/dev/null || mv -- "$move_source" done/
        fi
    fi
    n=$((n+1))
done

echo "publish: $n release(s) checked"
if [ -d sdk ]; then
    # Keys allowed to sign the SDK registry: keys/platform/*.pem (public).
    cargo atrium registry verify sdk --keys keys/platform
    if [ "$MODE" = publish ]; then
        rm -rf "$SITE/sdk"
        cp -R sdk "$SITE/sdk"
    fi
fi
if [ "$MODE" = publish ]; then
    [ -f "${CATALOG_KEY:-}" ] || { echo "publish: CATALOG_KEY must name the catalog key's file" >&2; exit 1; }
    "$OPIFEX" catalog head "$SITE" --key "$CATALOG_KEY"
fi
