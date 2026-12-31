#!/usr/bin/env python3
"""The stack of Columen's kernel image (hardware layer design §5b, H3-1).

Usage: python3 scripts/columen-frames.py KERNEL [--planted frame|cycle|move|pointer|gap]

A core's stack for calls and traps is 16 KiB with an unmapped page below, the
stacks of its own that some faults are taken on are 8 KiB, and the boot runs on
the loader's stack. This reads the disassembly of the image and

- adds up, for each function, what it takes from the stack pointer: what it
  pushes, what it subtracts (in a loop too), what it aligns away. A function
  that moves the stack pointer in any way not known here fails the build,
  unless it is one of the few pieces of entry code named below. A function that
  takes 4096 bytes or more fails it too, unless it only ever runs while
  the kernel boots (named below, each with a limit of its own);
- follows every call and jump from one function to another. A function that can
  reach itself fails the build, but for those named below with how deep they
  go;
- adds up the deepest path from each place the kernel is entered at, and
  compares it with the stack that entry runs on.

Calls through a pointer are the limit of the method. One whose pointer is a
constant of the image is followed. For any other, the callee is taken to be the
deepest of the functions whose address the image keeps anywhere, and such calls
are taken to nest at most INDIRECT_LEVELS deep, which is what formatting a line
of text takes (the line, a value's own formatter, the writer). That is an
assumption and not a proof, and it is made only for the boot: a function that
an entry of the running kernel reaches (`columen_trap`) and that calls through
such a pointer fails the build. The test image prints how deep the boot core's
stack was actually used, and the smoke boot compares it.

With --planted, a fault is added to what was read, and the image must be
refused: the build of an image runs each as this script's own control.

With COLUMEN_FRAMES_PATH=1 in the environment, the deepest path from each
entry is printed too, one function a line with the bytes of its own frame
and of the deepest it can go.
"""
import os
import re
import struct
import subprocess
import sys

# Functions that run only before the boot core leaves the loader's stack,
# and the most each may take. Together they may take half of that stack,
# whose size is read from the loader's source: the other half is for
# everything they call. That half is the bound, and it is checked for the
# deepest path too (`_start` in ROOTS); a number here only makes growth
# seen, and may be raised while the half holds.
BOOT_ONLY = {
    r"^_start$": 49152,
    # With what the root task is told of the devices (three lists).
    r"^columen_kernel::x86_64::boot::boot::<": 98304,
    r"^columen_kernel::rest::rest::<": 65536,
    r"^<columen_hal::memory::Free>::(from_regions|between|mapped|reserved)::<": 8192,
    # The first cell's builder, which `_start` calls before it leaves the
    # loader's stack.
    r"^columen_kernel::first::build(_from)?::<": 16384,
    # The groups of every function there is, found once while the kernel
    # boots, on the boot core.
    r"^columen_hal::pci::groups::<": 8192,
    # What is read again of each group's path at `Attach`, found by the
    # same walk a second time, with a list of the groups a function is
    # watched for.
    r"^columen_hal::pci::watches::<": 8192,
    # Its one caller, which keeps what the running machine needs of
    # them: a compiler may put the list in this frame instead (one
    # did), and it is on the boot core's stack once, like the list.
    r"^columen_kernel::iommu::keep::<": 8192,
    # What the root task is handed of the devices, found once on the
    # boot core: the same list of groups, and the ranges.
    r"^columen_kernel::handed::find::<": 16384,
}
LOADER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "columen", "image", "boot-x86_64", "src", "main.rs")


def loader_stack() -> int:
    with open(LOADER, encoding="utf-8") as source:
        found = re.search(r"^const STACK_PAGES: u64 = (\d+);$", source.read(), re.M)
    return int(found.group(1)) * 4096 if found else 0



