# Columen: the cell that finds out who we are in a network

Design, 2027-01-02, before any code, with the review of the same day worked in (§12). It is the *uplink* of [the network filter](columen-network-filter.md) §6: that one believes what it is told about the network, and this one finds it out. Until it exists the boot test's uplink says fixed numbers.

## 1. What it is, and what not

One cell, `uplink`, for one card. It asks the network for an address (DHCP), finds the router and the neighbours (ARP), and later the same for IPv6. It tells the filter what it found, and whoever may ask which name servers there are.

It is the only one that reads these protocols, which anybody in the same network can send to us. So it has nothing worth having: no persona's packet, no file, no secret but one to draw numbers from. It can't give anybody a right, and the filter checks each thing that it says (filter §6).

Not here: joining a Wi-Fi network and its keys (Aura's), names (each stack's resolver), a tunnel (a lane of its own later), and a server of any kind.

## 2. Its way to the network

It is a lane of the filter with the right `UPLINK`, and what it shares with the filter are whole frames, and only some. The filter looks at each, as it does for the others, with a list as short as this:

| | goes out | comes in |
|---|---|---|
| ARP (0x0806) | 42 bytes for Ethernet and IPv4, the sender's hardware address the card's in both places, and its IPv4 address ours or nought; an answer goes to one host and not to all; ten a second at most | the same form, to us or to all |
| DHCP | UDP from port 68 to 67, from nought or from an address of ours, which are also the only ones inside; the hardware address inside is the card's; the messages `DISCOVER`, `REQUEST` and `DECLINE` and no others, with the options 50, 53, 54, 55 and 57, each once; four a second at most, and one `DECLINE` in ten seconds | from 67 to 68, to us or to all |
| IPv6, later | router and neighbour messages and those of group membership, with 255 hops or 1 as each wants | the same kinds |

**So an uplink that was taken over harms the local network no more than one client that looks honest** (C-UL-1): it can't claim the router's address to other hosts, or take all of a server's addresses with invented names: servers count by the identifier (61) if there is one, and else by the card. Nor can it have them all set aside as taken, which is what a `DECLINE` does to an address (C-UL-3). It can say to the filter that the router's address is ours, but then that is the only one, every stack loses its network, and the log says it. What is above the two bounds is refused and counted.

**Nor can it say that the router's address is ours** (C-UL-4). Which address is ours the filter knows from the uplink alone. So it lets the uplink speak for that address by ARP only after it has seen itself that nobody else does: the card asked three times who has it, as nobody, at least half a second apart, and for a second after the last one no other card had said that it does. That has to be seen anew for another address, after the cable was pulled, and by another filter. Somebody who says later that they have it is heard as RFC 5227 (§2.4) has it: once in ten seconds is nothing, and with the second time the uplink may no longer speak for it. So whoever has an address keeps it, and the worst is an address of a machine that is switched off, which any client could take.

All else is refused for it as for a stack: `Kind`. A DHCP packet that comes in reaches no stack, whoever asked from port 68. What comes in for the uplink has the same turn as all that comes in, and a slot of the uplink's: if it has none empty the frame is lost. So a flood of ARP costs this cell its own time and nobody a packet, beside the turn that any flood takes (filter §7).

**The filter asks it** for a neighbour that it doesn't know. The question is a list in the filter of up to 32 addresses, four for each lane, which the uplink fetches with a call, `Wanted`, when its notification rings. It answers by `More`. What nobody answered for a second comes back to its lane as `NoWay`.

## 3. ARP

RFC 826, with what hostile networks taught since:

- **Only an answer to what was asked counts,** and only the first within a second of the question. Nothing that comes unasked puts anybody in the table: not a greeting, not a question of somebody else's. That costs one question now and then and takes away the cheapest forgery. Whoever is quicker than the true one still wins. Nothing in this protocol helps against that, and TLS is there for it.
- **An address that is known changes its owner only after the old one is gone.** When another answers for it, the old one is asked directly, three times in three seconds; if it answers it stays, and a line in the log says that two claim the same address. For the router that line is a warning.
- **Known for 20 minutes,** and asked for again directly a minute before, if a lane still sent there. The filter says with `Wanted` which were used. At most 64, of which the one used longest ago goes, and never the router.
- **We answer** questions for our own IPv4 address and for no other, at most ten a second. The answer goes to who asked and never to all.
- **Is the address free?** Before an address from DHCP is used it is asked for three times, as RFC 5227 wants. If somebody has it the server is told (`DHCPDECLINE`), and we begin again after ten seconds. If somebody takes it later we defend it once in ten seconds and say so in the log. We don't give it up, or anybody could take us off the network by one frame.

