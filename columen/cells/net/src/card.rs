//! What a virtio network card wants (virtio 1.x, "Network Device").

use crate::{Back, Give, Is, Wakes, Wire, Wrong, AROUND, LONGEST, SHORTEST, SLOT};
use columen_virtio::pci::{Begins, Device, Lacks, Places, Registers, EVENTS};
use columen_virtio::ring::{Part, Ring, Shared};
use columen_virtio::{of_device, Buffer};

/// The features.
const SIZE: u64 = 1 << 3;
const ADDRESS: u64 = 1 << 5;
const STATUS: u64 = 1 << 16;

/// Where these are in the card's own registers.
const ADDRESS_AT: u32 = 0;
const STATUS_AT: u32 = 6;
const SIZE_AT: u32 = 10;
/// The bit of its status: the cable is in.
const CABLE: u16 = 1;

/// What the network layer's frames have: as much as a card has to be able
/// to do, and the most that the driver has room for.
const LEAST_SIZE: u16 = 1280;
const MOST_SIZE: u16 = 1500;
/// For a tag.
const TAG: u16 = 4;

/// What is before each frame for the card, apart from it.
const HEADER: u32 = 12;
/// Each header received has so many bytes.
const HEADERS: usize = 16;

/// How many frames can be under way each way.
const MOST: usize = 64;
/// A frame takes two entries: its header, and itself.
type Frames = Ring<{ 2 * MOST }, 2>;
/// The queues, in the card's order.
const COMES: u16 = 0;
const GOES: u16 = 1;

/// The machine's part in it.
pub trait Machine {
    /// What was written before is there for the card before what is written
    /// after; what was written before is there before anything is read after;
    /// and what is read keeps its order.
    fn order(&self);
    /// The card's interrupt was heard, and may come again. Nothing if that
    /// can't be said.
    fn heard(&mut self) -> Option<()>;
    /// The time.
    fn now(&self) -> u64;
    /// How long the card may take to send a frame, by that.
    fn patience(&self) -> u64;
}

/// What the card reaches: a page each, nought at first.
#[derive(Clone, Copy, Debug)]
pub struct Buffers<S> {
    /// It reads: each queue's orders.
    pub orders: [Buffer<S>; 2],
    /// It writes: each queue's answers.
    pub answers: [Buffer<S>; 2],
    /// It reads: the header of each frame that is sent, which is nought for
    /// ever. Nobody writes there.
    pub nought: u64,
    /// It writes: the headers of the frames received.
    pub headers: Buffer<S>,
    /// It reads and writes: the slots.
    pub slots: u64,
}

/// One direction.
#[derive(Debug)]
struct Way {
    ring: Frames,
    /// The slot in each place of the ring.
    slots: [u8; MOST],
}

/// The card.
#[derive(Debug)]
pub struct Card<R, S, M> {
    device: Device<R>,
    buffers: Buffers<S>,
    comes: Way,
    goes: Way,
    is: Is,
    /// Since when each place of those to be sent has its frame.
    since: [u64; MOST],
    /// It says whether the cable is in.
    says: bool,
    /// Whatever it runs on.
    machine: M,
    /// From when on it has to have sent what it was given before that.
    anew: u64,
    /// The frame that it was late with already when it was last looked at:
    /// since when it has that.
    late: Option<u64>,
}

/// Whether the card said it can, and what: the address, and the size.
fn about<R: Registers>(begins: &Begins<'_, R>) -> Result<(u64, Is), Lacks> {
    let has = |feature| begins.offers() & feature != 0;
    let size = match has(SIZE) {
        true => begins.own(|own| own.read16(SIZE_AT))?,
        false => MOST_SIZE,
    };
    if size < LEAST_SIZE {
        return Err(Lacks::Frames);
    }
    // Whoever agrees on this has to have room for such a frame.
    let takes = if size <= MOST_SIZE { SIZE } else { 0 };
    let size = size.min(MOST_SIZE);
    let is = Is {
        address: [0; 6],
        longest: size.saturating_add(AROUND).saturating_add(TAG).min(LONGEST),
    };
    Ok((takes | ADDRESS | STATUS | EVENTS, is))
}

