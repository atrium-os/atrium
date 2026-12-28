#!/usr/bin/env python3
"""Compare Columen's scheduling with Laminar's: boot the two in turn, let
each run the same loads, and have what they counted judged
(docs/spec/columen-scheduler.md section 17).

    sh scripts/columen-cells-measure.sh build-loads loads.efi
    (the Laminar program and the report: see section 18 of the note)
    python3 scripts/columen-cells-loads.py --prepare freebsd.raw --kernel DIR \\
        --disk atrium.raw
    python3 scripts/columen-cells-loads.py --image loads.efi --disk atrium.raw \\
        --program columen-loads-laminar --report columen-loads-report --out DIR

The first makes the disk of the second: a copy of a FreeBSD image, whose kernel
is the one in DIR, with its modules, and whose scheduler is Laminar.

The guests are four processors each under Vaahana, every one held to a core
of the host's, one guest at a time, in the order A B, B A, A B. The Atrium
disk is copied and the copy removed; its kernel has to have Laminar, and root
logs in on its serial console without a password. Both have the same processor
flags and three disks, and of FreeBSD nothing runs but the kernel, a shell and
the loads. The IOMMU is Columen's alone: it does not start without one, and
FreeBSD has no root disk behind it.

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
TICKS = os.sysconf("SC_CLK_TCK")
# What is said last, on either side.
DONE = re.compile(rb"^(COLUMEN-TEST )?loads done\r?$", re.M)


def siblings(cpu):
    """The threads of the core that `cpu` is a thread of."""
    path = f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
    try:
        parts = pathlib.Path(path).read_text().strip().split(",")
    except OSError:
        return {cpu}
    ends = [[int(n) for n in part.split("-")] for part in parts]
    return {n for end in ends for n in range(end[0], end[-1] + 1)}


def cores():
    """A thread of each core of the host's, but for the first core."""
    seen, found = set(), []
    for cpu in sorted(os.sched_getaffinity(0)):
        if cpu not in seen:
            seen |= siblings(cpu)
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
        # What the host says of its processors, first and last.
        self.stats, self.first, self.last = [], None, None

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
            self.look()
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

    def enter(self):
        """Log in as root."""
        start = self.wait(rb"login:")
        self.process.stdin.write(b"root\r")
        self.process.stdin.flush()
        self.wait(rb"root@[^\n]*[#%$] ", start)

    def look(self):
        """See how long its processors have waited for the host's cores and
        run outside the guest, in microseconds, and how often they left it."""
        waited = outside = 0
        try:
            for task in self.stats:
                waited += int((task / "schedstat").read_text().split()[1]) / 1000
                # After the name: utime, stime and guest_time (proc(5)); the
                # first has the last in it.
                ran = (task / "stat").read_text().rpartition(")")[2].split()
                outside += (int(ran[11]) + int(ran[12]) - int(ran[40])) * 1e6 / TICKS
        except (OSError, IndexError):
            return
        if self.stats:
            self.last = (time.monotonic(), waited, outside, self.exits())
            self.first = self.first or self.last

    def exits(self):
        """How often it was left, if this user may see it."""
        try:
            kvm = pathlib.Path("/sys/kernel/debug/kvm").glob(f"{self.process.pid}-*/exits")
            return sum(int(count.read_text()) for count in kvm) or None
        except OSError:
            return None

    def host(self):
        """The same as a line for the report, for a second of a processor."""
        if not self.first or self.last[0] <= self.first[0]:
            return ""
        over = (self.last[0] - self.first[0]) * PROCESSORS
        pairs = zip(self.first[1:], self.last[1:])
        said = ("-" if None in pair else f"{(pair[1] - pair[0]) / over:.1f}" for pair in pairs)
        return f"host {' '.join(said)}\n"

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
        self.stats = [tasks / str(task) for task in held.values()]
        self.look()
        for number, task in held.items():
            os.sched_setaffinity(task, {onto[number]})
            if os.sched_getaffinity(task) != {onto[number]}:
                raise RuntimeError(f"processor {number} is not held")


