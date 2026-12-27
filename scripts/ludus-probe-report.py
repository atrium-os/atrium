#!/usr/bin/env python3
"""What each part of the scene pass costs, from a probing worker's lines.

    python3 scripts/ludus-probe-report.py LOG

LOG holds `probe-run N ARM us us ...` lines (docs/spec/ludus.md 9.31). How
long a run takes to settle is measured, not assumed: each frame's time is
taken as a share of the median of its run's second half, and the median of
that share over all the runs, frame by frame, says from which frame on a
run stays within 3%; what comes before is left out of every run. One
disturbed frame moves no figure. An arm's figure is the median of its runs' medians, with
the least and the greatest of them; what a part costs is the whole stage's
figure less its arm's, and is no more certain than those spreads.
Every other round of the eight arms goes backwards, so a machine that
warms through the play adds alike to all of them; only whole pairs of
rounds are read, and fewer than four rounds are refused.
"""
import re
import statistics
import sys

ARMS = ["whole", "no-sun-maps", "no-lights", "no-spot-maps", "no-formula", "no-textures", "no-encoding", "nothing"]
RUN = 20


def settled(runs):
    shares = [[t / statistics.median(times[RUN // 2:]) for t in times] for times in runs]
    typical = [statistics.median(share[i] for share in shares) for i in range(RUN)]
    late = [i for i in range(RUN) if abs(typical[i] - 1) > 0.03]
    return late[-1] + 1 if late else 0


def main():
    runs = []
    with open(sys.argv[1], encoding="utf-8", errors="replace") as log:
        for line in log:
            found = re.search(r"probe-run (\d+) ([a-z-]+)((?: \d+)*)\s*$", line)
            if found:
                times = [int(t) for t in found[3].split()]
                at = len(runs) % 16
                if int(found[1]) != len(runs) or found[2] != ARMS[min(at, 15 - at)]:
                    sys.exit(f"not a probe's run in its order: {line[:120].strip()}")
                runs.append((found[2], times))
    if runs and len(runs[-1][1]) < RUN:
        runs.pop()  # the play ended in it
    if any(len(times) != RUN for _, times in runs):
        sys.exit("a run is not whole")
    whole = runs[:len(runs) // 16 * 16]
    if len(whole) < 32:
        sys.exit(f"{len(runs)} whole runs are {len(whole) // 8} rounds in pairs, and four are the least")
    skip = settled([times for _, times in whole])
    print(f"{len(whole)} whole runs of {RUN} frames; settled after {skip} frames, left out of each")
    if skip > RUN // 2:
        sys.exit("the runs never settle: these are not figures")
    first = [statistics.median(t[skip:]) / 1000 for a, t in whole if a == "whole"]
    print("the whole stage, round by round: " + " ".join(f"{ms:.2f}" for ms in first))
    of = {arm: [statistics.median(t[skip:]) for a, t in whole if a == arm] for arm in ARMS}
    base = statistics.median(of["whole"])
    for arm in ARMS:
        mid = statistics.median(of[arm])
        print(f"{arm:13} {len(of[arm])} runs  {mid / 1000:7.2f} ms  ({min(of[arm]) / 1000:.2f} to {max(of[arm]) / 1000:.2f})"
              + ("" if arm == "whole" else f"  costs {(base - mid) / 1000:6.2f} ms"))
    print("no-formula leaves out the formula of the sun, the sky and every light: read it beside no-lights")


main()
