# Columen: a persona's network stack, and what an app says to it

Design, 2027-01-02, reviewed (§11). The stack is the cell above a lane of the [filter](columen-network-filter.md), one for each persona, as the [system's spec](atrium-microkernel-system.md) §7.2 has it. This note is about its first part: UDP over IPv4, and the way between an app and its stack, which TCP will use too. TCP is a port of FreeBSD's (system §7) and gets a note of its own.

## 1. What it is, and what not

One program, `stack`, and one instance for each persona that has the network. On one side it has a lane: whole IP packets, the machine's address, and the ports that are this lane's. On the other side it has apps, each with its own memory shared with the stack and with nobody else. What it does:

- gives an app a port for as long as the app wants it;
- makes packets of what an app sends, and brings what comes to the one app that it is for;
- tells an app why something didn't work.

What it doesn't do: it resolves no names, as a resolver reads what strangers send and is a cell of its own; it has no TLS, which belongs in the app, so that nobody between an app and its server can read along; it asks for no address, as that is the uplink's. It keeps nothing on a disk.

## 2. Who stops whom

Three parties look at a packet that goes out, and each has its own question:

| | asks | and if it was taken over |
|---|---|---|
| the filter | may this *persona* send this? | all personas |
| **the stack** | may this *app* send this? | this persona's apps: what they send without TLS, and all that the persona may |
| the app | | itself |

So what an app may is the stack's to check, by the badge that the supervisor made from the app's manifest. What is around here and what is the internet is said by the filter's own function, with its cases of IPv6 that have an address of IPv4 in them, and not by a second one: two would drift apart. For that the filter tells its lanes how large the network is. Four rights at first, as few as the filter has: **the internet**, **around here**, **serve** (strangers may begin), and **echo** (ask whether somebody is there). A fifth came with the [cell for names](columen-names.md): **names**, to the servers that the network named, at port 53, and to nobody else. An app without any of them has no way to the stack at all, rather than one that refuses everything.

The persona's rights in the filter are all that any of its apps may have. That is what a taken-over stack can do, and no more.

**An app learns about the others nothing that it can help:** not their ports, not how many they are, not what they ask for. The port it gets is drawn by chance, so that its number says nothing either. What is left is time: a stack that is busy with one app is slower for the next (§6).

## 3. What an app says

The calls are those of a lane, once more, so that there is one way to do this and not three:

- `Begin` gives the app its notification and says how many slots its memory has.
- `Exchange` gives slots, to be filled or to be sent, and has back those that are done with, each with how it went.
- `About` says the machine's address, the longest that fits, and the name servers, with a number that grows at each change.
- `Open` makes a **socket:** for anybody, or for one address and port alone. The answer is its number, which is the app's own count and is never used a second time, and its port. `Close` ends it. What still comes for it is then for nobody.

**A slot holds one datagram.** Before the bytes stand 32 of who it is from or to: the socket, the address (16 bytes, as IPv4 in IPv6's form), the port, and of one that came how many were lost before it. The length, with these 32, is in the word that gives the slot. In a slot to be sent the app writes them and the stack copies them before it judges them. In one that comes back filled the stack has written them.

- *Longer than fits* (1472 bytes of UDP over IPv4 in 1500) is refused, with what would fit. No packet is ever sent in parts, and the filter lets none in. What needs more has TCP.
- *For a socket with no empty slot of its app's* nothing is kept: it is lost, as UDP may be, and counted. So an app that doesn't look costs nobody any memory. The next datagram of that socket says how many were lost before it, as a protocol like QUIC goes slower then.
- *The port:* from the lane's blocks by chance, one that no other socket has. An app that serves asks for its own port, which its right names; that comes with the filter's rules for it, after the first version. To a port that was just closed nothing is given for two minutes, or an answer to the last one would reach the next app. An echo's number is drawn from the same blocks in the same way.

**An app has 64 sockets at most,** and a stack 32 apps, each with its own 64 places. So nobody can use up those of another. *Ports that were closed* count too: an app has 320 at most, open and waiting for their two minutes together, and fewer if the lane has few blocks, so that never more than half of all are taken and a draw soon finds a free one. An app that opens a socket for each question can do so for 256 questions in two minutes; who asks more often uses one socket for several.

## 4. What comes in

The filter has looked already whether a packet is whole, and whether this lane asked for it. The stack looks again at all it uses, since the filter copies what is behind 128 bytes without looking, and a shared region can change:

1. The headers are copied into the stack's own memory, and read there.
2. The port is looked up. A socket for one address alone takes only what is from there.
3. The bytes go straight to the app's slot, and the sum of UDP is taken over them in the same pass: over just what the app gets. If it is wrong the slot stays empty, and the app hears nothing of it. Nothing in these bytes steers the stack, so it needs no copy of its own.

*An error by ICMP* is the filter's to let in if its quote matches a flow. The stack finds the socket by the quoted ports and gives the app `Unreachable`, or the longest that fits if the way got narrower (never less than 1280, as the uplink has it). An error ends nothing by itself: whoever could send one could else end a conversation.

*An echo* has a number in the place of a port, and is a socket of its own kind, for apps with that right.

## 5. When something ends

- **The app** ends: nobody tells the stack, as no server is told. Its place belongs to its entry in the plan, so what it left open is in nobody's way, and what comes for it is lost. The next instance's `Begin` closes the sockets and forgets the slots before anything else. That is right as long as the plan stands while the machine is up, with a place for each entry. Before entries may come and go, servers have to hear that a client is gone, and 33 apps that come and go one after the other each have to get a place (C-ST-10). The ports wait their two minutes and count for the next one, or an app that ends all the time would use them up for all.
- **The stack** is started again: each app's wait ends, it begins anew and opens its sockets again, with other ports. A question that had no answer yet is asked again by the app, as if it had been lost. With UDP no more than that is lost; TCP's note has to say what becomes of a connection.
- **The filter** is started again: the stack begins with the next one. The ports are the same, so the apps hear nothing of it.
- **The network is another one:** address and blocks are others. Every socket's port is dead. Each app's bell rings, `About` has another number, and what it sends by an old socket is refused as `Elsewhere`, until it opens a new one. To move a socket silently would be wrong: an app in a talk with somebody at home must not go on with somebody at the airport.

## 6. On whose time

The stack runs on the persona's time and on no other: one share of each core that it runs on, as an app has, and in front when one of the persona's apps is. A stranger who floods costs the persona its network, and the other personas nothing; the filter's turn (filter §7) has seen to the rest.

Between its apps it goes round as the filter does between its lanes: so many bytes a turn, and whoever has more to do waits for the next. Each packet counts as 256 bytes more than it has, or the one with the smallest would have the most. The stack uses the filter's crate for the queues, the addresses and the reading of a packet.

An app's call is answered when its slots were looked at, and never waits for the network.

**Who sends to where nobody is** keeps slots of the lane for as long as the filter looks for somebody, which is seconds. So an app may have another slot only while it has fewer than are free. Alone it gets half of them; with one more such app half of the rest, and so on, so that `k` of them hold all but one part in 2^k, and with up to four there is one left for the next, whose packets go at once and give it back. That is slower for the others, and no end. An app whose slots all wait like that is passed over, and an app that only waits for the filter to take its packets keeps its turn, without a new share.

What came in has no share: it is never more than the lane has slots, and what waits in the stack keeps the filter from bringing more.

## 7. What it can't know

- *An app that lies about itself* can't: who asks is in the badge.
- *An app that changes a slot after it gave it:* the 32 bytes and the headers are made from a copy. The bytes of the datagram may change under way. The sum is then wrong, or right for bytes that nobody meant; both are the app's own.
- *A stranger who guesses* a port and an address gets as far as the socket, as everywhere with UDP. For a socket for one address they need to send in its name as well. That is for the protocol above: QUIC and TLS don't believe such a packet, and the resolver's note has to say what it does.
- *An error that somebody made up:* for a socket for anybody the quoted ports are enough, so whoever guesses one can say that somebody is unreachable, or that the way is narrow, down to 1280. An app must not end anything by that alone; it is a hint to try another address sooner.
- *A filter that lies:* it stands below all stacks and is trusted with their traffic, but not with their memory: no number of it is used to reach a byte before it was compared.

## 8. How it is built and checked

*Parts:* `packet` of the filter's crate to read and write headers, `ports` (which socket has which port), `turns`, `datagrams` (from slot to packet and back), `service` (who may say what), `client` for the apps. All of these without a cell, and the program around them.

*On the host:* a model with random apps, a lane and a clock. What must always hold: a datagram reaches the app that has its port, or nobody; no two sockets have one port, and none a port outside the blocks; no packet goes out that the filter would refuse, which the filter's own function says; each slot is somebody's, once; and after every end all places are free again. Then the whole chain in one test: app, stack, filter and a peer in software.

*Against others:* the same datagrams are sent by FreeBSD's stack in a virtual machine, and compared byte for byte but for the numbers that are drawn.

*On a boot:* in the trial's second plan two stacks take the places of the two cells that write packets by themselves now, with two apps each. They ask the peer's echo, and try another's socket, a right they don't have, and a datagram that is too long. The stack, the filter and the driver are each started again under way.

*In numbers,* under KVM: a datagram of 64 and of 1472 bytes from app to wire and back; how much of it are the two copies and the sum; and a quiet app's longest wait beside one that floods.

## 9. Steps

1. What an app may still cost in its turn (`Credit`) as a part of the filter's crate that both use, as its queues, its addresses and its reading of packets are; and the size of the network in what a lane is told. A crate of their own isn't needed for that.
2. `ports`, `datagrams` and the service, on the host, over its model.
3. The cell, the client, and the boot check.
4. A resolver (a note first), so that an app can ask for a name.
5. TCP (a note first).
6. IPv6, with the uplink's.

## 10. As built: the library

2027-01-02, step 2, `columen/cells/stack`. `sockets` (which app has which port), `datagrams` (from a slot to a packet and back), `work` (slots, turns, and what may go), `service` and `calls`. Different from the above:

- An app is told nothing of a damaged packet, and a packet of its own that the filter refuses for whatever reason comes back as `Unreachable`, in an empty slot, as it was told `Sent` before.
- Who is around here is decided by the filter's own `World`, with only our address in it.
- The bytes are copied in pieces of 256 through the stack's memory. So the sum is of what was written, and nobody can change them in between.
- Half of the lane's slots are for what comes: 16 packets. What more comes before the stack has looked is lost in the filter, and counted there. Whether that is enough is to be measured (§8).

*Tests:* random apps against the plainest account of who has which port; all packets against the filter's judgement and the RFCs' sums by another way; every bit of an answer changed; random apps and a filter that holds what it likes, over memory that is written to meanwhile; and the chain of two stacks with two apps each, the filter's own code, and a peer that sends all back. Not yet: the comparison with FreeBSD's stack.

*Step 3, the cell and `client`.* One loop: it hears one caller or the filter's notification, does one turn of somebody's, and gives the filter what there is after each round. It listens to the filter, and waits without an end when there is nothing to do and the filter is there; else it looks for one five times a second. An answer to `Exchange` begins with the epoch and the number of the network's changes, before the slots. Two things go to the log: a filter that ended or said what can't be, and packets for nobody here. Its tables are 411 KiB in statics.

*On a boot* (`root/src/lanes.rs`, `probe/src/chats.rs`) the two cells that write packets by themselves stay, and two stacks come beside them, one with two apps and one with one. Every 50 ms an app sends a question of another length, and something that must come back in one certain way: another's socket, a byte too many, our own address, somebody else than the one its socket is for, a right it doesn't have, and a port where nobody is, of which it must hear. The checks: each has answers, all of them whole and its own, and echoes only who may; they go on in the same instance over another driver and another filter; with another stack its apps begin anew, and the other stack's don't notice; and an app that is started again has sockets of its own.

## 11. What the review said

2027-01-02, no High and no Medium. The three questions: headers alone are copied, and the bytes once (§4); a closed port counts for its app (§3), where the review proposed 64 together and it is 320, as an app that asks 64 names in two minutes does nothing wrong; what was lost is said with the next datagram (§3). Besides: one function for what is around here (§2), an echo's number from the blocks (§3), errors that somebody made up (§7), and the order when an app ends (§5).