impl<R: Registers, S: Shared, M: Machine> Card<R, S, M> {
    /// Begin the card, which is at rest.
    ///
    /// # Errors
    /// What it lacks. It does nothing then.
    pub fn begin(
        registers: R,
        places: Places,
        buffers: Buffers<S>,
        machine: M,
    ) -> Result<Card<R, S, M>, Lacks> {
        let reaches = |n: usize| {
            let (orders, answers) = (buffers.orders.get(n)?, buffers.answers.get(n)?);
            Frames::parts(orders.there, answers.there)
        };
        let begun = Device::begin(registers, places, |begins| {
            let offers = begins.offers();
            let (takes, mut is) = about(begins)?;
            begins.agree(takes)?;
            if offers & ADDRESS == 0 {
                return Err(Lacks::Address);
            }
            let address = begins.own(|own| {
                let mut address = [0; 6];
                for (at, byte) in (ADDRESS_AT..).zip(&mut address) {
                    *byte = own.read8(at)?;
                }
                Ok(address)
            })?;
            let [first, ..] = address;
            if first & 1 != 0 || address == [0; 6] {
                return Err(Lacks::Address);
            }
            is.address = address;
            let events = offers & EVENTS != 0;
            let mut way = |n: u16| {
                let reaches = reaches(n.into()).ok_or(Lacks::Queue)?;
                let ring: Frames = begins.queue(n, reaches, events)?;
                Ok(Way {
                    ring,
                    slots: [0; MOST],
                })
            };
            let (comes, goes) = (way(COMES)?, way(GOES)?);
            // Until the client says what it wants.
            for (way, orders) in [&comes, &goes].into_iter().zip(&buffers.orders) {
                let quiet = way.ring.listens(&orders.here, &|| machine.order(), false);
                quiet.ok_or(Lacks::Queue)?;
            }
            Ok((comes, goes, is, offers & STATUS != 0))
        });
        let (device, (comes, goes, is, says)) = begun?;
        Ok(Card {
            device,
            buffers,
            comes,
            goes,
            since: [0; MOST],
            is,
            says,
            anew: machine.now(),
            machine,
            late: None,
        })
    }

    /// Since when it has the frame that it has had longest of those to be
    /// sent.
    fn oldest(&self) -> Option<u64> {
        let slots = self.since.iter().enumerate();
        let there = slots.filter(|(place, _)| self.goes.ring.has(*place));
        there.map(|(_, since)| *since).min()
    }

    fn came(&self, place: u16, bytes: u32) -> Result<Back, Wrong> {
        let at = usize::from(place).saturating_mul(HEADERS);
        let header = self.buffers.headers.here.read(at).map(of_device);
        // Flags, and the kind of segments: neither was agreed on.
        if header.ok_or(Wrong::Broken)? & 0xffff != 0 {
            return Err(Wrong::Broken);
        }
        let frame = bytes.saturating_sub(HEADER);
        match u16::try_from(frame) {
            Ok(..SHORTEST) => Ok(Back::Empty),
            Ok(length @ ..=LONGEST) => Ok(Back::Filled(length)),
            _ => Err(Wrong::Broken),
        }
    }
}

impl<R: Registers, S: Shared, M: Machine> Wire for Card<R, S, M> {
    fn is(&self) -> Is {
        self.is
    }

    fn room(&self) -> (usize, usize) {
        let many = |way: &Way| usize::from(way.ring.places());
        (many(&self.goes), many(&self.comes))
    }

    fn heard(&mut self) -> Result<(), Wrong> {
        self.machine.heard().ok_or(Wrong::Lost)
    }

