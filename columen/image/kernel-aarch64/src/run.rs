//! The first program, built and run by the kernel proper's own calls
//! (`columen_kernel::first`, `columen_kernel::call`), when the loader
//! left its file (`/chosen`'s `linux,initrd-*`): this machine's half of
//! what an entry asks of the hardware ([`On`]), kept between entries in
//! the memory the linker set aside for it (`tables::kernel_state`).

use crate::{end, keep_core_word, stop, tables, MODE, MODE_KERNEL};
use columen_abi::test_image;
use columen_arch_aarch64::{Core, Direct, Frame, Id, Sys, INTERRUPTED};
use columen_core::{Answered, GroupSet, Hardware, Header, Irq, Mem, Phys, THREAD_REGISTERS};
use columen_hal::aarch64::el2::Conduit;
use columen_hal::aarch64::gic;
use columen_hal::aarch64::registers::{self, Features, Registers, USER_END, WORDS};
use columen_hal::aarch64::timer::{self, Timer, Write as TimerWrite};
use columen_hal::aarch64::trap::{self, Again};
use columen_hal::ram::Words;
use columen_kernel::aarch64::boot::{Booted, Stopped};
use columen_kernel::call::{self, Enters, Entry, Interrupt, Went};
use columen_kernel::first;
use columen_kernel::user::{Place, Registers as _};
use core::fmt::Write;

/// What the kernel keeps between entries.
pub struct Kept {
    /// The kernel proper and what it was told at the boot, or why the
    /// boot stopped.
    booted: Result<Booted<Direct>, Stopped>,
    /// This core's half of an entry.
    held: Held,
}

/// The bytes the linker sets aside for [`Kept`] (`kernel.ld`).
pub const KEPT_BYTES: usize = 0x2_0000;
const _: () = assert!(core::mem::size_of::<Kept>() <= KEPT_BYTES);
const _: () = assert!(core::mem::align_of::<Kept>() <= 4096);

/// The core's own between entries.
struct Held {
    /// The kernel's memory, written as the processor would (the
    /// registers a thread leaves the core with).
    words: Direct,
    /// What the processor has of what a thread's state may hold.
    able: Features,
    /// The registers of the thread on the core, while it is there.
    registers: Option<Registers>,
    /// A top table of zeros, for a core that runs no program.
    empty: u64,
    /// The interrupt taken and not yet ended.
    taken: Option<u32>,
    /// The fault last run again (C-SF-1).
    retry: trap::Retry,
    /// The core's timer: what the kernel last asked is written as the
    /// last thing before the core leaves for a program or waits, so
    /// that the least lead is not spent on the kernel's own way out
    /// (review finding C-B-16, `Machine::leaves` on x86-64).
    timer: Timer,
    /// How the firmware is called, to end the run.
    conduit: Conduit,
}

/// The last thing before the core leaves for a program or waits: the
/// timer written as the kernel last asked, at least the least lead
/// ahead of now.
fn leaves(core: &mut Core, held: &mut Held) {
    let now = core.id(Id::Cntvct);
    match held.timer.leaves(now) {
        None => {}
        Some(TimerWrite::Off) => core.write(Sys::CntvCtl, 0),
        Some(TimerWrite::In(ahead)) => {
            core.write(Sys::CntvTval, ahead);
            core.write(Sys::CntvCtl, timer::ENABLE);
        }
    }
}

/// One entry's hardware: the core, and what it keeps.
struct On<'a> {
    core: &'a mut Core,
    held: &'a mut Held,
}

/// The kept state, once written.
fn kept() -> &'static mut Kept {
    let place = place();
    // SAFETY: `keep` and `begin` wrote a `Kept` there before it set the mode that
    // sends entries here; the memory is the linker's for it alone,
    // mapped writable, and aligned (`kernel.ld`). One core, with DAIF
    // masked in the kernel: only the entry running now holds it.
    unsafe { &mut *place }
}

/// The thread's registers in its object, from its body.
fn area<M: Mem>(mem: &M, thread: Header) -> Option<u64> {
    thread
        .body(mem)
        .ok()
        .and_then(|body| body.raw().checked_add(THREAD_REGISTERS))
}

