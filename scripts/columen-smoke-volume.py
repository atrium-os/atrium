#!/usr/bin/env python3
"""An empty volume the firmware can write to, for a boot test.

    columen-smoke-volume.py OUT

FAT16, 2.1 MiB, no partition table. The firmware of the test machine
keeps its variables in a file on the first such volume, and writes it
while it is told to stop: a loader that has taken the disk's right to
start transfers by then waits for ever.
"""

import struct
import sys

SECTOR, FAT_SECTORS, ROOT_ENTRIES, CLUSTERS = 512, 17, 512, 4200


def volume():
    """The volume's bytes: a boot sector, two tables, an empty root."""
    root = ROOT_ENTRIES * 32 // SECTOR
    sectors = 1 + 2 * FAT_SECTORS + root + CLUSTERS
    out = bytearray(sectors * SECTOR)
    struct.pack_into(
        "<3s8sHBHBHHBHHHII", out, 0, b"\xeb\x3c\x90", b"COLUMEN ", SECTOR, 1, 1, 2,
        ROOT_ENTRIES, sectors, 0xF8, FAT_SECTORS, 63, 255, 0, 0)
    struct.pack_into(
        "<BBBI11s8s", out, 36, 0x80, 0, 0x29, 1, b"COLUMEN    ", b"FAT16   ")
    out[510:512] = b"\x55\xaa"
    for table in (1, 1 + FAT_SECTORS):
        out[table * SECTOR:table * SECTOR + 4] = b"\xf8\xff\xff\xff"
    return bytes(out)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    with open(sys.argv[1], "wb") as out:
        out.write(volume())
