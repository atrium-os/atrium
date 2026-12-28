#!/usr/bin/env python3
"""Decides what of a FreeBSD build goes into the installed Atrium.

  licences      no copyleft source is part of the build, except what a rule
                here names (docs/LICENSING-POLICY.md)
  drop-modules  removes the kernel modules NOT_SHIPPED names
  list          writes the archive list (mtree) from the install's METALOG

Called by scripts/freebsd-base.sh.
"""
import argparse
import fnmatch
import os
import re
import sys

# Source directories under sys/modules that are not shipped, and why. The
# modules they make are named in NOT_SHIPPED_KO.
NOT_SHIPPED = {
    "dtrace": "CDDL",
    "zfs": "CDDL",
    "opensolaris": "CDDL",
    "linux_ntsync": "a GPL-2.0 header",
    "usb/atp": "tables and structures copied from a GPL-2.0 Linux driver",
    "hid/bcm5974": "tables and structures copied from a GPL-2.0 Linux driver",
    "sound/driver/emu10k1": "register list from a GPL header",
    "sound/driver/emu10kx": "register list from a GPL header",
    "sound/driver/driver": "loads every sound driver, those two too",
}
NOT_SHIPPED_KO = [
    "zfs.ko", "opensolaris.ko", "linux_ntsync.ko", "dtrace.ko", "dtraceall.ko",
    "dtrace_test.ko", "dtaudit.ko", "dtmalloc.ko", "dtnfscl.ko", "fasttrap.ko", "fbt.ko",
    "kinst.ko", "profile.ko", "prototype.ko", "sdt.ko", "systrace*.ko",
    "atp.ko", "bcm5974.ko", "snd_emu10k1.ko", "snd_emu10kx.ko", "snd_driver.ko",
]

COPYLEFT = re.compile(
    rb"CDDL|Common Development and Distribution|GNU (?:Lesser |Library |Affero )?General Public"
    rb"|\b[AL]?GPL|Eclipse Public|Mozilla Public|Server Side Public|Business Source"
)
# A file that offers a permissive licence as one of its choices.
CHOICE = re.compile(
    rb"SPDX-License-Identifier:[^\n]*(?:\bOR\b[^\n]*(?:BSD|MIT|ISC|OpenIB)|(?:BSD|MIT|ISC|OpenIB)[^\n]*\bOR\b)"
    rb"|choice of one of (?:the )?two|dual[- ](?:BSD|licen)|alternatively,? (?:this|you|the|it|provided) "
    rb"|under the terms of either|you may select, at your option, one of"
    rb"|distributed either under the terms of the BSD-style license"
    rb"|As a special exception, you may create a larger work that contains part or all of the Bison parser"
    rb"|available under any one of two licenses.{0,400}Modified Berkeley"
    rb"|License 2: Modified BSD|You may use this code under the GNU public license if you so wish",
    re.I | re.S,
)
# Files that name a copyleft licence without being under one: each was read.
NAMES_ONLY = {
    "sys/dev/acpi_support/acpi_asus.c": "GPLV is a method name of the firmware",
    "sys/dev/bwn/if_bwn_phy_n.c": "the GPL part is another file, behind BWN_GPL_PHY, off",
    "sys/dev/gpio/gpiobus.c": "says it does not include a GPL header",
    "sys/dev/hid/appleir.c": "names the Linux driver, no code copied",
    "sys/dev/ntb/if_ntb/if_ntb.c": "BSD-2-Clause; Linux may take it under both",
    "sys/dev/ntb/ntb_hw/ntb_hw_intel.c": "BSD-2-Clause; Linux may take it under both",
    "sys/dev/ntb/ntb_transport.c": "BSD-2-Clause; Linux may take it under both",
    "contrib/bzip2/bzlib.c": "names a GPL memory test in an error message",
}
DROP = [
    "./usr/include*", "./usr/lib/*.a", "./usr/lib/clang*", "./usr/lib/debug*", "./usr/libdata/pkgconfig*",
    "./usr/lib/include*", "./usr/share/doc*", "./usr/share/examples*", "./usr/share/man*",
    "./usr/share/openssl*", "./usr/share/mk*", "./usr/src*", "./usr/obj*", "./usr/tests*",
    "./var/db/etcupdate*", "./METALOG*",
]


def die(msg):
    sys.exit(f"freebsd-base-pack: {msg}")


def sources(top, src, skip):
    """Every source file the build under `top` read, from its .depend files."""
    found = {}
    n = 0
    for d, dirs, files in os.walk(top):
        rel = os.path.relpath(d, top)
        dirs[:] = [x for x in dirs if not skip(os.path.normpath(os.path.join(rel, x)))]
        for f in files:
            if not f.startswith(".depend."):
                continue
            n += 1
            with open(os.path.join(d, f), errors="replace") as fh:
                for word in re.split(r"[\s\\]+", fh.read()):
                    word = word.rstrip(":")
                    if word.startswith(src + "/"):
                        found.setdefault(os.path.normpath(word), rel)
    if n == 0:
        die(f"no dependency files under {top}: nothing was checked")
    return found


