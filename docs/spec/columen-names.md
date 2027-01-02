# Columen: a name's addresses

Design, 2027-01-02, reviewed (§9). The cell `names` is given a name and says which addresses it has. There is one beside each persona's [stack](columen-stack.md), and it is one of that stack's apps. What it reads is written by strangers, and that is why it is a cell and not a part of the stack. It is not the Nomenclator, which looks up who published something and uses this.

## 1. What it is, and what not

It asks the servers that the network named (the filter's `About`, which the stack hands on), by DNS over UDP. It asks for addresses only: of IPv4 at first, and of IPv6 when the stack has that.

- **It keeps no answers.** An app's own library does, for as long as the answer said. A store that several apps use tells each of them by its speed what the others asked lately, and one false answer in it would be everybody's. Here it is only the asker's. The router at home has a store anyway, a millisecond away.
- **It doesn't say that an answer is true.** Whoever is on the way to the server can write one, and a network that lies names a server that does. So no app may take a name's address for a proof of who is there: that is TLS's. An app that has none is told so in its manifest's check, not here. Signed answers (DNSSEC) are not looked at, as almost nothing that an app asks for is signed.
- **Nobody reads along** is not promised either until it asks by TLS, which needs TCP first (§8). Until then the network sees each name.
- It has no list of names of its own, no names to be added to a short one (the network may offer some, which the uplink drops), and doesn't know the names of machines around here that say them by themselves (`.local`, by multicast). That is another protocol, for another cell.

## 2. Who stops whom

**A name is a way out.** `secret-text.somebody.example` is a question that reaches whoever has `somebody.example`, by our own router, and the answer is a way in. So only an app with the right to **the internet** may ask for any name. One that has *around here* alone may ask for what ends in `home.arpa` or `internal`, which belong to nobody outside. Many routers send these on all the same, against RFC 8375, so this is not shut: the provider can read such a question, and the servers at the root. Whoever wrote the app can't, unless they are on that way. An app with neither has no way to this cell.

**What a taken-over one can do:** send its persona's apps elsewhere, which TLS in them notices, and see what they ask. It must not be able to do more, so it doesn't get the stack's rights to the internet or to what is around here. The stack gets a fifth one, **names**: to the servers that `About` names, to port 53, and nowhere else.

**What an app learns:** the addresses, each with whether it is *around here*, by the filter's own function. A name of the internet with an address at home is how a page reaches the router behind somebody's back. The filter stops that for an app that may only the internet. One that may both (a browser) can now see it and refuse.

**An app learns of another** nothing: not what it asked, nor how much. What is left is time, as in the stack.

## 3. What an app says

- `Look`: a name, up to 253 bytes in the message, and what is wanted. The answer is a number. Refused if it is no name: parts of 1 to 63 letters, digits, `-` or `_`, with a dot between them. Another alphabet is the app's to write in these letters. What is a number of IPv4 already, `localhost`, and what ends in `local`, `onion`, `invalid` or `test` is refused too, and never leaves the machine.
- `Hear`: waits for the next of them that is done, and says its number and how it went:

| | |
|---|---|
| **addresses** | up to 8, in the server's order, and for how many seconds they may be kept |
| **none** | the name isn't there, or has none of that kind; also with seconds |
| **nobody** | no server answered, or none that could help |
| **strange** | answers came that can't be to this question: somebody may be trying (§4) |
| **longer** | the answer doesn't fit in one packet; with TCP this goes away |

An app has 8 questions open at most, and one call of `Hear` waiting. Its library has a simple `addresses(name)` above this, which keeps what it heard: 32 names, seconds as said, but from 5 to 3600, and after *none* never more than 300.

## 4. An answer must be to the question

Somebody who can't see the question can still send answers, as many as they like, in the server's name. What they have to guess, all at once:

| | bits |
|---|---|
| the question's number, drawn by chance | 16 |
| the port: a socket for the server alone, its port drawn by chance from this lane's blocks | about 14 |
| which letters of the name are large: drawn by chance, and the answer repeats them | one for each letter, commonly 8 to 20 |
| a word of 8 bytes, if the server knows cookies (RFC 7873) and has once repeated one of ours | 64 |

- *A new socket for each question* would use up the ports: an app of the stack has 320 in two minutes. So there are up to 32 sockets, each for one server, and a question goes by one that has none open, drawn among those. Each is closed after 8 questions, and never for what comes: a stranger who found a port could else have them all closed with one packet each, and then no name is found until the ports are free again (C-NM-1). That makes some 20 questions a second for long, and 32 at a time.
- *Whoever guesses:* the first answer that fits ends a question. After 4 that don't, in all its tries together, it is given up as *strange*. With TCP it is asked that way then. A million answers a second for the 20 ms that a question is open, against 2^38, hit once in ten million questions.
- *A server that doesn't repeat the letters:* some routers make all of them small. An answer with the right number, at the right port, from the right server, whose name is ours but for that, doesn't count, and the question is asked once more with another number, by another socket. If the same happens again that server is known to do so for as long as this network is the one, and its answers count without. Who could bring that about by guessing would have to hit 2^30 twice, for one question. It goes to the log.
- *A server that knew cookies and forgets them* is believed again by the same rule: behind one address there are often several machines, and not all need be alike.
- *An answer that comes late*, to the question that was on that socket before, has that one's number. It is passed over, and doesn't count as strange.
- *The stack sends no "nobody is here"*, so that the port can't be found out by asking around.

## 5. What an answer may be

Read from our own copy, once, by a reader that only goes forward but for the names' jumps, each of which goes to an earlier place and to no more than 255 bytes in all:

1. The number, one question, and that is ours, letter for letter. That it is an answer, and whole.
2. The records of the answer's own part, as many as fit. First what the name is another name for (`CNAME`), up to 8 in a row, each from the one before, in any order in the packet. Then the addresses of the last one. What is about any other name is passed over.
3. From the other parts only how long *none* lasts (the `SOA` of a name above ours), and the server's own word about sizes and cookies. Nothing else there is ever looked at. That is where false answers were hidden.

Of an address that no one machine can have (0/8, 127/8, 224/3, our own network's first and last) nothing is told. An answer that has only such ones is *none*.

*Sizes:* we say that we take 1232 bytes, which fit on any way without being cut, and the stack drops parts of packets anyway.

## 6. On whose time, and how long

It runs on its persona's time, and is one of the stack's apps. It hears its callers and the stack in one receive, as the stack hears its apps and the filter: it *listens* to the stack (columen-supervisor.md §18), which then has to ring such pairs as the filter does. Who comes next among the apps goes by turns, one question each; what one app can cost is bounded by its 8 open questions.

*One question:* to the first server, the same again after 1 s, 2 s later to the second, after 2 s more to the third, then to the first once more, and given up after 8 s in all. With fewer servers they come in turn. An `Unreachable` from the stack goes on to the next at once. So does an answer that the server can't help. It isn't remembered which server was good: that is a store again, if a small one, and the first one almost always is.

## 7. When something ends

- **The app:** its next instance's `Look` or `Hear` forgets what the one before had open.
- **This cell:** the app's call ends with the epoch, and its library asks again.
- **The stack, or the network becomes another one:** all sockets are gone. Every open question is asked anew, of the new servers, with the time it has left. The library is told of the new network by a number in each answer, and forgets all that it kept under another number, whatever time it had left: a name at home may be another machine at the airport. An app that has a stack itself hears of it there at once, and has the library forget.

*In the log:* how many were *strange*, and that no server answers. Never a name.

## 8. How it is built and checked, and in which steps

1. `message`, on the host: to write a question, and to read an answer. Against random bytes, against every bit of good answers changed, and against another reader and writer: `dnspython` (ISC) makes messages and says what it reads in them (`scripts/columen-names-vectors.py`), 60 of which are in the tests. *Built:* 20,000 were read alike.
2. The stack's right *names*, and that it rings for who listens.
3. `questions` (what is open, on which socket, and until when) over a model with servers that are slow, silent, wrong, and somebody who guesses. What must always hold: an app hears only of its own, each question ends once and within its time, no answer counts that wasn't to the question that stands, and the ports never run out.
4. The cell, the client and its library, and a boot with a server in the peer: a good name, one that is none, one with other names, one that is at home, a server that lies and one that is silent.
5. After TCP: long answers, and questions by TLS to a server that the person chose (RFC 7858), for which this cell then needs a name to check and a list of who may sign.

*Not decided:* records for mail and for the web's keys (`MX`, `SRV`, `HTTPS`), which don't fit in a message. They come when an app needs one.

## 9. What the review said

2027-01-02, no High. *C-NM-1 (Medium):* a socket that is closed because junk came gives a stranger our ports to use up: closed by its uses alone (§4). To refuse a server for the letters' case was too strict: it is learned now, by two answers and not by one, as with one the case would be worth nothing (§4). That `home.arpa` stays at home is not true of many routers (§2).

## 10. As built

2027-01-02: steps 1 to 4, for IPv4. `columen/cells/names`: `name` and `message` (what is written and read), `questions` (which server, when, by which socket), `post` (the slots shared with the stack), `service` (the calls), `main`; for an app `client` and `known`. The stack has the right *names* and says how many bits the network has, so that *around here* is judged by the filter's own function.

- *`Hear`* is answered with one question's end. It counts as heard only once the answer has reached somebody: whoever gave up waiting hears it with the next call. A second call takes the place of the first, which is refused.
- *The bell of the stack* was lost when it rang while an answer was handed over (columen-supervisor.md §18). Found by a boot that failed once, and then by both cells writing down each question and answer, and an image of the machine's memory.
- *Who guesses at a port* can hit the next question there too, as the port stays (§4, C-NM-1): that one ends as *strange* as well, and the app asks again. It happened in the boot test when a question had been asked twice, and its check allows it.
- *A call without an answer* may have opened a question of which the app knows nothing. Eight of them would leave it without room for good, so the refusal (*full*) says the cell's epoch, and the library hears of one that is over, throws it away, and asks again.
- *It waits for the stack 2 seconds at most* in one call, and tries again after a fifth of one. With the 15 seconds of the trial's plan a stack that was started again on a slow machine kept it from its apps for longer than they wait (10 seconds), and their calls failed.
- *Guesses* before a change of the network don't count for the question that is asked anew: it has another number and another port.
- *The sockets* of a network that is gone are closed when the next ones are opened. If closing one fails, the cell begins anew with the stack, which closes all.
- *The same question again* keeps its number and socket, as said in §6. While the stack has all slots it waits, and its time goes on.
- *In the host's tests*, beside each part's own: 400 seconds of six apps with servers that are slow, silent, or can't help, answers that are cut, come twice or are guessed, slots that come back late, and networks that change. Each question ends once, within 8 seconds, with its own address or none.
- *In the boot test* (second part of the supervisor's): an app that has this cell and no stack asks in each batch for a name with an address, one that is another name for it, one before whose answer a wrong one comes, one at home, one that isn't there, one for which only guesses come, one that the first server can't say, and now and then one on which the first is silent. The peer is both servers, the first with cookies, the second with small letters. It goes on over another stack without noticing, and over another cell by asking anew.
- *Owed:* numbers under KVM; IPv6; what §8.5 waits for.
