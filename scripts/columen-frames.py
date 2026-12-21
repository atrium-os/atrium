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
import re
import subprocess
import sys

# Functions that run only before the boot core leaves the loader's stack
# (64 KiB), and the most each may take.
BOOT_ONLY = {
    r"^_start$": 16384,
    r"^columen_kernel::boot::<": 8192,
    r"^<columen_hal::memory::Free>::(from_regions|mapped)::<": 8192,
}


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    limit = int(sys.argv[2]) if len(sys.argv) == 3 else 4096
    text = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", "-C", sys.argv[1]],
        capture_output=True, text=True, check=True,
    ).stdout
    frames = {}
    name = None
    for line in text.splitlines():
        found = re.match(r"^[0-9a-f]+ <(.*)>:$", line)
        if found:
            name = found.group(1)
            frames.setdefault(name, 0)
            continue
        found = re.search(r"\bsub\s+\$0x([0-9a-f]+),%rsp", line)
        if found and name is not None:
            frames[name] += int(found.group(1), 16)
    # A disassembly that could not be read must not pass as "no large frame".
    if len(frames) < 50 or "_start" not in frames or "columen_trap" not in frames:
        print(f"columen-frames: {len(frames)} functions read, or the entry is missing", file=sys.stderr)
        return 1
    bad = []
    largest = (0, "")
    for function, taken in frames.items():
        own = [most for pattern, most in BOOT_ONLY.items() if re.search(pattern, function)]
        if own:
            if taken > own[0]:
                bad.append((taken, function, own[0]))
            continue
        # A frame of a page or more is probed page by page, sometimes in
        # a loop that the sum counts once: a page is already too much.
        if taken >= limit:
            bad.append((taken, function, limit))
        largest = max(largest, (taken, function))
    for taken, function, most in sorted(bad, reverse=True):
        print(f"columen-frames: {taken} bytes of stack (limit {most}) in {function[:200]}", file=sys.stderr)
    if bad:
        return 1
    print(f"largest frame {largest[0]} bytes of {limit} allowed, {len(frames)} functions: {largest[1][:120]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
