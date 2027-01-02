# Columen: the cell between the network card and the stacks

Design, 2027-01-02, before any code, with the review of the same day worked in (§12). It is the one client of the [network driver](columen-network.md), and the cell that the [system's spec](atrium-microkernel-system.md) §7.2 calls switch-and-filter. Above it stands one network stack for each persona, which are notes of their own.

## 1. What it is, and what not

One cell, `filter`. It has the card's frames on one side and up to eight **lanes** on the other. A lane belongs to one plan entry: the stack of a persona, or the **uplink** (§6), which finds out who we are in this network. Three things are its work, and nothing else is:

- each packet that a lane sends is that lane's own, and allowed;
- each packet that comes in reaches the one lane that it is for, and only if that lane asked for it;
- no lane can take the card, or this cell, away from the others.

It speaks no protocol: it asks for no address, answers no ARP, puts no fragments together and keeps no connection. It reads headers of a fixed shape and compares numbers. All of its decisions are in one function without state of its own, so that they can be checked as such (§9).

## 2. One address, and the ports are shared out

The choice that shapes everything else. Three ways were weighed:

| | each stack is a machine of its own in the network | one address, rewritten here (NAT, as today with `pf`) | **one address, the ports shared out** |
|---|---|---|---|
| the network sees | a hardware address and an IPv4 address for each persona | one machine | one machine |
| Wi-Fi | most access points refuse a second hardware address | works | works |
| this cell changes | nothing | addresses, ports, checksums, and the packets quoted in ICMP errors | nothing |
| when this cell is started again | goes on | each connection is lost with the table | goes on (§5) |
| it costs | as many leases as personas | the most code that reads what strangers send | two stacks can't have the same port |

**It is the third.** All stacks have the machine's own IPv4 address, and each has its own ports (RFC 6346 has the idea for whole networks). The stack is told its address and its ports, and picks by chance among them, as it has to anyway. This cell only compares: a lane that sends from a port that isn't its own is stopped.

- **The ports:** 1024 to 65535 are 63 blocks of 1024, and all of them are given out: the plan says how many parts of the whole a lane gets, not which. With three lanes alike each has 21 blocks, more than 14 bits to pick from by chance. A port below 1024, or a single one in another's block, can be given by a rule (§4) to one lane alone. No two lanes ever have the same one.
- **Which blocks are whose is drawn by chance,** for each start of the machine and for each network it is in. If they were always the same, every server could tell by the port which persona it has before it, for years and from any place. They are worked out from a secret of this start of the machine and the network's prefix and router. The supervisor gives each instance of this cell the same secret, so that another instance comes to the same blocks. In another network the address is another, so no connection is lost by it that would have lived.
- **What an ICMP echo carries as its number** is a port as well: it has to be in the lane's blocks, or the answer would be another lane's.
- **IPv6:** there each lane has addresses of its own in the machine's network, so nothing has to be shared. Two personas so don't show the same address to a server.
- **Who needs more** (a virtual machine, a container with an address of its own) gets it from its persona's stack, which may rewrite as it likes within its own ports. That keeps the code for it out of the cell that all depend on.

This differs from the system's spec, which has the filter take over `pf`'s NAT. It is less code in the one place where a fault costs all personas. What a stack loses by it is that it knows the machine's address in the local network, which a private one would have hidden. An app needn't be told: that is the stack's to decide.

**What it costs,** and is accepted:

- As long as the machine is in one network, a server that sees two personas sees two sets of ports, and could in time tell them apart. With rewriting it would see one.
- A source port is picked from 14 bits and not from 16. So a resolver must not rest on the port alone against forged answers: it also varies the letters' case in the question, and goes over to TCP or TLS. That is for the resolver's note.
- What insists on one port can be had by one lane at a time: a server on the same port, IKE (500 and 4500, so one persona's VPN of that kind), a time client that sends from 123.
- A router that is asked to open a port (PCP, UPnP) can't tell personas apart. No stack gets to do that; if it is wanted, the uplink asks.

## 3. A lane

**What goes over it are IP packets and not frames.** A packet begins at byte 14 of its slot. What stands before it this cell ignores on the way out, and makes nought on the way in. So a lane has no hardware address that it could forge, and its stack needs no ARP.

The calls are those of the driver (network §3), with slots in a region that lane and filter share: `Begin`, `Exchange`, and `About` in place of `Link`. `Begin` also says the lane's addresses, its ports and the longest packet, and hands over the notification to wait with. `About` says them again, with a number that grows at each change, and the lane's counts of §7. A change rings the lane's notification.

**Slots to send come back when the card has them, or when they are refused.** A refused one comes back as `Refused` with the reason, so that a stack can tell its app at once and nobody waits for an answer that never comes.

**The bytes are copied once.** The card's region and the lane's region are never the same, or the card would reach a persona's memory and lanes each other's. Both are mapped here. Of each packet:

1. The first 128 bytes are copied into this cell's own memory, where neither the card nor the lane can change them.
2. They are judged there (§4).
3. The judged copy is written to the other slot, and the rest goes directly from slot to slot.

What is behind the headers may change while it is copied. Nothing here depends on it, and the receiver's checksum is for that. A packet whose headers are longer than 128 bytes is refused.

## 4. What is allowed

**First what no rule can allow.** These hold for every lane but the uplink, and are not in the plan, so nobody can leave them out.

| going out | coming in |
|---|---|
| not IPv4 or IPv6, or lengths that don't agree | the same |
| IPv4 with options, or an IPv6 header before TCP, UDP or ICMPv6 | the same |
| a fragment | the same |
| a source that is not the lane's own address, or not its port | a source that is the machine's own, a group, this host (127/8, `::1`) or nought |
| to one of the machine's own addresses, a group, the network's own broadcast, 255.255.255.255, 0/8, 127/8 or 240/4; `::1`, `::` or `::ffff:0:0/96` | to an address that isn't ours; a frame not sent to our hardware address, or to a group |
| DHCP, router and neighbour messages: these are the uplink's | these go to the uplink and to nobody else |

Fragments: stacks find out how long a packet may be and don't make any. What is lost by it are answers over UDP beyond some 1400 bytes, which DNS servers have avoided since 2020. Our resolver asks again over TCP.

**Then the lane's rules.** There are up to 32 for each, and they only ever allow; what none allows is refused. So their order means nothing, and adding one can never forbid what another allows. One has: *out* or *in*; TCP, UDP or ICMP echo; a remote place; a range of remote ports; and for *in* the lane's own ports. An *in* rule is for the way there and the way back: over UDP, which has no beginning, the lane may also send from that port to that place first. The remote place is a prefix, or one of two names:

- **the internet**: everything but the next one;
- **around here**: the network that the machine is in, and what is private by its nature (10/8, 172.16/12, 192.168/16, 169.254/16, 100.64/10, `fc00::/7`, `fe80::/10`). For IPv6 that is every prefix that is reached without the router, since there each printer has an address of the whole internet. An IPv6 address that has an IPv4 address in it (`64:ff9b::/96`, `2002::/16`) is judged by that one too, and is only *the internet* if both are.

With the names an app with "may use the internet" doesn't reach the router's settings page or the printer, which has to be said on its own. They are numbers of a typed message, checked where they are read, and never text. Until there is a cell that has the personas' rights, the plan says them.

**Until that cell is there** the plan says them by the bits of the lane's badge: TCP, UDP and echo to *the internet*, and the same to *around here*. So no lane has an *in* rule or a port below 1024 yet: the judgement knows both, and the boot can't show them. They are read at `Begin` and at no other time. When the rights' cell comes, a change of rights ends the lane's instance, and the next one begins with a new badge: the rules of a running one are never changed in place.

**Groups** (multicast) go neither out nor in for a stack. Atrium's names that end in `.local` need them, and they will be a lane with rights of its own, as today one service asks for all.

**From lane to lane** there is no way in this version. Both have the same address, so a stack never puts such a packet on a lane. If two personas are ever to reach each other, that is a grant between two cells and not a matter of the network.

## 5. What it remembers

An *out* rule lets answers back in, so it has to be known what was asked. A **flow** is: protocol, remote address and port, own port, the last time something went out, and two bits for TCP, whether an answer came and whether it is over.

- **Only a packet that goes out makes one.** Nothing that a stranger sends takes up a place. For an *in* rule no flow is kept at all: the rule itself allows the way there and the way back. So a flood against a server port fills no table here.
- **Each lane has its own,** 2048 of 32 bytes, found by a bounded search of 8 places, which begins where a hash with a secret of this start says. Since only the lane itself makes flows, a table that is full, or made to collide, is full for that lane alone. If all 8 are in use the one goes that was quiet for the longest, the first choice being one that is over or never had an answer.
- **They end** by time: UDP after 2 minutes, TCP after 2 hours and 4 minutes, 4 minutes once it is over, 30 seconds if no answer came. RFC 4787 and RFC 5382 want at least that of whoever stands in the way. Only what goes out begins the time anew, or a stranger could keep one alive.
- **The first answer makes a connection's time the long one,** and anybody who guesses both ports can forge that one. The flags don't help, since a forger sets them freely. What it costs is places in this lane's own table (C-NF-6).
- **A reset that comes in ends nothing here at once.** It makes the time 4 minutes, never less, and the next packet out makes it the full one again. Whether it is genuine the stack judges, which knows the sequence numbers.
- **ICMP errors** come in if what they quote is a flow of ours: that the packet was too long, that nobody is there, that it was on its way for too long. They never end a flow. One is also let in if what it quotes was sent from the lane's own port under one of its *in* rules, for which there is no flow: else a server would never hear that its packets are too long. Others are refused.

**When this cell is started again** the tables are empty and everything else is as before: addresses, ports and rules come from the plan and the uplink. The next packet of a connection that goes out makes its flow anew, in the middle of a connection as well as at its beginning. So downloads stop for a moment and go on. This is what not rewriting gains.

## 6. The uplink

Somebody has to ask for an address, answer who has it, and find the router. All of that is read from packets of a network that may be hostile, by code that has to understand them. It does not belong in here. So it is a lane like the others with other rights, and a cell of its own, the successor of today's `atrium-net`:

- **It sends and gets whole frames,** and only those: ARP; DHCP's two ports; router and neighbour messages and those of group membership. Checked here: the sender's hardware address is the card's.
- **It tells this cell what it found,** by a typed call that only its badge allows: our addresses with their prefixes, the router, which hardware address a neighbour has. Checked: none is a group, nought or this host, and there are at most 8 addresses, 2 routers and 64 neighbours. What counts as *around here* hangs on the prefixes, so a network that lies about its own could make the printer a part of the internet. Therefore: a prefix is from /8 to /30, or from /32 to /64; a router is inside one of them (or `fe80::/10`), and a neighbour too; each change is a line in the log. Networks that hand out a single address without a prefix (/31, /32) are refused for now.
- **An IPv6 address that was one lane's is not given to another** until the machine starts again, or answers to the one before would reach the next (C-NF-7). The uplink sees to it. This cell refuses a change that gives one lane what another has at that moment; it keeps no list of all there ever were.
- **Another set of addresses forgets all flows.** Who goes on makes them anew with its next packet.
- **This cell asks it** for a neighbour that it doesn't know. The packet waits in its own lane's slot, for a second at most, and comes back as `Refused` after that. So it costs the lane its slot and us nothing. A lane can have four such questions open.

**What an uplink that was taken over can do:** send our packets to the wrong machine, or none. Whoever sits in the same network can do that by ARP today, and TLS is there for it. It can't read or write a packet of any lane, can't send in the name of one, and gives nobody a right. To other machines it can't claim an address that one of them has ([uplink](columen-uplink.md) §2).

It is written: [columen-uplink.md](columen-uplink.md), whose §13 says what it added to this cell. Without one a packet for a neighbour that isn't known is refused at once (`NoWay`) and counted: nobody waits, as there is nobody to ask (C-NF-8).

## 7. On whose time, and who comes next

**This cell has a reserve of its own.** For the driver we chose the client's time. Here that would be the lane's, but the card's frames have no lane until they have been judged, so somebody has to pay for a flood from outside, and it must be none of the personas. The disadvantage is that a lane could use the reserve up at the cost of the others. Against that:

- **A lane has one call at a time, and the answer comes when it was its turn.** The call only puts down which slots are given. The work is done in rounds: from each lane that has something, and from the card, up to 16 KiB, and then the next. What is over of a share is kept for the next round, but no more than one share.
- **Counted is what it costs and not what gets through:** each packet costs its length and 512 more, also if it is refused. So one that sends the shortest ones, or only forbidden ones, gets no more of our time than others.
- **Between two lanes the one that has waited longest comes first,** so that one that sends little waits for one round of the others at most. That is 9 shares of 16 KiB. What this is in time is to be measured; copied at 4 GB/s it would be 36 µs.

**When the reserve is used up** the card's slots stay full and the card throws away what comes, before it has cost us anything. Sending stops as well until the next period. How large the reserve has to be for a full gigabit is the first number wanted (§10).

**A flood from outside** shares the card's turn with everything else that comes in. The lanes can still send, but all of them receive little while it lasts. Nobody behind the wire can change that.

**To a lane that has no empty slot** a packet is lost and counted. It never waits here, or one slow stack would hold up all.

**How it hears the card and its callers at once.** A receive can also hear the notification that a thread is bound to. For that the thread has to be bound, and a cell with a right to its own thread could as well turn its faults away from the supervisor, or move its trap page (C-NF-9). So no cell gets that. Instead:

- The plan says of an entry that it *listens* to one service. That one must have an interrupt and no other client, or the plan is refused.
- The supervisor makes the notification before any cell runs, and keeps it. The loader binds the client's thread to it while it builds the cell. The driver gets it with the right to ring, and has the card's interrupt ring it.
- It outlives both. Another client is bound to it only once the one before is gone, since a cell's end comes before its next start (C-NF-10). Another driver sets its own interrupt to it, and rings it once itself when it is there: the client hears by that of a new epoch (C-NF-11).
- A driver that was taken over can ring as often as it likes, where the interrupts of the card are bounded. That burns this cell's time. It can do as much harm by sending nothing, so it is accepted; rings that bring nothing are counted, and said in the log (C-NF-12).

**What calls cost.** Between two turns this cell hears one caller. `Begin` and `About` are answered at once and are not counted against a lane's share: a lane can have as many calls waiting as it has threads, and each is a few microseconds.

**What one lane can tell of another:** that there is traffic, by how long its turn takes. The card shows that to everybody in any case. Ports and flows tell it nothing, since it shares neither.

**Counts,** for each lane: packets and bytes each way, refused by reason, lost for want of a slot. What is refused also goes to the log, at most one line a second for each lane.

## 8. When something goes wrong

- *The driver was started again:* the card's slots are all ours again and are given anew. What was under way is lost. Lanes notice nothing but the gap.
- *A lane was started again:* the region stays, as with the driver (network §7). What its predecessor had in our hands is finished before the new one's `Begin` is answered, and then its flows are forgotten: the new stack has no connections, and answers to the old one's are for nobody.
- *A lane says something wrong* (a slot twice, a length that doesn't fit): the call is refused as a whole and counted. Nobody else notices.
- *This cell fails:* it is always started again, as the driver (`Again::Always`), since a stranger's packet might be the cause. It also fails closed: without it there is no way from a stack to the card at all.

## 9. How it is checked

*The judgement* is one function: the packet's first bytes, the lane, its rules and addresses, the flow if there is one, and the answer is a verdict. Against it stands a second one, written from §4 alone as a plain list of conditions, and both have to agree for random packets, for good ones with one or two fields changed, and for each length from nought to 128. Each refusal of §4, each way in of §5 and each limit of §6 has a test that fails without it.

*The whole* is checked against a model that keeps who has each slot and which flows there are, with random lanes, card and uplink, restarts of each at any time, and a region that changes between any two reads. What must always hold: no packet out with a source that isn't the lane's; none in to a lane that has neither flow nor rule for it; no slot of two parties; no lane without its turn for more than one round.

*On a boot,* two lanes and an uplink in the trial, and the peer at the cable's other end, which checks every packet that arrives and sends some that must not get through: for the other lane's port, with our own address as the source, answers to questions nobody asked. Then one lane floods, and the other's echo has to come within its time. This cell, the driver and each lane are started again meanwhile.

The trial's plan is full at 32 entries. Before this the limit has to be raised, or the trial divided into two plans, which would also make a boot's parts shorter. The second is proposed.

## 10. Numbers wanted

Under KVM, each at least three times: what one packet costs at 64 and 1514 bytes, and which part of that is the copy; the longest wait of a quiet lane beside one that floods; the reserve for a gigabit each way. If the copy is the largest part, [vectors](columen-vectors.md) come first and a shared region last.

## 11. Steps

1. The judgement and the flows, on the host. Nothing of it needs a cell.
2. The rounds and the slots, on the host, over the driver's client and a card in software.
3. The trial's division, then the cell, its entry and the boot check.
4. The numbers.

Then the uplink with ARP and DHCP, and then the first stack with UDP. The supervisor gets two things: what an entry listens to (§7), and a secret that stays the same for all instances of an entry. The root task makes that from the words that the kernel drew for it, and keeps them; each supervisor of this start of the machine is told the same; and each entry gets what a hash of that with its own number gives, so that it learns no other's. No new `unsafe`, and nothing is asked of the kernel.

## 12. What the review said

2027-01-02, no High. *C-NF-1 (Medium):* fixed blocks show which persona a connection is from: drawn by chance for each start and each network (§2). *C-NF-2 (Medium):* four blocks are too few to pick a port from: all 63 are given out, and the resolver is told not to rest on it (§2). *C-NF-3 (Medium to Low):* a server never heard that its packets are too long (§5). *C-NF-4 (Low to Medium):* ways around *around here* by broadcast, by IPv6 and by addresses within addresses (§4), and by a lying network (§6). *C-NF-5 (Low):* a forged reset could have cut a silent connection's time to nothing (§5). Of the three questions: what else sharing ports costs is in §2; holding the router to an address of the plan adds little, bounding the prefixes does (§6); 2 hours and 4 minutes stay, as mail that waits in silence needs them. *Of step 3*, no High and no Medium: a change of rights ends the instance (§4), and a network that changes again and again is said (C-NF-13, §13).

## 13. As built

*Step 1, `columen/cells/filter`:* `packet` (what a packet says), `address`, `judge` (rules and ways in), `ports` (whose each port is), `flows`, `secret` (SipHash-2-4). What the sections above leave open, and how it is:

- A packet that goes out has exactly the bytes that it says. What comes in may have more, as short frames are filled up; the lane gets the packet and not the rest, and an error is read no further than it says it goes.
- To either of DHCP's ports nobody but the uplink sends, whatever port it is from: a server there looks at no more than that.
- Also refused are 0/8 and 240/4 as a source, `::/96` both ways, the network's own first address, our own addresses within a `64:ff9b::/96` or `2002::/16` one, and `64:ff9b:1::/48` is *around here*: who made it knows alone where it goes.
- Where a lane may both ask and serve, what it sends from its server's port makes no flow, or strangers' questions would fill them with answers. An *in* rule has no echo: nobody here answers one. That is for the uplink, if it is wanted.
- A flow whose first packet is not a connection's first is taken to be answered: this cell was started again in its middle.

*Step 2, in the same crate:* `rounds` (who has which slot, and whose turn it is), `uplink` (what is believed of the network), `queue`. The cell around them will hear who calls between two steps, and give the card what there is after each round. How it is, where the sections above leave it open:

- The card's slots are two halves, the first to be filled and the second to be sent.
- **When the card has no free slot** whoever's turn it is keeps it, with what is left of its share and no new one. Else whoever comes first after each slot that gets free would have them all. Who calls is answered all the same.
- A lane has at most 64 slots. It gets its packet with nought before it, and is never told of the router's hardware address.
- A lane that begins has all its slots at once: nothing of its memory is ever half used between two steps.
- Who is next on the way is not asked for yet: if nobody knows, the packet comes back as `Refused` at once. Since the uplink is there it waits a second for its answer.
- There are up to 16 addresses in place of 8, as each lane has its own of IPv6 and a local one.

*Step 3, the cell:* `calls` (what is said to it), `service` (who may say what), `client` (for a stack and for the uplink) and the program. It maps the card's region and each lane's, and its tables are in statics, as the flows of eight lanes take half a MiB.

- **Who has which rights** is by bits of the badge until there is a cell that knows the personas' (§3): a lane, the uplink, *the internet*, *around here*. So there are only rules *out* so far, and no ports below 1024.
- The uplink says what the network is in up to 32 facts a message (an address, the router, who has which hardware address), all of them or none; the first message of a new network forgets the old one. Its notification rings for nothing yet: waiting there ends when the filter does, and so it hears of the next one and says everything again.
- A lane asks for its address and ports with `About`, whose first word grows with each change of them. Each change rings its notification, and the number is in each answer to `Exchange` too, so that nobody asks for nothing.
- **A lane that hears callers of its own** (a stack) listens to this cell (columen-supervisor.md §18): its notification is the plan's, which outlives both, and it gets none with `Begin`. A filter that begins rings all of those once, whatever the one before did, as they may wait for it.
- After a turn that did something it hears one caller without waiting, and it talks to the driver when there was nothing more to do, or everybody had a turn.
- **The driver's bell** was lost if it rang while an answer to a lane was handed over (columen-supervisor.md §18), and the frames waited for the next one. Repaired on 2027-01-02, after this cell was on main; the first numbers under KVM (columen-tcp.md §12) are from before.
- **How long a driver is waited for that may not be there** is 50 ms, five times a second. First it was 1 ms. On the software machine a driver's first answer often takes longer, and a call that is given up is not only lost: the driver works on it on its own reserve, and the next call found it slow again. So the cell once heard nothing of a good driver for minutes.
- **The log is this cell's slowest neighbour.** It works on the time of who calls it, and when this cell's 600 µs are used up nothing goes on for up to 5 ms. The first version waited for 2 ms: under the flood 655 lines were lost for 50 that arrived, and in one of seven boots not one of some kind did. Now it waits for 20 ms, says one line at a time with a quarter of a second between, leaves the log alone for two seconds after one that did not arrive, and says that one again. So a log that never answers costs the lanes a hundredth of the time. But all of them wait for those 20 ms, and a lane can bring that about by sending what is refused (C-NF-14, Low). Better would be a log that takes a line without an answer, or a ring of them in shared memory; that is owed.
- What goes to the log: how many packets of a lane were refused, how many frames were for nobody, when the driver rings for nothing more than a thousand times a second, and when the network became another one more than once in a minute. An uplink that was taken over can end all connections that way as often as it likes; it could as well say nothing at all, so that is only said (C-NF-13).

*On a boot* there is a second plan, for a supervisor that the root task starts in the place of the trial's first one when that is done (`supervisor/src/trial_network_plan.rs`). Its eight entries are the log, two lanes, the uplink, a witness, this cell, the driver and the devices' manager. One core has 13 parts in 100 left for the filter beside what the system's plan has out: 600 µs in every 5 ms. The checks:

| check | what has to be so |
|---|---|
| `another-plan-is-started` | the same endpoints, another program and plan |
| `each-lane-has-its-own-ports` | no block is both's, and all but the lowest are given out |
| `each-lane-has-its-own-packets` | answers come to who asked, whole; what a lane may not send (another's port, another's source, no rule, no way, itself, fragments) is refused for that reason; and what the peer sends besides reaches nobody |
| `a-neighbour-is-found` | one of the two sends to somebody in the same network besides, whom the uplink asked for |
| `a-flood-leaves-the-other-its-turn` | the one goes on while the other fills every slot it has |
| `lanes-go-on-over-another-driver` | neither the filter nor a lane was started again, and the ports are the same |
| `another-filter-gives-the-same-ports` | while the flood goes on |
| `nobody-notices-another-uplink` | neither the filter nor a lane was started again, and the address is the same |
| `another-in-a-lane-has-its-ports` | its instance is another, and the other lane's is not |
| `what-was-refused-is-in-the-log` | of both lanes, and the frames for nobody |

The peer (`scripts/columen-cells-peer.py`) checks each packet that gets out, and sends what must not come in: to a port nobody asked from, from somebody else's address and our own, to an address that isn't here, fragments, a wrong sum, one shorter than it says, and a hundred at once.
