//! Columen's first program for x86-64.
//!
//! The loader carries this file and the kernel builds the first cell
//! from it. There is no root task yet; until there is, this program
//! shows that one runs: it reads what the kernel tells it, makes a
//! call through its trap page, and leaves the core. Built with the
//! feature `test` it first makes every kind of entry into the kernel
//! and says how each went, through calls that only a test image's
//! kernel answers.
//!
//! Each use of `unsafe` is the entry's name, the reading of what the
//! kernel mapped, or instructions the compiler does not write; each
//! is a row in `columen/TRUSTED.md`.
#![no_std]
#![no_main]

use columen_abi::boot::{self, Info, Object, What};
use columen_abi::{MessageInfo, Method, SlotAddr, Trap};
use core::arch::asm;

/// The kernel as this program reaches it: the page of trap stubs,
/// which begins with the call and a return.
#[derive(Clone, Copy)]
struct Kernel {
    page: u64,
}

impl Kernel {
    /// Make a trap and give back its status.
    fn trap(self, number: u64, capability: u64, info: u64) -> u64 {
        self.trap_with(number, capability, info, [0; 6])
    }

    /// Make a trap with message words and give back its status.
    fn trap_with(self, number: u64, capability: u64, info: u64, words: [u64; 6]) -> u64 {
        let [a, b, c, d, e, f] = words;
        let status: u64;
        // SAFETY: the page is the one the kernel mapped for this
        // program to run and named in the boot information; it holds
        // the call instruction and a return, so control comes back
        // here with the stack as it was. The kernel changes no
        // memory of the program's for any call made here, and every
        // register it may write is named.
        unsafe {
            asm!(
                "call {page}",
                page = in(reg) self.page,
                inout("rax") number => status,
                inout("rdi") capability => _,
                inout("rsi") info => _,
                inout("r8") a => _, inout("r9") b => _, inout("r12") c => _,
                inout("r13") d => _, inout("r14") e => _, inout("r15") f => _,
                out("rcx") _, out("r11") _, out("rdx") _, out("r10") _,
            );
        }
        status
    }

    /// Call a method with its message words, which are at most the
    /// six that registers carry (`columen_abi::arguments`).
    #[cfg_attr(not(feature = "test"), allow(dead_code))]
    fn call(self, slot: u32, method: Method, words: &[u64]) -> u64 {
        let count = u8::try_from(words.len()).unwrap_or(u8::MAX);
        let Some(info) = MessageInfo::new(method.raw(), count, 0).filter(|i| i.in_registers())
        else {
            return u64::MAX;
        };
        let mut carried = [0; 6];
        for (to, from) in carried.iter_mut().zip(words) {
            *to = *from;
        }
        self.trap_with(
            Trap::Call.raw(),
            SlotAddr::root(slot).raw(),
            info.raw(),
            carried,
        )
    }

