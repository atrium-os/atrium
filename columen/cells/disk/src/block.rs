//! What a virtio block device wants (virtio 1.x, "Block Device").

use crate::queue::{Broken, Part, Queue, Shared, TAKES};
use crate::service::MOST_SHARED;
use crate::{halves, long, of_device, Data, Do, Wrong};

/// The kinds of request.
const READS: u32 = 0;
const WRITES: u32 = 1;
const FLUSHES: u32 = 4;
/// Where the header is among the orders, and how many bytes it has.
const HEADER: usize = TAKES;
const HEADER_BYTES: u32 = 16;
/// Where the device says how it went, among the answers: one byte.
const HOW: usize = TAKES;
/// Not any answer: it said nothing.
const NOTHING: u32 = 0xff;
const FINE: u32 = 0;
const FAILED: u32 = 1;
const UNKNOWN: u32 = 2;

/// Memory for the driver and at one place for the device.
#[derive(Clone, Copy, Debug)]
pub struct Buffer<S> {
    /// For the driver.
    pub here: S,
    /// For the device.
    pub there: u64,
}

/// What the device reaches: a page each, nought at first.
#[derive(Clone, Copy, Debug)]
pub struct Buffers<S> {
    /// It reads: the queue, and the header.
    pub orders: Buffer<S>,
    /// It reads: what is to be written.
    pub out: Buffer<S>,
    /// It writes: the queue, and how it went.
    pub answers: Buffer<S>,
    /// It writes: what was to be read.
    pub into: Buffer<S>,
}

/// The requests to one device.
#[derive(Debug)]
pub struct Requests<S> {
    queue: Queue,
    buffers: Buffers<S>,
    /// Where the device has the memory that is shared with each client, as
    /// far as any is.
    shared: [Option<u64>; MOST_SHARED],
    /// How many bytes the device is to have written at the end of the one
    /// that is under way.
    writes: u32,
}

impl<S: Shared> Requests<S> {
    /// Through this queue. `shared` is where the memory begins for the
    /// device that is shared with each client.
    pub const fn new(
        queue: Queue,
        buffers: Buffers<S>,
        shared: [Option<u64>; MOST_SHARED],
    ) -> Requests<S> {
        Requests {
            queue,
            buffers,
            shared,
            writes: 0,
        }
    }

    /// Give the device this request. `order` as for [`Queue::offer`].
    ///
    /// # Errors
    /// [`Wrong::Broken`] if one is under way, or more is asked for than
    /// there is room.
    pub fn start(
        &mut self,
        order: &impl Fn(),
        (what, sector): (Do, u64),
        data: &Data<'_>,
    ) -> Result<(), Wrong> {
        self.begin(order, (what, sector), data).ok_or(Wrong::Broken)
    }

    fn begin(
        &mut self,
        order: &impl Fn(),
        (what, sector): (Do, u64),
        data: &Data<'_>,
    ) -> Option<()> {
        // The device may still read what an earlier one has here.
        if !self.queue.is_free() {
            return None;
        }
        let all = &self.buffers;
        let bytes = match data {
            Data::Here(words) => u32::try_from(words.len()).ok()?.checked_mul(8)?,
            Data::Shared { bytes, .. } => *bytes,
        };
        let place = |n: usize| n.checked_mul(8);
        let shared = |with: usize, at: u64| (*self.shared.get(with)?)?.checked_add(at);
        let (kind, data) = match (what, data) {
            (Do::Read, Data::Shared { with, at, .. }) => (READS, Some((shared(*with, *at)?, true))),
            (Do::Write, Data::Shared { with, at, .. }) => {
                (WRITES, Some((shared(*with, *at)?, false)))
            }
            (Do::Read, Data::Here(words)) => {
                // So that nobody gets what another one read, whatever the
                // device says that it did.
                for n in 0..words.len() {
                    let at = place(n)?;
                    all.into.here.write(at, 0)?;
                    all.into.here.write(at.checked_add(4)?, 0)?;
                }
                (READS, Some((all.into.there, true)))
            }
            (Do::Write, Data::Here(words)) => {
                for (n, word) in words.iter().enumerate() {
                    let at = place(n)?;
                    let [low, high] = halves(*word);
                    all.out.here.write(at, of_device(low))?;
                    all.out.here.write(at.checked_add(4)?, of_device(high))?;
                }
                (WRITES, Some((all.out.there, false)))
            }
            (Do::Flush, _) => (FLUSHES, None),
        };
        let [low, high] = halves(sector);
        for (at, word) in (HEADER..).step_by(4).zip([kind, 0, low, high]) {
            all.orders.here.write(at, of_device(word))?;
        }
        all.answers.here.write(HOW, of_device(NOTHING))?;
        let within = |place: u64, at: usize| place.checked_add(u64::try_from(at).ok()?);
        let header = Part {
            at: within(all.orders.there, HEADER)?,
            bytes: HEADER_BYTES,
            writes: false,
        };
        let how = Part {
            at: within(all.answers.there, HOW)?,
            bytes: 1,
            writes: true,
        };
        let orders = &all.orders.here;
        match data {
            Some((at, writes)) => {
                let data = Part { at, bytes, writes };
                self.queue.offer(orders, order, &[header, data, how])?;
            }
            None => self.queue.offer(orders, order, &[header, how])?,
        }
        self.writes = match what {
            Do::Read => bytes.checked_add(1)?,
            _ => 1,
        };
        Some(())
    }

    /// Whether the request is done: then what was read, if that was asked,
    /// is in `data`.
    ///
    /// # Errors
    /// See [`Wrong`].
    pub fn finish(
        &mut self,
        order: &impl Fn(),
        what: Do,
        data: &mut Data<'_>,
    ) -> Result<bool, Wrong> {
        let answers = &self.buffers.answers.here;
        let done = self.queue.done(answers, order);
        let Some(wrote) = done.map_err(|Broken| Wrong::Broken)? else {
            return Ok(false);
        };
        let how = answers.read(HOW).map(of_device).ok_or(Wrong::Broken)?;
        // It writes one byte.
        match how & 0xff {
            FINE => {}
            FAILED | UNKNOWN if wrote <= self.writes => return Err(Wrong::Failed),
            _ => return Err(Wrong::Broken),
        }
        // Some say fewer than they wrote. What it did not write is nought,
        // and in what is shared it is the client's own from before.
        if wrote > self.writes {
            return Err(Wrong::Broken);
        }
        if let (Do::Read, Data::Here(words)) = (what, data) {
            let read = |at| self.buffers.into.here.read(at).map(of_device);
            for (at, word) in (0usize..).step_by(8).zip(words.iter_mut()) {
                let halves = read(at).zip(read(at.saturating_add(4)));
                let (low, high) = halves.ok_or(Wrong::Broken)?;
                *word = long([low, high]);
            }
        }
        Ok(true)
    }
}
