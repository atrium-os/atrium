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
    rb"\bCDDL\b|Common Development and Distribution|GNU (?:Lesser |Library |Affero )?General Public"
    rb"|\b[AL]?GPL|Eclipse Public|Mozilla Public|Server Side Public|Business Source"
)
# A file that offers a permissive licence as one of its choices. The words of
# the offer alone say nothing ("either the LGPL or the GPL"), so a permissive
# licence, or its own conditions, must be named close by.
GRANT = (
    rb"(?:Redistribution and use in source and binary forms|Permission is hereby granted, free of charge"
    rb"|Permission to use, copy, and modify this software with or without fee is hereby granted)"
)
PERMISSIVE = rb"(?:\bBSD\b|\bMIT\b|\bISC\b|\bApache\b|\bOpenIB\b|\bzlib\b|\bLess License\b|" + GRANT + rb")"
OFFER = (
    rb"(?:choice of one of (?:the )?two|dual[- ](?:BSD|licen)|alternatively,? (?:this|you|the|it|provided) "
    rb"|under the terms of either|you may select, at your option, one of|available under any one of two licenses"
    rb"|distributed either under the terms of|if you so wish)"
)
CHOICE = re.compile(
    rb"SPDX-License-Identifier:[^\n]*(?:\bOR\b[^\n]*(?:BSD|MIT|ISC|OpenIB)|(?:BSD|MIT|ISC|OpenIB)[^\n]*\bOR\b)"
    rb"|dual[- ]BSD ?(?:and|or|/) ?GPL|License 2: Modified BSD"
    # The licence's own text may be long, so an offer may follow it from afar.
    rb"|" + OFFER + rb".{0,400}" + PERMISSIVE + rb"|" + PERMISSIVE + rb".{0,400}" + OFFER + rb"|" + GRANT + rb".*" + OFFER +
    rb"|As a special exception, you may create a larger work that contains part or all of the Bison parser",
    re.I | re.S,
)
# What a Linux-style driver tells the module loader; it says BSD too.
MODULE_DUAL = re.compile(rb'MODULE_LICENSE\("Dual BSD/GPL"\)')
# Files that name a copyleft licence without being under one: each was read.
# A name here exempts the whole file, whatever it comes to say later.
NAMES_ONLY = {
    "sys/dev/acpi_support/acpi_asus.c": "GPLV is a method name of the firmware",
    "sys/dev/bwn/if_bwn_phy_n.c": "the GPL part is another file, behind BWN_GPL_PHY, off",
    "sys/dev/gpio/gpiobus.c": "says it does not include a GPL header",
    "sys/dev/hid/appleir.c": "names the Linux driver, no code copied",
    "sys/dev/ntb/if_ntb/if_ntb.c": "BSD-2-Clause; Linux may take it under both",
    "sys/dev/ntb/ntb_hw/ntb_hw_intel.c": "BSD-2-Clause; Linux may take it under both",
    "sys/dev/ntb/ntb_transport.c": "BSD-2-Clause; Linux may take it under both",
    "contrib/bzip2/bzlib.c": "names a GPL memory test in an error message",
    "contrib/less/version.c": "GPL or the Less License (BSD-like); its history names the GPL again",
    "sbin/camcontrol/camcontrol.c": "wishes for a non-GPL getopt",
    "usr.sbin/ctladm/ctladm.c": "wishes for a non-GPL getopt",
    "sys/dev/bwn/if_bwn.c": "a message about BWN_GPL_PHY, off",
    "sys/net80211/ieee80211_crypto_ccmp.c": "a second part offers GPL-2.0 or BSD",
    "sys/net80211/ieee80211_crypto_tkip.c": "a second part offers GPL-2.0 or BSD",
    "sys/sys/ata.h": "GPL is the disk's general purpose log",
    "sys/sys/sdt.h": "says it does without CDDL code",
    "sys/sys/soundcard.h": "a field that can hold a licence name",
}
# The longest licence header in the tree is ACPICA's, 8.3 KB.
HEAD = 9000
DROP = [
    "./usr/include*", "./usr/lib/*.a", "./usr/lib/clang*", "./usr/lib/debug*", "./usr/libdata/pkgconfig*",
    "./usr/lib/include*", "./usr/share/doc*", "./usr/share/examples*", "./usr/share/man*",
    "./usr/share/openssl*", "./usr/share/mk*", "./usr/src*", "./usr/obj*", "./usr/tests*",
    "./var/db/etcupdate*", "./METALOG*",
    # Programs that run as another account and that Atrium has no use for.
    "./usr/bin/crontab", "./usr/sbin/authpf*", "./usr/libexec/ulog-helper", "./sbin/mksnap_ffs",
    "./usr/bin/btsockstat", "./usr/bin/chpass", "./usr/bin/chfn", "./usr/bin/chsh", "./usr/bin/ypch*",
    "./usr/bin/lock", "./usr/bin/quota", "./usr/bin/write", "./usr/libexec/ssh-keysign",
    # FreeBSD's logo is its trademark, not ours to start with. And while the kernel
    # shows a boot picture, the first key press puts the text console back on the
    # screen, over a desktop that draws without a graphics driver.
    "./boot/images/freebsd-*",
]
# Shipped, but as an ordinary program. shutdown(8) pipes its message to wall as
# root, and dies of the broken pipe before it stops the machine if wall is not there.
PLAIN = ["./usr/bin/wall"]
# The programs that may run as root or as another group for whoever starts them.
SETID = [
    # The console login, until Vestibulum is the only way in.
    "./usr/bin/login", "./usr/bin/passwd", "./usr/bin/su",
    "./sbin/ping", "./sbin/ping6", "./usr/sbin/traceroute", "./usr/sbin/traceroute6",
    "./sbin/poweroff", "./sbin/shutdown",  # for group operator, which is empty
]


