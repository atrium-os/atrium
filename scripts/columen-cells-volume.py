#!/usr/bin/env python3
"""The volume of files of the cells' boot test (docs/spec/columen-store.md
section 9).

Usage: columen-cells-volume.py TOOL FILE

It is made by Atrium's own C code (TOOL is what
columen/cells/tessera/volume/build.sh builds), and is what
`columen_supervisor::trial::volume` says. Then one byte of one file is
spoiled.
"""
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


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    tool, image = sys.argv[1:]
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
        trial = {"own": plan.directory("flat", own), "other": secret}
        top = {"trial": plan.directory("flat", trial), "secret": secret}
        plan.directory("flat", top, 2)
        plan.lines.append("index good")
        text = "\n".join(plan.lines) + "\n"
        subprocess.run([tool, "make", image, "48", "blake3"], input=text.encode(), check=True)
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
