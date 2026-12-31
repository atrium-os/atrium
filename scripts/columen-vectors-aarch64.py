#!/usr/bin/env python3
"""That Columen's arm64 kernel uses no floating-point or vector register
(docs/spec/columen-vectors.md, section arm64; docs/spec/columen-arm64.md,
A64-11): a program's registers are saved when its core goes to another
thread, not at each entry, and CPACR_EL1.FPEN = 01 traps them at EL1, so
an instruction of the kernel's that names one is a fault where it runs.

Usage: python3 scripts/columen-vectors-aarch64.py KERNEL [--planted KIND]

Reads the disassembly (objdump -d) of every executable section but
.columen_user (the program EL0 runs, which the kernel's tables never let
EL1 run: PXN) and refuses:

- a section the disassembly does not cover word by word, from its first
  byte to its last;
- a word shown as data (`.word`, `<unknown>`) anywhere but the Image
  header's 64 bytes at the image's start, which the branch at byte 0
  jumps over: an encoded vector instruction hidden as data would pass a
  check of names only. The entry makes its constants with MOVZ and MOVK,
  so the code holds no literal pool;
- a word whose encoding class is not one the kernel may have: only data
  processing on immediates and on general registers, branches and system
  instructions, and loads and stores of general registers (A64 encoding
  index, op0, and V = 0 for loads and stores). Scalar floating point and
  Advanced SIMD, SVE, SME and the unallocated classes are refused,
  whatever the disassembler calls them;
- an MRS or MSR naming, by its number, SVCR, SMCR_ELx, ZCR_ELx,
  TPIDR2_EL0, FPCR or FPSR, and the MSR forms that change SVCR (SMSTART,
  SMSTOP);
- an operand naming a vector or floating-point register.

An allow-list of encoding classes, a list of refused registers. With
--planted KIND (name, data, class, sysreg, gap) a fault of that kind is
added to what was read, and must be refused: the check's own control.
"""
import re
import os
import subprocess
import sys

REGISTER = re.compile(r"(?<![\w.])([bhsdqvz][0-9]{1,2}|p[0-9]{1,2}|fpcr|fpsr|za|zt0|svcr)(?![\w])", re.I)
INSTRUCTION = re.compile(r"^\s*([0-9a-f]+):\s+([0-9a-f]{8})\s+(.*)$")
DATA = re.compile(r"^\s*([0-9a-f]+):\s+((?:[0-9a-f]{2} ){4})\s*(.*)$")
SECTION = re.compile(r"^\s*\d+\s+(\S+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+(TEXT)")
HEADER = 64
SKIPPED = {".columen_user"}
# (op0, op1, CRn, CRm, op2) of the registers that hold or set vector,
# SVE and SME state, at every level they have.
REFUSED_SYSREGS = {
    (3, 3, 4, 2, 2): "SVCR",
    (3, 0, 1, 2, 6): "SMCR_EL1",
    (3, 4, 1, 2, 6): "SMCR_EL2",
    (3, 5, 1, 2, 6): "SMCR_EL12",
    (3, 6, 1, 2, 6): "SMCR_EL3",
    (3, 0, 1, 2, 0): "ZCR_EL1",
    (3, 4, 1, 2, 0): "ZCR_EL2",
    (3, 5, 1, 2, 0): "ZCR_EL12",
    (3, 6, 1, 2, 0): "ZCR_EL3",
    (3, 3, 13, 0, 5): "TPIDR2_EL0",
    (3, 3, 4, 4, 0): "FPCR",
    (3, 3, 4, 4, 1): "FPSR",
}



def objdump():
    """The objdump to read an arm64 ELF with: `OBJDUMP` if set, Xcode's
    llvm-objdump on a Mac, else llvm-objdump on the PATH (Linux), else
    the one in the Rust toolchain's sysroot (`llvm-tools`)."""
    import shutil
    if os.environ.get("OBJDUMP"):
        return [os.environ["OBJDUMP"]]
    if shutil.which("xcrun"):
        return ["xcrun", "llvm-objdump"]
    for name in ("llvm-objdump", "rust-objdump"):
        if shutil.which(name):
            return [name]
    import glob
    try:
        root = subprocess.run(["rustc", "--print", "sysroot"], capture_output=True, text=True, check=True).stdout.strip()
        found = glob.glob(os.path.join(root, "lib", "rustlib", "*", "bin", "llvm-objdump"))
        if found:
            return [found[0]]
    except (OSError, subprocess.CalledProcessError):
        pass
    return ["llvm-objdump"]