def die(msg):
    sys.exit(f"freebsd-base-pack: {msg}")


GENERATED_FROM = re.compile(rb'^#\s*line \d+ "([^"\n]+\.[ly])"', re.M)


def sources(top, src, skip):
    """Every source file the build under `top` read, from its .depend files.
    A file the build wrote itself is read too, or the grammar it came from."""
    found = {}
    made = set()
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
                    full = os.path.normpath(os.path.join(d, word))
                    if word.startswith(src + "/"):
                        found.setdefault(full, rel)
                    elif word.endswith((".c", ".h", ".cc")) and full.startswith(top + "/") and full not in made:
                        made.add(full)
                        if os.path.isfile(full):
                            with open(full, "rb") as g:
                                inputs = set(GENERATED_FROM.findall(g.read()))
                            if not inputs:
                                found.setdefault(full, rel)
                            for i in inputs:
                                i = os.path.normpath(os.path.join(d, i.decode()))
                                if not os.path.isfile(i):
                                    die(f"{full} was made from {i}, which is not there")
                                found.setdefault(i, rel)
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
                    text = fh.read()
            except OSError:
                continue
            # A choice counts only at the top, where a file says what it is under.
            m, late = COPYLEFT.search(text[:HEAD]), COPYLEFT.search(MODULE_DUAL.sub(b"", text[HEAD:]))
            head = text[:HEAD]
            flat = re.sub(rb"[\s*#]+", b" ", head)
            name = path[len(src) + 1:] if path.startswith(src + "/") else path
            # The build's installed copy of a kernel header.
            name = name.replace(f"{top}/tmp/usr/include/sys/", "sys/sys/")
            if name in NAMES_ONLY:
                continue
            if m and not CHOICE.search(head) and not CHOICE.search(flat):
                bad.append(f"{m.group(0).decode()}: {name} (in {where})")
            elif late:
                bad.append(f"{late.group(0).decode()}: {name} (past its header, in {where})")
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
            if path in PLAIN:
                keep = [re.sub(r"^mode=0*[2-7]([0-7]{3})$", r"mode=0\1", k) for k in keep]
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
    setid = [p for p in sorted(entries) if "type=file" in entries[p] and p not in SETID
             and re.search(r"mode=0*[2-7][0-7]{3}\b", entries[p]) and not any(fnmatch.fnmatch(p, x) for x in DROP)]
    if setid:
        die("setuid or setgid, and nobody has decided on it: " + " ".join(setid))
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
