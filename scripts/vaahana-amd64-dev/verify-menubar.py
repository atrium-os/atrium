#!/usr/bin/env python3
"""Verify Forum's top bar on both Fenestra desktop captures at 1x scale."""
import io
from pathlib import Path
import re
import subprocess
import sys

from PIL import Image, ImageChops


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
    for lo, hi in [(0, w//4), (w//4, 3*w//4), (3*w//4, w)]:
        edges = ImageChops.difference(grey.crop((lo+1, 0, hi, h)),
                                      grey.crop((lo, 0, hi-1, h)))
        counts.append(sum(edges.histogram()[24:]))
    buf = io.BytesIO()
    grey.resize((3*w, 3*h)).save(buf, format="PNG")
    read = subprocess.run(["tesseract", "stdin", "stdout", "--psm", "11"],
                          input=buf.getvalue(), stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, check=True).stdout.decode()
    output.with_suffix(".txt").write_text(read)
    labels = {word for word in ("atrium", "atelier")
              if re.search(r"\b" + word + r"\b", read, re.IGNORECASE)}
    print(f"{path}: labels {sorted(labels)}, ink edges left/center/right {counts}")
    return len(labels) == 2 and min(counts) >= 20


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: verify-menubar.py <viewer evidence directory>")
    folder = Path(sys.argv[1])
    checks = [check_frame(folder / arm / "desktop.png", folder / f"{arm}-menubar")
              for arm in ("before", "after")]
    return 0 if all(checks) else 1


if __name__ == "__main__":
    sys.exit(main())
