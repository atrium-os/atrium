#!/usr/bin/env python3
"""Verify Forum's top bar on both Fenestra desktop captures at 1x scale."""
import io
from pathlib import Path
import re
import subprocess
import sys

from PIL import Image, ImageChops


def recognize(image, args):
    buf = io.BytesIO()
    image.save(buf, format="PNG")
    return subprocess.run(["tesseract", "stdin", "stdout", *args], input=buf.getvalue(),
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True).stdout.decode()


def check_frame(path, output):
    with Image.open(path) as desktop:
        # The native trusted strip occupies the first 24 rows. Forum owns the
        # next 38. Window toolbars and wallpaper below it cannot satisfy this.
        bar = desktop.convert("RGB").crop((0, 24, desktop.width, 62))
    bar.save(output.with_suffix(".png"))
    grey = bar.convert("L")
    w, h = bar.size
    # Count horizontal ink edges in three regions. A flat or striped surface
    # and an app window with a single border do not draw the brand and clock.
    counts = []
    for lo, hi in [(0, w//4), (w//4, 3*w//4), (3*w//4, w-70)]:
        edges = ImageChops.difference(grey.crop((lo+1, 0, hi, h)),
                                      grey.crop((lo, 0, hi-1, h)))
        counts.append(sum(edges.histogram()[24:]))
    read = recognize(grey.resize((3*w, 3*h)), ["--psm", "11"])
    clock = grey.crop((w-68, 2, w-5, 23)).resize((315, 105))
    clock_read = recognize(clock, ["--psm", "7", "-c", "tessedit_char_whitelist=0123456789:"]).strip()
    output.with_suffix(".txt").write_text(f"{read}\nClock: {clock_read}\n")
    labels = {word for word in ("atrium", "atelier")
              if re.search(r"\b" + word + r"\b", read, re.IGNORECASE)}
    print(f"{path}: labels {sorted(labels)}, clock {clock_read!r}, ink edges brand/workspace/controls {counts}")
    return (len(labels) == 2 and min(counts) >= 20 and
            re.fullmatch(r"(?:[01]\d|2[0-3])[ \t]*:[ \t]*[0-5]\d", clock_read) is not None)


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: verify-menubar.py <viewer evidence directory>")
    folder = Path(sys.argv[1])
    checks = [check_frame(folder / arm / "desktop.png", folder / f"{arm}-menubar")
              for arm in ("before", "after")]
    return 0 if all(checks) else 1


if __name__ == "__main__":
    sys.exit(main())
