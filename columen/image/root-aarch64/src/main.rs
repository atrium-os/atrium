//! Columen's first program for arm64.
//!
//! The loader carries this file and the kernel builds the first cell
//! from it. There is no root task yet; until there is, this program
//! shows that one runs: it reads what the kernel tells it, makes calls
//! through its trap page, and stops its own thread. Built with the
//! feature `test` it says how each went, through a call only a test
//! image's kernel answers.
//!
//! Each use of `unsafe` is the entry's name, the reading of what the
//! kernel mapped, or instructions the compiler does not write; each is
//! a row in `columen/TRUSTED.md`.
#![no_std]
#![no_main]

use columen_abi::boot::{self, Info, Memory, Object, What};
use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use core::arch::asm;

/// The kernel as this program reaches it: the page of trap stubs,
/// which begins with the call (`SVC #0`) and a return.
#[derive(Clone, Copy)]
struct Kernel {
    page: u64,
}

impl Kernel {
    /// Make a trap with `x1` the header and words in `x2` to `x6`, and
    /// give back its status.
    fn trap(self, number: u64, capability: u64, info: u64, words: [u64; 5]) -> u64 {
        let [b, c, d, e, f] = words;
        self.trap_all(number, capability, info, [b, c, d, e, f, 0, 0, 0])
    }

    /// As [`Kernel::trap`], with the last message words in `x8` to
    /// `x10` as well.
    fn trap_all(self, number: u64, capability: u64, info: u64, words: [u64; 8]) -> u64 {
        let [b, c, d, e, f, g, h, i] = words;
        let status: u64;
        // SAFETY: the page is the one the kernel mapped for this
        // program to run and named in the boot information; it holds
        // the call instruction and a return, so control comes back
        // here with the stack as it was. The kernel changes no memory
        // of the program's for any call made here, and every register
        // a trap may write (`x0` to `x10`, as `columen_abi::aarch64`
        // has it) and the link register are named.
        unsafe {
            asm!(
                "blr {page}",
                page = in(reg) self.page,
                inout("x7") number => status,
                inout("x0") capability => _,
                inout("x1") info => _,
                inout("x2") b => _, inout("x3") c => _, inout("x4") d => _,
                inout("x5") e => _, inout("x6") f => _,
                inout("x8") g => _, inout("x9") h => _, inout("x10") i => _,
                out("x30") _,
            );
        }
        status
    }

    /// Call a method that takes nothing but the capability it is made
    /// on.
    fn method(self, slot: u32, method: Method) -> u64 {
        let info = MessageInfo::new(method.raw(), 0, 0).map_or(0, MessageInfo::raw);
        self.trap(Trap::Call.raw(), SlotAddr::root(slot).raw(), info, [0; 5])
    }

    /// Call a method with message words, and give back its status.
    fn call(self, slot: u32, method: Method, words: &[u64]) -> u64 {
        let count = u8::try_from(words.len()).unwrap_or(0);
        let info = MessageInfo::new(method.raw(), count, 0).map_or(0, MessageInfo::raw);
        let mut w = [0u64; 6];
        for (to, from) in w.iter_mut().zip(words) {
            *to = *from;
        }
        let [a, b, c, d, e, f] = w;
        // The words are in `x4` to `x6` and `x8` to `x10`
        // (`columen_abi::aarch64::WORDS`); `x2` and `x3` are nought.
        self.trap_all(
            Trap::Call.raw(),
            SlotAddr::root(slot).raw(),
            info,
            [0, 0, a, b, c, d, e, f],
        )
    }

    /// A `Recv` on the endpoint in `door` with the reply object in
    /// `reply`, until the counter reaches `deadline`: the status, the
    /// badge, the header, and the first five words in registers (a
    /// fault's).
    #[cfg(feature = "test")]
    fn heard(self, door: u32, reply: u32, deadline: u64) -> [u64; 8] {
        let (status, badge, header): (u64, u64, u64);
        let (a, b, c, d, e, f): (u64, u64, u64, u64, u64, u64);
        // SAFETY: as in `trap_all`: the kernel answers a receive in the
        // registers named as written, and changes no memory of the
        // program's but its message buffer, which no Rust reference
        // holds.
        unsafe {
            asm!(
                "blr {page}",
                page = in(reg) self.page,
                inout("x7") Trap::Recv.raw() => status,
                inout("x0") SlotAddr::root(door).raw() => badge,
                inout("x1") 0u64 => header,
                inout("x2") SlotAddr::root(reply).raw() => _,
                inout("x3") deadline => _,
                inout("x4") 0u64 => a, inout("x5") 0u64 => b, inout("x6") 0u64 => c,
                inout("x8") 0u64 => d, inout("x9") 0u64 => e, inout("x10") 0u64 => f,
                out("x30") _,
            );
        }
        let _ = f;
        [status, badge, header, a, b, c, d, e]
    }

    /// `Wait` on the notification in `slot` until the counter reaches
    /// `deadline`: the status.
    fn wait_until(self, slot: u32, deadline: u64) -> u64 {
        self.trap(
            Trap::Wait.raw(),
            SlotAddr::root(slot).raw(),
            0,
            [0, deadline, 0, 0, 0],
        )
    }

    /// A test image's line, as `columen_abi::test_image::SAY` has it:
    /// the count in `x0`, the bytes in `x1` on.
    #[cfg(feature = "test")]
    fn say(self, line: &str) {
        let mut words = [0u64; 6];
        for (word, bytes) in words.iter_mut().zip(line.as_bytes().chunks(8)) {
            let mut b = [0u8; 8];
            for (to, from) in b.iter_mut().zip(bytes) {
                *to = *from;
            }
            *word = u64::from_le_bytes(b);
        }
        let count = u64::try_from(line.len()).unwrap_or(0);
        let [a, b, c, d, e, f] = words;
        let _ = self.trap(columen_abi::test_image::SAY, count, a, [b, c, d, e, f]);
    }
}

/// What the kernel says, read where it mapped it.
fn information(at: u64) -> Option<Info<'static>> {
    let place = usize::try_from(at).ok()?;
    let first = core::ptr::with_exposed_provenance::<u64>(place);
    // SAFETY: the kernel maps the boot information at the address it
    // hands the program's entry, read-only, sealed and for as long as
    // the program lives; it is at least its header.
    let head = unsafe { core::slice::from_raw_parts(first, usize::from(boot::HEADER_WORDS)) };
    let words = Info::length(head)?;
    // SAFETY: as above; the header says how many words there are and
    // the kernel mapped them all.
    let all = unsafe { core::slice::from_raw_parts(first, words) };
    Info::read(all).ok()
}

/// The first of the program's capabilities that is this.
fn object(info: &Info<'_>, what: What) -> Option<Object> {
    info.entries::<Object>().find(|o| o.what() == Some(what))
}

