#!/usr/bin/env python3
"""Check the first runtime and its consuming worker before signing either manifest."""
from pathlib import Path
import subprocess
import sys
import tomllib


def manifest(path):
    with path.open("rb") as f:
        return tomllib.load(f)


def check(runtime, player):
    templates = Path(__file__).resolve().parents[1] / "portcullis/opifex/rollout"
    expected = manifest(templates / "opus.toml")
    packed = manifest(runtime / "atrium.toml")
    packed.get("runtime", {}).pop("content", None)
    if packed != expected:
        sys.exit("packed runtime differs from the approved Opus release template")

    app = manifest(player / "atrium.toml")
    requirement = manifest(templates / "player-runtime.toml")["shared-runtime"]
    if app.get("shared-runtime") != requirement:
        sys.exit("Player must delegate Opus to the specified catalog, platform and ABI")
    if (app["app"]["id"], app["app"]["version"]) != ("org.atrium.player", "0.1.1"):
        sys.exit("expected the Player 0.1.1 release candidate")
    worker = "bin/atrium-player-decode"
    if [w["entry"] for w in app["workers"] if w["name"] == "decode"] != [worker]:
        sys.exit("expected the Player decode worker")
    soname, = expected["runtime"]["libraries"]
    if any(player.rglob("libopus.so*")):
        sys.exit(f"Player contains a private {soname}")
    needed = subprocess.check_output(["llvm-readelf", "--needed-libs", player / worker], text=True)
    if soname not in needed.split():
        sys.exit(f"Player decode worker does not link {soname}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: opifex-check-opus-player.py RUNTIME PLAYER")
    check(Path(sys.argv[1]), Path(sys.argv[2]))
