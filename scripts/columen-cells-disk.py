#!/usr/bin/env python3
"""The disk of the cells' boot test (docs/spec/columen-disk.md section 7).

Usage: columen-cells-disk.py make FILE
       columen-cells-disk.py look FILE

`make` writes a disk whose every sector has its own words in it, as
`sector_word` in columen/cells/supervisor/src/trial.rs has them. `look`
says which sectors have been written, which is every bit the other way, and
which are neither as they were made nor that.
"""
import struct
import sys

SECTORS = 2048
WORDS = 64
MARK = 0x434F_4C55_4D45_4E21
ALL = (1 << 64) - 1


def sector(number, turned):
    words = ((number << 32 | n) ^ MARK ^ (ALL if turned else 0) for n in range(WORDS))
    return struct.pack(f"<{WORDS}Q", *words)


def ranges(numbers):
    """The numbers, those in a row as one."""
    out = []
    for n in numbers:
        if out and out[-1][1] == n - 1:
            out[-1][1] = n
        else:
            out.append([n, n])
    return ",".join(f"{a}" if a == b else f"{a}-{b}" for a, b in out) or "none"


def look(data):
    written, odd = [], []
    for n in range(SECTORS):
        is_now = data[n * 512 : (n + 1) * 512]
        if is_now == sector(n, True):
            written.append(n)
        elif is_now != sector(n, False):
            odd.append(n)
    more = len(data) - SECTORS * 512
    return f"written {ranges(written)}; neither {ranges(odd)}; {more} bytes more"


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in ("make", "look"):
        sys.exit(__doc__)
    if sys.argv[1] == "make":
        with open(sys.argv[2], "wb") as to:
            for n in range(SECTORS):
                to.write(sector(n, False))
    else:
        with open(sys.argv[2], "rb") as it:
            print(look(it.read()))


if __name__ == "__main__":
    main()
