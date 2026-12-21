#!/bin/sh
# Cross-check the RDNA2 tables against LLVM: every base-form instruction,
# encoded with zero fields, must disassemble (gfx1036) to the same mnemonic.
# Usage: sh gen/rdna2_llvm_check.sh [llvm-mc]   (from atrium-rdna4-isa/)
MC=${1:-llvm-mc-19}
T=$(mktemp -d) || exit 1
trap 'rm -rf "$T"' EXIT
cargo run -q --example rdna2_llvm > "$T/list" || exit 1
n=0; bad=0; unk=0
while IFS="$(printf '\t')" read -r name enc bytes; do
    n=$((n + 1))
    out=$(echo "$bytes" | "$MC" --disassemble -triple=amdgcn -mcpu=gfx1036 2>&1 | grep -v '^\s*\.text' | head -1)
    got=$(echo "$out" | awk '{print $1}' | sed -E 's/_(e32|e64|sdwa|dpp)$//')
    want=$(echo "$name" | tr 'A-Z' 'a-z')
    case "$out" in *invalid*|*warning*) unk=$((unk + 1)); echo "UNDECODED $name $enc: $out";;
    *) [ "$got" = "$want" ] || { bad=$((bad + 1)); echo "MISMATCH $name $enc: llvm says $got"; };;
    esac
done < "$T/list"
echo "rdna2 vs llvm-mc gfx1036: $n checked, $bad mismatched, $unk not decoded by LLVM"