/// The kernel enters here, with the address of the boot information.
// SAFETY: the name is the one the linker script names as the entry,
// and no other symbol of the program has it.
#[unsafe(no_mangle)]
pub extern "C" fn _start(at: u64) -> ! {
    let found = information(at).and_then(|info| {
        let page = object(&info, What::TrapPage)?.value;
        let thread = object(&info, What::Thread)?.slot;
        Some((info, Kernel { page }, thread))
    });
    let Some((info, kernel, thread)) = found else {
        // Nothing can be said without the trap page.
        stop()
    };
    #[cfg(feature = "test")]
    {
        kernel.say("the first program runs on arm64");
        let objects = info.entries::<Object>().count();
        let line = if objects > 4 {
            "it was told of its trap page, thread and more"
        } else {
            "it was told of too few objects"
        };
        kernel.say(line);
    }
    let yielded = kernel.trap(Trap::Yield.raw(), 0, 0, [0; 5]);
    // A wait that only time ends: on a notification of its own making,
    // until a hundredth of a second from now. The core has nothing
    // else to run and waits for its timer meanwhile.
    let block = info
        .entries::<Memory>()
        .max_by_key(|m| m.bits)
        .map_or(0, |m| m.slot);
    let bell = info.header().free_first;
    let made = loop {
        let status = kernel.call(
            block,
            Method::UntypedRetype,
            &[
                u64::from(ObjectType::Notification.raw()),
                0,
                SlotAddr::root(bell).raw(),
            ],
        );
        if status != u64::from(Error::Preempted.raw()) {
            break status;
        }
    };
    let hz = counter_rate();
    let waited = kernel.wait_until(bell, now().saturating_add(hz / 100));
    let timed_out = made == 0 && waited == u64::from(Error::TimedOut.raw());
    #[cfg(feature = "test")]
    kernel.say(if yielded == 0 {
        "a yield came back with nothing wrong"
    } else {
        "a yield came back with an error"
    });
    #[cfg(feature = "test")]
    kernel.say(if timed_out {
        "a wait of 10 ms timed out, as it was to"
    } else {
        "a wait did not end by its time"
    });
    #[cfg(not(feature = "test"))]
    let _ = (yielded, timed_out);
    #[cfg(feature = "test")]
    {
        let step = vectors::run(kernel, &info, (block, bell + 20, thread), hz);
        vectors::said(kernel, step);
    }
    #[cfg(feature = "test")]
    {
        let mut others = info
            .entries::<boot::Processor>()
            .zip(0u64..)
            .filter(|(p, _)| !p.boot && p.left == 0)
            .map(|(_, n)| n);
        match others.next() {
            Some(core) => {
                let next = others.next();
                let step = second::run(kernel, &info, (block, bell, thread), (core, next), hz);
                second::said(kernel, step);
                kernel.say(moved_self(kernel, &info, bell, core, hz));
            }
            None => kernel.say("no other core to run a second thread on"),
        }
    }
    #[cfg(feature = "line-device")]
    {
        let step = wire::run(kernel, &info, (block, bell + 40), hz);
        wire::said(kernel, step);
    }
    // Nothing more to do: the thread stops itself, and the call does
    // not return while nobody resumes it.
    kernel.method(thread, Method::ThreadSuspend);
    stop()
}

/// A device of lines alone (columen-lines.md, step 3): Vaahana's second
/// PL011, whose transmit interrupt is a level that stays up for as long
/// as it is unmasked, its FIFO being empty. Its driver is this thread:
/// it takes the group's Device, a handler for the group's line 0 on its
/// own core, and maps the registers. Masked, nothing comes. Unmasked,
/// one signal, and no second while it does not `Ack`; then one for each
/// `Ack`; masked again, an `Ack` brings none. The plant `ack-kept`
/// fails it at its second signal.
#[cfg(feature = "line-device")]
mod wire {
    use super::{now, Info, Kernel, ObjectType, SlotAddr};
    use columen_abi::arguments::NO_SLOT;
    use columen_abi::boot::{Device, Group, Processor, What};
    use columen_abi::{Access, Error, Method, ENDLESS};

    /// Where its registers are mapped.
    const REGISTERS: u64 = 0x401f_0000;
    /// The PL011's interrupt mask, and its transmit bit.
    const IMSC: u64 = 0x038;
    const TXIM: u32 = 1 << 5;
    /// Where the kernel says the device is.
    const BASE: u64 = 0x0b00_3000;
    /// The first line of a group, as `IssueHandler` names it.
    const LINE: u64 = 96;
    /// How many `Ack`s, each followed by its signal.
    const ACKS: u64 = 4;

    fn write32(at: u64, value: u32) {
        let place = usize::try_from(at).unwrap_or(0);
        let place: *mut u32 = core::ptr::with_exposed_provenance_mut(place);
        // SAFETY: the device's registers, which `run` mapped at
        // `REGISTERS` from the capability the kernel handed it, as
        // device memory; no Rust value is there.
        unsafe { place.write_volatile(value) };
    }

