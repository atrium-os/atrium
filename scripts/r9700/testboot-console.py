#!/usr/bin/env python3
"""Run commands on the Vaahana test-boot guest's serial console (root, no password).

    python3 -I scripts/r9700/testboot-console.py 'cmd1' 'cmd2' ...

Restarts the test-boot VM from ~/r9700-testboot (made by build-on-box.sh
testboot) under Vaahana, waits for login, logs in as root and prints each
command's output. For when ssh into the guest fails.
"""
import os
from pathlib import Path
import subprocess
import sys
import threading
import time

ATRIUM_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ATRIUM_ROOT / "scripts/lib"))
from vaahana_env import resolve_vaahana_bin, resolve_vaahana_uefi

T = os.path.expanduser("~/r9700-testboot")
VAAHANA_PATH = resolve_vaahana_bin(ATRIUM_ROOT)
VAAHANA = str(VAAHANA_PATH)
UEFI = str(
    resolve_vaahana_uefi(
        "vaahana-uefi-x86.fd",
        atrium_root=ATRIUM_ROOT,
        env_vars=("VAAHANA_UEFI_X86", "VAAHANA_UEFI"),
        vaahana_bin=VAAHANA_PATH,
    )
)

pid_file = os.path.join(T, "vaahana.pid")
if os.path.exists(pid_file):
    try:
        subprocess.run(["kill", open(pid_file).read().strip()], check=False)
        time.sleep(2)
    except OSError:
        pass
subprocess.run(["pkill", "-f", f"{T}/disk.img"], check=False)
time.sleep(1)

proc = subprocess.Popen(
    [
        VAAHANA, "x86-sys", "--firmware", UEFI, "--pci", "--smp", "4", "--mem", "4G",
        "--nvme", f"{T}/disk.img", "--net", "--hostfwd", "2224:22",
    ],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
)
with open(pid_file, "w") as pf:
    pf.write(f"{proc.pid}\n")

buf = bytearray()
cond = threading.Condition()
eof = False

def reader_loop():
    global eof
    with open(f"{T}/serial-console.log", "wb") as logf:
        while True:
            chunk = os.read(proc.stdout.fileno(), 65536)
            if not chunk:
                with cond:
                    eof = True
                    cond.notify_all()
                return
            logf.write(chunk)
            logf.flush()
            with cond:
                buf.extend(chunk)
                cond.notify_all()

threading.Thread(target=reader_loop, daemon=True).start()

def read_for(sec):
    end = time.monotonic() + sec
    start = len(buf)
    time.sleep(sec)
    with cond:
        return bytes(buf[start:]).decode(errors="replace")

deadline = time.monotonic() + 600
pos = 0
while time.monotonic() < deadline:
    with cond:
        text = bytes(buf[pos:]).decode(errors="replace")
        if "login:" in text:
            break
        if eof:
            print(bytes(buf[-3000:]).decode(errors="replace"))
            sys.exit("vaahana exited before login:")
        cond.wait(timeout=2.0)
else:
    print(bytes(buf[-3000:]).decode(errors="replace"))
    sys.exit("no login prompt in 10 min")

proc.stdin.write(b"root\r")
proc.stdin.flush()
read_for(4)
proc.stdin.write(b"stty cols 200; export TERM=dumb PS1='# '\r")
proc.stdin.flush()
read_for(2)

for c in sys.argv[1:]:
    start_len = len(buf)
    proc.stdin.write(c.encode() + b"; echo __END__\r")
    proc.stdin.flush()
    end = time.monotonic() + 120
    out = ""
    while time.monotonic() < end:
        with cond:
            out = bytes(buf[start_len:]).decode(errors="replace")
        if out.count("__END__") >= 2:
            break
        time.sleep(1)
    print(f"### {c}\n{out}")
