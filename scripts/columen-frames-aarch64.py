#!/usr/bin/env python3
"""The stack of Columen's arm64 kernel image (C48-3, A64-12).

Usage: python3 scripts/columen-frames-aarch64.py KERNEL STACK_BYTES
       [--planted frame|cycle|move|probe|gap]

The arm64 counterpart of columen-frames.py. It reads the image's
disassembly (llvm-objdump, as the vector scan does) and

- adds up, for each function, what its prologue takes from the stack
  pointer: pre-indexed stores (`stp x29, x30, [sp, #-N]!`), subtractions
  (`sub sp, sp, #N`) and stack probe loops (`sub x9, sp, #N` then a loop of
  `sub sp, sp, #0x1, lsl #12`). A function that moves the stack pointer in
  any other way fails the check, but for the entry code named below;
- fails it for a function that takes 4096 bytes or more, unless it only
  runs while the kernel boots (named below, each with a limit of its own);
- follows every `bl` and every `b` to another function. A function that
  can reach itself fails the check;
- adds up the deepest path from each place the kernel is entered at and
  compares it with the stack that entry runs on.

Calls through a register (`blr`, `br`) are the limit of the method, as on
x86-64: the callee is taken to be the deepest of the functions whose
address the image keeps (in its constants, or made with `adr`/`adrp`),
nested at most INDIRECT_LEVELS deep (formatting a line of text).

With --planted, a fault is added to what was read, and the image must be
refused. With COLUMEN_FRAMES_PATH=1, the deepest path from each entry is
printed, one function a line.
"""
import os
import re
import subprocess
import sys

PAGE = 4096
# Functions that run only while the kernel boots, and the most each may
# take: the boot's records of the machine (memory, processors, what was
# taken, what the root task is told) are held by value there.
BOOT_ONLY = {
    r"^columen_aarch64_main$": 8192,
    # It holds what the boot made (the kernel and what the root task
    # is told, 13.5 KiB) for as long as the image runs it.
    r"^columen_kernel_aarch64::kernel_boot$": 16384,
    # `Found` and the memory map by value, on their way to `rest`.
    r"^columen_kernel::aarch64::boot::boot::<": 16384,
    r"^columen_kernel::aarch64::boot::free$": 8192,
    # The table of lines (5 KiB), written in place once at boot.
    r"^columen_kernel_aarch64::run::give$": 8192,
    # The general half (the kernel thread's): 48 KiB on arm64; x86-64's
    # columen-frames.py lets it have 64.
    r"^columen_kernel::rest::rest::<": 65536,
    r"^<columen_hal::memory::Free>::(from_regions|between)": 8192,
    # The first cell's builder (the kernel thread's), run once from
    # `run::begin` on the boot stack, as x86-64 runs it on the loader's.
    r"^columen_kernel::first::build_from::<": 16384,
}
# Code that sets the stack pointer itself: the entry, and the vectors,
# which make room for a frame of registers before they call in.
ENTRY_CODE = {"columen_image_start", "columen_vectors", "columen_replace_kernel_root", "columen_secondary_start",
              "columen_el2_step"}
# Code that, at its end, sets the stack pointer to the stack's top
# again and leaves for EL0 (`Core::to_el0`, inlined): read for its
# frame, with that one setting allowed.
TO_EL0 = {"columen_aarch64_main", "columen_aarch64_trap", "columen_kernel_aarch64::run::begin", "columen_kernel_aarch64::run::waits", "columen_kernel_aarch64::run::arrives"}
# The places the kernel is entered at, and which stack each runs on.
ENTRIES = {
    "columen_aarch64_main": "boot",
    "columen_aarch64_trap": "call",
    "columen_aarch64_irq": "call",
    # A core PSCI started, on its own 16 KiB call stack.
    "columen_aarch64_secondary": "call",
    "columen_aarch64_fault": "fault",
}
INDIRECT_LEVELS = 3
# Calls back into a function that is already on the path, known to go
# no deeper than once more: `core`'s own panic path for a bad string
# slice, whose two halves call each other once on the way to the panic.
ONCE_MORE = {"core::str::slice_error_fail"}
# Functions that call each other in a circle, and how many times the
# circle can be gone round before it ends, as columen-frames.py has
# them for x86-64: the last capability to a thread goes, the thread is
# cut loose and its own two capabilities emptied the same way, and a
# third round answers Corrupt (`LEAF_ROUNDS` in columen-core, checked by
# columen-rounds.py).
CYCLES = [
    ([r"^<columen_core::kernel::Kernel<.*>>::clear_leaf$",
      r"^<columen_core::kernel::Kernel<.*>>::detach$",
      r"^<columen_core::kernel::Kernel<.*>>::detach_thread$",
      r"^<columen_core::kernel::Kernel<.*>>::detach_handler$"], 2),
    ([r"^<columen_core::kernel::Kernel<.*>>::revoke_step$",
      r"^<columen_core::kernel::Kernel<.*>>::destroy_step$",
      r"^<columen_core::kernel::Kernel<.*>>::slot_step$"], 2),
]


