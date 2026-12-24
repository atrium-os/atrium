#!/usr/bin/env python3
"""The three songs of scripts/vm-music-check.sh, made with GStreamer for a
host without ffmpeg: "Alpha" (FLAC, 440 Hz) and "Bravo" (MP3, 660 Hz), both
44.1 kHz on "First" by "The Band", and "Charlie" (Ogg Opus, 880 Hz, 48 kHz)
on "Second". Each is 3 s of stereo sine at 1/8 full scale, as ffmpeg's
sine source makes it.

    python3 -I scripts/lib/music-songs.py OUT_DIR
"""
import sys

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst  # noqa: E402

SONGS = [
    ("alpha.flac", 440, 44100,
     'title=Alpha,artist="The Band",album=First,track-number=(uint)1,datetime=(GstDateTime)2020',
     "flacenc"),
    ("bravo.mp3", 660, 44100,
     'title=Bravo,artist="The Band",album=First,track-number=(uint)2,datetime=(GstDateTime)2020',
     "lamemp3enc target=bitrate bitrate=192 cbr=true ! xingmux ! id3v2mux"),
    ("charlie.opus", 880, 48000,
     'title=Charlie,artist="The Band",album=Second,track-number=(uint)1',
     "opusenc bitrate=96000 ! oggmux"),
]


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    out = sys.argv[1]
    Gst.init(None)
    for name, freq, rate, tags, enc in SONGS:
        # 300 buffers of 10 ms: exactly 3 s.
        p = Gst.parse_launch(
            f"audiotestsrc wave=sine freq={freq} volume=0.125 samplesperbuffer={rate // 100} num-buffers=300 ! "
            f"audio/x-raw,rate={rate},channels=2 ! taginject name=t ! {enc} ! filesink name=f")
        p.get_by_name("t").set_property("tags", tags)
        p.get_by_name("f").set_property("location", f"{out}/{name}")
        p.set_state(Gst.State.PLAYING)
        m = p.get_bus().timed_pop_filtered(30 * Gst.SECOND, Gst.MessageType.EOS | Gst.MessageType.ERROR)
        p.set_state(Gst.State.NULL)
        if m is None:
            sys.exit(f"{name}: timed out")
        if m.type != Gst.MessageType.EOS:
            sys.exit(f"{name}: {m.parse_error()[0].message}")


if __name__ == "__main__":
    main()