# Entry code that sets the stack pointer itself, by function and instruction.
OWN_MOVES = [
    (r"^columen_call(_32)?$", r"^mov\s+%gs:0x[0-9a-f]+,%rsp$"),
    (r"^columen_entered$", r"^lea\s+-0x[0-9a-f]+\(%rdi\),%rsp$"),
    # `Core::run_on` and `Core::leave`, inlined: each leaves the stack for good.
    (r"^_start$", r"^mov\s+%r\w+,%rsp$"),
    (r"^columen_kernel::leave$", r"^mov\s+%r\w+,%rsp$"),
]
# The one function that calls into its own middle: thirty-two calls whose
# returns are never taken, to overwrite the return predictor. What they push
# it takes off again, and is counted here.
OWN_CALLS = {"columen_fill_returns": 32 * 8}
# The entry code itself: the processor jumps there and no function calls it,
# whoever keeps its address. What it pushes is counted with the trap entry.
ENTRY_CODE = r"^columen_(stubs|call|call_32|entered)$"
# Functions that call themselves, and how many of them can be on the stack.
RECURSION = {
    # One for each level of tables.
    r"^columen_hal::x86_64::paging::check_table::<": 4,
    # Only in the smoke image that is built to run over its stack, which it
    # does: the count is not a bound there.
    r"^columen_kernel::sink$": 1,
}
# How deep calls through pointers are taken to nest.
INDIRECT_LEVELS = 3
# Where the kernel is entered, and the stack each entry has. The trap entry
# is counted on the smallest stack it can be on, with the registers the entry
# code pushes before it.
ENTRY_PUSHED = 22 * 8 + 16
# Functions that call each other in a circle, and how many times the circle
# can be gone round before it ends. Each is counted as one function that
# takes what all of them take together, that many times.
CYCLES = [
    # The last capability to a thread goes: the thread is cut loose, and the
    # two capabilities it holds itself (its address space, its root CNode)
    # are emptied the same way. Neither is a thread's, so the second round
    # is the last, and the kernel counts it (LEAF_ROUNDS in columen-core:
    # a third round answers Corrupt).
    ([r"^<columen_core::kernel::Kernel<.*>>::clear_leaf$",
      r"^<columen_core::kernel::Kernel<.*>>::detach$",
      r"^<columen_core::kernel::Kernel<.*>>::detach_thread$"], 2),
    # A revoke that meets the root of a destruction finishes it; a step of a
    # destruction that revokes names its own root, and such a step never
    # starts another destruction (`revoke_step`, the arm without a chain).
    # Counted by the kernel too (STEP_ROUNDS).
    ([r"^<columen_core::kernel::Kernel<.*>>::revoke_step$",
      r"^<columen_core::kernel::Kernel<.*>>::destroy_step$",
      r"^<columen_core::kernel::Kernel<.*>>::slot_step$"], 2),
]
# Where the kernel is entered, the stack that entry runs on, what the entry
# code has pushed there before, and what the entry never reaches on that
# stack. No entry may need more than half its stack.
#
# An entry from a program is always on its core's call stack: the entry code
# moves there what one of the core's own stacks took while a program ran. So
# everything the kernel does for a program (`from_program` in the image)
# counts against the call stack, and the rest of `columen_trap` against the
# smallest stack an entry can arrive on, which is each of the four a core
# has for the faults that must not trust the stack they interrupt.
TRAP = r"^columen_trap$"
PROGRAM = r"^columen_kernel::from_program$"
ROOTS = [
    (r"^_start$", "the loader's stack", None, 0, None),
    (r"^columen_kernel::on_own_stack$", "a core's call stack", 16384, 0, None),
    # Where a started processor goes on, with nothing on its stack yet.
    (r"^columen_kernel::arrived$", "a started core's call stack", 16384, 0, None),
    (TRAP, "a core's call stack, for an entry from a program", 16384, ENTRY_PUSHED, None),
    (TRAP, "the stack for a non-maskable interrupt", 8192, ENTRY_PUSHED, PROGRAM),
    (TRAP, "the stack for a double fault", 8192, ENTRY_PUSHED, PROGRAM),
    (TRAP, "the stack for a machine check", 8192, ENTRY_PUSHED, PROGRAM),
    (TRAP, "the stack for a debug exception", 8192, ENTRY_PUSHED, PROGRAM),
]


