//! Whoever has a lane of the network in the boot test, and whoever says what
//! the network is (`columen_supervisor::trial::packets`).

use columen_filter::address::Address;
use columen_filter::calls::Fact;
use columen_filter::client::{Begun, Filter, No};
use columen_filter::packet::Why;
use columen_filter::rounds::{Done, BEFORE, LONGEST};
use columen_net::{Give, Wakes, SLOT};
use columen_rt::arch::own::counter;
use columen_rt::cap::{CNode, Cap, Kernel, Notification};
use columen_rt::ipc;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_supervisor::trial::network::{byte, PEER};
use columen_supervisor::trial::packets::{
    ANSWER, ASK, BITS, DISCARD, ECHO, FAR, FIRST, NEIGHBOUR, NEVER, OWN, ROUTER,
};

/// How many slots are for packets that come, and as many after them for
/// those that go.
const WAYS: u8 = 16;
const MANY: usize = 16;
/// How many answers it waits for, and for how many of its batches.
const WAITS: usize = 16;
const BATCHES: u32 = 40;
/// Where the notification comes in the CNode for it: the first slot is the
/// kernel's.
const INSIDE: u32 = 1;
/// How long the two headers are: of IPv4 and of UDP.
const IP: usize = 20;
const HEADS: usize = 28;
const ROOM: usize = 1500;

/// What it found wrong, if anything.
pub type Wrong = u64;

/// What is wrong.
pub mod wrong {
    /// An answer that there should not be.
    pub const CALL: u64 = 1;
    /// A slot came back that was not given, or not in that way.
    pub const SLOT: u64 = 2;
    /// It could say what the network is.
    pub const SAID: u64 = 3;
    /// What came is not for it.
    pub const NOT_ITS: u64 = 4;
    /// What came is not as it was sent.
    pub const OTHER: u64 = 5;
    /// What came is what may reach nobody.
    pub const CAME: u64 = 6;
    /// It came twice.
    pub const TWICE: u64 = 7;
    /// The lane has other ports than before, or none.
    pub const PORTS: u64 = 8;
    /// Something that can't be in this program.
    pub const HERE: u64 = 9;
    /// It was refused, or not, against the rules: with what it was told.
    pub const RULES: u64 = 0x20;
}

/// Whom it asks, and what else it does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Somebody in the internet, one packet in a batch.
    Quiet,
    /// The router, which is around here, and it sends all it can besides.
    Floods,
}

/// A packet that was asked.
#[derive(Clone, Copy)]
struct Asked {
    number: u64,
    port: u16,
    bytes: u16,
    at: u64,
    batches: u32,
}

/// What it has to tell.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    /// Answers that were right.
    pub good: u64,
    /// Packets that were refused as they had to be.
    pub refused: u64,
    /// Those that went to who says nothing.
    pub flooded: u64,
    /// The longest time that an answer took.
    pub worst: u64,
    /// Those that no answer came for in time.
    pub late: u64,
}

/// One that has a lane.
pub struct Lane<'a, G: Gate> {
    k: Kernel<'a, G>,
    kind: Kind,
    filter: Filter,
    shared: Mapped,
    /// Where the notification comes: the only thing in here.
    cnode: Cap<CNode>,
    begun: Option<(Begun, Cap<Notification>)>,
    /// Its blocks of ports, once it was told of any.
    pub blocks: u64,
    /// It was told them in this epoch.
    is_told: bool,
    /// A bit for each slot that the filter has.
    given: u32,
    /// What is to become of those that go: refused for this, or sent.
    hopes: [Option<Why>; MANY],
    asked: [Option<Asked>; WAITS],
    first: u64,
    next: u64,
    due: u64,
    /// See [`Counts`].
    pub counts: Counts,
}

/// A packet to send.
struct Sends {
    from: [u8; 4],
    port: u16,
    to: [u8; 4],
    to_port: u16,
    kind: u8,
    bytes: u16,
    /// The two bytes of the header that say what part of a packet it is.
    part: u16,
}