def refused_class(word):
    """Why `word`'s encoding class is not the kernel's, or None."""
    op0 = (word >> 25) & 0xF
    if op0 in (0b1000, 0b1001):
        return None  # data processing, immediate
    if op0 in (0b1010, 0b1011):
        return None  # branches, exceptions, system
    if op0 & 0b0111 == 0b0101:
        return None  # data processing, register
    if op0 & 0b0101 == 0b0100:
        if word & (1 << 26):
            return "a load or store of a vector register"
        return None  # loads and stores of general registers
    if op0 & 0b0111 == 0b0111:
        return "scalar floating point or Advanced SIMD"
    if op0 == 0b0010:
        return "SVE"
    if op0 == 0b0000 and word >> 31:
        return "SME"
    return "an unallocated or undefined encoding"


def refused_sysreg(word):
    """Why an MRS or MSR in `word` is refused, or None."""
    if word & 0xFFD00000 == 0xD5100000:  # MRS, MSR (register)
        key = (2 + ((word >> 19) & 1), (word >> 16) & 7, (word >> 12) & 0xF, (word >> 8) & 0xF, (word >> 5) & 7)
        if key in REFUSED_SYSREGS:
            return f"{'MRS' if word & (1 << 21) else 'MSR'} {REFUSED_SYSREGS[key]}"
    if word & 0xFFF8F01F == 0xD500401F and (word >> 16) & 7 == 3 and (word >> 5) & 7 == 3:
        return "MSR SVCRxx (SMSTART or SMSTOP)"
    return None


def main():
    args = sys.argv[1:]
    planted = None
    if "--planted" in args:
        at = args.index("--planted")
        planted = args[at + 1] if at + 1 < len(args) else "name"
        del args[at : at + 2]
    if len(args) != 1:
        print(__doc__)
        return 2
    path = args[0]
    sections = []
    for line in subprocess.run(objdump() + ["-h", path], capture_output=True, text=True, check=True).stdout.splitlines():
        m = SECTION.match(line)
        if m and m.group(1) not in SKIPPED:
            sections.append((m.group(1), int(m.group(3), 16), int(m.group(2), 16)))
    out = subprocess.run(objdump() + ["-d", path], capture_output=True, text=True, check=True).stdout.splitlines()
    image_start = min((base for _, base, _ in sections), default=0)

    words = {}  # address -> (word, shown as data, text)
    current = None
    for line in out:
        if line.startswith("Disassembly of section "):
            current = line.split()[-1].rstrip(":")
            continue
        if current in SKIPPED:
            continue
        m = INSTRUCTION.match(line)
        if m:
            words[int(m.group(1), 16)] = (int(m.group(2), 16), False, m.group(3))
            continue
        m = DATA.match(line)
        if m:
            raw = bytes.fromhex(m.group(2).replace(" ", ""))
            words[int(m.group(1), 16)] = (int.from_bytes(raw, "little"), True, m.group(3))
    if planted and sections:
        _, base, size = sections[0]
        last = base + size - 4
        if planted == "name":
            words[last] = (0xD503201F, False, "fmov\td0, xzr")
        elif planted == "data":
            words[last] = (0xD503201F, True, ".word\t0xd503201f")
        elif planted == "class":
            words[last] = (0x4EA01C00, False, "orr\tx0, x0, x0")  # mov v0.16b, v0.16b
        elif planted == "sysreg":
            words[last] = (0xD51B4400, False, "msr\ts3_3_c4_c4_0, x0")  # FPCR
        elif planted == "gap":
            words.pop(last, None)

    bad = []
    read = 0
    for name, base, size in sections:
        for at in range(base, base + size, 4):
            if at < image_start + HEADER:
                continue  # the Image header, jumped over: data, read by the loader
            if at not in words:
                bad.append(f"{at:#x} in {name}: not covered by the disassembly")
                continue
            word, data, text = words[at]
            read += 1
            if data or "<unknown>" in text:
                bad.append(f"{at:#x}: a word shown as data: {text}")
                continue
            why = refused_class(word) or refused_sysreg(word)
            operands = text.partition("\t")[2].split("//")[0].split("<")[0]
            if not why and REGISTER.search(operands):
                why = "names a vector or floating-point register"
            if why:
                bad.append(f"{at:#x}: {why}: {word:08x} {text}")
    if read < 100:
        print(f"columen-vectors-aarch64: only {read} words read")
        return 1
    if bad:
        for b in bad[:20]:
            print(f"  {b}")
        print(f"columen-vectors-aarch64: {len(bad)} of {read} words refused")
        return 1
    print(
        f"columen-vectors-aarch64: {read} words of {len(sections)} sections, each an instruction of the kernel's "
        "classes, none naming a vector, floating-point, SVE or SME register"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