    /// Call a method that takes nothing but the capability it is made
    /// on.
    fn method(self, slot: u32, method: Method) -> u64 {
        let info = MessageInfo::new(method.raw(), 0, 0).map_or(0, MessageInfo::raw);
        self.trap(Trap::Call.raw(), SlotAddr::root(slot).raw(), info)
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
pub extern "sysv64" fn _start(at: u64) -> ! {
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
    test::run(kernel, &info, at);
    #[cfg(not(feature = "test"))]
    {
        let _ = info;
        kernel.trap(Trap::Yield.raw(), 0, 0);
    }
    // Nothing more to do: the thread stops itself, and the call does
    // not return while nobody resumes it.
    kernel.method(thread, Method::ThreadSuspend);
    stop()
}

/// The program cannot go on: an instruction that is none, which is
/// the thread's fault for the kernel to deal with.
fn stop() -> ! {
    loop {
        // SAFETY: UD2 is defined to raise the invalid opcode
        // exception and do nothing else.
        unsafe { asm!("ud2", options(nomem, nostack)) };
    }
}

/// Every kind of entry into the kernel, made on purpose.
#[cfg(feature = "test")]
mod test {
    use super::{object, Kernel};
    use columen_abi::arguments::NO_SLOT;
    use columen_abi::boot::{Info, Memory, Processor, What};
    use columen_abi::test_image::{EXPECT, NO_SUCH_TRAP, OUTSIDE, RUN_ON, SAY, SAY_BYTES};
    use columen_abi::{Access, Error, Method, ObjectType, SlotAddr, Trap};
    use core::arch::asm;
    use core::sync::atomic::{AtomicU64, Ordering};

    // What a second thread of this program runs, on another core:
    // it counts in the word its stack register points at, for as
    // long as it runs. It uses no stack and makes no call.
    core::arch::global_asm!(
        ".global columen_test_count",
        "columen_test_count:",
        "2:",
        "lock inc qword ptr [rsp]",
        "pause",
        "jmp 2b",
    );
    extern "C" {
        /// The code above, only ever named for its address.
        fn columen_test_count();
    }

    /// How often the program looks for another core to have done
    /// something before it says that it has not.
    const LOOKS: u32 = 400_000_000;

    /// Whether the count moves on from `from`, looked at for a
    /// while; and what it was last.
    fn moves(count: &AtomicU64, from: u64) -> (bool, u64) {
        for _ in 0..LOOKS {
            let now = count.load(Ordering::Relaxed);
            if now != from {
                return (true, now);
            }
            core::hint::spin_loop();
        }
        (false, from)
    }

    /// Where the kernel's image is: an address this program must not
    /// be able to read.
    const KERNELS: u64 = 0xffff_ffff_8000_0000;
    /// A base of GS the program gives itself: an address of the
    /// kernel's.
    const BASE: u64 = 0xffff_8000_0000_0000;
    /// The trap flag and the nested-task flag.
    const TRAP_FLAG: u64 = 1 << 8;
    const NESTED_TASK: u64 = 1 << 14;
    /// What the trap register has when no fault came.
    const NONE: u64 = 0xffff;

    /// What the kernel said an expected fault was.
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Fault {
        code: u64,
        error: u64,
        address: u64,
    }

    /// Tell the kernel that the next fault is expected, run the
    /// instructions, and give back what the kernel said the fault
    /// was: the code is [`NONE`] if there was none. Instructions
    /// after `then` run where the program goes on, fault or none.
    macro_rules! probe {
        ($kernel:expr, [$($line:literal),+ $(,)?] $(then [$($after:literal),+ $(,)?])? $(, $name:ident = $value:expr)* $(,)?) => {{
            let (code, error, address): (u64, u64, u64);
            // SAFETY: the instructions are this test's own: each
            // either faults, and then the kernel of a test image has
            // the program go on at the label with every register but
            // the three named as it was, or does nothing to memory
            // the compiler knows of. What they push they pop, or the
            // processor does on its way to the label. The call is
            // `Kernel::trap`'s.
            unsafe {
                asm!(
                    "lea rdi, [rip + 2f]",
                    "mov eax, {expect}",
                    "call {page}",
                    "mov eax, {none}",
                    $($line,)+
                    "2:",
                    $($($after,)+)?
                    expect = const EXPECT,
                    none = const NONE,
                    page = in(reg) $kernel.page,
                    $($name = in(reg) $value,)*
                    out("rax") code, out("rdx") error, out("r8") address,
                    out("rdi") _, out("rsi") _, out("rcx") _, out("r11") _,
                );
            }
            Fault { code, error, address }
        }};
    }

    /// A line of the log: at most [`SAY_BYTES`] bytes.
    struct Line {
        bytes: [u8; 48],
        used: usize,
    }

    const _: () = assert!(SAY_BYTES == 48 && NESTED_TASK == 1 << 14);

    impl Line {
        fn new() -> Line {
            Line {
                bytes: [0; 48],
                used: 0,
            }
        }

        fn text(mut self, text: &str) -> Line {
            for byte in text.bytes() {
                if let Some(place) = self.bytes.get_mut(self.used) {
                    *place = byte;
                    self.used = self.used.saturating_add(1);
                }
            }
            self
        }

        fn hex(mut self, value: u64) -> Line {
            self = self.text(" ");
            let digits = (16 - value.leading_zeros() / 4).max(1);
            for n in (0..digits).rev() {
                let digit = u8::try_from(value >> (n * 4) & 15).unwrap_or(0);
                let byte = if digit < 10 {
                    b'0' + digit
                } else {
                    b'a' + (digit - 10)
                };
                if let Some(place) = self.bytes.get_mut(self.used) {
                    *place = byte;
                    self.used = self.used.saturating_add(1);
                }
            }
            self
        }

        fn say(&self, kernel: Kernel) {
            let mut words = [0u64; 6];
            for (word, chunk) in words.iter_mut().zip(self.bytes.chunks_exact(8)) {
                *word = u64::from_le_bytes(<[u8; 8]>::try_from(chunk).unwrap_or([0; 8]));
            }
            let [a, b, c, d, e, f] = words;
            // SAFETY: as in `Kernel::trap`; the kernel of a test
            // image reads the registers and writes the status.
            unsafe {
                asm!(
                    "call {page}",
                    page = in(reg) kernel.page,
                    inout("rax") SAY => _,
                    inout("rdi") self.used => _,
                    inout("rsi") a => _, inout("rdx") b => _, inout("r8") c => _,
                    inout("r9") d => _, inout("r10") e => _, inout("r12") f => _,
                    out("rcx") _, out("r11") _,
                );
            }
        }
    }

    /// Say how a check went, and what was seen if it went wrong.
    fn result(kernel: Kernel, name: &str, good: bool, seen: [u64; 3]) {
        Line::new()
            .text(name)
            .text(if good { " ok" } else { " FAILED" })
            .say(kernel);
        if !good {
            let [a, b, c] = seen;
            Line::new().text("  saw").hex(a).hex(b).hex(c).say(kernel);
        }
    }

    /// Say whether the fault was the one that had to come.
    fn faulted(kernel: Kernel, name: &str, fault: Fault, want: &[(u64, u64, u64)]) {
        let good = want.contains(&(fault.code, fault.error, fault.address));
        result(kernel, name, good, [fault.code, fault.error, fault.address]);
    }

    /// The base of GS set, a call made, and the base read again.
    fn base_kept(kernel: Kernel) -> (u64, u64) {
        let (status, after): (u64, u64);
        // SAFETY: as in `Kernel::trap`. The program uses GS for
        // nothing, and the base is zero again afterwards; the kernel
        // turned the two instructions on for programs.
        unsafe {
            asm!(
                "wrgsbase {base}",
                "mov eax, {yield_}",
                "call {page}",
                "rdgsbase {after}",
                "xor ecx, ecx",
                "wrgsbase rcx",
                yield_ = const Trap::Yield.raw(),
                page = in(reg) kernel.page,
                base = in(reg) BASE,
                after = out(reg) after,
                out("rax") status, out("rcx") _, out("r11") _,
                out("rdi") _, out("rsi") _,
            );
        }
        (status, after)
    }

    /// A call made with the nested-task flag set, and the flags
    /// after it.
    fn flag_kept(kernel: Kernel) -> (u64, u64) {
        let (status, flags): (u64, u64);
        // SAFETY: as in `Kernel::trap`. The flag means nothing to a
        // program in 64-bit mode but for an `IRETQ` of its own, and
        // is clear again afterwards; what is pushed is popped.
        unsafe {
            asm!(
                "pushfq",
                "or qword ptr [rsp], {flag}",
                "popfq",
                "mov eax, {yield_}",
                "call {page}",
                "pushfq",
                "mov {flags}, [rsp]",
                "btr qword ptr [rsp], 14",
                "popfq",
                flag = const NESTED_TASK,
                yield_ = const Trap::Yield.raw(),
                page = in(reg) kernel.page,
                flags = out(reg) flags,
                out("rax") status, out("rcx") _, out("r11") _,
                out("rdi") _, out("rsi") _,
            );
        }
        (status, flags)
    }

    /// A word of the program's own memory, read.
    fn read(at: u64) -> u64 {
        let Ok(place) = usize::try_from(at) else {
            return 0;
        };
        let word = core::ptr::with_exposed_provenance::<u64>(place);
        // SAFETY: the address is one the boot information says the
        // kernel mapped for this program to read, and nothing writes
        // there while it is read.
        unsafe { word.read_volatile() }
    }

    /// A word of memory the program mapped for itself, written.
    fn write(at: u64, value: u64) {
        let Ok(place) = usize::try_from(at) else {
            return;
        };
        let word = core::ptr::with_exposed_provenance_mut::<u64>(place);
        // SAFETY: the address is one this program has just had the
        // kernel map to write, from a frame nothing else names, and
        // no reference of the program's is to it.
        unsafe { word.write_volatile(value) }
    }

    /// Make every entry and say how each went.
    pub fn run(kernel: Kernel, info: &Info<'_>, at: u64) {
        let slot = |what| object(info, what).map(|o| (o.slot, o.value));
        let ok = |status: u64| status == 0;
        let error = |e: Error| u64::from(e.raw());

        let status = kernel.trap(Trap::Yield.raw(), 0, 0);
        result(kernel, "call", ok(status), [status, 0, 0]);

        // What the kernel says of the processors: every one the
        // firmware lists runs, and one of them is the one this
        // program started on. A test image is for machines where
        // that is so; one that is left out fails here, with its
        // number and the reason's.
        let (mut listed, mut boots, mut out) = (0u64, 0u64, None);
        for (number, processor) in (0u64..).zip(info.entries::<Processor>()) {
            listed += 1;
            boots += u64::from(processor.boot);
            if processor.left != 0 && out.is_none() {
                out = Some((number, u64::from(processor.left)));
            }
        }
        let (number, why) = out.unwrap_or((0, 0));
        result(
            kernel,
            "processors-run",
            listed >= 1 && boots == 1 && out.is_none(),
            [listed, number, why],
        );

        // A trap number that is none: the thread's fault.
        // The fault is at the call instruction in the trap page, so
        // the program goes on without the page's return: what it
        // would have taken off the stack is taken off after either.
        let fault = probe!(
            kernel,
            ["mov eax, 0x7777", "call {page}", "sub rsp, 8"] then ["add rsp, 8"],
        );
        result(
            kernel,
            "no-such-trap",
            fault.code == NO_SUCH_TRAP,
            [fault.code, fault.error, fault.address],
        );

        // The call instruction with the trap flag set: the kernel
        // runs without the flag, or it would be stepped itself, and
        // finds it in what the processor saved. The flag is set for
        // the instruction after the one that loads the flags, so
        // that has to be the call instruction itself and not a call
        // to the trap page: the kernel refuses it as one made outside
        // the page, and says which flags came with it.
        let fault = probe!(
            kernel,
            [
                "mov rax, {yield_}",
                "pushfq",
                "or qword ptr [rsp], {flag}",
                "popfq",
                "syscall",
            ],
            flag = TRAP_FLAG,
            yield_ = Trap::Yield.raw(),
        );
        result(
            kernel,
            "call-with-trap-flag",
            fault.code == OUTSIDE && fault.error & TRAP_FLAG != 0,
            [fault.code, fault.error, fault.address],
        );

        let fault = probe!(
            kernel,
            ["pushfq", "or qword ptr [rsp], {flag}", "popfq", "nop"],
            flag = TRAP_FLAG,
        );
        faulted(kernel, "user-single-step", fault, &[(1, 0, 0)]);

        // The vector, times eight, and "of the interrupt table".
        let fault = probe!(kernel, ["int 0x80"]);
        faulted(kernel, "int-0x80", fault, &[(13, 0x80 * 8 + 2, 0)]);

        let fault = probe!(kernel, ["hlt"]);
        faulted(kernel, "privileged-instruction", fault, &[(13, 0, 0)]);

        // Refused for want of a segment, or not an instruction at
        // all on an AMD processor.
        let fault = probe!(kernel, ["sysenter"]);
        faulted(kernel, "sysenter", fault, &[(13, 0, 0), (6, 0, 0)]);

        let (status, after) = base_kept(kernel);
        result(
            kernel,
            "user-gs-base",
            ok(status) && after == BASE,
            [status, after, 0],
        );

        let (status, flags) = flag_kept(kernel);
        result(
            kernel,
            "call-with-nested-task-flag",
            ok(status) && flags & NESTED_TASK != 0,
            [status, flags, 0],
        );

        // A read from user mode, of a page that is there or is not.
        let fault = probe!(kernel, ["mov rcx, [{at}]"], at = KERNELS);
        faulted(
            kernel,
            "kernel-read",
            fault,
            &[(14, 5, KERNELS), (14, 4, KERNELS)],
        );

        // Present, a write, from user mode: the program's own code,
        // and what the kernel told it.
        let code = u64::try_from((run as *const ()).addr()).unwrap_or(0);
        let fault = probe!(kernel, ["mov [{at}], rcx"], at = code);
        faulted(kernel, "code-write", fault, &[(14, 7, code)]);
        let fault = probe!(kernel, ["mov [{at}], rcx"], at = at);
        faulted(kernel, "information-write", fault, &[(14, 7, at)]);

        // The call instruction anywhere but in the trap page.
        let fault = probe!(
            kernel,
            ["mov rax, {yield_}", "syscall"],
            yield_ = Trap::Yield.raw()
        );
        result(
            kernel,
            "call-outside-trap-page",
            fault.code == OUTSIDE && fault.error & TRAP_FLAG == 0,
            [fault.code, fault.error, fault.address],
        );

        // Calls the kernel refuses, each with its number.
        let thread = slot(What::Thread).map_or(0, |(slot, _)| slot);
        let status = kernel.method(thread, Method::FrameSeal);
        result(
            kernel,
            "method-of-another-object",
            status == error(Error::BadMethod),
            [status, 0, 0],
        );
        let free = info.header().free_first;
        let status = kernel.method(free, Method::FrameSeal);
        result(
            kernel,
            "empty-slot",
            status == error(Error::EmptySlot),
            [status, 0, 0],
        );

        // A page unmapped by a call is gone when the call is back.
        let (seed, place) = slot(What::Seed).unwrap_or((0, 0));
        let before = read(place);
        let status = kernel.method(seed, Method::FrameUnmap);
        let fault = probe!(kernel, ["mov rcx, [{at}]"], at = place);
        result(
            kernel,
            "unmap-then-touch",
            before != 0
                && ok(status)
                && fault.code == 14
                && fault.error == 4
                && fault.address == place,
            [status, fault.code, fault.error],
        );

        // Memory of its own making: a frame from a block the kernel
        // gave it, mapped to write beside where the seed was, written
        // and read; and gone from the address space with the
        // capability it was mapped through.
        let block = info
            .entries::<Memory>()
            .max_by_key(|m| m.bits)
            .map_or(0, |m| m.slot);
        let (space, _) = slot(What::Space).unwrap_or((0, 0));
        let (root, _) = slot(What::Root).unwrap_or((0, 0));
        let fresh = place.wrapping_add(0x1000);
        let to = SlotAddr::root(free).raw();
        let made = kernel.call(
            block,
            Method::UntypedRetype,
            &[u64::from(ObjectType::Frame.raw()), 12, to],
        );
        let mapped = kernel.call(
            free,
            Method::FrameMap,
            &[
                SlotAddr::root(space).raw(),
                fresh | u64::from(Access::Write.raw()),
                NO_SLOT,
            ],
        );
        let kept = if ok(made) && ok(mapped) {
            let was = read(fresh);
            write(fresh, 0x5eed_f00d);
            (was, read(fresh))
        } else {
            (1, 0)
        };
        result(
            kernel,
            "retype-map-write",
            ok(made) && ok(mapped) && kept == (0, 0x5eed_f00d),
            [made, mapped, kept.1],
        );
        let status = kernel.call(root, Method::CNodeDelete, &[u64::from(free)]);
        let fault = probe!(kernel, ["mov rcx, [{at}]"], at = fresh);
        result(
            kernel,
            "delete-then-touch",
            ok(status) && fault.code == 14 && fault.error == 4 && fault.address == fresh,
            [status, fault.code, fault.error],
        );

        // The kernel sends the program on only into the program's
        // own code: naming the stack is a trap number that is none,
        // and what was said before is what that fault goes on from.
        let fault = probe!(
            kernel,
            [
                "mov rdi, rsp",
                "mov eax, {expect}",
                "call {page}",
                "sub rsp, 8"
            ] then ["add rsp, 8"],
        );
        result(
            kernel,
            "expect-outside-code",
            fault.code == NO_SUCH_TRAP,
            [fault.code, fault.error, fault.address],
        );

        // A thread of this program on another core (the test
        // image's own trap, since there is no scheduler): it counts
        // while it runs. Suspended from here it stops counting, and
        // its core idles; given to the core again it counts again.
        let other = (0u64..)
            .zip(info.entries::<Processor>())
            .find(|(_, p)| !p.boot && p.left == 0)
            .map(|(number, _)| number);
        if let Some(core) = other {
            let (control, _) = slot(What::SchedControl).unwrap_or((0, 0));
            let (thread, sched) = (free, free.wrapping_add(1));
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let made = [
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::Thread.raw()), 0, at(thread)],
                ),
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::SchedContext.raw()), 0, at(sched)],
                ),
                kernel.call(control, Method::SchedControlConfigure, &[at(sched), 1]),
                kernel.call(thread, Method::ThreadSetSpace, &[at(space)]),
                kernel.call(thread, Method::ThreadSetRoot, &[at(root)]),
                kernel.call(thread, Method::ThreadBindSchedContext, &[at(sched)]),
            ];
            let first_bad = made.iter().position(|status| !ok(*status));
            let count = AtomicU64::new(0);
            let counted = core::ptr::from_ref(&count).expose_provenance();
            let code: unsafe extern "C" fn() = columen_test_count;
            let begins = code as usize;
            let run = |kernel: Kernel| {
                kernel.trap_with(
                    RUN_ON,
                    at(thread),
                    0,
                    [
                        core,
                        u64::try_from(begins).unwrap_or(0),
                        u64::try_from(counted).unwrap_or(0),
                        0,
                        0,
                        0,
                    ],
                );
            };
            run(kernel);
            let (ran, _) = moves(&count, 0);
            result(
                kernel,
                "second-core-runs",
                first_bad.is_none() && ran,
                [
                    first_bad.map_or(0, |n| u64::try_from(n).unwrap_or(0) + 1),
                    first_bad.and_then(|n| made.get(n).copied()).unwrap_or(0),
                    core,
                ],
            );
            // When the call is back the thread runs nowhere: the
            // count stands.
            let status = kernel.method(thread, Method::ThreadSuspend);
            let stood = count.load(Ordering::Relaxed);
            for _ in 0..1_000_000 {
                core::hint::spin_loop();
            }
            let after = count.load(Ordering::Relaxed);
            result(
                kernel,
                "second-core-stopped",
                ok(status) && stood != 0 && after == stood,
                [status, stood, after],
            );
            run(kernel);
            let (again, _) = moves(&count, after);
            let status = kernel.method(thread, Method::ThreadSuspend);
            let gone = [
                kernel.call(root, Method::CNodeDelete, &[u64::from(thread)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(sched)]),
            ];
            result(
                kernel,
                "second-core-again",
                again && ok(status) && gone == [0, 0],
                [status, gone[0], gone[1]],
            );
        } else {
            Line::new().text("second-core none-to-run-on").say(kernel);
        }

        // A device given out and taken back (hardware layer design
        // H5-7): the first group's Device object, a domain with a
        // top table, the group put behind it and taken away again.
        // Each of the two calls is back only when every IOMMU has
        // read the group's entries again and answered. No device of
        // the group does anything meanwhile: the first group is the
        // host bridge's.
        let (control, _) = slot(What::IommuControl).unwrap_or((0, 0));
        let (device, domain, table) = (free, free.wrapping_add(1), free.wrapping_add(2));
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let issued = kernel.call(control, Method::IommuControlIssueDevice, &[0, at(device)]);
        if ok(issued) {
            let made = [
                kernel.call(
                    control,
                    Method::IommuControlMakeDomain,
                    &[at(block), at(domain)],
                ),
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::PageTable.raw()), 0, at(table)],
                ),
                kernel.call(domain, Method::DmaDomainMapTable, &[at(table), 0, 1]),
                kernel.call(domain, Method::DmaDomainAttach, &[at(device)]),
                kernel.call(domain, Method::DmaDomainAttach, &[at(device)]),
                kernel.call(domain, Method::DmaDomainDetach, &[at(device)]),
                kernel.call(domain, Method::DmaDomainAttach, &[at(device)]),
                // The domain goes with the device behind it.
                kernel.call(root, Method::CNodeDelete, &[u64::from(domain)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(table)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(device)]),
                kernel.call(control, Method::IommuControlIssueDevice, &[0, at(device)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(device)]),
            ];
            let twice = u64::from(Error::AlreadyMapped.raw());
            let expected = [0, 0, 0, 0, twice, 0, 0, 0, 0, 0, 0, 0];
            let first_bad = made
                .iter()
                .zip(expected)
                .position(|(got, want)| *got != want);
            result(
                kernel,
                "device-attach",
                first_bad.is_none(),
                [
                    first_bad.map_or(0, |n| u64::try_from(n).unwrap_or(0) + 1),
                    first_bad.and_then(|n| made.get(n).copied()).unwrap_or(0),
                    issued,
                ],
            );
        } else {
            Line::new()
                .text("device-attach none-to-give ")
                .hex(issued)
                .say(kernel);
        }

        Line::new().text("last-call ok").say(kernel);
    }
}

/// Nothing can be said from here, and the lints leave only a failed
/// check of a debug build: the program stops.
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    stop()
}
