#!/usr/bin/env python3
"""The stack frames of Columen's kernel image (hardware layer design §5b, H3-1).

Usage: python3 scripts/columen-frames.py KERNEL [LIMIT]

A core's stack for calls and traps is 16 KiB with an unmapped page below. This
reads the disassembly of the image and adds up, for each function, what it takes
from the stack pointer. A function that takes LIMIT bytes (4096) or more fails
the build, unless it is one of the few that only ever run while the kernel boots,
on the loader's stack, which is larger; those are named here, and each has a
limit of its own. Prints the largest frame outside that list.

It is a bound on each frame and not on the depth of calls: the test image prints
how deep the boot core's stack was actually used.
"""
import os
import re
import subprocess
import sys

# Functions that run only before the boot core leaves the loader's stack,
# and the most each may take. Together they may take half of that stack,
# whose size is read from the loader's source: the other half is for
# everything they call.
BOOT_ONLY = {
    r"^_start$": 16384,
    r"^columen_kernel::boot::<": 65536,
    r"^<columen_hal::memory::Free>::(from_regions|mapped)::<": 8192,
}
LOADER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "columen", "image", "boot-x86_64", "src", "main.rs")


def loader_stack() -> int:
    with open(LOADER, encoding="utf-8") as source:
        found = re.search(r"^const STACK_PAGES: u64 = (\d+);$", source.read(), re.M)
    return int(found.group(1)) * 4096 if found else 0


def frames_of(text: str) -> dict:
    """What each function takes from the stack pointer.

    A frame of more than a few pages is taken in a loop, a page at a time
    down to an address worked out first in r11: the size is the number
    taken from r11, and the loop's own page is not counted again.
    """
    frames = {}
    name = None
    loop = False
    for line in text.splitlines():
        found = re.match(r"^[0-9a-f]+ <(.*)>:$", line)
        if found:
            name = found.group(1)
            frames.setdefault(name, 0)
            loop = False
            continue
        if name is None:
            continue
        found = re.search(r"\bsub\s+\$0x([0-9a-f]+),%r11", line)
        if found:
            frames[name] += int(found.group(1), 16)
            loop = True
            continue
        if loop and re.search(r"\bcmp\s+%r11,%rsp", line):
            loop = False
            continue
        found = re.search(r"\bsub\s+\$0x([0-9a-f]+),%rsp", line)
        if found and not loop:
            frames[name] += int(found.group(1), 16)
        # Any other way of moving the stack pointer down is not known here.
        if re.search(r"\bsub\s+%\w+,%rsp", line):
            frames[name] += 1 << 40
    return frames


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    limit = int(sys.argv[2]) if len(sys.argv) == 3 else 4096
    text = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", "-C", sys.argv[1]],
        capture_output=True, text=True, check=True,
    ).stdout
    frames = frames_of(text)
    # A disassembly that could not be read must not pass as "no large frame".
    if len(frames) < 50 or "_start" not in frames or "columen_trap" not in frames:
        print(f"columen-frames: {len(frames)} functions read, or the entry is missing", file=sys.stderr)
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
    print(f"largest frame {largest[0]} bytes of {limit} allowed, {len(frames)} functions: {largest[1][:120]}")
    print(f"the boot's own frames take {boot} bytes of the loader's stack of {stack}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