## 4. DHCP

RFC 2131, as a client and nothing else.

- **What is believed** of an answer: our address, its prefix (option 1), the router (3), up to three name servers (6), how long it is ours (51, 58, 59), who said so (54) and the longest packet (26, from 1280 to 1500). It has to be from port 67, with our transaction's number, our hardware address and the magic word, and an option may not reach beyond the end. Each of these once; a second one makes the packet no good. After we took an offer only its server (54) can grant or refuse it; when the lease is renewed, only that one and only directly to us, until all are asked.
- **What is not,** though many clients do. *Routes (121, 249):* with them anybody in the network can lead traffic past a tunnel (CVE-2024-3661). We have one router and no table. *Names, domains, a proxy's address (252), time servers, files to boot from:* they are somebody's wish about what this machine does, from a stranger.
- **What is said about us** is as little as RFC 7844 has it: no name, no maker, no list of options that gives the system away but the eight above in one order for all, and no identifier (61): the server knows us by the hardware address, which the network sees anyway.
- **The number of a transaction** and the waits are drawn by the cell's secret, which is this start's own. The secret stays the same for each instance, so the counter goes in with it: a second instance doesn't say the same numbers.
- **Waits** are 4, 8, 16, 32 and then 64 seconds, each up to a second more or less. Nobody asks faster because a network says no.
- **An address is ours until its time is over.** At half of it the one server is asked, at seven eighths all; when it is over the filter is told that we have none, and every stack hears of it. Less than a minute, or more than a week, is taken as a minute or a week.
- **The first good offer is taken.** To wait for more would cost each start a second, and a forger is as quick as a true one.

**An address set by hand** comes from the plan at first, and from Curia's settings later. Then no DHCP is spoken. It is asked whether the address is free all the same.

**When no server answers** there is no address of the kind 169.254 for now: the machine has none, and the next question comes at its time.

## 5. What it says, and to whom

*The filter* gets the network whole (`Network`) when an address, its prefix or the router is another, and only then; each of these ends all connections. Neighbours come with `More`.

*The stacks* learn the address, the name servers, the longest packet and whether the cable is in from the filter, by its `About`, whose number grows at each change. This cell tells them nothing: it answers nobody, and has no service. (The note had a call `State` here at first. Then each stack would have had two places to ask, and a second way into the cell that reads the network.)

*The log* has each change, and each claim on an address of ours or the router's.

## 6. When something goes wrong

- *This cell is started again.* It was the only one that knew the lease. But the filter still has what it was told, goes on with it, and says it to the uplink when that begins: our address, prefix and router. The new instance asks for that address again (the protocol calls it a reboot), which takes one question and one answer. Until then, and if it is granted, nothing changes and no connection is lost. What a filter says is checked like an answer of a server: the two don't trust each other.
- *If this cell doesn't come back,* the filter would go on with an address that is no longer ours. So it is told how long it may: the time that is left of the lease goes along with `Network`, and is a day at most. When it is over the filter forgets the network itself. Every renewal says it anew.
- *The filter is started again.* The uplink's wait ends; it begins again and says everything. This is as in the boot test now.
- *The cable is pulled and put in.* It may be another network now. The filter passes on that the link changed. The old address isn't thrown away: it is asked for again as above and the router by ARP, and if both answer as before, all goes on. A `DHCPNAK`, or nobody within four seconds, and we begin from nothing.

## 7. What a hostile network can do

| | what comes of it |
|---|---|
| give us any address, router, name servers | we are in its network, as with every client. The filter holds the prefix to /8 to /30, so it can't make the internet *around here* |
| forge ARP as the router, before the true one answers | our packets go to it; TLS. Once the true one is known it can't be replaced as long as it answers |
| a flood of ARP or DHCP | this cell's own time, and its turn among what comes in |
| a new lease each minute, each time another | all connections end each minute. It could as well send nothing. The log says it (C-NF-13) |
| a packet that breaks this cell | it is started again, with the same address. It has no way to a persona's packet, and a broken one can say to the filter only what §6 there allows |

