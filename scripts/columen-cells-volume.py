#!/usr/bin/env python3
"""The volume of files of the cells' boot test (docs/spec/columen-store.md
section 9).

Usage: columen-cells-volume.py make TOOL FILE
       columen-cells-volume.py look TOOL FILE [FSCK]

It is made by Atrium's own C code (TOOL is what
columen/cells/tessera/volume/build.sh builds), and is what
`columen_supervisor::trial::volume` says. Then one byte of one file is
spoiled.

If there is a directory `programs` beside TOOL, its files are put into one of
that name at the top, under the names they have: programs, each by the SHA-256
that the boot image names (docs/spec/columen-store-programs.md section 4).

`look` reads it afterwards, with Atrium's own C code again: everything is as
it was made, but for one directory, and there is what
`columen_supervisor::trial::changes` says after so many rounds. The spoiled
byte is made good first, for FSCK is to find nothing.
"""
import hashlib
import os
import struct
import subprocess
import sys
import tempfile

MARK = 0x434F_4C55_4D45_4E21
CHANGED = 1_700_000_000_000_000_000
CHUNK = 4096
# Its name, how many bytes, which chunks are a hole, and how it is kept.
FILES = [
    ("small", 100, range(0), "inline 0 0"),
    ("list", 40_001, range(0), "list 16384 0"),
    ("tree", 130_000, range(5, 8), "tree 4096 4"),
    ("large", 270_000, range(0), "list 262144 0"),
    ("in/two/steps", 5_000, range(0), "list 4096 0"),
    ("hurt", 20_000, range(0), "list 4096 0"),
]
HURT = 8192


