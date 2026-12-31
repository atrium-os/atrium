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
            }
            None => kernel.say("no other core to run a second thread on"),
        }
    }
    // Nothing more to do: the thread stops itself, and the call does
    // not return while nobody resumes it.
    kernel.method(thread, Method::ThreadSuspend);
    stop()
}

/// Whose a thread's vector registers are (review A64-14): this thread
/// puts a pattern in `d0` and `d7`, starts another thread on its own
/// core and waits; that one must find them nought, puts its own there,
/// and wakes this one, which must find its pattern again. A kernel that
/// does not save them (the plant `no-vector-save`) fails both.
#[cfg(feature = "test")]
mod vectors {
    use super::{Info, Kernel, ObjectType, SlotAddr, Trap};
    use columen_abi::arguments::NO_SLOT;
    use columen_abi::boot::What;
    use columen_abi::{Access, Error, Method, ENDLESS, FOREVER};
    use core::arch::asm;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Where the other thread's stack, its page and this thread's
    /// message buffer are mapped.
    const STACK: u64 = 0x4016_0000;
    const PAGE: u64 = 0x401d_0000;
    const BUFFER: u64 = 0x401e_0000;
    /// The patterns, this thread's and the other's.
    const MINE: [u64; 2] = [0x0123_4567_89ab_cdef, 0x7777_0000_7777_0000];
    const THEIRS: [u64; 2] = [0x5555_aaaa_5555_aaaa, 0x0f0f_0f0f_0f0f_0f0f];

    fn word(n: u64) -> &'static AtomicU64 {
        let place: *mut u64 =
            core::ptr::with_exposed_provenance_mut(usize::try_from(PAGE + n * 8).unwrap_or(0));
        // SAFETY: the page mapped below for this program, writable,
        // for the rest of it; its words are used only as atomics.
        unsafe { AtomicU64::from_ptr(place) }
    }

    /// Put `[d0, d7]`.
    fn put(words: [u64; 2]) {
        // SAFETY: `FMOV D0, X0` and `FMOV D7, X1` as words (the target
        // has no vector registers, so nothing the compiler writes uses
        // them): they change those two registers and nothing else.
        unsafe {
            asm!(".inst 0x9e670000", ".inst 0x9e670027", in("x0") words[0], in("x1") words[1], options(nomem, nostack, preserves_flags))
        };
    }

    /// What `[d0, d7]` hold.
    fn got() -> [u64; 2] {
        let (a, b): (u64, u64);
        // SAFETY: `FMOV X0, D0` and `FMOV X1, D7` as words: they change
        // `x0` and `x1` alone.
        unsafe {
            asm!(".inst 0x9e660000", ".inst 0x9e6600e1", out("x0") a, out("x1") b, options(nomem, nostack, preserves_flags))
        };
        [a, b]
    }

    /// The other thread: what it found, its own put, the bell rung.
    extern "C" fn other(bell: u64, trap: u64) -> ! {
        let [a, b] = got();
        word(0).store(a, Ordering::Relaxed);
        word(1).store(b, Ordering::Relaxed);
        put(THEIRS);
        word(2).store(1, Ordering::Release);
        let kernel = Kernel { page: trap };
        let _ = kernel.trap(Trap::Signal.raw(), bell, 0, [0; 5]);
        loop {
            let _ = kernel.trap(Trap::Yield.raw(), 0, 0, [0; 5]);
            let [c, d] = got();
            // Relaxed: only looked at once this thread is suspended.
            word(3).store(c ^ d, Ordering::Relaxed);
        }
    }

    /// Say how it went.
    pub fn said(kernel: Kernel, step: u64) {
        match step {
            0 => kernel.say("vector registers: each thread's its own"),
            1 => kernel.say("vector registers: the next thread saw ours"),
            2 => kernel.say("vector registers: ours did not come back"),
            3 => kernel.say("vector registers: neither"),
            n => {
                let mut line = *b"vector registers: the check failed at     ";
                let len = line.len();
                for (k, ten) in [10_000u64, 1000, 100, 10, 1].into_iter().enumerate() {
                    if let Some(d) = line.get_mut(len - 5 + k) {
                        *d = b'0' + u8::try_from(n / ten % 10).unwrap_or(0);
                    }
                }
                kernel.say(
                    core::str::from_utf8(&line).unwrap_or("vector registers: the check failed"),
                );
            }
        }
    }

    /// The steps; the answer is `0`, `1` to `3` for what was wrong, or
    /// more for a step that failed.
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
        let (thread, sched, stack, page, bell, buffer) =
            (free, free + 1, free + 2, free + 3, free + 4, free + 5);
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
            return 10 + u64::try_from(n).unwrap_or(0) + 100 * status;
        }
        let image = |n: u64| super::second::buffer_word(BUFFER, n);
        for n in 0..u64::from(columen_abi::aarch64::REGISTER_IMAGE) {
            image(n).store(0, Ordering::Relaxed);
        }
        let trap = super::object(info, What::TrapPage).map_or(0, |o| o.value);
        image(0).store(at(bell), Ordering::Relaxed);
        image(1).store(trap, Ordering::Relaxed);
        image(columen_abi::aarch64::STACK_WORD as u64).store(STACK + 0x4000, Ordering::Relaxed);
        let entry = other as extern "C" fn(u64, u64) -> ! as usize;
        image(columen_abi::aarch64::INSTRUCTION_WORD as u64)
            .store(u64::try_from(entry).unwrap_or(0), Ordering::Relaxed);
        if kernel.method(thread, Method::ThreadWriteRegisters) != 0 {
            return 30;
        }
        put(MINE);
        if kernel.method(thread, Method::ThreadResume) != 0 {
            return 31;
        }
        // Until it rang, on this core: it runs only while this waits.
        let end = super::now().saturating_add(hz / 10);
        while word(2).load(Ordering::Acquire) == 0 && super::now() < end {
            let _ = kernel.trap(Trap::Wait.raw(), at(bell), 0, [0, FOREVER, 0, 0, 0]);
        }
        let back = got();
        let _ = kernel.method(thread, Method::ThreadSuspend);
        if word(2).load(Ordering::Acquire) == 0 {
            return 32;
        }
        let seen = [
            word(0).load(Ordering::Relaxed),
            word(1).load(Ordering::Relaxed),
        ];
        u64::from(seen != [0, 0]) | u64::from(back != MINE) << 1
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
    fn say_words(kernel: Kernel, words: [u64; 4]) {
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
