# Columen: TCP in a persona's stack

Design, 2027-01-02, reviewed (§11), before any code. TCP is a part of the cell [`stack`](columen-stack.md), beside UDP. The [system's spec](atrium-microkernel-system.md) §7 has decided that it follows FreeBSD's. This note says what of that is taken over and what isn't, what an app and its stack say to each other about a connection, and how it is known to be right.

## 1. What is taken from FreeBSD, and what isn't

Three ways were weighed:

| | `smoltcp` (Rust, 0BSD) | FreeBSD's default stack | FreeBSD's `rack.c` |
|---|---|---|---|
| how long | 10,600 lines with its tests | some 13,000 in eight files | 24,900 in one file, besides those |
| loss recovery | Reno or CUBIC; no selective acknowledgements (its README) | SACK, PRR, CUBIC with HyStart++ | RACK and tail loss probes (RFC 8985), paced |
| what it has met | small devices | thirty years of the internet | a large video service |

**The default stack is followed, and its way to find out what is lost is replaced by RFC 8985's**, written from the RFC. The default one counts three later acknowledgements, so the last packets of an answer are found missing only by the long timer, 200 ms and more: that is what a person feels on a bad Wi-Fi. RACK goes by time and covers that, and does away with half of the special cases. `rack.c` itself is mostly pacing, options and measurements for one use, and isn't followed. `smoltcp` is not taken, as without selective acknowledgements one lost packet costs a round trip each; it is a good second peer for the tests (§9).

*Followed* means: for each function that is taken over the file says which one and of which commit, and its special cases are gone through one by one. Each is written anew in Rust, or is on a list of what was left out, with the reason. The code is under BSD's licence, and its notice comes along.

*Left out:* urgent data as such (the bytes come in their place, and the mark is ignored, as RFC 6093 advises), TCP Fast Open (its cookie lets a server know us again), T/TCP's remains, MD5 signatures, offload to a card, `tcp_hpts`, the socket layer, and everything that is set by `sysctl`: there is one value, in the code.

## 2. An app's two rings

A datagram has a slot. A connection has two **rings**, one for what goes out and one for what comes, in the memory that app and stack share. The app says where, when it opens the connection: each is a power of two from 4 KiB to 4 MiB. So

- **whoever wants to be fast pays for it.** A server 50 ms away at 200 Mbit/s needs 1.25 MB on the way, and this is the app's memory and not the stack's;
- **the stack keeps no bytes.** What was sent stays in the app's ring until the other end has it, and is read there again if it was lost. What came too early is written to its place in the ring at once, and only the gaps are remembered. With that no stranger can have the stack hold memory for them;
- **no other app's bytes** are ever near, as before.

*What the stack must not believe:* the ring's bytes may change at any time. They are copied once into the lane's slot, and the sum is taken over what was written, as for datagrams. An app that changes what it has sent already sends its peer something else the second time: its own matter. Places and lengths are checked at `Open`, once, and every later count against them. The stack never reads a number from the ring.

*How far each is* is said in calls and not in shared memory, in bytes since the connection began, with 64 bits. TCP's own numbers, which go round after 4 GiB, never leave the stack.

## 3. What an app says

Three more calls beside §3 of the stack's note, and `Exchange` gets words for connections:

- `Connect`: an address, a port, and the two rings. The answer is the socket's number. The right is the same as UDP's: the internet, or around here.
- `Exchange` takes for each connection where something changed one word of what, and the count: *written up to here*, *read up to here*, *no more will come* (the end of our direction), *drop it*. It gives back, for each where something changed: *the other has up to here*, *came up to here*, *the other ends its direction here*, and how the connection stands: under way, open, over, and if it failed, why: nobody there, refused, reset, no answer for too long, another network.
- `Close` frees the place. What was written still goes out if the app lives and leaves its ring alone: it hears when that is done, and only then gives the ring to something else.

**Every count from a call is checked** before anything of the call is done: *written up to* never goes back, and is at most the ring's length beyond what the other end has; *read up to* never goes back, and is at most what came. One that breaks this refuses the whole call, as a slot does that isn't the app's.

One call can so speak for 30 connections, and an app that writes a lot says it once for many packets. A stack with nothing new for an app doesn't wake it: it rings when bytes came, when the ring for going out is half empty again, and at each change of how it stands.

*When does a small piece go?* At once. An app that writes in small pieces puts them into the ring and says so once; *more comes* is a bit in that word for who knows better. If more than one piece shorter than a packet is on its way the next waits for an answer (Minshall's rule), so that a thousand calls don't make a thousand packets.

**The library** makes of this what Rust's `Read` and `Write` want, with a way to wait for several. An app that is a browser or a mail program uses TLS above it, in its own cell.

*Serving* comes as a second step, with the filter's rules for it: the right **serve**, `Listen` with one port that the right names, and `Accept`.

## 4. Strangers

What anybody can send from anywhere, in somebody else's name:

- **The first number** of each connection is RFC 6528's, from a secret of this start of the machine, both addresses, both ports, and a clock. The port is drawn (stack §3).
- **A reset** counts only if its number is exactly the next one. One that is merely within the window is answered by a *challenge*, and so is a new beginning within a connection, and an acknowledgement of what was never sent (RFC 5961).
- **How many challenges** are sent is counted for each connection and never for all together: one count for all told strangers which ports are in use (CVE-2016-5696). FreeBSD has done it in this way since, and so it is taken over.
- **An error by ICMP** ends no connection that is open, whatever it says (RFC 5927). While it begins, "nobody is there" is passed on as a hint, and ends it after the second try. "Too long" counts only if its quoted number is one that is on its way, and never leads below 1280.
- **Small packets:** what the other says it takes is never believed below 536 bytes, and a list of gaps has 32 places. If they are full, what would need one more is dropped as if it had been lost; only what joins a piece that is there is still taken. Many tiny pieces, each acknowledged by itself, are what has brought down others (CVE-2019-11477 to 11479).
- **A window that stays shut** costs the app that wrote there its own ring and a probe each minute. Nobody else has a part in it.
- **To a port where nobody is** nothing is answered, as with UDP. A packet that belongs to one of our flows but to no connection any more (§6) is answered by a reset, which only whoever we were talking to can cause.

## 5. Time

*Found lost* is a packet when one that was sent later has arrived, and a quarter of a round trip has gone by since (RFC 8985, where this grows if packets are merely out of order). RACK wants the time of each packet, and 4 MiB on the way are 2,900 of them: so those that went one after the other within a sixteenth of a round trip share one of 32 entries, with the time of the last. If all 32 are taken, the two oldest become one. That can find a loss a little later, and never one that is none. So what a connection costs here doesn't depend on how small the other end wants its packets. After the last packet, and two round trips of silence, one more is sent to find out (the probe). Only if that stays unanswered the long timer runs: the round trip and four times its spread, 200 ms at least, 1 s before anything was measured, twice as long each time, and given up after 2 minutes while it begins, and after 12 tries, some 5 minutes, once it is open, as with FreeBSD. An app may ask for less or more. What counts is the time that the machine was awake: a laptop that sleeps for a night loses no connection by that alone.

*How much may be on its way:* CUBIC (RFC 9438), 10 packets at first (RFC 6928), HyStart++ (RFC 9406), and PRR (RFC 6937) while something is being sent again. If everything turns out to have arrived after all, the step back is undone (RFC 3522 and 4015, by time stamps).

*Bursts:* the lane has 16 slots for what goes, so no more than 24 KiB leaves at once. That is a bound for a burst and, on a fast network, maybe for the speed: with the filter's turn every 5 ms at the worst, 16 packets each are 38 Mbit/s. So the count of slots and who wakes whom have to be measured first (§9), and a larger lane is a change of the plan alone. Real pacing comes after that if the numbers ask for it.

*An acknowledgement* goes after every second full packet, after 40 ms, and at once if something is missing or out of order.

*A clock of its own:* time stamps (RFC 7323) are offered, with a start that is drawn for each connection, or they would tell everybody how long the machine is up and which connections are one machine's. Nothing else that goes out follows the time since the start either, neither the port nor the window.

*Silent for long:* an app can have a probe sent every so many seconds, at least 15. By itself nothing is sent: the filter keeps a flow for 2 hours and 4 minutes.

*Many timers:* each connection has one time at which it is to be looked at next, the earliest of its own. All of them stand in a heap; the cell's receive ends at the first. So a thousand quiet connections cost nothing.

## 6. When something ends

- **A connection** that we ended first waits for one minute and keeps its port so long (stack §3 has two minutes for UDP; the same count, 320, holds for both). It is 40 bytes in a table of its own, besides who it was with: what comes late is acknowledged from there, at most five times a second for each, as in §4. The same holds for the resets to what belongs to no connection any more.
- **The app:** its next instance's `Begin` drops all that it had open, each with a reset. Until then the stack goes on as the other end sees it: its ring is there as long as the cell's memory is. Without a next instance it is over when the other end or the long timer says so.
- **The stack:** all its connections are lost, as the system's §7.5 has it. Its next instance knows nothing of them, and answers what still comes for them with a reset, so the other end doesn't wait for an hour. The app hears of it with the epoch.
- **The filter** or the driver: some packets are lost, and nothing else happens.
- **Another network:** every connection is over at once, as *another network*. No reset is sent: it would go to the new network in the old one's name, and the filter stops it anyway. The same network again, after a cable or a sleep: it goes on.

## 7. Who pays

A connection is 3.3 KiB in the stack, most of it when what was sent and what of it has arrived. It has one of the same 64 places per app that UDP's sockets have, and all places are there from the beginning, 6.5 MiB for a stack with 32 apps, so that no app can use up another's. Turns go by bytes, as for datagrams, over all sockets of an app together: who opens 60 connections gets one app's share and not sixty. Within one app each connection has its turn. An acknowledgement has no turn and goes first, but 40 bytes count as 256 as before.

What comes is bounded by what the rings have room for, and the stack says no more to the other end than there is. An app that reads nothing fills its ring, and then its connection stands still, and nobody else's.

A connection that waits for its last minute (§6) has one of its app's 320 ports, and so there are never more than these.

## 8. What it can't know

- *Whoever is on the way* sees everything that isn't TLS, can change it, and can end every connection. That is TLS's, and for the last nothing helps.
- *An app that says it has read* what it hasn't loses its own bytes.
- *A router that forgets us* after a few minutes of silence, against RFC 5382: the app finds out by its next write, 5 minutes later at the worst. Who can't have that asks for probes.
- *A way that swallows long packets without a word:* after the second long timer for a full packet the next ones have 1220 bytes, and stay so for this connection (FreeBSD's `pmtud_blackhole`; RFC 8899 would do it better, and can come later).

## 9. How it is built and checked

*Parts*, all without a cell and without a clock of their own: `segment` (read and written; options), `numbers` (arithmetic that goes round, in one type that has no other), `gaps` (what came out of order; what the other has), `lost` (RACK and the probe), `pace` (CUBIC, HyStart++, PRR), `connection` (the states), `rings`, and the service above them.

*On the host:*

1. **Somebody who wants the smallest packets**, 536 bytes, with a ring of 4 MiB that is full: what the connection holds stays as it was (C-TCP-1).
2. **Two of ours** against each other, over a way that loses, delays, doubles, reorders and cuts, with a clock that is turned by hand. Always: what is read is what was written, in order, once; each connection comes to an end; nothing is acknowledged that didn't come; no more is on its way than both limits allow; no number is taken from a ring.
3. **Ours against `smoltcp`**, as a dependency of the tests alone.
4. **Somebody who guesses**, who sends anything with one of the numbers wrong: nothing changes but the count of challenges.
5. **Random bytes** into `segment`, and every bit of good ones changed.
6. **Proofs** with Kani: `numbers`, `gaps`, and that no place outside a ring is ever named.

*Against FreeBSD*, the gate: the same scripts of packets go to FreeBSD's stack in a virtual machine and to ours, and what both answer is compared: which, in which order, and how late by classes. Where they differ one of both is wrong, or the difference is on the list of §1. Scripts are written by us. Google's `packetdrill` is under the GPL: nothing of it or its tests is copied, it may at most be run beside.

*On a boot:* an app fetches some megabytes from the peer, whole, over a cable that loses one in fifty; one connects to where nobody is, and one to who never answers; one reads nothing; and driver, filter and stack are started again under way. When the stack is, in the middle of the megabytes, the peer has its reset within a second. That works because the filter still has the flow.

*In numbers,* under KVM: how fast one connection is, and sixteen; how much of a core it costs; how long 1 byte takes there and back; what one lost in a hundred costs. All of it beside FreeBSD on the same machine, which the system's §16.3 wants within 15%. **First of all**, before any of TCP is built, how many packets in a second go through driver, filter and stack as they are: if that is far too few, the way between these cells changes, and §2 and §3 with it.

## 10. Steps

1. The measurement above, with datagrams.
2. `segment`, `numbers`, `gaps`, with their tests and proofs.
3. `connection` for who begins, with `lost` and `pace`, in the model and against `smoltcp`.
4. The scripts against FreeBSD.
5. Rings, calls, library, and the boot.
6. The cell for [names](columen-names.md) asks long answers again by it.
7. Serving.
8. IPv6, with the uplink's.

## 11. What the review said

2027-01-02, no High.

- *C-TCP-1 (Medium):* the other end chooses how small the packets are, and with that how many times of sending RACK has to keep: 7,800 for one connection with 4 MiB. It is 32 entries now, whatever it chooses (§5).
- *Giving up:* two minutes are right for a beginning and short for an open connection: 12 tries, and the time asleep doesn't count (§5).
- *A page with counts that only the stack writes* and only the app reads is no breach of §2, as the app trusts its stack. Whether it is worth it the first measurement says.
- *An app that is gone for good:* its next `Begin` is enough as long as the plan stands; once servers hear of an end (C-ST-10) the stack resets by itself.
- Besides: the checks of every count (§3), what happens when the gaps are full (§4), the minute's table and its bound (§7), and the boot check for the reset (§9).

## 12. As built

So far the library, `columen/cells/tcp`, without a cell, without bytes and without a clock: steps 2 and 3 of §10 but for the proofs. `numbers`, `gaps` and `segment` are as in §9. `lost` is called `sent`; `trip` has the round trip and the timers' lengths, `pace` the window, and `connection` with `hears` and `goes` the rest.

**What is taken from where** (FreeBSD's `main` of 2 January 2027, read and written anew):

| ours | theirs | what is different |
|---|---|---|
| `hears_first` | `tcp_do_segment`, `SYN_SENT` | two that begin at once don't find each other; bytes beside a beginning are not taken, and come again |
| `hears_more`, `challenges` | `tcp_do_segment`, `tcp_send_challenge_ack` | five answers a second for one connection to all that can't be together; a segment without times, if they were agreed upon, counts as such |
| `is_answered`, `goes_on` | the same, and `tcp_sack_doack` | RACK in place of three equal answers; no D-SACK |
| `takes` | `tcp_reass` | nothing is kept; 32 gaps |
| `what_goes`, `what_is_new` | `tcp_output` | Minshall's rule in place of Nagle's |
| `was_long` | `tcp_timer_rexmt` | shorter packets come after the second time, and stay |
| `at_a_shut_window` | `tcp_timer_persist` | an old number without a byte asks, and not a byte that has no room |
| `asks_at` | `tcp_timer_keep` | eight times, ten seconds apart, only if the app wants it |
| `left_at` | `tcp_finwait2_timeout` | the same |
| `looks`, `probe` | `rack.c` has them; written from RFC 8985 | by pieces and not by packets (§5) |
| `pace` | `cc_cubic.c`, `cc_newreno.c`; written from RFC 9438, 9406 and 6937 | whole numbers |

*Left out besides §1's list:* D-SACK, in both directions (RFC 2883; that something went again for nothing is found by the times alone), ECN (RFC 3168; the filter would have to let its bits through), and growing the rings by themselves (`tcp_autorcvbuf`): their sizes are the app's.

**What the simulation found** while it was written: a window that no head can say (more than 64 KiB without a shift) had been announced again with each read, hundreds of times; who had left was dropped after a minute though much was still to go; and a sign of life was asked for at other times than `when` had said.

**Checked:** 20,000 connections between two of ours with rings from 4 to 512 KiB, packets from 536 to 8960 bytes, up to one in five lost, doubled, late by up to 300 ms, or nothing at all for up to 40 s: all arrived whole and came to an end (1,500 of them are in the tests). 300 with `smoltcp`. 100,000 guesses by somebody who knows the ports: nothing changed, and five answers. With one in a hundred lost 1.4 in a hundred go again; of packets that are only late none does.

**The first measurement** (§10 step 1), on girivs-ubuntu under KVM on 2 January 2027, e5628e6ca built with `COLUMEN_SPEEDS`: three boots, eight times one second each. One app over stack, filter and driver, with 8 slots each way, beside the boot test's other cells; the peer is a Python script.

| in a second | least | median | most | calls of the app (median) |
|---|---|---|---|---|
| datagrams of 1472 bytes out | 1,468 | 1,785 | 1,922 | 360 |
| the same in, at most 32 ahead | 264 | 325 | 368 | 98 |
| a small one there and back | 91 | 116, and in 7 of 24 seconds 598 to 836 | 836 | 215 |

That is 21 Mbit/s out and 4 in, and some 9 ms there and back: far too few. An app calls only every 3 ms, so what is counted here is mostly waiting, and not work: the filter has 600 µs in every 5 ms, and who rings for whom decides the rest. How much of it is the peer isn't known. So before the cells are judged by this it has to be found where a packet waits, with a time taken at each step of its way; what comes out of that may change the filter's time, its plan, or the way between the cells (§2, §3).

*A connection has 3.3 KiB* and not the 1.2 that were thought. Half would do with counts of 32 bits beside one of 64; that can come when somebody has many stacks.