    /// The steps; `0` all, or the step that failed, and in the bits
    /// above 16 what it saw.
    pub fn run(kernel: Kernel, info: &Info<'_>, (block, free): (u32, u32), hz: u64) -> u64 {
        let slot = |what| super::object(info, what).map(|o| o.slot);
        let (Some(space), Some(irq), Some(iommu)) = (
            slot(What::Space),
            slot(What::IrqControl),
            slot(What::IommuControl),
        ) else {
            return 1;
        };
        let lines = info.entries::<Group>().find(|g| g.number == 0).map(|g| g.lines);
        if lines != Some(1) {
            return 2 | u64::from(lines.unwrap_or(0xff)) << 16;
        }
        let Some(range) = info.entries::<Device>().find(|d| d.base == BASE) else {
            return 3;
        };
        let Some(core) = info
            .entries::<Processor>()
            .zip(0u64..)
            .find(|(p, _)| p.boot)
            .map(|(_, n)| n)
        else {
            return 4;
        };
        let (device, bell, handler, page) = (free, free + 1, free + 2, free + 3);
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let make = |kind: ObjectType, bits: u64, from: u32, to: u32| loop {
            let status = kernel.call(
                from,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), bits, at(to)],
            );
            if status != u64::from(Error::Preempted.raw()) {
                break status;
            }
        };
        let write = u64::from(Access::Write.raw());
        let steps = [
            kernel.call(iommu, Method::IommuControlIssueDevice, &[0, at(device)]),
            make(ObjectType::Notification, 0, block, bell),
            kernel.call(
                irq,
                Method::IrqControlIssueHandler,
                &[at(block), at(device), LINE, 1, core, at(handler)],
            ),
            kernel.call(handler, Method::IrqHandlerSetNotification, &[at(bell)]),
            make(ObjectType::Frame, 12, range.slot, page),
            kernel.call(page, Method::FrameMap, &[at(space), REGISTERS | write, NO_SLOT]),
        ];
        if let Some(n) = steps.iter().position(|s| *s != 0) {
            let status = steps.get(n).copied().unwrap_or(0);
            return (10 + u64::try_from(n).unwrap_or(0)) | (status << 16);
        }
        let tick = hz / 100;
        let came = || kernel.wait_until(bell, now().saturating_add(tick)) == 0;
        // Masked: the line is down, and nothing comes.
        write32(REGISTERS + IMSC, 0);
        if came() {
            return 20;
        }
        // Up: one signal, and none again while it is not acknowledged.
        write32(REGISTERS + IMSC, TXIM);
        if !came() {
            return 21;
        }
        if came() || came() {
            return 22;
        }
        // Each `Ack` lets it come again, as it is still up.
        for n in 0..ACKS {
            if kernel.method(handler, Method::IrqHandlerAck) != 0 {
                return 23 | n << 16;
            }
            if !came() {
                return 24 | n << 16;
            }
            if came() {
                return 25 | n << 16;
            }
        }
        // An `Ack` from another core lets it come again, on this one.
        let other = info
            .entries::<Processor>()
            .zip(0u64..)
            .find(|(p, _)| !p.boot && p.left == 0)
            .map(|(_, n)| n);
        let (Some(sched), Some(control)) = (slot(What::Sched), slot(What::SchedControl)) else {
            return 5;
        };
        let move_to = |to: u64| {
            kernel.call(control, Method::SchedControlConfigure, &[at(sched), ENDLESS, 0, to])
        };
        if let Some(other) = other {
            // Moved there and back: no wait with a deadline is made
            // there (a thread that moved itself is not woken by its
            // deadline on the core it moved to; told to the kernel).
            if move_to(other) != 0 {
                return 30;
            }
            let acked = kernel.method(handler, Method::IrqHandlerAck);
            if move_to(core) != 0 {
                return 31;
            }
            let heard = came();
            let again = came();
            if acked != 0 || !heard || again {
                return 32 | u64::from(acked != 0) << 16 | u64::from(heard) << 17 | u64::from(again) << 18;
            }
        }
        // Down again: the last `Ack` brings nothing.
        write32(REGISTERS + IMSC, 0);
        if kernel.method(handler, Method::IrqHandlerAck) != 0 {
            return 26;
        }
        if came() || came() {
            return 27;
        }
        // The line let go on this core while the other core takes it
        // (with the kernel image's delays, late), and bound again here
        // at once: whatever the other core does with what it took,
        // nothing stops, the handler let go hears nothing, and the new
        // one hears the line, which is still up, once.
        #[cfg(feature = "late")]
        if let Some(other) = other {
            let Some(root) = slot(What::Root) else {
                return 6;
            };
            let (bell2, second, third) = (free + 4, free + 5, free + 6);
            let delete = |slot: u32| kernel.call(root, Method::CNodeDelete, &[u64::from(slot)]);
            let issue = |on: u64, to: u32| {
                kernel.call(
                    irq,
                    Method::IrqControlIssueHandler,
                    &[at(block), at(device), LINE, 1, on, at(to)],
                )
            };
            let steps = [
                delete(handler),
                make(ObjectType::Notification, 0, block, bell2),
                issue(other, second),
                kernel.call(second, Method::IrqHandlerSetNotification, &[at(bell2)]),
            ];
            if let Some(n) = steps.iter().position(|s| *s != 0) {
                let status = steps.get(n).copied().unwrap_or(0);
                return (40 + u64::try_from(n).unwrap_or(0)) | (status << 16);
            }
            // Up, to the other core; let go and bound here while it is
            // on its way there.
            write32(REGISTERS + IMSC, TXIM);
            // A two-hundredth of a second for it to be taken there,
            // within the kernel image's delay of a fiftieth.
            let until = now().saturating_add(tick / 2);
            while now() < until {}
            let let_go = delete(second);
            let bound = issue(core, third);
            let told = kernel.call(third, Method::IrqHandlerSetNotification, &[at(bell)]);
            if let_go != 0 || bound != 0 || told != 0 {
                return 44 | (let_go << 16) | (bound << 24) | (told << 32);
            }
            let heard = came();
            let again = came();
            write32(REGISTERS + IMSC, 0);
            let acked = kernel.method(third, Method::IrqHandlerAck);
            let after = came();
            let gone = kernel.wait_until(bell2, now()) == 0;
            if !heard || again || acked != 0 || after || gone {
                return 45
                    | u64::from(heard) << 16
                    | u64::from(again) << 17
                    | u64::from(acked != 0) << 18
                    | u64::from(after) << 19
                    | u64::from(gone) << 20;
            }
            if delete(third) != 0 {
                return 46;
            }
        }
        0
    }


    /// Say how it went.
    pub fn said(kernel: Kernel, step: u64) {
        if step == 0 {
            kernel.say("a line's driver heard it once, and once more");
            kernel.say("for each of 4 Acks; masked, it heard nothing");
            #[cfg(feature = "late")]
            kernel.say("let go and bound again while taken: heard once");
        } else {
            kernel.say("a line's driver: wrong at step (and saw):");
            super::second::say_words(kernel, [step & 0xffff, step >> 16, 0, 0]);
        }
    }
}