impl Hardware for On<'_> {
    // One core: there is no other to interrupt or to wake.
    fn interrupt(&mut self, _: u64) {}
    // No ASIDs yet: every translation is forgotten each time.
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {
        self.core.tables_changed();
    }
    fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {
        self.core.tables_changed();
    }
    // No IOMMU on this board: no device is given to a program.
    fn device_forget<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet, _: u64, _: u8) {}
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet) {}
    fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {}
    fn device_wait(&mut self, _: u64) {}
    fn load_root<M: Mem>(&mut self, mem: &M, _: u32, root: Option<Header>) {
        let table = match root.map(|r| r.body(mem)) {
            None => self.held.empty,
            Some(Ok(table)) => table.raw(),
            Some(Err(_)) => self.held.empty,
        };
        // SAFETY: the table is a top table the kernel's objects hold,
        // made by the core's rules for tables (user pages of memory it
        // gave), or the boot's page of zeros.
        unsafe { self.core.load_program_root(table) };
    }
    fn load_registers<M: Mem>(&mut self, mem: &M, _: u32, thread: Header) {
        self.held.registers = area(mem, thread).and_then(|at| {
            let mut words = [0u64; WORDS];
            for (n, word) in (0u64..).zip(words.iter_mut()) {
                *word = mem
                    .load(Phys::new(at.checked_add(n.checked_mul(8)?)?)?)
                    .ok()?;
            }
            Some(Registers::from_words(&words))
        });
    }
    fn unload_registers<M: Mem>(&mut self, mem: &M, _: u32, into: Option<Header>) {
        let registers = self.held.registers.take();
        let (Some(r), Some(at)) = (registers, into.and_then(|t| area(mem, t))) else {
            return;
        };
        for (n, word) in (0u64..).zip(r.words()) {
            self.held
                .words
                .store(at.wrapping_add(n.wrapping_mul(8)), word);
        }
    }
    fn wake(&mut self, _: u64) {}
    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        _: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    ) {
        // As the answer of a call that did not wait: the status where
        // the trap number was, what came where the capability was
        // named, and what an earlier answer went without beside it.
        let (status, value) = match answer {
            Ok(value) => (0, value),
            Err(error) => (u64::from(error.raw()), 0),
        };
        let status = match thread.untold(mem) {
            Ok(Answered::Whole) | Err(_) => status,
            Ok(answered) => status | answered.marks(),
        };
        if let Some(r) = self.held.registers.as_mut() {
            r.set(Place::Trap, status);
            r.set(Place::Capability, value);
        }
    }
    // Noted; written by `leaves`.
    fn timer(&mut self, _: u32, at: Option<u64>) {
        self.held.timer.ask(at);
    }
    fn retime(&mut self, _: u64) {}
    // The stack and the instruction are a program's addresses. The
    // state is not looked at here: `registers::resume` (and `clean`, on
    // the first way out) cuts it to what a program may set every time a
    // thread leaves for EL0, which is what makes any word safe. A change
    // that drops that cut must check the state here instead.
    fn registers_ok(words: &[u64]) -> bool {
        words.len() == WORDS
            && words
                .get(columen_abi::aarch64::STACK_WORD..=columen_abi::aarch64::INSTRUCTION_WORD)
                .is_some_and(|w| w.iter().all(|a| *a < USER_END))
    }
    fn irq_set(&mut self, _: &Irq, _: bool) {}
    fn irq_forget(&mut self, _: &Irq) {}
}

