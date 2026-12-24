#!/usr/bin/env python3
"""Tones in lyrad's dump (LYRA_DUMP: the exact i16 samples sent to the
device), for the Music VM check.

    music-tones.py DUMP LYRAD_LOG FROM_BYTE [TO_BYTE]

lyrad's log says at which dump frame the device opened and at what mix rate
and channel count ("OSS device open (...); mixing at R Hz from dump frame N");
the dump is split there, so a song played at the wrong rate shows as the
wrong pitch. Each channel of each 50 ms window is a tone only when its pitch
(from the first and last rising zero crossing, interpolated) is within 3% of
440 (A), 660 (B) or 880 (C) Hz; a window that is louder than the floor but
off-pitch is "?", one under the floor is "-".

Prints one line per channel, "L: A59 B60 -12 C61", then a line "loud N" (the
count of samples above the floor), then "frames N" (the frames read).

    music-tones.py --judge DUMP LYRAD_LOG FROM_BYTE

judges the queue Alpha, Bravo, Charlie instead, one "PASS name: ..." or
"FAIL name: ..." line per check: the same order A, B, C on both channels; each
song in tune (90% of the windows from its first to its last are its tone);
each 3 s song whole (A 55-62 windows, B and C 55-64 for MP3 and Opus
padding); Alpha straight into Bravo (no silent window between, at most one
"?" at the seam).
"""
import array
import re
import sys

FLOOR = 1000
TONES = (("A", 440.0), ("B", 660.0), ("C", 880.0))
TOLERANCE = 0.03


def segments(log, end_frame):
    """[(first frame, rate, channels)] of the dump, from lyrad's log."""
    out = []
    pat = re.compile(r"OSS device open \(\d+ Hz, (\d+) ch, [^)]*\); mixing at (\d+) Hz from dump frame (\d+)")
    with open(log, errors="replace") as f:
        for line in f:
            m = pat.search(line)
            if m:
                out.append((int(m.group(3)), int(m.group(2)), int(m.group(1))))
    if not out:
        sys.exit("music-tones: no 'mixing at ... from dump frame' line in lyrad's log")
    return [s for s in out if s[0] <= end_frame]


def pitch(w, rate):
    ups = []
    for j in range(1, len(w)):
        a, b = w[j - 1], w[j]
        if a < 0 <= b:
            ups.append(j - 1 + (-a) / (b - a))
    if len(ups) < 3:
        return None
    return (len(ups) - 1) * rate / (ups[-1] - ups[0])


def window(w, rate):
    if max(abs(v) for v in w) <= FLOOR:
        return "-"
    f = pitch(w, rate)
    if f is None:
        return "?"
    for name, hz in TONES:
        if abs(f - hz) <= hz * TOLERANCE:
            return name
    return "?"


def runs(marks):
    out = []
    for c in marks:
        if out and out[-1][0] == c:
            out[-1][1] += 1
        else:
            out.append([c, 1])
    while out and out[0][0] == "-":
        out.pop(0)
    while out and out[-1][0] == "-":
        out.pop()
    return " ".join(f"{c}{n}" for c, n in out)


def judge(marks):
    out = []
    def say(ok, name, why):
        out.append(f"{'PASS' if ok else 'FAIL'} {name}: {why}")
    seqs = {}
    for ch, m in marks.items():
        seq = []
        rl = []
        for c in m:
            if rl and rl[-1][0] == c:
                rl[-1][1] += 1
            else:
                rl.append([c, 1])
        for c, n in rl:
            if c in "ABC" and (not seq or seq[-1] != c):
                seq.append(c)
            elif c == "?" and n > 2:
                seq.append("?")
        seqs[ch] = "".join(seq)
    say(seqs["L"] == "ABC" and seqs["R"] == "ABC", "order", f"left {seqs['L'] or 'none'}, right {seqs['R'] or 'none'}")
    tune, whole = [], []
    for ch, m in marks.items():
        for t, lo, hi in (("A", 55, 62), ("B", 55, 64), ("C", 55, 64)):
            at = [i for i, c in enumerate(m) if c == t]
            if not at:
                tune.append(f"{ch}{t} none"); whole.append(f"{ch}{t}0")
                continue
            span = at[-1] - at[0] + 1
            if len(at) < 0.9 * span:
                tune.append(f"{ch}{t} {len(at)}/{span}")
            if not lo <= len(at) <= hi:
                whole.append(f"{ch}{t}{len(at)}")
    say(not tune, "in tune", "every song within 3% on both channels" if not tune else "off: " + ", ".join(tune))
    say(not whole, "whole", "A, B, C each about 3 s" if not whole else "lengths (50 ms windows): " + ", ".join(whole))
    seam = []
    for ch, m in marks.items():
        a = [i for i, c in enumerate(m) if c == "A"]
        b = [i for i, c in enumerate(m) if c == "B"]
        if not a or not b or b[0] < a[-1]:
            seam.append(f"{ch} no A then B"); continue
        mid = m[a[-1] + 1:b[0]]
        if "-" in mid or mid.count("?") > 1:
            seam.append(f"{ch} [{''.join(mid)}]")
    say(not seam, "gapless", "Alpha into Bravo with no silent window" if not seam else "; ".join(seam))
    return out


def main():
    judging = sys.argv[1] == "--judge"
    if judging:
        del sys.argv[1]
    dump, log, start = sys.argv[1], sys.argv[2], int(sys.argv[3])
    raw = open(dump, "rb").read()
    end = int(sys.argv[4]) if len(sys.argv) > 4 else len(raw)
    # Frame offsets in bytes, segment by segment (a channel change changes
    # the frame size).
    segs = segments(log, 1 << 62)
    bounds = []
    byte = 0
    for i, (frame, rate, ch) in enumerate(segs):
        if i:
            pf, _, pch = segs[i - 1]
            byte += (frame - pf) * pch * 2
        bounds.append((byte, rate, ch))
    marks = {"L": [], "R": []}
    loud = 0
    frames = 0
    for i, (b0, rate, ch) in enumerate(bounds):
        b1 = bounds[i + 1][0] if i + 1 < len(bounds) else len(raw)
        lo, hi = max(b0, start), min(b1, end)
        if hi <= lo:
            continue
        lo += (lo - b0) % (ch * 2) and (ch * 2 - (lo - b0) % (ch * 2))
        a = array.array("h")
        a.frombytes(raw[lo:hi - (hi - lo) % (ch * 2)])
        loud += sum(1 for v in a if abs(v) > FLOOR)
        n = len(a) // ch
        frames += n
        win = rate // 20
        for name, c in (("L", 0), ("R", min(1, ch - 1))):
            chan = a[c::ch]
            for k in range(0, n - win + 1, win):
                marks[name].append(window(chan[k:k + win], rate))
    if judging:
        print("tones L:", runs(marks["L"]), "| R:", runs(marks["R"]))
        for line in judge(marks):
            print(line)
        return
    print("L:", runs(marks["L"]))
    print("R:", runs(marks["R"]))
    print("loud", loud)
    print("frames", frames)


main()
