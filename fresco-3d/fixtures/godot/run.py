"""Run two headless games against separate worker sockets and step them together."""
import argparse
import asyncio
from pathlib import Path
import secrets
import shutil
import socket
import tempfile
from contextlib import ExitStack, closing

PROJECT = Path(__file__).resolve().parent


async def start_worker(executable, listener, out, generation, files):
    conn, _ = await asyncio.wait_for(asyncio.get_running_loop().sock_accept(listener), 15)
    with closing(conn):
        conn.setblocking(True)
        return await asyncio.create_subprocess_exec(
            executable, "--output-dir", str(out), "--token", secrets.token_hex(16),
            "--generation", str(generation), "--scene-limit", "760", stdin=conn, stdout=conn,
            stderr=files.enter_context((out / "worker.stderr").open("wb")))


async def run(args):
    version = await asyncio.create_subprocess_exec(
        args.godot, "--version", stdout=asyncio.subprocess.PIPE)
    build = (await version.communicate())[0].decode().strip()
    if version.returncode or not build.startswith("4.6.stable.") or "89cea143" not in build:
        raise ValueError(f"expected Godot 4.6-stable 89cea143, got {build!r}")
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    (args.output / "godot-version.txt").write_text(build + "\n")
    relay = shutil.which("nc")
    if relay is None:
        raise RuntimeError("nc with Unix stream support is required")
    workers, games = [], []
    try:
        with ExitStack() as files:
            # A short socket pathname also works on macOS (104-byte sun_path).
            socket_dir = Path(files.enter_context(tempfile.TemporaryDirectory(dir="/tmp")))
            for generation, role in enumerate(("a", "b"), start=1):
                out = args.output / role
                out.mkdir(mode=0o700)
                path = str(socket_dir / role)
                listener = files.enter_context(closing(socket.socket(socket.AF_UNIX)))
                listener.bind(path)
                listener.listen(1)
                listener.setblocking(False)
                game = await asyncio.create_subprocess_exec(
                        args.godot, "--headless", "--path", str(PROJECT),
                        "--log-file", str(out / "engine.log"), "--script", "res://scene.gd",
                        "--", role, path, relay, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                        stderr=files.enter_context((out / "game.stderr").open("wb")))
                games.append(game)
                workers.append(await start_worker(args.worker, listener, out, generation, files))
            for version in range(1, 7):
                for game in games:
                    while line := await game.stdout.readline():
                        if line.strip() == f"FRAME {version}".encode():
                            break
                    else:
                        raise RuntimeError(f"game exited before frame {version}; see {args.output}")
                for game in games:
                    game.stdin.write(b"\x01")
                    await game.stdin.drain()
            restart = args.output / "b-restart"
            restart.mkdir(mode=0o700)
            workers.append(await start_worker(args.worker, listener, restart, 3, files))
            for child in games + workers:
                if await child.wait():
                    raise RuntimeError(f"child failed; see {args.output}")
    finally:
        for child in games + workers:
            if child.returncode is None:
                child.kill()
            await child.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("godot")
    parser.add_argument("worker")
    parser.add_argument("output", type=Path)
    asyncio.run(asyncio.wait_for(run(parser.parse_args()), 120))
