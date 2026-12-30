#!/usr/bin/env python3
"""What part of a core each app gets when it has several threads.

One core, simulated, for docs/spec/columen-scheduler.md §25: threads of one
level take turns, each for its slice, and a scheduler that looks every so
often at what each of them used sets the slices. It says nothing of several
cores, of the front, or of what the kernel costs beyond a switch.

    columen-cells-shares.py [SWITCH]     microseconds of a switch, 25
"""

import collections
import random
import sys

SPAN = 40_000_000  # microseconds, as all here
SHARE = 4_000  # an app's part of a turn
LEAST = 500  # no slice is shorter
LOOK = 100_000  # how often the scheduler looks

WAYS = {
    "threads": "each thread a slice, as now",
    "count": "an app's slice divided by its threads",
    "use": "divided by its threads' use, by the largest of its own",
    "turns": "divided by its threads' turns, by the most on the core",
    "half": "the same, grows back by halves, and not from sleep",
    "kept": "as half, and the number outlasts the threads (the design)",
    "late": "the same, each look up to a quarter earlier or later",
}


def always(_now):
    return None


def never(_now):
    return SPAN


def bursts(on, off, first=0):
    """Ready for `on`, then asleep for `off`."""

    def ready(now):
        at = (now - first) % (on + off)
        return None if at < on else now + on + off - at

    return ready


def first_then_all(n):
    """The first is always ready, the others in every second look."""
    return always if n == 0 else bursts(LOOK, LOOK)


class Fresh:
    """Always ready, and every so often ended and made anew."""

    def __init__(self, life):
        self.life = life


def between_looks(margin):
    """Asleep for a little just before and after each look."""
    return bursts(LOOK - 2 * margin, 2 * margin, margin)


class Called:
    """Always ready, and each turn is longer by a call to a server."""

    def __init__(self, longer):
        self.longer = longer


def in_turn(n, of, each):
    """Of so many threads one is ready at a time, for `each`."""
    return bursts(each, each * (of - 1), n * each)


def work(length, sleep):
    """A little work, then a sleep, counted in what it has run."""
    return (length, sleep)


def busy(uses):
    """How many threads' worth of use there is: the sum by the largest."""
    top = max(uses, default=0)
    return max(1.0, sum(uses) / top) if top else 1.0


def together(turns, most):
    """How many threads were ready at a time: their turns, by those of
    the one on the core that had the most and so was ready the longest."""
    return max(1.0, sum(turns) / most) if most else 1.0


def run(way, apps, switch):
    threads = [(a, t) for a, ts in enumerate(apps) for t in ts]
    count = len(threads)
    used, seen = [0.0] * count, [0.0] * count
    left = [t[0] if isinstance(t, tuple) else 0.0 for _, t in threads]
    slices = [float(SHARE)] * count
    parts = [1.0] * len(apps)
    made = [0.0] * count
    chance = random.Random(25)
    begun = 0.0
    if way == "count":
        slices = [max(LEAST, SHARE / len(apps[a])) for a, _ in threads]
    queue = collections.deque(range(count))
    asleep = {}
    now, look = 0.0, LOOK
    while now < SPAN:
        for n in [n for n, until in asleep.items() if until <= now]:
            del asleep[n]
            queue.append(n)
        for n in range(count):
            how = threads[n][1]
            if isinstance(how, Fresh) and now - made[n] >= how.life:
                made[n] = now
                # What it used is forgotten with it, unless it is kept.
                if way not in ("kept", "late"):
                    seen[n] = used[n]
                    if way in ("use", "turns", "half"):
                        slices[n] = SHARE
        if now >= look:
            late = chance.uniform(-LOOK / 4, LOOK / 4) if way == "late" else 0.0
            begun += LOOK
            look = begun + LOOK + late
            turns = [(used[n] - seen[n]) / slices[n] for n in range(count)]
            most = max(turns)
            for a in range(len(apps)):
                mine = [n for n in range(count) if threads[n][0] == a]
                if way == "use":
                    new = busy([used[n] - seen[n] for n in mine])
                else:
                    new = together([turns[n] for n in mine], most)
                back = {"half": 2, "kept": 2, "late": 2}.get(way)
                if back and new < parts[a]:
                    # Less than one ready all the time says nothing of
                    # how many there are when it wakes.
                    awake = sum(turns[n] for n in mine) >= 0.9 * most
                    new = parts[a] - ((parts[a] - new) / back if awake else 0)
                parts[a] = new
                for n in mine:
                    seen[n] = used[n]
                    if way in ("use", "turns", "half", "kept", "late"):
                        slices[n] = max(LEAST, SHARE / new)
        if not queue:
            now = min([look, *asleep.values()])
            continue
        n = queue.popleft()
        how = threads[n][1]
        if not isinstance(how, tuple):
            until = how(now) if callable(how) else None
            if until is not None:
                asleep[n] = until
                continue
            ran = slices[n] + (how.longer if isinstance(how, Called) else 0)
            now += switch + ran
            used[n] += ran
            queue.append(n)
            continue
        ran = min(slices[n], left[n])
        now += switch + ran
        used[n] += ran
        left[n] -= ran
        if left[n] > 0:
            queue.append(n)
        else:
            left[n] = how[0]
            asleep[n] = now + how[1]
    total = [sum(used[n] for n in range(count) if threads[n][0] == a) for a in range(len(apps))]
    return [100 * t / SPAN for t in total]