impl<'a, G: Gate> Lane<'a, G> {
    /// By this way, with the memory shared with the filter, and a CNode with
    /// nothing in it.
    pub fn new(
        k: Kernel<'a, G>,
        (kind, way): (Kind, Service),
        shared: Mapped,
        cnode: Cap<CNode>,
    ) -> Lane<'a, G> {
        let first = counter();
        Lane {
            k,
            kind,
            filter: Filter(way),
            shared,
            cnode,
            begun: None,
            blocks: 0,
            is_told: false,
            given: 0,
            hopes: [None; MANY],
            asked: [None; WAITS],
            first,
            next: first,
            due: 0,
            counts: Counts::default(),
        }
    }

    /// The filter's epoch, if there is one.
    pub fn epoch(&self) -> u64 {
        self.begun.map_or(0, |(begun, _)| begun.epoch)
    }

    /// Send what it has, take what came, and wait until it is woken or its
    /// next batch is due, which is `apart` after the last one.
    ///
    /// # Errors
    /// What is wrong, or nought if the filter ended under way.
    pub fn round(&mut self, apart: u64) -> Result<(), Wrong> {
        let (begun, bell) = self.begins()?;
        let mut gives = [(0, Give::Fill); 2 * MANY];
        let mut count = 0usize;
        let mut give = |what| {
            *gives.get_mut(count)? = what;
            count = count.saturating_add(1);
            Some(())
        };
        for slot in (0..WAYS).filter(|slot| self.given & bit(*slot) == 0) {
            give((slot, Give::Fill)).ok_or(wrong::HERE)?;
        }
        let now = counter();
        let is_due = now >= self.due;
        if self.is_told {
            let given = self.given;
            let slots = WAYS..WAYS.saturating_mul(2);
            let mut free = slots.filter(|slot| given & bit(*slot) == 0);
            if is_due {
                self.forgets();
                let (asks, never) = (self.asks(now), self.never());
                for (sends, hope) in asks.map(|a| (a, None)).into_iter().chain([never]) {
                    let Some(slot) = free.next() else {
                        break;
                    };
                    self.write(slot, &sends, hope).ok_or(wrong::HERE)?;
                    give((slot, Give::Send(sends.bytes))).ok_or(wrong::HERE)?;
                }
            }
            if self.kind == Kind::Floods {
                for slot in free {
                    let sends = Sends {
                        to: FAR,
                        to_port: DISCARD,
                        bytes: LONGEST,
                        ..self.plain(self.port(0))
                    };
                    self.write(slot, &sends, None).ok_or(wrong::HERE)?;
                    give((slot, Give::Send(sends.bytes))).ok_or(wrong::HERE)?;
                    self.counts.flooded = self.counts.flooded.saturating_add(1);
                }
            }
        }
        if is_due {
            self.due = now.saturating_add(apart);
        }
        let gives = gives.get(..count).ok_or(wrong::HERE)?;
        let wakes = Wakes {
            filled: true,
            sent: self.kind == Kind::Floods,
        };
        let backs = self
            .filter
            .exchange(&self.k, (begun.epoch, wakes), gives, counter());
        let backs = backs.map_err(|no| self.ended(no))?;
        for (slot, _) in gives {
            self.given |= bit(*slot);
        }
        let now = counter();
        for (slot, how) in backs.iter() {
            if self.given & bit(slot) == 0 {
                return Err(wrong::SLOT);
            }
            self.given &= !bit(slot);
            match (slot.checked_sub(WAYS), how) {
                (None, Done::Filled(bytes)) => self.takes(slot, bytes, now)?,
                (Some(n), Done::Sent) if self.hope(n).is_none() => {}
                (Some(n), Done::Refused(why)) if self.hope(n) == Some(why) => {
                    self.counts.refused = self.counts.refused.saturating_add(1);
                }
                (Some(_), Done::Sent) => return Err(wrong::RULES),
                (Some(_), Done::Refused(why)) => {
                    let why = u64::from(why.number()).saturating_add(1);
                    return Err(wrong::RULES.saturating_add(why));
                }
                _ => return Err(wrong::SLOT),
            }
        }
        // Nought means that the filter ended, which the next call says too.
        let _ = ipc::wait(&self.k, bell, self.due);
        self.is_told = self.is_told || self.asks_who()?;
        Ok(())
    }

    fn hope(&self, n: u8) -> Option<Why> {
        self.hopes.get(usize::from(n)).copied().flatten()
    }

    /// Why the call was none: nought if the filter ended.
    fn ended(&mut self, no: No) -> Wrong {
        match no {
            No::Anew | No::Call(_) => {
                self.begun = None;
                0
            }
            _ => wrong::CALL,
        }
    }

    fn begins(&mut self) -> Result<(Begun, Cap<Notification>), Wrong> {
        if let Some(begun) = self.begun {
            return Ok(begun);
        }
        // What was there is of the filter before.
        let _ = self.cnode.delete(&self.k, INSIDE);
        let into = columen_abi::SlotAddr::within(self.cnode.slot().index(), INSIDE);
        let into = into.ok_or(wrong::HERE)?;
        let begun = self.filter.begin(&self.k, into, counter());
        let begun = begun.map_err(|no| self.ended(no))?;
        if (begun.0.many, begun.0.longest) != (2 * WAYS, LONGEST) {
            return Err(wrong::CALL);
        }
        // It may have a lane, and say nothing of the network.
        match self.filter.tell(&self.k, &facts(), true, counter()) {
            Err(No::Refused) => {}
            Ok(()) => return Err(wrong::SAID),
            Err(no) => return Err(self.ended(no)),
        }
        self.given = 0;
        self.is_told = false;
        self.begun = Some(begun);
        Ok(begun)
    }

    /// Whether the filter knows by now who it is.
    fn asks_who(&mut self) -> Result<bool, Wrong> {
        let about = self.filter.about(&self.k, counter());
        let about = about.map_err(|no| self.ended(no))?;
        let Some(four) = about.four else {
            return Ok(false);
        };
        let [is, before] = [about.blocks, self.blocks];
        let others = !is & !1;
        if four != Address::four(OWN) || is == 0 || others == 0 || before != 0 && is != before {
            return Err(wrong::PORTS);
        }
        self.blocks = is;
        Ok(true)
    }

    /// Those that had no answer for long: the filter may have ended with
    /// them, or there was no room somewhere on the way.
    fn forgets(&mut self) {
        for place in &mut self.asked {
            let Some(asked) = place else {
                continue;
            };
            asked.batches = asked.batches.saturating_add(1);
            if asked.batches > BATCHES {
                *place = None;
                self.counts.late = self.counts.late.saturating_add(1);
            }
        }
    }

    /// The port at `n` of its first block.
    fn port(&self, n: u16) -> u16 {
        first_of(self.blocks).saturating_add(n)
    }

    fn plain(&self, port: u16) -> Sends {
        Sends {
            from: OWN,
            port,
            to: match self.kind {
                Kind::Quiet => FAR,
                Kind::Floods => ROUTER,
            },
            to_port: ECHO,
            kind: ASK,
            bytes: 60,
            part: 0,
        }
    }

    /// The next one that is to be answered.
    fn asks(&mut self, at: u64) -> Option<Sends> {
        let number = self.next;
        let n = number.checked_sub(self.first)?;
        let port = self.port(u16::try_from(n % 64).ok()?);
        let least = u64::try_from(HEADS.saturating_add(FIRST)).ok()?;
        let bytes = match n % 4 {
            0 => LONGEST.into(),
            1 => least,
            _ => (n.wrapping_mul(37) % 1_400).saturating_add(least),
        };
        let bytes = u16::try_from(bytes).ok()?;
        let place = self.asked.iter_mut().find(|place| place.is_none())?;
        *place = Some(Asked {
            number,
            port,
            bytes,
            at,
            batches: 0,
        });
        self.next = number.saturating_add(1);
        Some(Sends {
            bytes,
            ..self.plain(port)
        })
    }

    /// One that may reach nobody, each time another, and what it is to be
    /// told of it.
    fn never(&self) -> (Sends, Option<Why>) {
        let port = self.port(1);
        let plain = Sends {
            kind: NEVER,
            ..self.plain(port)
        };
        let (sends, why) = match self.next.saturating_sub(self.first) % 6 {
            0 => {
                let port = first_of(!self.blocks & !1);
                (Sends { port, ..plain }, Why::Port)
            }
            1 => {
                let from = NEIGHBOUR;
                (Sends { from, ..plain }, Why::Source)
            }
            2 if self.kind == Kind::Quiet => {
                let to = ROUTER;
                (Sends { to, ..plain }, Why::NoRule)
            }
            // It may ask there, and nobody has said where that is.
            2 => {
                let to = NEIGHBOUR;
                (Sends { to, ..plain }, Why::NoWay)
            }
            3 => (Sends { to: OWN, ..plain }, Why::Place),
            // Another follows.
            4 => {
                let part = 0x2000;
                (Sends { part, ..plain }, Why::Fragment)
            }
            // The rest of one.
            _ => (Sends { part: 1, ..plain }, Why::Fragment),
        };
        (sends, Some(why))
    }

    /// Write it into this slot.
    fn write(&mut self, slot: u8, it: &Sends, hope: Option<Why>) -> Option<()> {
        let number = match it.kind {
            ASK => self.next.saturating_sub(1),
            _ => self.next,
        };
        let mut packet = [0u8; ROOM];
        let packet = packet.get_mut(..it.bytes.into())?;
        let (heads, inside) = packet.split_at_mut_checked(HEADS)?;
        let named = [it.kind, 0].into_iter().chain(number.to_le_bytes());
        for (to, from) in inside.iter_mut().zip(named) {
            *to = from;
        }
        for (at, to) in inside.iter_mut().enumerate().skip(FIRST) {
            *to = byte(number, at);
        }
        let (ip, udp) = heads.split_at_mut_checked(IP)?;
        let length = it.bytes.checked_sub(20)?;
        let words = [it.port, it.to_port, length, 0];
        fill(udp, words);
        let all = sum(sum(length.into(), &it.from), &it.to);
        let all = sum(sum(all.saturating_add(UDP.into()), udp), inside);
        // Nought would say that there is none.
        let check = if all == 0xffff { 0xffff } else { !folded(all) };
        fill(udp, [it.port, it.to_port, length, check]);
        let [a, b] = [it.from, it.to].map(|[a, b, c, d]| [[a, b], [c, d]].map(u16::from_be_bytes));
        let ([a, b], [c, d]) = (a, b);
        let hops = u16::from_be_bytes([64, UDP]);
        let words = |check| [0x4500, it.bytes, 0, it.part, hops, check, a, b, c, d];
        fill(ip, words(0));
        let check = !folded(sum(0, ip));
        fill(ip, words(check));
        *self.hopes.get_mut(usize::from(slot.checked_sub(WAYS)?))? = hope;
        self.shared.write_bytes(start_of(slot), packet)
    }

    /// Look at a packet that came: at a copy.
    fn takes(&mut self, slot: u8, bytes: u16, now: u64) -> Result<(), Wrong> {
        let mut packet = [0u8; ROOM];
        let packet = packet.get_mut(..bytes.into()).ok_or(wrong::OTHER)?;
        let read = self.shared.read_bytes(start_of(slot), packet);
        read.ok_or(wrong::HERE)?;
        let (ip, rest) = packet.split_at_checked(IP).ok_or(wrong::OTHER)?;
        let (udp, inside) = rest.split_at_checked(8).ok_or(wrong::OTHER)?;
        let from = match self.kind {
            Kind::Quiet => FAR,
            Kind::Floods => ROUTER,
        };
        let port = |at| {
            let two = udp.get(at..).and_then(|rest| rest.first_chunk::<2>());
            two.map_or(0, |two| u16::from_be_bytes(*two))
        };
        let ends = ip.iter().skip(12).copied();
        if !ends.eq(from.into_iter().chain(OWN)) || port(0) != ECHO {
            return Err(wrong::NOT_ITS);
        }
        let named = inside.split_first_chunk::<2>().and_then(|(kind, rest)| {
            let number = rest.first_chunk::<8>()?;
            Some((*kind, u64::from_le_bytes(*number)))
        });
        let ([kind, _], number) = named.ok_or(wrong::OTHER)?;
        if kind != ANSWER {
            return Err(wrong::CAME);
        }
        let mut rest = inside.iter().enumerate().skip(FIRST);
        if !rest.all(|(at, is)| *is == !byte(number, at)) {
            return Err(wrong::OTHER);
        }
        let is = |asked: &Option<Asked>| asked.is_some_and(|a| a.number == number);
        if let Some(asked) = self.asked.iter_mut().find(|p| is(p)).and_then(Option::take) {
            if (asked.bytes, asked.port) != (bytes, port(2)) {
                return Err(wrong::OTHER);
            }
            let took = now.saturating_sub(asked.at);
            self.counts.worst = self.counts.worst.max(took);
            self.counts.good = self.counts.good.saturating_add(1);
        } else if (self.first..self.next).contains(&number) {
            // It came twice, if none is late.
            self.counts.late = self.counts.late.checked_sub(1).ok_or(wrong::TWICE)?;
        }
        // Else it is for the instance before this one, by the same port.
        Ok(())
    }
}

