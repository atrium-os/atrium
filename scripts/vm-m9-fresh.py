#!/usr/bin/env python3
"""Run the hardware-free M9 gate from first boot through poweroff under Vaahana."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
SNAPSHOTS = "https://download.freebsd.org/snapshots/VM-IMAGES/16.0-CURRENT/amd64"
FALLBACK_SNAPSHOTS = "https://ftp.nl.freebsd.org/pub/FreeBSD/snapshots/VM-IMAGES/16.0-CURRENT/amd64/Latest"
STOCK_IMAGE = re.compile(r"FreeBSD-16\.0-CURRENT-amd64-zfs-(?P<build>(?P<date>\d{8})-[0-9a-f]+-\d+)\.raw\.xz")


def fetch(url, destination=None):
    cmd = ["curl", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
           "--proto-redir", "=https", "--connect-timeout", "20", "--max-time", "1200",
           "--retry", "3", url]
    if destination is None:
        return subprocess.check_output(cmd, text=True)
    subprocess.run(cmd, stdout=destination, check=True)


def image_digest(path):
    with path.open("rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def latest_image_source():
    try:
        dates = re.findall(r'href="(\d{8})/"', fetch(f"{SNAPSHOTS}/"))
        if dates:
            date = max(dates)
            names = re.findall(r'href="([^"]+)"', fetch(f"{SNAPSHOTS}/{date}/"))
            images = [match[0] for match in map(STOCK_IMAGE.fullmatch, names) if match and match["date"] == date]
            if len(images) == 1:
                m = STOCK_IMAGE.fullmatch(images[0])
                return f"{SNAPSHOTS}/{date}", images[0], f"CHECKSUM.SHA256-{m['build']}"
    except subprocess.SubprocessError:
        pass
    return FALLBACK_SNAPSHOTS, "FreeBSD-16.0-CURRENT-amd64-zfs.raw.xz", "CHECKSUM.SHA256"


def prepare_image(cache, image):
    # Serialize discovery and publication so parallel first runs share a download.
    with (cache / ".m9-image.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        manifest_url = None
        if image is None:
            images = list(cache.glob("FreeBSD-*-amd64-zfs*.raw.xz"))
            if len(images) > 1:
                raise ValueError("select one of the cached snapshots with --image")
            if images:
                image = images[0]
            else:
                base_url, img_name, manifest_name = latest_image_source()
                image = cache / img_name
                manifest_url = f"{base_url}/{manifest_name}"
        elif not image.is_file():
            raise FileNotFoundError(image)

        stock = STOCK_IMAGE.fullmatch(image.name)
        if not stock and image.name != "FreeBSD-16.0-CURRENT-amd64-zfs.raw.xz":
            return image, image_digest(image)
        if stock:
            url = f"{SNAPSHOTS}/{stock['date']}"
            manifest_name = f"CHECKSUM.SHA256-{stock['build']}"
            manifest_url = manifest_url or f"{url}/{manifest_name}"
        else:
            url = FALLBACK_SNAPSHOTS
            manifest_name = "CHECKSUM.SHA256-Latest"
            manifest_url = manifest_url or f"{url}/CHECKSUM.SHA256"

        manifest = cache / manifest_name
        checksums = manifest.read_text() if manifest.is_file() else fetch(manifest_url)
        entry = re.search(r"^SHA256 \((FreeBSD-16\.0-CURRENT-amd64-zfs(?:-[0-9]{8}-[0-9a-f]+-\d+)?\.raw\.xz)\) = ([0-9a-f]{64})$", checksums, re.M)
        if not entry:
            raise ValueError(f"missing exact SHA256 entry for {image.name}")
        expected = entry[2]
        if image.is_file():
            if image_digest(image) != expected:
                raise ValueError(f"SHA256 mismatch for {image}")
        else:
            print(f"Downloading {url}/{image.name}", flush=True)
            with tempfile.TemporaryDirectory(dir=cache) as stage:
                partial = Path(stage) / image.name
                with partial.open("wb") as output:
                    fetch(f"{url}/{image.name}", output)
                if image_digest(partial) != expected:
                    raise ValueError(f"downloaded {image.name} failed SHA256 verification")
                partial.replace(image)
        if not manifest.exists():
            with tempfile.TemporaryDirectory(dir=cache) as stage:
                partial = Path(stage) / manifest.name
                partial.write_text(checksums)
                partial.replace(manifest)
        print(f"Verified {image.name} SHA256 {expected}", flush=True)
        return image, expected


def prepare_sysroot(cache, digest, ssh):
    # VMDIR is specific to the image bytes, even when --image changes.
    vmdir = cache / "m9-sysroots" / digest
    vmdir.mkdir(parents=True, exist_ok=True)
    root = vmdir / "sysroot"
    with (vmdir / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not root.exists():
            print("Preparing the cross sysroot from the clean guest", flush=True)
            with tempfile.TemporaryDirectory(dir=vmdir) as stage:
                stage = Path(stage)
                archive = stage / "sysroot.tar"
                with archive.open("wb") as output:
                    subprocess.run(ssh + ["tar -C / --exclude usr/lib/debug -cf - lib usr/lib usr/include"],
                                   stdout=output, check=True, timeout=900)
                extracted = stage / "sysroot"
                extracted.mkdir()
                subprocess.run(["tar", "-xf", archive, "-C", extracted], check=True)
                for member in ("usr/lib/Scrt1.o", "usr/lib/crti.o", "usr/lib/libc.so", "usr/include/sys/types.h"):
                    if not (extracted / member).is_file():
                        raise ValueError(f"guest sysroot missing {member}")
                extracted.rename(root)
    return vmdir


class SerialPipe:
    def __init__(self, proc, log_path):
        self.proc = proc
        self.log_path = log_path
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        with open(self.log_path, "wb") as logf:
            while True:
                chunk = os.read(fd, 65536)
                if not chunk:
                    with self.cond:
                        self.eof = True
                        self.cond.notify_all()
                    return
                logf.write(chunk)
                logf.flush()
                with self.cond:
                    self.buf.extend(chunk)
                    if b"\x1b[6n" in self.buf:
                        self.proc.stdin.write(b"\x1b[24;80R")
                        self.proc.stdin.flush()
                        self.buf = bytearray(self.buf.replace(b"\x1b[6n", b""))
                    self.cond.notify_all()

    def wait(self, pattern, seconds):
        rx = re.compile(pattern)
        deadline = time.monotonic() + seconds
        with self.cond:
            while True:
                match = rx.search(self.buf)
                if match:
                    self.buf = bytearray(self.buf[match.end():])
                    return
                if self.eof:
                    raise RuntimeError("guest serial console closed")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"serial console waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def send(self, line):
        self.proc.stdin.write(line.encode() + b"\r")
        self.proc.stdin.flush()


def provision(serial, public_key):
    """Commission SSH over the stock image's serial login, then enable rctl."""
    serial.send("")
    serial.wait(rb"login: ", 600)
    serial.send("root")
    serial.wait(rb"# ", 45)
    for line in [
        "install -d -m 0700 /root/.ssh",
        f"printf '%s' '{public_key[:40]}' > /root/.ssh/authorized_keys",
        f"printf '%s\\n' '{public_key[40:]}' >> /root/.ssh/authorized_keys",
        "chmod 0600 /root/.ssh/authorized_keys",
        "sysrc sshd_enable=YES",
        "echo 'PermitRootLogin prohibit-password' >> /etc/ssh/sshd_config",
        "echo kern.racct.enable=1 >> /boot/loader.conf",
    ]:
        serial.send(line)
        serial.wait(rb"# ", 60)
    serial.send("shutdown -r now")