def main():
    ask = argparse.ArgumentParser()
    for name in ("image", "disk", "program", "report", "out", "prepare", "kernel"):
        ask.add_argument("--" + name, type=pathlib.Path)
    ask.add_argument("--accel", choices=("kvm", "soft"), default="kvm")
    ask.add_argument("--pairs", type=int, default=3)
    ask.add_argument("--cores", help="four of the host's, as 2,4,6,8")
    ask.add_argument("--millis", type=int, help="for each load on Laminar, instead of its own")
    ask.add_argument("--try", dest="trying", action="store_true")
    ask.add_argument("--scheduler", default="Laminar", help="with --prepare")
    told = ask.parse_args()
    wanted = ("prepare", "kernel", "disk")
    if not told.prepare:
        wanted = ("image", "disk", "program", "report", "out")
    for name in wanted:
        if not getattr(told, name):
            ask.error(f"--{name} is wanted")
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
    # This program and what it starts keep off those cores, both threads of
    # each; the guest's processors are put there one by one.
    rest = os.sched_getaffinity(0) - {n for cpu in onto for n in siblings(cpu)}
    if rest and not told.prepare:
        os.sched_setaffinity(0, rest)
    if real and len(set(onto)) != PROCESSORS:
        sys.exit("four cores of the host's are wanted: --cores")
    if real and told.trying:
        sys.exit("--try is for the software machine")
    machine = [vaahana, "x86-sys", "--accel", told.accel, "--firmware", firmware]
    machine += ["--pci", "--smp", str(PROCESSORS), "--mem", "2G", "--serial", "stdio"]
    machine.append("--cpu=max,-la57")
    if real:
        machine.append("--mem-prealloc")
    if told.prepare:
        return prepare(told, machine)

    told.out.mkdir(parents=True, exist_ok=True)
    if any(told.out.iterdir()):
        sys.exit(f"{told.out} is not empty")

    def empty(path):
        path.touch()
        os.truncate(path, 1 << 26)

    def columen(name):
        disks = [told.out / (name + end) for end in (".one", ".two")]
        try:
            command = machine + ["--esp", str(told.image), "--exit-port", "--no-reboot"]
            command += ["--timeout", "580", "--amd-iommu=pins"]
            for disk in disks:
                empty(disk)
                command += ["--disk", str(disk)]
            with Guest(command, told.out / (name + ".log"), 600) as guest:
                guest.hold(onto, real)
                guest.wait(DONE)
                said = bytes(guest.heard).replace(b"\r", b"")
                host = guest.host()
        finally:
            for disk in disks:
                disk.unlink(missing_ok=True)
        # What the kernel and the firmware say is not a run's.
        lines = [line for line in said.split(b"\n") if line.startswith(b"COLUMEN-TEST ")]
        (told.out / (name + ".txt")).write_bytes(b"\n".join(lines) + b"\n" + host.encode())

    def laminar(name):
        disk, to, back = (told.out / (name + end) for end in (".raw", ".to", ".back"))
        try:
            subprocess.run(
                ["cp", "--reflink=auto", "--sparse=always", str(told.disk), str(disk)], check=True
            )
            with tarfile.open(to, "w") as tar:
                tar.add(told.program, "loads", filter=runnable)
            os.truncate(to, 1 << 26)
            empty(back)
            command = machine[:]
            for one in (disk, to, back):
                command += ["--disk", str(one)]
            with Guest(command, told.out / (name + ".log"), 600) as guest:
                guest.hold(onto, real)
                guest.enter()
                guest.do("cd /root && tar xf /dev/vtbd1")
                # Twice, for what only has init as its parent once the
                # first are gone. Getty comes back whenever it is stopped.
                stop = """ps -ax -o pid= -o ppid= -o comm= | awk '$2==1 && $3!="login" && $3!="getty" {print $1}' | xargs kill"""
                for _ in range(2):
                    guest.do(f"{stop} 2>/dev/null; sleep 2")
                guest.do("ps -axo pid,ppid,comm | awk '$2!=0'")
                words = " --try" if told.trying else ""
                words += f" --millis {told.millis}" if told.millis else ""
                guest.do(f"./loads{words} > said.txt")
                host = guest.host()
                guest.do("tar cf /dev/vtbd2 said.txt")
            with tarfile.open(back) as tar:
                said = tar.extractfile("said.txt").read()
            if not DONE.search(said):
                raise RuntimeError("the loads did not come to their end")
            (told.out / (name + ".txt")).write_bytes(said + host.encode())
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


def prepare(told, machine):
    """A copy of a FreeBSD disk that boots another kernel."""
    if told.disk.exists():
        sys.exit(f"{told.disk} is there already")
    subprocess.run(
        ["cp", "--reflink=auto", "--sparse=always", str(told.prepare), str(told.disk)], check=True
    )
    log = told.disk.with_suffix(".log")
    to = told.disk.with_suffix(".to")
    try:
        with tarfile.open(to, "w") as tar:
            for path in sorted(told.kernel.iterdir()):
                if path.is_file():
                    tar.add(path, f"boot/kernel.loads/{path.name}", filter=runnable)
        os.truncate(to, (to.stat().st_size + (1 << 20)) >> 20 << 20)
        boot = machine + ["--disk", str(told.disk), "--disk", str(to)]
        with Guest(boot, log, 300) as guest:
            guest.enter()
            guest.do("tar xf /dev/vtbd1 -C / && kldxref /boot/kernel.loads")
            for line in ('kernel="kernel.loads"', f'kern.sched.name="{told.scheduler}"'):
                guest.do(f"echo '{line}' >> /boot/loader.conf")
            # The file system is to be whole for every copy.
            guest.process.stdin.write(b"sync; shutdown -p now\r")
            guest.process.stdin.flush()
            guest.process.wait(120)
        with Guest(machine + ["--disk", str(told.disk)], log, 300) as guest:
            guest.enter()
            guest.do("sysctl kern.bootfile kern.ident")
            guest.do("test `sysctl -n kern.bootfile` = /boot/kernel.loads/kernel")
            guest.do(f"test `sysctl -n kern.sched.name` = {told.scheduler}")
            guest.process.stdin.write(b"sync; shutdown -p now\r")
            guest.process.stdin.flush()
            guest.process.wait(120)
    except BaseException:
        told.disk.unlink()
        raise
    finally:
        to.unlink(missing_ok=True)
    print(f"{told.disk}: {told.scheduler}, by {log}")
    return 0


def runnable(member):
    member.mode = 0o755
    member.uid = member.gid = 0
    return member


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as why:
        sys.exit(f"columen-cells-loads: {why}")