    fn gives(&mut self, slot: u8, what: Give) -> Result<(), Wrong> {
        let mut offer = || {
            let frame = u64::from(slot).checked_mul(SLOT.into())?;
            let at = self.buffers.slots.checked_add(frame)?;
            let [comes, goes] = &self.buffers.orders;
            let (way, orders, header, bytes) = match what {
                Give::Send(bytes) => (&mut self.goes, goes, self.buffers.nought, bytes),
                Give::Fill => {
                    let place = self.comes.ring.next()?;
                    let header = usize::from(place).checked_mul(HEADERS)?;
                    // What is there is the card's word of the frame before.
                    self.buffers.headers.here.write(header, 0)?;
                    let header = u64::try_from(header).ok()?;
                    let header = self.buffers.headers.there.checked_add(header)?;
                    (&mut self.comes, comes, header, LONGEST)
                }
            };
            let writes = what == Give::Fill;
            let parts = [(header, HEADER), (at, bytes.into())];
            let parts = parts.map(|(at, bytes)| Part { at, bytes, writes });
            let place = way.ring.offer(&orders.here, &parts)?;
            let place = usize::from(place);
            *way.slots.get_mut(place)? = slot;
            if let Give::Send(_) = what {
                *self.since.get_mut(place)? = self.machine.now();
            }
            Some(())
        };
        offer().ok_or(Wrong::Broken)
    }

    fn tells(&mut self) -> Result<(), Wrong> {
        let order = || self.machine.order();
        let [comes, goes] = &self.buffers.orders;
        for (n, way, orders) in [
            (COMES, &mut self.comes, comes),
            (GOES, &mut self.goes, goes),
        ] {
            let more = way.ring.tells(&orders.here, &order).ok_or(Wrong::Broken)?;
            if more {
                self.device.ring(n).ok_or(Wrong::Broken)?;
            }
        }
        Ok(())
    }

    fn back(&mut self) -> Result<Option<(u8, Back)>, Wrong> {
        let order = || self.machine.order();
        let [comes, goes] = &self.buffers.answers;
        let slot = |way: &Way, place: u16| {
            way.slots
                .get(usize::from(place))
                .copied()
                .ok_or(Wrong::Broken)
        };
        let done = self.goes.ring.done(&goes.here, &order);
        if let Some(done) = done.map_err(|_| Wrong::Broken)? {
            return Ok(Some((slot(&self.goes, done.place)?, Back::Sent)));
        }
        let done = self.comes.ring.done(&comes.here, &order);
        let Some(done) = done.map_err(|_| Wrong::Broken)? else {
            return Ok(None);
        };
        let slot = slot(&self.comes, done.place)?;
        Ok(Some((slot, self.came(done.place, done.bytes)?)))
    }

    fn listens(&mut self, wakes: Wakes) -> Result<(), Wrong> {
        let order = || self.machine.order();
        let [comes, goes] = &self.buffers.orders;
        let all = [
            (&self.comes, comes, wakes.filled),
            (&self.goes, goes, wakes.sent),
        ];
        for (way, orders, wanted) in all {
            let listens = way.ring.listens(&orders.here, &order, wanted);
            listens.ok_or(Wrong::Broken)?;
        }
        Ok(())
    }

    /// It is late if it was so twice, one patience apart, with the cable in
    /// both times: what was given to it with the cable out may be old.
    fn in_time(&mut self) -> Result<(), Wrong> {
        let Some(oldest) = self.oldest() else {
            return Ok(());
        };
        let now = self.machine.now();
        let has_had = now.saturating_sub(oldest.max(self.anew));
        if has_had < self.machine.patience() {
            return Ok(());
        }
        let is_in = self.cable()?;
        if is_in && self.late == Some(oldest) {
            return Err(Wrong::Late);
        }
        self.late = is_in.then_some(oldest);
        self.anew = now;
        Ok(())
    }

    fn cable(&mut self) -> Result<bool, Wrong> {
        if !self.device.goes() {
            return Err(Wrong::Lost);
        }
        if !self.says {
            return Ok(true);
        }
        let status = self.device.own(|own| own.read16(STATUS_AT));
        Ok(status.map_err(|_| Wrong::Broken)? & CABLE != 0)
    }
}