/// This thread moves itself to `core` (`SchedControl.Configure` of
/// its own SchedContext), waits there a hundredth of a second on its
/// notification, which nothing signals, and comes back: the wait must
/// time out where it was made (the deadline is that core's, and the
/// test image's end must not take the run for over meanwhile).
#[cfg(feature = "test")]
fn moved_self(kernel: Kernel, info: &Info<'_>, bell: u32, core: u64, hz: u64) -> &'static str {
    let slot = |what| object(info, what).map(|o| o.slot);
    let (Some(sched), Some(control)) = (slot(What::Sched), slot(What::SchedControl)) else {
        return "it could not move itself: no SchedContext";
    };
    let boot = info
        .entries::<boot::Processor>()
        .zip(0u64..)
        .find(|(p, _)| p.boot)
        .map_or(0, |(_, n)| n);
    let at = SlotAddr::root(sched).raw();
    let to = |c: u64| {
        kernel.call(
            control,
            Method::SchedControlConfigure,
            &[at, columen_abi::ENDLESS, 0, c],
        )
    };
    if to(core) != 0 {
        return "it could not move itself to another core";
    }
    let waited = kernel.wait_until(bell, now().saturating_add(hz / 100));
    if to(boot) != 0 {
        return "it could not move itself back";
    }
    if waited == u64::from(Error::TimedOut.raw()) {
        "it moved itself to another core, and timed out there"
    } else {
        "it moved itself, and its wait there did not time out"
    }
}

/// Whose a thread's vector registers are (review A64-14), the whole
/// state, as x86-64's `all-registers-kept` checks its own: this thread
/// puts its own pattern in all 32 registers at their full 128 bits, and
/// in `FPCR` and `FPSR` values that are not their resets; it starts
/// another thread on its own core and waits. That one must find every
/// one of them nought, puts its own pattern, rings and waits on an
/// endpoint. This thread must find its own again after that switch,
/// and again after a call to the other made on the short path, which
/// the other must answer with its own still in place. The plants
/// `no-vector-save` (no save) and `half-vector-save` (only `q0` to
/// `q15`) fail it.
#[cfg(feature = "test")]
mod vectors {
    use super::{Info, Kernel, ObjectType, SlotAddr, Trap};
    use columen_abi::arguments::NO_SLOT;
    use columen_abi::boot::What;
    use columen_abi::{Access, Error, MessageInfo, Method, ENDLESS, FOREVER};
    use core::arch::asm;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Where the other thread's stack, the page the two share and this
    /// thread's message buffer are mapped.
    const STACK: u64 = 0x4016_0000;
    const PAGE: u64 = 0x401d_0000;
    const BUFFER: u64 = 0x401e_0000;
    /// A whole state as words: `q0` to `q31`, each its low half and
    /// then its high, then `FPCR` and `FPSR`.
    const WORDS: usize = 66;
    type State = [u64; WORDS];
    /// The page's places, in words: what the other found, this thread's
    /// after the switch and after the short call, the other's after it
    /// answered; that it rang, and how many calls it answered.
    const FOUND: u64 = 0;
    const AFTER_SWITCH: u64 = 72;
    const AFTER_CALL: u64 = 144;
    const KEPT: u64 = 216;
    const RANG: u64 = 300;
    const SERVED: u64 = 301;
    /// The two threads' marks, and the `FPCR` and `FPSR` each sets:
    /// rounding up and default NaNs, and an invalid operation and
    /// saturation, for this one; rounding down and flush to zero, and a
    /// division by zero and an inexact result, for the other.
    const MINE: (u64, u64, u64) = (0xa1, 1 << 22 | 1 << 25, 1 | 1 << 27);
    const THEIRS: (u64, u64, u64) = (0xb2, 2 << 22 | 1 << 24, 1 << 1 | 1 << 4);

    /// A state of its own for each word, none of them nought.
    fn pattern((mark, fpcr, fpsr): (u64, u64, u64)) -> State {
        let mut s = [0u64; WORDS];
        for (n, w) in (0u64..).zip(s.iter_mut()) {
            *w = mark << 56 | n << 40 | (n ^ 0x5a) << 16 | mark;
        }
        if let Some([c, f]) = s.last_chunk_mut::<2>() {
            *c = fpcr;
            *f = fpsr;
        }
        s
    }

    fn word(n: u64) -> &'static AtomicU64 {
        let place: *mut u64 =
            core::ptr::with_exposed_provenance_mut(usize::try_from(PAGE + n * 8).unwrap_or(0));
        // SAFETY: the page mapped below for this program, writable,
        // for the rest of it; its words are used only as atomics, and
        // by `keep`'s stores before a `Release`.
        unsafe { AtomicU64::from_ptr(place) }
    }

    /// Put `state` in the vector registers, all of them.
    fn put(state: &State) {
        // SAFETY: eight `LD1` of four registers and an `LDP` from
        // `state`'s 66 words, then `FPCR` and `FPSR` written: the
        // target has no vector registers, so nothing the compiler
        // writes uses one, and the two control words change only how
        // vector arithmetic rounds and what it says, which this program
        // does none of.
        unsafe {
            asm!(
                ".arch_extension simd",
                ".arch_extension fp",
                "ld1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{p}], #64",
                "ld1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [{p}], #64",
                "ld1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [{p}], #64",
                "ld1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [{p}], #64",
                "ld1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [{p}], #64",
                "ld1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [{p}], #64",
                "ld1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [{p}], #64",
                "ld1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [{p}], #64",
                "ldp {a}, {b}, [{p}]",
                "msr fpcr, {a}",
                "msr fpsr, {b}",
                p = inout(reg) state.as_ptr() => _,
                a = out(reg) _,
                b = out(reg) _,
                options(nostack, readonly, preserves_flags),
            );
        }
    }

    /// The vector registers, all of them, into the page from word `at`.
    fn keep(at: u64) {
        let to = usize::try_from(PAGE + at * 8).unwrap_or(0);
        // SAFETY: eight `ST1` of four registers and an `STP` into 66
        // words of the page mapped below, writable, which no Rust
        // reference holds: the words are read only as atomics after a
        // `Release` from this thread, or by itself.
        unsafe {
            asm!(
                ".arch_extension simd",
                ".arch_extension fp",
                "st1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{p}], #64",
                "st1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [{p}], #64",
                "st1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [{p}], #64",
                "st1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [{p}], #64",
                "st1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [{p}], #64",
                "st1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [{p}], #64",
                "st1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [{p}], #64",
                "st1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [{p}], #64",
                "mrs {a}, fpcr",
                "mrs {b}, fpsr",
                "stp {a}, {b}, [{p}]",
                p = inout(reg) to => _,
                a = out(reg) _,
                b = out(reg) _,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Whether the page's state from word `at` is `state`.
    fn is(at: u64, state: &State) -> bool {
        (at..)
            .zip(state)
            .all(|(n, w)| word(n).load(Ordering::Relaxed) == *w)
    }

    /// The other thread: what it found kept, its own put, the bell
    /// rung; then each call it answers, its own kept again.
    extern "C" fn other(bell: u64, trap: u64, door: u64, reply: u64) -> ! {
        keep(FOUND);
        put(&pattern(THEIRS));
        word(RANG).store(1, Ordering::Release);
        let kernel = Kernel { page: trap };
        let _ = kernel.trap(Trap::Signal.raw(), bell, 0, [0; 5]);
        let (door, reply) = (
            u32::try_from(door).unwrap_or(0),
            u32::try_from(reply).unwrap_or(0),
        );
        let _ = kernel.heard(door, reply, FOREVER);
        loop {
            keep(KEPT);
            word(SERVED).fetch_add(1, Ordering::Release);
            // The answer by the Reply object in `x0`, then a receive
            // at the endpoint in `x2` with the same Reply object.
            let _ = kernel.trap(
                Trap::ReplyRecv.raw(),
                SlotAddr::root(reply).raw(),
                0,
                [SlotAddr::root(door).raw(), FOREVER, 0, 0, 0],
            );
        }
    }

    /// Say how it went, in one line: what was wrong is named, `seen`
    /// (the other saw ours), `switch` and `call` (ours did not come back
    /// from the switch, from the short call), `kept` (the other's did
    /// not stay its own).
    pub fn said(kernel: Kernel, step: u64) {
        if step == 0 {
            kernel.say("vector registers: all 32, FPCR, FPSR its own");
        } else if step < 16 {
            let mut line = [0u8; 48];
            let mut len = 0;
            let mut add = |text: &str| {
                for (to, from) in line.iter_mut().skip(len).zip(text.bytes()) {
                    *to = from;
                    len += 1;
                }
            };
            add("vector registers wrong:");
            for (bit, what) in [(1, " seen"), (2, " switch"), (4, " call"), (8, " kept")] {
                if step & bit != 0 {
                    add(what);
                }
            }
            let text = line.get(..len).and_then(|l| core::str::from_utf8(l).ok());
            kernel.say(text.unwrap_or("vector registers wrong"));
        } else {
            kernel.say("vector registers: the check did not run");
            super::second::say_words(kernel, [step, 0, 0, 0]);
        }
    }

    /// The steps; the answer is `0`, a mask below 16 of what was wrong,
    /// or more for a step that failed.
    pub fn run(
        kernel: Kernel,
        info: &Info<'_>,
        (block, free, me): (u32, u32, u32),
        hz: u64,
    ) -> u64 {
        let slot = |what| super::object(info, what).map_or(0, |o| o.slot);
        let (space, root, control) = (
            slot(What::Space),
            slot(What::Root),
            slot(What::SchedControl),
        );
        let (thread, sched, stack, page, bell, buffer, door, reply) = (
            free,
            free + 1,
            free + 2,
            free + 3,
            free + 4,
            free + 5,
            free + 6,
            free + 7,
        );
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let make = |kind: ObjectType, bits: u64, to: u32| loop {
            let status = kernel.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), bits, at(to)],
            );
            if status != u64::from(Error::Preempted.raw()) {
                break status;
            }
        };
        let write = u64::from(Access::Write.raw());
        let steps = [
            make(ObjectType::Thread, 0, thread),
            make(ObjectType::SchedContext, 0, sched),
            make(ObjectType::Frame, 14, stack),
            make(ObjectType::Frame, 12, page),
            make(ObjectType::Notification, 0, bell),
            make(ObjectType::Frame, 12, buffer),
            make(ObjectType::Endpoint, 0, door),
            make(ObjectType::Reply, 0, reply),
            kernel.call(
                stack,
                Method::FrameMap,
                &[at(space), STACK | write, NO_SLOT],
            ),
            kernel.call(page, Method::FrameMap, &[at(space), PAGE | write, NO_SLOT]),
            kernel.call(
                buffer,
                Method::FrameMap,
                &[at(space), BUFFER | write, NO_SLOT],
            ),
            kernel.call(me, Method::ThreadSetIpcBuffer, &[at(buffer)]),
            kernel.call(
                control,
                Method::SchedControlConfigure,
                &[at(sched), ENDLESS, 0, 0],
            ),
            kernel.call(thread, Method::ThreadSetSpace, &[at(space)]),
            kernel.call(thread, Method::ThreadSetRoot, &[at(root)]),
            kernel.call(thread, Method::ThreadBindSchedContext, &[at(sched)]),
        ];
        if let Some(n) = steps.iter().position(|s| *s != 0) {
            let status = steps.get(n).copied().unwrap_or(0);
            return 100 + u64::try_from(n).unwrap_or(0) + 100 * status;
        }
        let image = |n: u64| super::second::buffer_word(BUFFER, n);
        for n in 0..u64::from(columen_abi::aarch64::REGISTER_IMAGE) {
            image(n).store(0, Ordering::Relaxed);
        }
        let trap = super::object(info, What::TrapPage).map_or(0, |o| o.value);
        image(0).store(at(bell), Ordering::Relaxed);
        image(1).store(trap, Ordering::Relaxed);
        image(2).store(u64::from(door), Ordering::Relaxed);
        image(3).store(u64::from(reply), Ordering::Relaxed);
        image(columen_abi::aarch64::STACK_WORD as u64).store(STACK + 0x4000, Ordering::Relaxed);
        let entry = other as extern "C" fn(u64, u64, u64, u64) -> ! as usize;
        image(columen_abi::aarch64::INSTRUCTION_WORD as u64)
            .store(u64::try_from(entry).unwrap_or(0), Ordering::Relaxed);
        if kernel.method(thread, Method::ThreadWriteRegisters) != 0 {
            return 30;
        }
        let mine = pattern(MINE);
        put(&mine);
        if kernel.method(thread, Method::ThreadResume) != 0 {
            return 31;
        }
        // Until it rang, on this core: it runs only while this waits.
        let end = super::now().saturating_add(hz / 10);
        while word(RANG).load(Ordering::Acquire) == 0 && super::now() < end {
            let _ = kernel.trap(Trap::Wait.raw(), at(bell), 0, [0, FOREVER, 0, 0, 0]);
        }
        keep(AFTER_SWITCH);
        if word(RANG).load(Ordering::Acquire) == 0 {
            let _ = kernel.method(thread, Method::ThreadSuspend);
            return 32;
        }
        // It waits on the endpoint once it has run on from its ring.
        let _ = kernel.trap(Trap::Yield.raw(), 0, 0, [0; 5]);
        kernel.say("vector registers: a call to the other thread");
        let info = MessageInfo::new(0, 0, 0).map_or(0, MessageInfo::raw);
        let called = kernel.trap(Trap::Call.raw(), at(door), info, [0, FOREVER, 0, 0, 0]);
        keep(AFTER_CALL);
        let _ = kernel.method(thread, Method::ThreadSuspend);
        if called != 0 || word(SERVED).load(Ordering::Acquire) != 1 {
            return 33 + 100 * called;
        }
        let theirs = pattern(THEIRS);
        u64::from(!is(FOUND, &[0; WORDS]))
            | u64::from(!is(AFTER_SWITCH, &mine)) << 1
            | u64::from(!is(AFTER_CALL, &mine)) << 2
            | u64::from(!is(KEPT, &theirs)) << 3
    }
}

