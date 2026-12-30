#!/usr/bin/env python3
"""mtree for makefs(8): a folder's tree with everything owned by root.

  makefs-root-spec.py DIR > spec      # then: makefs -t ffs -F spec image DIR

Whoever builds the image owns the staged files; in the image they are root's.
"""
import os
import stat
import sys


def name(s):
    # vis(3) octal for what the spec's words can't hold.
    return "".join(chr(b) if 0x21 <= b <= 0x7E and b not in b"\\#*?[" else f"\\{b:03o}" for b in os.fsencode(s))


def line(path, rel):
    st = os.lstat(path)
    mode = f"uid=0 gid=0 mode={stat.S_IMODE(st.st_mode):04o}"
    if stat.S_ISDIR(st.st_mode):
        return f"{rel} type=dir {mode}"
    if stat.S_ISLNK(st.st_mode):
        return f"{rel} type=link {mode} link={name(os.readlink(path))}"
    if stat.S_ISREG(st.st_mode):
        return f"{rel} type=file {mode}"
    sys.exit(f"makefs-root-spec: {path}: not a file, folder or link")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    top = sys.argv[1]
    print("#mtree 2.0")
    print(line(top, "."))
    for d, dirs, files in os.walk(top):
        dirs.sort()
        rel = "." if d == top else "./" + "/".join(name(p) for p in os.path.relpath(d, top).split(os.sep))
        for f in sorted(dirs + files):
            print(line(os.path.join(d, f), f"{rel}/{name(f)}"))


main()