def cycle_of(name):
    """The circle a function is part of, and how often it is gone round."""
    for patterns, times in CYCLES:
        if any(re.search(p, name) for p in patterns):
            return patterns, times
    return None
# What a core's stack for calls and traps is to be (kernel design §5b):
# the trap and interrupt paths must fit in it, with a quarter to spare.
CALL_STACK = 16384
# The fault stack: the fault path must fit in it.
FAULT_STACK = 8192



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

def disassemble(kernel):
    out = subprocess.run(
        objdump() + ["-d", "--no-show-raw-insn", "-C", kernel],
        capture_output=True, text=True, check=True,
    ).stdout
    functions, order, at_of = {}, [], {}
    name = None
    for line in out.splitlines():
        m = re.match(r"^([0-9a-f]+) <(.*)>:$", line)
        if m:
            name = m.group(2)
            at_of[int(m.group(1), 16)] = name
            functions[name] = []
            order.append(name)
            continue
        m = re.match(r"^\s*([0-9a-f]+):\s+(\S+)\s*(.*)$", line)
        if m and name is not None:
            functions[name].append((int(m.group(1), 16), m.group(2), m.group(3)))
    return functions, at_of


def constants(kernel):
    """Every 8-byte word of the image's read-only data."""
    out = subprocess.run(
        objdump() + ["-s", "-j", ".rodata", kernel],
        capture_output=True, text=True, check=True,
    ).stdout
    data = bytearray()
    for line in out.splitlines():
        m = re.match(r"^ ([0-9a-f]+) ((?:[0-9a-f]{2,8} ?){1,4})", line)
        if m:
            for group in m.group(2).split():
                data += bytes.fromhex(group)
    return {int.from_bytes(data[i:i + 8], "little") for i in range(0, len(data) - 7)}


IMM = r"#(0x[0-9a-f]+|\d+)(?:, lsl #(\d+))?"


def imm(m, first=1):
    value = int(m.group(first), 0)
    return value << int(m.group(first + 1) or 0)


def frame(name, body):
    """What the function takes from the stack pointer, or why it cannot be read."""
    taken, probe, top = 0, None, None
    for _, op, args in body:
        if op == "adr" and "<__columen_stack_top>" in args:
            top = args.split(",")[0]
            continue
        # The core's call stack by its state page: `TPIDR_EL1` less
        # `CALL_BELOW` (`Core::to_el0`).
        if op == "mrs" and args.lower().endswith("tpidr_el1"):
            top = args.split(",")[0]
            continue
        if top and op == "sub" and args.startswith(f"{top}, {top}, #"):
            continue
        if name in TO_EL0 and top and op == "sub" and args.startswith(f"sp, {top}, "):
            continue
        if op in ("stp", "str") and re.search(r"\[sp, #-", args):
            m = re.search(r"\[sp, #-(0x[0-9a-f]+|\d+)\]!", args)
            if not m:
                return None, f"a store below sp that is not pre-indexed: {op} {args}"
            taken += int(m.group(1), 0)
        elif op == "sub" and re.match(r"x(9|16|17), sp, " + IMM, args):
            probe = imm(re.match(r"x(?:9|16|17), sp, " + IMM, args))
        elif op == "sub" and args.startswith("sp, sp, "):
            m = re.match(r"sp, sp, " + IMM + r"(?:\s|$)", args)
            if not m:
                return None, f"the stack pointer moved by a register: sub {args}"
            if probe is not None:
                taken += probe
                probe = 0
                continue
            taken += imm(m)
        elif op == "b.ne" and probe == 0:
            probe = None
        elif op == "mov" and args.startswith("sp,"):
            return None, f"the stack pointer set: mov {args}"
        elif op in ("add", "sub") and args.startswith("sp, x"):
            return None, f"the stack pointer set: {op} {args}"
    return taken, None


def callees(body, at_of, starts):
    direct, indirect = set(), False
    for _, op, args in body:
        if op in ("bl", "b"):
            m = re.match(r"0x([0-9a-f]+)", args)
            if m:
                target = int(m.group(1), 16)
                if target in at_of:
                    direct.add(at_of[target])
        elif op in ("blr", "br"):
            indirect = True
    return direct, indirect


def address_taken(functions, at_of, words):
    taken = {at_of[w] for w in words if w in at_of}
    for body in functions.values():
        for _, op, args in body:
            if op == "adr":
                m = re.search(r"0x([0-9a-f]+)", args)
                if m and int(m.group(1), 16) in at_of:
                    taken.add(at_of[int(m.group(1), 16)])
    return taken


