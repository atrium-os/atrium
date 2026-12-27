#!/usr/bin/env python3
"""The guest's software Vulkan, kept on the host so a guest run needs no network.

  python3 scripts/ludus-guest-pkgs.py fetch DIR   # needs the network, once
  python3 scripts/ludus-guest-pkgs.py check DIR   # before every boot

`fetch` reads FreeBSD's package index over TLS, takes vulkan-loader,
mesa-devel and pkg with everything they depend on, checks each file's
size and BLAKE2b sum against the index, and writes DIR/SHA256SUMS.
`check` passes only when DIR holds exactly the files SHA256SUMS names,
each with its sum, and the three packages asked for are among them.
FOR TEST GUESTS ONLY, AND UNSIGNED: the index's own signature is not
checked, so the trust is the TLS connection to pkg.freebsd.org and not
FreeBSD's signing key, which is pkg's own trust root. Owed before any
other use: check packagesite's signature against FreeBSD's published
fingerprints, or pin the index's hash in the tree for each ABI.
"""
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import urllib.parse
import urllib.request

REPO = "https://pkg.freebsd.org/FreeBSD:16:amd64/latest/"
WANTED = ("vulkan-loader", "mesa-devel", "pkg")
MAX_PACKAGES = 200
MAX_BYTES = 2 << 30
MAX_INDEX = 1 << 30
PART = 4 << 20
SUMS = "SHA256SUMS"
NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+,-]*$")
ZBASE32 = "ybndrfg8ejkmcpqxot1uwisza345h769"


def die(message):
    print(f"ludus-guest-pkgs: {message}", file=sys.stderr)
    sys.exit(1)


def get(url, limit):
    with urllib.request.urlopen(url, timeout=60) as reply:
        data = reply.read(limit + 1)
    if len(data) > limit:
        die(f"{url} is larger than {limit} bytes")
    return data


def get_in_parts(url, size):
    """A file of a known size, PART bytes a request: a proxy on the way
    may refuse a large reply whole."""
    parts = []
    for start in range(0, size, PART):
        end = min(start + PART, size) - 1
        ask = urllib.request.Request(url, headers={"Range": f"bytes={start}-{end}"})
        with urllib.request.urlopen(ask, timeout=60) as reply:
            if reply.status != 206:
                die(f"{url}: asked for bytes {start}-{end}, the server answered {reply.status}")
            part = reply.read(PART + 1)
        if len(part) != end - start + 1:
            die(f"{url}: bytes {start}-{end} came as {len(part)} bytes")
        parts.append(part)
    return b"".join(parts)


