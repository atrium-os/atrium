//! How a program begins, and how a thread of its own is begun.

use crate::arch::x86_64::{self as arch, TrapPage};
use crate::buffer::{Buffer, IMAGE};
use crate::cap::{self, Cap, Kernel};
use crate::clock::Clock;
use crate::memory::{Space, Untypeds};
use crate::record::{Given, Record};
use crate::slots::Slots;
use crate::window::Window;
use crate::Error;
use columen_abi::boot::{Info, Object, What};
use columen_abi::x86_64::Register;
use columen_abi::{Access, SlotAddr};
use core::sync::atomic::{AtomicBool, Ordering};

/// What the kernel gave the root task.
pub struct Boot {
    info: Info<'static>,
    gate: TrapPage,
    seed: Option<Object>,
}

impl Boot {
    /// The root task's, from the address its first instruction was
    /// given. Nothing if there is no boot information of this version
    /// or it names no trap page: nothing can be said then.
    ///
    /// # Safety
    /// `at` is the address the kernel handed this program's entry,
    /// and this is called once, there.
    pub unsafe fn take(at: u64) -> Option<Boot> {
        // SAFETY: by the contract.
        let info = unsafe { arch::information(at) }?;
        let page = object(&info, What::TrapPage)?.value;
        // SAFETY: the kernel mapped and registered this page for this
        // address space before the program began, with the call and a
        // return at its first byte, and nothing takes it back.
        let gate = unsafe { TrapPage::at(page) };
        Some(Boot {
            info,
            gate,
            seed: object(&info, What::Seed),
        })
    }

    /// What the kernel says.
    #[must_use]
    pub const fn info(&self) -> &Info<'static> {
        &self.info
    }

    /// The way into the kernel.
    #[must_use]
    pub const fn gate(&self) -> TrapPage {
        self.gate
    }

    /// The slot of the first capability that is this.
    #[must_use]
    pub fn slot(&self, what: What) -> Option<SlotAddr> {
        object(&self.info, what).map(|o| SlotAddr::root(o.slot))
    }

    /// The rate page's clock, where the kernel knows how often the
    /// time counter counts.
    #[must_use]
    pub fn clock(&self) -> Option<Clock<'static>> {
        let at = usize::try_from(object(&self.info, What::Rate)?.value).ok()?;
        // SAFETY: the kernel mapped the rate page there before the
        // program began; the program keeps it mapped.
        Some(unsafe { arch::clock_at(at) })
    }

    /// The random words the kernel drew for the root task, once: the
    /// page is overwritten and the capability to it, the only one,
    /// deleted, so the words are nowhere but in the answer.
    ///
    /// # Errors
    /// `EmptySlot` when they were taken or there are none; the
    /// kernel's for the deletion.
    pub fn seed<G: crate::Gate>(&mut self, k: &Kernel<'_, G>) -> Result<arch::Seed, Error> {
        let none = Error::Kernel(columen_abi::Error::EmptySlot);
        let page = self.seed.take().ok_or(none)?;
        let at = usize::try_from(page.value).map_err(|_| none)?;
        let root: Cap<cap::CNode> = Cap::at(self.slot(What::Root).ok_or(none)?);
        // SAFETY: the kernel mapped one page there to be read and
        // written, for this program alone, and `take` above lets this
        // be reached once, before the capability is deleted.
        let seed = unsafe { arch::take_seed(at) };
        crate::again(
            crate::memory::BUSY_TRIES,
            || root.delete(k, page.slot),
            || crate::ipc::yield_now(k),
        )?;
        Ok(seed)
    }
}

/// The first of the root task's capabilities that is this.
fn object(info: &Info<'_>, what: What) -> Option<Object> {
    info.entries::<Object>().find(|o| o.what() == Some(what))
}

