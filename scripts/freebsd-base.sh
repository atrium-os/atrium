#!/bin/sh
# The FreeBSD an installed Atrium carries, from our own source: the userland
# without CDDL code, the Atrium kernel and its modules, all of them signed.
#
#   sh scripts/freebsd-base.sh build             buildworld (cloud: ~1 h on 4 cores)
#   sh scripts/freebsd-base.sh tools             makefs and mkimg for this host, into $TOBJ
#   sh scripts/freebsd-base.sh pack --key KEY --out base-freebsd.tar [--ko FILE]...
#
# KEY is the boot key's private half (PEM, P-256). It signs every module, and
# its public half goes into the packed /boot/loader.conf with
# kern.kld.require_sig=1. --ko adds one of Atrium's own modules (tessera_fs.ko,
# atrium_ksig.ko). `pack` refuses copyleft code that nobody has decided on
# (scripts/freebsd-base-pack.py) and gives root no password to log in with:
# FreeBSD's own file has an empty one.
# The image builder takes the result as --freebsd-base.
#
#   FBSD_SRC      the fork (~/atrium-os/freebsd-src)
#   OBJ           build directory of the userland (~/obj-world)
#   KOBJ          build directory where KERNCONF was built (RUNBOOK §4)
#   TOBJ          build directory of the image tools (~/obj-tools)
#   KERNCONF      ATRIUM-NODEBUG
#   LLVMBIN       the host's LLVM 19 (/usr/lib/llvm-19/bin)
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
die() { printf 'freebsd-base: %s\n' "$1" >&2; exit 1; }
FBSD_SRC="${FBSD_SRC:-$HOME/atrium-os/freebsd-src}"
TARGET="${TARGET:-amd64}"
case "$TARGET" in amd64) TARGET_ARCH=amd64 ;; arm64) TARGET_ARCH=aarch64 ;; *) die "TARGET=$TARGET?" ;; esac
OBJ="${OBJ:-$HOME/obj-world}"
KOBJ="${KOBJ:-$HOME/obj-$TARGET}"
KERNCONF="${KERNCONF:-ATRIUM-NODEBUG}"
L="${LLVMBIN:-/usr/lib/llvm-19/bin}"
JOBS="${JOBS:-$(getconf _NPROCESSORS_ONLN)}"
KLP="${KLP:-$ROOT/atrium-klp/target/release/atrium-klp}"
[ -f "$FBSD_SRC/tools/build/make.py" ] || die "no FreeBSD source at $FBSD_SRC"

# mk OBJDIR args...  An RUSTFLAGS here would replace the Rust kernel parts' own.
mk() {
    _obj="$1"; shift
    mkdir -p "$_obj"
    # SYSROOT and MEM (cloud-vm.sh's guest size) are FreeBSD's own names too: with them
    # set, headers are installed elsewhere and libc++ does not install.
    env -u RUSTFLAGS -u SYSROOT -u MEM CC="$L/clang" CXX="$L/clang++" CPP="$L/clang-cpp" MAKEOBJDIRPREFIX="$_obj" \
        XAR="$L/llvm-ar" XNM="$L/llvm-nm" XRANLIB="$L/llvm-ranlib" XSTRIPBIN="$L/llvm-strip" \
        XSIZE="$L/llvm-size" XSTRINGS="$L/llvm-strings" XOBJCOPY="$L/llvm-objcopy" \
        "$FBSD_SRC/tools/build/make.py" --cross-bindir="$L" TARGET="$TARGET" TARGET_ARCH="$TARGET_ARCH" \
        SRCCONF="$ROOT/etc/src.conf.atrium-base" ${MAKE_EXTRA:-} "$@"
}

cmd="${1:-}"; [ $# -eq 0 ] || shift
case "$cmd" in
build)
    mk "$OBJ" -j"$JOBS" buildworld
    ;;
tools)
    # FreeBSD's image tools as host programs, for build-live-installer.sh. In turn: with
    # -j these targets, given together, would run at the same time.
    TOBJ="${TOBJ:-$HOME/obj-tools}"
    for t in _worldtmp _legacy _bootstrap-tools; do
        mk "$TOBJ" -j"$JOBS" WITH_DISK_IMAGE_TOOLS_BOOTSTRAP=yes "$t"
    done
    T="$TOBJ$FBSD_SRC/$TARGET.$TARGET_ARCH/tmp/legacy/bin"
    [ -x "$T/makefs" ] && [ -x "$T/mkimg" ] || die "no makefs and mkimg in $T"
    echo "freebsd-base: $T"
    ;;
