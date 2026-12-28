//! The start of the memory manager, which has all memory the root task
//! does not keep (docs/spec/columen-memory-manager.md §5, §12).

use crate::starting::{Plan, Time};
use crate::{Event, Rest, Root, KEPT_BITS};
use columen_abi::{Error as Status, Rights, FOREVER, NO_WAIT};
use columen_memory::calls::{MASTER, READY};
use columen_memory::client::Opener;
use columen_memory::Needs;
use columen_place::Image;
use columen_rt::arch::x86_64::counter;
use columen_rt::cap::{Cap, Endpoint};
use columen_rt::ipc::Message;
use columen_rt::record::{Entry, Given, MOST_GIVEN};
use columen_rt::{Error, Gate};
use columen_scheduler::levels;

include!(concat!(env!("OUT_DIR"), "/MEMORY.rs"));

/// The memory manager's number among the cells.
pub const MANAGER: u64 = 1;

/// The slots of its CNode for what it is started with; from [`FIRST`]
/// on the blocks, then what is empty. Slot 1 is every cell's way to
/// the root task.
const ROOT: u32 = 2;
const OWN: u32 = 3;
const SERVES: u32 = 4;
const FIRST: u32 = 5;
/// The most blocks it is given: what else its start record names is
/// five.
const BLOCKS: usize = MOST_GIVEN - 5;

/// How long a server has to be ready, in nanoseconds.
const READY_WITHIN: u64 = 5_000_000_000;
/// Its stack.
pub(crate) const STACK_BITS: u8 = 16;
/// A server's time until it is ready, in microseconds: half of them.
pub(crate) const START: (u64, u64) = (2000, 4000);
/// Its time from then on, for what nobody lends it any, in
/// microseconds: an eighth. The longest call takes 1.2 milliseconds on
/// a real processor (docs/spec/columen-scheduler.md §15).
pub(crate) const RESERVE: (u64, u64) = (2000, 16_000);

/// The memory manager, as the root task has it.
#[derive(Clone, Copy, Debug)]
pub struct Memory {
    /// The way to it that reaches every account.
    pub opener: Opener,
    /// Its endpoint, without a badge and with the owner's right: other
    /// openers' ways are made from it.
    pub endpoint: Cap<Endpoint>,
    /// The chunks it looks after.
    pub chunks: u64,
    /// What it does not, for want of rows: chunks.
    pub beyond: u64,
    /// The blocks it was not given, for want of room to name them.
    pub left_out: usize,
}

/// The bytes a cell with this program and a CNode of `2^slot_bits`
/// slots needs, with everything it is made of. The CNode comes first,
/// at the start of the memory. A frame takes at most its size again to
/// be at a multiple of it, and there are at most two sizes for a
/// segment's end.
pub(crate) fn bytes_for(image: &Image<'_>, slot_bits: u8, stack_bits: u8) -> Option<u64> {
    let mut bytes = 128u64.checked_shl(u32::from(slot_bits))?;
    bytes = bytes.checked_add(2u64.checked_shl(u32::from(stack_bits))?)?;
    for segment in image.segments {
        bytes = bytes.checked_add(segment.size)?.checked_add(1 << 17)?;
    }
    // Page tables, the thread, its CNode of parts, the record, the
    // message buffer, and what the kernel keeps of each object.
    bytes.checked_add(1 << 17)
}

