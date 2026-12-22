//! A thread given to another core to run, for a test image only.
//!
//! There is no scheduler yet, and this is none: one note per core,
//! with the thread's object and the stamp it was made with, which a
//! core that runs nothing takes and has the kernel dispatch. It is
//! the smallest thing that lets a test program run code on a second
//! core, and the scheduler replaces it. No call of the ABI reaches
//! it: a test image's own trap does, which the image script refuses
//! in a kernel to run (design note H4-7).

use columen_abi::x86_64::CAPABILITY;
use columen_abi::{Error, SlotAddr};
use columen_core::{Fault, Hardware, Kernel, Mem, Reach, SlotName, Stop};
use columen_hal::registers::{self, Registers};
use columen_hal::x86_64::{Cpu, Machine};

/// A thread for a core to run: its object and the stamp the object
/// was made with, so that a thread deleted since, and whatever was
/// made where it lay, is not taken for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Note {
    thread: u64,
    born: u64,
}

/// The slot the caller names in the capability register, looked up
/// from its own root as a call's is. For use within a call only:
/// outside one no core is the caller, and nothing is named.
#[must_use]
pub fn named<M: Mem>(k: &Kernel<M>, r: &Registers) -> Option<SlotName> {
    let thread = k.current().ok()??;
    let root = k.thread_root(thread).ok()??;
    let at = r
        .general
        .get(usize::from(CAPABILITY.raw()))
        .copied()
        .unwrap_or(0);
    k.resolve(root, SlotAddr::from_raw(at), Reach::Use).ok()
}

/// Give the thread in `thread` its first registers (where it begins
/// and its stack, everything else as a new thread has it), resume
/// it, and make the note for the core that is to run it. Through the
/// kernel's own calls: what `Thread.WriteRegisters` and
/// `Thread.Resume` refuse is refused here, with the same rights
/// needed.
///
/// # Errors
/// What those calls refuse with; `BadArgument` for registers no
/// thread may have.
pub fn give<M: Mem, H: Hardware>(
    k: &mut Kernel<M>,
    hw: &mut H,
    thread: SlotName,
    instruction: u64,
    stack: u64,
) -> Result<Note, Stop> {
    let mut start = Registers {
        instruction,
        ..Registers::default()
    };
    if let Some(word) = start.general.get_mut(registers::STACK) {
        *word = stack;
    }
    crate::first::write_registers(k, hw, thread, &start)?.map_err(|_| Error::BadArgument)?;
    k.resume(thread)?;
    let at = k.slot(thread)?;
    let cap = k.cap(at)?.ok_or(Error::EmptySlot)?;
    let (thread, born) = k.stamped(cap.object)?;
    Ok(Note { thread, born })
}

/// The core, which runs nothing, takes a note: if the thread is
/// still the one named and can run, the core runs it from now on.
/// Whether it does; if not, nothing was changed.
///
/// # Errors
/// A fault of the kernel's own: the machine stops.
pub fn take<M: Mem, C: Cpu>(
    k: &mut Kernel<M>,
    hw: &mut Machine<C>,
    core: u32,
    note: Note,
) -> Result<bool, Fault> {
    match k.thread_named(note.thread, note.born)? {
        Some(thread) => k.dispatch(core, hw, thread),
        None => Ok(false),
    }
}
