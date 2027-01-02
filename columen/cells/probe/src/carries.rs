//! Whoever has the network in the boot test
//! (`columen_supervisor::trial::network`): it asks a peer at the other end
//! of the cable, which sends each frame back in another form, and frames of
//! its own, some of which no card may bring.

use columen_net::client::{Begun, Network, No};
use columen_net::{Back, Give, Wakes, LONGEST, SHORTEST, SLOT};
use columen_rt::arch::own::counter;
use columen_rt::cap::{CNode, Cap, Kernel, Notification};
use columen_rt::ipc;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_supervisor::trial::network::{
    byte, ADDRESS, ANSWER, ASK, FIRST, KIND, OWN, PEER, PROTOCOL,
};

/// How many slots are for frames that come, and as many after them for
/// those that go.
const WAYS: u8 = 16;
/// How many frames it asks at once, a moment apart.
const ASKS: usize = 4;
/// How many answers it waits for.
const WAITS: usize = 16;
/// As many bytes as a frame has, and more, in words of four.
const ROOM: usize = LONGEST as usize + 2;

/// Where the notification comes in the CNode for it: the first slot is the
/// kernel's.
const INSIDE: u32 = 1;

/// What it found wrong, if anything.
pub type Wrong = u64;

/// A frame that was asked, and for how many batches it was waited for.
#[derive(Clone, Copy)]
struct Asked {
    number: u64,
    bytes: u16,
    batches: u32,
}

/// What it has to tell.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    /// Answers that were right.
    pub good: u64,
    /// The peer's own frames.
    pub own: u64,
    /// Slots that came back empty.
    pub empty: u64,
    /// How often it was woken.
    pub woken: u64,
}

/// One that has the network.
pub struct Carries<'a, G: Gate> {
    k: Kernel<'a, G>,
    network: Network,
    shared: Mapped,
    /// Where the notification comes: the only thing in here.
    cnode: Cap<CNode>,
    begun: Option<(Begun, Cap<Notification>)>,
    /// A bit for each slot that the driver has.
    given: u128,
    asked: [Option<Asked>; WAITS],
    /// The numbers of this instance's frames: the first, the next.
    first: u64,
    next: u64,
    /// Those it waits for no more, whose answers may still come.
    late: u64,
    /// When the next ones are asked.
    due: u64,
    /// See [`Counts`].
    pub counts: Counts,
}