/// A second thread of this program, on another core (the kernel
/// thread's order, 2026-12-31): it waits with a deadline, is moved to
/// the boot core in its wait and times out there; moved back and woken,
/// it writes a page that this thread then unmaps while it is in the
/// program on its core, and the writes it can still make after that
/// would show a translation the other core kept.
#[cfg(feature = "test")]
mod second {
    use super::{now, Info, Kernel, ObjectType, SlotAddr, Trap};
    use columen_abi::arguments::NO_SLOT;
    use columen_abi::boot::What;
    use columen_abi::{Access, Error, Method, Rights, ENDLESS, FOREVER};
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Where its stack is mapped (a frame of 16 KiB).
    const STACK: u64 = 0x4014_0000;
    /// Where its page is mapped for it.
    const THEIRS: u64 = 0x4018_0000;
    /// Where the same page is mapped for this thread, through a copy of
    /// the capability, which stays when the other mapping goes.
    const MINE: u64 = 0x4019_0000;
    /// Where this thread's message buffer is: a thread's registers are
    /// written there.
    const BUFFER: u64 = 0x401a_0000;
    /// The page's words: what it counts, the status of its wait, that it
    /// woke, when it woke, that it began.
    const COUNT: u64 = 0;
    const STATUS: u64 = 1;
    const WOKE: u64 = 2;
    const WOKE_AT: u64 = 3;
    const BEGAN: u64 = 4;
    /// Where the page is mapped for the window that takes its table
    /// away: below a last table of its own, made for it.
    const TABLED: u64 = 0x4020_0000;
    /// The windows: after a wake, a start on its core, a move while it
    /// counts, its core idle when the mapping goes, its table taken.
    /// Three were the review of dee042503's; the last two its next
    /// (80615fed5). A core started after the space ran elsewhere needs
    /// none: it comes with no translations at all (the entry forgets
    /// every one before its MMU is on, `start.rs`).
    const WINDOWS: u64 = 6;
    const MOVED: u64 = 2;
    const IDLE: u64 = 3;
    const TABLE: u64 = 4;
    /// Its table taken, and the table's memory then made a page of this
    /// program's, filled with entries that would map a third frame
    /// (review of 817188c87): a walk the cores kept through the old
    /// table would find them. HVF hides such a walk; the window is for
    /// the first KVM host or board.
    const REUSED: u64 = 5;
    /// How many times the windows of a start on its core (1), a move
    /// (2), a cut table (4) and its memory used again (5) are run in one
    /// boot: once alone each held under `no-forget` in some boots, a
    /// weak control, and each is the only net for its path (reviews of
    /// 81eb174ae and d763c07f2; window 1 held in one of some twenty
    /// boots on four cores after the vector check was added before it).
    /// A window fails if any of its rounds does.
    const ROUNDS: u64 = 8;
    /// The runs of the windows: 0, `ROUNDS` of 1 and of 2, 3, `ROUNDS`
    /// of 4 and of 5. The window of run `run`, and whether it is a
    /// round after its first.
    const RUNS: u64 = 2 + 4 * ROUNDS;
    fn window_of(run: u64) -> (u64, bool) {
        match run {
            0 => (0, false),
            r if r < 1 + ROUNDS => (1, r > 1),
            r if r < 1 + 2 * ROUNDS => (MOVED, r > 1 + ROUNDS),
            r if r == 1 + 2 * ROUNDS => (IDLE, false),
            r if r < 2 + 3 * ROUNDS => (TABLE, r > 2 + 2 * ROUNDS),
            r => (REUSED, r > 2 + 3 * ROUNDS),
        }
    }
    /// Where the page is mapped for that window, below a table made of
    /// memory of its own.
    const AGAIN: u64 = 0x4040_0000;
    /// Where the table's memory is mapped again, as a page, and where
    /// the third frame is, for this thread to read.
    const FILLED: u64 = 0x401b_0000;
    const THIRD: u64 = 0x401c_0000;
    /// The badge its faults come with.
    const BADGE: u64 = 0x51;