## 8. On whose time

It has a slice among the others and no reserve, since nothing it does is urgent: all waits are in seconds. Its memory is fixed: 64 neighbours, 32 questions, one lease. Everything it does is one step for one frame, one call or one time that has come.

## 9. How it is built and checked

*Parts:* `arp` and `dhcp` are functions from bytes to what they say, and back, without state. `lease` and `table` are machines that get what was said and the time, and give what to send and when to be called next. The program around them has the lane, the wait and the calls.

*On the host:* each parser at every length, with each field wrong in turn, and against a second reading written from the RFC's table. The machines run against a network in software, which loses, doubles, delays and reorders, has a second server and a forger, and a clock that jumps to whatever comes next. What must always hold: no address used that wasn't granted and asked about; none after its time; no neighbour from a frame that nobody asked for; no more than so many frames in any minute; and with a network that answers honestly in the end, an address in the end.

*On a boot:* the peer becomes a router with DHCP and ARP, in the trial's second plan, in the place of the fixed numbers. The address is granted, the lanes get through, and the neighbour that is `NoWay` today answers. The peer also forges: an unasked answer for the router, an offer with another number, one with a route. The uplink is started again under way, and the lanes notice nothing. The lease is short enough to be renewed once in the boot.

## 10. What changes in the filter

A lane of frames beside those of packets, with §2's list; a packet that waits a second for its receiver; what it was told can be read by the uplink, and has an end; the link, the name servers and the longest packet are passed on. Its rule stays: it compares, and speaks no protocol. Nothing is asked of the kernel, and there is no new `unsafe`.

## 11. Steps

1. `arp` and `dhcp`, `table` and `lease`, on the host.
2. The filter's side (§10), on the host, over its model.
3. The cell, its entry and the boot check.
4. IPv6: router and neighbour messages, an address for each lane, as a part of this note to be written then.

## 12. What the review said

2027-01-02, no High. *C-UL-1 (Medium):* the filter holds an uplink to what this machine may say in the local network, not only to the card's address (§2). Also that only the chosen server grants (§4). Of the three questions: what the filter keeps ends with the lease, and after a day at the latest (§6); a router that is taken over by a spare one as it is usually done (VRRP) keeps its hardware address, so the old one isn't held on to in vain, and *forget it* comes with Curia's settings; a stack is the right one to ask for `State`, which says nothing of other lanes. For IPv6: no routes but the one router, and no name servers from a router's message, for the reason of §4.

## 13. As built

**Step 1 (2027-01-02):** the crate `columen/cells/uplink`, without its program: `arp` and `dhcp` read and write, `table` and `lease` keep, and `uplink` joins them: it is given frames, calls and the time, and gives frames and what to tell the filter and the log. 49 tests: each bit of an answer wrong in turn, a second reading of what we send, and 400 networks in software with losses, doubles, delays, two servers, cables pulled, this cell started again, and in every second one somebody who sees all we say and forges. They found two faults in `lease`: two states that ended in one step left the cell awake for nothing, and a lease that ended while it was asked for again was kept up to four seconds too long. 312 planted faults are caught, but for eight that change nothing.

What the code says more exactly than the sections above:

- *Ten ARP frames a second* (§2) are shared out: five questions, three answers, and what the lease needs, which is one. Questions beyond that wait, the router's first. An answer counts for a second after its question, however long the question had waited.
- *A lease counts* from when its offer was first taken, or from the first question for more time, so it is never longer here than at the server.
- *At half of the time* the server is asked directly, and only what it says directly counts. Each next question comes after half of what is left, and a minute at least.
- *After a cable came back* each neighbour that was known is asked directly, and stays until it doesn't answer. If no server says anything but the router answers with the same card, the address stays ours.
- *An instance that came after* knows address, prefix and router from the filter, and not the router's card. So if no server answers it within four seconds, the address is given up. The filter asks it anew for the neighbours that it uses (step 2).
- *A neighbour that is forgotten* to make place is told to the filter as gone.
- *After this cell or the cable came back* the address of before is asked for of everybody, as the protocol wants it, and whoever grants it first is believed, with its router and its names. So somebody in the same network can take us over at that moment, as at the first question (C-UL-2, Low). To ask only the server of before would need its name, which a new instance doesn't have, and a forger can say that name too.
- *An address of 169.254* from a server is refused, and so are networks of two addresses (/31, RFC 3021) for now, which are found between routers.

