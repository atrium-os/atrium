//! A second thread, made as every cell will be, to see the pieces
//! work together: in an address space of its own it calls the root
//! task, has its answer, and then touches a word of the root task's
//! data at an address the answer names.
//!
//! It runs the root task's own code, mapped once more through
//! tickets of its own. Its data is not mapped: the thread has a
//! stack, a message buffer and nothing it could write that anyone
//! else reads.

use crate::{Cell, Root};
use columen_abi::boot::{Object, What};
use columen_abi::{Access, Rights, SlotAddr, FOREVER};
use columen_rt::arch::x86_64::{address_of, counter, stop, touch};
use columen_rt::cap::{CNode, Cap, Endpoint, Frame, Kernel, Sched, Thread};
use columen_rt::ipc::{self, Message};
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
use columen_rt::slots::Slots;
use columen_rt::start::{given, Begin};
use columen_rt::{again, Error, Gate};
use core::sync::atomic::AtomicU64;

/// The number it is known by.
pub const NUMBER: u64 = 2;
/// The label of the message it sends first, which wants no answer.
pub const HERE: u16 = 2;
/// The label of its one call, whose answer is the sum of the call's
/// words and as many words, each one more.
pub const SUM: u16 = 1;
/// The label of a call whose answer has a capability in it. The
/// thread says it takes none.
pub const GIFT: u16 = 3;
/// The label of a call that ends by its deadline before the root task
/// answers it: with a capability, which then goes nowhere.
pub const LATE: u16 = 4;
/// How long that call waits, in counts of the processor's time: some
/// hundredths of a second.
const LATE_COUNTS: u64 = 1 << 26;
/// How many words the call has: more than registers carry.
pub const WORDS: usize = 9;
/// How many its answer has: the same, and the address to touch.
pub const ANSWERED: usize = 10;

/// Its memory, as a power of two of bytes.
const MEMORY_BITS: u8 = 20;
/// The slots for its parts, as a power of two.
const PARTS_BITS: u8 = 6;
/// The slots of its own CNode, as a power of two.
const SLOT_BITS: u8 = 2;
/// Where in its CNode the way to the root task is.
const PARENT: u32 = 1;
/// Its stack, one frame.
const STACK_BITS: u8 = 14;
const STACK: u64 = 0x6000_0000;
/// Its message buffer, with nothing mapped between.
const BUFFER: u64 = 0x6001_0000;

/// A word of the root task's own data, which is mapped for it alone.
pub static ALONE: AtomicU64 = AtomicU64::new(1);

/// What the second thread runs.
extern "sysv64" fn second(page: u64, buffer: u64) -> ! {
    // SAFETY: `start` below maps the page and the buffer there and
    // begins the thread with the two addresses.
    let Some((gate, buffer)) = (unsafe { given(page, buffer) }) else {
        stop()
    };
    let k = Kernel::new(&gate).with(buffer);
    let words: [u64; WORDS] = [1, 2, 3, 4, 5, 6, 7, 8, 9];
    let ask = Message {
        label: SUM,
        words: &words,
        caps: &[],
    };
    let parent: Cap<Endpoint> = Cap::at(SlotAddr::root(PARENT));
    // The root task waits when this thread runs, so the message is
    // taken; if not, the root task hears the call first and says so.
    let _ = ipc::send(&k, parent, &Message::empty(HERE));
    let answered = ipc::call(&k, parent, &ask, FOREVER);
    let touched = answered.ok().filter(|a| {
        a.label == SUM
            && usize::from(a.words) == ANSWERED
            && a.word(&k, 0) == Some(45)
            && (1..WORDS).all(|n| a.word(&k, n) == words.get(n).copied())
    });
    let touched = touched.and_then(|a| a.word(&k, WORDS));
    let until = counter().saturating_add(LATE_COUNTS);
    let late = ipc::call(&k, parent, &Message::empty(LATE), until);
    let late = late == Err(Error::Kernel(columen_abi::Error::TimedOut));
    // It names no slot to take anything into.
    let gift = ipc::call(&k, parent, &Message::empty(GIFT), FOREVER);
    let refused = gift == Err(Error::Kernel(columen_abi::Error::NotAccepted));
    if let (Some(address), true, true) = (touched, late, refused) {
        // SAFETY: the root task names a word of its own, at which
        // this thread's address space has nothing: it ends here.
        let _ = unsafe { touch(address) };
    }
    // Another fault than the one that is waited for.
    stop()
}

