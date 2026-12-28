#!/usr/bin/env python3
"""Compare Columen's scheduling with Laminar's: boot the two in turn, let
each run the same loads, and have what they counted judged
(docs/spec/columen-scheduler.md section 17).

    sh scripts/columen-cells-measure.sh build-loads loads.efi
    (the Laminar program and the report: see section 18 of the note)
    python3 scripts/columen-cells-loads.py --image loads.efi --disk atrium.raw \\
        --program columen-loads-laminar --report columen-loads-report --out DIR

The guests are four processors each under Vaahana, every one held to a core
of the host's, one guest at a time, in the order A B, B A, A B. The Atrium
disk is copied and the copy removed; its kernel has to have Laminar, and root
logs in on its serial console without a password.

--accel soft with --try is for the software machine, which shows that all of
it goes through and nothing else.
"""
import argparse
import os
import pathlib
import re
import subprocess
import sys
import tarfile
import threading
import time

PROCESSORS = 4
# What is said last, on either side.
DONE = re.compile(rb"^(COLUMEN-TEST )?loads done\r?$", re.M)


def cores():
    """A thread of each core of the host's, but for the first core."""
    seen, found = set(), []
    for cpu in sorted(os.sched_getaffinity(0)):
        path = f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        try:
            siblings = pathlib.Path(path).read_text().strip()
        except OSError:
            siblings = str(cpu)
        if siblings not in seen:
            seen.add(siblings)
            found.append(cpu)
    return found[1:]


class Guest:
    """A guest, and what it says on its serial console."""

    def __init__(self, command, log, seconds):
        self.heard = bytearray()
        self.end = time.monotonic() + seconds
        self.log = open(log, "wb")
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
        )
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait()
        self.reader.join(5)
        self.log.close()

    def read(self):
        while True:
            some = os.read(self.process.stdout.fileno(), 65536)
            if not some:
                return
            self.heard.extend(some)
            self.log.write(some)
            self.log.flush()

    def wait(self, pattern, start=0):
        """Until it says this; where that ends."""
        while time.monotonic() < self.end:
            over = self.process.poll() is not None
            if over:
                self.reader.join(5)
            found = re.compile(pattern).search(self.heard, start)
            if found:
                return found.end()
            if over:
                break
            time.sleep(0.2)
        raise RuntimeError(f"the guest did not say {pattern!r}")

    def do(self, line):
        """A command of the shell, which has to go well."""
        start = len(self.heard)
        said = f"{line}; echo __$?__\r".encode()
        for at in range(0, len(said), 16):
            self.process.stdin.write(said[at : at + 16])
            self.process.stdin.flush()
            time.sleep(0.02)
        end = self.wait(rb"\n__\d+__", start)
        if not self.heard[start:end].endswith(b"\n__0__"):
            raise RuntimeError(f"in the guest failed: {line}")

    def hold(self, onto, wanted):
        """Hold each of its processors to a core, and all else off them."""
        rest = os.sched_getaffinity(0) - set(onto)
        tasks = pathlib.Path(f"/proc/{self.process.pid}/task")
        held = {}
        for _ in range(50):
            for task in tasks.iterdir():
                name = (task / "comm").read_text().strip()
                number = re.search(r"cpu-?(\d+)$", name)
                if number and int(number[1]) < len(onto):
                    held[int(number[1])] = int(task.name)
            if len(held) == PROCESSORS:
                break
            time.sleep(0.1)
        if len(held) != PROCESSORS:
            if wanted:
                names = [(task / "comm").read_text().strip() for task in tasks.iterdir()]
                raise RuntimeError(f"its processors are not to be found among {names}")
            return
        for task in tasks.iterdir():
            if int(task.name) not in held.values() and rest:
                os.sched_setaffinity(int(task.name), rest)
        for number, task in held.items():
            os.sched_setaffinity(task, {onto[number]})
            if os.sched_getaffinity(task) != {onto[number]}:
                raise RuntimeError(f"processor {number} is not held")


