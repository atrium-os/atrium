#!/usr/bin/env python3
"""The disk with partitions of the cells' boot test
(docs/spec/columen-partitions.md section 7).

Usage: columen-cells-parts.py make FILE
       columen-cells-parts.py look FILE

`make` writes a disk with a table of the new kind (GPT) by the published
layout, in whose first copy two partitions overlap, and four partitions. Two lie side by
side. Some sectors of each, and some beside them, have their own words in them,
as `sector_word` in columen/cells/supervisor/src/trial.rs has them. The third
has a FAT32 volume and the fourth one of exFAT, each with a directory
`trial/changes` as `columen_supervisor::trial::changes` would have left it after
two rounds.

`look` says which sectors outside of the volumes have been written, which is
every bit the other way, and which are neither as they were made nor that; and
whether both volumes are good, after more than two rounds. How many it says on
the error output.

The firmware changes disks, and must not change this one. It puts a table right
whose sum is wrong, but looks at no overlap. And it keeps its variables in a
file on the first FAT volume that it can write, and writes that once more while
it is left: the loader has taken the disk away from it by then, and it waits for
ever. So the volume has a kind of medium that the firmware doesn't know, 0xF1,
and that nobody else here asks for.
"""
import importlib.util
import os
import struct
import sys
import uuid
import zlib

SECTOR = 512
SECTORS = 178176
# As `parted` in columen/cells/supervisor/src/trial.rs: first, count.
PARTS = [(2048, 69632), (71680, 16384)]
VOLUMES = [(90112, 69632), (159744, 16384)]
KINDS = [
    "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
    "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
    "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
    "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
]
ROWS = 128
ROW = 128
LONG = ROWS * ROW // SECTOR
MARK = 0x434F_4C55_4D45_4E21
ALL = (1 << 64) - 1
_spec = importlib.util.spec_from_file_location(
    "volume", os.path.join(os.path.dirname(os.path.abspath(__file__)), "columen-cells-volume.py")
)
FILES = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(FILES)


def begun():
    """What the directory has after two rounds."""
    size = lambda n: n * 37_813 % 180_000
    out = {f"f{n:08}": FILES.content(n, size(n), range(0)) for n in (1, 2)}
    out["count"] = struct.pack("<QQ", 1, 2)
    out[f"d{2:08}"] = None
    return out


# The 1st of January 2027, noon.
DATE, CLOCK = 47 << 9 | 1 << 5 | 1, 12 << 11


