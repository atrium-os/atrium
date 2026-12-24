#!/usr/bin/env python3
"""Judge what reached the sound device in the Ludus sound gate (ludus.md §9.8).

    ludus-sound-verdict.py LYRA_MIX_RAW BYTES_BEFORE_THE_GAME

LYRA_MIX_RAW is lyrad's LYRA_DUMP: the exact samples it sent the device,
48 kHz stereo signed 16-bit. Everything before the given offset was played
with no game running and must be silence. After it the yard's knock, a 180 Hz
tone dying away over a quarter of a second, must be there: loud, and mostly
at 180 Hz. The last line printed is `sound ok` or `sound FAIL: why`.
"""
import math
import struct
import sys

RATE = 48000
KNOCK_HZ = 180.0
WINDOW = RATE // 10
MAX_BYTES = 256 << 20


def tone(samples, hertz):
    """Goertzel: the power of `samples` at `hertz`, per sample squared."""
    w = 2.0 * math.cos(2.0 * math.pi * hertz / RATE)
    a = b = 0.0
    for x in samples:
        a, b = x + w * a - b, a
    return (a * a + b * b - w * a * b) / (len(samples) ** 2)


def main():
    path, before = sys.argv[1], int(sys.argv[2])
    with open(path, "rb") as f:
        raw = f.read(MAX_BYTES + 1)
    if len(raw) > MAX_BYTES:
        return "the dump is too large"
    frames = len(raw) // 4
    left = struct.unpack(f"<{frames * 2}h", raw[:frames * 4])[0::2]
    start = min(before // 4, frames)
    print(f"dump: {frames} frames ({frames / RATE:.1f} s), {start} before the game")
    if start < RATE:
        return "less than a second was played before the game: no silence to compare with"
    quiet = max(abs(x) for x in left[:start])
    print(f"before the game: peak {quiet}")
    if quiet > 8:
        return f"sound before any game ran (peak {quiet})"
    after = left[start:]
    if len(after) < WINDOW:
        return "nothing was played after the game started"
    peak_at = max(range(len(after)), key=lambda i: abs(after[i]))
    peak = abs(after[peak_at])
    # The tenth of a second around the loudest sample.
    lo = max(0, min(peak_at - WINDOW // 4, len(after) - WINDOW))
    part = after[lo:lo + WINDOW]
    at_knock = tone(part, KNOCK_HZ)
    elsewhere = max(tone(part, hz) for hz in (60.0, 500.0, 1000.0, 3000.0))
    print(f"after: peak {peak} at {peak_at / RATE:.2f} s; power at {KNOCK_HZ:.0f} Hz {at_knock:.1f}, "
          f"most at 60, 500, 1000 and 3000 Hz {elsewhere:.1f}")
    if peak < 1000:
        return f"no knock: the loudest sample after the game started is {peak} of 32767"
    if at_knock < 20.0 * max(elsewhere, 1e-9):
        return "the loudest sound is not the knock's tone"
    return None


if __name__ == "__main__":
    try:
        why = main()
    except (OSError, ValueError, IndexError, struct.error) as e:
        why = str(e)
    print("sound ok" if why is None else f"sound FAIL: {why}")