def licences(a):
    src = os.path.realpath(a.src)
    if src != a.src:
        die(f"--src must be the real path, {src}")
    mods = f"modules{src}/sys/modules"

    def skip_world(rel):
        # The build's own tools do not ship; the kernel has its own directory.
        return rel in ("tmp", "sys") or rel.startswith("tmp/")

    def skip_kernel(rel):
        return any(rel == f"{mods}/{d}" for d in NOT_SHIPPED)

    bad, seen = [], 0
    for top, skip in ((a.world, skip_world), (a.kernel, skip_kernel)):
        for path, where in sorted(sources(top, src, skip).items()):
            seen += 1
            try:
                with open(path, "rb") as fh:
                    head = fh.read(6000)
            except OSError:
                continue
            m = COPYLEFT.search(head)
            flat = re.sub(rb"[\s*#]+", b" ", head)
            name = path[len(src) + 1:]
            if m and name not in NAMES_ONLY and not CHOICE.search(head) and not CHOICE.search(flat):
                bad.append(f"{m.group(0).decode()}: {name} (in {where})")
    if bad:
        die("copyleft code nobody has decided on:\n  " + "\n  ".join(bad))
    print(f"licences: {seen} source files read, none copyleft-only")


def drop_modules(a):
    gone = []
    for f in sorted(os.listdir(a.dir)):
        if any(fnmatch.fnmatch(f, p) for p in NOT_SHIPPED_KO):
            os.unlink(os.path.join(a.dir, f))
            gone.append(f)
    print(f"not shipped: {' '.join(gone)}")


def quote(path):
    """A path as mtree writes it: what is not plain ASCII, as \\ooo."""
    return "".join(c if "!" <= c <= "~" and c not in "\\#*?[" else
                   "".join(f"\\{b:03o}" for b in c.encode()) for c in path)


def unquote(path):
    return re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m.group(1), 8)]), path.encode()).decode()


def list_files(a):
    entries = {}
    with open(os.path.join(a.root, "METALOG")) as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            path, _, keys = line.partition(" ")
            path = "./" + os.path.normpath(unquote(path)) if path != "." else "."
            if path == "./.":
                path = "."
            # File flags (schg) would make the installed system unable to
            # replace its own files; tags are for packages.
            keep = [k for k in keys.split() if k.split("=")[0] in ("type", "uname", "gname", "mode", "link")]
            entries[path] = " ".join(keep)
    for d, dirs, files in os.walk(a.root):
        for f in files + [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            p = "./" + os.path.relpath(os.path.join(d, f), a.root)
            if p not in entries:
                mode = "0444" if p.endswith(".sig") else "0555" if p.endswith(".ko") else None
                if p in ("./boot/loader.conf", "./boot/kernel/linker.hints", "./etc/passwd", "./etc/pwd.db"):
                    mode = "0644"
                elif p == "./etc/spwd.db":
                    mode = "0600"
                if mode is None or os.path.islink(os.path.join(a.root, p)):
                    if not any(fnmatch.fnmatch(p, x) for x in DROP):
                        die(f"{p}: installed with no recorded owner or mode")
                    continue
                entries[p] = f"type=file uname=root gname=wheel mode={mode}"
    out, missing = [], []
    for p in sorted(entries):
        if any(fnmatch.fnmatch(p, x) for x in DROP):
            continue
        if not os.path.lexists(os.path.join(a.root, p)):
            if not any(fnmatch.fnmatch(os.path.basename(p), x) for x in NOT_SHIPPED_KO):
                missing.append(p)
            continue
        out.append(f"{quote(p)} {entries[p]}")
    if missing:
        die("recorded but not there: " + " ".join(missing[:5]))
    with open(a.out, "w") as fh:
        fh.write("#mtree 2.0\n" + "\n".join(out) + "\n")
    print(f"list: {len(out)} files and directories")


def main():
    p = argparse.ArgumentParser()
    s = p.add_subparsers(required=True)
    c = s.add_parser("licences")
    c.add_argument("--src", required=True)
    c.add_argument("--world", required=True)
    c.add_argument("--kernel", required=True)
    c.set_defaults(f=licences)
    c = s.add_parser("drop-modules")
    c.add_argument("dir")
    c.set_defaults(f=drop_modules)
    c = s.add_parser("list")
    c.add_argument("--root", required=True)
    c.add_argument("--out", required=True)
    c.set_defaults(f=list_files)
    a = p.parse_args()
    a.f(a)


main()
