"""Drive two real workers and compare the two-pass linear images pixel by pixel."""
import argparse
from contextlib import ExitStack
import hashlib
import math
from pathlib import Path
import secrets
import socket
import struct
import subprocess

HEADER = struct.Struct("<BBHHI")
SET, COMMIT, COLOUR = 0x40, 0x31, 0x6001


def uint(n):
    out = bytearray()
    while n >= 128:
        out.append(128 | (n & 127))
        n >>= 7
    out.append(n)
    return out


class Worker:
    def __init__(self, stack, binary, out, generation, artifact, digest, token=None):
        out.mkdir()
        self.out = out
        self.version = 0
        self.token = token or secrets.token_hex(16)
        client, server = socket.socketpair()
        self.socket = stack.enter_context(client)
        client.settimeout(12)
        self.input = stack.enter_context(client.makefile("rb"))
        with server:
            args = [binary, "--output-dir", out, "--token", self.token,
                    "--generation", str(generation)]
            if artifact:
                args += ["--bundle", artifact, "--digest", digest.hex(), "--storage-limit", "200000"]
            self.proc = subprocess.Popen(args, stdin=server, stdout=server,
                                         stderr=stack.enter_context((out / "stderr").open("wb")))
        stack.callback(self.stop)
        self.handle = self.rpc(1, b"")
        if len(self.handle) != 24:
            raise ValueError("invalid HELLO")
        self.schema = digest + struct.pack("<II", COLOUR, 1)

    def stop(self):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(timeout=10)

    def send(self, op, flags, data):
        self.socket.sendall(HEADER.pack(1, 1, op, flags, len(data)) + data)

    def rpc(self, op, data, denial=None):
        self.send(op, 2, data)
        reply = HEADER.unpack(self.input.read(HEADER.size))
        version, cls, code, flags, size = reply
        if (version, cls, code, flags) != (1, 1, op, 20 if denial else 4) or size > 128:
            raise ValueError(f"unexpected response {reply}")
        value = self.input.read(size)
        if len(value) != size or (denial and value != denial):
            raise ValueError(f"incorrect response {value!r}")
        return value

    def set(self, node, kind, payload):
        self.send(SET, 0, uint(node) + uint(kind) + uint(len(payload)) + payload)

    def gain(self, binding, gain):
        self.set(5, COLOUR, binding + struct.pack("<f", gain))

    def commit(self, denial=None):
        value = self.rpc(COMMIT, self.handle + struct.pack("<Q", self.version), denial)
        if not denial:
            self.version += 1
            if value != struct.pack("<QQ", self.version, self.version):
                raise ValueError("commit ACK differs from submitted version")

    def scene(self, rgb):
        # The quad covers the right half of the viewport at z=0.
        self.set(1, 0x1008, b"\x04" + struct.pack("<12f", 0,-1,0, 1,-1,0, 1,1,0, 0,1,0)
                 + bytes((2,0,1,2,0,2,3)))
        self.set(2, 0x100a, b"\x01" + struct.pack("<3f", .5,.25,.75))
        self.set(3, 0x100b, struct.pack("<3f", *rgb))
        self.set(4, 0x100c, struct.pack("<12f", 0,0,1, -1,-1,0, 2,0,0, 0,2,0))

    def check_frame(self, rgb, gain, channels=(2, 1, 0)):
        data = (self.out / f"frame-{self.version}.rgba32f-le").read_bytes()
        if len(data) != 80 * 60 * 16:
            raise ValueError("incomplete output plane")
        for i, got in enumerate(struct.iter_unpack("<4f", data)):
            albedo = (.5,.25,.75) if i % 80 >= 40 else (1,1,1)
            expected = tuple(gain * rgb[j] * albedo[j] for j in channels) + (1,)
            if not all(math.isclose(x,y,abs_tol=1e-5) for x,y in zip(got, expected)):
                raise ValueError(f"{self.out.name} pixel {i}: {got} != {expected}")
        return data

    def quit(self):
        if self.rpc(2, b"") or self.proc.wait(timeout=10):
            raise RuntimeError("worker shutdown failed")