def main():
    ask = argparse.ArgumentParser()
    for name in ("image", "disk", "program", "report", "out"):
        ask.add_argument("--" + name, required=True, type=pathlib.Path)
    ask.add_argument("--accel", choices=("kvm", "soft"), default="kvm")
    ask.add_argument("--pairs", type=int, default=3)
    ask.add_argument("--cores", help="four of the host's, as 2,4,6,8")
    ask.add_argument("--millis", type=int, help="for each load on Laminar, instead of its own")
    ask.add_argument("--try", dest="trying", action="store_true")
    told = ask.parse_args()
    root = pathlib.Path(__file__).resolve().parent.parent
    find = f'. "{root}/scripts/lib/vaahana-env.sh"; ROOT="{root}"; '

    def found(variable, function):
        given = os.environ.get(variable)
        command = ["sh", "-c", find + function]
        return given or subprocess.run(command, capture_output=True, text=True).stdout.strip()

    vaahana = found("VAAHANA_BIN", "vaahana_resolve_bin")
    firmware = found("VAAHANA_UEFI_X86", "vaahana_resolve_uefi vaahana-uefi-x86.fd")
    onto = [int(n) for n in told.cores.split(",")] if told.cores else cores()[:PROCESSORS]
    real = told.accel == "kvm"
    if real and len(set(onto)) != PROCESSORS:
        sys.exit("four cores of the host's are wanted: --cores")
    if real and told.trying:
        sys.exit("--try is for the software machine")
    told.out.mkdir(parents=True, exist_ok=True)
    if any(told.out.iterdir()):
        sys.exit(f"{told.out} is not empty")

    machine = [vaahana, "x86-sys", "--accel", told.accel, "--firmware", firmware]
    machine += ["--pci", "--smp", str(PROCESSORS), "--mem", "2G", "--serial", "stdio"]
    if real:
        machine.append("--mem-prealloc")

    def columen(name):
        command = machine + ["--esp", str(told.image), "--exit-port", "--no-reboot"]
        command += ["--timeout", "580", "--cpu=max,-la57", "--amd-iommu=pins"]
        with Guest(command, told.out / (name + ".log"), 600) as guest:
            guest.hold(onto, real)
            guest.wait(DONE)
            said = bytes(guest.heard).replace(b"\r", b"")
        # What the kernel and the firmware say is not a run's.
        lines = [line for line in said.split(b"\n") if line.startswith(b"COLUMEN-TEST ")]
        (told.out / (name + ".txt")).write_bytes(b"\n".join(lines) + b"\n")

    def laminar(name):
        disk, to, back = (told.out / (name + end) for end in (".raw", ".to", ".back"))
        try:
            subprocess.run(
                ["cp", "--reflink=auto", "--sparse=always", str(told.disk), str(disk)], check=True
            )
            with tarfile.open(to, "w") as tar:
                tar.add(told.program, "loads", filter=runnable)
            os.truncate(to, 1 << 26)
            back.touch()
            os.truncate(back, 1 << 26)
            command = machine[:]
            for one in (disk, to, back):
                command += ["--disk", str(one)]
            with Guest(command, told.out / (name + ".log"), 600) as guest:
                guest.hold(onto, real)
                start = guest.wait(rb"login:")
                guest.process.stdin.write(b"root\r")
                guest.process.stdin.flush()
                guest.wait(rb"root@[^\n]*[#%$] ", start)
                guest.do("cd /root && tar xf /dev/vtbd1")
                words = " --try" if told.trying else ""
                words += f" --millis {told.millis}" if told.millis else ""
                guest.do(f"./loads{words} > said.txt")
                guest.do("tar cf /dev/vtbd2 said.txt")
            with tarfile.open(back) as tar:
                said = tar.extractfile("said.txt").read()
            if not DONE.search(said):
                raise RuntimeError("the loads did not come to their end")
            (told.out / (name + ".txt")).write_bytes(said)
        finally:
            for one in (disk, to, back):
                one.unlink(missing_ok=True)

    paths = []
    for pair in range(1, told.pairs + 1):
        sides = [(columen, f"columen-{pair}"), (laminar, f"laminar-{pair}")]
        paths += [str(told.out / (name + ".txt")) for _, name in sides]
        for boot, name in sides if pair % 2 else reversed(sides):
            busy = os.getloadavg()[0]
            print(f"{name}: the host's load is {busy:.2f}, on cores {onto}", flush=True)
            boot(name)
    report = [str(told.report)] + (["--try"] if told.trying else []) + paths
    went = subprocess.run(report, stdout=subprocess.PIPE, text=True)
    (told.out / "report.txt").write_text(went.stdout)
    print(went.stdout, end="")
    return went.returncode


def runnable(member):
    member.mode = 0o755
    member.uid = member.gid = 0
    return member


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as why:
        sys.exit(f"columen-cells-loads: {why}")