pack)
    KEY=""; OUT=""; KOS=""
    while [ $# -gt 0 ]; do
        [ $# -ge 2 ] || die "$1 needs a value"
        case "$1" in
            --key) KEY="$2" ;;
            --out) OUT="$2" ;;
            --ko)  [ -f "$2" ] || die "--ko: no such file: $2"; KOS="$KOS
$2" ;;
            *) die "unknown option $1" ;;
        esac
        shift 2
    done
    [ -f "$KEY" ] || die "--key: no such file: $KEY"
    [ -n "$OUT" ] || die "--out FILE"
    command -v bsdtar >/dev/null || die "bsdtar is needed (libarchive-tools)"
    OT="$OBJ$FBSD_SRC/$TARGET.$TARGET_ARCH"
    KT="$KOBJ$FBSD_SRC/$TARGET.$TARGET_ARCH"
    [ -f "$KT/sys/$KERNCONF/kernel" ] || die "no $KERNCONF kernel under $KT"
    W="$(mktemp -d "${TMPDIR:-/tmp}/freebsd-base.XXXXXX")"
    trap 'rm -rf "$W"' EXIT
    # -DNO_ROOT: owners and modes go to METALOG, not to the files.
    mk "$OBJ" installworld distribution DESTDIR="$W/root" -DNO_ROOT > "$W/install.log" 2>&1 \
        || { tail -20 "$W/install.log" >&2; die "installing the userland"; }
    mk "$KOBJ" installkernel KERNCONF="$KERNCONF" DESTDIR="$W/root" -DNO_ROOT WITHOUT_KERNEL_SYMBOLS=yes \
        > "$W/kernel.log" 2>&1 || { tail -20 "$W/kernel.log" >&2; die "installing the kernel"; }

    python3 -I "$ROOT/scripts/freebsd-base-pack.py" licences --src "$FBSD_SRC" \
        --world "$OT" --kernel "$KT/sys/$KERNCONF"

    K="$W/root/boot/kernel"
    printf '%s\n' "$KOS" | while IFS= read -r ko; do [ -z "$ko" ] || cp "$ko" "$K/"; done
    python3 -I "$ROOT/scripts/freebsd-base-pack.py" drop-modules "$K"
    KLP="$KLP" sh "$ROOT/scripts/sign-kmods.sh" --key "$KEY" "$K"
    # Which module drives which device, and what each one needs.
    "$OT/tmp/legacy/bin/kldxref" "$K"

    # The key as the kernel reads it: its id, and the point itself.
    ID="$(openssl pkey -in "$KEY" -pubout -outform DER | sha256sum | cut -d' ' -f1)"
    PT="$(openssl pkey -in "$KEY" -pubout -outform DER | tail -c 65 | od -An -v -tx1 | tr -d ' \n')"
    [ "${#PT}" -eq 130 ] || die "$KEY is not a P-256 key"
    printf 'kern.kld.require_sig="1"\nkern.klp.boot_keys="%s:%s"\n' "$ID" "$PT" > "$W/root/boot/loader.conf"

    # FreeBSD's logo is its trademark, not ours to start with. And while the kernel
    # shows a boot picture, the first key press puts the text console back on the
    # screen, over a desktop that draws without a graphics driver.
    rm -f "$W/root/boot/images/freebsd-"*

    # Nobody logs in as root with no password.
    MP="$W/root/etc/master.passwd"
    awk -F: 'BEGIN { OFS = ":" } !/^#/ && $2 == "" { $2 = "*" } { print }' "$MP" > "$W/mp"
    cat "$W/mp" > "$MP"
    "$OT/tmp/legacy/bin/pwd_mkdb" -p -d "$W/root/etc" "$MP"

    python3 -I "$ROOT/scripts/freebsd-base-pack.py" list --root "$W/root" --out "$W/list"
    (cd "$W/root" && bsdtar -cf "$W/out.tar" @"$W/list")
    mv "$W/out.tar" "$OUT"
    ls -l "$OUT" | awk '{ printf "freebsd-base: %s, %d MB\n", $NF, $5 / 1000000 }'
    ;;
*)
    die "usage: freebsd-base.sh build | tools | pack --key KEY --out FILE [--ko FILE]..."
    ;;
esac