def check(args):
    digest = hashlib.sha256(args.package.read_bytes()).digest()
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    with ExitStack() as stack:
        a, b, missing = [Worker(stack, args.worker, args.output / role, i,
                                None if role == "missing" else args.package, digest)
                         for i, role in enumerate(("a","b","missing"), start=1)]
        missing.rpc(3, missing.schema, b"unavailable")
        missing.quit()
        rgb_a, rgb_b = (.75,.5,.25), (.25,.75,.5)
        for worker, rgb, gain in [(a,rgb_a,.5),(b,rgb_b,.75)]:
            worker.rpc(3, digest + struct.pack("<II", COLOUR, 2), b"unavailable")
            worker.key = worker.rpc(3, worker.schema)
            if len(worker.key) != 32:
                raise ValueError("bad negotiated binding")
            worker.scene(rgb)
            worker.gain(worker.key,gain)
            worker.commit()
            worker.check_frame(rgb,gain)
        for name, pin, limit, reason in [
            ("changed-pin", bytes(32), 200000, "invalid or unsupported physical bundle"),
            ("no-storage", digest, 1, "physical storage allocation exceeds owner grant"),
        ]:
            denied = args.output / name
            denied.mkdir()
            failed = subprocess.run(
                [args.worker, "--output-dir", denied, "--token", secrets.token_hex(16),
                 "--generation", "4", "--bundle", args.package, "--digest", pin.hex(),
                 "--storage-limit", str(limit)], input=b"", capture_output=True, timeout=12)
            (denied / "stderr").write_bytes(failed.stderr)
            if not failed.returncode or failed.stdout or reason.encode() not in failed.stderr:
                raise RuntimeError(f"missing fail-closed launch: {name}")
        # Seventy resolved triangles fit the retained scene and exceed this
        # backend's intersection-work limit. The generation must stay usable.
        oversized = b"\x03" + struct.pack("<9f", 0,-1,0, 1,-1,0, 1,1,0) + bytes([70]) + bytes([0,1,2]) * 70
        a.set(1,0x1008,oversized)
        a.commit(b"capacity")
        a.gain(b.key,1.0)
        a.commit(b"unavailable")
        a.gain(a.key,1.25)
        a.commit()
        a.check_frame(rgb_a,1.25)
        prior = b.check_frame(rgb_b,.75)
        b.commit()
        if prior != b.check_frame(rgb_b,.75):
            raise ValueError("B changed across A's gain edit")
        for worker in (a,b):
            worker.quit()
            receipt = (worker.out / "device.tsv").read_text().splitlines()
            if len(receipt) != 3 or not receipt[-1].startswith("completed=2 "):
                raise ValueError("missing GPU completion")
            print(worker.out.name, *receipt, sep="\n")
        replacement = Worker(stack, args.worker, args.output / "restarted", 9,
                             args.package, digest, token=a.token)
        key = replacement.rpc(3, replacement.schema)
        if key == a.key:
            raise ValueError("an earlier generation kept its binding")
        replacement.scene(rgb_a)
        replacement.gain(a.key, .5)
        replacement.commit(b"unavailable")
        replacement.scene(rgb_a)
        replacement.gain(key, .5)
        replacement.commit()
        replacement.check_frame(rgb_a, .5)
        replacement.quit()
        # The received warm path contains only a rejected foreign gain, its
        # commit, the new gain and its commit. No other resource traffic fits.
        rows = [r.split("\t") for r in (a.out / "receiver.tsv").read_text().splitlines()[1:]]
        warm = [(int(r[1]),int(r[2]),int(r[4])) for r in rows if r[0]=="in" and r[3]=="1"]
        if warm != [(SET,10+5+len(oversized),len(oversized)),(COMMIT,42,0)] + [(SET,51,0),(COMMIT,42,0)] * 2:
            raise ValueError(f"unexpected warm traffic {warm}")
    print("two owners, one replacement generation, five fence-completed frames, 24,000 pixels verified")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path)
    parser.add_argument("package", type=Path)
    parser.add_argument("output", type=Path)
    check(parser.parse_args())