class Fat32:
    """A volume by the published layout, with a sector to a cluster."""

    EACH, RESERVED, TABLE = 1, 32, 536

    def __init__(self, count):
        self.count, self.next, self.table = count, 2, [0x0FFFFFF1, 0x0FFFFFFF]
        self.sectors = {}
        root = self.takes(1)
        changes, trial = self.takes(1), self.takes(1)
        names = [self.entry(b".          ", changes, 16), self.entry(b"..         ", trial, 16)]
        for n, (name, data) in enumerate(begun().items()):
            if data is None:
                first = self.takes(1)
                own = self.entry(b".          ", first, 16) + self.entry(b"..         ", changes, 16)
                self.puts([first], own)
            else:
                # Every other cluster, for one of them.
                step = 2 if n == 1 else 1
                first = self.file(data, step)
            names.append(self.named(name, b"N%d         " % n, first, data))
        self.puts([changes], b"".join(names))
        up = self.entry(b".          ", trial, 16) + self.entry(b"..         ", 0, 16)
        self.puts([trial], up + self.entry(b"CHANGES    ", changes, 16))
        self.puts([root], self.entry(b"COLUMEN    ", 0, 8) + self.entry(b"TRIAL      ", trial, 16))

    def takes(self, count, step=1):
        """Clusters for something: the first of a chain."""
        all_ = [self.next + n * step for n in range(count)]
        self.next = all_[-1] + 1
        self.table += [0] * (self.next - len(self.table))
        for at, after in zip(all_, all_[1:] + [0x0FFFFFFF]):
            self.table[at] = after
        return all_[0] if count == 1 else all_

    def file(self, data, step):
        size = self.EACH * SECTOR
        all_ = self.takes((len(data) + size - 1) // size, step)
        all_ = all_ if isinstance(all_, list) else [all_]
        self.puts(all_, data)
        return all_[0]

    def begins(self):
        return self.RESERVED + 2 * self.TABLE

    def puts(self, clusters, data):
        for n, cluster in enumerate(clusters):
            for m in range(self.EACH):
                part = data[(n * self.EACH + m) * SECTOR :][:SECTOR]
                at = self.begins() + (cluster - 2) * self.EACH + m
                self.sectors[at] = part.ljust(SECTOR, b"\0")

    def entry(self, short, first, says, size=0):
        times = struct.pack("<HHHHHHH", CLOCK, DATE, DATE, first >> 16, CLOCK, DATE, first & 0xFFFF)
        return short[:11] + bytes([says, 0, 0]) + times + struct.pack("<I", size)

    def named(self, name, short, first, data):
        short = short[:11]
        total = 0
        for byte in short:
            total = ((total & 1) << 7 | total >> 1) + byte & 0xFF
        units = name.encode("utf-16-le") + b"\0\0"
        units = units.ljust(26, b"\xff")
        assert len(units) == 26
        long = b"\x41" + units[:10] + bytes([15, 0, total]) + units[10:22] + b"\0\0" + units[22:]
        says, size = (16, 0) if data is None else (32, len(data))
        return long + self.entry(short, first, says, size)

    def all(self):
        out = dict(self.sectors)
        first = struct.pack(
            "<3s8sHBHBHHBHHHIIIHHIHH12xBBBI11s8s",
            b"\xeb\x58\x90", b"COLUMEN ", SECTOR, self.EACH, self.RESERVED, 2, 0, 0, 0xF1, 0, 63, 255,
            0, self.count, self.TABLE, 0, 0, 2, 1, 6, 0x80, 0, 0x29, 0x434F4C55, b"COLUMEN    ", b"FAT32   ",
        ).ljust(510, b"\0") + b"\x55\xaa"
        info = b"RRaA".ljust(484, b"\0") + b"rrAa" + b"\xff" * 8
        info = info.ljust(508, b"\0") + b"\0\0\x55\xaa"
        out.update({0: first, 1: info, 6: first, 7: info})
        table = struct.pack(f"<{len(self.table)}I", *self.table)
        for n in range(0, len(table), SECTOR):
            for copy in (0, 1):
                at = self.RESERVED + copy * self.TABLE + n // SECTOR
                out[at] = table[n : n + SECTOR].ljust(SECTOR, b"\0")
        return out

    @classmethod
    def read(cls, data):
        """What is in `trial/changes`, by the volume's bytes."""
        table_at, size = cls.RESERVED * SECTOR, cls.TABLE * SECTOR
        one, two = (struct.unpack_from(f"<{size // 4}I", data, table_at + n * size) for n in (0, 1))
        # While it is in use the second may be a little behind the first, in
        # what nothing has a name for yet, or not any more.
        assert one == two or not one[1] >> 27 & 1, "the two tables differ"
        out = cls.by(data, one)
        assert out == cls.by(data, two), "what the two tables say differs"
        return out

    @classmethod
    def by(cls, data, table):
        """The same by this one of its tables."""
        size = cls.TABLE * SECTOR
        begins, seen = cls.RESERVED + 2 * cls.TABLE, set()

        def content(cluster):
            out = b""
            while cluster & 0x0FFFFFF8 != 0x0FFFFFF8:
                assert 2 <= cluster < size // 4 and cluster not in seen, "a chain is wrong"
                seen.add(cluster)
                out += data[(begins + cluster - 2) * SECTOR :][:SECTOR]
                cluster = table[cluster] & 0x0FFFFFFF
            return out

        def names(directory):
            out, units = {}, b""
            for at in range(0, len(directory), 32):
                entry = directory[at : at + 32]
                if entry[0] == 0:
                    break
                if entry[0] == 0xE5 or entry[11] == 8:
                    units = b""
                    continue
                if entry[11] == 15:
                    units = entry[1:11] + entry[14:26] + entry[28:32] + units
                    continue
                name = units.decode("utf-16-le").split("\0")[0]
                if not name:
                    three = entry[8:11].decode().strip()
                    name = entry[:8].decode().strip() + ("." + three if three else "")
                units = b""
                first = entry[21] << 24 | entry[20] << 16 | entry[27] << 8 | entry[26]
                long, is_directory = struct.unpack("<I", entry[28:])[0], entry[11] & 16 != 0
                assert name not in out, "a name is there twice"
                out[name] = (first, None if is_directory else long)
            return out

        root = names(content(2))
        changes = names(content(names(content(root["TRIAL"][0]))["CHANGES"][0]))
        out = {}
        for name, (first, long) in changes.items():
            if name in (".", ".."):
                continue
            bytes_ = content(first) if first else b""
            assert long is None or (len(bytes_) + SECTOR - 1) // SECTOR >= (long + SECTOR - 1) // SECTOR
            out[name] = (0o40755 if long is None else 0o100644, 0, bytes_[: long or 0])
        return out


class ExFat:
    """A volume by the published layout, with eight sectors to a cluster."""

    EACH, TABLE, LONG, BEGINS = 8, 128, 16, 256
    CLUSTER = EACH * SECTOR

    def __init__(self, count):
        self.count, self.clusters = count, (count - self.BEGINS) // self.EACH
        self.table, self.sectors, self.next = {0: 0xFFFFFFF8, 1: 0xFFFFFFFF}, {}, 2
        letters = [n - 32 if 97 <= n <= 122 else n for n in range(128)] + [0xFFFF, 0xFF80]
        case = struct.pack(f"<{len(letters)}H", *letters)
        bits, case_at, root, trial, changes = (self.takes(1) for _ in range(5))
        for one in (bits, case_at, root, trial, changes):
            self.table[one] = 0xFFFFFFFF
        names = b""
        for n, (name, data) in enumerate(begun().items()):
            size = self.CLUSTER if data is None else len(data)
            first = self.takes((size + self.CLUSTER - 1) // self.CLUSTER)
            count_ = self.next - first
            # One of them with a chain, though it lies in one piece.
            if n == 1:
                self.table.update({first + m: first + m + 1 for m in range(count_)})
                self.table[self.next - 1] = 0xFFFFFFFF
            self.puts(first, data or bytes(self.CLUSTER))
            names += self.named(name, first, size, data is None, n != 1)
        self.puts(changes, names)
        self.puts(trial, self.named("changes", changes, self.CLUSTER, True, False))
        used = (1 << self.next - 2) - 1
        long = (self.clusters + 7) // 8
        self.puts(bits, used.to_bytes(long, "little"))
        self.puts(case_at, case)
        map_ = struct.pack("<BB18xIQ", 0x81, 0, bits, long)
        case = struct.pack("<B3xI12xIQ", 0x82, self.sum4(case), case_at, len(case))
        self.puts(root, map_ + case + self.named("trial", trial, self.CLUSTER, True, False))
        self.root = root

    @staticmethod
    def sum4(data, leaves=()):
        total = 0
        for at, byte in enumerate(data):
            if at not in leaves:
                total = ((total & 1) << 31 | total >> 1) + byte & 0xFFFFFFFF
        return total

    @staticmethod
    def sum2(data, leaves=()):
        total = 0
        for at, byte in enumerate(data):
            if at not in leaves:
                total = ((total & 1) << 15 | total >> 1) + byte & 0xFFFF
        return total

    def takes(self, count):
        self.next += count
        return self.next - count

    def puts(self, first, data):
        long = -(-len(data) // self.CLUSTER) * self.CLUSTER
        data = data.ljust(long, b"\0")
        for n in range(0, long, SECTOR):
            self.sectors[self.BEGINS + (first - 2) * self.EACH + n // SECTOR] = data[n : n + SECTOR]

    def named(self, name, first, size, is_directory, is_flat):
        units, time = name.encode("utf-16-le"), DATE << 16 | CLOCK
        file = struct.pack("<BBHHHIII5B7x", 0x85, 2, 0, 16 if is_directory else 32, 0, time, time, time, 0, 0, 128, 128, 128)
        hash_ = self.sum2(name.upper().encode("utf-16-le"))
        says = 3 if is_flat else 1
        stream = struct.pack("<BBBBHHQIIQ", 0xC0, says, 0, len(name), hash_, 0, size, 0, first, size)
        set_ = bytearray(file + stream + b"\xc1\0" + units.ljust(30, b"\0"))
        set_[2:4] = struct.pack("<H", self.sum2(set_, (2, 3)))
        return bytes(set_)

    def all(self):
        out = dict(self.sectors)
        first = struct.pack(
            "<3s8s53xQQIIIIIIHHBBBBB",
            b"\xeb\x76\x90", b"EXFAT   ", 0, self.count, self.TABLE, self.LONG, self.BEGINS, self.clusters,
            self.root, 0x434F4C55, 0x100, 0, 9, 3, 1, 0x80, 0xFF,
        ).ljust(510, b"\0") + b"\x55\xaa"
        beginning = [first] + [bytes(508) + b"\0\0\x55\xaa"] * 8 + [bytes(SECTOR)] * 2
        total = self.sum4(b"".join(beginning), (106, 107, 112))
        beginning.append(struct.pack("<I", total) * 128)
        for n, sector in enumerate(beginning):
            out[n] = out[n + 12] = sector
        table = [self.table.get(n, 0) for n in range(self.LONG * SECTOR // 4)]
        table = struct.pack(f"<{len(table)}I", *table)
        for n in range(self.LONG):
            out[self.TABLE + n] = table[n * SECTOR : (n + 1) * SECTOR]
        return out

    @classmethod
    def read(cls, data):
        """What is in `trial/changes`, by the volume's bytes."""
        table = struct.unpack_from(f"<{cls.LONG * SECTOR // 4}I", data, cls.TABLE * SECTOR)
        root, seen = struct.unpack_from("<I", data, 96)[0], set()
        cluster_at = lambda n: (cls.BEGINS + (n - 2) * cls.EACH) * SECTOR
        bits = data[cluster_at(2) :][: cls.CLUSTER]

        def content(cluster, size, is_flat):
            out = b""
            while (size is None or len(out) < size) and cluster < 0xFFFFFFF8:
                assert 2 <= cluster < len(table) and cluster not in seen, "a chain is wrong"
                assert bits[(cluster - 2) // 8] >> (cluster - 2) % 8 & 1, "a cluster is not marked"
                seen.add(cluster)
                out += data[cluster_at(cluster) :][: cls.CLUSTER]
                cluster = cluster + 1 if is_flat else table[cluster]
            assert size is None or len(out) >= size, "a chain is short"
            return out[:size]

        def names(directory):
            out, at = {}, 0
            while at < len(directory) and directory[at]:
                if directory[at] != 0x85:
                    at += 32
                    continue
                set_ = directory[at : at + 32 * (directory[at + 1] + 1)]
                assert struct.unpack("<H", set_[2:4])[0] == cls.sum2(set_, (2, 3)), "a sum is wrong"
                at += len(set_)
                flags, long = set_[33], set_[35]
                written, first, size = struct.unpack("<Q4xIQ", set_[40:64])
                units = b"".join(set_[n + 2 : n + 32] for n in range(64, len(set_), 32) if set_[n] == 0xC1)
                name = units[: long * 2].decode("utf-16-le")
                assert name not in out, "a name is there twice"
                out[name] = (set_[4] & 16 != 0, first, size, flags & 2 != 0, written)
            return out

        inside = lambda name, there: names(content(*there[name][1:4]))
        out = {}
        changes = inside("changes", inside("trial", names(content(root, None, False))))
        for name, (is_directory, first, size, is_flat, written) in changes.items():
            bytes_ = content(first, size, is_flat)
            bytes_ = bytes_[:written] + bytes(size - written)
            out[name] = (0o40755, 0, b"") if is_directory else (0o100644, 0, bytes_)
        return out


def words(number, turned=False):
    all_words = ((number << 32 | n) ^ MARK ^ (ALL if turned else 0) for n in range(64))
    return struct.pack("<64Q", *all_words)


def marked():
    """The sectors that have words."""
    out = set(range(2040, 2048)) | set(range(88064, 88072))
    for first, count in PARTS:
        last = first + count
        out |= set(range(first, first + 8)) | set(range(last - 8, last))
        out |= set(range(first + 195, first + 210))
    return out


def rows(more=()):
    """The table, perhaps with more partitions behind the right ones."""
    out = b""
    more = list(more)
    for n, ((first, count), kind) in enumerate(zip(PARTS + VOLUMES + more, KINDS + KINDS[1:]), 1):
        name = f"part {n}".encode("utf-16-le").ljust(72, b"\0")
        out += uuid.UUID(kind).bytes_le + bytes([n]) * 16
        out += struct.pack("<QQQ", first, first + count - 1, 0) + name
    return out.ljust(ROWS * ROW, b"\0")


def header(here, other, at, table):
    def with_sum(value):
        return struct.pack(
            "<8sIIIIQQQQ16sQIII",
            b"EFI PART", 0x10000, 92, value, 0, here, other,
            2 + LONG, SECTORS - 2 - LONG, b"disk of the test", at,
            ROWS, ROW, zlib.crc32(table),
        )

    return with_sum(zlib.crc32(with_sum(0)))


def sectors():
    """What is on it: the number of each sector that is not nought."""
    last = SECTORS - 1
    guard = struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff" * 3, 1, last)
    out = {0: guard.rjust(462, b"\0").ljust(510, b"\0") + b"\x55\xaa"}
    first, second = rows([(PARTS[0][0] + 8, 8)]), rows()
    out[1] = header(1, last, 2, first).ljust(SECTOR, b"\0")
    out[last] = header(last, 1, last - LONG, second).ljust(SECTOR, b"\0")
    for n in range(LONG):
        for at, table in ((2, first), (last - LONG, second)):
            out[at + n] = table[n * SECTOR : (n + 1) * SECTOR]
    out.update({n: words(n) for n in marked()})
    for (first, count), kind in zip(VOLUMES, (Fat32, ExFat)):
        out.update({first + n: what for n, what in kind(count).all().items()})
    return out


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
    made = sectors()
    nothing = bytes(SECTOR)
    marks = marked()
    written, odd = [], []
    volumes = [n for first, count in VOLUMES for n in range(first, first + count)]
    for n in sorted(set(range(SECTORS)) - set(volumes)):
        now = data[n * SECTOR : (n + 1) * SECTOR]
        if now == made.get(n, nothing):
            continue
        (written if n in marks and now == words(n, True) else odd).append(n)
    more = len(data) - SECTORS * SECTOR
    rounds = []
    for (first, count), kind in zip(VOLUMES, (Fat32, ExFat)):
        try:
            rounds.append(str(FILES.rounds_of(kind.read(data[first * SECTOR : (first + count) * SECTOR]))))
        except (AssertionError, SystemExit, KeyError, ValueError, struct.error) as wrong:
            rounds.append(f"none, {wrong!r},")
    said = f"written {ranges(written)}; neither {ranges(odd)}; {more} bytes more"
    print(f"good after {' and '.join(rounds)} rounds", file=sys.stderr)
    went_on = all(n.isdecimal() and int(n) > 2 for n in rounds)
    return f"{said}; volumes {'are good and went on' if went_on else 'are not'}"


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in ("make", "look"):
        sys.exit(__doc__)
    if sys.argv[1] == "make":
        with open(sys.argv[2], "wb") as to:
            to.truncate(SECTORS * SECTOR)
            for n, what in sectors().items():
                to.seek(n * SECTOR)
                to.write(what)
    else:
        with open(sys.argv[2], "rb") as it:
            print(look(it.read()))


if __name__ == "__main__":
    main()
