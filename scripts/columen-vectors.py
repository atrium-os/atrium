#!/usr/bin/env python3
"""That Columen's kernel uses no floating-point or vector register
(docs/spec/columen-vectors.md, section 2).

Usage: python3 scripts/columen-vectors.py KERNEL [--kind NAME] [--planted function|bytes|section|gap|cr0|cr4|middle]

A program's registers are saved when its core goes to another thread and not at
each entry, so an instruction of the kernel's that writes one would change a
program that goes on, and one that reads one could keep what it held. This reads
the disassembly of every part of the image that can run, function by function:

- the instructions follow each other without a gap from the first byte of each
  such section to its last, so nothing in them is unread: data among the code
  is read as instructions too, and what is none is refused;
- each is one of the list below, and names no such register. The list is of
  the instructions the kernel has and may have, not of the ones to look for, so
  one that nobody thought of is refused and not passed over;
- every jump and call that names its target, every name in those sections and
  every stub of the processor's 256 entries is where an instruction begins that
  was read: the same bytes read from their middle could be another. A target in
  a register cannot be read here; a function's is one of the names;
- the few that save, load and set up the registers, and those that write CR0
  (which holds the bit that makes all of the others fault) or CR4 (which says
  who may use them), are in the
  functions named below and nowhere else, and each of those is there.

The image that uses one on purpose, to show that the processor stops it
(--kind smoke-sweep-touch), must have that one place, and only it may.

With --planted, a fault is added to what was read, and the image must be
refused: the build of an image runs each as this script's own control.
"""
import re
import subprocess
import sys

# What leaves the registers alone, by the disassembler's names (AT&T). The
# suffix that says an operand's size is taken off first.
PLAIN = set("""
adc add and bsf bsr bswap bt btc btr bts call cbtw clac cld cli cltd cltq cmp cmpxchg
cmpxchg8b cmpxchg16b cpuid cqto cs cwtd cwtl data16 dec div ds hlt idiv imul in inc int1 int3 invlpg
invpcid iret jmp lea leave lfence lgdt lidt lldt lock lret ltr mfence mov movabs
movs movsbl movsbq movsbw movslq movswl movswq movsww movzbl movzbq movzbw movzwl movzwq mul neg nop not
or out pause pop popf push pushf rdfsbase rdgsbase rdmsr rdrand rdseed rdtsc rdtscp rep repz repnz
ret rol ror sar sbb sfence shl shld shr shrd sidt sgdt sti std stos sub swapgs test
tzcnt ud2 wbinvd wrfsbase wrgsbase wrmsr xadd xchg xor lods scas
""".split())
CONDITION = re.compile(r"^(j|set|cmov)(a|ae|b|be|e|g|ge|l|le|ne|no|np|ns|o|p|s)$")
REGISTER = re.compile(r"%(st\b|mm\d|[xyzt]mm\d|k[0-7]\b|bnd\d)")
# The instructions that have to do with the registers, and the functions they
# may be in, by the kind of the function's name.
SAVE = r"^<columen_arch_x86_64::Core(?: as columen_hal::x86_64::Cpu)?>::save$"
LOAD = r"^columen_restore_at$"
# Where a core sets itself up: the boot, and a processor that arrives, with what
# the compiler puts into either.
SETS = r"^columen_kernel::(x86_64::boot::boot|others::arrive)::<|^columen_hal::x86_64::extended::apply::<|^<columen_arch_x86_64::Core as columen_hal::x86_64::(extended::Extended|features::control::Registers)>::"
# The memory type ranges are written with the caches off, a bit of CR0 too.
RANGES = r"^<columen_hal::x86_64::alike::Likeness>::give::<"
# The kernel that sweeps has the bit set that makes all of them fault while it
# runs, but for the save and the load.
WATCH = r"^<columen_arch_x86_64::Core>::(forbid|allow)_extended$"
ALLOWED = {
    "xsaves64": [SAVE],
    "xsave64": [SAVE],
    "xsavec64": [SAVE],
    "xrstors64": [LOAD],
    "xrstor64": [LOAD],
    "xsetbv": [SETS],
    "xgetbv": [SETS],
    "cr0": [SETS, RANGES, WATCH],
    "cr4": [SETS, RANGES],
}
# Where the 256 entries of the processor begin, 16 bytes apart.
STUBS = "columen_stubs"
# Of each line, one must be found: a list of functions that no longer exist
# would refuse nothing.
MUST = [{"xsaves64", "xsave64", "xsavec64"}, {"xrstors64", "xrstor64"}, {"xsetbv"}, {"cr0"}, {"cr4"}]


