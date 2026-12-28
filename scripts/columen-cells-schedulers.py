#!/usr/bin/env python3
"""How long a key waits beside busy threads under several ways to schedule.

One core, simulated, for docs/spec/columen-scheduler.md §20. It says nothing
of several cores or of what a kernel costs beyond a switch. "Turns" is held
against what Columen measured first.

    columen-cells-schedulers.py [SWITCH]     microseconds of a switch, 10
"""

import random
import sys

SPAN = 60_000_000  # microseconds, as all here
SLICE = 4_000
BUDGET, PERIOD = 1_000, 10_000  # of the level above
ASKED = 1_000  # what a key's thread asks EEVDF for at a time
SLEEP = (7_000, 23_000)

WAYS = {
    "turns": "turns, as now",
    "held": "a level above, held when its budget is used",
    "falls": "a level above, one of the others when it is used",
    "all": "each has a little time above, by its weight",
    "virtual": "least virtual time first (CFS, Laminar as meant)",
    "eevdf": "EEVDF, the key's thread asks for 1 ms at a time",
}


class Thread:
    def __init__(self, weight, work=None):
        self.weight, self.work = weight, work
        self.ran = 0.0
        self.virtual = self.deadline = 0.0
        # Of the level above: used in the period that began then.
        self.used, self.began = 0.0, 0.0
        # What is left of a slice that was cut short.
        self.rest = 0.0
        self.seen, self.longest = 0.0, 0.0
        self.left, self.due, self.waits = 0.0, 0.0, False
        self.started, self.done = [], []


class Core:
    def __init__(self, way, weights, work, slice_, switch):
        self.way, self.slice, self.switch = way, slice_, switch
        self.random = random.Random(1)
        self.busy = [Thread(weight) for weight in weights]
        self.key = Thread(1, work)
        self.key.due = self.random.uniform(*SLEEP)
        self.queue = list(self.busy)
        self.now = self.floor = 0.0
        self.last, self.switches = None, 0

    def arrive(self):
        key = self.key
        if key in self.queue or key.due > self.now:
            return
        key.left, key.waits = key.work, True
        # Credit for having slept: a slice at most, or none.
        credit = self.slice if self.way == "virtual" else 0
        key.virtual = max(key.virtual, self.floor - credit)
        key.deadline = key.virtual + ASKED
        self.queue.append(key)

    def budget(self, thread):
        """What it has left above the others."""
        if self.way == "all":
            most = BUDGET * thread.weight
        elif self.way in ("held", "falls") and thread is self.key:
            most = BUDGET
        else:
            return 0.0
        if self.now - thread.began >= PERIOD:
            thread.began, thread.used = self.now, 0.0
        return max(0.0, most - thread.used)

    def pick(self):
        ready = [t for t in self.queue if self.way != "held" or t is not self.key or self.budget(t)]
        if self.way == "virtual":
            return min(ready, key=lambda t: t.virtual)
        if self.way == "eevdf":
            together = sum(t.weight for t in ready)
            middle = sum(t.virtual * t.weight for t in ready) / together
            owed = [t for t in ready if t.virtual <= middle + 1e-6]
            for thread in owed:
                if thread.deadline <= thread.virtual:
                    asks = ASKED if thread is self.key else self.slice
                    thread.deadline = thread.virtual + asks / thread.weight
            return min(owed, key=lambda t: t.deadline)
        return next((t for t in ready if self.budget(t)), ready[0])

    def step(self):
        self.arrive()
        thread, key = self.pick(), self.key
        if thread is not self.last:
            self.now += self.switch
            self.switches += 1
            self.last = thread
        if thread.waits:
            thread.started.append(self.now - thread.due)
            thread.waits = False
        thread.longest = max(thread.longest, self.now - thread.seen)

        above = self.budget(thread)
        if self.way == "eevdf":
            long = max(1.0, (thread.deadline - thread.virtual) * thread.weight)
        else:
            long = self.slice * (1 if self.way == "virtual" else thread.weight)
        long = min(above or long, thread.rest or long)
        run = min(long, thread.left) if thread is key else long
        # One that wakes stops what is not above, but for turns.
        cut = self.way != "turns" and not above and key not in self.queue
        cut = cut and key.due < self.now + run
        if cut:
            run = max(0.0, key.due - self.now)

        self.now += run
        thread.ran += run
        thread.virtual += run / thread.weight
        thread.seen = self.now
        thread.used += run if above else 0
        self.floor = max(self.floor, min(t.virtual for t in self.queue))
        if thread is key:
            key.left -= run
            if key.left <= 1e-6:
                self.queue.remove(key)
                key.done.append(self.now - key.due)
                key.due = self.now + self.random.uniform(*SLEEP)
                return
        thread.rest = long - run if cut else 0.0
        if not thread.rest:
            self.arrive()
            self.queue.remove(thread)
            self.queue.append(thread)

    def run(self):
        while self.now < SPAN:
            self.step()
        return self


def late(waits):
    """The middle and the 99th of 100, in milliseconds."""
    waits = sorted(waits)
    return tuple(waits[int(len(waits) * part)] / 1000 for part in (0.5, 0.99))


def main():
    switch = float(sys.argv[1]) if len(sys.argv) > 1 else 10.0
    print("Turns, held against the first long run on a machine (switch 48 us):")
    for millis, seen in ((1, "1.58 2.11"), (2, "3.07 4.10"), (4, "6.14 8.09")):
        core = Core("turns", (1, 1), 200, millis * 1000, 48.0).run()
        middle, most = late(core.key.started)
        print(f"  slices of {millis} ms: {middle:.2f} {most:.2f}, measured {seen}")
    print(f"\nA switch takes {switch:g} us, a slice {SLICE / 1000:g} ms for each weight.")
    print("Until the key's thread runs, and until its work is done: middle and 99th, ms.")
    for work in (200, 3_000):
        for weights in ((1, 1), (1, 2, 4), (1,) * 8):
            print(f"\nwork of {work / 1000:g} ms beside busy threads of weights {weights}")
            for way, what in WAYS.items():
                core = Core(way, weights, work, SLICE, switch).run()
                together = sum(t.ran for t in core.busy)
                off = max(
                    abs(t.ran / together - t.weight / sum(weights)) for t in core.busy
                )
                start, done = late(core.key.started), late(core.key.done)
                print(
                    f"  {what:49} runs {start[0]:5.2f} {start[1]:5.2f}"
                    f"  done {done[0]:5.2f} {done[1]:5.2f}"
                    f"  weights off by {off * 100:.1f} of 100"
                    f"  busy waits {max(t.longest for t in core.busy) / 1000:.0f} at most"
                )


if __name__ == "__main__":
    main()
