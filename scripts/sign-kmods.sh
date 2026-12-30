#!/bin/sh
# Sign kernel modules for a system that loads only signed ones
# (kern.kld.require_sig=1): one <module>.ko.sig for each .ko found.
#
#   sh scripts/sign-kmods.sh --key KEY [--epoch N] [--out DIR] PATH...
#
# PATH is a .ko or a directory searched for them. Signatures go beside each
# module, or all into DIR. Every module the system may load needs one,
# FreeBSD's own too: apps need at least nullfs, unionfs, pf and hospes_trap
# (docs/spec/conditor.md §5.6), and the installer refuses a base without them.
# KEY is the boot key's private half (PEM, P-256); its public half is in
# kern.klp.boot_keys. KLP names the atrium-klp program.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KLP="${KLP:-$ROOT/atrium-klp/target/release/atrium-klp}"
die() { printf 'sign-kmods: %s\n' "$1" >&2; exit 1; }
KEY=""; EPOCH=1; OUT=""
while [ $# -gt 0 ]; do
    case "$1" in
        --key|--epoch|--out)
            [ $# -ge 2 ] || die "$1 needs a value"
            case "$1" in --key) KEY="$2" ;; --epoch) EPOCH="$2" ;; --out) OUT="$2" ;; esac
            shift 2 ;;
        -*) die "unknown option $1" ;;
        *) break ;;
    esac
done
[ -f "$KEY" ] || die "--key: no such file: $KEY"
[ -x "$KLP" ] || die "missing $KLP (cd atrium-klp && cargo build --release)"
[ $# -gt 0 ] || die "no module or directory given"
[ -z "$OUT" ] || mkdir -p "$OUT"
LIST="$(mktemp)"
trap 'rm -f "$LIST"' EXIT
# Links too (if_igb.ko -> if_em.ko): the kernel looks for the signature of the
# name it was asked for.
find "$@" \( -type f -o -type l \) -name '*.ko' > "$LIST"
[ -s "$LIST" ] || die "no .ko under $*"
if [ -n "$OUT" ]; then
    dup="$(sed 's|.*/||' "$LIST" | sort | uniq -d | head -3 | tr '\n' ' ')"
    [ -z "$dup" ] || die "two modules of one name: $dup"
fi
n=0
while IFS= read -r ko; do
    name="${ko##*/}"
    sig="$ko.sig"; [ -z "$OUT" ] || sig="$OUT/$name.sig"
    msg="$("$KLP" sign --patch "$ko" --target-elf "$ko" --target-name "$name" --key "$KEY" \
        --epoch "$EPOCH" --kind kmod --output "$sig" 2>&1)" || die "$ko: $msg"
    n=$((n + 1))
done < "$LIST"
printf 'signed %s modules\n' "$n"
