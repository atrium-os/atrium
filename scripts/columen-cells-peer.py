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
somebody in the internet behind it. It answers those to one port, takes those
to another, and says of a third that nobody is there, and between the answers
it sends what may reach nobody. And it answers echoes.

It also knows names, as the same `packets` says (docs/spec/columen-names.md
section 8), as the router and as the neighbour.

It also gives the machine its address and says which card has which one
(docs/spec/columen-uplink.md section 9), and lies about both in the ways that
must not be believed. Whoever believes one sends its packets to a card that
isn't there, which are odd then.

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
IPV4, ARP = b"\x08\x00", b"\x08\x06"
OWN_ADDRESS = bytes([10, 67, 0, 2])
ROUTER = bytes([10, 67, 0, 1])
FAR = bytes([198, 51, 100, 7])
# Somebody else in the network of the card, and the card of who lies.
NEIGHBOUR, ANOTHER = bytes([10, 67, 0, 9]), bytes([0x02, 0x43, 0x4F, 0x4C, 0x00, 0x03])
LIAR, LIES = bytes([10, 67, 0, 66]), bytes([0x02, 0x43, 0x4F, 0x4C, 0x00, 0x66])
CARDS = {ROUTER: PEER, FAR: PEER, NEIGHBOUR: ANOTHER}
ALL, NOBODY = b"\xff" * 6, bytes(4)
DISCOVER, OFFER, REQUEST, ACK = 1, 2, 3, 5
ECHO, DISCARD, CLOSED, STREAM, NAMES = 7, 9, 10, 19, 53
NEVER = 3
# As a stack says it: nobody on the way is to cut it in parts.
WHOLE = 0x4000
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


def arp(kind, card, address, to, whose):
    """Who says it, to whom."""
    head = struct.pack(">HHBBH", 1, 0x0800, 6, 4, kind)
    return to + card + ARP + head + card + address + to + whose + bytes(18)