def run(*command):
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def sections(kernel):
    """Name, address and size of every section that can run."""
    found = []
    for line in run("readelf", "-SW", kernel).splitlines():
        m = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+(\S+)\s+([0-9a-f]+)\s+[0-9a-f]+\s+([0-9a-f]+)\s+\S+\s+([A-Z]*)\s", line)
        if m and "X" in m[5]:
            found.append((m[1], int(m[3], 16), int(m[4], 16)))
    return found


def executable(kernel):
    """Address and size of every part the image is loaded in that can run."""
    found = []
    for line in run("readelf", "-lW", kernel).splitlines():
        parts = line.split()
        if parts[:1] == ["LOAD"] and "E" in "".join(parts[6:-1]):
            found.append((int(parts[2], 16), int(parts[5], 16)))
    return found


def instructions(kernel):
    """Section, function, address, size and text of every instruction."""
    section = function = None
    for line in run("objdump", "-dzCw", kernel).splitlines():
        if line.startswith("Disassembly of section "):
            section, function = line[len("Disassembly of section "):].rstrip(":"), None
            continue
        m = re.match(r"^[0-9a-f]+ <(.*)>:$", line)
        if m:
            function = m[1]
            continue
        parts = line.split("\t")
        if len(parts) >= 2 and re.match(r"^\s*[0-9a-f]+:$", parts[0]):
            text = parts[2].strip() if len(parts) > 2 else ""
            yield section, function, int(parts[0].strip(" :"), 16), len(parts[1].split()), text


def kinds(text):
    """What of the state an instruction touches: nothing, or names."""
    text = re.sub(r"\s*(#|<).*$", "", text)
    found = set()
    if REGISTER.search(text):
        found.add("a register")
    control = re.search(r",\s*%(cr[04])$", text)
    if control:
        found.add(control[1])
    for word in text.split():
        if re.match(r"^[%$*(\-0-9]", word):
            break
        word = word.split(",")[0]
        plain = word in PLAIN or CONDITION.match(word) or (word[-1:] in "bwlq" and word[:-1] in PLAIN)
        if re.match(r"^rex(\.[WRXB]+)?$", word):
            plain = True
        if not plain:
            found.add(word)
            break
        if word not in ("lock", "rep", "repz", "repnz", "data16", "cs", "ds"):
            break
    return found