impl Enters for On<'_> {
    type Registers = Registers;
    fn able(&self) -> Features {
        self.held.able
    }
    fn time(&self) -> u64 {
        self.core.id(Id::Cntvct)
    }
    // A program cannot write the counter, nor its offset, at EL0.
    fn counter_stands(&mut self) -> bool {
        true
    }
    fn registers_mut(&mut self) -> Option<&mut Registers> {
        self.held.registers.as_mut()
    }
    fn runs_again(&mut self, asked: Option<(u64, u64, u64, bool)>) -> bool {
        let Some((thread, at, address, reaches)) = asked else {
            self.held.retry.other();
            return false;
        };
        match self.held.retry.judge(thread, at, address, reaches) {
            Again::Run => true,
            Again::Report => false,
            Again::Disagree => {
                say!(
                    "columen: the tables say yes and the processor no, {} times in a row at {at:#x}, address {address:#x}",
                    trap::MOST_IN_A_ROW
                );
                false
            }
        }
    }
    fn handled(&mut self) {
        if let Some(number) = self.held.taken.take() {
            self.core.ended(number);
        }
    }
    fn path_stands(&mut self, _: u16) -> bool {
        true
    }
    fn answered(&self) -> u64 {
        0
    }
    fn port_read(&mut self, _: u16, _: columen_abi::ports::Width) -> Option<u32> {
        None
    }
    fn port_write(&mut self, _: u16, _: columen_abi::ports::Width, _: u32) -> bool {
        false
    }
    fn units_spoke(&mut self) -> GroupSet {
        GroupSet::default()
    }
    fn device_begins(&mut self, _: u16) {}
    fn refusals(&mut self, _: u16) -> u64 {
        0
    }
    fn refused_address(&mut self, _: u16) -> u64 {
        0
    }
}

/// What a test image's kernel answers for its program
/// (`columen_abi::test_image::SAY`): its line, said. Nothing else.
fn other(r: &Registers) -> bool {
    if !cfg!(feature = "test") || r.get(Place::Trap) != test_image::SAY {
        return false;
    }
    let mut line = [b'?'; 48];
    let count = usize::try_from(r.get(Place::Capability).min(test_image::SAY_BYTES)).unwrap_or(0);
    let bytes = columen_abi::aarch64::SAY.iter().flat_map(|which| {
        r.general
            .get(usize::from(which.raw()))
            .copied()
            .unwrap_or(0)
            .to_le_bytes()
    });
    for (place, byte) in line.iter_mut().zip(bytes).take(count) {
        if (0x20..0x7f).contains(&byte) {
            *place = byte;
        }
    }
    let text = line
        .get(..count)
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("?");
    say!("columen: EL0: {text}");
    true
}

/// Where [`Kept`] is.
fn place() -> *mut Kept {
    core::ptr::with_exposed_provenance_mut(usize::try_from(tables::kernel_state()).unwrap_or(0))
}

/// What the boot makes, made where entries find it: written there by
/// the boot itself (its result is returned into this place), never
/// through a frame of the stack, where it would take a second 13 KiB.
pub fn keep(
    made: impl FnOnce() -> Result<Booted<Direct>, Stopped>,
) -> Result<&'static Booted<Direct>, Stopped> {
    let place = place();
    // SAFETY: the linker's memory for `Kept` alone (`kernel.ld`):
    // mapped, aligned, at least as large (asserted above); only the
    // field's place is taken, nothing is read.
    let field = unsafe { &raw mut (*place).booted };
    // SAFETY: as above, and writable; written once, at the boot,
    // before anything reads it.
    unsafe { field.write(made()) };
    // SAFETY: as above, and written just now.
    match unsafe { &(*place).booted } {
        Ok(booted) => Ok(booted),
        Err(why) => Err(*why),
    }
}