**Step 2 (2027-01-02), in the filter:** `frames` (which frames the uplink may send and get), `pace` (no more than so many in any second), `wants` (who is wanted), and the packets that wait in `rounds`.

- The uplink is one of the eight lanes, so there are seven for stacks. It has no ports, no address and no rules. What the network is can be said only by the lane that began as the uplink.
- *A packet whose receiver nobody knows* waits in its lane's slot for a second. When its receiver is known or gone all that wait are judged anew. At most 32 are wanted at a time, and four of a lane; a packet beyond that is `NoWay` at once.
- *Two calls more:* `LOOK` gives the cable, the card's address, and whom somebody wants or has sent to since the last time; `TOLD` gives what the uplink before this one had said. *Four facts more:* how long the network lasts (a day if nobody says, and a day at most), a neighbour that is gone, the name servers, the longest packet. A network whose time is over is forgotten, without a word from anybody.
- The paces of ARP and DHCP go on when the uplink begins anew, so it can't have more by that.
- *What is in a DHCP message is compared too* (C-UL-3, Medium, found by the review of this step). Most servers count their clients by the identifier (61) if there is one, so an uplink that was taken over could have had a new address four times a second, with one card. And a `DECLINE` sets an address aside for everybody. So there is no 61, neither from our own uplink nor past the filter; the options are the five of §2, each once and of its length; the room for names, which can hold options too, is nought; and there is one `DECLINE` in ten seconds, whoever began anew. In the uplink's own tests each frame that it sends goes through the filter's function.
- *The driver doesn't ring for a cable.* The filter asks it when the uplink looks, once a second at most, and the uplink looks every five seconds. A ring is owed by the driver.

**Step 3 (2027-01-02), the program and the boot test.** The program is a loop around `uplink`: look, say, exchange frames, and wait for the filter or for the next time. When the filter ended it begins with the next one and says everything again. An entry for it has the secret of §4, and shares 64 KiB with the filter.

In the boot test's second plan it has the place of the cell that said fixed numbers. The peer gives the address for a minute and wants to be asked again after ten seconds, and says which cards the router and one neighbour have. Before and after each true answer it lies: an offer with another number, a second offer, a grant of another server, a way around the router in each of them (121), ARP answers that come after the true one, and greetings of somebody who claims the same address. Whoever believed one would send packets to a card that isn't there, and the peer counts these. Three checks of the boot are new: a neighbour is found, and the address that nobody has is `NoWay`; nobody notices another uplink; and the peer was asked for an address, for the same one again, and for more time, and heard nothing that may not be sent.

*Who has our address* (C-UL-4, Medium, found by the review of this step; `proof` in the filter). The uplink shows it to the filter when another one is there, when the cable comes in, ten seconds after somebody else spoke for it, and when the filter kept a frame back; until then it asks for others as nobody, so that finding them doesn't wait. The peer of the boot asks whose the address is, and has to be told.

*An answer to nobody.* The first version didn't read an ARP answer whose receiver is nought, and that is what a machine answers to who asks as nobody. So an address that somebody had would have been used if its owner only answered. The network in software had hidden it, as its machines spoke up by a second frame, which real ones don't.

*Its lines* are few and each is said once, so one that the log didn't take was lost for good; a whole boot missed the one with our address. Now each waits until it arrived (`owes` in the log's crate, for every cell that has such lines), and is tried again six seconds later.

The first boot found that `Work`, with the packets that wait, had outgrown the filter's stack of 32 KiB, on which it was made before it went to its static. A larger stack was no answer: the next build made two copies of it there. Now what belongs to the lanes goes to its static a lane at a time, and the build fails if a lane's part or the rest has more than 5 KiB.