# What `--planted` adds to the disassembly it read: each is a fault this
# script must refuse the image for, and the image's build runs all of them.
PLANTED = {
    # A frame of 9 KiB, taken in a loop.
    "frame": """
ffffffff8ff00000 <planted_frame>:
ffffffff8ff00000:\tmov    %rsp,%r11
ffffffff8ff00003:\tsub    $0x2000,%r11
ffffffff8ff0000a:\tsub    $0x1000,%rsp
ffffffff8ff00011:\tmovq   $0x0,(%rsp)
ffffffff8ff00019:\tcmp    %r11,%rsp
ffffffff8ff0001c:\tjne    ffffffff8ff0000a <planted_frame+0xa>
ffffffff8ff0001e:\tsub    $0x400,%rsp
ffffffff8ff00025:\tret
""",
    # Two functions that call each other.
    "cycle": """
ffffffff8ff00000 <planted_one>:
ffffffff8ff00000:\tcall   ffffffff8ff00010 <planted_two>
ffffffff8ff00005:\tret

ffffffff8ff00010 <planted_two>:
ffffffff8ff00010:\tcall   ffffffff8ff00000 <planted_one>
ffffffff8ff00015:\tret
""",
    # A call through a pointer on the way from an entry (added to what was
    # read of the image itself, not as text).
    "pointer": "",
    # A jump that arrives between the load of a constant into a register
    # and the call through that register (built from the image, not text).
    "gap": "",
    # A frame whose size is not in the instruction.
    "move": """
ffffffff8ff00000 <planted_move>:
ffffffff8ff00000:\tsub    %rax,%rsp
ffffffff8ff00003:\tret
""",
}


class Unknown(Exception):
    """Something in the image this script cannot account for."""


def parse(text: str):
    """The functions of a disassembly: name to instructions, address to
    name, and name to the address of each instruction."""
    functions = {}
    starts = {}
    places = {}
    name = None
    for line in text.splitlines():
        found = re.match(r"^([0-9a-f]+) <(.*)>:$", line)
        if found:
            name = found.group(2)
            if name in functions:
                name = f"{name}@{found.group(1)}"
            functions[name] = []
            places[name] = []
            starts[int(found.group(1), 16)] = name
            continue
        found = re.match(r"^\s*([0-9a-f]+):\t(.*)$", line)
        if found and name is not None:
            functions[name].append(found.group(2).strip())
            places[name].append(int(found.group(1), 16))
    return functions, starts, places


def frame_of(name: str, instructions: list) -> int:
    """What a function takes from the stack pointer.

    A frame of more than a few pages is taken in a loop, a page at a time
    down to an address worked out first in r11: the size is the number
    taken from r11, and the loop's own page is not counted again.
    """
    taken = OWN_CALLS.get(name, 0)
    loop = False
    for text in instructions:
        if re.match(r"^push", text):
            taken += 8
            continue
        found = re.match(r"^sub\s+\$0x([0-9a-f]+),%r11$", text)
        if found:
            taken += int(found.group(1), 16)
            loop = True
            continue
        if re.match(r"^cmp\s+%r11,%rsp$", text):
            loop = False
            continue
        if not re.search(r",%rsp$", text) or re.match(r"^(cmp|test)\b", text):
            continue
        found = re.match(r"^sub\s+\$0x([0-9a-f]+),%rsp$", text)
        if found:
            size = int(found.group(1), 16)
            if size >= 1 << 31:
                raise Unknown(f"{name}: {text}")
            if not loop:
                taken += size
            continue
        found = re.match(r"^and\s+\$0xffffffffffffff([0-9a-f]{2}),%rsp$", text)
        if found:
            taken += 256 - int(found.group(1), 16)
            continue
        found = re.match(r"^add\s+\$0x([0-9a-f]+),%rsp$", text)
        if found and int(found.group(1), 16) < 1 << 31:
            continue
        # A frame pointer's way back.
        if re.match(r"^(mov\s+%rbp|lea\s+-0x[0-9a-f]+\(%rbp\)),%rsp$", text):
            continue
        if any(re.search(f, name) and re.match(i, text) for f, i in OWN_MOVES):
            continue
        raise Unknown(f"{name} moves the stack pointer in a way not known: {text}")
    return taken