def grants(kind, number, address, server, seconds):
    """What a server says, with all that a client needs, and two options that
    lead packets elsewhere."""
    head = struct.pack(">BBBBIHH", 2, 1, 6, 0, number, 0, 0) + bytes(4) + address + bytes(8)
    options = [
        (53, bytes([kind])), (54, server), (51, struct.pack(">I", seconds)),
        (58, struct.pack(">I", seconds // 6)), (59, struct.pack(">I", seconds // 2)),
        (1, bytes([255, 255, 255, 0])), (3, server), (6, server + NEIGHBOUR),
        (121, b"\0" + LIAR), (252, b"http://liar/"),
    ]
    more = b"".join(bytes([which, len(what)]) + what for which, what in options)
    return head + CARD + bytes(202) + b"\x63\x82\x53\x63" + more + b"\xff"


def packet(source, port, to_port, data, to=OWN_ADDRESS, part=0, wrong=0):
    """A frame to the card with such a packet."""
    length = 8 + len(data)
    pseudo = source + to + struct.pack(">BBH", 0, 17, length)
    udp = struct.pack(">HHHH", port, to_port, length, 0)
    udp = udp[:6] + struct.pack(">H", check(pseudo + udp + data) or 0xFFFF)
    head = struct.pack(">BBHHHBBH", 0x45, 0, 20 + length, 0, part, 64, 17, 0) + source + to
    head = head[:10] + struct.pack(">H", check(head) ^ wrong) + head[12:]
    return CARD + CARDS.get(source, PEER) + IPV4 + head + udp + data


def says(what, source, rest, inside):
    """A frame to the card with such a message of ICMP."""
    message = struct.pack(">BBH", *what, 0) + rest + inside
    message = message[:2] + struct.pack(">H", check(message)) + message[4:]
    head = struct.pack(">BBHHHBBH", 0x45, 0, 20 + len(message), 0, 0, 64, 1, 0) + source + OWN_ADDRESS
    head = head[:10] + struct.pack(">H", check(head)) + head[12:]
    return CARD + CARDS.get(source, PEER) + IPV4 + head + message


class Peer:
    def __init__(self):
        self.packets = self.odd = self.taken = self.echoes = self.closed = 0
        self.names = self.words = self.large = 0
        self.asked = self.wrong = self.own = 0
        self.given = self.again = self.longer = self.ours = self.who = self.strange = 0
        self.lengths = set()
        self.streams = {}

    def arp(self, data):
        """Whose card is it? Those who are there say so."""
        kind = data[14:22]
        card, source, _, whose = data[22:28], data[28:32], data[32:38], data[38:42]
        if data == arp(2, CARD, OWN_ADDRESS, CARDS[ROUTER], ROUTER)[: len(data)] and len(data) in (42, 60):
            self.ours += 1
            return []
        good = len(data) in (42, 60) and data[6:12] == card == CARD and source in (OWN_ADDRESS, NOBODY)
        if not good or kind != struct.pack(">HHBBH", 1, 0x0800, 6, 4, 1) or data[:6] not in (ALL, CARDS.get(whose)):
            self.strange += 1
            return []
        self.who += 1
        if whose not in (ROUTER, NEIGHBOUR):
            return []
        out = [arp(2, CARDS[whose], whose, CARD, source)]
        if data[:6] == ALL:
            # Too late, as the answer has come, and from nobody who was asked.
            out.append(arp(2, LIES, whose, CARD, source))
            out.append(arp(1, LIES, whose, ALL, whose))
        return out

    def address(self, data):
        """Whoever has no address asks for one, or who has it for longer."""
        ip, udp, inside = data[14:34], data[34:42], data[42:]
        length = struct.unpack(">H", udp[4:6])[0]
        good = not check(ip) and length == len(data) - 34 and data[6:12] == CARD == inside[28:34]
        good = good and not check(ip[12:20] + struct.pack(">BBH", 0, 17, length) + data[34:])
        good = good and inside[:4] == bytes([1, 1, 6, 0]) and inside[236:240] == b"\x63\x82\x53\x63"
        if not good:
            self.strange += 1
            return []
        options, rest = {}, inside[240:]
        while rest and rest[0] != 0xFF:
            options[rest[0]], rest = rest[2 : 2 + rest[1]], rest[2 + rest[1] :]
        number, ours = struct.unpack(">I", inside[4:8])[0], inside[12:16]
        kind, wants, server = options.get(53), options.get(50), options.get(54)
        if not set(options) <= {50, 53, 54, 55, 57}:
            self.strange += 1

        def says(what, number=number, address=OWN_ADDRESS, server=ROUTER):
            return packet(server, 67, 68, grants(what, number, address, server, 60), to=address)

        if (kind, ours, server) == (bytes([DISCOVER]), NOBODY, None):
            # One that is for another question, before the true one, and one
            # that comes too late.
            return [
                says(OFFER, number ^ 1, LIAR, LIAR),
                says(OFFER),
                says(OFFER, number, LIAR, LIAR),
            ]
        if kind != bytes([REQUEST]):
            self.strange += 1
        elif (ours, wants, server) == (NOBODY, OWN_ADDRESS, ROUTER):
            self.given += 1
            # Another gives something else, and was not asked.
            return [says(ACK, number, LIAR, LIAR), says(ACK)]
        elif (ours, wants, server) == (NOBODY, OWN_ADDRESS, None):
            self.again += 1
            return [says(ACK, number ^ 1, LIAR, LIAR), says(ACK)]
        elif (ours, wants, server) == (OWN_ADDRESS, None, None):
            self.longer += 1
            # And asks itself whose the address is.
            whose = arp(1, CARDS[ROUTER], ROUTER, bytes(6), OWN_ADDRESS)
            return [says(ACK, number, LIAR, LIAR), says(ACK), ALL + whose[6:]]
        else:
            self.strange += 1
        return []

    def packet(self, data):
        """The same for a packet. Those that no lane may send are never to
        come here: each says so in its first byte."""
        ip, udp = data[14:34], data[34:42]
        if len(data) >= 282 and ip[9] == 17 and udp[:4] == struct.pack(">HH", 68, 67):
            return self.address(data)
        if len(data) >= 52 and ip[9] == 1 and data[:12] == CARDS.get(ip[16:20], b"") + CARD:
            source, to, inside = ip[12:16], ip[16:20], data[42:]
            good = ip[0] == 0x45 and not check(ip) and not check(data[34:]) and source == OWN_ADDRESS
            good = good and struct.unpack(">HxxH", ip[2:8]) == (len(data) - 14, WHOLE) and inside[0] == ASK
            if good and udp[:2] == b"\x08\0" and struct.unpack(">H", udp[4:6])[0] >= 1024:
                self.echoes += 1
                return [says((0, 0), to, udp[4:], inside)]
        if len(data) >= 52 and ip[9] == 17 and udp[2:4] == struct.pack(">H", NAMES):
            return self.name(data)
        if len(data) >= 52 and ip[9] == 17 and udp[2:4] == struct.pack(">H", STREAM):
            # How fast it is: as many of the longest as it asks for.
            key = (ip[16:20], udp[:2])
            if key not in self.streams:
                port = struct.unpack(">H", udp[:2])[0]
                self.streams[key] = packet(ip[16:20], STREAM, port, bytes(1472))
            return [self.streams[key]] * data[43]
        odd = len(data) < 52 or data[:12] != CARDS.get(ip[16:20], b"") + CARD or ip[0] != 0x45 or check(ip)
        if not odd:
            whole, part, kind = struct.unpack(">HxxHxB", ip[2:10])
            source, to = ip[12:16], ip[16:20]
            port, to_port, length, _ = struct.unpack(">HHHH", udp)
            inside = data[42:]
            pseudo = ip[12:20] + struct.pack(">BBH", 0, 17, length)
            odd = (whole, kind, length) != (len(data) - 14, 17, whole - 20) or part not in (0, WHOLE)
            odd = odd or source != OWN_ADDRESS or to not in CARDS or port < 1024
            odd = odd or to_port not in (ECHO, DISCARD, CLOSED) or check(pseudo + data[34:])
            odd = odd or inside[0] != (NEVER if to_port == CLOSED else ASK)
        if odd:
            self.odd += 1
            return []
        if to_port == DISCARD:
            self.taken += 1
            return []
        if to_port == CLOSED:
            self.closed += 1
            return [says((3, 3), to, bytes(4), ip + udp)]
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

    def name(self, data):
        """Who has that name? The router knows cookies, and the neighbour
        makes letters small."""
        ip, udp, m = data[14:34], data[34:42], data[42:]
        source, to = ip[12:16], ip[16:20]
        port, _, length, _ = struct.unpack(">HHHH", udp)
        good = to in (ROUTER, NEIGHBOUR) and data[:12] == CARDS[to] + CARD and ip[0] == 0x45 and not check(ip)
        good = good and struct.unpack(">HxxH", ip[2:8]) == (len(data) - 14, WHOLE) and source == OWN_ADDRESS
        good = good and length == len(data) - 34 and port >= 1024
        good = good and not check(ip[12:20] + struct.pack(">BBH", 0, 17, length) + data[34:])
        end = m.upper().find(b"\x07EXAMPLE\x03COM\0", 12) + 13 if good else 0
        # An address is wanted, of the internet, and there are options: one
        # cookie, and nothing else.
        rest = m[end:]
        good = good and end > 13 and m[12] == end - 26 and len(rest) in (4 + 11 + 12, 4 + 11 + 20)
        good = good and m[2:12] == struct.pack(">5H", 0x0100, 1, 0, 0, 1)
        good = good and rest[:19] == struct.pack(">HHBHHIHHH", 1, 1, 0, 41, 1232, 0, len(rest) - 15, 10, len(rest) - 19)
        text = m[13 : 13 + m[12]] if good else b""
        first, number = text[:-8].lower(), text[-8:]
        if not good or not number.isdigit():
            self.odd += 1
            return []
        ours, theirs = rest[19:27], rest[27:]
        word = bytes(b ^ 0x5A for b in ours)
        if theirs and (to != ROUTER or theirs != word):
            self.odd += 1
            return []
        self.names += 1
        self.words += bool(theirs)
        self.large += m[12:end] != m[12:end].lower()

        def says(how, records=(), above=(), whose=None, m=m):
            asked = m[:end] if to == ROUTER else m[:12] + m[12:end].lower()
            head = m[:2] + struct.pack(">5H", 0x8180 | how, 1, len(records), len(above), to == ROUTER)
            body = b"".join(
                name + struct.pack(">HHIH", kind, 1, seconds, len(what)) + what
                for name, kind, seconds, what in (*records, *above)
            )
            more = struct.pack(">BHHIHHH", 0, 41, 1232, 0, 20, 10, 16) + ours + word if to == ROUTER else b""
            return packet(to, NAMES, port, head + asked[12:] + rest[:4] + body + more)

        here = b"\xc0\x0c"
        far = FAR[:3] + bytes([int(number) % 200 + 1])
        true = says(0, [(here, 1, 60, far)])
        wrong = bytes([m[0] ^ 1]) + m[1:]
        guess = says(0, [(here, 1, 60, LIAR)], m=wrong)
        if to == NEIGHBOUR:
            return [true] if first in (b"passed", b"silent") else []
        if first == b"good":
            return [true]
        if first == b"other":
            # It is said of another name that it is nobody's, which counts for
            # nothing.
            name = b"\x05there\x07example\x03com\0"
            return [says(0, [(name, 1, 60, far), (here, 5, 90, name), (b"\x01x\0", 1, 1, LIAR)])]
        if first == b"lies":
            return [guess, true]
        if first == b"passed":
            return [says(5)]
        if first == b"home":
            return [says(0, [(here, 1, 60, a) for a in (bytes([127, 0, 0, 1]), OWN_ADDRESS, NEIGHBOUR)])]
        if first == b"none":
            start = b"\x02ns\xc0" + bytes([12 + 1 + m[12]]) + b"\x01a\0" + struct.pack(">5I", 1, 2, 3, 4, 30)
            return [says(3, above=[(b"\xc0" + bytes([12 + 1 + m[12]]), 6, 900, start)])]
        if first == b"guessed":
            return [guess] * 4
        if first != b"silent":
            self.odd += 1
        return []

    def answers(self, data):
        """What goes back for this one, the answer first."""
        if data[12:14] == IPV4:
            return self.packet(data)
        if data[12:14] == ARP:
            return self.arp(data)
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
            print(f"echoes {peer.echoes}; closed {peer.closed}", file=to)
            print(f"names {peer.names}; words {peer.words}; large {peer.large}", file=to)
            print(
                f"given {peer.given}; again {peer.again}; longer {peer.longer}; "
                f"ours {peer.ours}; who {peer.who}; strange {peer.strange}",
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