LOADS = {
    "1 busy; 8 busy": [[always], [always] * 8],
    "1 busy; 1 busy and 9 that sleep": [[always], [always] + [never] * 9],
    "1 busy; 1 busy and 7 with 1 ms in 20": [[always], [always] + [work(1_000, 19_000)] * 7],
    "1 busy; 8 of which one at a time": [[always], [in_turn(n, 8, 30_000) for n in range(8)]],
    "1 busy; 8 together, 0.1 s of 0.2": [[always], [bursts(LOOK, LOOK)] * 8],
    "1; 1; 8 together, 0.1 s of 0.2": [[always], [always], [bursts(LOOK, LOOK)] * 8],
    "1; 1; 8 together, 0.1 s of 0.5": [[always], [always], [bursts(LOOK, 4 * LOOK)] * 8],
    "1; 1; 8 together, 20 ms of 40": [[always], [always], [bursts(20_000, 20_000)] * 8],
    "1; 1; 1; 1; 8 together, 0.1 s of 0.2": [[always]] * 4 + [[bursts(LOOK, LOOK)] * 8],
    "1; 1; 1; 1; 1 and 7 more, 0.1 s of 0.2": [[always]] * 4 + [[first_then_all(n) for n in range(8)]],
    "1; 1; 8 made anew every 50 ms": [[always], [always], [Fresh(50_000)] * 8],
    "1; 1; 8 asleep 1 ms around each look": [[always], [always], [between_looks(1_000)] * 8],
    "1; 1; 8 asleep 5 ms around each look": [[always], [always], [between_looks(5_000)] * 8],
    "1; 1; 8 busy, 1 calls a server, 0.5 ms": [[always], [Called(100)], [always] * 8],
    "1; 8 busy; 8 busy that call, 0.5 ms": [[always], [always] * 8, [Called(100)] * 8],
    "8 in turns; 8 in turns, no other": [[in_turn(n, 8, 30_000) for n in range(8)]] * 2,
    "2 with 1 ms in 10; 1 busy; 8 busy": [[work(1_000, 9_000)] * 2, [always], [always] * 8],
    "8 busy, 1 ms in 5 asleep; 1 busy": [[work(4_000, 1_000)] * 8, [always]],
    "3 apps of 1, 2 and 4 busy": [[always], [always] * 2, [always] * 4],
    "1 busy; 16 busy": [[always], [always] * 16],
}


def main():
    switch = float(sys.argv[1]) if len(sys.argv) > 1 else 25.0
    for way, says in WAYS.items():
        print(f"{way:8} {says}")
    print("\nparts of 100 of the core, by app")
    print(f"{'':40}" + "".join(f"{way:>15}" for way in WAYS))
    for name, apps in LOADS.items():
        cells = [" ".join(f"{p:.0f}" for p in run(way, apps, switch)) for way in WAYS]
        print(f"{name:40}" + "".join(f"{c:>15}" for c in cells))


if __name__ == "__main__":
    main()
