# fabrica-build.sh: shared POSIX sh helper for building Atrium userspace via Fabrica.
#
# Sourced by production build, deploy, and image-staging scripts under scripts/.
# Strict POSIX sh: no bashisms, safe quoting everywhere, fail-closed, no `cd`
# leaking out of subshells, and never clobbers the caller's traps or variables
# (internal variables use the `_fb_` prefix).
#
# Functions:
#   fabrica_ensure_host_bin <repo>
#       Build host `fabrica` unless `$FABRICA_BIN` is already executable or
#       `${CARGO_TARGET_DIR:-$repo/portcullis/target}/release/fabrica` already
#       exists (set `FABRICA_FORCE_BUILD=1` to rebuild the default path).
#       Sets `FABRICA_BIN` and prints it to stdout.
#
#   fabrica_resolve_sysroot <arch> [repo]
#       Resolve a validated FreeBSD sysroot for `arm64`/`aarch64` or
#       `amd64`/`x86_64` (accepts Rust target triples too). Respects `$SYSROOT`,
#       `$HOME/atrium-vm/sysroot`, `$HOME/atrium-vm-amd64/sysroot`,
#       `$HOME/atrium-vm/sysroot-amd64`, and `$repo/sysroot` / `$repo/sysroot-amd64`.
#       Prints the resolved sysroot directory to stdout.
#
#   fabrica_resolve_cc_and_ar
#       Resolve `clang` and `llvm-ar` (falling back to `ar`) across `$LLVMBIN`,
#       `/usr/lib/llvm-{18,19}/bin`, Homebrew LLVM, and `$PATH`. Sets
#       `FABRICA_CLANG` and `FABRICA_AR`; fails closed if either is missing.
#
#   fabrica_build_tessera_core <repo> <target> <sysroot> <out_dir>
#       Cross-compile `libtessera_core.a` from `atrium-tessera/core/Makefile`'s
#       `SRCS` into `<out_dir>/libtessera_core.a` for recipes linking `tessera-sys`.
#
#   fabrica_build_set <repo> <set_toml> <target> <sysroot> <out_dir> <bin_dir> [lib_dir] [tessera_core_lib]
#       Vendor (unless `$FABRICA_VENDOR_DIR` is set) and run
#       `fabrica build-set --enforce-license` with `--cargo-target-cache`
#       (default `$HOME/.cache/fabrica-cargo-cache`, mode 0700, never `/tmp`).
#       Pass `target=host` and `sysroot=""` (or `"-"` / `"none"`) for host-native
#       builds, or `sysroot="none"` for `#![no_std]` cross targets that require no
#       FreeBSD sysroot. Pass `""` or `"-"` for unused optional `<bin_dir>`,
#       `[lib_dir]`, or `[tessera_core_lib]`. Verifies `<out_dir>/build-manifest.list`
#       is non-empty.
#
#   fabrica_build_recipe <repo> <recipe_toml> <target> <sysroot> <out_dir> [bin_dir] [lib_dir] [tessera_core_lib]
#       Single-recipe equivalent using `fabrica vendor` + `fabrica build
#       --enforce-license`. Verifies `<out_dir>/content.index` is non-empty and
#       stages & SHA-256-verifies `bin/*` / `lib/*` into `[bin_dir]` / `[lib_dir]`
#       when requested.

_fabrica_err() {
    printf 'fabrica-build: error: %s\n' "$*" >&2
}

_fabrica_sha256_file() {
    _fb_sf="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$_fb_sf" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$_fb_sf" | awk '{print $1}'
    elif command -v sha256 >/dev/null 2>&1; then
        sha256 -q "$_fb_sf"
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 <"$_fb_sf" | awk '{print $NF}'
    else
        _fabrica_err "no SHA-256 tool found (need sha256sum, shasum, sha256, or openssl)"
        return 1
    fi
}