impl<G: Gate> Root<'_, G> {
    /// Start the memory manager with every block the root task does
    /// not keep, and wait until it is ready. Once, and before any
    /// other cell: nothing else can be heard of meanwhile.
    ///
    /// # Errors
    /// [`Error::NoSlot`] the second time; `NoMemory` if what the root
    /// task keeps is not enough, before anything is made; as
    /// [`Root::make_cell`]; `PeerGone` if it stopped, or
    /// [`Error::BadAnswer`] with what it said if it was not that it
    /// is ready.
    pub fn start_memory_manager(&mut self) -> Result<Memory, Error> {
        let Rest(rest) = self.rest.take().ok_or(Error::NoSlot)?;
        let k = self.k;
        let short = Error::Kernel(Status::NoMemory);
        // The largest, if they are too many.
        let left_out = rest.blocks().count().saturating_sub(BLOCKS);
        let blocks = || rest.blocks().skip(left_out);
        let needs = Needs::of(blocks().map(|(_, bits)| bits));
        let bytes = bytes_for(&MEMORY, needs.slot_bits, STACK_BITS).ok_or(short)?;
        let whole = bytes.checked_next_power_of_two().ok_or(short)?;
        let memory_bits = u8::try_from(whole.trailing_zeros()).map_err(|_| short)?;
        // A quarter of the smallest that is kept for each, so that
        // both lie at a multiple of their size behind what is made
        // already, and a quarter is left for the rest of what the
        // root task starts.
        let own = 1u64.checked_shl(u32::from(needs.own_bits)).ok_or(short)?;
        if whole.max(own) > 1 << (KEPT_BITS - 2) {
            return Err(short);
        }

        let endpoint: Cap<Endpoint> = self.memory.make(&k, &mut self.slots, 0)?;
        let (master, master_at) = self.slots.take().ok_or(Error::NoSlot)?;
        let ask = Rights::WRITE.union(Rights::GRANT);
        self.own
            .root
            .mint(&k, endpoint.slot(), master, ask, MASTER)?;

        let mut given: [Entry; MOST_GIVEN] = [(Given::Root, ROOT, 0); MOST_GIVEN];
        self.make_cell(MANAGER, memory_bits, needs.slot_bits, |root, new| {
            let cnode = new.cnode;
            let mut entries = given.iter_mut().skip(1);
            let mut name = |what, slot, number| {
                let place = entries.next().ok_or(Error::NoSlot)?;
                *place = (what, slot, number);
                Ok::<(), Error>(())
            };
            // Its CNode, to change the slots it has empty.
            let change = Rights::READ.union(Rights::WRITE);
            cnode.copy(&k, cnode.slot(), ROOT, change)?;
            let memory = root
                .grants
                .give_memory(&k, MANAGER, &root.memory, needs.own_bits)?;
            cnode.copy_owner(&k, memory.slot(), OWN, Rights::ALL)?;
            name(Given::Memory, OWN, u64::from(needs.own_bits))?;
            let serves = root.grants.give(&k, MANAGER, endpoint, Rights::ALL)?;
            cnode.copy_owner(&k, serves.slot(), SERVES, Rights::ALL)?;
            name(Given::Serves, SERVES, 0)?;
            let mut slot = FIRST;
            for (block, bits) in blocks() {
                let block = root.grants.give(&k, MANAGER, block, Rights::ALL)?;
                cnode.copy_owner(&k, block.slot(), slot, Rights::ALL)?;
                name(Given::Block, slot, u64::from(bits))?;
                slot = slot.saturating_add(1);
            }
            let end = 1u64.checked_shl(u32::from(needs.slot_bits));
            name(Given::Free, slot, end.ok_or(Error::NoSlot)?)?;
            let count = usize::try_from(slot).unwrap_or(MOST_GIVEN);
            let plan = Plan {
                number: MANAGER,
                image: &MEMORY,
                memory_bits,
                stack_bits: STACK_BITS,
                slot_bits: needs.slot_bits,
                time: root.reserve(START),
                // The CNode, its memory, the endpoint, what is empty,
                // and the blocks: one less than the next slot.
                given: given.get(..count.saturating_sub(1)).ok_or(Error::NoSlot)?,
            };
            root.fill(new, &plan)
        })?;

        let [chunks, beyond, ..] = self.ready(MANAGER, (READY, 2), RESERVE)?;
        Ok(Memory {
            opener: Opener(Cap::at(master_at)),
            endpoint,
            chunks,
            beyond,
            left_out,
        })
    }

    /// A budget and a period in counts of the time counter, from
    /// microseconds.
    pub(crate) fn counts(&self, (budget, period): (u64, u64)) -> (u64, u64) {
        let rate = self.hz();
        let of = |micros: u64| {
            let counts = u128::from(rate).saturating_mul(u128::from(micros));
            u64::try_from(counts / 1_000_000).unwrap_or(u64::MAX)
        };
        (of(budget), of(period))
    }

    /// The same as a reserve.
    pub(crate) fn reserve(&self, micros: (u64, u64)) -> Time {
        let (budget, period) = self.counts(micros);
        Time::Reserve(budget, period)
    }

    /// How many counts the time counter has in a second: where nobody
    /// knows, as many as the software machine's.
    pub(crate) fn hz(&self) -> u64 {
        let rate = self.clock.as_ref().and_then(|c| c.rate());
        rate.map_or(1_000_000_000, |rate| rate.hz)
    }

    /// Wait until server `number`, which was just started, says with
    /// `label` and so many words that it is ready; then it has only
    /// its reserve, in microseconds, and is answered.
    ///
    /// # Errors
    /// The kernel's, `TimedOut` among them; `PeerGone` if it stopped,
    /// or [`Error::BadAnswer`] with what it said if it was not that.
    pub(crate) fn ready(
        &mut self,
        number: u64,
        (label, words): (u16, u8),
        reserve: (u64, u64),
    ) -> Result<[u64; 6], Error> {
        let soon = || {
            let clock = self.clock.as_ref()?;
            clock.after(counter(), READY_WITHIN)
        };
        let deadline = soon().unwrap_or(FOREVER);
        let gone = Error::Kernel(Status::PeerGone);
        let said = match self.next(None, deadline)? {
            Event::Called(m) if m.badge == number && m.label == label && m.words == words => {
                m.first
            }
            Event::Called(m) => return Err(Error::BadAnswer(u64::from(m.label))),
            _ => return Err(gone),
        };
        let sched = self.cell(number).ok_or(gone)?.sched;
        // Above every program that shares, and below the deadlines.
        let control = self.control.as_ref();
        let control = control.ok_or(Error::Kernel(Status::NoRights))?;
        control.set_priority(&self.k, sched, (levels::SERVERS, levels::SERVERS))?;
        self.give_time_on(sched, self.counts(reserve), self.reserve_core(number))?;
        match self.next(Some(&Message::empty(label)), NO_WAIT) {
            Err(Error::Kernel(Status::NotReady | Status::TimedOut)) => Ok(said),
            Ok(_) => Err(gone),
            Err(e) => Err(e),
        }
    }
}
