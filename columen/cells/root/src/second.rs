//! A second thread, made as every cell will be, to see the pieces
//! work together: in an address space of its own it calls the root
//! task, has its answer, and then touches a word of the root task's
//! data at an address the answer names.
//!
//! It runs the root task's own code, mapped once more through
//! tickets of its own. Its data is not mapped: the thread has a
//! stack, a message buffer and nothing it could write that anyone
//! else reads.

use crate::starting::Time;
use crate::Root;
use columen_abi::boot::{Object, What};
use columen_abi::{Access, SlotAddr, FOREVER};
use columen_place::making::{BUFFER, PARENT, STACK, TRAP_PAGE};
use columen_rt::arch::x86_64::{address_of, counter, stop, touch};
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::start::{given, Begin};
use columen_rt::{Error, Gate};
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
/// The slots of its own CNode, as a power of two.
const SLOT_BITS: u8 = 2;
/// Its stack, one frame.
const STACK_BITS: u8 = 14;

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
/// As [`Root::make_cell`].
pub fn start<G: Gate>(root: &mut Root<'_, G>, objects: &[Option<Object>]) -> Result<(), Error> {
    root.make_cell(NUMBER, MEMORY_BITS, SLOT_BITS, |root, new| {
        let k = root.k;
        // The code and the constants: the root task's frames, each
        // through this cell's own grant.
        for object in objects.iter().flatten() {
            if object.what() != Some(What::Image) {
                continue;
            }
            let access = object.value & 0xfff;
            let address = object.value ^ access;
            let access = if access == u64::from(Access::Exec.raw()) {
                Access::Exec
            } else if access == u64::from(Access::Read.raw()) {
                Access::Read
            } else {
                continue;
            };
            let frame = Cap::at(SlotAddr::root(object.slot));
            new.share(&k, &mut root.ledger(NUMBER), frame, address, access)?;
        }
        let page = root.own.trap_page;
        new.trap_page(&k, &mut root.ledger(NUMBER), page, TRAP_PAGE)?;
        new.frame(&k, STACK_BITS, STACK)?;
        let buffer = new.frame(&k, 12, BUFFER)?;
        let begin = Begin {
            entry: address_of(second),
            stack_end: STACK.saturating_add(1 << STACK_BITS),
            with: [TRAP_PAGE, BUFFER],
        };
        // Half of every period, whatever the counter's rate is.
        Ok(((buffer, begin), Time::Own(1 << 20, 1 << 21)))
    })
}
