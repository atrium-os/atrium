//! Columen's kernel logic (design: `docs/spec/columen-core.md`).
//!
//! The behaviour is fixed by the kernel spec and by `columen-model`; this
//! crate is that behaviour on real memory. It has no `unsafe` code and
//! holds no reference into the memory it manages: every read and write
//! goes through the [`Mem`] trait by physical address, a word at a time,
//! so the same code runs on the host (over an array) and in the kernel
//! (over the direct map, two functions of the architecture crate).
//!
//! Built so far (steps K1 to K4): memory access, the layout of an
//! object's header and of a capability slot, the handles through which
//! the rest of the kernel reaches them, the capability operations
//! ([`Kernel`]), page tables as objects installed at an address and a
//! level, frames mapped readable, writable or executable, sealing,
//! tickets and grants, DMA domains in the IOMMU's format, threads
//! with their SchedContexts, their two own slots and their revokes,
//! device memory, whose frames have no header and which the kernel
//! never reads or writes, and endpoints and Reply objects: calls,
//! receives and answers, with the capabilities a message carries.
//!
//! Rules of this crate, checked by `scripts/columen-check.sh`:
//! no allocation and no growing static; a handle is made from a raw
//! address in `handle.rs` and nowhere else.
#![no_std]

mod addr;
mod check;
mod clock;
mod cores;
mod dma;
mod first;
mod frames;
mod grants;
mod handle;
mod irq;
mod kernel;
mod layout;
mod lend;
mod line;
mod mem;
mod notify;
mod numbers;
mod object;
mod ports;
mod pte;
mod rank;
mod ready;
mod second;
mod short;
#[cfg(any(test, feature = "checking"))]
mod sweep;
mod tables;
mod threads;
mod tree;
mod wait;
mod whom;

pub use addr::Reach;
pub use check::Keys;
pub use clock::{EARLY_PART, FOREVER, MOST_EXPIRED, MOST_PERIOD};
pub use cores::{
    CoreMemory, Hardware, Named, Ran, RecordView, RunView, Trapped, MOST_VECTORS, RECORD_FULL,
    STEP_MOST,
};
pub use first::{First, REGISTER_WORDS};
pub use handle::{CapWord, DevicePlace, GrantFor, Header, MapRecord, NewHeader, SlotAt};
pub use irq::{
    Arrived, FIRST_LINE, IRQ_ENTRIES, MOST_LINES, MOST_SPAN, MOST_UNANSWERED, NO_VECTOR, REFUSED,
};
pub use kernel::{
    Boot, DeviceMemory, GroupSet, Groups, Kernel, MoreMemory, Owned, Progress, Published,
    SlotLinks, SlotName, Stop, BOOT_UNTYPED_INDEX, ENDPOINT_BITS, IRQ_HANDLER_BITS,
    MAX_CNODE_SLOT_BITS, MAX_DEPTH, MAX_RETYPE, MAX_UNTYPED_BITS, MIN_UNTYPED_BITS, MOST_GROUPS,
    NOTIFICATION_BITS, PUBLISHED_BITS, REPLY_BITS, ROOT_CNODE_INDEX, SCHED_CONTEXT_BITS,
    THREAD_BITS, THREAD_EXTENDED, THREAD_REGISTERS,
};
pub use layout::{
    HEADER_BYTES, HEADER_WORDS, MAX_CORES, MAX_PHYS_BITS, SLOT_BITS, SLOT_BYTES, SLOT_WORDS,
};
pub use lend::MAX_LEND_DEPTH;
pub use mem::{ArrayMem, Fault, Fenced, Mem, Order, Phys, Whose};
pub use notify::{Signalled, Waited};
pub use object::{Irq, IrqState, Place, TrapPage, Waiting};
pub use rank::MOST_LEVEL;
pub use ready::{MOST_PASSED, MOST_STOOD_DOWN};

/// Whether this build has the calls that put a thread a caller
/// chooses on a core, beside the queues of ready threads: the wider
/// world the model's proofs and the comparison with it are made in.
/// A kernel image is built without them and says so by asserting
/// that this is `false`.
pub const FREE_DISPATCH: bool = cfg!(any(test, feature = "free-dispatch"));
pub use pte::{Aarch64, Architecture, DMA_BITS, MIN_USER_ADDRESS, TABLE_ENTRIES, X86_64};
/// Whether this build can check all of its own state
/// (`Kernel::sweep`). An image for a machine is built without it
/// and says so by asserting that this is `false`.
pub const CHECKING: bool = cfg!(any(test, feature = "checking"));
pub use short::{NotShort, Short};
#[cfg(any(test, feature = "checking"))]
pub use sweep::{Broken, Count, Rule, Swept};
pub use wait::{Accept, Answered, Give, Kinds, Message, Names, MAX_MESSAGE_CAPS, MESSAGE_WORDS};
pub use whom::Whom;