/// What the network is.
fn facts() -> [Fact; 3] {
    let router = Address::four(ROUTER);
    [
        Fact::Address(Address::four(OWN), BITS, None),
        Fact::Router(router),
        Fact::Neighbour(router, PEER),
    ]
}

/// Whoever says what the network is: to this filter, and to the next one.
pub struct Tells<'a, G: Gate> {
    k: Kernel<'a, G>,
    filter: Filter,
    cnode: Cap<CNode>,
}

impl<'a, G: Gate> Tells<'a, G> {
    /// By this way, with a CNode with nothing in it.
    pub fn new(k: Kernel<'a, G>, way: Service, cnode: Cap<CNode>) -> Tells<'a, G> {
        Tells {
            k,
            filter: Filter(way),
            cnode,
        }
    }

    /// Say it to the filter that is there: its epoch, and what wakes this
    /// cell, which fails once that one has ended.
    ///
    /// # Errors
    /// As [`Lane::round`].
    pub fn says(&self) -> Result<(u64, Cap<Notification>), Wrong> {
        let why = |no| match no {
            No::Anew | No::Call(_) => 0,
            _ => wrong::CALL,
        };
        let _ = self.cnode.delete(&self.k, INSIDE);
        let into = columen_abi::SlotAddr::within(self.cnode.slot().index(), INSIDE);
        let into = into.ok_or(wrong::HERE)?;
        let (begun, bell) = self.filter.begin(&self.k, into, counter()).map_err(why)?;
        // It has no lane, and two others do.
        match self.filter.about(&self.k, counter()) {
            Err(No::Refused) if begun.many == 2 => {}
            Err(no @ (No::Anew | No::Call(_))) => return Err(why(no)),
            _ => return Err(wrong::SAID),
        }
        let told = self.filter.tell(&self.k, &facts(), true, counter());
        told.map_err(why)?;
        Ok((begun.epoch, bell))
    }
}

const UDP: u8 = 17;

/// The first port of the first of these blocks.
fn first_of(blocks: u64) -> u16 {
    u16::try_from(blocks.trailing_zeros())
        .ok()
        .and_then(|block| block.checked_mul(1024))
        .unwrap_or(0)
}

/// Where the packet in a slot begins.
fn start_of(slot: u8) -> usize {
    let each = usize::try_from(SLOT).unwrap_or(0);
    usize::from(slot)
        .saturating_mul(each)
        .saturating_add(BEFORE)
}

fn bit(slot: u8) -> u32 {
    1u32.checked_shl(slot.into()).unwrap_or(0)
}

fn fill<const N: usize>(to: &mut [u8], words: [u16; N]) {
    for (to, from) in to.as_chunks_mut::<2>().0.iter_mut().zip(words) {
        *to = from.to_be_bytes();
    }
}

/// The sum that the internet's protocols are checked by, over these bytes
/// too: folded to less than 17 bits each time.
fn sum(before: u32, bytes: &[u8]) -> u32 {
    let mut all = before;
    for two in bytes.chunks(2) {
        let word = match two {
            [a, b] => u16::from_be_bytes([*a, *b]),
            [a] => u16::from_be_bytes([*a, 0]),
            _ => 0,
        };
        all = all.saturating_add(word.into());
    }
    folded(all).into()
}

fn folded(all: u32) -> u16 {
    let once = (all & 0xffff).saturating_add(all >> 16);
    let twice = (once & 0xffff).saturating_add(once >> 16);
    u16::try_from(twice).unwrap_or(0)
}
