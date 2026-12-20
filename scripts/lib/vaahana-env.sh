#!/bin/sh
# Shared Vaahana binary and UEFI firmware discovery for Atrium scripts.
# POSIX sh compatible, safe under `set -eu`, and subshell-scoped so no helper
# variables or shell options leak into callers.
#
# Discovery order (no symlinks required):
#   Binary (`vaahana_resolve_bin`):
#     1. $VAAHANA_BIN (when already set)
#     2. $VAAHANA_HOME/target/release/vaahana (when $VAAHANA_HOME is set)
#     3. `vaahana` on $PATH
#     4. Sibling checkout to the Atrium repo: <parent-of-atrium>/vaahana/target/release/vaahana
#     5. $HOME/vaahana, $HOME/src/vaahana, $HOME/girivs82/vaahana
#
#   UEFI firmware (`vaahana_resolve_uefi <name> [fallback ...]`):
#     1. $VAAHANA_UEFI_DIR/<name>
#     2. $VAAHANA_HOME/guest/uefi/<name> (if $VAAHANA_HOME is set)
#     3. $VAAHANA_GUEST_DIR/uefi/<name>
#     4. Relative to the resolved `vaahana` binary:
#        <bin_dir>/uefi, <bin_dir>/../share/vaahana/uefi,
#        and ancestor <repo>/guest/uefi (covers target/{release,debug} & target/<triple>/...)
#     5. Sibling checkout <parent-of-atrium>/vaahana/guest/uefi/<name>
#     6. ${XDG_DATA_HOME:-$HOME/.local/share}/vaahana/uefi/<name>
#     7. /usr/local/share/vaahana/uefi/<name>
#     8. $HOME/vaahana, $HOME/src/vaahana, $HOME/girivs82/vaahana guest/uefi/<name>

_vaahana_atrium_root() (
    if [ -n "${ATRIUM_ROOT:-}" ]; then
        printf '%s\n' "$ATRIUM_ROOT"
    elif [ -n "${ROOT:-}" ]; then
        printf '%s\n' "$ROOT"
    elif [ -n "${BSD_DIR:-}" ]; then
        printf '%s\n' "$BSD_DIR"
    elif [ -n "${repo:-}" ]; then
        printf '%s\n' "$repo"
    elif [ -n "${SCRIPT_DIR:-}" ]; then
        CDPATH= cd -- "$SCRIPT_DIR/.." 2>/dev/null && pwd
    fi
)

_vaahana_sibling_home() (
    _aroot="$(_vaahana_atrium_root)"
    if [ -n "$_aroot" ]; then
        printf '%s/vaahana\n' "$(dirname "$_aroot")"
    fi
)

vaahana_resolve_home() (
    if [ -n "${VAAHANA_HOME:-}" ]; then
        printf '%s\n' "$VAAHANA_HOME"
        exit 0
    fi

    _sib="$(_vaahana_sibling_home)"
    for _cand in "$_sib" "$HOME/vaahana" "$HOME/src/vaahana" "$HOME/girivs82/vaahana"; do
        [ -n "$_cand" ] || continue
        if [ -f "$_cand/Cargo.toml" ] || [ -d "$_cand/guest/uefi" ] || [ -x "$_cand/target/release/vaahana" ]; then
            printf '%s\n' "$_cand"
            exit 0
        fi
    done

    if [ -n "$_sib" ]; then
        printf '%s\n' "$_sib"
    else
        printf '%s/vaahana\n' "$HOME"
    fi
)

vaahana_resolve_bin() (
    if [ -n "${VAAHANA_BIN:-}" ]; then
        printf '%s\n' "$VAAHANA_BIN"
        exit 0
    fi

    if [ -n "${VAAHANA_HOME:-}" ] && [ -x "$VAAHANA_HOME/target/release/vaahana" ]; then
        printf '%s\n' "$VAAHANA_HOME/target/release/vaahana"
        exit 0
    fi

    _path_bin="$(command -v vaahana 2>/dev/null || true)"
    if [ -n "$_path_bin" ] && [ -x "$_path_bin" ]; then
        printf '%s\n' "$_path_bin"
        exit 0
    fi

    _sib="$(_vaahana_sibling_home)"
    for _root in "$_sib" "$HOME/vaahana" "$HOME/src/vaahana" "$HOME/girivs82/vaahana"; do
        [ -n "$_root" ] || continue
        if [ -x "$_root/target/release/vaahana" ]; then
            printf '%s\n' "$_root/target/release/vaahana"
            exit 0
        fi
    done

    printf '%s/target/release/vaahana\n' "$(vaahana_resolve_home)"
)

_vaahana_uefi_dirs() (
    if [ -n "${VAAHANA_UEFI_DIR:-}" ]; then
        printf '%s\n' "$VAAHANA_UEFI_DIR"
    fi
    if [ -n "${VAAHANA_HOME:-}" ]; then
        printf '%s/guest/uefi\n' "$VAAHANA_HOME"
    fi
    if [ -n "${VAAHANA_GUEST_DIR:-}" ]; then
        printf '%s/uefi\n' "$VAAHANA_GUEST_DIR"
    fi

    _bin="$(vaahana_resolve_bin)"
    if [ -n "$_bin" ]; then
        _bdir="$(dirname "$_bin")"
        if [ -d "$_bdir" ]; then
            _bdir="$(CDPATH= cd -- "$_bdir" 2>/dev/null && pwd || printf '%s' "$_bdir")"
            printf '%s/uefi\n' "$_bdir"
            _p1="$(dirname "$_bdir")"
            printf '%s/share/vaahana/uefi\n' "$_p1"
            printf '%s/guest/uefi\n' "$_p1"
            _p2="$(dirname "$_p1")"
            printf '%s/guest/uefi\n' "$_p2"
            _p3="$(dirname "$_p2")"
            printf '%s/guest/uefi\n' "$_p3"
        fi
    fi

    _sib="$(_vaahana_sibling_home)"
    if [ -n "$_sib" ]; then
        printf '%s/guest/uefi\n' "$_sib"
    fi

    printf '%s/vaahana/uefi\n' "${XDG_DATA_HOME:-$HOME/.local/share}"
    printf '%s\n' "/usr/local/share/vaahana/uefi"
    printf '%s/vaahana/guest/uefi\n' "$HOME"
    printf '%s/src/vaahana/guest/uefi\n' "$HOME"
    printf '%s/girivs82/vaahana/guest/uefi\n' "$HOME"
)

vaahana_resolve_uefi() (
    _first="$1"
    _dirs="$(_vaahana_uefi_dirs)"
    set -f
    IFS='
'
    for _name in "$@"; do
        for _d in $_dirs; do
            if [ -n "$_d" ] && [ -f "$_d/$_name" ]; then
                printf '%s/%s\n' "$_d" "$_name"
                exit 0
            fi
        done
    done

    printf '%s/guest/uefi/%s\n' "$(vaahana_resolve_home)" "$_first"
)

vaahana_resolve_checkout_file() (
    _rel="$1"
    _sib="$(_vaahana_sibling_home)"
    for _root in "${VAAHANA_HOME:-}" "$_sib" "$HOME/vaahana" "$HOME/src/vaahana" "$HOME/girivs82/vaahana"; do
        [ -n "$_root" ] || continue
        if [ -f "$_root/$_rel" ]; then
            printf '%s/%s\n' "$_root" "$_rel"
            exit 0
        fi
    done
    exit 1
)