/// The first cell built from the loader's file, and its thread run at
/// EL0. Entries from it go to [`entered`] from now on.
pub fn begin(
    core: &mut Core,
    conduit: Conduit,
    words: Direct,
    direct: u64,
    empty: u64,
    able: Features,
    least: u64,
) -> ! {
    let place = place();
    let held = Held {
        words: words.clone(),
        able,
        registers: None,
        empty,
        taken: None,
        retry: trap::Retry::default(),
        timer: Timer::new(least),
        conduit,
    };
    // SAFETY: as for `keep`: only the field's place is taken.
    let field = unsafe { &raw mut (*place).held };
    // SAFETY: as for `keep`, which wrote the rest of it: `Kept` is
    // whole from here on.
    unsafe { field.write(held) };
    keep_core_word(MODE, MODE_KERNEL);
    let kept = kept();
    let Ok(booted) = kept.booted.as_mut() else {
        stop(
            core,
            conduit,
            format_args!("no kernel to run the first program"),
        );
    };
    let mut on = On {
        core: &mut *core,
        held: &mut kept.held,
    };
    match first::build_from(&mut *booted, words, direct, &mut on) {
        Ok(cell) => say!(
            "columen: first cell built: {} capabilities, {} words of boot information, entry {:#x}",
            cell.objects,
            cell.info_words,
            cell.entry
        ),
        Err(refused) => stop(
            core,
            conduit,
            format_args!("the first cell could not be built: {refused:?}"),
        ),
    }
    let mut on = On {
        core: &mut *core,
        held: &mut kept.held,
    };
    match booted.kernel.look_again(0, &mut on) {
        Ok(true) => {}
        Ok(false) => stop(
            core,
            conduit,
            format_args!("the first cell's thread is not ready"),
        ),
        Err(fault) => stop(core, conduit, format_args!("the kernel's look: {fault:?}")),
    }
    let Some(first) = kept.held.registers else {
        stop(
            core,
            conduit,
            format_args!("no registers for the first thread"),
        );
    };
    match registers::clean(&first, able) {
        Ok(clean) => {
            say!(
                "columen: the first program to EL0 at {:#x}, its tables loaded",
                clean.registers().instruction
            );
            leaves(core, &mut kept.held);
            core.to_el0(&clean)
        }
        Err(refused) => stop(
            core,
            conduit,
            format_args!("the first thread's registers: {refused:?}"),
        ),
    }
}

/// An entry from EL0 while the kernel proper runs the program: told to
/// `call::entered`, and what it made of it done.
pub fn entered(core: &mut Core, frame: &mut Frame, syndrome: u64, address: u64) {
    let kept = kept();
    let conduit = kept.held.conduit;
    let Ok(booted) = kept.booted.as_mut() else {
        stop(core, conduit, format_args!("an entry with no kernel"));
    };
    kept.held.registers = Some(frame.saved());
    let entry = if syndrome == INTERRUPTED {
        match core.take_interrupt() {
            Some(gic::VIRTUAL_TIMER) => {
                // The timer's condition cleared first, then the end
                // told as the kernel handled it (`gic::TIMER_END`).
                core.write(Sys::CntvCtl, 0);
                kept.held.timer.fired();
                kept.held.taken = Some(gic::VIRTUAL_TIMER);
                Entry::Interrupt(Interrupt::Timer)
            }
            Some(number) => {
                kept.held.taken = Some(number);
                Entry::Interrupt(Interrupt::Unknown)
            }
            None => Entry::Interrupt(Interrupt::Gone),
        }
    } else if (syndrome >> 26) & 0x3f == trap::SVC {
        Entry::Call
    } else {
        match trap::entry(syndrome, frame.saved().instruction, address, 0) {
            trap::Entry::Fault {
                cause,
                error,
                address,
            } => Entry::Fault {
                vector: cause,
                error,
                address,
            },
            trap::Entry::Outside { .. } | trap::Entry::Trap => Entry::Call,
        }
    };
    let mut on = On {
        core: &mut *core,
        held: &mut kept.held,
    };
    let went = call::entered(&mut booted.kernel, &mut on, 0, 1, entry, |_, r| other(r));
    let went = match went {
        Ok(Went::Fault(why)) => {
            let mut on = On {
                core: &mut *core,
                held: &mut kept.held,
            };
            match call::faulted(&mut booted.kernel, &mut on, 0, why) {
                Ok(told) => {
                    if told.unheard.is_some() {
                        say!("columen: the program's fault, which nobody hears: {why:?}");
                    }
                    told.went
                }
                Err(fault) => stop(
                    core,
                    conduit,
                    format_args!("the kernel's fault report: {fault:?}"),
                ),
            }
        }
        Ok(went) => went,
        Err(fault) => stop(core, conduit, format_args!("the kernel's entry: {fault:?}")),
    };
    match went {
        Went::Back => match kept.held.registers {
            Some(r) => {
                frame.set(&registers::resume(&r, kept.held.able));
                leaves(core, &mut kept.held);
            }
            None => stop(
                core,
                conduit,
                format_args!("back to a thread with no registers"),
            ),
        },
        Went::Idle => waits(core),
        other => stop(
            core,
            conduit,
            format_args!("the kernel's entry went {other:?}"),
        ),
    }
}

