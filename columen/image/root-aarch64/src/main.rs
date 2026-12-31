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
            }
            None => kernel.say("no other core to run a second thread on"),
        }
    }
    // Nothing more to do: the thread stops itself, and the call does
    // not return while nobody resumes it.
    kernel.method(thread, Method::ThreadSuspend);
    stop()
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

    /// Say how it went: `0` all, otherwise the step that failed.
    pub fn said(kernel: Kernel, step: u64) {
        match step {
            0 => {
                kernel.say("a second thread ran on another core");
                kernel.say("it was moved in its wait and timed out");
                kernel.say("its page went at once when it was unmapped");
                kernel.say("three times: after a wake, a start, a move");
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
        ];
        if let Some(n) = steps.iter().position(|s| !ok(*s)) {
            return u64::try_from(n).unwrap_or(0) + 1;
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
        // Three windows: after the move back and the wake; started
        // again on its core; and started again and then moved, while
        // it counts, to another core (the third; with two cores, to the
        // boot core's queue and back while it is stopped).
        for window in 0..3u64 {
            let base = 30 + window * 10;
            if window > 0 {
                // Its mapping again, and its registers at the loop.
                count.store(0, Ordering::Relaxed);
                if !ok(kernel.call(
                    page,
                    Method::FrameMap,
                    &[at(space), THEIRS | write, NO_SLOT],
                )) {
                    return base;
                }
                for n in 0..u64::from(columen_abi::aarch64::REGISTER_IMAGE) {
                    image(n).store(0, Ordering::Relaxed);
                }
                image(0).store(THEIRS, Ordering::Relaxed);
                image(columen_abi::aarch64::STACK_WORD as u64)
                    .store(STACK + 0x4000, Ordering::Relaxed);
                let counts = counts as extern "C" fn(u64) -> ! as usize;
                image(columen_abi::aarch64::INSTRUCTION_WORD as u64)
                    .store(u64::try_from(counts).unwrap_or(0), Ordering::Relaxed);
                if !ok(kernel.method(thread, Method::ThreadWriteRegisters)) {
                    return base + 1;
                }
                if window == 2 && next.is_none() {
                    let there = [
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
                    if there != [0, 0] {
                        return base + 2;
                    }
                }
                if !ok(kernel.method(thread, Method::ThreadResume)) {
                    return base + 3;
                }
            }
            // Relaxed: only whether it moves is looked at.
            if !until(hz, || count.load(Ordering::Relaxed) > 1000) {
                return base + 4;
            }
            if let (2, Some(to)) = (window, next) {
                if !ok(kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(sched), ENDLESS, 0, to],
                )) {
                    return base + 5;
                }
                // Relaxed: as above.
                let there = count.load(Ordering::Relaxed);
                if !until(hz, || {
                    count.load(Ordering::Relaxed) > there.saturating_add(1000)
                }) {
                    return base + 6;
                }
            }
            // Its mapping taken away while it writes through it, on its
            // core, with no call and no timer of its own: once the call
            // is back no write can be made through it. The count is read
            // the moment the call is back, and must stand from there.
            if !ok(kernel.method(page, Method::FrameUnmap)) {
                return base + 7;
            }
            // Relaxed: as above.
            let stood = count.load(Ordering::Relaxed);
            let soon = now().saturating_add(hz / 100);
            while now() < soon {
                core::hint::spin_loop();
            }
            // Relaxed: as above.
            if count.load(Ordering::Relaxed) != stood {
                return base + 8;
            }
        }
        0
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
