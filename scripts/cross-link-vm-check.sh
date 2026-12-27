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
gate_begin cross-link 9
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
# The start objects named for every link are the shared-library flavour (crtbeginS/crtendS):
# only the program start file is wrong in a library.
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

# The wrapper by hand, with a stand-in for the real linker that prints what it was given.
# rustc passes a response file only for very long links, so that branch is driven here.
X="$ROOT/scripts/cross-link/rust-lld"
mkdir -p "$W/fake" "$W/tmp"
printf '#!/bin/sh\nfor a in "$@"; do case "$a" in @*) echo "file=${a#@}"; cat "${a#@}";; *) echo "$a";; esac; done\n' > "$W/fake/rust-lld"
chmod 755 "$W/fake/rust-lld"
printf '%s\n' '-flavor' 'gnu' '"-shared"' '"/s/usr/lib/Scrt1.o"' '/s/usr/lib/crti.o' '/s/usr/lib/crtbeginS.o' 'a.o' > "$W/rsp"
R=$(PATH="$W/fake:$PATH" TMPDIR="$W/tmp" sh "$X" "@$W/rsp")
check "a response file: the start file is dropped, the rest kept, the copy removed" "0 1 1 1 0" \
    "$(echo "$R" | grep -c 'crt1') $(echo "$R" | grep -c 'crtbeginS') $(echo "$R" | grep -c '^a.o$') $(echo "$R" | grep -c '^file=') $(ls "$W/tmp" | wc -l | tr -d ' ')"
R=$(PATH="$W/fake:$PATH" sh "$X" -flavor gnu /s/usr/lib/Scrt1.o a.o -pie | tr '\n' ' ')
check "a program's link passes through unchanged" "-flavor gnu /s/usr/lib/Scrt1.o a.o -pie " "$R"
# PATH reaching the wrapper's own directory through a link must not make it run itself.
ln -s "$ROOT/scripts/cross-link" "$W/loop"
R=$(PATH="$W/loop:$W/fake:/usr/bin:/bin" sh "$X" -shared /s/usr/lib/Scrt1.o a.o | tr '\n' ' ')
R2=$(ATRIUM_CROSS_LINK=1 PATH="$W/fake:/usr/bin:/bin" sh "$X" a.o 2>/dev/null; echo "rc=$?")
check "it never runs itself: a link to its own folder is skipped, and a second entry is refused" "-shared a.o  rc=127" "$R $R2"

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
