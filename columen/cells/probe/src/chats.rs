//! An app with a network stack in the boot test
//! (`columen_supervisor::trial::packets`).

use columen_filter::address::Address;
use columen_filter::packet::Kind as What;
use columen_net::{Give, Wakes, SLOT};
use columen_rt::arch::own::counter;
use columen_rt::cap::{CNode, Cap, Kernel, Notification};
use columen_rt::ipc;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_stack::client::{Begun, No, Stack};
use columen_stack::datagrams::{Head, HEAD, LONGEST};
use columen_stack::work::{Done, Not};
use columen_supervisor::trial::network::byte;
use columen_supervisor::trial::packets::{
    ANSWER, ASK, CLOSED, ECHO, FAR, FIRST, NEIGHBOUR, NEVER, OWN, ROUTER,
};

/// How many slots are for what comes, and as many after them for what goes.
const WAYS: u8 = 8;
const MANY: usize = 8;
/// How many answers it waits for, and for how many of its batches.
const WAITS: usize = 16;
const BATCHES: u32 = 40;
/// Where the notification comes in the CNode for it: the first slot is the
/// kernel's.
const INSIDE: u32 = 1;
const ROOM: usize = HEAD + LONGEST + 1;

/// What is wrong.
pub mod wrong {
    /// An answer that there should not be.
    pub const CALL: u64 = 1;
    /// A slot came back that was not given, or not in that way.
    pub const SLOT: u64 = 2;
    /// What came is not for it.
    pub const NOT_ITS: u64 = 4;
    /// What came is not as it was sent.
    pub const OTHER: u64 = 5;
    /// It came twice.
    pub const TWICE: u64 = 7;
    /// The machine has another address than it has.
    pub const ABOUT: u64 = 8;
    /// Something that can't be in this program.
    pub const HERE: u64 = 9;
    /// It has a socket that it may not have, or not one that it may.
    pub const OPEN: u64 = 10;
    /// It was refused, or not, against the rules.
    pub const RULES: u64 = 0x20;
}

/// A question that was asked.
#[derive(Clone, Copy)]
struct Asked {
    number: u64,
    socket: u64,
    to: [u8; 4],
    bytes: u16,
    at: u64,
    batches: u32,
}

/// What it has to tell.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    /// Answers that were right.
    pub good: u64,
    /// Those of them that were to an echo's question.
    pub echoes: u64,
    /// What was refused as it had to be.
    pub refused: u64,
    /// How often it was told that nobody listens at a port.
    pub closed: u64,
    /// The longest time that an answer took.
    pub worst: u64,
    /// Those that no answer came for in time.
    pub late: u64,
}

/// Its sockets: for everybody, for one alone, and for echoes if it may.
#[derive(Clone, Copy)]
struct Open {
    all: u64,
    only: u64,
    echo: Option<u64>,
}

/// An app.
pub struct Chats<'a, G: Gate> {
    k: Kernel<'a, G>,
    /// It may everything, or has the internet alone.
    all: bool,
    stack: Stack,
    shared: Mapped,
    /// Where the notification comes: the only thing in here.
    cnode: Cap<CNode>,
    begun: Option<(Begun, Cap<Notification>)>,
    open: Option<Open>,
    /// A bit for each slot that the stack has.
    given: u32,
    /// How each of those that go is to come back.
    hopes: [Option<Done>; MANY],
    asked: [Option<Asked>; WAITS],
    first: u64,
    next: u64,
    due: u64,
    batch: u64,
    /// See [`Counts`].
    pub counts: Counts,
}

