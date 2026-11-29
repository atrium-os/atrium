"""Drive the worker bootstrap with the read-only Opifex revision on stdin."""
import array
from contextlib import ExitStack
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import sys

from check import COLOUR, Worker


def run(binary, output, digest, foreign, variant, generation, ns):
    out = Path(output)
    out.mkdir(mode=0o700)
    worker = Worker.__new__(Worker)
    worker.out = out / "worker"
    worker.version = 0
    with ExitStack() as stack:
        app, app_child = socket.socketpair()
        control, control_child = socket.socketpair()
        worker.socket = stack.enter_context(app)
        control = stack.enter_context(control)
        app.settimeout(12)
        control.settimeout(12)
        replies = stack.enter_context(control.makefile("rb"))
        worker.input = stack.enter_context(app.makefile("rb"))
        with app_child, control_child:
            worker.proc = subprocess.Popen([binary, "--broker-evidence", worker.out],
                stdin=app_child, stdout=control_child,
                stderr=stack.enter_context((out / "stderr").open("wb")))
        stack.callback(worker.stop)
        control.sendall(f"START {secrets.token_hex(16)} {generation} 65536 {digest} 200000 {ns}\n".encode())
        if replies.readline(128) != b"SEND_BUNDLE\n":
            raise ValueError("missing descriptor request")
        rights = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [sys.stdin.fileno()]))]
        if control.sendmsg([b"F"], rights) != 1 or replies.readline(128) != b"READY\n":
            raise ValueError("worker rejected verified descriptor")
        sys.stdin.close()
        worker.handle = worker.rpc(1, b"")
        schema = struct.pack("<II", COLOUR, 1)
        worker.rpc(3, bytes.fromhex(foreign) + schema, b"unavailable")
        key = worker.rpc(3, bytes.fromhex(digest) + schema)
        rgb = (.125 * int(generation), .5, .875 - .125 * int(generation))
        gain = .25 + .125 * int(generation)
        worker.scene(rgb)
        worker.gain(key, gain)
        worker.commit()
        channels = (0,1,2) if variant == "preserve" else (2,1,0)
        first = worker.check_frame(rgb, gain, channels)
        with socket.socket(fileno=os.dup(sys.stdout.fileno())) as lifecycle:
            lifecycle.settimeout(30)
            lifecycle.sendall(b"R")
            if lifecycle.recv(1) != b"C":
                raise ValueError("missing collection checkpoint")
        gain *= .5
        worker.gain(key, gain)
        worker.commit()
        if first == worker.check_frame(rgb, gain, channels):
            raise ValueError("post-collection frame repeated the previous image")
        worker.quit()
        device = (worker.out / "device.tsv").read_text()
        if f"sha256={digest} " not in device or "completed=2 " not in device:
            raise ValueError("missing pinned device completion")
        print(out.name, variant, "9600 verified pixels", device.strip(), file=sys.stderr)


if __name__ == "__main__":
    # System Python may strip DYLD_* when invoked via a protected macOS binary.
    if "FRESCO_VULKAN_LIB_DIR" in os.environ:
        os.environ["DYLD_FALLBACK_LIBRARY_PATH"] = os.environ["FRESCO_VULKAN_LIB_DIR"]
    run(*sys.argv[1:])
