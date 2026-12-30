#!/usr/bin/env python3
"""Atrium's own kernel mounts and changes a volume that the cells of the boot
test wrote (docs/spec/columen-store-writing.md section 8).

Usage: columen-cells-atrium.py VOLUME GUEST MODULE [SECONDS]

VOLUME is the volume of files as a boot left it; it is changed. GUEST is a raw
disk with FreeBSD for amd64 whose root logs in on the serial port without a
password (the BASIC-CLOUDINIT snapshot does), of which a copy is booted, and
MODULE the tessera_fs.ko for its kernel. VAAHANA_BIN and VAAHANA_UEFI_X86 say
which emulator, COLUMEN_ACCEL how it runs.

The guest reads every file, makes, changes, moves and removes some in a
directory of its own, mounts the volume once more, and leaves the sums of what
is in there; `columen-cells-volume.py look` holds the files against them, now
and when the cells have written to the volume again.
"""
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

SCRIPT = r"""
kldload /tmp/k/tessera_fs.ko || exit 3
mkdir -p /mnt/t
mount -t tessera /dev/vtbd1 /mnt/t || exit 4
cd /mnt/t || exit 5
rm -rf kernel
# One file has a byte that was spoiled on purpose.
bad=$(find . -type f | sort | xargs sha256 -r 2>&1 >/dev/null | grep -v '^tessera_fs' | grep -c 'error')
[ "$bad" = 1 ] || exit 6
mkdir -p kernel/deep || exit 7
dd if=/dev/random of=kernel/big bs=1m count=3 2>/dev/null || exit 8
dd if=/dev/random of=kernel/small bs=100 count=1 2>/dev/null || exit 9
cp trial/changes/f* kernel/ || exit 10
set -- kernel/f*
[ $# = 5 ] || exit 11
mv "$1" kernel/deep/moved && rm "$2" && echo appended >> "$3" || exit 12
printf inthemiddle | dd of="$4" bs=1 seek=9000 conv=notrunc 2>/dev/null || exit 13
echo gone > trial/changes/note && rm trial/changes/note || exit 14
find kernel -type f | sort | xargs sha256 -r > /tmp/k/sums || exit 15
cp /tmp/k/sums kernel/sums || exit 16
cd / && umount /mnt/t && mount -t tessera /dev/vtbd1 /mnt/t && cd /mnt/t || exit 17
cut -d' ' -f2 /tmp/k/sums | xargs sha256 -r | cmp - /tmp/k/sums || exit 18
cd / && umount /mnt/t || exit 19
"""


def main():
    if len(sys.argv) not in (4, 5):
        sys.exit(__doc__)
    volume, guest, module = sys.argv[1:4]
    end = time.time() + int(sys.argv[4] if len(sys.argv) == 5 else 180)
    with tempfile.TemporaryDirectory() as where:
        disk, tools = os.path.join(where, "guest"), os.path.join(where, "tools")
        subprocess.run(["cp", "--sparse=always", guest, disk], check=True)
        script = os.path.join(where, "k.sh")
        with open(script, "w", encoding="ascii") as to:
            to.write(SCRIPT)
        with tarfile.open(tools, "w") as tar:
            tar.add(module, "tessera_fs.ko")
            tar.add(script, "k.sh")
        os.truncate(tools, (os.path.getsize(tools) + 0xFFFFF) & ~0xFFFFF)
        command = [
            os.environ["VAAHANA_BIN"], "x86-sys", "--accel", os.environ.get("COLUMEN_ACCEL", "soft"),
            "--firmware", os.environ["VAAHANA_UEFI_X86"], "--pci", "--smp", "2", "--mem", "2G",
            "--serial", "stdio", "--disk", disk, "--disk", volume, "--disk", tools,
        ]
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as machine:
            said = bytearray()

            def listens():
                while data := os.read(machine.stdout.fileno(), 65536):
                    said.extend(data)

            threading.Thread(target=listens, daemon=True).start()

            def waits(what, since):
                while time.time() < end and machine.poll() is None:
                    if found := re.compile(what).search(said, since):
                        return found
                    time.sleep(0.2)
                machine.kill()
                sys.exit(f"the guest never said {what}: {said[-1500:].decode(errors='replace')}")

            def types(line):
                # A few at a time: the port has no flow control.
                for at in range(0, len(line), 16):
                    machine.stdin.write(line[at : at + 16])
                    machine.stdin.flush()
                    time.sleep(0.03)

            since = waits(rb"login:", 0).end()
            types(b"root\r")
            since = waits(rb"root@[^\n]*[#%$] ", since).end()
            types(b"mkdir -p /tmp/k && tar xf /dev/vtbd2 -C /tmp/k && sh /tmp/k/k.sh; echo __$?__\r")
            code = int(waits(rb"\n__(\d+)__", since).group(1))
            types(b"sync; shutdown -p now\r")
            try:
                machine.wait(timeout=60)
            except subprocess.TimeoutExpired:
                machine.kill()
        if code:
            sys.exit(f"step {code} went wrong: {said[-3000:].decode(errors='replace')}")
    print("Atrium's kernel read the volume and changed it")


if __name__ == "__main__":
    main()