def unzstd(data):
    try:
        import zstandard
    except ImportError:
        zstandard = None
    if zstandard is not None:
        return zstandard.ZstdDecompressor().stream_reader(io.BytesIO(data)).read(MAX_INDEX)
    try:
        done = subprocess.run(["zstd", "-dc"], input=data, capture_output=True, check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        die(f"the index needs zstd (the zstd program or python's zstandard): {error}")
    return done.stdout


def pkg_sum(data):
    """pkg's checksum form 2: BLAKE2b in its little-endian z-base-32."""
    out, acc, bits = [], 0, 0
    for byte in hashlib.blake2b(data).digest():
        acc |= byte << bits
        bits += 8
        while bits >= 5:
            out.append(ZBASE32[acc & 31])
            acc >>= 5
            bits -= 5
    if bits:
        out.append(ZBASE32[acc & 31])
    return "2$" + "".join(out)


def fetch(where):
    os.makedirs(where, exist_ok=True)
    if os.path.exists(os.path.join(where, SUMS)):
        die(f"{where} already holds a finished set; fetch into another directory")
    # Files from a fetch that stopped are kept only where they are whole.
    old = {name for name in os.listdir(where) if name.endswith(".pkg")}
    index = None
    with tarfile.open(fileobj=io.BytesIO(unzstd(get(REPO + "packagesite.pkg", 64 << 20)))) as archive:
        for member in archive:
            if member.name == "packagesite.yaml" and member.isfile() and member.size <= MAX_INDEX:
                index = archive.extractfile(member).read()
    if index is None:
        die("the index holds no packagesite.yaml")
    packages = {}
    for line in index.splitlines():
        entry = json.loads(line)
        packages[entry["name"]] = entry
    chosen = {}
    waiting = list(WANTED)
    while waiting:
        name = waiting.pop()
        if name in chosen:
            continue
        if name not in packages:
            die(f"the index has no package {name}")
        chosen[name] = packages[name]
        if len(chosen) > MAX_PACKAGES:
            die(f"more than {MAX_PACKAGES} packages")
        waiting.extend(packages[name].get("deps", {}))
    total = sum(int(entry["pkgsize"]) for entry in chosen.values())
    if total > MAX_BYTES:
        die(f"{total} bytes of packages, more than {MAX_BYTES}")
    lines = []
    for name in sorted(chosen):
        entry = chosen[name]
        file = f"{name}-{entry['version']}.pkg"
        if not NAME.match(file):
            die(f"a package's name is not a plain file name: {file!r}")
        size = int(entry["pkgsize"])
        if not entry["sum"].startswith("2$"):
            die(f"{file}: the index gives a sum of a form this does not know")
        path = os.path.join(where, file)
        data = None
        if file in old:
            old.discard(file)
            if not os.path.islink(path) and os.path.getsize(path) == size:
                with open(path, "rb") as kept:
                    data = kept.read()
            if data is None or pkg_sum(data) != entry["sum"]:
                data = None
                os.remove(path)
        if data is None:
            data = get_in_parts(REPO + urllib.parse.quote(entry["repopath"]), size)
            if pkg_sum(data) != entry["sum"]:
                die(f"{file} does not have the index's sum")
            with open(path, "xb") as out:
                out.write(data)
        lines.append(f"{hashlib.sha256(data).hexdigest()}  {file}\n")
        print(f"  {file} {size}")
    for stale in old:
        os.remove(os.path.join(where, stale))
    with open(os.path.join(where, SUMS), "x") as out:
        out.writelines(lines)
    print(f"ludus-guest-pkgs: {len(lines)} packages, {total} bytes in {where}")


def check(where):
    try:
        with open(os.path.join(where, SUMS)) as sums:
            lines = sums.read(1 << 20).splitlines()
    except OSError as error:
        die(f"no package set at {where}: {error}")
    if not 0 < len(lines) <= MAX_PACKAGES:
        die(f"{SUMS} names {len(lines)} packages")
    named = {}
    for line in lines:
        digest, _, file = line.partition("  ")
        if not re.fullmatch(r"[0-9a-f]{64}", digest) or not NAME.match(file) or not file.endswith(".pkg"):
            die(f"{SUMS} has a line that is not a sum and a package: {line!r}")
        named[file] = digest
    here = {name for name in os.listdir(where) if name != SUMS}
    if here != set(named):
        die(f"{where} does not hold exactly what {SUMS} names: {sorted(here ^ set(named))[:5]}")
    for wanted in WANTED:
        if not any(re.fullmatch(re.escape(wanted) + r"-[0-9][^-]*\.pkg", file) for file in named):
            die(f"{SUMS} names no {wanted}")
    total = 0
    for file, digest in named.items():
        path = os.path.join(where, file)
        if os.path.islink(path) or not os.path.isfile(path):
            die(f"{file} is not a plain file")
        total += os.path.getsize(path)
        if total > MAX_BYTES:
            die(f"more than {MAX_BYTES} bytes of packages")
        sha = hashlib.sha256()
        with open(path, "rb") as data:
            for block in iter(lambda: data.read(1 << 20), b""):
                sha.update(block)
        if sha.hexdigest() != digest:
            die(f"{file} does not have its sum")
    print(f"ludus-guest-pkgs: {len(named)} packages, {total} bytes, every sum right")


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("fetch", "check"):
        die("usage: ludus-guest-pkgs.py fetch|check DIR")
    (fetch if sys.argv[1] == "fetch" else check)(sys.argv[2])