def constants(path: str):
    """The read-only words of the image by address, 8 bytes each."""
    words = {}
    with open(path, "rb") as image:
        data = image.read()
    if data[:6] != b"\x7fELF\x02\x01":
        raise Unknown("the image is not a 64-bit little-endian ELF file")
    where, each, count = (
        struct.unpack_from("<Q", data, 32)[0],
        struct.unpack_from("<H", data, 54)[0],
        struct.unpack_from("<H", data, 56)[0],
    )
    for n in range(count):
        kind, flags, offset, address, _, size = struct.unpack_from("<IIQQQQ", data, where + n * each)
        if kind != 1 or flags & 1:
            continue
        for at in range(0, size - 7, 8):
            words[address + at] = struct.unpack_from("<Q", data, offset + at)[0]
    return words


# The registers a called function need not keep.
LOST_IN_A_CALL = ("rax", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11")


def whole(register: str) -> str:
    """The 64-bit register a register's name is a part of."""
    found = re.match(r"^(r\d+)[dwb]?$", register)
    if found:
        return found.group(1)
    parts = {"a": "rax", "b": "rbx", "c": "rcx", "d": "rdx"}
    if re.match(r"^[re]?[abcd]x$|^[abcd][lh]$", register):
        return parts[register.strip("re")[0]]
    found = re.match(r"^[re]?(si|di|bp|sp)l?$", register)
    return "r" + found.group(1) if found else register


def arrivals(instructions: list, at: list, words: dict) -> set:
    """The places inside a function that a jump of it can arrive at: the
    ones its jumps name, and for a jump through a table every word of the
    image from the table's start on that is a place of the function (which
    can only be too many)."""
    if not at:
        return set()
    first, last = at[0], at[-1]
    found = set()
    for text in instructions:
        named = re.match(r"^j\w+\s+([0-9a-f]+) <", text)
        if named:
            found.add(int(named.group(1), 16))
            continue
        table = re.match(r"^jmp\s+\*(-?)0x([0-9a-f]+)\(,%\w+,8\)$", text)
        if table:
            entry = int(table.group(2), 16)
            entry = (1 << 64) - entry if table.group(1) else entry
            while first <= words.get(entry, 0) <= last:
                found.add(words[entry])
                entry += 8
    return found


def calls_of(functions: dict, starts: dict, words: dict, places: dict):
    """Whom each function calls or jumps to, and how often through a pointer
    that is no constant of the image.

    A constant of the image is a read-only word of it that is a function's
    address, called where it is, or loaded into a register and called from
    there in the same run of instructions: nothing writes the register in
    between and no jump of the function arrives in between, so there is no
    other way to the call than past the load."""
    direct = {name: set() for name in functions}
    pointers = {name: 0 for name in functions}
    for name, instructions in functions.items():
        # Registers that hold a constant of the image: loaded from a word
        # of it that is a function's address, and not written since, going
        # down the function as it is laid out.
        held = {}
        arrive = arrivals(instructions, places[name], words)
        for text, place in zip(instructions, places[name]):
            if place in arrive:
                held.clear()
            loaded = re.match(r"^mov\s+-?0x[0-9a-f]+\(%rip\),%(r\w+)\s+# ([0-9a-f]+) <", text)
            if loaded:
                target = starts.get(words.get(int(loaded.group(2), 16)))
                held.pop(whole(loaded.group(1)), None)
                if target is not None:
                    held[whole(loaded.group(1))] = target
                continue
            through = re.match(r"^call\s+\*%(r\w+)$", text)
            if through and whole(through.group(1)) in held:
                direct[name].add(held[whole(through.group(1))])
                for lost in LOST_IN_A_CALL:
                    held.pop(lost, None)
                continue
            written = re.search(r"%(\w+)$", text.split("#")[0].strip())
            if written and not re.match(r"^(cmp|test|push)", text):
                held.pop(whole(written.group(1)), None)
            if re.match(r"^call\b", text):
                for lost in LOST_IN_A_CALL:
                    held.pop(lost, None)
            found = re.match(r"^(call|jmp)\s+([0-9a-f]+) <", text)
            if found:
                target = starts.get(int(found.group(2), 16))
                if target is None:
                    inside = re.search(r"<([^>+]+)\+0x[0-9a-f]+>$", text)
                    if name in OWN_CALLS and inside and inside.group(1) == name:
                        continue
                    if found.group(1) == "call":
                        raise Unknown(f"{name} calls into the middle of a function: {text}")
                    continue
                if target != name or found.group(1) == "call":
                    direct[name].add(target)
                continue
            if not re.match(r"^(call|jmp)\s+\*", text):
                if re.match(r"^(call|jmp)\b", text):
                    raise Unknown(f"{name}: {text}")
                continue
            # A table of places inside the function itself.
            if re.match(r"^jmp\s+\*-?(0x[0-9a-f]+)?\(,%\w+,8\)$", text):
                continue
            found = re.match(r"^call\s+\*0x[0-9a-f]+\(%rip\)\s+# ([0-9a-f]+) <", text)
            target = starts.get(words.get(int(found.group(1), 16))) if found else None
            if target is not None:
                direct[name].add(target)
            else:
                pointers[name] += 1
    return direct, pointers


def depths(functions, frames, direct, pointers, kept):
    """The deepest each function can go, with calls through pointers nesting
    up to INDIRECT_LEVELS; fails on a function that can reach itself."""
    often = {}
    for name in functions:
        for pattern, most in RECURSION.items():
            if re.search(pattern, name):
                often[name] = most
    # Each circle becomes its first member: that one takes what all take,
    # calls whom any of them calls outside the circle, and stands for the
    # others wherever they are called.
    stands = {}
    for patterns, rounds in CYCLES:
        members = [name for name in functions if any(re.search(p, name) for p in patterns)]
        if not members:
            continue
        # One of them may have been built into another; two that are the
        # same function built twice are not known.
        if len(members) > len(patterns):
            raise Unknown(f"a circle of {len(patterns)} functions has {len(members)} in the image: {patterns[0]}")
        first = members[0]
        frames = dict(frames)
        frames[first] = sum(frames[m] + 8 for m in members) - 8
        often[first] = rounds
        pointers = dict(pointers)
        pointers[first] = sum(pointers[m] for m in members)
        for m in members:
            stands[m] = first
    if stands:
        joined = {}
        for name, callees in direct.items():
            to = joined.setdefault(stands.get(name, name), set())
            for callee in callees:
                callee = stands.get(callee, callee)
                if callee != stands.get(name, name) or name not in stands:
                    to.add(callee)
        direct = joined
        functions = [name for name in functions if stands.get(name, name) == name]
    state = {}
    order = []
    for root in functions:
        if root in state:
            continue
        stack = [(root, iter(sorted(direct[root])))]
        state[root] = 1
        while stack:
            name, rest = stack[-1]
            for callee in rest:
                if callee == name and name in often:
                    continue
                if state.get(callee) == 1:
                    raise Unknown(f"{name[:120]} can reach itself through {callee[:120]}")
                if callee not in state:
                    state[callee] = 1
                    stack.append((callee, iter(sorted(direct[callee]))))
                    break
            else:
                state[name] = 2
                order.append(name)
                stack.pop()
    levels = []
    through = 0
    for _ in range(INDIRECT_LEVELS + 1):
        deep = {}
        for name in order:
            below = max((deep[c] for c in direct[name] if c != name), default=0)
            if pointers[name]:
                below = max(below, through)
            deep[name] = (frames[name] + 8) * often.get(name, 1) + below
        for member, first in stands.items():
            deep[member] = deep[first]
        levels.append(deep)
        through = max((deep[name] for name in kept if name in deep), default=0)
    return levels[-1], levels[0]


def main() -> int:
    planted = None
    if len(sys.argv) == 4 and sys.argv[2] == "--planted" and sys.argv[3] in PLANTED:
        planted = sys.argv[3]
    elif len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    limit = 4096
    text = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", "-C", sys.argv[1]],
        capture_output=True, text=True, check=True,
    ).stdout
    if planted is not None:
        text += PLANTED[planted]
    try:
        functions, starts, places = parse(text)
        # A disassembly that could not be read must not pass as "no large frame".
        if len(functions) < 50:
            raise Unknown(f"only {len(functions)} functions read")
        frames = {name: frame_of(name, instructions) for name, instructions in functions.items()}
        words = constants(sys.argv[1])
        if planted == "gap":
            # A constant loaded into a register and called from it, with a
            # jump of the function arriving between the two, on the way
            # from an entry.
            word = min(at for at, value in words.items() if value in starts)
            functions["planted_gap"] = [
                "je     ffffffff8ff00009 <planted_gap+0x9>",
                f"mov    0x0(%rip),%r15        # {word:x} <planted>",
                "call   *%r15",
                "ret",
            ]
            places["planted_gap"] = [0xffffffff8ff00000 + n for n in (0, 2, 9, 12)]
            starts[0xffffffff8ff00000] = "planted_gap"
            frames["planted_gap"] = 0
        direct, pointers = calls_of(functions, starts, words, places)
        if planted == "gap":
            if pointers["planted_gap"] != 1:
                raise Unknown("the planted jump into a gap was not seen")
            pointers["planted_gap"] = 0
            functions["planted_gap"][0] = "nop"
            again, _ = calls_of(
                {"planted_gap": functions["planted_gap"]}, starts, words, places
            )
            if not again["planted_gap"]:
                raise Unknown("the planted constant in a register was not followed")
            pointers["planted_gap"] = 1
            for name in functions:
                if re.search(PROGRAM, name):
                    direct[name].add("planted_gap")
        kept = {starts[word] for word in words.values() if word in starts}
        for instructions in functions.values():
            for line in instructions:
                found = re.match(r"^lea\s+-?0x[0-9a-f]+\(%rip\),%\w+\s+# ([0-9a-f]+) <", line)
                if found and int(found.group(1), 16) in starts:
                    kept.add(starts[int(found.group(1), 16)])
        kept = {name for name in kept if not re.search(ENTRY_CODE, name)}
        for name in functions:
            if re.search(ENTRY_CODE, name):
                frames[name] = 0
        if planted == "pointer":
            # A call through a pointer where the kernel answers a program.
            for name in functions:
                if re.search(PROGRAM, name):
                    pointers[name] += 1
        deep, plain = depths(functions, frames, direct, pointers, kept)
        # The same without what an entry on one of a core's own stacks
        # never reaches.
        without = {}
        for _, _, _, _, never in ROOTS:
            if never is not None and never not in without:
                cut = {
                    name: {c for c in callees if not re.search(never, c)}
                    for name, callees in direct.items()
                }
                without[never] = depths(functions, frames, cut, pointers, kept)
        # Nothing an entry reaches calls through a pointer that is no
        # constant of the image: there the depth would be a guess.
        trap = [name for name in functions if re.search(TRAP, name)]
        seen, todo = set(trap), list(trap)
        while todo:
            for callee in direct[todo.pop()]:
                if callee not in seen:
                    seen.add(callee)
                    todo.append(callee)
        guessed = sorted(name for name in seen if pointers[name])
        if guessed:
            raise Unknown(
                f"{len(guessed)} functions an entry reaches call through a pointer: "
                + "; ".join(name[:100] for name in guessed[:6])
            )
    except Unknown as unknown:
        print(f"columen-frames: {unknown}", file=sys.stderr)
        return 1
    bad = []
    largest = (0, "")
    boot = 0
    for function, taken in frames.items():
        own = [most for pattern, most in BOOT_ONLY.items() if re.search(pattern, function)]
        if own:
            boot += taken
            if taken > own[0]:
                bad.append((taken, function, own[0]))
            continue
        if taken >= limit:
            bad.append((taken, function, limit))
        largest = max(largest, (taken, function))
    for taken, function, most in sorted(bad, reverse=True):
        print(f"columen-frames: {taken} bytes of stack (limit {most}) in {function[:200]}", file=sys.stderr)
    if bad:
        return 1
    stack = loader_stack()
    if boot == 0 or boot > stack // 2:
        print(f"columen-frames: the boot's own frames take {boot} bytes of the loader's stack of {stack}", file=sys.stderr)
        return 1
    print(f"largest frame {largest[0]} bytes of {limit} allowed, {len(functions)} functions: {largest[1][:120]}")
    print(f"the boot's own frames take {boot} bytes of the loader's stack of {stack}")
    through = sum(1 for n in pointers.values() if n)
    print(f"{sum(pointers.values())} calls through pointers in {through} functions, {len(kept)} functions they can lead to")
    failed = False
    needs = {}
    for pattern, what, most, pushed, never in ROOTS:
        names = [name for name in functions if re.search(pattern, name)]
        if len(names) != 1:
            print(f"columen-frames: {len(names)} functions are the entry {pattern}", file=sys.stderr)
            return 1
        if never is not None and sum(1 for name in functions if re.search(never, name)) != 1:
            print(f"columen-frames: no one function is {never}", file=sys.stderr)
            return 1
        most = stack if most is None else most
        need = (deep if never is None else without[never][0])[names[0]] + pushed
        needs[(pattern, never)] = need
        print(f"{names[0]}: at most {need} bytes of {most} on {what}")
        if need > most // 2:
            print(f"columen-frames: {names[0]} can take {need} bytes of {what}, more than half of its {most}", file=sys.stderr)
            failed = True
        # Said long before the build is refused: what is added to the
        # deepest path from here on should be looked at first.
        elif need > most // 16 * 7:
            print(f"columen-frames: WARNING {names[0]} can take {need} bytes of {what}: {most // 2 - need} bytes are left before the build is refused", file=sys.stderr)
        # Asked for by COLUMEN_FRAMES_PATH=1: the deepest path from each
        # entry, one function a line with its own frame, for whoever
        # must take some of it away.
        if os.environ.get("COLUMEN_FRAMES_PATH"):
            depth = deep if never is None else without[never][0]
            name, went = names[0], set()
            while name is not None:
                went.add(name)
                print(f"    {frames[name]:6} {depth.get(name, 0):6} {name[:150]}")
                # A circle's members are counted together and more
                # than once (CYCLES): each is shown once, with what
                # the whole circle and all below it take.
                below = [
                    c for c in direct[name]
                    if c not in went and not (never is not None and re.search(never, c))
                ]
                name = max(below, key=lambda c: depth.get(c, 0), default=None)
    # A fault of the kernel's own while it answers a program is taken on
    # the same stack, below what the kernel has used of it by then. So is
    # the one interrupt the kernel lets in: where a core waits
    # (`columen_idle`, which returns to `columen_idled`), which for the
    # core that ran the first program is inside its last entry from it.
    both = needs[(TRAP, None)] + needs[(TRAP, PROGRAM)]
    print(f"columen_trap: at most {both} bytes of 16384 with a fault of the kernel's own inside an entry from a program")
    if both > 16384:
        print("columen-frames: a fault inside an entry from a program can run over the call stack", file=sys.stderr)
        failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