impl<'a, G: Gate> Carries<'a, G> {
    /// By this way, with the memory shared with the driver, and a CNode
    /// with nothing in it.
    pub fn new(
        k: Kernel<'a, G>,
        way: Service,
        shared: Mapped,
        cnode: Cap<CNode>,
    ) -> Carries<'a, G> {
        let first = counter();
        Carries {
            k,
            network: Network(way),
            shared,
            cnode,
            begun: None,
            given: 0,
            asked: [None; WAITS],
            first,
            next: first,
            late: 0,
            due: 0,
            counts: Counts::default(),
        }
    }

    /// The epoch, if there is one.
    pub fn epoch(&self) -> u64 {
        self.begun.map_or(0, |(begun, _)| begun.epoch)
    }

    /// Ask a few, take what came, and wait until it is woken or the next
    /// are due, which is `apart` after the last ones.
    ///
    /// # Errors
    /// What is wrong, or nought if the driver ended under way.
    pub fn round(&mut self, apart: u64) -> Result<(), Wrong> {
        let (begun, bell) = self.begins()?;
        let now = counter();
        let mut gives = [(0, Give::Fill); 2 * WAYS as usize];
        let mut to = gives.iter_mut();
        let mut count = 0usize;
        for slot in (0..WAYS).filter(|slot| self.is_ours(*slot)) {
            *to.next().ok_or(20u64)? = (slot, Give::Fill);
            count = count.saturating_add(1);
        }
        if now >= self.due {
            self.due = now.saturating_add(apart);
            self.forgets();
            let given = self.given;
            let slots = WAYS..WAYS.saturating_mul(2);
            let free = slots.filter(|slot| given & bit(*slot) == 0);
            for slot in free.take(ASKS) {
                let Some(bytes) = self.asks(slot) else {
                    break;
                };
                *to.next().ok_or(20u64)? = (slot, Give::Send(bytes));
                count = count.saturating_add(1);
            }
        }
        let gives = gives.get(..count).ok_or(20u64)?;
        let wakes = Wakes {
            filled: true,
            sent: false,
        };
        let with = (begun.epoch, wakes);
        let went = self.network.exchange(&self.k, with, gives, now);
        let backs = match went {
            Ok(backs) => backs,
            Err(No::Anew | No::Call(_)) => {
                self.begun = None;
                return Err(0);
            }
            Err(_) => return Err(1),
        };
        for (slot, _) in gives {
            self.given |= bit(*slot);
        }
        for (slot, how) in backs.iter() {
            if self.given & bit(slot) == 0 || (how == Back::Sent) != (slot >= WAYS) {
                return Err(2);
            }
            self.given &= !bit(slot);
            match how {
                Back::Sent => {}
                Back::Empty => self.counts.empty = self.counts.empty.saturating_add(1),
                Back::Filled(bytes) => self.takes(slot, bytes)?,
            }
        }
        if ipc::wait(&self.k, bell, self.due).is_ok() {
            self.counts.woken = self.counts.woken.saturating_add(1);
        }
        Ok(())
    }

    /// Whether the cable is in, and the driver counted what came.
    ///
    /// # Errors
    /// As [`Carries::round`].
    pub fn link(&mut self) -> Result<(), Wrong> {
        match self.network.link(&self.k, counter()) {
            Ok(link) if link.is_in && link.came[0] != 0 && link.sent[0] != 0 => Ok(()),
            Ok(_) => Err(3),
            Err(No::Anew | No::Call(_)) => Err(0),
            Err(_) => Err(1),
        }
    }

    fn begins(&mut self) -> Result<(Begun, Cap<Notification>), Wrong> {
        if let Some(begun) = self.begun {
            return Ok(begun);
        }
        // What was there is of the driver before.
        let _ = self.cnode.delete(&self.k, INSIDE);
        let into = columen_abi::SlotAddr::within(self.cnode.slot().index(), INSIDE);
        let begun = self.network.begin(&self.k, into.ok_or(21u64)?, counter());
        let begun = match begun {
            Ok(begun) => begun,
            Err(No::Call(_) | No::Anew) => return Err(0),
            Err(_) => return Err(1),
        };
        let is = (begun.0.address, begun.0.longest, begun.0.slots);
        if is != (ADDRESS, LONGEST, 2 * WAYS) {
            return Err(4);
        }
        // An instance before this one may have given it some.
        self.given = begun.0.given;
        self.begun = Some(begun);
        Ok(begun)
    }

    fn is_ours(&self, slot: u8) -> bool {
        self.given & bit(slot) == 0
    }

    /// Those that had no answer for long: the driver may have ended with
    /// them, or the peer had no room.
    fn forgets(&mut self) {
        for place in &mut self.asked {
            let Some(asked) = place else {
                continue;
            };
            asked.batches = asked.batches.saturating_add(1);
            if asked.batches > 40 {
                *place = None;
                self.late = self.late.saturating_add(1);
            }
        }
    }

    /// Write the next frame into this slot: its length.
    fn asks(&mut self, slot: u8) -> Option<u16> {
        let number = self.next;
        let n = number.checked_sub(self.first)?;
        let bytes = match n % 8 {
            0 => LONGEST,
            1 => FIRST,
            2 => 60,
            _ => u16::try_from(n.wrapping_mul(37) % 1_490)
                .ok()?
                .saturating_add(FIRST),
        };
        let place = self.asked.iter_mut().find(|place| place.is_none())?;
        *place = Some(Asked {
            number,
            bytes,
            batches: 0,
        });
        self.next = number.saturating_add(1);
        let mut frame = [0u8; ROOM];
        let head = PEER.into_iter().chain(ADDRESS).chain(PROTOCOL);
        let head = head.chain([ASK, 0]).chain(number.to_le_bytes());
        for (to, from) in frame.iter_mut().zip(head) {
            *to = from;
        }
        for (at, to) in frame.iter_mut().enumerate().skip(FIRST.into()) {
            *to = byte(number, at);
        }
        let from = usize::from(slot).checked_mul(usize::try_from(SLOT).ok()?)?;
        for (at, four) in (from..).step_by(4).zip(frame.chunks_exact(4)) {
            self.shared
                .write32(at, u32::from_ne_bytes(four.try_into().ok()?))?;
        }
        Some(bytes)
    }

    /// Look at a frame that came: at a copy, since the card can write to
    /// the slot at any time.
    fn takes(&mut self, slot: u8, bytes: u16) -> Result<(), Wrong> {
        let mut frame = [0u8; ROOM];
        let slot_bytes = usize::try_from(SLOT).unwrap_or(0);
        let from = usize::from(slot).saturating_mul(slot_bytes);
        for (at, four) in (from..).step_by(4).zip(frame.chunks_exact_mut(4)) {
            let word = self.shared.read32(at).ok_or(22u64)?;
            four.copy_from_slice(&word.to_ne_bytes());
        }
        let frame = frame.get(..bytes.into()).ok_or(5u64)?;
        let head = ADDRESS.into_iter().chain(PEER).chain(PROTOCOL);
        if !head.eq(frame.iter().copied().take(SHORTEST.into())) {
            return Err(6);
        }
        if bytes < FIRST {
            // The shortest there is, of the peer's own.
            self.counts.own = self.counts.own.saturating_add(1);
            return if bytes == SHORTEST { Ok(()) } else { Err(7) };
        }
        let kind = frame.get(usize::from(KIND)).copied();
        let number = frame.get(16..24).and_then(|n| n.try_into().ok());
        let number = u64::from_le_bytes(number.ok_or(23u64)?);
        let turned = if kind == Some(ANSWER) { 0xff } else { 0 };
        let mut rest = frame.iter().enumerate().skip(FIRST.into());
        if !rest.all(|(at, is)| *is == byte(number, at) ^ turned) {
            return Err(8);
        }
        match kind {
            Some(OWN) => self.counts.own = self.counts.own.saturating_add(1),
            Some(ANSWER) => {
                let is = |asked: &Option<Asked>| asked.is_some_and(|a| a.number == number);
                if let Some(place) = self.asked.iter_mut().find(|place| is(place)) {
                    if place.take().is_none_or(|asked| asked.bytes != bytes) {
                        return Err(9);
                    }
                    self.counts.good = self.counts.good.saturating_add(1);
                } else if (self.first..self.next).contains(&number) {
                    // It came twice, if none is late.
                    self.late = self.late.checked_sub(1).ok_or(10u64)?;
                }
                // Else it is for the instance before this one.
            }
            _ => return Err(11),
        }
        Ok(())
    }
}

fn bit(slot: u8) -> u128 {
    1u128.checked_shl(slot.into()).unwrap_or(0)
}