/// Make the second thread and let it run.
///
/// # Errors
/// The kernel's. What was made stays in the ledger under
/// [`NUMBER`].
pub fn start<G: Gate>(root: &mut Root<'_, G>, objects: &[Option<Object>]) -> Result<(), Error> {
    let lacking = Error::Kernel(columen_abi::Error::EmptySlot);
    let k = root.k;
    let block = root
        .grants
        .give_memory(&k, NUMBER, &root.memory, MEMORY_BITS)?;
    let memory = Untypeds::of(block, MEMORY_BITS);
    let (parts, at) = root.slots.take().ok_or(Error::NoSlot)?;
    memory.make_at::<CNode, G>(&k, at, PARTS_BITS)?;
    let (own, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let cnode: Cap<CNode> = memory.make_at(&k, at, SLOT_BITS)?;
    let mut slots: Slots = Slots::of_cnode(parts, PARTS_BITS).ok_or(Error::NoSlot)?;
    let thread: Cap<Thread> = memory.make(&k, &mut slots, 0)?;
    let sched: Cap<Sched> = memory.make(&k, &mut slots, 0)?;
    let mut space = Space::new(memory.make(&k, &mut slots, 0)?);

    // The code and the constants, and the page its traps are made
    // from: the root task's frames, each through this cell's own
    // grant.
    let mut page = None;
    for object in objects.iter().flatten() {
        let (address, access) = match object.what() {
            Some(What::TrapPage) => (object.value, Access::Exec),
            Some(What::Image) => {
                let access = object.value & 0xfff;
                let address = object.value ^ access;
                if access == u64::from(Access::Exec.raw()) {
                    (address, Access::Exec)
                } else if access == u64::from(Access::Read.raw()) {
                    (address, Access::Read)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let theirs: Cap<Frame> = Cap::at(SlotAddr::root(object.slot));
        let frame = root.grants.give(&k, NUMBER, theirs, Rights::READ)?;
        let ticket = if access == Access::Exec {
            Some(root.grants.give_ticket(&k, NUMBER, root.own.exec, theirs)?)
        } else {
            None
        };
        space.map(&k, &memory, &mut slots, frame, address, access, ticket)?;
        if object.what() == Some(What::TrapPage) {
            space.cap().set_trap_page(&k, frame, None)?;
            page = Some(address);
        }
    }
    let page = page.ok_or(lacking)?;

    let stack: Cap<Frame> = memory.make(&k, &mut slots, STACK_BITS)?;
    space.map(&k, &memory, &mut slots, stack, STACK, Access::Write, None)?;
    let buffer: Cap<Frame> = memory.make(&k, &mut slots, 12)?;
    space.map(&k, &memory, &mut slots, buffer, BUFFER, Access::Write, None)?;

    // The one capability it has, to call with its number on it. Its
    // faults carry the same number, through a copy of its thread's own.
    let way = root.grants.give(&k, NUMBER, root.endpoint, Rights::WRITE)?;
    cnode.mint(&k, way.slot(), PARENT, Rights::WRITE, NUMBER)?;

    thread.set_space(&k, space.cap())?;
    again(
        BUSY_TRIES,
        || thread.set_root(&k, cnode),
        || ipc::yield_now(&k),
    )?;
    let numbered = SlotAddr::within(cnode.slot().index(), PARENT)
        .filter(|_| cnode.slot().cnode().is_none())
        .ok_or(lacking)?;
    thread.set_fault_endpoint(&k, Some(Cap::at(numbered)))?;
    thread.set_buffer(&k, buffer)?;
    let begin = Begin {
        entry: address_of(second),
        stack_end: STACK.saturating_add(1 << STACK_BITS),
        with: [page, BUFFER],
    };
    let registers = begin
        .registers()
        .ok_or(Error::Kernel(columen_abi::Error::BadArgument))?;
    thread.write_registers(&k, &registers)?;
    // Half of every period, whatever the counter's rate is.
    root.own
        .sched_control
        .configure(&k, sched, 1 << 20, 1 << 21, root.own.core)?;
    thread.bind_sched(&k, sched)?;
    root.look_after(Cell {
        number: NUMBER,
        thread,
        sched,
        parts,
        cnode: own,
        stopped: None,
    })?;
    thread.resume(&k)
}
