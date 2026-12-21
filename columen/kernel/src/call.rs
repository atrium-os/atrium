//! What becomes of an entry from a program (hardware layer design §5,
//! §5a; kernel spec §4, §5.2): a call from the trap page is read from
//! the registers and made; anything else is the thread's fault.
//!
//! **Not every call is read yet.** The traps `Call` on an object and
//! `Yield` are, and of the methods those that take no argument beyond
//! the capability they are made on: `Frame.Unmap`, `Frame.Seal`,
//! `Thread.Suspend`. Every other trap and method that the ABI knows
//! is answered `Unsupported`, which no finished kernel answers for
//! them: where each method's arguments lie in the message words is
//! not written down yet. A number the ABI does not know is refused as
//! the spec says (`BadMethod`, or the thread's fault for a trap).

use crate::trap::Entry;
use columen_abi::x86_64::{Register, CAPABILITY, INFO, TRAP};
use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_core::{Fault, Hardware, Header, Kernel, Mem, Progress, Ran, Reach, Stop, Trapped};
use columen_hal::registers::Registers;
use columen_hal::syscall;
use columen_hal::x86_64::{Cpu, Machine};

/// Why a thread cannot go on as it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// The processor refused something it did.
    Processor {
        /// The exception.
        vector: u64,
        /// The processor's error code.
        error: u64,
        /// The address of a page fault, else zero.
        address: u64,
    },
    /// It made a trap from outside its trap page, in an address space
    /// that asked for no dispatch.
    TrapOutsideTrapPage,
    /// It made a trap with a number that is none.
    NoSuchTrap(u64),
}

/// What the core does after an entry from a program.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Went {
    /// The thread goes on, with the registers the machine has for it.
    Back,
    /// The core runs no thread any more.
    Idle,
    /// The thread's fault. Nothing was changed; who hears of it is
    /// the caller's to say, until faults are messages.
    Fault(Why),
    /// Something this kernel does not do yet, and must not pretend
    /// to: the machine stops.
    Unbuilt(&'static str),
}

/// A core the kernel has memory for and that has not been started:
/// it has loaded no table and run no thread, so it has nothing to
/// forget, and the core that runs answers the records for it. Gone
/// when the other cores are started and answer for themselves.
struct NotStarted;

impl Hardware for NotStarted {
    fn interrupt(&mut self, _: u64) {}
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {}
    fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
    fn device_forget<M: Mem>(&mut self, _: &M, _: Header, _: u64, _: u8) {}
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header) {}
    fn device_wait(&mut self, _: u64) {}
    fn load_root<M: Mem>(&mut self, _: &M, _: u32, _: Option<Header>) {}
    fn load_registers<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
    fn unload_registers<M: Mem>(&mut self, _: &M, _: u32, _: Option<Header>) {}
    fn registers_ok(_: &[u64]) -> bool {
        false
    }
}

/// How often a core that waits for the answers to its record looks
/// again before the wait is given up as stuck.
pub const MOST_LOOKS: u32 = 1 << 24;

/// How long the instruction of a call is.
const CALL_LENGTH: u64 = 2;
const _: () = assert!(syscall::CALL_BYTES.len() == 2);

/// A register of the thread that entered.
fn register(r: &Registers, which: Register) -> u64 {
    r.general
        .get(usize::from(which.raw()))
        .copied()
        .unwrap_or(0)
}

/// What a call that was judged one is, made on the kernel: the trap
/// number, the capability and the message header are read from the
/// registers once, here.
fn make<M: Mem>(
    k: &mut Kernel<M>,
    r: &Registers,
    other: &mut impl FnMut(&Registers) -> bool,
    unknown: &mut Option<u64>,
) -> Result<Progress, Stop> {
    let number = register(r, TRAP);
    let Some(trap) = Trap::from_raw(number) else {
        if !other(r) {
            *unknown = Some(number);
        }
        return Ok(Progress::Done);
    };
    match trap {
        // The rest of the time this thread had now: with one thread
        // to run, nothing.
        Trap::Yield => Ok(Progress::Done),
        Trap::Call => {
            let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
            // A thread with no root CNode names nothing.
            let root = k.thread_root(thread)?.ok_or(Error::InvalidSlot)?;
            let info = MessageInfo::from_raw(register(r, INFO)).ok_or(Error::BadArgument)?;
            let name = k.resolve(
                root,
                SlotAddr::from_raw(register(r, CAPABILITY)),
                Reach::Use,
            )?;
            let at = k.slot(name)?;
            let cap = k.cap(at)?.filter(|c| !c.zombie).ok_or(Error::EmptySlot)?;
            if cap.kind == ObjectType::Endpoint {
                return Err(Error::Unsupported.into());
            }
            let method = Method::from_raw(info.label())
                .filter(|m| m.object() == cap.kind)
                .ok_or(Error::BadMethod)?;
            let plain = info.words() == 0 && info.caps() == 0;
            match method {
                Method::FrameUnmap | Method::FrameSeal | Method::ThreadSuspend if !plain => {
                    Err(Error::BadArgument.into())
                }
                Method::FrameUnmap => k.unmap(name).map(|()| Progress::Done),
                Method::FrameSeal => k.seal(name).map(|()| Progress::Done),
                Method::ThreadSuspend => k.suspend(name).map(|()| Progress::Done),
                _ => Err(Error::Unsupported.into()),
            }
        }
        Trap::ReplyRecv | Trap::Recv | Trap::Send | Trap::Signal | Trap::Wait => {
            Err(Error::Unsupported.into())
        }
    }
}

