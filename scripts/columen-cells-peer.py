#!/usr/bin/env python3
"""The peer at the other end of the cable in the cells' boot test
(docs/spec/columen-network.md section 8).

Usage: columen-cells-peer.py PORTS SAID

It takes two free UDP ports, writes them to PORTS as "card peer", and then
answers each frame that asks for it, as `network` in
columen/cells/supervisor/src/trial.rs says. Between these it sends frames of
its own: of 14 bytes, which is the shortest there is, of 1519 and of 1600,
which no card may bring, and now and then more at once than the card has
room for. When it is told to end it writes to SAID what it saw.
"""
import os
import signal
import socket
import struct
import sys

CARD = bytes([0x02, 0x43, 0x4F, 0x4C, 0x00, 0x01])
PEER = bytes([0x02, 0x43, 0x4F, 0x4C, 0x00, 0x02])
PROTOCOL = b"\x88\xb5"
ASK, ANSWER, OWN = 1, 2, 3
FIRST = 24
TO_CARD = CARD + PEER + PROTOCOL
# No boot is as long as this, in seconds: nobody is left behind.
LONGEST = 3600


def rest(number, length):
    return bytes(((number * 31 + at * 7) ^ at >> 8) & 0xFF for at in range(FIRST, length))


def frame(kind, number, more):
    return TO_CARD + struct.pack("<BBQ", kind, 0, number) + more


class Peer:
    def __init__(self):
        self.asked = self.wrong = self.own = 0
        self.lengths = set()

    def answers(self, data):
        """What goes back for this one, the answer first."""
        good = len(data) >= FIRST and data[:14] == PEER + CARD + PROTOCOL
        kind, zero, number = struct.unpack("<BBQ", data[14:FIRST]) if good else (0, 0, 0)
        more = data[FIRST:]
        if not good or (kind, zero) != (ASK, 0) or more != rest(number, len(data)):
            self.wrong += 1
            return []
        self.asked += 1
        self.lengths.add(len(data))
        out = [frame(ANSWER, number, bytes(b ^ 0xFF for b in more))]
        if self.asked % 8 == 0:
            self.own += 1
            out += [TO_CARD, TO_CARD + bytes(1519 - 14), TO_CARD + bytes(1600 - 14)]
            out.append(frame(OWN, self.own, rest(self.own, FIRST + self.own % 1495)))
        if self.asked % 128 == 0:
            out += [frame(OWN, n, rest(n, 60)) for n in range(100)]
        return out


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    peer = Peer()

    def end(*_):
        with open(sys.argv[2], "w") as to:
            print(
                f"asked {peer.asked}; wrong {peer.wrong}; "
                f"lengths {min(peer.lengths, default=0)}-{max(peer.lengths, default=0)}",
                file=to,
            )
        os._exit(0)

    signal.signal(signal.SIGTERM, end)
    signal.signal(signal.SIGALRM, end)
    signal.alarm(LONGEST)
    own = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    own.bind(("127.0.0.1", 0))
    # Free now, and taken by the machine in a moment.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as other:
        other.bind(("127.0.0.1", 0))
        card = other.getsockname()
    new = sys.argv[1] + ".new"
    with open(new, "w") as to:
        print(card[1], own.getsockname()[1], file=to)
    os.rename(new, sys.argv[1])
    while True:
        try:
            data, source = own.recvfrom(65536)
            if source != card:
                continue
            for out in peer.answers(data):
                own.sendto(out, card)
        except ConnectionError:
            # Nobody is there, or no longer.
            continue


if __name__ == "__main__":
    main()
