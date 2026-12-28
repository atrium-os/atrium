#!/usr/bin/env python3
"""When a thread with two SchedContexts should go back to its first.

One core, simulated, for docs/spec/columen-scheduler.md §22: a thread that has
a little time a level above the others, and an ordinary turn among them when
that is used up. The time above is filled every period. Either the thread goes
back to it at that moment, wherever it is, or only when it next becomes ready
after a wait.

    columen-cells-second.py [SWITCH]     microseconds of a switch, 10
"""

import random
import sys

SPAN = 60_000_000  # microseconds, as all here
SLICE = 4_000
FIRST, PERIOD = 1_000, 10_000
SLEEP = (7_000, 23_000)

RULES = {
    "none": "no first, an ordinary thread",
    "filled": "back when it is filled",
    "wake": "back when it next becomes ready",
}


class Thread:
    def __init__(self):
        self.second = SLICE  # left of its turn
        self.ran = 0.0


class Core:
    def __init__(self, rule, above, others, work, switch):
        """`above`: whether the first is a level above, or among the others.
        `work`: how much for each wake, or None for a thread that never waits."""
        self.rule, self.above, self.work, self.switch = rule, above, work, switch
        self.random = random.Random(1)
        self.others = [Thread() for _ in range(others)]
        self.pair = Thread()
        self.queue = list(self.others)
        self.now = 0.0
        self.on_first, self.first, self.filled = False, FIRST, 0.0
        self.ready, self.due, self.left = False, 0.0, 0.0
        self.seen, self.longest, self.done = 0.0, 0.0, []
        self.last = None

    def wake(self):
        """The pair's thread becomes ready."""
        self.ready, self.left = True, self.work or float("inf")
        if self.rule != "none":
            if self.now >= self.filled:
                self.first, self.filled = FIRST, self.now + PERIOD
            self.on_first = self.first > 0
        self.queue.append(self.pair)

    def back(self):
        """The first is filled while the thread is ready on the second."""
        self.first, self.filled = FIRST, self.now + PERIOD
        self.on_first = True
        self.queue.remove(self.pair)
        self.queue.append(self.pair)

    def events(self):
        if not self.ready and self.due <= self.now:
            self.wake()
        if self.rule == "filled" and self.ready and not self.on_first and self.filled <= self.now:
            self.back()

    def next_event(self):
        if not self.ready:
            return self.due
        if self.rule == "filled" and not self.on_first:
            return self.filled
        return float("inf")

    def run(self):
        pair = self.pair
        while self.now < SPAN:
            self.events()
            first = self.on_first and self.ready
            thread = pair if first and self.above else self.queue[0]
            if thread is not self.last:
                self.now += self.switch
                self.last = thread
            first = first and thread is pair
            long = self.first if first else thread.second
            if thread is pair:
                self.longest = max(self.longest, self.now - self.seen)
                long = min(long, self.left)
            run = max(0.0, min(long, self.next_event() - self.now))
            self.now += run
            thread.ran += run
            if first:
                self.first -= run
            else:
                thread.second -= run
            if thread is pair:
                self.seen = self.now
                self.left -= run
                if self.left <= 1e-6:
                    self.ready = self.on_first = False
                    self.queue.remove(pair)
                    self.done.append(self.now - self.due)
                    self.due = self.now + self.random.uniform(*SLEEP)
                    self.seen = self.due
            if first and self.first <= 1e-6:
                self.first, self.on_first = 0.0, False
                if self.ready:
                    self.queue.remove(pair)
                    self.queue.append(pair)
            elif thread.second <= 1e-6:
                thread.second = SLICE
                if thread in self.queue:
                    self.queue.remove(thread)
                    self.queue.append(thread)
        return self


def main():
    switch = float(sys.argv[1]) if len(sys.argv) > 1 else 10.0
    print(f"Slices of {SLICE / 1000:g} ms, {FIRST / 1000:g} ms in {PERIOD / 1000:g} above, a switch {switch:g} us.")
    for above in (True, False):
        print(f"\nThe first is {'a level above' if above else 'at the level of the others'}.")
        for others in (1, 2, 3, 8):
            print(f" beside {others} busy")
            for rule, what in RULES.items():
                busy = Core(rule, above, others, None, switch).run()
                short, long = (Core(rule, above, others, w, switch).run() for w in (200, 3_000))
                fair = 100 / (others + 1)
                late = [sorted(c.done)[int(len(c.done) * 0.99)] / 1000 for c in (short, long)]
                print(
                    f"  {what:32} never waits: {busy.pair.ran / busy.now * 100:5.1f} of 100"
                    f" (fair {fair:4.1f}), waits {busy.longest / 1000:5.1f} at most;"
                    f" 0.2 ms done {late[0]:5.1f}, 3 ms done {late[1]:5.1f}"
                )


if __name__ == "__main__":
    main()