def content(number, size, hole):
    words = ((number << 32 | n) ^ MARK for n in range(size // 8 + 1))
    data = bytearray(b"".join(struct.pack("<Q", word) for word in words)[:size])
    for chunk in hole:
        data[chunk * CHUNK : (chunk + 1) * CHUNK] = bytes(CHUNK)
    return bytes(data)


class Plan:
    def __init__(self, where):
        self.where, self.inode, self.lines = where, 10, []

    def data(self, data):
        path = os.path.join(self.where, str(len(os.listdir(self.where))))
        with open(path, "wb") as to:
            to.write(data)
        return path

    def file(self, mode, how, data):
        self.inode += 1
        self.lines.append(f"file {self.inode} {mode:o} {CHANGED} {how} {self.data(data)}")
        return self.inode

    def link(self, to):
        self.inode += 1
        self.lines.append(f"link {self.inode} {CHANGED} {self.data(to.encode())}")
        return self.inode

    def directory(self, form, names, inode=None):
        if inode is None:
            self.inode += 1
            inode = self.inode
        self.lines.append(f"dir {inode} {CHANGED} {form} {len(names)}")
        self.lines += [f"{child} {name.encode().hex()}" for name, child in names.items()]
        return inode


def dumped(tool, image):
    """All files of a volume: their paths, kinds, times and bytes."""
    data = subprocess.run([tool, "dump", image], check=True, capture_output=True).stdout
    at, files = 0, {}
    while at < len(data):
        (length,) = struct.unpack_from("<I", data, at)
        path = data[at + 4 : at + 4 + length].decode()
        at += 4 + length
        mode, changed, size = struct.unpack_from("<IQQ", data, at)
        at += 20
        size = 0 if mode >> 12 == 4 else size
        files[path] = (mode, changed, data[at : at + size])
        at += size
    return files


def rounds_of(there):
    """After how many rounds a directory is as `changes` says it is: its names,
    each with a mode, a time and the bytes."""
    count = there.pop("count", (0, 0, b""))[2]
    rounds = len(count) // 8
    if count != b"".join(struct.pack("<Q", n + 1) for n in range(rounds)):
        sys.exit("the numbers of the rounds are wrong")
    # The next round may have been under way.
    later = rounds + 1
    unfinished = there.pop("new", None)
    if unfinished and unfinished[2] != content(later, later * 37_813 % 180_000, range(0)):
        sys.exit("the file without a name is wrong")
    for path in list(there):
        number = int(path[1:])
        mode, _, data = there.pop(path)
        if path[0] == "d" and number in (rounds, later) and mode >> 12 == 4:
            continue
        fits = [n for n in range(max(1, rounds - 4), later + 1) if n % 5 == number]
        if path[0] != "f" or data not in [content(n, n * 37_813 % 180_000, range(0)) for n in fits]:
            sys.exit(f"{path} is wrong after {rounds} rounds")
    return rounds


def look(tool, image, fsck):
    chunk = bytearray(content(len(FILES) - 1, FILES[-1][1], range(0))[HURT : HURT + CHUNK])
    good = bytes(chunk)
    chunk[1000] ^= 1
    with tempfile.TemporaryDirectory() as where:
        first, last = os.path.join(where, "first"), os.path.join(where, "last")
        make(tool, first, False)
        with open(image, "rb") as it:
            data = it.read()
        at = data.find(bytes(chunk))
        if at < 0:
            sys.exit("the spoiled chunk is gone")
        with open(last, "wb") as it:
            it.write(data[:at] + good + data[at + CHUNK :])
        before, after = dumped(tool, first), dumped(tool, last)
        if fsck:
            said = subprocess.run([fsck, last], capture_output=True, text=True)
            if said.returncode or "PROBLEM" in said.stdout:
                sys.exit(said.stdout[-2000:])
    top = "trial/changes/"
    there = {path[len(top) :]: is_ for path, is_ in after.items() if path.startswith(top)}
    rest = {path: is_ for path, is_ in after.items() if not path.startswith(top)}
    # What Atrium's kernel made there (columen-cells-atrium.py) is as it said.
    theirs = {path: rest.pop(path) for path in list(rest) if path.split("/")[0] == "kernel"}
    if theirs:
        rest[""] = (rest[""][0], before[""][1], b"")
        sums = theirs.pop("kernel/sums")[2].decode().splitlines()
        files = [f"{hashlib.sha256(is_[2]).hexdigest()} {path}" for path, is_ in theirs.items() if is_[0] >> 12 == 8]
        if sorted(sums) != sorted(files) or len(sums) < 6:
            sys.exit("what Atrium's kernel wrote is not there")
    if there:
        # That directory was changed too.
        rest["trial/changes"] = (rest["trial/changes"][0], CHANGED, b"")
    if rest != before:
        sys.exit("something else was changed")
    rounds = rounds_of(there)
    print(f"good after {rounds} rounds" + (" and with what Atrium's kernel wrote" if theirs else ""))


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "make":
        make(sys.argv[2], sys.argv[3], True)
    elif len(sys.argv) in (4, 5) and sys.argv[1] == "look":
        look(sys.argv[2], sys.argv[3], sys.argv[4] if len(sys.argv) == 5 else None)
    else:
        sys.exit(__doc__)


def make(tool, image, spoiled):
    with tempfile.TemporaryDirectory() as where:
        plan = Plan(where)
        own = {}
        for number, (name, size, hole, how) in enumerate(FILES):
            mode = 0o755 if number == 0 else 0o644
            own[name] = plan.file(mode, how, content(number, size, hole))
        own["empty"] = plan.file(0o644, "none 0 0", b"")
        own["link"] = plan.link("../secret")
        plan.lines.append("pack 3")
        steps = plan.directory("two", {"steps": own.pop("in/two/steps")})
        own["in"] = plan.directory("two", {"two": steps})
        own["many"] = plan.directory("tree", {str(n): own["small"] for n in range(100)})
        secret = plan.file(0o644, "inline 0 0", b"nobody is to read this")
        # Where the boot changes files.
        changes = plan.directory("flat", {})
        trial = {"own": plan.directory("flat", own), "other": secret, "changes": changes}
        # What an image names and does not have.
        beside = os.path.join(os.path.dirname(os.path.abspath(tool)), "programs")
        programs = {}
        for name in sorted(os.listdir(beside)) if os.path.isdir(beside) else []:
            with open(os.path.join(beside, name), "rb") as it:
                programs[name] = plan.file(0o755, "list 16384 0", it.read())
        programs = plan.directory("flat", programs)
        top = {"trial": plan.directory("flat", trial), "secret": secret, "programs": programs}
        plan.directory("flat", top, 2)
        plan.lines.append("index good")
        text = "\n".join(plan.lines) + "\n"
        subprocess.run([tool, "make", image, "48", "blake3"], input=text.encode(), check=True)
    if not spoiled:
        return
    number = len(FILES) - 1
    chunk = content(number, FILES[number][1], range(0))[HURT : HURT + CHUNK]
    with open(image, "r+b") as it:
        data = it.read()
        at = data.find(chunk)
        if at < 0 or data.find(chunk, at + 1) >= 0:
            sys.exit("the chunk to spoil is not there once")
        it.seek(at + 1000)
        it.write(bytes([data[at + 1000] ^ 1]))


if __name__ == "__main__":
    main()