/// Make a message buffer for the calling thread, `thread`, mapped at
/// `address` in its address space, `space`, where nothing is yet.
///
/// Nobody else gets the frame: its capability stays where it was put
/// and is not named in the answer. Should the program take it away
/// all the same, by its slot's number, what is read there after is a
/// fault and never other memory, unless it also maps something else
/// at `address`; it is not to.
///
/// # Errors
/// `BadArgument` for nought or an address that is no page's; as
/// [`Space::map`]. There is no buffer then.
///
/// # Safety
/// Every trap made through `k` goes into the kernel, and its answer
/// is the kernel's: when a `Map` says it is done, it is. `space` is
/// the address space this program runs in.
pub unsafe fn own_buffer<G: crate::Gate, const N: usize, const S: usize>(
    k: &Kernel<'_, G>,
    memory: &Untypeds<N>,
    slots: &mut Slots<S>,
    space: &mut Space,
    thread: Cap<cap::Thread>,
    address: u64,
) -> Result<Buffer<'static>, Error> {
    let bad = Error::Kernel(columen_abi::Error::BadArgument);
    let at = usize::try_from(address)
        .ok()
        .filter(|at| *at != 0 && at.checked_rem(4096) == Some(0))
        .ok_or(bad)?;
    let frame: Cap<cap::Frame> = memory.make(k, slots, 12)?;
    space.map(k, memory, slots, frame, address, Access::Write, None)?;
    thread.set_buffer(k, frame)?;
    // SAFETY: by the contract, a fresh frame of one page was just
    // mapped there to be read and written, at a page's address where nothing was (the
    // kernel refuses a second mapping), and is this thread's buffer
    // and nobody else's.
    Ok(unsafe { arch::buffer_at(at) })
}

/// What a thread that was begun ([`Begin`]) with the address of its
/// trap page and of its message buffer makes of the two.
///
/// # Safety
/// As [`TrapPage::at`] for `page` and [`arch::buffer_at`] for
/// `buffer`: whoever began this thread mapped them there for it.
#[must_use]
pub unsafe fn given(page: u64, buffer: u64) -> Option<(TrapPage, Buffer<'static>)> {
    let buffer = usize::try_from(buffer).ok()?;
    // SAFETY: by the contract.
    let gate = unsafe { TrapPage::at(page) };
    // SAFETY: by the contract.
    Some((gate, unsafe { arch::buffer_at(buffer) }))
}

/// Where a new thread begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Begin {
    /// The address of its first instruction, a function's of
    /// [`arch::Entry`]'s form.
    pub entry: u64,
    /// The end of its stack, a multiple of 16.
    pub stack_end: u64,
    /// What the function is called with.
    pub with: [u64; 2],
}

impl Begin {
    /// The thread's registers, for `Thread.WriteRegisters`
    /// (`columen_abi::x86_64::REGISTER_IMAGE`: the general registers
    /// by number, the instruction, the flags, two bases). Nothing for
    /// a stack that does not end at a multiple of 16.
    #[must_use]
    pub fn registers(&self) -> Option<[u64; IMAGE]> {
        if self.stack_end & 15 != 0 {
            return None;
        }
        let mut image = [0u64; IMAGE];
        let [first, second] = self.with;
        for (register, value) in [
            // As a function that was called finds it: a return
            // address, here nought, on a stack that was a multiple
            // of 16.
            (Register::Rsp, self.stack_end.checked_sub(8)?),
            (Register::Rdi, first),
            (Register::Rsi, second),
        ] {
            *image.get_mut(usize::from(register.raw()))? = value;
        }
        *image.get_mut(INSTRUCTION)? = self.entry;
        Some(image)
    }
}

/// Where a thread runs next, in its registers: after the sixteen
/// general ones.
pub const INSTRUCTION: usize = 16;

/// What a cell has when it begins, from its start record.
pub struct Started {
    /// The record.
    pub record: Record<'static>,
    /// The way into the kernel.
    pub gate: TrapPage,
    /// Its first thread's message buffer.
    pub buffer: Buffer<'static>,
}

