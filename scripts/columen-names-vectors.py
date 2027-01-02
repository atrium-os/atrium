#!/usr/bin/env python3
"""Messages of DNS as dnspython (ISC) writes and reads them, for the tests of
columen/cells/names: columen-names-vectors.py COUNT SEED > vectors.txt

A line: the kind, the name as it was asked for (its large letters drawn by
chance), the question, an answer, and what that says by dnspython's account:
`N SECONDS` if there is nothing, or the addresses and their seconds. A `-` in
place of the seconds: nobody said for how long nothing is so.
"""
import random
import sys

import dns.edns
import dns.flags
import dns.message
import dns.name
import dns.rcode
import dns.rdataclass
import dns.rdatatype
import dns.rrset

count, seed = map(int, sys.argv[1:3])
chance = random.Random(seed)
OURS = b"ourwords"
NAMES = ["www.example.com", "a.b", "cdn-7.example.net", "x.y.z.example.org", "_srv.example.com",
         "a" * 63 + ".long.example", "deep." * 20 + "example.com"]


def record(name, seconds, kind, *data):
    return dns.rrset.from_text(name + ".", seconds, "IN", kind, *data)


def address(kind):
    if kind == "A":
        return f"{chance.randrange(1, 100)}.{chance.randrange(256)}.{chance.randrange(256)}.{chance.randrange(1, 255)}"
    return f"2600:{chance.randrange(65536):x}::{chance.randrange(1, 65536):x}"


for _ in range(count):
    kind, cased = chance.choice(["A", "AAAA"]), "".join(chance.choice([c.upper(), c]) for c in chance.choice(NAMES))
    cookie = dns.edns.GenericOption(dns.edns.COOKIE, OURS)
    asked = dns.message.make_query(cased + ".", kind, use_edns=0, payload=1232, options=[cookie], id=chance.randrange(65536))
    answer = dns.message.make_response(asked, recursion_available=True)
    name = cased.lower()
    for n in range(chance.choice([0, 0, 1, 2, 5])):
        other = f"other{n}." + chance.choice(NAMES[:5])
        answer.answer.append(record(name, chance.randrange(100000), "CNAME", other + "."))
        name = other
    if chance.randrange(3):
        found = sorted({address(kind) for _ in range(chance.randrange(1, 8))})
        answer.answer.append(record(name, chance.randrange(100000), kind, *found))
        answer.answer.append(record("nobody.asked", 5, kind, address(kind)))
    else:
        answer.set_rcode(chance.choice([dns.rcode.NOERROR, dns.rcode.NXDOMAIN]))
        if chance.randrange(4):
            above = name.split(".", chance.randrange(name.count(".") + 1))[-1]
            numbers = f"ns.{above}. admin.{above}. 7 1 2 3 {chance.randrange(5000)}"
            answer.authority.append(record(above, chance.randrange(5000), "SOA", numbers))
    if chance.randrange(2):
        answer.authority.append(record("example.com", 9, "NS", "ns1.example.com.", "ns2.example.com."))
        answer.additional.append(record("ns1.example.com", 9, "A", "9.9.9.9"))
    theirs = [dns.edns.GenericOption(dns.edns.COOKIE, OURS + b"theirs!!")] if chance.randrange(2) else []
    answer.use_edns(0, payload=4096, options=theirs)
    chance.shuffle(answer.answer)
    wire = answer.to_wire(max_size=65535)
    read = dns.message.from_wire(wire).resolve_chaining()
    if read.answer is not None:
        says = ",".join(rd.address for rd in read.answer) + f" {read.minimum_ttl}"
    else:
        says = "N " + (str(read.minimum_ttl) if any(rr.rdtype == dns.rdatatype.SOA for rr in answer.authority) else "-")
    print(kind, cased, asked.to_wire().hex(), wire.hex(), says)
