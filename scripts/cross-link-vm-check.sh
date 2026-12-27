#!/bin/sh
# The cross-link: a shared library takes `environ` from the program, not from a private copy.
#
#   ARCH=amd64 sh scripts/cross-link-vm-check.sh
#
# Needs a running guest (scripts/cloud-vm.sh up). Builds scripts/cross-link/probe twice for
# the guest: through the tree's linker (scripts/cross-link/rust-lld, named in
# .cargo/config.toml), and through the plain rust-lld, which is the fault this guards against
# and the control: there the library must see no environment at all. If the control ever
# passes, the start file stopped defining `environ` and this check needs another one.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin cross-link 6
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
command -v llvm-readelf >/dev/null 2>&1 || gate_abort "llvm-readelf missing"

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
T="$TARGET"
P="$ROOT/scripts/cross-link/probe"
# The program exports `main`: a library linked with the start file refers to it and would not
# even load otherwise, and the control wants to run that library to show what it sees.
FLAGS="$CROSS_RUSTFLAGS -C link-arg=--export-dynamic-symbol=main"
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
(cd "$P" && RUSTFLAGS="$FLAGS" cargo build --release --target "$T" --target-dir "$W/fixed" >"$W/fixed.log" 2>&1) \
    || gate_abort "the probe did not build through the tree's linker ($(tail -1 "$W/fixed.log"))"
(cd "$P" && RUSTFLAGS="$FLAGS" cargo build --release --target "$T" --target-dir "$W/plain" \
    --config "target.$T.linker=\"rust-lld\"" >"$W/plain.log" 2>&1) \
    || gate_abort "the probe did not build through the plain linker ($(tail -1 "$W/plain.log"))"
F="$W/fixed/$T/release"; N="$W/plain/$T/release"

# How a symbol stands in a file: "UND", "defined" or "none".
sym() {
    llvm-readelf --syms "$1" | awk -v s="$2" '$NF == s { r = ($(NF-1) == "UND") ? "UND" : "defined"; if (r == "defined") { print r; f = 1; exit } }
        END { if (!f) print (r == "" ? "none" : r) }'
}
check "the library has no environ and no start routine of its own" "UND none" "$(sym "$F/libcrosslinkprobe.so" environ) $(sym "$F/libcrosslinkprobe.so" _start)"
check "a program still has both" "defined defined" "$(sym "$F/crosslink-probe" environ) $(sym "$F/crosslink-probe" _start)"
check "control: through the plain linker the library gets its own" "defined defined" "$(sym "$N/libcrosslinkprobe.so" environ) $(sym "$N/libcrosslinkprobe.so" _start)"

D=/var/tmp/crosslink
"$V" "rm -rf $D && mkdir -p $D" >/dev/null 2>&1
"$V" "cat > $D/probe && chmod 755 $D/probe" < "$F/crosslink-probe"
"$V" "cat > $D/fixed.so" < "$F/libcrosslinkprobe.so"
"$V" "cat > $D/plain.so" < "$N/libcrosslinkprobe.so"
check "the three files reached the guest" "3" "$(got "ls $D | wc -l" | tr -d ' ')"

R=$(got "cd $D; env -i A=1 B=2 C=3 ./probe ./fixed.so 2>&1; echo rc=\$?")
echo "    $R" | tr '\n' ' '; echo
check "in the guest the library sees the program's three variables" "library: 3 program: 3 rc=0" "$(echo $R)"
R=$(got "cd $D; env -i A=1 B=2 C=3 ./probe ./plain.so 2>&1; echo rc=\$?")
echo "    $R" | tr '\n' ' '; echo
check "control: the plain-linked library sees none" "library: -1 program: 3 rc=1" "$(echo $R)"
"$V" "rm -rf $D" >/dev/null 2>&1
gate_end
