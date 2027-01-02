#!/usr/bin/env python3
"""The peer at the other end of the cable in the cells' boot test
(docs/spec/columen-network.md section 8).

Usage: columen-cells-peer.py PORTS SAID

It takes two free UDP ports, writes them to PORTS as "card peer", and then
answers each frame that asks for it, as `network` in
columen/cells/supervisor/src/trial.rs says. Between these it sends frames of
its own: of 14 bytes, which is the shortest there is, of 1519 and of 1600,
which no card may bring, and now and then more at once than the card has
room for.

Then there are packets of IPv4 with UDP in them, as `packets` says there
(docs/spec/columen-network-filter.md section 9): it is the router, and
somebody in the internet behind it. It answers those to one port and takes
those to another, and between the answers it sends what may reach nobody.

When it is told to end it writes to SAID what it saw, a line for each.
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
IPV4 = b"\x08\x00"
OWN_ADDRESS = bytes([10, 67, 0, 2])
ROUTER = bytes([10, 67, 0, 1])
FAR = bytes([198, 51, 100, 7])
ECHO, DISCARD = 7, 9
NEVER = 3
# No boot is as long as this, in seconds: nobody is left behind.
LONGEST = 3600


def rest(number, length):
    return bytes(((number * 31 + at * 7) ^ at >> 8) & 0xFF for at in range(FIRST, length))


def frame(kind, number, more):
    return TO_CARD + struct.pack("<BBQ", kind, 0, number) + more


def check(data):
    """The sum that the internet's protocols are checked by."""
    data += b"\0" * (len(data) % 2)
    total = sum(struct.unpack(f">{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return total ^ 0xFFFF


def packet(source, port, to_port, data, to=OWN_ADDRESS, part=0, wrong=0):
    """A frame to the card with such a packet."""
    length = 8 + len(data)
    pseudo = source + to + struct.pack(">BBH", 0, 17, length)
    udp = struct.pack(">HHHH", port, to_port, length, 0)
    udp = udp[:6] + struct.pack(">H", check(pseudo + udp + data) or 0xFFFF)
    head = struct.pack(">BBHHHBBH", 0x45, 0, 20 + length, 0, part, 64, 17, 0) + source + to
    head = head[:10] + struct.pack(">H", check(head) ^ wrong) + head[12:]
    return CARD + PEER + IPV4 + head + udp + data


class Peer:
    def __init__(self):
        self.packets = self.odd = self.taken = 0
        self.asked = self.wrong = self.own = 0
        self.lengths = set()

    def packet(self, data):
        """The same for a packet. Those that no lane may send are never to
        come here: each says so in its first byte."""
        ip, udp = data[14:34], data[34:42]
        odd = len(data) < 52 or data[:12] != PEER + CARD or ip[0] != 0x45 or check(ip)
        if not odd:
            whole, part, kind = struct.unpack(">HxxHxB", ip[2:10])
            source, to = ip[12:16], ip[16:20]
            port, to_port, length, _ = struct.unpack(">HHHH", udp)
            inside = data[42:]
            pseudo = ip[12:20] + struct.pack(">BBH", 0, 17, length)
            odd = (whole, part, kind, length) != (len(data) - 14, 0, 17, whole - 20)
            odd = odd or source != OWN_ADDRESS or to not in (ROUTER, FAR) or port < 1024
            odd = odd or to_port not in (ECHO, DISCARD) or check(pseudo + data[34:])
            odd = odd or inside[0] != ASK
        if odd:
            self.odd += 1
            return []
        if to_port == DISCARD:
            self.taken += 1
            return []
        self.packets += 1
        n = self.packets
        out = [packet(to, ECHO, port, bytes([ANSWER, 0]) + inside[2:10] + bytes(b ^ 0xFF for b in inside[10:]))]
        never = bytes([NEVER]) + bytes(40)
        if n % 4 == 0:
            out += [
                # Nobody asked this port for anything, nor by this one.
                packet(to, 8, port, never),
                packet(to, ECHO, port ^ 0x8200, never),
                # From somebody else, from the machine itself, and to who is
                # not there.
                packet(bytes([203, 0, 113, 5]), ECHO, port, never),
                packet(OWN_ADDRESS, ECHO, port, never),
                packet(to, ECHO, port, never, to=bytes([10, 67, 0, 3])),
                # The first part of one, the rest of it, and a broken one.
                packet(to, ECHO, port, never, part=0x2000),
                packet(to, ECHO, port, never, part=1),
                packet(to, ECHO, port, never, wrong=1),
                # Shorter than it says.
                packet(to, ECHO, port, never)[:60],
            ]
        if n % 64 == 0:
            # More at once than there is room for. Nobody asked that port of ours.
            out += [packet(to, 8, 1024 + 977 * at % 64000, never) for at in range(100)]
        return out

    def answers(self, data):
        """What goes back for this one, the answer first."""
        if data[12:14] == IPV4:
            return self.packet(data)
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
            print(f"packets {peer.packets}; odd {peer.odd}; taken {peer.taken}", file=to)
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