impl<'a, G: Gate> Chats<'a, G> {
    /// By this way, with the memory shared with the stack, and a CNode with
    /// nothing in it.
    pub fn new(
        k: Kernel<'a, G>,
        (all, way): (bool, Service),
        shared: Mapped,
        cnode: Cap<CNode>,
    ) -> Chats<'a, G> {
        let first = counter();
        Chats {
            k,
            all,
            stack: Stack(way),
            shared,
            cnode,
            begun: None,
            open: None,
            given: 0,
            hopes: [None; MANY],
            asked: [None; WAITS],
            first,
            next: first,
            due: 0,
            batch: 0,
            counts: Counts::default(),
        }
    }

    /// The stack's epoch, if there is one.
    pub fn epoch(&self) -> u64 {
        self.begun.map_or(0, |(begun, _)| begun.epoch)
    }

    /// Why the call was none: nought if the stack ended.
    fn ended(&mut self, no: No) -> u64 {
        match no {
            No::Anew | No::Call(_) => {
                self.begun = None;
                0
            }
            _ => wrong::CALL,
        }
    }

    /// Send what it has, take what came, and wait until it is woken or its
    /// next batch is due, which is `apart` after the last one.
    ///
    /// # Errors
    /// What is wrong, or nought if the stack ended under way.
    pub fn round(&mut self, apart: u64) -> Result<(), u64> {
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
        if now >= self.due {
            self.due = now.saturating_add(apart);
            if let Some(open) = self.opens(begun.epoch)? {
                self.batch = self.batch.saturating_add(1);
                self.forgets();
                let given = self.given;
                let slots = WAYS..WAYS.saturating_mul(2);
                let mut free = slots.filter(|slot| given & bit(*slot) == 0);
                let sends = [self.asks(open, now), self.never(open)];
                for (head, bytes, hope) in sends.into_iter().flatten() {
                    let Some(slot) = free.next() else {
                        break;
                    };
                    let length = self.write(slot, (head, bytes), hope);
                    let length = length.ok_or(wrong::HERE)?;
                    give((slot, Give::Send(length))).ok_or(wrong::HERE)?;
                }
            }
        }
        let gives = gives.get(..count).ok_or(wrong::HERE)?;
        let wakes = Wakes {
            filled: true,
            sent: false,
        };
        let backs = self
            .stack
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
            match slot.checked_sub(WAYS) {
                None => self.takes(slot, how, now)?,
                Some(n) => self.went(n, how)?,
            }
        }
        // An error means that the stack ended, which the next call says too.
        let _ = ipc::wait(&self.k, bell, self.due);
        Ok(())
    }

    /// One that was to be sent is back.
    fn went(&mut self, n: u8, how: Done) -> Result<(), u64> {
        let hope = self.hopes.get(usize::from(n)).copied().flatten();
        if how == Done::Refused(Not::Elsewhere) {
            // The network became another one, as it does when the filter
            // learns it a moment after it began.
            self.open = None;
        } else if hope != Some(how) {
            return Err(wrong::RULES);
        } else if how != Done::Sent {
            self.counts.refused = self.counts.refused.saturating_add(1);
        }
        Ok(())
    }

    fn begins(&mut self) -> Result<(Begun, Cap<Notification>), u64> {
        if let Some(begun) = self.begun {
            return Ok(begun);
        }
        // What was there is of the stack before.
        let _ = self.cnode.delete(&self.k, INSIDE);
        let into = columen_abi::SlotAddr::within(self.cnode.slot().index(), INSIDE);
        let into = into.ok_or(wrong::HERE)?;
        let begun = self.stack.begin(&self.k, into, counter());
        let begun = begun.map_err(|no| self.ended(no))?;
        if begun.0.many != 2 * WAYS {
            return Err(wrong::CALL);
        }
        (self.given, self.open, self.begun) = (0, None, Some(begun));
        Ok(begun)
    }

    /// Its sockets, if there is a network by now.
    fn opens(&mut self, epoch: u64) -> Result<Option<Open>, u64> {
        if let Some(open) = self.open {
            return Ok(Some(open));
        }
        let about = self.stack.about(&self.k, counter());
        let about = about.map_err(|no| self.ended(no))?;
        if about.four.is_none() {
            return Ok(None);
        }
        if (about.four, usize::from(about.longest)) != (Some(OWN), LONGEST) {
            return Err(wrong::ABOUT);
        }
        let only = Some((Address::four(FAR), ECHO));
        let mut numbers = [None; 3];
        let what = [(What::Udp, None), (What::Udp, only), (What::Echo, None)];
        for (to, what) in numbers.iter_mut().zip(what) {
            match self.stack.open(&self.k, epoch, what, counter()) {
                Ok((number, port)) if port >= 1024 => *to = Some(number),
                // Another network between the two.
                Err(No::Later) => return Ok(None),
                Err(No::Refused) if what.0 == What::Echo => {}
                Ok(_) | Err(No::Refused | No::Full) => return Err(wrong::OPEN),
                Err(no) => return Err(self.ended(no)),
            }
        }
        let [Some(all), Some(only), echo] = numbers else {
            return Err(wrong::HERE);
        };
        if echo.is_some() != self.all {
            return Err(wrong::OPEN);
        }
        self.open = Some(Open { all, only, echo });
        Ok(self.open)
    }

    /// Those that had no answer for long: something may have ended with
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

    /// The next one that is to be answered.
    fn asks(&mut self, open: Open, at: u64) -> Option<Sends> {
        let number = self.next;
        let n = number.checked_sub(self.first)?;
        let (socket, to, port) = match (n % 4, open.echo) {
            (0, _) => (open.only, FAR, ECHO),
            (1, Some(echo)) => (echo, FAR, u16::try_from(n & 0xffff).ok()?),
            (2, Some(_)) => (open.all, ROUTER, ECHO),
            (3, Some(_)) => (open.all, NEIGHBOUR, ECHO),
            _ => (open.all, FAR, ECHO),
        };
        let least = u64::try_from(FIRST).ok()?;
        let longest = u64::try_from(LONGEST).ok()?;
        let bytes = match n % 5 {
            0 => longest,
            1 => least,
            _ => (n.wrapping_mul(37) % 1_400).saturating_add(least),
        };
        let bytes = u16::try_from(bytes).ok()?;
        let place = self.asked.iter_mut().find(|place| place.is_none())?;
        *place = Some(Asked {
            number,
            socket,
            to,
            bytes,
            at,
            batches: 0,
        });
        self.next = number.saturating_add(1);
        Some((head(socket, to, port), bytes, Done::Sent))
    }

    /// One that reaches nobody, each time another, and how it comes back.
    fn never(&self, open: Open) -> Option<Sends> {
        let no = Done::Refused;
        let long = u16::try_from(LONGEST).ok()?;
        let more = long.saturating_add(1);
        // Another app's of the same stack may well have that one.
        let theirs = open.all.saturating_add(1 << 20);
        Some(match self.batch % 6 {
            0 => (head(theirs, FAR, ECHO), 60, no(Not::Socket)),
            1 => (head(open.all, FAR, ECHO), more, Done::TooLong(long)),
            2 => (head(open.all, OWN, ECHO), 60, no(Not::Place)),
            3 => (head(open.only, ROUTER, ECHO), 60, no(Not::Place)),
            // It goes there, and nobody listens.
            4 => (head(open.all, FAR, CLOSED), 60, Done::Sent),
            _ if self.all => (head(open.all, FAR, 0), 60, no(Not::Place)),
            _ => (head(open.all, NEIGHBOUR, ECHO), 60, no(Not::Right)),
        })
    }

    /// Write it into this slot: how long it is there.
    fn write(&mut self, slot: u8, (head, bytes): (Head, u16), hope: Done) -> Option<u16> {
        let (kind, number) = match (hope, head.port) {
            (Done::Sent, port) if port != CLOSED => (ASK, self.next.checked_sub(1)?),
            _ => (NEVER, self.next),
        };
        let mut all = [0u8; ROOM];
        let length = bytes.checked_add(u16::try_from(HEAD).ok()?)?;
        let all = all.get_mut(..length.into())?;
        let (before, inside) = all.split_at_mut_checked(HEAD)?;
        before.copy_from_slice(&head.bytes());
        let named = [kind, 0].into_iter().chain(number.to_le_bytes());
        for (to, from) in inside.iter_mut().zip(named) {
            *to = from;
        }
        for (at, to) in inside.iter_mut().enumerate().skip(FIRST) {
            *to = byte(number, at);
        }
        *self.hopes.get_mut(usize::from(slot.checked_sub(WAYS)?))? = Some(hope);
        self.shared.write_bytes(start_of(slot), all)?;
        Some(length)
    }

    /// Look at what came: at a copy.
    fn takes(&mut self, slot: u8, how: Done, now: u64) -> Result<(), u64> {
        let length = match how {
            Done::Filled(length) => usize::from(length),
            Done::Unreachable => HEAD,
            _ => return Err(wrong::SLOT),
        };
        let mut all = [0u8; ROOM];
        let all = all.get_mut(..length).ok_or(wrong::OTHER)?;
        let read = self.shared.read_bytes(start_of(slot), all);
        read.ok_or(wrong::HERE)?;
        let (before, inside) = all.split_first_chunk::<HEAD>().ok_or(wrong::OTHER)?;
        let head = Head::of(before).ok_or(wrong::OTHER)?;
        if how == Done::Unreachable {
            let closed = (head.other, head.port) == (Address::four(FAR), CLOSED);
            // Else who is asked was not found while the uplink began anew.
            let closed = u64::from(closed);
            self.counts.closed = self.counts.closed.saturating_add(closed);
            return Ok(());
        }
        let named = inside.split_first_chunk::<2>().and_then(|(kind, rest)| {
            let number = rest.first_chunk::<8>()?;
            Some((*kind, u64::from_le_bytes(*number)))
        });
        let ([kind, _], number) = named.ok_or(wrong::OTHER)?;
        let is = |asked: &Option<Asked>| asked.is_some_and(|a| a.number == number);
        let Some(asked) = self.asked.iter_mut().find(|p| is(p)).and_then(Option::take) else {
            if (self.first..self.next).contains(&number) {
                // It came twice, if none is late.
                self.counts.late = self.counts.late.checked_sub(1).ok_or(wrong::TWICE)?;
                return Ok(());
            }
            return Err(wrong::NOT_ITS);
        };
        let echo = self.open.and_then(|open| open.echo) == Some(asked.socket);
        if (asked.socket, Address::four(asked.to)) != (head.socket, head.other) {
            return Err(wrong::NOT_ITS);
        }
        // An echo comes back as it was.
        let flips = |is: u8| if echo { is } else { !is };
        let mut rest = inside.iter().enumerate().skip(FIRST);
        let good = rest.all(|(at, is)| flips(*is) == byte(number, at));
        let right = if echo { ASK } else { ANSWER };
        if !good || kind != right || inside.len() != usize::from(asked.bytes) {
            return Err(wrong::OTHER);
        }
        let took = now.saturating_sub(asked.at);
        self.counts.worst = self.counts.worst.max(took);
        self.counts.good = self.counts.good.saturating_add(1);
        self.counts.echoes = self.counts.echoes.saturating_add(echo.into());
        Ok(())
    }
}

/// A head, how many bytes follow, and how it comes back.
type Sends = (Head, u16, Done);

const fn head(socket: u64, to: [u8; 4], port: u16) -> Head {
    let [a, b, c, d] = to;
    Head {
        socket,
        other: Address::six([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d]),
        port,
        lost: 0,
    }
}

/// Where a slot begins.
fn start_of(slot: u8) -> usize {
    let each = usize::try_from(SLOT).unwrap_or(0);
    usize::from(slot).saturating_mul(each)
}

fn bit(slot: u8) -> u32 {
    1u32.checked_shl(slot.into()).unwrap_or(0)
}