def main():
    args = sys.argv[1:]
    planted = None
    if "--planted" in args:
        i = args.index("--planted")
        planted = args[i + 1]
        del args[i:i + 2]
    kernel, boot_stack = args[0], int(args[1], 0)
    functions, at_of = disassemble(kernel)
    words = constants(kernel)
    failed = []

    if planted == "frame":
        functions["columen_aarch64_trap"].insert(0, (0, "sub", "sp, sp, #0x2, lsl #12"))
    elif planted == "move":
        functions["columen_aarch64_trap"].insert(0, (0, "sub", "sp, sp, x8"))
    elif planted == "probe":
        functions["columen_aarch64_trap"][:0] = [
            (0, "sub", "x9, sp, #0x3, lsl #12"),
            (0, "sub", "sp, sp, #0x1, lsl #12"),
            (0, "cmp", "sp, x9"),
            (0, "b.ne", "0x0"),
        ]
    elif planted == "gap":
        functions["columen_aarch64_trap"].insert(0, (0, "stp", "x29, x30, [sp, #-x8]"))

    sizes = {}
    for name, body in functions.items():
        size, why = frame(name, body)
        if why and name not in ENTRY_CODE:
            failed.append(f"{name}: {why}")
            size = 0
        sizes[name] = size or 0
        limit = next((v for k, v in BOOT_ONLY.items() if re.search(k, name)), None)
        if sizes[name] >= PAGE and (limit is None or sizes[name] > limit):
            failed.append(f"{name} takes {sizes[name]} bytes of the stack"
                          + (f", more than its {limit}" if limit else ""))

    edges, indirect = {}, {}
    for name, body in functions.items():
        edges[name], indirect[name] = callees(body, at_of, None)
    if planted == "cycle":
        edges["columen_aarch64_trap"].add("columen_aarch64_trap")
    pointed = address_taken(functions, at_of, words)

    memo = {}

    def deepest(name, levels, path):
        key = (name, levels)
        circle = cycle_of(name)
        # A function of a circle is counted along each path afresh: what
        # it reaches depends on how many rounds are left.
        if key in memo and circle is None:
            return memo[key]
        if name in path and name in ONCE_MORE and path.count(name) == 1:
            return (sizes.get(name, 0), None)
        if name in path and circle is not None:
            patterns, times = circle
            loop = path[path.index(name):]
            inside = all(any(re.search(p, n) for p in patterns) for n in loop)
            if inside and path.count(name) >= times:
                # The round after the last is refused before it calls on.
                return (sizes.get(name, 0), None)
            if inside:
                path = path + [name]
                best, via = 0, None
                for callee in edges.get(name, ()):
                    depth = deepest(callee, levels, path)[0]
                    if depth > best:
                        best, via = depth, callee
                return (sizes.get(name, 0) + best, via)
        if name in path:
            raise RecursionError(" -> ".join(path[path.index(name):] + [name]))
        path = path + [name]
        best, via = 0, None
        for callee in edges.get(name, ()):
            depth = deepest(callee, levels, path)[0]
            if depth > best:
                best, via = depth, callee
        if indirect.get(name) and levels > 0:
            for callee in pointed:
                # A call through a pointer begins a path of its own:
                # how deep such calls nest is bounded by `levels`.
                depth = deepest(callee, levels - 1, [])[0]
                if depth > best:
                    best, via = depth, callee + " (through a pointer)"
        if circle is not None:
            return (sizes.get(name, 0) + best, via)
        memo[key] = (sizes.get(name, 0) + best, via)
        return memo[key]

    vectors = sizes.get("columen_vectors", 0)
    stacks = {"boot": boot_stack * 3 // 4, "call": CALL_STACK * 3 // 4, "fault": FAULT_STACK * 3 // 4}
    report = []
    for entry, stack in ENTRIES.items():
        if entry not in functions:
            failed.append(f"no {entry} in the image")
            continue
        try:
            depth = deepest(entry, INDIRECT_LEVELS, [])[0]
        except RecursionError as cycle:
            failed.append(f"a function reaches itself: {cycle}")
            continue
        if stack != "boot":
            depth += vectors
        report.append(f"{entry} {depth} of {stacks[stack]} ({stack} stack)")
        if depth > stacks[stack]:
            failed.append(f"{entry} goes {depth} bytes deep, more than the {stack} stack's {stacks[stack]}")
        if os.environ.get("COLUMEN_FRAMES_PATH"):
            name, levels = entry, INDIRECT_LEVELS
            while name:
                bare = name.replace(" (through a pointer)", "")
                if name != bare:
                    levels -= 1
                total, via = memo.get((bare, levels), (sizes.get(bare, 0), None))
                print(f"  {sizes.get(bare, 0):6} {total:6} {bare[:120]}")
                name = via
    if failed:
        for f in failed:
            print(f"columen-frames-aarch64: {f}", file=sys.stderr)
        sys.exit(1)
    print("columen-frames-aarch64: " + "; ".join(report))


if __name__ == "__main__":
    main()