/// What a core that runs no thread does: it waits for an interrupt,
/// and tells the kernel of what came, in x86-64's order (`waits` in
/// its image): whether the timer fired, then the time, `advance`,
/// `expire`, the controller told, `serve_saying`, `retimed`. Then it
/// leaves for the thread the kernel put on it, looks again, or waits.
/// Interrupts stay masked from the last look to `WFI`, which a pending
/// one ends all the same: none is lost between the two. One core: the
/// idle word needs no lock yet.
#[inline(never)]
fn waits(core: &mut Core) -> ! {
    let kept = kept();
    let conduit = kept.held.conduit;
    let Ok(booted) = kept.booted.as_mut() else {
        stop(core, conduit, format_args!("a wait with no kernel"));
    };
    let mut said = false;
    loop {
        // Asked before the time is read: one that fires between the
        // two is not early.
        let fired = kept.held.timer.set() && core.read(Sys::CntvCtl) & timer::ISTATUS != 0;
        if fired {
            // The condition cleared, then the interrupt taken from the
            // controller so that its end can be told.
            core.write(Sys::CntvCtl, 0);
            kept.held.timer.fired();
            kept.held.taken = core.take_interrupt();
        }
        let now = core.id(Id::Cntvct);
        let k = &mut booted.kernel;
        k.advance(now);
        let mut on = On {
            core: &mut *core,
            held: &mut kept.held,
        };
        let looked = (|| {
            if fired {
                k.expire(0, &mut on)?;
                on.handled();
                let spent = on.core.id(Id::Cntvct).saturating_sub(now);
                k.interrupt_cost(0, None, spent)?;
            }
            k.serve_saying(0, &mut on)?;
            k.retimed(0, &mut on)?;
            match k.thread_on(0)? {
                Some(_) => Ok(Some(true)),
                None if k.is_idle(0)? => Ok(None),
                None => k.look_again(0, &mut on).map(|_| Some(false)),
            }
        })();
        match looked {
            Ok(Some(true)) => {
                let Some(r) = kept.held.registers else {
                    stop(
                        core,
                        conduit,
                        format_args!("a thread on the core with no registers"),
                    );
                };
                if said {
                    say!("columen: the core waited, and a thread is ready again");
                }
                leaves(core, &mut kept.held);
                core.to_el0(&registers::resume(&r, kept.held.able))
            }
            Ok(Some(false)) => {}
            Ok(None) => {
                leaves(core, &mut kept.held);
                if !kept.held.timer.set() {
                    // Nothing will wake the core: one core, and no
                    // device's interrupt is handed out yet. Once the
                    // GIC hands out SPIs, such a core waits too.
                    say!("columen: no thread runs on the core, and nothing is to wake it");
                    // Off, and nothing left asserted (review of
                    // 04bfe1a43, Low): a WFI here would not spin.
                    if core.read(Sys::CntvCtl) & timer::ENABLE != 0 || core.interrupt_pending() {
                        stop(
                            core,
                            conduit,
                            format_args!("the timer is not off, or an interrupt is pending"),
                        );
                    }
                    say!(
                        "columen: the timer is off and no interrupt is pending; it was raised to its least lead {} times",
                        kept.held.timer.raised()
                    );
                    if cfg!(feature = "test") {
                        say!("columen: first program done");
                    }
                    end(core, conduit, 0)
                }
                if !said {
                    say!("columen: no thread runs on the core: it waits for its timer");
                    said = true;
                }
                core.wait();
            }
            Err(fault) => stop(
                core,
                conduit,
                format_args!("the kernel, where the core waits: {fault:?}"),
            ),
        }
    }
}
