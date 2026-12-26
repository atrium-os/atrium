# The compiler every Columen build and check uses. Source this, with
# ROOT set to the checkout, in any script that runs Cargo for Columen
# from outside the tree: there rust-toolchain.toml does not apply, and
# without this each machine uses whatever its default is (review finding
# C-K-1: two machines built kernels with different stack frames, and the
# gate checked with another compiler than the one that built the image).
#
# Sets and exports RUSTUP_TOOLCHAIN to the channel rust-toolchain.toml
# pins, and COLUMEN_RUSTC to what that compiler says it is. Returns 1,
# with a line on stderr, if nothing is pinned or the pin is not
# installed. Verus and Kani bring compilers of their own: run them with
# `env -u RUSTUP_TOOLCHAIN`.
columen_toolchain() {
    COLUMEN_PIN="$(sed -n 's/^channel *= *"\(.*\)"$/\1/p' "$ROOT/rust-toolchain.toml")"
    if [ -z "$COLUMEN_PIN" ]; then
        echo "columen: no toolchain is pinned in $ROOT/rust-toolchain.toml" >&2
        return 1
    fi
    RUSTUP_TOOLCHAIN="$COLUMEN_PIN"
    export RUSTUP_TOOLCHAIN
    COLUMEN_RUSTC="$(rustc --version 2>/dev/null)" || COLUMEN_RUSTC=
    case "$COLUMEN_RUSTC" in
        "rustc "*) ;;
        *)
            echo "columen: the pinned toolchain $COLUMEN_PIN is not installed (rustup toolchain install $COLUMEN_PIN)" >&2
            return 1
            ;;
    esac
    export COLUMEN_RUSTC
}