def resolve_vaahana():
    env_bin = os.environ.get("VAAHANA_BIN")
    if env_bin and os.access(env_bin, os.X_OK):
        vaahana = env_bin
    else:
        for cand in [
            Path.home() / "src/vaahana/target/release/vaahana",
            Path.home() / "girivs82/vaahana/target/release/vaahana",
        ]:
            if cand.is_file() and os.access(cand, os.X_OK):
                vaahana = str(cand)
                break
        else:
            vaahana = shutil.which("vaahana")
    if not vaahana:
        raise RuntimeError("vaahana binary not found (set VAAHANA_BIN)")

    env_uefi = os.environ.get("VAAHANA_UEFI_X86") or os.environ.get("VAAHANA_UEFI")
    if env_uefi and Path(env_uefi).is_file():
        uefi = env_uefi
    else:
        for cand in [
            Path.home() / "src/vaahana/guest/uefi/vaahana-uefi-x86.fd",
            Path.home() / "girivs82/vaahana/guest/uefi/vaahana-uefi-x86.fd",
        ]:
            if cand.is_file():
                uefi = str(cand)
                break
        else:
            raise RuntimeError("vaahana-uefi-x86.fd not found (set VAAHANA_UEFI_X86)")
    return vaahana, uefi


def boot_and_run(cache, image, digest, out):
    vaahana, uefi = resolve_vaahana()
    with (out / "vm.raw").open("xb") as disk:
        subprocess.run(["xz", "-dc", image], stdout=disk, check=True)
    key = out / "guest-key"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
    public_key = " ".join(key.with_suffix(".pub").read_text().split()[:2])
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = str(listener.getsockname()[1])
    ssh = ["ssh", "-i", key, "-p", port, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
           "-o", "ConnectTimeout=4", "-o", "StrictHostKeyChecking=accept-new",
           "-o", f"UserKnownHostsFile={out / 'known_hosts'}", "root@127.0.0.1"]

    if platform.system() == "Darwin" and platform.machine() == "arm64":
        smp, mem = "1", "2G"
    else:
        smp, mem = "4", "4G"

    command = [
        vaahana, "x86-sys", "--firmware", uefi, "--pci",
        "--smp", smp, "--mem", mem,
        "--disk", "vm.raw", "--net", "--hostfwd", f"{port}:22",
    ]
    vm = subprocess.Popen(command, cwd=out, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, start_new_session=True)
    serial = SerialPipe(vm, out / "serial.log")
    ready = False
    try:
        provision(serial, public_key)
        deadline = time.monotonic() + 600
        while time.monotonic() < deadline and vm.poll() is None:
            try:
                status = subprocess.run(ssh + ["test \"$(sysctl -n kern.racct.enable)\" = 1"],
                                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15)
            except subprocess.TimeoutExpired:
                continue
            if status.returncode == 0:
                ready = True
                break
            time.sleep(2)
        if not ready:
            raise RuntimeError("guest did not reach SSH with resource accounting enabled")
        preflight = subprocess.run(ssh + ["""set -eu
            test "$(uname -sm)" = 'FreeBSD amd64'
            if command -v git; then exit 1; fi
            usbconfig list >/tmp/m9-usb
            if grep -Ei 'yubico|yubikey|fido' /tmp/m9-usb; then exit 1; fi
            for dev in /dev/u2f/*; do test ! -c "$dev"; done
            echo 'FreeBSD amd64: Git absent, no YubiKey or U2F device'
            """], check=True, timeout=30, stdout=subprocess.PIPE, text=True)
        print(preflight.stdout, end="", flush=True)
        vmdir = prepare_sysroot(cache, digest, ssh)
        env = dict(os.environ, VMDIR=str(vmdir), SSH_AGENT_GATE_PORT=port, SSH_AGENT_GATE_KEY=str(key))
        print("Running M9. Follow", out / "gate.log", flush=True)
        with (out / "gate.log").open("w") as log:
            log.write(preflight.stdout)
            log.flush()
            gate = subprocess.Popen(["sh", ROOT / "scripts/vm-m9-curia-check.sh", out / "screenshots"],
                                    env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                status = gate.wait(timeout=3600)
            finally:
                if gate.poll() is None:
                    os.killpg(gate.pid, signal.SIGTERM)
                    gate.wait(timeout=15)
            if status:
                raise RuntimeError(f"M9 exited with status {status}; see {out}/gate.log")
        print((out / "gate.log").read_text().splitlines()[-1], flush=True)
    finally:
        if vm.poll() is None:
            ssh_shutdown_sent = False
            if ready:
                try:
                    result = subprocess.run(ssh + ["sync; shutdown -p now"], timeout=20)
                    ssh_shutdown_sent = result.returncode == 0
                except subprocess.TimeoutExpired:
                    pass
            if not ssh_shutdown_sent and vm.poll() is None:
                vm.terminate()
            try:
                vm.wait(timeout=120)
            except subprocess.TimeoutExpired:
                raise RuntimeError(f"poweroff timed out; Vaahana pid {vm.pid}, disk and key retained in {out}")
        if vm.returncode != 0:
            raise RuntimeError(f"Vaahana exited with status {vm.returncode}; see {out}/serial.log")
        print("Dedicated guest powered off.", flush=True)
        subprocess.run(["python3", ROOT / "scripts/disposable-vm-cleanup.py", out, "vm.raw"],
                       check=True)
        for name in ("guest-key", "guest-key.pub"):
            p = out / name
            if p.exists():
                p.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=Path(os.getenv("VMDIR", "~/atrium-vm-amd64")),
                        help="snapshot and sysroot cache (created on first run)")
    parser.add_argument("--image", type=Path, help="select the stock .raw.xz when the cache has multiple snapshots")
    args = parser.parse_args()
    cache = args.cache.expanduser().resolve()
    cache.mkdir(parents=True, exist_ok=True)
    image, digest = prepare_image(cache, args.image)
    out = Path(tempfile.mkdtemp(prefix="m9-fresh-", dir="/tmp"))
    print(f"Snapshot: {image.name}\nRun directory: {out}", flush=True)
    boot_and_run(cache, image, digest, out)


if __name__ == "__main__":
    def interrupt(signum, frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, interrupt)
    main()