impl Started {
    /// A cell's, from the address its first instruction was given.
    /// Nothing if there is no record of this version there.
    ///
    /// # Safety
    /// `at` is the address whoever built the cell handed this
    /// program's entry, with a sealed page mapped there, and what a
    /// record in it says of the trap page, the buffer and the address
    /// space ([`Given::Space`]) is so; this is called once, there.
    #[must_use]
    pub unsafe fn take(at: u64) -> Option<Started> {
        // SAFETY: by the contract.
        let record = unsafe { arch::record(at) }?;
        // SAFETY: by the contract, the record says where they are.
        let (gate, buffer) = unsafe { given(record.trap_page(), record.buffer()) }?;
        Some(Started {
            record,
            gate,
            buffer,
        })
    }

    /// The program's own address space, for whoever asks first.
    /// Nothing for the next, or if the cell was not given it.
    #[must_use]
    pub fn own_space(&self) -> Option<OwnSpace<'_>> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        let (space, _) = self.record.given(Given::Space)?;
        if TAKEN.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(OwnSpace {
            started: self,
            space: Space::new(Cap::at(space)),
        })
    }
}

/// Where a cell that writes frames for others has its window: beside
/// what whoever built it put there, and with nothing mapped.
pub const WINDOW_AT: u64 = 0x6006_0000;

/// The address space the program runs in. There is one of these in a
/// program at most, so there is one window at [`WINDOW_AT`].
pub struct OwnSpace<'a> {
    started: &'a Started,
    space: Space,
}

impl OwnSpace<'_> {
    /// The window. The tables on the way to it, if any are missing,
    /// are made from `memory` into `slots`.
    #[must_use]
    pub fn window<'w, const N: usize, const S: usize>(
        &'w mut self,
        memory: &'w Untypeds<N>,
        slots: &'w mut Slots<S>,
    ) -> Option<Window<'w, TrapPage, N, S>> {
        let k = Kernel::new(&self.started.gate).with(self.started.buffer);
        // SAFETY: the gate and the address space are this cell's own,
        // by the contract of `Started::take`. Nothing is mapped at
        // `WINDOW_AT` when the cell begins (`Given::Space`), a cell
        // with this has no other use for it, and the borrow of the
        // only `OwnSpace` lets one window be there at a time.
        unsafe { Window::over(k, WINDOW_AT, &mut self.space, memory, slots) }
    }
}

/// A cell's entry: `_start`, which reads the start record and calls
/// `$main(Started) -> !`, or stops if there is none.
#[macro_export]
macro_rules! cell_entry {
    ($main:path) => {
        /// The cell's first thread begins here, with the address of
        /// its start record.
        // SAFETY: the name is the one the linker script names as the
        // entry, and no other symbol of the program has it.
        #[unsafe(no_mangle)]
        pub extern "sysv64" fn _start(at: u64) -> ! {
            // SAFETY: this is the program's entry, which runs once,
            // and `at` is what whoever built the cell handed it.
            let started = unsafe { $crate::start::Started::take(at) };
            match started {
                Some(started) => $main(started),
                None => $crate::arch::x86_64::stop(),
            }
        }
    };
}

/// The root task's entry: `_start`, which reads the boot information
/// and calls `$main(Boot) -> !`, or stops if there is none.
#[macro_export]
macro_rules! root_entry {
    ($main:path) => {
        /// The kernel enters here, with the address of the boot
        /// information.
        // SAFETY: the name is the one the linker script names as the
        // entry, and no other symbol of the program has it.
        #[unsafe(no_mangle)]
        pub extern "sysv64" fn _start(at: u64) -> ! {
            // SAFETY: this is the program's entry, which runs once,
            // and `at` is what the kernel handed it.
            let boot = unsafe { $crate::start::Boot::take(at) };
            match boot {
                Some(boot) => $main(boot),
                None => $crate::arch::x86_64::stop(),
            }
        }
    };
}
