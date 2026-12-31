#!/usr/bin/env python3
"""That Columen's arm64 kernel uses no floating-point or vector register
(docs/spec/columen-vectors.md, section on arm64; docs/spec/columen-arm64.md,
A64-11): a program's registers are saved when its core goes to another
thread, not at each entry, and CPACR_EL1.FPEN = 01 traps them at EL1, so
an instruction of the kernel's that names one is a fault where it runs.

Usage: python3 scripts/columen-vectors-aarch64.py KERNEL [--planted]

Reads the disassembly of every section that can run (objdump -d) and
refuses any instruction that names a vector or floating-point register
(b0-b31, h, s, d, q, v, z, p), FPCR or FPSR, or the SVE or SME state.
Words among the code (literal pools) are read as data. With --planted a
line that names one is added to what was read, and that must be refused:
the check's own control.
"""
import re
import subprocess
import sys

REGISTER = re.compile(r"(?<![\w.])([bhsdqvz][0-9]{1,2}|p[0-9]{1,2}|fpcr|fpsr|za|zt0|svcr)(?![\w])", re.I)
LINE = re.compile(r"^\s*([0-9a-f]+):\s+(?:[0-9a-f]{8}|(?:[0-9a-f]{2} ){4})\s*(.*)$")


def main():
    args = sys.argv[1:]
    planted = "--planted" in args
    paths = [a for a in args if not a.startswith("--")]
    if len(paths) != 1:
        print(__doc__)
        return 2
    out = subprocess.run(["objdump", "-d", paths[0]], capture_output=True, text=True, check=True).stdout
    lines = out.splitlines()
    if planted:
        lines.append("ffffffffc0080000: 00 00 80 d2 \tfmov\td0, xzr")
    read = 0
    bad = []
    for line in lines:
        m = LINE.match(line)
        if not m:
            continue
        text = m.group(2).split("//")[0].split(";")[0].strip()
        if not text or text.startswith(".word") or text.startswith("<unknown>"):
            continue
        read += 1
        mnemonic, _, operands = text.partition("\t")
        if REGISTER.search(operands) or mnemonic.lower().startswith(("fmov", "fadd", "fcvt", "ld1", "st1")):
            bad.append(line.strip())
    if read < 100:
        print(f"columen-vectors-aarch64: only {read} instructions read")
        return 1
    if bad:
        for b in bad[:20]:
            print(f"  names a vector or floating-point register: {b}")
        print(f"columen-vectors-aarch64: {len(bad)} of {read} instructions refused")
        return 1
    print(f"columen-vectors-aarch64: {read} instructions, none names a vector or floating-point register")
    return 0


if __name__ == "__main__":
    sys.exit(main())
