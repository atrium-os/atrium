//! A thread started with registers, for a test image only.
//!
//! `Thread.WriteRegisters` is no call of the ABI's yet, and a test
//! program has to start a second thread somehow: a test image's own
//! trap gives a thread where it begins and its stack and resumes it.
//! Where it runs is the kernel's own business: on the core its time
//! is on (`SchedControl.Configure`), from that core's queue of ready
//! threads. The image script refuses the trap in a kernel to run.

use columen_abi::x86_64::CAPABILITY;
use columen_abi::{Error, SlotAddr};
use columen_core::{Hardware, Kernel, Mem, Reach, SlotName, Stop};
use columen_hal::x86_64::registers::{self, Registers};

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
/// and its stack, everything else as a new thread has it) and resume
/// it: it joins the queue of the core its time is on, and that core
/// is told when the calling core is done in the kernel. Through the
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
) -> Result<(), Stop> {
    let mut start = Registers {
        instruction,
        ..Registers::default()
    };
    if let Some(word) = start.general.get_mut(registers::STACK) {
        *word = stack;
    }
    crate::first::write_registers(k, hw, thread, &start)?.map_err(|_| Error::BadArgument)?;
    k.resume(thread)
}