_fabrica_ensure_real_dir() {
    _fb_ed_dir="$1"
    _fb_ed_label="$2"
    case "$_fb_ed_dir" in
        ''|*/../*|*/..|../*|..)
            _fabrica_err "$_fb_ed_label '$_fb_ed_dir' is empty or contains '..'"
            return 1
            ;;
    esac
    if [ -L "$_fb_ed_dir" ]; then
        _fabrica_err "$_fb_ed_label '$_fb_ed_dir' must not be a symlink"
        return 1
    fi
    if [ -e "$_fb_ed_dir" ] && [ ! -d "$_fb_ed_dir" ]; then
        _fabrica_err "$_fb_ed_label '$_fb_ed_dir' exists and is not a directory"
        return 1
    fi
    mkdir -p "$_fb_ed_dir" || {
        _fabrica_err "could not create $_fb_ed_label '$_fb_ed_dir'"
        return 1
    }
    if [ -L "$_fb_ed_dir" ] || [ ! -d "$_fb_ed_dir" ]; then
        _fabrica_err "$_fb_ed_label '$_fb_ed_dir' is not a real directory"
        return 1
    fi
    return 0
}

_fabrica_stage_verified_file() {
    _fb_sv_src="$1"
    _fb_sv_dst="$2"
    _fb_sv_mode="$3"
    if [ -L "$_fb_sv_src" ] || [ ! -f "$_fb_sv_src" ]; then
        _fabrica_err "refusing to stage non-regular or symlink source '$_fb_sv_src'"
        return 1
    fi
    if [ -L "$_fb_sv_dst" ]; then
        _fabrica_err "refusing to overwrite symlink destination '$_fb_sv_dst'"
        return 1
    fi
    _fb_sv_want="$(_fabrica_sha256_file "$_fb_sv_src")" || return 1
    install -m "$_fb_sv_mode" "$_fb_sv_src" "$_fb_sv_dst" || return 1
    _fb_sv_got="$(_fabrica_sha256_file "$_fb_sv_dst")" || {
        rm -f "$_fb_sv_dst"
        return 1
    }
    if [ -z "$_fb_sv_want" ] || [ "$_fb_sv_want" != "$_fb_sv_got" ]; then
        rm -f "$_fb_sv_dst"
        _fabrica_err "SHA-256 mismatch staging '$_fb_sv_dst' (want $_fb_sv_want got $_fb_sv_got)"
        return 1
    fi
    return 0
}

_fabrica_is_valid_sysroot() {
    _fb_sr="$1"
    [ -n "$_fb_sr" ] \
        && [ ! -L "$_fb_sr" ] && [ -d "$_fb_sr" ] \
        && [ ! -L "$_fb_sr/lib" ] && [ -d "$_fb_sr/lib" ] \
        && [ ! -L "$_fb_sr/usr" ] && [ -d "$_fb_sr/usr" ] \
        && [ ! -L "$_fb_sr/usr/lib" ] && [ -d "$_fb_sr/usr/lib" ] \
        && [ ! -L "$_fb_sr/usr/lib/Scrt1.o" ] && [ -f "$_fb_sr/usr/lib/Scrt1.o" ] \
        && [ ! -L "$_fb_sr/usr/lib/crti.o" ] && [ -f "$_fb_sr/usr/lib/crti.o" ]
}

_fabrica_reject_unsafe_cache_path() {
    _fb_cp="$1"
    case "$_fb_cp" in
        ''|/tmp|/tmp/*|/private/tmp|/private/tmp/*|*/../*|*/..|../*|..)
            return 1
            ;;
    esac
    return 0
}

_fabrica_prepare_cache() {
    if [ -n "${FABRICA_CARGO_CACHE:-}" ]; then
        _fb_cache="$FABRICA_CARGO_CACHE"
    else
        if [ -z "${HOME:-}" ]; then
            _fabrica_err "HOME is unset and FABRICA_CARGO_CACHE is unset"
            return 1
        fi
        _fb_cache="$HOME/.cache/fabrica-cargo-cache"
    fi
    if ! _fabrica_reject_unsafe_cache_path "$_fb_cache"; then
        _fabrica_err "FABRICA_CARGO_CACHE='$_fb_cache' must be a private user directory (never /tmp or '..')"
        return 1
    fi
    if [ -L "$_fb_cache" ]; then
        _fabrica_err "FABRICA_CARGO_CACHE='$_fb_cache' must not be a symlink"
        return 1
    fi
    if [ -e "$_fb_cache" ] && [ ! -d "$_fb_cache" ]; then
        _fabrica_err "FABRICA_CARGO_CACHE='$_fb_cache' exists and is not a directory"
        return 1
    fi
    if [ ! -d "$_fb_cache" ]; then
        ( umask 077 && mkdir -p "$_fb_cache" ) || {
            _fabrica_err "could not create FABRICA_CARGO_CACHE='$_fb_cache'"
            return 1
        }
    fi
    chmod 0700 "$_fb_cache" || {
        _fabrica_err "could not chmod 0700 FABRICA_CARGO_CACHE='$_fb_cache'"
        return 1
    }
    if [ -L "$_fb_cache" ] || [ ! -d "$_fb_cache" ]; then
        _fabrica_err "FABRICA_CARGO_CACHE='$_fb_cache' is not a real directory"
        return 1
    fi
    return 0
}

_fabrica_prepare_vendor() {
    _fb_pv_repo="$1"
    _fb_pv_input="$2"
    _fb_vendor=""
    _fb_vendor_tmp=""

    if [ -n "${FABRICA_VENDOR_DIR:-}" ]; then
        if [ -L "$FABRICA_VENDOR_DIR" ] || [ ! -d "$FABRICA_VENDOR_DIR" ]; then
            _fabrica_err "FABRICA_VENDOR_DIR='$FABRICA_VENDOR_DIR' is not an existing real directory"
            return 1
        fi
        _fb_vendor="$FABRICA_VENDOR_DIR"
        return 0
    fi

    _fb_vendor_tmp="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-vendor.XXXXXX")" || {
        _fabrica_err "mktemp -d failed for Fabrica vendor workspace"
        return 1
    }
    chmod 0700 "$_fb_vendor_tmp" || {
        rm -rf "$_fb_vendor_tmp"
        _fb_vendor_tmp=""
        _fabrica_err "chmod 0700 failed for Fabrica vendor workspace"
        return 1
    }
    _fb_vendor="$_fb_vendor_tmp/vendor"
    _fb_vrc=0
    "$FABRICA_BIN" vendor "$_fb_pv_input" \
        --source-checkout "$_fb_pv_repo" \
        --out "$_fb_vendor" >&2 || _fb_vrc=$?
    if [ "$_fb_vrc" -ne 0 ]; then
        rm -rf "$_fb_vendor_tmp"
        _fb_vendor_tmp=""
        _fabrica_err "fabrica vendor failed for $_fb_pv_input (exit $_fb_vrc)"
        return "$_fb_vrc"
    fi
    return 0
}

_fabrica_validate_target_and_sysroot() {
    _fb_vt_repo="$1"
    _fb_vt_target="$2"
    _fb_vt_sysroot="$3"
    _fb_resolved_sysroot=""

    case "$_fb_vt_target" in
        host)
            if [ -n "$_fb_vt_sysroot" ] && [ "$_fb_vt_sysroot" != "-" ] && [ "$_fb_vt_sysroot" != "none" ]; then
                _fabrica_err "target=host must not specify a FreeBSD sysroot (got '$_fb_vt_sysroot')"
                return 1
            fi
            _fb_resolved_sysroot=""
            return 0
            ;;
        aarch64-unknown-freebsd|x86_64-unknown-freebsd)
            if [ "$_fb_vt_sysroot" = "none" ]; then
                # Explicit sysroot-less mode for #![no_std] static targets (e.g. Hospes).
                _fb_resolved_sysroot=""
                return 0
            elif [ -z "$_fb_vt_sysroot" ] || [ "$_fb_vt_sysroot" = "-" ]; then
                _fb_resolved_sysroot="$(fabrica_resolve_sysroot "$_fb_vt_target" "$_fb_vt_repo")" || return 1
            else
                if ! _fabrica_is_valid_sysroot "$_fb_vt_sysroot"; then
                    _fabrica_err "sysroot '$_fb_vt_sysroot' is not a valid FreeBSD sysroot (need lib/, usr/lib/{Scrt1.o,crti.o})"
                    return 1
                fi
                _fb_resolved_sysroot="$_fb_vt_sysroot"
            fi
            return 0
            ;;
        *)
            _fabrica_err "unsupported target '$_fb_vt_target' (expected host, aarch64-unknown-freebsd, or x86_64-unknown-freebsd)"
            return 1
            ;;
    esac
}

_fabrica_validate_tessera_core_lib() {
    _fb_tc="$1"
    if [ -z "$_fb_tc" ] || [ "$_fb_tc" = "-" ]; then
        return 0
    fi
    if [ -L "$_fb_tc" ] || [ ! -d "$_fb_tc" ]; then
        _fabrica_err "tessera_core_lib '$_fb_tc' is not an existing real directory"
        return 1
    fi
    if [ -L "$_fb_tc/libtessera_core.a" ] || [ ! -f "$_fb_tc/libtessera_core.a" ]; then
        _fabrica_err "tessera_core_lib '$_fb_tc' is missing libtessera_core.a"
        return 1
    fi
    return 0
}

fabrica_ensure_host_bin() {
    if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
        _fabrica_err "usage: fabrica_ensure_host_bin <repo>"
        return 1
    fi
    _fb_eh_repo="$1"
    if [ -L "$_fb_eh_repo" ] || [ ! -d "$_fb_eh_repo" ]; then
        _fabrica_err "repo '$_fb_eh_repo' is not an existing real directory"
        return 1
    fi
    _fb_eh_repo="$(CDPATH= cd -- "$_fb_eh_repo" && pwd -P)" || return 1

    if [ -n "${FABRICA_BIN:-}" ]; then
        if [ -f "$FABRICA_BIN" ] && [ -x "$FABRICA_BIN" ]; then
            printf '%s\n' "$FABRICA_BIN"
            return 0
        fi
        _fabrica_err "FABRICA_BIN='$FABRICA_BIN' is not an executable file"
        return 1
    fi

    _fb_eh_cand="${CARGO_TARGET_DIR:-$_fb_eh_repo/portcullis/target}/release/fabrica"
    if [ "${FABRICA_FORCE_BUILD:-0}" != "1" ] && [ -f "$_fb_eh_cand" ] && [ -x "$_fb_eh_cand" ]; then
        FABRICA_BIN="$_fb_eh_cand"
        printf '%s\n' "$FABRICA_BIN"
        return 0
    fi

    if [ ! -f "$_fb_eh_repo/portcullis/Cargo.toml" ]; then
        _fabrica_err "missing $_fb_eh_repo/portcullis/Cargo.toml"
        return 1
    fi

    # Build the host orchestrator in a subshell with cross-compile RUSTFLAGS
    # cleared so a caller's FreeBSD RUSTFLAGS cannot contaminate host fabrica.
    (
        cd "$_fb_eh_repo" \
            && unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_TARGET \
            && cargo build --locked --release \
                --manifest-path "$_fb_eh_repo/portcullis/Cargo.toml" \
                -p fabrica --bin fabrica
    ) >&2 || {
        _fabrica_err "cargo build failed for host fabrica"
        return 1
    }

    if [ -f "$_fb_eh_cand" ] && [ -x "$_fb_eh_cand" ]; then
        FABRICA_BIN="$_fb_eh_cand"
    elif [ -f "$_fb_eh_repo/portcullis/target/release/fabrica" ] \
        && [ -x "$_fb_eh_repo/portcullis/target/release/fabrica" ]; then
        FABRICA_BIN="$_fb_eh_repo/portcullis/target/release/fabrica"
    else
        _fabrica_err "host fabrica binary missing after build (checked $_fb_eh_cand)"
        return 1
    fi

    printf '%s\n' "$FABRICA_BIN"
    return 0
}

fabrica_resolve_sysroot() {
    if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
        _fabrica_err "usage: fabrica_resolve_sysroot <arch> [repo]"
        return 1
    fi
    _fb_rs_arch="$1"
    _fb_rs_repo="${2:-${REPO:-${ROOT:-${BSD:-}}}}"

    case "$_fb_rs_arch" in
        arm64|aarch64|aarch64-unknown-freebsd)
            _fb_rs_norm="arm64"
            ;;
        amd64|x86_64|x86_64-unknown-freebsd)
            _fb_rs_norm="amd64"
            ;;
        *)
            _fabrica_err "unsupported arch '$_fb_rs_arch' (expected arm64/aarch64 or amd64/x86_64)"
            return 1
            ;;
    esac

    if [ -n "${SYSROOT:-}" ]; then
        if _fabrica_is_valid_sysroot "$SYSROOT"; then
            printf '%s\n' "$SYSROOT"
            return 0
        fi
        _fabrica_err "SYSROOT='$SYSROOT' is not a valid FreeBSD sysroot (need lib/, usr/lib/{Scrt1.o,crti.o})"
        return 1
    fi

    _fb_rs_tried=""
    set --
    if [ "$_fb_rs_norm" = "arm64" ]; then
        if [ -n "${HOME:-}" ]; then
            set -- "$@" "$HOME/atrium-vm/sysroot"
        fi
        if [ -n "$_fb_rs_repo" ]; then
            set -- "$@" "$_fb_rs_repo/sysroot"
        fi
    else
        if [ -n "${HOME:-}" ]; then
            set -- "$@" "$HOME/atrium-vm-amd64/sysroot" "$HOME/atrium-vm/sysroot-amd64"
        fi
        if [ -n "$_fb_rs_repo" ]; then
            set -- "$@" "$_fb_rs_repo/sysroot-amd64"
        fi
    fi

    for _fb_rs_cand in "$@"; do
        _fb_rs_tried="${_fb_rs_tried} ${_fb_rs_cand}"
        if _fabrica_is_valid_sysroot "$_fb_rs_cand"; then
            printf '%s\n' "$_fb_rs_cand"
            return 0
        fi
    done

    _fabrica_err "no valid FreeBSD $_fb_rs_norm sysroot found (set SYSROOT; checked:${_fb_rs_tried})"
    return 1
}

fabrica_resolve_cc_and_ar() {
    _fb_rc_brew_llvm=""
    if command -v brew >/dev/null 2>&1; then
        _fb_rc_brew_prefix="$(brew --prefix llvm 2>/dev/null || true)"
        if [ -n "$_fb_rc_brew_prefix" ]; then
            _fb_rc_brew_llvm="$_fb_rc_brew_prefix/bin"
        fi
    fi

    FABRICA_CLANG=""
    FABRICA_AR=""
    for _fb_rc_dir in \
        "${LLVMBIN:-}" \
        "/usr/lib/llvm-${LLVM:-18}/bin" \
        "/usr/lib/llvm-19/bin" \
        "/usr/lib/llvm-18/bin" \
        "$_fb_rc_brew_llvm"; do
        if [ -n "$_fb_rc_dir" ]; then
            if [ -z "$FABRICA_CLANG" ] && [ -x "$_fb_rc_dir/clang" ]; then
                FABRICA_CLANG="$_fb_rc_dir/clang"
            fi
            if [ -z "$FABRICA_AR" ] && [ -x "$_fb_rc_dir/llvm-ar" ]; then
                FABRICA_AR="$_fb_rc_dir/llvm-ar"
            fi
        fi
    done
    if [ -z "$FABRICA_CLANG" ]; then
        FABRICA_CLANG="$(command -v clang 2>/dev/null || true)"
    fi
    if [ -z "$FABRICA_AR" ]; then
        FABRICA_AR="$(command -v llvm-ar 2>/dev/null || command -v ar 2>/dev/null || true)"
    fi
    if [ -z "$FABRICA_CLANG" ] || [ ! -x "$FABRICA_CLANG" ]; then
        _fabrica_err "clang not found (set LLVMBIN or install LLVM)"
        return 1
    fi
    if [ -z "$FABRICA_AR" ] || [ ! -x "$FABRICA_AR" ]; then
        _fabrica_err "llvm-ar / ar not found (set LLVMBIN or install LLVM/binutils)"
        return 1
    fi
    return 0
}

fabrica_build_tessera_core() {
    if [ "$#" -lt 4 ]; then
        _fabrica_err "usage: fabrica_build_tessera_core <repo> <target> <sysroot> <out_dir>"
        return 1
    fi
    _fb_tc_repo="$1"
    _fb_tc_target="$2"
    _fb_tc_sysroot="$3"
    _fb_tc_out="$4"

    if [ -L "$_fb_tc_repo" ] || [ ! -d "$_fb_tc_repo/atrium-tessera/core" ]; then
        _fabrica_err "missing atrium-tessera/core under '$_fb_tc_repo'"
        return 1
    fi
    if ! _fabrica_is_valid_sysroot "$_fb_tc_sysroot" || [ ! -d "$_fb_tc_sysroot/usr/include" ]; then
        _fabrica_err "invalid FreeBSD sysroot for libtessera_core.a: '$_fb_tc_sysroot'"
        return 1
    fi
    case "$_fb_tc_target" in
        aarch64-unknown-freebsd) _fb_tc_is_amd64=0 ;;
        x86_64-unknown-freebsd)  _fb_tc_is_amd64=1 ;;
        *)
            _fabrica_err "unsupported libtessera_core.a target '$_fb_tc_target'"
            return 1
            ;;
    esac

    fabrica_resolve_cc_and_ar || return 1

    _fb_tc_core="$_fb_tc_repo/atrium-tessera/core"
    _fb_tc_srcs="$(sed -n '/^SRCS=/,/[^\\]$/p' "$_fb_tc_core/Makefile" \
        | sed 's/^SRCS=//; s/\\$//' | tr -s ' \t' '\n' | grep '\.c$')"
    if [ -z "$_fb_tc_srcs" ]; then
        _fabrica_err "no SRCS found in $_fb_tc_core/Makefile"
        return 1
    fi

    _fabrica_ensure_real_dir "$_fb_tc_out" "tessera_core out_dir" || return 1
    rm -f "$_fb_tc_out"/*.o "$_fb_tc_out/libtessera_core.a"

    for _fb_tc_f in $_fb_tc_srcs; do
        set -- -D__libtessera_core__
        if [ "${TESSERA_C_DECODE:-}" != "1" ]; then
            set -- "$@" -DTESSERA_RUST_DECODE
        fi
        if [ "$_fb_tc_is_amd64" -eq 1 ]; then
            set -- "$@" -DBLAKE3_USE_X86=1
            case "$_fb_tc_f" in
                b3_blake3_sse41.c) set -- "$@" -msse4.1 ;;
                b3_blake3_avx2.c)  set -- "$@" -mavx2 ;;
            esac
        fi
        "$FABRICA_CLANG" --target="${_fb_tc_target}16.0" --sysroot="$_fb_tc_sysroot" \
            -isystem "$_fb_tc_sysroot/usr/include" -O2 -fPIC -fno-strict-aliasing \
            -I"$_fb_tc_core/include" -I"$_fb_tc_core/src" "$@" \
            -c "$_fb_tc_core/src/$_fb_tc_f" -o "$_fb_tc_out/${_fb_tc_f%.c}.o" || return 1
    done
    ZERO_AR_DATE=1 "$FABRICA_AR" rcs "$_fb_tc_out/libtessera_core.a" "$_fb_tc_out"/*.o || return 1
    [ -s "$_fb_tc_out/libtessera_core.a" ] || {
        _fabrica_err "failed to produce non-empty $_fb_tc_out/libtessera_core.a"
        return 1
    }
    return 0
}

fabrica_build_set() {
    if [ "$#" -lt 6 ] || [ "$#" -gt 8 ]; then
        _fabrica_err "usage: fabrica_build_set <repo> <set_toml> <target> <sysroot> <out_dir> <bin_dir> [lib_dir] [tessera_core_lib]"
        return 1
    fi
    _fb_bs_repo="$1"
    _fb_bs_set="$2"
    _fb_bs_target="$3"
    _fb_bs_sysroot="$4"
    _fb_bs_out="$5"
    _fb_bs_bin="$6"
    _fb_bs_lib="${7:-}"
    _fb_bs_tcore="${8:-}"

    if [ -L "$_fb_bs_repo" ] || [ ! -d "$_fb_bs_repo" ]; then
        _fabrica_err "repo '$_fb_bs_repo' is not an existing real directory"
        return 1
    fi
    _fb_bs_repo="$(CDPATH= cd -- "$_fb_bs_repo" && pwd -P)" || return 1

    if [ -z "$_fb_bs_set" ] || [ ! -f "$_fb_bs_set" ]; then
        _fabrica_err "recipe set not found: '$_fb_bs_set'"
        return 1
    fi
    if [ -z "$_fb_bs_out" ]; then
        _fabrica_err "out_dir must be non-empty"
        return 1
    fi

    _fabrica_validate_target_and_sysroot "$_fb_bs_repo" "$_fb_bs_target" "$_fb_bs_sysroot" || return 1
    _fb_bs_sysroot="$_fb_resolved_sysroot"
    _fabrica_validate_tessera_core_lib "$_fb_bs_tcore" || return 1

    fabrica_ensure_host_bin "$_fb_bs_repo" >/dev/null || return 1
    _fabrica_prepare_cache || return 1

    # Run temp-vendor creation and `fabrica build-set` inside a subshell with
    # its own EXIT/INT/TERM trap so temp vendor dirs are always removed on
    # signals without touching the caller's traps.
    _fb_rc=0
    (
        _fb_vendor_tmp=""
        _fb_cleanup_vendor() {
            if [ -n "$_fb_vendor_tmp" ] && [ -d "$_fb_vendor_tmp" ]; then
                rm -rf "$_fb_vendor_tmp"
            fi
        }
        trap _fb_cleanup_vendor EXIT INT TERM

        _fabrica_prepare_vendor "$_fb_bs_repo" "$_fb_bs_set" || exit $?

        set -- build-set "$_fb_bs_set" \
            --source-checkout "$_fb_bs_repo" \
            --vendor-dir "$_fb_vendor" \
            --target "$_fb_bs_target" \
            --cargo-target-cache "$_fb_cache" \
            --out "$_fb_bs_out" \
            --enforce-license

        if [ -n "$_fb_bs_sysroot" ]; then
            set -- "$@" --sysroot "$_fb_bs_sysroot"
        fi
        if [ -n "$_fb_bs_bin" ] && [ "$_fb_bs_bin" != "-" ]; then
            set -- "$@" --stage-bin-dir "$_fb_bs_bin"
        fi
        if [ -n "$_fb_bs_lib" ] && [ "$_fb_bs_lib" != "-" ]; then
            set -- "$@" --stage-lib-dir "$_fb_bs_lib"
        fi
        if [ -n "$_fb_bs_tcore" ] && [ "$_fb_bs_tcore" != "-" ]; then
            set -- "$@" --tessera-core-lib "$_fb_bs_tcore"
        fi
        if [ -n "${FABRICA_ONLY:-}" ]; then
            set -- "$@" --only "$FABRICA_ONLY"
        fi

        "$FABRICA_BIN" "$@"
    ) || _fb_rc=$?
    if [ "$_fb_rc" -ne 0 ]; then
        _fabrica_err "fabrica build-set failed for $_fb_bs_set (exit $_fb_rc)"
        return "$_fb_rc"
    fi

    if [ ! -s "$_fb_bs_out/build-manifest.list" ]; then
        _fabrica_err "fabrica build-set produced missing or empty $_fb_bs_out/build-manifest.list"
        return 1
    fi
    return 0
}

fabrica_build_recipe() {
    if [ "$#" -lt 5 ] || [ "$#" -gt 8 ]; then
        _fabrica_err "usage: fabrica_build_recipe <repo> <recipe_toml> <target> <sysroot> <out_dir> [bin_dir] [lib_dir] [tessera_core_lib]"
        return 1
    fi
    _fb_br_repo="$1"
    _fb_br_recipe="$2"
    _fb_br_target="$3"
    _fb_br_sysroot="$4"
    _fb_br_out="$5"
    _fb_br_bin="${6:-}"
    _fb_br_lib="${7:-}"
    _fb_br_tcore="${8:-}"

    if [ -L "$_fb_br_repo" ] || [ ! -d "$_fb_br_repo" ]; then
        _fabrica_err "repo '$_fb_br_repo' is not an existing real directory"
        return 1
    fi
    _fb_br_repo="$(CDPATH= cd -- "$_fb_br_repo" && pwd -P)" || return 1

    if [ -z "$_fb_br_recipe" ] || [ ! -f "$_fb_br_recipe" ]; then
        _fabrica_err "recipe not found: '$_fb_br_recipe'"
        return 1
    fi
    if [ -z "$_fb_br_out" ]; then
        _fabrica_err "out_dir must be non-empty"
        return 1
    fi

    _fabrica_validate_target_and_sysroot "$_fb_br_repo" "$_fb_br_target" "$_fb_br_sysroot" || return 1
    _fb_br_sysroot="$_fb_resolved_sysroot"
    _fabrica_validate_tessera_core_lib "$_fb_br_tcore" || return 1

    fabrica_ensure_host_bin "$_fb_br_repo" >/dev/null || return 1
    _fabrica_prepare_cache || return 1

    _fb_rc=0
    (
        _fb_vendor_tmp=""
        _fb_cleanup_vendor() {
            if [ -n "$_fb_vendor_tmp" ] && [ -d "$_fb_vendor_tmp" ]; then
                rm -rf "$_fb_vendor_tmp"
            fi
        }
        trap _fb_cleanup_vendor EXIT INT TERM

        _fabrica_prepare_vendor "$_fb_br_repo" "$_fb_br_recipe" || exit $?

        set -- build "$_fb_br_recipe" \
            --source-checkout "$_fb_br_repo" \
            --vendor-dir "$_fb_vendor" \
            --target "$_fb_br_target" \
            --cargo-target-cache "$_fb_cache" \
            --out "$_fb_br_out" \
            --enforce-license

        if [ -n "$_fb_br_sysroot" ]; then
            set -- "$@" --sysroot "$_fb_br_sysroot"
        fi
        if [ -n "$_fb_br_tcore" ] && [ "$_fb_br_tcore" != "-" ]; then
            set -- "$@" --tessera-core-lib "$_fb_br_tcore"
        fi
        _fb_br_rdir="$(dirname "$_fb_br_recipe")"
        if [ ! -L "$_fb_br_rdir/atrium.toml" ] && [ -f "$_fb_br_rdir/atrium.toml" ]; then
            set -- "$@" --manifest-dir "$_fb_br_rdir"
        fi

        "$FABRICA_BIN" "$@"
    ) || _fb_rc=$?
    if [ "$_fb_rc" -ne 0 ]; then
        _fabrica_err "fabrica build failed for $_fb_br_recipe (exit $_fb_rc)"
        return "$_fb_rc"
    fi

    if [ ! -s "$_fb_br_out/content.index" ]; then
        _fabrica_err "fabrica build produced missing or empty $_fb_br_out/content.index"
        return 1
    fi

    if [ -n "$_fb_br_bin" ] && [ "$_fb_br_bin" != "-" ]; then
        if [ ! -d "$_fb_br_out/bin" ]; then
            _fabrica_err "fabrica build produced no bin/ directory under $_fb_br_out"
            return 1
        fi
        _fabrica_ensure_real_dir "$_fb_br_bin" "bin_dir" || return 1
        _fb_br_bcount=0
        for _fb_br_f in "$_fb_br_out/bin"/*; do
            if [ ! -L "$_fb_br_f" ] && [ -f "$_fb_br_f" ]; then
                _fabrica_stage_verified_file "$_fb_br_f" "$_fb_br_bin/$(basename "$_fb_br_f")" 0755 || return 1
                _fb_br_bcount=$((_fb_br_bcount + 1))
            fi
        done
        if [ "$_fb_br_bcount" -eq 0 ]; then
            _fabrica_err "fabrica build staged 0 binaries from $_fb_br_out/bin"
            return 1
        fi
    fi

    if [ -n "$_fb_br_lib" ] && [ "$_fb_br_lib" != "-" ]; then
        if [ ! -d "$_fb_br_out/lib" ]; then
            _fabrica_err "fabrica build produced no lib/ directory under $_fb_br_out"
            return 1
        fi
        _fabrica_ensure_real_dir "$_fb_br_lib" "lib_dir" || return 1
        _fb_br_lcount=0
        for _fb_br_f in "$_fb_br_out/lib"/*; do
            if [ ! -L "$_fb_br_f" ] && [ -f "$_fb_br_f" ]; then
                _fabrica_stage_verified_file "$_fb_br_f" "$_fb_br_lib/$(basename "$_fb_br_f")" 0644 || return 1
                _fb_br_lcount=$((_fb_br_lcount + 1))
            fi
        done
        if [ "$_fb_br_lcount" -eq 0 ]; then
            _fabrica_err "fabrica build staged 0 libraries from $_fb_br_out/lib"
            return 1
        fi
    fi

    return 0
}