/// An entry from the program the core runs, whose registers the
/// machine was given ([`Machine::arrive`]). `core` is the only core
/// of `cores` that has been started. `other` is asked about a trap
/// number the ABI does not know, made from the trap page: a test
/// image's own calls; it answers whether the number is one of its.
///
/// # Errors
/// A fault of the kernel's own: the machine stops.
pub fn entered<M: Mem, C: Cpu>(
    k: &mut Kernel<M>,
    hw: &mut Machine<C>,
    core: u32,
    cores: u32,
    entry: Entry,
    mut other: impl FnMut(&Registers) -> bool,
) -> Result<Went, Fault> {
    let at = match entry {
        Entry::Fault {
            vector,
            error,
            address,
        } => {
            return Ok(Went::Fault(Why::Processor {
                vector,
                error,
                address,
            }))
        }
        // Nothing is asked of any device yet, so nothing is owed for
        // an interrupt: the thread goes on.
        Entry::Interrupt(_) => return Ok(Went::Back),
        Entry::Call => {
            let Some(r) = hw.registers_mut() else {
                return Ok(Went::Unbuilt("a call with no registers of the caller"));
            };
            // The processor saved the address after the instruction.
            r.instruction.wrapping_sub(CALL_LENGTH)
        }
    };
    let Some(registers) = hw.registers_mut().map(|r| *r) else {
        return Ok(Went::Unbuilt("a call with no registers of the caller"));
    };
    let mut judged = Trapped::Call;
    let mut unknown = None;
    let ran = k.run(core, hw, |k| {
        judged = k.judge_trap(at, CALL_LENGTH)?;
        match judged {
            Trapped::Call => make(k, &registers, &mut other, &mut unknown),
            Trapped::Dispatch(_) | Trapped::Fault => Ok(Progress::Done),
        }
    });
    let mut ran = match ran {
        Ok(ran) => Ok(ran),
        Err(Stop::Refused(error)) => Err(error),
        Err(Stop::Fault(fault)) => return Err(fault),
    };
    // A call that took something away has returned when every core
    // has forgotten it. This one answers the others' records while it
    // waits for the answers to its own.
    let mut looks = 0u32;
    while ran == Ok(Ran::Waiting) {
        if looks >= MOST_LOOKS {
            return Ok(Went::Unbuilt("a record nobody answers"));
        }
        looks = looks.saturating_add(1);
        for asleep in (0..cores).filter(|other| *other != core) {
            k.serve(asleep, &mut NotStarted)?;
        }
        ran = Ok(k.retire(core, hw)?);
    }
    let status = match ran {
        // The thread was stopped before the call was made: the call
        // was not made, and is made again if the thread runs again.
        Ok(Ran::Stopped) => {
            if let Some(r) = hw.registers_mut() {
                r.instruction = at;
            }
            return Ok(Went::Idle);
        }
        Ok(Ran::Waiting) => return Ok(Went::Unbuilt("a record nobody answers")),
        Ok(Ran::Done) => match judged {
            Trapped::Call => match unknown {
                Some(number) => return Ok(Went::Fault(Why::NoSuchTrap(number))),
                None => 0,
            },
            Trapped::Fault => return Ok(Went::Fault(Why::TrapOutsideTrapPage)),
            Trapped::Dispatch(_) => return Ok(Went::Unbuilt("trap dispatch")),
        },
        Ok(Ran::Preempted) => u64::from(Error::Preempted.raw()),
        Err(error) => u64::from(error.raw()),
    };
    // The answer goes where the thread's registers are. A call that
    // had them saved or dropped has to say where its answer goes,
    // and none does yet.
    let running = k.running(core)?.thread.is_some();
    match hw.registers_mut() {
        Some(r) => {
            if let Some(word) = r.general.get_mut(usize::from(TRAP.raw())) {
                *word = status;
            }
        }
        None if running => {
            return Ok(Went::Unbuilt(
                "an answer for a thread whose registers left the core",
            ))
        }
        None => {}
    }
    Ok(if running { Went::Back } else { Went::Idle })
}