    /// A word of a message buffer mapped at `at`, for another check.
    pub fn buffer_word(at: u64, n: u64) -> &'static AtomicU64 {
        word(at, u64::from(columen_abi::buffer::MESSAGE) + n)
    }

    fn word(at: u64, n: u64) -> &'static AtomicU64 {
        let place: *mut u64 =
            core::ptr::with_exposed_provenance_mut(usize::try_from(at + n * 8).unwrap_or(0));
        // SAFETY: a page the kernel mapped for this program, writable,
        // for as long as the mapping is there; its words are used only
        // as atomics, by this thread and the other.
        unsafe { AtomicU64::from_ptr(place) }
    }

    /// The other thread: it waits on `bell` until `deadline`, says how
    /// that went, waits again until it is woken, and then counts.
    extern "C" fn other(page: u64, bell: u64, deadline: u64, trap: u64) -> ! {
        let kernel = Kernel { page: trap };
        word(page, BEGAN).store(1, Ordering::Release);
        let status = kernel.trap(Trap::Wait.raw(), bell, 0, [0, deadline, 0, 0, 0]);
        word(page, WOKE_AT).store(now(), Ordering::Relaxed);
        word(page, STATUS).store(status, Ordering::Relaxed);
        word(page, WOKE).store(1, Ordering::Release);
        let _ = kernel.trap(Trap::Wait.raw(), bell, 0, [0, FOREVER, 0, 0, 0]);
        let count = word(page, COUNT);
        loop {
            // Relaxed: the other thread only looks whether it moves.
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Until `done` holds or a tenth of a second has gone.
    fn until(hz: u64, done: impl Fn() -> bool) -> bool {
        let end = now().saturating_add(hz / 10);
        while now() < end {
            if done() {
                return true;
            }
            core::hint::spin_loop();
        }
        done()
    }

    /// A line of four words in hex, for what a failed window found.
    pub fn say_words(kernel: Kernel, words: [u64; 4]) {
        let mut line = [b' '; 47];
        for (n, word) in words.iter().enumerate() {
            for d in 0..11usize {
                let nibble = u8::try_from(word >> ((10 - d) * 4) & 0xf).unwrap_or(0);
                if let Some(c) = line.get_mut(n * 12 + d) {
                    *c = if nibble < 10 {
                        b'0' + nibble
                    } else {
                        b'a' + nibble - 10
                    };
                }
            }
        }
        kernel.say(core::str::from_utf8(&line).unwrap_or("?"));
    }

    /// Say how it went: `0` all, otherwise the step that failed.
    pub fn said(kernel: Kernel, step: u64) {
        match step {
            0 => {
                kernel.say("a second thread ran on another core");
                kernel.say("it was moved in its wait and timed out");
                kernel.say("its page went at once when it was unmapped");
                kernel.say("after a wake, a start, a move, on an idle");
                kernel.say("core, and with its table taken: each heard");
                kernel.say("and its table reused: no walk, 8 rounds each");
            }
            n if n >= 100 => {
                let mut line = *b"the unmap windows that failed: 000000";
                let len = line.len();
                for w in 0..6usize {
                    if let Some(d) = line.get_mut(len - 6 + w) {
                        *d = if (n - 100) >> w & 1 == 1 {
                            b'0' + u8::try_from(w).unwrap_or(0)
                        } else {
                            b'-'
                        };
                    }
                }
                kernel.say(core::str::from_utf8(&line).unwrap_or("the unmap windows failed"));
            }
            n => {
                let mut line = *b"the second thread failed at step   ";
                let len = line.len();
                if let Some(d) = line.get_mut(len - 2) {
                    *d = b'0' + u8::try_from(n / 10 % 10).unwrap_or(0);
                }
                if let Some(d) = line.get_mut(len - 1) {
                    *d = b'0' + u8::try_from(n % 10).unwrap_or(0);
                }
                kernel.say(core::str::from_utf8(&line).unwrap_or("the second thread failed"));
            }
        }
    }

    /// The steps, each checked; the first that fails is the answer.
    pub fn run(
        kernel: Kernel,
        info: &Info<'_>,
        (block, bell, me): (u32, u32, u32),
        (core, next): (u64, Option<u64>),
        hz: u64,
    ) -> u64 {
        let slot = |what| super::object(info, what).map_or(0, |o| o.slot);
        let (space, root, control) = (
            slot(What::Space),
            slot(What::Root),
            slot(What::SchedControl),
        );
        let free = bell + 1;
        let (buffer, thread, sched, stack, page, copy, theirs) = (
            free,
            free + 1,
            free + 2,
            free + 3,
            free + 4,
            free + 5,
            free + 6,
        );
        let (door, reply, told, table) = (free + 7, free + 8, free + 9, free + 10);
        let (scratch, table2, again, third) = (free + 11, free + 12, free + 13, free + 14);
        // The third frame, from a block of memory of its own that
        // nothing else is made from, so that it is the block's first
        // page and its address is the block's (objects go from the
        // start, their headers from the end: a block of two pages at
        // least).
        let other_block = info
            .entries::<super::Memory>()
            .filter(|m| m.slot != block && m.bits >= 13)
            .min_by_key(|m| m.bits);
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let ok = |status: u64| status == 0;
        let make = |kind: ObjectType, bits: u64, to: u32| loop {
            let status = kernel.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), bits, at(to)],
            );
            if status != u64::from(Error::Preempted.raw()) {
                break status;
            }
        };
        let write = u64::from(Access::Write.raw());
        let steps = [
            make(ObjectType::Frame, 12, buffer),
            kernel.call(
                buffer,
                Method::FrameMap,
                &[at(space), BUFFER | write, NO_SLOT],
            ),
            kernel.call(me, Method::ThreadSetIpcBuffer, &[at(buffer)]),
            make(ObjectType::Thread, 0, thread),
            make(ObjectType::SchedContext, 0, sched),
            make(ObjectType::Frame, 14, stack),
            make(ObjectType::Frame, 12, page),
            make(ObjectType::Notification, 0, theirs),
            kernel.call(
                stack,
                Method::FrameMap,
                &[at(space), STACK | write, NO_SLOT],
            ),
            kernel.call(
                page,
                Method::FrameMap,
                &[at(space), THEIRS | write, NO_SLOT],
            ),
            kernel.call(
                root,
                Method::CNodeCopy,
                &[
                    at(page),
                    u64::from(copy),
                    u64::from(Rights::READ.union(Rights::WRITE).raw()),
                ],
            ),
            kernel.call(copy, Method::FrameMap, &[at(space), MINE | write, NO_SLOT]),
            kernel.call(
                control,
                Method::SchedControlConfigure,
                &[at(sched), ENDLESS, 0, core],
            ),
            kernel.call(thread, Method::ThreadSetSpace, &[at(space)]),
            kernel.call(thread, Method::ThreadSetRoot, &[at(root)]),
            kernel.call(thread, Method::ThreadBindSchedContext, &[at(sched)]),
            make(ObjectType::Endpoint, 0, door),
            make(ObjectType::Reply, 0, reply),
            make(ObjectType::PageTable, 0, table),
            kernel.call(
                root,
                Method::CNodeMint,
                &[
                    at(door),
                    u64::from(told),
                    u64::from(Rights::WRITE.raw()),
                    BADGE,
                ],
            ),
            kernel.call(thread, Method::ThreadSetFaultEndpoint, &[at(told)]),
            make(ObjectType::Untyped, 14, scratch),
        ];
        if let Some(n) = steps.iter().position(|s| !ok(*s)) {
            return u64::try_from(n).unwrap_or(0) + 1;
        }
        let Some(other_block) = other_block else {
            return 17;
        };
        let third_at = other_block.base;
        let made_third = loop {
            let status = kernel.call(
                other_block.slot,
                Method::UntypedRetype,
                &[u64::from(ObjectType::Frame.raw()), 12, at(third)],
            );
            if status != u64::from(Error::Preempted.raw()) {
                break status;
            }
        };
        if !ok(made_third) {
            say_words(
                kernel,
                [made_third, other_block.base, u64::from(other_block.bits), 0],
            );
            return 18;
        }
        if !ok(kernel.call(
            third,
            Method::FrameMap,
            &[at(space), THIRD | write, NO_SLOT],
        )) {
            return 19;
        }
        // Its registers: the entry and its four words, its stack, and
        // nothing to return to.
        let deadline = now().saturating_add(hz / 50);
        let image = |n: u64| word(BUFFER, u64::from(columen_abi::buffer::MESSAGE) + n);
        for n in 0..u64::from(columen_abi::aarch64::REGISTER_IMAGE) {
            image(n).store(0, Ordering::Relaxed);
        }
        let entry = other as extern "C" fn(u64, u64, u64, u64) -> ! as usize;
        let trap = super::object(info, What::TrapPage).map_or(0, |o| o.value);
        for (n, value) in [THEIRS, at(theirs), deadline, trap]
            .into_iter()
            .zip(0u64..)
            .map(|(v, n)| (n, v))
        {
            image(n).store(value, Ordering::Relaxed);
        }
        image(columen_abi::aarch64::STACK_WORD as u64).store(STACK + 0x4000, Ordering::Relaxed);
        image(columen_abi::aarch64::INSTRUCTION_WORD as u64)
            .store(u64::try_from(entry).unwrap_or(0), Ordering::Relaxed);
        if !ok(kernel.method(thread, Method::ThreadWriteRegisters)) {
            return 20;
        }
        if !ok(kernel.method(thread, Method::ThreadResume)) {
            return 21;
        }
        // It begins on its core and waits there.
        if !until(hz, || word(MINE, BEGAN).load(Ordering::Acquire) == 1) {
            return 22;
        }
        let soon = now().saturating_add(hz / 500);
        while now() < soon {
            core::hint::spin_loop();
        }
        if word(MINE, WOKE).load(Ordering::Acquire) != 0 {
            return 23;
        }
        // Moved to this core in its wait; this thread then waits past
        // its deadline, so that this core's timer must end its wait.
        if !ok(kernel.call(
            control,
            Method::SchedControlConfigure,
            &[at(sched), ENDLESS, 0, 0],
        )) {
            return 24;
        }
        let waited = kernel.wait_until(bell, deadline.saturating_add(hz / 50));
        if waited != u64::from(Error::TimedOut.raw()) {
            return 25;
        }
        let woke_at = word(MINE, WOKE_AT).load(Ordering::Relaxed);
        if word(MINE, WOKE).load(Ordering::Acquire) != 1 {
            return 26;
        }
        if word(MINE, STATUS).load(Ordering::Relaxed) != u64::from(Error::TimedOut.raw())
            || woke_at < deadline
        {
            return 27;
        }
        // Moved back, and woken there: it counts on its core.
        if !ok(kernel.call(
            control,
            Method::SchedControlConfigure,
            &[at(sched), ENDLESS, 0, core],
        )) {
            return 28;
        }
        if !ok(kernel.trap(Trap::Signal.raw(), at(theirs), 0, [0; 5])) {
            return 29;
        }
        let count = word(MINE, COUNT);
        // The unmap windows, each its own check: a window whose check
        // fails is told in the mask and the next goes on, so that a
        // plant shows that each can fail.
        let mut failed = 0u64;
        const _: () = assert!(WINDOWS == 6);
        for run in 0..RUNS {
            let (window, again_round) = window_of(run);
            let base = 30 + window * 10;
            let there = match window {
                TABLE => TABLED,
                REUSED => AGAIN,
                _ => THEIRS,
            };
            if window > 0 {
                // Stopped wherever it was, its mapping again, and its
                // registers at the loop that only counts.
                if !ok(kernel.method(thread, Method::ThreadSuspend)) {
                    return base;
                }
                count.store(0, Ordering::Relaxed);
                if window == TABLE {
                    // The last round's table went with its delete: a
                    // new one in the same slot.
                    if again_round {
                        let made = make(ObjectType::PageTable, 0, table);
                        if !ok(made) {
                            return base + 1;
                        }
                    }
                    let level =
                        kernel.call(space, Method::AddressSpaceMapTable, &[at(table), TABLED, 4]);
                    if !ok(level) {
                        return base + 1;
                    }
                }
                if window == REUSED && again_round {
                    // The last round's frame of the table's memory goes,
                    // so that the block is empty and made from again.
                    if !ok(kernel.call(root, Method::CNodeDelete, &[u64::from(again)])) {
                        return base + 7;
                    }
                    word(THIRD, COUNT).store(0, Ordering::Relaxed);
                }
                if window == REUSED {
                    let made = loop {
                        let status = kernel.call(
                            scratch,
                            Method::UntypedRetype,
                            &[u64::from(ObjectType::PageTable.raw()), 0, at(table2)],
                        );
                        if status != u64::from(Error::Preempted.raw()) {
                            break status;
                        }
                    };
                    let mapped =
                        kernel.call(space, Method::AddressSpaceMapTable, &[at(table2), AGAIN, 4]);
                    if !ok(made) || !ok(mapped) {
                        say_words(kernel, [made, mapped, 0, 0]);
                        return base + 1;
                    }
                }
                // After the last window's table went, the page's mapping
                // went with it; what its capability still says of it is
                // ended here, whatever it says.
                if window == REUSED || window == TABLE {
                    let _ = kernel.method(page, Method::FrameUnmap);
                }
                let mapped =
                    kernel.call(page, Method::FrameMap, &[at(space), there | write, NO_SLOT]);
                if !ok(mapped) {
                    say_words(kernel, [mapped, window, 0, 0]);
                    return base + 2;
                }
                for n in 0..u64::from(columen_abi::aarch64::REGISTER_IMAGE) {
                    image(n).store(0, Ordering::Relaxed);
                }
                image(0).store(there, Ordering::Relaxed);
                image(columen_abi::aarch64::STACK_WORD as u64)
                    .store(STACK + 0x4000, Ordering::Relaxed);
                let counts = counts as extern "C" fn(u64) -> ! as usize;
                image(columen_abi::aarch64::INSTRUCTION_WORD as u64)
                    .store(u64::try_from(counts).unwrap_or(0), Ordering::Relaxed);
                if !ok(kernel.method(thread, Method::ThreadWriteRegisters)) {
                    return base + 3;
                }
                if window == MOVED && next.is_none() {
                    let moved = [
                        kernel.call(
                            control,
                            Method::SchedControlConfigure,
                            &[at(sched), ENDLESS, 0, 0],
                        ),
                        kernel.call(
                            control,
                            Method::SchedControlConfigure,
                            &[at(sched), ENDLESS, 0, core],
                        ),
                    ];
                    if moved != [0, 0] {
                        return base + 4;
                    }
                }
                // A round after the first of a move starts again on its
                // own core, from which it is moved.
                if window == MOVED && again_round && next.is_some() {
                    let back = kernel.call(
                        control,
                        Method::SchedControlConfigure,
                        &[at(sched), ENDLESS, 0, core],
                    );
                    if !ok(back) {
                        return base + 4;
                    }
                }
                if !ok(kernel.method(thread, Method::ThreadResume)) {
                    return base + 5;
                }
            }
            // Relaxed: only whether it moves is looked at, here and below.
            if !until(hz, || count.load(Ordering::Relaxed) > 1000) {
                return base + 6;
            }
            if let (MOVED, Some(to)) = (window, next) {
                if !ok(kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(sched), ENDLESS, 0, to],
                )) {
                    return base + 7;
                }
                let was = count.load(Ordering::Relaxed);
                if !until(hz, || {
                    count.load(Ordering::Relaxed) > was.saturating_add(1000)
                }) {
                    return base + 8;
                }
            }
            let held = if window == IDLE {
                // Taken off its core, which then idles in its wait for
                // the interrupt: the unmap comes while that core runs
                // nothing, and the thread goes back to it after.
                if !ok(kernel.method(thread, Method::ThreadSuspend)) {
                    return base + 9;
                }
                let soon = now().saturating_add(hz / 500);
                while now() < soon {
                    core::hint::spin_loop();
                }
                true
            } else {
                false
            };
            // The count seen moving, and the mapping taken away at
            // once while it writes through it, on its core, with no call
            // and no timer of its own: once the call is back no write
            // can be made through it. Its first write after faults at
            // that address, which the fault endpoint hears in the window.
            let was = count.load(Ordering::Relaxed);
            let seen = until(hz, || held || count.load(Ordering::Relaxed) != was);
            let seen_at = now();
            // Made within a thousandth of a second of the count seen moving.
            let call_at = now();
            let removed = match window {
                // The table above the page goes, with what walks of
                // it the cores keep; the page is gone with it.
                TABLE => kernel.call(root, Method::CNodeDelete, &[u64::from(table)]),
                REUSED => kernel.call(root, Method::CNodeDelete, &[u64::from(table2)]),
                _ => kernel.method(page, Method::FrameUnmap),
            };
            let stood = count.load(Ordering::Relaxed);
            let late = !held && call_at.saturating_sub(seen_at) > hz / 1000;
            if !ok(removed) {
                return base + 9 + u64::from(window == TABLE);
            }
            if window == REUSED && !reuse(kernel, hz, (scratch, again, space), third_at) {
                return base + 8;
            }
            if held && !ok(kernel.method(thread, Method::ThreadResume)) {
                return base + 9;
            }
            let soon = now().saturating_add(hz / 100);
            while now() < soon {
                core::hint::spin_loop();
            }
            let heard = kernel.heard(door, reply, now().saturating_add(hz / 100));
            let fine = seen
                && !late
                && count.load(Ordering::Relaxed) == stood
                && word(THIRD, COUNT).load(Ordering::Relaxed) == 0
                && heard[0] == 0
                && heard[1] == BADGE
                && heard.get(3 + columen_abi::fault::ADDRESS).copied() == Some(there);
            if !fine {
                failed |= 1 << window;
                let checks = u64::from(seen)
                    | u64::from(!late) << 1
                    | u64::from(count.load(Ordering::Relaxed) == stood) << 2;
                let address = heard
                    .get(3 + columen_abi::fault::ADDRESS)
                    .copied()
                    .unwrap_or(0);
                say_words(kernel, [window << 8 | checks, heard[0], heard[1], address]);
                say_words(kernel, [heard[2], heard[3], heard[4], heard[5]]);
            }
        }
        let _ = kernel.method(thread, Method::ThreadSuspend);
        if failed != 0 {
            return 100 + failed;
        }
        0
    }

    /// The cut table's memory made a frame of this program's once the
    /// kernel lets it be (`Busy` while a record holds it), mapped, and
    /// filled with entries that would map `third` to a program to read
    /// and write: a last table's page entries, valid, accessed, not
    /// global, never run.
    fn reuse(
        kernel: Kernel,
        hz: u64,
        (scratch, again, space): (u32, u32, u32),
        third: u64,
    ) -> bool {
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let end = now().saturating_add(hz / 10);
        let made = loop {
            let status = kernel.call(
                scratch,
                Method::UntypedRetype,
                &[u64::from(ObjectType::Frame.raw()), 13, at(again)],
            );
            let busy = status == u64::from(Error::Busy.raw());
            if status != u64::from(Error::Preempted.raw()) && !(busy && now() < end) {
                break status;
            }
        };
        let write = u64::from(Access::Write.raw());
        if made != 0
            || kernel.call(
                again,
                Method::FrameMap,
                &[at(space), FILLED | write, NO_SLOT],
            ) != 0
        {
            return false;
        }
        // Valid page (0b11), EL0 may read and write (AP 01), inner
        // shareable, accessed, not global, never run.
        let entry = third | 0b11 | 1 << 6 | 0b11 << 8 | 1 << 10 | 1 << 11 | 1 << 53 | 1 << 54;
        // A table object is two pages, its entries and what the kernel
        // keeps beside them: both filled, whichever the walker read.
        for n in 0..1024 {
            // Relaxed: the barrier below orders them for the walker.
            word(FILLED, n).store(entry, Ordering::Relaxed);
        }
        // SAFETY: a barrier; nothing in memory changes.
        unsafe { core::arch::asm!("dsb ish", options(nostack, preserves_flags)) };
        true
    }

    /// The other thread started again: it only counts, through `page`.
    extern "C" fn counts(page: u64) -> ! {
        let count = word(page, COUNT);
        loop {
            // Relaxed: the other thread only looks whether it moves.
            count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The counter's count now (`CNTVCT_EL0`, which the kernel lets EL0
/// read).
fn now() -> u64 {
    let count: u64;
    // SAFETY: a read of the virtual counter changes nothing.
    // Not `nomem`, so that it stays where it is among the atomics of
    // the page two threads share.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) count, options(nostack)) };
    count
}

/// How many counts a second (`CNTFRQ_EL0`).
fn counter_rate() -> u64 {
    let hz: u64;
    // SAFETY: a read of the counter's rate changes nothing.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nomem, nostack)) };
    hz
}

/// The program cannot go on: an instruction that is none, which is
/// the thread's fault for the kernel to deal with.
fn stop() -> ! {
    loop {
        // SAFETY: UDF is defined to raise an undefined-instruction
        // exception and do nothing else.
        unsafe { asm!("udf #0", options(nomem, nostack)) };
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    stop()
}