def main():
    arguments = sys.argv[1:]
    planted = None
    if "--planted" in arguments:
        at = arguments.index("--planted")
        planted = arguments[at + 1]
        del arguments[at:at + 2]
    kind = None
    if "--kind" in arguments:
        at = arguments.index("--kind")
        kind = arguments[at + 1]
        del arguments[at:at + 2]
    if kind == "smoke-sweep-touch":
        ALLOWED["fnclex"] = [r"^<columen_arch_x86_64::Core>::touch_extended$"]
        MUST.append({"fnclex"})
    kernel = arguments[0]
    run_here = sections(kernel)
    listing = list(instructions(kernel))
    bad = []
    if planted == "function":
        # One that the compiler might make, in a function of its own.
        s, f, a, n, _ = listing[len(listing) // 2]
        listing[len(listing) // 2] = (s, f, a, n, "movaps %xmm0,(%rdi)")
    elif planted == "bytes":
        # Written out by hand, where no function's name is: one that only
        # loads a control word.
        s, _, a, n, _ = listing[-1]
        listing[-1] = (s, "columen_restore_failed", a, n, "ldmxcsr (%rsp)")
    elif planted == "section":
        run_here.append((".text.more", 0xffffffff80f00000, 16))
    elif planted == "gap":
        del listing[len(listing) // 3]
    elif planted == "cr0":
        s, f, a, n, _ = listing[len(listing) // 2]
        listing[len(listing) // 2] = (s, f, a, n, "mov %rax,%cr0")
    elif planted == "cr4":
        s, f, a, n, _ = listing[len(listing) // 2]
        listing[len(listing) // 2] = (s, f, a, n, "mov %rax,%cr4")
    elif planted == "middle":
        # A jump into an instruction that has bytes to spare.
        long = next(item for item in listing if item[3] > 6)
        s, f, a, n, _ = listing[-1]
        listing[-1] = (s, f, a, n, f"jmp {long[2] + 2:x} <{long[1]}+2>")
    elif planted is not None:
        sys.exit(f"no such plant: {planted}")
    # Every part that can run is a section that was read, whole.
    for start, size in executable(kernel):
        inside = sum(s for _, a, s in run_here if start <= a and a + s <= start + size)
        covered = max((a + s for _, a, s in run_here if start <= a < start + size), default=start)
        if covered != start + size or size - inside >= 4096 * len(run_here):
            bad.append(f"the part of the image at {start:#x} is not all in a section that is read")
    by_section = {}
    for item in listing:
        by_section.setdefault(item[0], []).append(item)
    for name, start, size in run_here:
        at = start
        for _, function, address, length, _ in by_section.get(name, []):
            if address != at:
                bad.append(f"{name}: the bytes from {at:#x} to {address:#x} were not read, in {function}")
            at = address + length
        if at != start + size:
            bad.append(f"{name}: the bytes from {at:#x} to its end were not read")
    starts = {address for _, _, address, _, _ in listing}
    direct = 0
    for _, function, address, _, text in listing:
        m = re.match(r"^(?:[a-z0-9]+ )*(?:call|j[a-z]+)\s+([0-9a-f]+)\b", text)
        if m:
            direct += 1
            if int(m[1], 16) not in starts:
                bad.append(f"{address:#x} in {function} goes into the middle of an instruction: {text}")
    if not direct:
        bad.append("no jump that names its target was found: this script reads nothing")
    stubs = None
    for line in run("nm", kernel).splitlines():
        parts = line.split()
        if len(parts) != 3:
            continue
        at = int(parts[0], 16)
        if parts[2] == STUBS:
            stubs = at
        if any(start <= at < start + size for _, start, size in run_here if start + size != at) and at not in starts:
            bad.append(f"{parts[2]} is at {at:#x}, where no instruction begins")
    if stubs is None:
        bad.append(f"no {STUBS} in the image")
    else:
        bad += [f"entry {n} does not begin where an instruction does" for n in range(256) if stubs + 16 * n not in starts]
    seen = set()
    for _, function, address, _, text in listing:
        for kind in kinds(text):
            seen.add(kind)
            if not any(re.search(who, function or "") for who in ALLOWED.get(kind, [])):
                bad.append(f"{address:#x} in {function}: {text}")
    for some in MUST:
        if not seen & some:
            bad.append(f"no {' or '.join(sorted(some))} was found: this script reads nothing")
    if bad:
        for line in bad[:20]:
            print(f"columen-vectors: {line}", file=sys.stderr)
        sys.exit(f"columen-vectors: {kernel}: {len(bad)} places touch, or may touch, the registers of programs")
    print(f"{len(listing)} instructions in {len(run_here)} section(s) read, none but the named functions' touches a floating-point or vector register")


main()
