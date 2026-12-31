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
        self.trap_answered(number, capability, info, words).0
    }

    /// Make a trap with message words and give back its status, the
    /// message header it left and the first word of its answer.
    fn trap_answered(
        self,
        number: u64,
        capability: u64,
        info: u64,
        words: [u64; 6],
    ) -> (u64, u64, u64) {
        let [a, b, c, d, e, f] = words;
        let (status, said, first): (u64, u64, u64);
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
                inout("rsi") info => said,
                inout("r8") a => first, inout("r9") b => _, inout("r12") c => _,
                inout("r13") d => _, inout("r14") e => _, inout("r15") f => _,
                out("rcx") _, out("r11") _, out("rdx") _, out("r10") _,
            );
        }
        (status, said, first)
    }

    /// A message trap (`Send`, `Recv`, `Call`, `ReplyRecv`) on the
    /// capability in `slot` with a `second` one, two words and a
    /// deadline: the status, the header the kernel left, and the
    /// first two words of what came.
    #[cfg(feature = "test")]
    fn message(self, trap: Trap, slots: (u32, u32), words: [u64; 2], deadline: u64) -> [u64; 4] {
        let header = MessageInfo::new(0x77, 2, 0).map_or(0, MessageInfo::raw);
        self.message_of(header, trap, slots, words, deadline)
    }

    /// The same with the header given: a message of more words than
    /// the registers carry, or with capabilities, has the rest in
    /// the thread's message buffer (kernel spec §6.1.3).
    #[cfg(feature = "test")]
    fn message_of(
        self,
        header: u64,
        trap: Trap,
        slots: (u32, u32),
        words: [u64; 2],
        deadline: u64,
    ) -> [u64; 4] {
        let (status, said, first, second): (u64, u64, u64, u64);
        // SAFETY: as in `trap_answered`; the kernel answers a
        // message trap in the registers named as written.
        unsafe {
            asm!(
                "call {page}",
                page = in(reg) self.page,
                inout("rax") trap.raw() => status,
                inout("rdi") SlotAddr::root(slots.0).raw() => _,
                inout("rsi") header => said,
                inout("rdx") SlotAddr::root(slots.1).raw() => _,
                inout("r10") deadline => _,
                inout("r8") words[0] => first, inout("r9") words[1] => second,
                inout("r12") 0u64 => _, inout("r13") 0u64 => _,
                inout("r14") 0u64 => _, inout("r15") 0u64 => _,
                out("rcx") _, out("r11") _,
            );
        }
        [status, said, first, second]
    }

    /// A receive (`Recv`, or `ReplyRecv` with nothing in its answer)
    /// with a deadline, for a thread that handles faults: the status,
    /// the badge, the header and the five words of a fault's message
    /// (kernel spec §4.3a).
    #[cfg(feature = "test")]
    fn heard(self, trap: Trap, slots: (u32, u32), deadline: u64) -> [u64; 8] {
        let (status, badge, said): (u64, u64, u64);
        let (a, b, c, d, e): (u64, u64, u64, u64, u64);
        // SAFETY: as in `trap_answered`; the kernel answers a
        // message trap in the registers named as written.
        unsafe {
            asm!(
                "call {page}",
                page = in(reg) self.page,
                inout("rax") trap.raw() => status,
                inout("rdi") SlotAddr::root(slots.0).raw() => badge,
                inout("rsi") 0u64 => said,
                inout("rdx") SlotAddr::root(slots.1).raw() => _,
                inout("r10") deadline => _,
                inout("r8") 0u64 => a, inout("r9") 0u64 => b,
                inout("r12") 0u64 => c, inout("r13") 0u64 => d,
                inout("r14") 0u64 => e, inout("r15") 0u64 => _,
                out("rcx") _, out("r11") _,
            );
        }
        [status, badge, said, a, b, c, d, e]
    }

    /// `Wait` on the notification in `slot` without end: the status,
    /// and the bits that were there.
    #[cfg(feature = "test")]
    fn wait(self, slot: u32) -> (u64, u64) {
        self.wait_until(slot, u64::MAX)
    }

    /// `Wait` on the notification in `slot` until the processor's
    /// count of time reaches `deadline`: the status, and the bits
    /// that were there. Nought only asks, and all ones is no
    /// deadline.
    #[cfg(feature = "test")]
    fn wait_until(self, slot: u32, deadline: u64) -> (u64, u64) {
        let (status, bits): (u64, u64);
        // SAFETY: as in `trap_with`; the kernel answers a wait in
        // the two registers named as written.
        unsafe {
            asm!(
                "call {page}",
                page = in(reg) self.page,
                inout("rax") Trap::Wait.raw() => status,
                inout("rdi") SlotAddr::root(slot).raw() => bits,
                inout("rsi") 0u64 => _,
                inout("r10") deadline => _,
                inout("r8") 0u64 => _, inout("r9") 0u64 => _, inout("r12") 0u64 => _,
                inout("r13") 0u64 => _, inout("r14") 0u64 => _, inout("r15") 0u64 => _,
                out("rcx") _, out("r11") _, out("rdx") _,
            );
        }
        (status, bits)
    }

    /// Have a test image's kernel look at the IOMMUs' logs
    /// (`columen_abi::test_image::EVENTS`): how many events it read,
    /// and the last one's code, device and address.
    #[cfg(feature = "test")]
    fn events(self) -> (u64, [u64; 3]) {
        let (count, code, device, address): (u64, u64, u64, u64);
        // SAFETY: as in `trap_with`; the kernel of a test image
        // answers in the four registers named as written.
        unsafe {
            asm!(
                "call {page}",
                page = in(reg) self.page,
                inout("rax") columen_abi::test_image::EVENTS => count,
                inout("rdi") 0u64 => _,
                inout("rsi") 0u64 => _,
                inout("r8") 0u64 => code, inout("r9") 0u64 => device,
                inout("r12") 0u64 => address,
                inout("r13") 0u64 => _, inout("r14") 0u64 => _, inout("r15") 0u64 => _,
                out("rcx") _, out("r11") _, out("rdx") _, out("r10") _,
            );
        }
        (count, [code, device, address])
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

    /// Call a method that answers with a word: the status, and the
    /// word if the header the kernel left says one word.
    #[cfg(feature = "test")]
    fn asked(self, slot: u32, method: Method, words: &[u64]) -> (u64, Option<u64>) {
        let count = u8::try_from(words.len()).unwrap_or(u8::MAX);
        let Some(info) = MessageInfo::new(method.raw(), count, 0).filter(|i| i.in_registers())
        else {
            return (u64::MAX, None);
        };
        let mut carried = [0; 6];
        for (to, from) in carried.iter_mut().zip(words) {
            *to = *from;
        }
        let (status, said, first) = self.trap_answered(
            Trap::Call.raw(),
            SlotAddr::root(slot).raw(),
            info.raw(),
            carried,
        );
        let one = MessageInfo::new(0, 1, 0).map(MessageInfo::raw);
        (status, (Some(said) == one).then_some(first))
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
    use columen_abi::boot::{Config, Device, Function, Identity, Info, Memory, Processor, What};
    use columen_abi::processors::Processors;
    use columen_abi::rate::{Rate, SECOND};
    use columen_abi::test_image::{EXPECT, NO_SUCH_TRAP, OUTSIDE, SAY, SAY_BYTES, START};
    use columen_abi::x86_64::Can;
    use columen_abi::{Access, Error, Method, ObjectType, SlotAddr, Trap, ANSWER_LOST};
    use core::arch::asm;
    use core::arch::x86_64::__cpuid_count;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// The registers that are on, as the processor has them.
    fn extended_on() -> u32 {
        let low: u32;
        // SAFETY: XGETBV of register nought only reads it, into EAX
        // and EDX; the kernel turned the instruction on for programs
        // before it ran any.
        unsafe {
            asm!("xgetbv", in("ecx") 0u32, out("eax") low, out("edx") _,
                options(nomem, nostack, preserves_flags));
        }
        low
    }

    // What a second thread of this program runs, on another core:
    // it counts in the word its stack register points at, for as
    // long as it runs. It uses no stack and makes no call.
    core::arch::global_asm!(
        // The same begun with the flag set that would open program
        // memory to a kernel that kept it (bit 18; the two words
        // under the count are the thread's own).
        ".global columen_test_count_open",
        "columen_test_count_open:",
        "pushfq",
        "bts qword ptr [rsp], 18",
        "popfq",
        ".global columen_test_count",
        "columen_test_count:",
        "2:",
        "lock inc qword ptr [rsp]",
        "pause",
        "jmp 2b",
    );
    // What a second thread of this program runs that waits: where
    // its stack register points it finds the page of trap stubs, the
    // notification it waits at, and the word it counts in. It waits,
    // with no deadline (all ones), adds the bits it was woken with to
    // the count, and waits again.
    // A wait that is refused is added shifted up, and the thread
    // then yields for good, so that whoever shares its core goes on.
    core::arch::global_asm!(
        ".global columen_test_waits",
        "columen_test_waits:",
        "2:",
        "mov eax, 5",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "mov r10, -1",
        "call qword ptr [rsp]",
        "test rax, rax",
        "jnz 3f",
        "mov rcx, [rsp + 16]",
        "lock add qword ptr [rcx], rdi",
        "jmp 2b",
        "3:",
        "shl rax, 32",
        "mov rcx, [rsp + 16]",
        "lock add qword ptr [rcx], rax",
        "4:",
        "mov eax, 6",
        "xor edi, edi",
        "xor esi, esi",
        "call qword ptr [rsp]",
        "jmp 4b",
    );
    // And one that signals: it lets as many turns of a loop go by
    // as the fourth word says, signals the notification once, adds
    // one and the status shifted up to the count, and runs on
    // without a call.
    core::arch::global_asm!(
        ".global columen_test_signals",
        "columen_test_signals:",
        "mov rcx, [rsp + 24]",
        "2:",
        "pause",
        "dec rcx",
        "jnz 2b",
        "mov eax, 4",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "call qword ptr [rsp]",
        "shl rax, 32",
        "inc rax",
        "mov rcx, [rsp + 16]",
        "lock add qword ptr [rcx], rax",
        "3:",
        "pause",
        "jmp 3b",
    );
    // And one that waits with a deadline: as many counts of the
    // processor's time ahead as the fourth word says. It adds the
    // status and one to the count, once, and runs on without a
    // call. An answer that comes before the count it waited until
    // is no status at all: it adds 256 for it.
    core::arch::global_asm!(
        ".global columen_test_times_out",
        "columen_test_times_out:",
        "rdtsc",
        "shl rdx, 32",
        "or rax, rdx",
        "add rax, [rsp + 24]",
        "mov [rsp + 24], rax",
        "mov r10, rax",
        "mov eax, 5",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "call qword ptr [rsp]",
        "mov r8, rax",
        "rdtsc",
        "shl rdx, 32",
        "or rax, rdx",
        "cmp rax, [rsp + 24]",
        "jae 2f",
        "mov r8d, 255",
        "2:",
        "lea rax, [r8 + 1]",
        "mov rcx, [rsp + 16]",
        "lock add qword ptr [rcx], rax",
        "3:",
        "pause",
        "jmp 3b",
    );
    // And one that writes every floating-point and vector register and
    // both their control words, from the saved form the fifth word
    // points at, waits as many counts as the fourth word says, saves
    // them all where the sixth word points, counts one, and does it
    // again. This program is built without those registers: what is
    // in them is only what is loaded here.
    core::arch::global_asm!(
        ".global columen_test_fills",
        "columen_test_fills:",
        "2:",
        "mov eax, -1",
        "mov edx, -1",
        "mov rcx, [rsp + 32]",
        "xrstor64 [rcx]",
        "rdtsc",
        "shl rdx, 32",
        "or rax, rdx",
        "add rax, [rsp + 24]",
        "mov r10, rax",
        "mov eax, 5",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "call qword ptr [rsp]",
        "mov eax, -1",
        "mov edx, -1",
        "mov rcx, [rsp + 40]",
        "xsave64 [rcx]",
        "mov rcx, [rsp + 16]",
        "lock inc qword ptr [rcx]",
        "jmp 2b",
    );
    // What this program's own thread does beside it, a function that
    // is given the words it needs: the saved forms to load, to write
    // after a trap, to write after the other thread has counted so
    // far, and to load at the end; the page of trap stubs; the word
    // the other counts in and how far; and how many turns of a loop
    // to wait for that at the most. Between a load and the save after
    // it there is one trap (a yield nobody takes up), and then no
    // call at all: only the timer takes the core away.
    core::arch::global_asm!(
        ".global columen_test_keeps",
        "columen_test_keeps:",
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rbx, rdi",
        "mov eax, -1",
        "mov edx, -1",
        "mov rcx, [rbx]",
        "xrstor64 [rcx]",
        "mov eax, 6",
        "xor edi, edi",
        "xor esi, esi",
        "call qword ptr [rbx + 32]",
        "mov eax, -1",
        "mov edx, -1",
        "mov rcx, [rbx + 8]",
        "xsave64 [rcx]",
        "mov rcx, [rbx]",
        "xrstor64 [rcx]",
        "mov rsi, [rbx + 40]",
        "mov rdi, [rbx + 48]",
        "mov rcx, [rbx + 56]",
        "2:",
        "pause",
        "dec rcx",
        "jz 3f",
        "cmp qword ptr [rsi], rdi",
        "jb 2b",
        "3:",
        "mov rcx, [rbx + 16]",
        "xsave64 [rcx]",
        "mov rcx, [rbx + 24]",
        "xrstor64 [rcx]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    );
    extern "sysv64" {
        fn columen_test_keeps(words: *const u64);
    }

    /// A place for the registers in the standard form, as far as
    /// AVX-512's reach.
    #[repr(C, align(64))]
    struct Saved([u64; 344]);

    /// Where in that form a part of it is, in words.
    type Part = (usize, usize);

    impl Saved {
        /// The registers as a program finds them: the header says
        /// that none was used, and MXCSR is read all the same.
        fn new() -> Saved {
            let mut words = [0; 344];
            if let Some(mxcsr) = words.get_mut(3) {
                *mxcsr = 0x1f80;
            }
            Saved(words)
        }

        /// The parts beyond the first that are on: the halves, the
        /// masks and the registers above the sixteenth.
        fn parts(on: u64) -> [Part; 4] {
            [2u32, 5, 6, 7].map(|part| {
                if on >> part & 1 == 0 {
                    return (0, 0);
                }
                let said = __cpuid_count(0xd, part);
                ((said.ebx / 8) as usize, (said.eax / 8) as usize)
            })
        }

        /// Every register and both control words, by `seed`: numbers
        /// the older registers hold as they are, rounding that is not
        /// the usual and no exception that is let through.
        fn fill(&mut self, seed: u64, on: u64) {
            let round = seed % 3 + 1;
            let pattern = |n: usize| (n as u64 + 1).wrapping_mul(seed | 1);
            let parts = Self::parts(on);
            for (n, word) in self.0.iter_mut().enumerate() {
                *word = match n {
                    0 => 0xff_4100_0000 | 0x027f | round << 10,
                    3 => 0x9f80 | round << 13,
                    4..=19 if n % 2 == 0 => pattern(n) | 1 << 63,
                    4..=19 => 0x4000 | n as u64,
                    20..=51 => pattern(n),
                    64 => on,
                    _ if parts.iter().any(|(at, many)| (*at..at + many).contains(&n)) => pattern(n),
                    _ => 0,
                };
            }
        }

        /// How many words differ from `other`'s of those that say
        /// what a register holds.
        fn differs(&self, other: &Saved, on: u64) -> u64 {
            let parts = Self::parts(on);
            let mut many = 0;
            for (n, (a, b)) in self.0.iter().zip(&other.0).enumerate() {
                let compared = match n {
                    0 => 0xff_ffff_ffff,
                    3 => 0xffff_ffff,
                    4..=19 if n % 2 == 1 => 0xffff,
                    4..=51 => u64::MAX,
                    64 => on,
                    _ if parts.iter().any(|(at, many)| (*at..at + many).contains(&n)) => u64::MAX,
                    _ => 0,
                };
                many += u64::from((a ^ b) & compared != 0);
            }
            many
        }
    }

    // And one that serves: where the others find a notification
    // it finds an endpoint, and in the fourth word a Reply object.
    // It receives, counts the call, answers with the sum of the
    // two words it was sent in the first and waits for the next
    // call in the same trap, with the header it was sent: a longer
    // message goes back as it came, but for the first word of the
    // thread's message buffer, which it counts up by one where the
    // fifth word says the buffer is. An answer that reached nobody
    // (bit 34 of the status) it counts in the sixth word. A trap that
    // is refused is added to the count shifted up, and the thread
    // then yields for good.
    core::arch::global_asm!(
        ".global columen_test_serves",
        "columen_test_serves:",
        "mov eax, 2",
        "mov rdi, [rsp + 8]",
        "mov rdx, [rsp + 24]",
        "xor esi, esi",
        "mov r10, -1",
        "call qword ptr [rsp]",
        "2:",
        "btr rax, 34",
        "jnc 6f",
        "lock inc qword ptr [rsp + 40]",
        "6:",
        "test rax, rax",
        "jnz 3f",
        "mov rcx, [rsp + 16]",
        "lock inc qword ptr [rcx]",
        "mov rcx, [rsp + 32]",
        "test rcx, rcx",
        "jz 5f",
        "inc qword ptr [rcx]",
        "5:",
        "add r8, r9",
        "mov eax, 1",
        "mov rdi, [rsp + 24]",
        "mov rdx, [rsp + 8]",
        "mov r10, -1",
        "call qword ptr [rsp]",
        "jmp 2b",
        "3:",
        "shl rax, 32",
        "mov rcx, [rsp + 16]",
        "lock add qword ptr [rcx], rax",
        "4:",
        "mov eax, 6",
        "xor edi, edi",
        "xor esi, esi",
        "call qword ptr [rsp]",
        "jmp 4b",
    );
    // And one that faults: it waits at the notification until it is
    // told to go, counts one, writes to the address in the fourth
    // word, where nothing is mapped until whoever hears of the fault
    // maps something, counts 256 for having gone on, and runs an
    // instruction that is none, which nobody can mend: what comes
    // after it is run only if whoever hears of that fault moves the
    // thread past it. Then it counts 65536 and waits for good.
    core::arch::global_asm!(
        ".global columen_test_faults",
        "columen_test_faults:",
        "mov eax, 5",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "mov r10, -1",
        "call qword ptr [rsp]",
        "mov rcx, [rsp + 16]",
        "mov rbx, [rsp + 24]",
        "lock inc qword ptr [rcx]",
        "mov qword ptr [rbx], 0x5a",
        "lock add qword ptr [rcx], 0x100",
        "ud2",
        "lock add qword ptr [rcx], 0x10000",
        "2:",
        "mov eax, 5",
        "mov rdi, [rsp + 8]",
        "xor esi, esi",
        "mov r10, -1",
        "call qword ptr [rsp]",
        "jmp 2b",
        // Where a thread goes on that is to jump to an address no
        // page of a program can be at.
        ".global columen_test_jumps",
        "columen_test_jumps:",
        "jmp rax",
    );
    // A program of another system, for an address space of its own:
    // it makes two system calls by numbers of that system, the second
    // of which is one of this kernel's traps too, keeps what they
    // answered in r14 and r15, and ends at an instruction that is
    // none. It has no stack. This program holds no call instruction
    // but its two of the trap page, which the image script counts: two
    // breakpoints stand where one goes, here and in the entry below,
    // and are replaced as the pages are written.
    core::arch::global_asm!(
        ".balign 8",
        ".global columen_test_foreign",
        "columen_test_foreign:",
        "xor r12d, r12d",
        "xor r13d, r13d",
        "mov edi, 0x1000",
        "mov eax, 39",
        ".byte 0xcc, 0xcc",
        "mov r14, rax",
        "mov eax, 6",
        ".byte 0xcc, 0xcc",
        ".global columen_test_foreign_back",
        "columen_test_foreign_back:",
        "mov r15, rax",
        ".global columen_test_foreign_end",
        "columen_test_foreign_end:",
        "ud2",
        // Another call, with the flag set that stops it after every
        // instruction: that needs a stack, a page of its own.
        ".global columen_test_foreign_steps",
        "columen_test_foreign_steps:",
        "mov esp, 0x403000",
        "pushfq",
        "or qword ptr [rsp], 0x100",
        "popfq",
        ".byte 0xcc, 0xcc",
        ".global columen_test_foreign_stepped",
        "columen_test_foreign_stepped:",
        "ud2",
        ".balign 8",
    );
    // What stands in for that system, at the entry of the trap page:
    // it counts, keeps where the call came from and with which flags,
    // makes a call of this kernel's own (`Yield`), and answers the sum
    // of the number and the first argument.
    core::arch::global_asm!(
        ".balign 8",
        ".global columen_test_stands_in",
        "columen_test_stands_in:",
        "inc r13",
        "mov r8, rcx",
        "mov r9, r11",
        "mov rbx, rax",
        "mov eax, 6",
        ".byte 0xcc, 0xcc",
        "or r12, rax",
        "lea rax, [rbx + rdi]",
        "jmp r8",
        ".balign 8",
    );
    // An interrupt instruction for each number, four bytes each:
    // the instruction, and a jump to where the second register
    // says for the one that comes back.
    core::arch::global_asm!(
        ".global columen_test_ints",
        "columen_test_ints:",
        ".set columen_test_n, 0",
        ".rept 256",
        ".byte 0xcd, columen_test_n",
        "jmp rsi",
        ".set columen_test_n, columen_test_n + 1",
        ".endr",
    );
    const _: () =
        assert!(Trap::Wait.raw() == 5 && Trap::Signal.raw() == 4 && Trap::Yield.raw() == 6);
    const _: () = assert!(Trap::Recv.raw() == 2 && Trap::ReplyRecv.raw() == 1);
    const _: () = assert!(ANSWER_LOST == 1 << 34);
    extern "C" {
        /// The code above, only ever named for its address.
        fn columen_test_count();
        fn columen_test_count_open();
        fn columen_test_waits();
        fn columen_test_signals();
        fn columen_test_times_out();
        fn columen_test_fills();
        fn columen_test_serves();
        fn columen_test_faults();
        fn columen_test_jumps();
        fn columen_test_ints();
        fn columen_test_foreign();
        fn columen_test_foreign_back();
        fn columen_test_foreign_end();
        fn columen_test_foreign_steps();
        fn columen_test_foreign_stepped();
        fn columen_test_stands_in();
    }

    /// Where a thread that runs one of them begins.
    fn begins_at(code: unsafe extern "C" fn()) -> u64 {
        u64::try_from(code as usize).unwrap_or(0)
    }

    /// The turns of its loop a thread that signals lets go by first:
    /// long enough for the thread it wakes to be waiting by then.
    const BEFORE_SIGNAL: u64 = 20_000_000;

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
    /// The alignment flag, which is also the one that opens program
    /// memory to a kernel that has that guarded.
    const ALIGNMENT: u64 = 1 << 18;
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

    /// The machine's I/O ports (kernel spec §7.4), with the port of
    /// the first serial line that the kernel leaves alone: a driver's
    /// range is minted from an owner's copy, reads back what was
    /// written, reaches nothing beside it, and is gone with the
    /// owner's revoke; and what the kernel keeps nobody reaches.
    fn ports(kernel: Kernel, info: &Info<'_>) {
        use columen_abi::{ports::Ports, Rights};
        let error = |e: Error| u64::from(e.raw());
        const SCRATCH: u16 = 0x3ff;
        let slot = |what| object(info, what).map_or(0, |o| o.slot);
        let (every, root) = (slot(What::IoPorts), slot(What::Root));
        let end = info.header().free_end;
        let (owner, driver) = (end.wrapping_sub(1), end.wrapping_sub(2));
        let all = u64::from(Rights::ALL.raw());
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let port = u64::from(SCRATCH);
        let one = Ports::new(SCRATCH, 1).map_or(0, Ports::raw);
        let copied = kernel.call(
            root,
            Method::CNodeCopyOwner,
            &[at(every), u64::from(owner), all],
        );
        let mint = |from: u32, to: u32, range: u64| {
            kernel.call(
                root,
                Method::CNodeMint,
                &[at(from), u64::from(to), all, range],
            )
        };
        let minted = mint(owner, driver, one);
        let mut seen = [0; 2];
        for (seen, byte) in seen.iter_mut().zip([0x5a, 0xa5]) {
            let wrote = kernel.call(driver, Method::IoPortsWrite, &[port, 1, byte]);
            *seen = match kernel.asked(driver, Method::IoPortsRead, &[port, 1]) {
                (0, Some(read)) if wrote == 0 => read,
                (status, _) => status | wrote << 32,
            };
        }
        result(
            kernel,
            "port-read-back",
            copied == 0 && minted == 0 && seen == [0x5a, 0xa5],
            [copied | minted << 32, seen[0], seen[1]],
        );
        let bad = error(Error::BadArgument);
        let beside = kernel.call(driver, Method::IoPortsRead, &[port - 1, 1]);
        let across = kernel.call(driver, Method::IoPortsRead, &[port, 2]);
        let spare = end.wrapping_sub(3);
        let wider = mint(driver, spare, Ports::ALL.raw());
        result(
            kernel,
            "port-range-holds",
            [beside, across, wider] == [bad; 3],
            [beside, across, wider],
        );
        // Three the kernel keeps on every machine, or because it
        // writes there itself: the first with its last byte.
        let space = kernel.call(owner, Method::IoPortsRead, &[0xcf5, 4]);
        let reset = kernel.call(owner, Method::IoPortsWrite, &[0xcf9, 1, 0]);
        let line = kernel.call(owner, Method::IoPortsRead, &[0x3f8, 1]);
        result(
            kernel,
            "port-kept",
            [space, reset, line] == [bad; 3],
            [space, reset, line],
        );
        let revoked = kernel.call(root, Method::CNodeRevoke, &[u64::from(owner)]);
        let gone = kernel.call(driver, Method::IoPortsRead, &[port, 1]);
        let deleted = kernel.call(root, Method::CNodeDelete, &[u64::from(owner)]);
        result(
            kernel,
            "port-revoked",
            [revoked, gone, deleted] == [0, error(Error::EmptySlot), 0],
            [revoked, gone, deleted],
        );
    }

    /// The processor's count of time, which a deadline is a count
    /// of.
    fn now() -> u64 {
        // SAFETY: RDTSC reads a counter into two registers and
        // touches nothing else; the kernel leaves it on for
        // programs.
        unsafe { core::arch::x86_64::_rdtsc() }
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

    /// A call made with a flag set that a program may set and that
    /// does nothing to it, and the flags after it.
    fn flag_kept(kernel: Kernel, flag: u64) -> (u64, u64) {
        let (status, flags): (u64, u64);
        // SAFETY: as in `Kernel::trap`. The flag is the nested-task
        // one, which means nothing to a program in 64-bit mode but
        // for an `IRETQ` of its own, or the alignment one, which
        // the kernel has without effect; it is clear again
        // afterwards, and what is pushed is popped.
        unsafe {
            asm!(
                "pushfq",
                "or qword ptr [rsp], {flag}",
                "popfq",
                "mov eax, {yield_}",
                "call {page}",
                "pushfq",
                "mov {flags}, [rsp]",
                "and qword ptr [rsp], {clear}",
                "popfq",
                flag = in(reg) flag,
                clear = in(reg) !flag,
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
        // kernel mapped for this program to read, or one it has had
        // mapped itself; nothing writes there while it is read.
        unsafe { word.read_volatile() }
    }

    /// A word of memory the program mapped for itself, written.
    fn write(at: u64, value: u64) {
        let Ok(place) = usize::try_from(at) else {
            return;
        };
        let word = core::ptr::with_exposed_provenance_mut::<u64>(place);
        // SAFETY: the address is one this program has just had the
        // kernel map to write, from a frame no other mapping names
        // (the kernel writes it too where it is a message buffer,
        // which a volatile access allows for), and no reference of
        // the program's is to it.
        unsafe { word.write_volatile(value) }
    }

    /// Four bytes of a device's configuration space, read as the
    /// one access it has to be (quirk Q-32: this width, this
    /// register).
    fn read32(at: u64) -> u32 {
        let value: u32;
        // SAFETY: the address is in a page of configuration space
        // this program has just had the kernel map, and reading a
        // register there changes nothing of the program's.
        unsafe {
            asm!("mov eax, dword ptr [{at}]", at = in(reg) at, out("eax") value,
                options(nostack, readonly, preserves_flags));
        }
        value
    }

    /// Four bytes of a device's register that is four bytes wide,
    /// written as the one access it has to be.
    fn write32(at: u64, value: u32) {
        // SAFETY: the address is in a page of a device's registers
        // this program has just had the kernel map to write, and no
        // memory of the program's is there.
        unsafe {
            asm!("mov dword ptr [{at}], eax", at = in(reg) at, in("eax") value,
                options(nostack, preserves_flags));
        }
    }

    /// Two bytes of a device's configuration space, written likewise.
    fn write16(at: u64, value: u16) {
        // SAFETY: the address is in a page of configuration space
        // this program has just had the kernel map to write, and no
        // memory of the program's is there.
        unsafe {
            asm!("mov word ptr [{at}], ax", at = in(reg) at, in("ax") value,
                options(nostack, preserves_flags));
        }
    }

    /// QEMU's `edu` device: its vendor and device, the address of its
    /// own buffer as its transfers name it, and its registers.
    const EDU: u32 = 0x11e8_1234;
    const EDU_BUFFER: u64 = 0x4_0000;
    const EDU_FROM: u64 = 0x80;
    const EDU_TO: u64 = 0x88;
    const EDU_COUNT: u64 = 0x90;
    const EDU_COMMAND: u64 = 0x98;
    /// Where the device reaches the program's page: an address of
    /// the domain's, below the 28 bits the device keeps of one.
    const REACHED_AT: u64 = 0x0100_0000;
    /// How often the command register is read for a transfer to end.
    /// The device takes a tenth of a second of the machine's time.
    const EDU_LOOKS: u32 = 1 << 28;
    /// In the command register: interrupt when the transfer is done.
    const EDU_INTERRUPTS: u64 = 1 << 2;
    /// The vector the device is told to interrupt with. Nothing in
    /// the kernel serves it, and it is above the vectors of
    /// handlers: one that arrives stops the machine. As an entry of
    /// the group's interrupt table it is beyond the table's end.
    const EDU_VECTOR: u16 = 0xb1;
    /// What the device is told to send, each to the first
    /// processor: where it writes (the low half of the address) and
    /// what. A vector; then the same as each other kind a message
    /// can ask for (lowest priority, system management, the
    /// interrupt that cannot be masked, a processor's reset, an
    /// interrupt of the old controllers); then a vector at an
    /// address with the bit that elsewhere marks a remapped message.
    const MESSAGES: [(u16, u16); 7] = [
        (0, EDU_VECTOR),
        (0, EDU_VECTOR | 1 << 8),
        (0, EDU_VECTOR | 2 << 8),
        (0, EDU_VECTOR | 4 << 8),
        (0, EDU_VECTOR | 5 << 8),
        (0, EDU_VECTOR | 7 << 8),
        (0x10, 0xb5),
    ];
    /// Where every message interrupt is written, as a device's
    /// transfer names it; and what a device that writes there
    /// itself, with a copy, sends: two messages, the halves of this.
    const MESSAGES_AT: u64 = 0xfee0_0000;
    const FORGED: u64 = 0x0000_00b4_0000_00b3;
    /// How often a register is read after the device interrupted,
    /// for the interrupt to arrive if anything lets it.
    const INTERRUPT_LOOKS: u32 = 1 << 12;
    /// Vaahana's `edu` sends its message interrupt as often as this
    /// register is written with, as fast as the machine takes them
    /// (all ones: until nought is written), and reads as how many
    /// are left to send. Four bytes wide.
    const EDU_STORM: u64 = 0xa0;
    /// How many interrupts the storm that is left to run out has.
    const STORM: u32 = 200_000;
    /// What the device sends in the storm that has no end: like
    /// [`EDU_VECTOR`] beyond the end of the group's table.
    const STORM_VECTOR: u16 = 0xb6;
    /// How many calls are made for the storm to begin, at most.
    const STORM_LOOKS: u32 = 1 << 20;
    /// How many refused writes nobody answers for: more than the
    /// kernel lets by (`columen_core::MOST_UNANSWERED`).
    const UNANSWERED: u32 = 5;
    /// How many calls are made while the kernel measures.
    const ASKS: u32 = 512;

    /// What the transfer test has to work with.
    struct Driver {
        kernel: Kernel,
        root: u32,
        space: u32,
        block: u32,
        control: u32,
        /// The control of interrupts, where the kernel made one.
        irq: Option<u32>,
        /// How many processors run.
        cores: u64,
        /// The next slot with nothing in it, and the end of them.
        next: u32,
        end: u32,
        /// Five pages of the program's addresses with nothing at
        /// them: for a device's configuration space, its registers
        /// and the buffer, and the first two of another device.
        pages: u64,
    }

    /// A second device of the kind, in a group of its own, and what
    /// hears of what the IOMMU refuses it.
    struct Other {
        device: u32,
        bell: u32,
        handler: u32,
        number: u16,
        registers: u64,
    }

    impl Driver {
        fn slot(&mut self) -> Result<u32, (u64, u64)> {
            let slot = self.next;
            if slot >= self.end {
                return Err((0xff, 0));
            }
            self.next = slot.wrapping_add(1);
            Ok(slot)
        }

        /// One call; its step and status if it was refused.
        fn did(
            &self,
            step: u64,
            slot: u32,
            method: Method,
            words: &[u64],
        ) -> Result<(), (u64, u64)> {
            match self.kernel.call(slot, method, words) {
                0 => Ok(()),
                status => Err((step, status)),
            }
        }

        /// An object of `kind` from the untyped object at `from`.
        fn make(
            &mut self,
            step: u64,
            from: u32,
            kind: ObjectType,
            bits: u64,
        ) -> Result<u32, (u64, u64)> {
            let to = self.slot()?;
            // The kernel zeroes a step a call and says to call again
            // while there is more: each such answer zeroed a whole
            // step, so this ends.
            loop {
                match self.did(
                    step,
                    from,
                    Method::UntypedRetype,
                    &[u64::from(kind.raw()), bits, SlotAddr::root(to).raw()],
                ) {
                    Err((_, status)) if status == u64::from(Error::Preempted.raw()) => {}
                    other => break other?,
                }
            }
            Ok(to)
        }

        /// One transfer of eight bytes by the device, and whether it
        /// said it was done.
        fn transfer(&self, registers: u64, from: u64, to: u64, to_memory: bool) -> bool {
            self.transfer_with(registers, from, to, u64::from(to_memory) << 1)
        }

        fn transfer_with(&self, registers: u64, from: u64, to: u64, how: u64) -> bool {
            self.start(registers, from, to, how);
            self.done(registers)
        }

        /// A transfer of eight bytes begun, and no more.
        fn start(&self, registers: u64, from: u64, to: u64, how: u64) {
            write(registers.wrapping_add(EDU_FROM), from);
            write(registers.wrapping_add(EDU_TO), to);
            write(registers.wrapping_add(EDU_COUNT), 8);
            write(registers.wrapping_add(EDU_COMMAND), 1 | how);
        }

        /// Whether the device said its transfer was done.
        fn done(&self, registers: u64) -> bool {
            (0..EDU_LOOKS).any(|_| read(registers.wrapping_add(EDU_COMMAND)) & 1 == 0)
        }

        /// The device's message interrupt set to `data` at the low
        /// half `low_half` of the address, and switched on: where
        /// its control is, and what that was.
        ///
        /// The device must be allowed to start transfers: a message
        /// interrupt is a write of the device's.
        fn message_on(
            &self,
            config_at: u64,
            (low_half, data): (u16, u16),
        ) -> Result<(u64, [u8; 2]), (u64, u64)> {
            // The list of what the device can do, for the entry
            // that is the message interrupt (5).
            if read32(config_at.wrapping_add(4)) >> 16 & 0x10 == 0 {
                return Err((40, 0));
            }
            let mut at = u64::from(read32(config_at.wrapping_add(0x34)) & 0xfc);
            let mut found = None;
            for _ in 0..48 {
                if at < 0x40 {
                    break;
                }
                let head = read32(config_at.wrapping_add(at));
                if head & 0xff == 5 {
                    found = Some((config_at.wrapping_add(at), head >> 16));
                    break;
                }
                at = u64::from(head >> 8 & 0xfc);
            }
            let Some((entry, control)) = found else {
                return Err((41, 0));
            };
            let [low, high] = u16::try_from(control & 0xffff).unwrap_or(0).to_le_bytes();
            let wide = low & 0x80 != 0;
            // To the first processor, at the fixed address of
            // message interrupts; what it carries, on an edge.
            write16(entry.wrapping_add(4), low_half);
            write16(entry.wrapping_add(6), 0xfee0);
            if wide {
                write16(entry.wrapping_add(8), 0);
                write16(entry.wrapping_add(10), 0);
            }
            write16(entry.wrapping_add(if wide { 12 } else { 8 }), data);
            write16(entry.wrapping_add(2), u16::from_le_bytes([low | 1, high]));
            if read32(entry) >> 16 & 1 == 0 {
                return Err((42, u64::from(read32(entry))));
            }
            Ok((entry, [low & !1, high]))
        }

        /// Have the device interrupt: its message interrupt is set
        /// and switched on, and it copies eight bytes out of memory
        /// with an interrupt at the end. Back when the interrupt has
        /// had its time to arrive, with the message interrupt off
        /// again.
        fn interrupt(
            &self,
            config_at: u64,
            registers: u64,
            message: (u16, u16),
        ) -> Result<(), (u64, u64)> {
            let (entry, off) = self.message_on(config_at, message)?;
            let done = self.transfer_with(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS);
            for _ in 0..INTERRUPT_LOOKS {
                let _ = read(registers.wrapping_add(EDU_COMMAND));
            }
            write16(entry.wrapping_add(2), u16::from_le_bytes(off));
            if done {
                Ok(())
            } else {
                Err((43, 0))
            }
        }

        /// A handler for what the IOMMU refuses the group of this
        /// Device (kernel spec §7.5), and the notification it has.
        /// Nothing where the kernel has no control of interrupts.
        fn hears(&mut self, device: u32) -> Result<Option<(u32, u32)>, (u64, u64)> {
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let Some(irq) = self.irq else {
                return Ok(None);
            };
            let bell = self.make(81, self.block, ObjectType::Notification, 0)?;
            let handler = self.slot()?;
            let issue = [at(self.block), at(device), 64, 1, 0, at(handler)];
            self.did(82, irq, Method::IrqControlIssueHandler, &issue)?;
            self.did(83, handler, Method::IrqHandlerSetNotification, &[at(bell)])?;
            Ok(Some((bell, handler)))
        }

        /// The unit has refused the group a write to the page: the
        /// program waits for the notification, answers, and asks
        /// what it was.
        fn told(
            &self,
            device: u32,
            (bell, handler): (u32, u32),
            number: u16,
        ) -> Result<(), (u64, u64)> {
            match self.kernel.wait(bell) {
                (0, 1) => {}
                (status, bits) => return Err((84, status << 8 | bits)),
            }
            self.did(85, handler, Method::IrqHandlerAck, &[])?;
            let what = self.kernel.asked(device, Method::DeviceRefused, &[]);
            let Some(what) = what.1.filter(|_| what.0 == 0) else {
                return Err((37, what.0));
            };
            // An emulated unit may say one transfer more than once.
            let write = columen_abi::refused::WRITE | u64::from(number) << 32;
            if !(1..=4).contains(&(what & 0xffff_ffff)) || what & !0xffff_ffff != write {
                return Err((37, what));
            }
            // QEMU's unit writes no address at all (hardware layer
            // design, quirk Q-40): nought is taken too, and nothing
            // else that is not the page.
            match self.kernel.asked(device, Method::DeviceRefusedAddress, &[]) {
                (0, Some(address)) if address == 0 || address & !0xfff == REACHED_AT => Ok(()),
                (status, address) => Err((38, address.unwrap_or(status))),
            }
        }

        /// Nothing left that was noted for these, once whatever they
        /// caused has stopped: each asks until its answer is nought
        /// (the unit may interrupt again), and then answers for its
        /// notification.
        fn quiet(&self, who: &[(u32, u32, u32)]) -> Result<(), (u64, u64)> {
            use columen_abi::refused::{LOST, SILENT};
            for (device, ..) in who {
                let mut looks = 0u32;
                loop {
                    match self.asks(*device)? {
                        0 => break,
                        word if word & !(LOST | SILENT) == 0 && looks < STORM_LOOKS => looks += 1,
                        word => return Err((100, word)),
                    }
                }
            }
            for (_, bell, handler) in who {
                let _ = self.kernel.wait_until(*bell, 0);
                self.did(101, *handler, Method::IrqHandlerAck, &[])?;
            }
            Ok(())
        }

        /// What the unit refused the group since the last question.
        fn asks(&self, device: u32) -> Result<u64, (u64, u64)> {
            let (status, word) = self.kernel.asked(device, Method::DeviceRefused, &[]);
            word.ok_or((99, status))
        }

        /// Interrupts as fast as the device can send them, all of which
        /// the IOMMU refuses. Its log says each, and that is told to
        /// nobody; but the unit interrupts for it, and the kernel lets
        /// only so many of those come in a time (kernel spec §7.5):
        /// then whoever hears a group is told that something may be
        /// missing. The question says that the unit cannot interrupt
        /// until some time has passed, and then there is nothing left.
        ///
        /// That holds for every group behind the unit (review finding
        /// C-RF-5). The holder of the `other`, whose device behaves,
        /// is told once as well, and while the storm lasts it finds by
        /// asking what its own device was refused. When the storm is
        /// over it is signalled again.
        fn stormed(
            &self,
            device: u32,
            (bell, handler): (u32, u32),
            (config_at, registers): (u64, u64),
            other: Option<&Other>,
        ) -> Result<(), (u64, u64)> {
            use columen_abi::refused::{LOST, SILENT, WRITE};
            let storm = registers.wrapping_add(EDU_STORM);
            // No storm on a device that cannot make one.
            if read32(storm) == u32::MAX {
                return Ok(());
            }
            // The storms before this one had the unit refuse
            // interrupts too: what is heard below is of this one.
            let own = (device, bell, handler);
            let all = [own, other.map_or(own, |o| (o.device, o.bell, o.handler))];
            let who = all.get(..if other.is_some() { 2 } else { 1 });
            let who = who.unwrap_or(&all);
            self.quiet(who)?;
            let (entry, off) = self.message_on(config_at, (0, STORM_VECTOR))?;
            write32(storm, u32::MAX);
            for (device, bell, _) in who {
                match self.kernel.wait(*bell) {
                    (0, 1) => {}
                    (status, bits) => return Err((98, status << 8 | bits)),
                }
                match self.asks(*device)? {
                    word if word & !SILENT == LOST => {}
                    word => return Err((102, word)),
                }
            }
            if let Some(other) = other {
                self.refused_write(other)?;
                let mut looks = 0u32;
                let word = loop {
                    let word = self.asks(other.device)?;
                    if word & 0xffff_ffff != 0 {
                        break word;
                    }
                    // A log the storm has filled takes no more, and
                    // what it lost is told as lost: then it is this
                    // device's to be refused again.
                    if word & LOST != 0 {
                        self.refused_write(other)?;
                    }
                    looks += 1;
                    if looks == STORM_LOOKS {
                        return Err((104, word));
                    }
                };
                let from = WRITE | u64::from(other.number) << 32;
                if word & 0xffff_ffff > 4 || word & !(0xffff_ffff | LOST | SILENT) != from {
                    return Err((105, word));
                }
                let asked = Method::DeviceRefusedAddress;
                match self.kernel.asked(other.device, asked, &[]) {
                    (0, Some(address)) if address & !0xfff == REACHED_AT => {}
                    (status, address) => return Err((106, address.unwrap_or(status))),
                }
                // Neither is told of a refused interrupt as of a
                // refused access.
                let word = self.asks(device)?;
                if word & !(LOST | SILENT) != 0 {
                    return Err((107, word));
                }
            }
            // All of that was while the device still sent.
            if read32(storm) == 0 {
                return Err((108, 0));
            }
            write32(storm, 0);
            write16(entry.wrapping_add(2), u16::from_le_bytes(off));
            self.quiet(who)?;
            Line::new()
                .text("device-refused storm-ended ok")
                .say(self.kernel);
            if let Some(other) = other {
                // The unit may interrupt again: the next one is told.
                self.refused_write(other)?;
                self.told(other.device, (other.bell, other.handler), other.number)?;
                Line::new()
                    .text("device-refused heard-in-anothers-storm ok")
                    .say(self.kernel);
            }
            Ok(())
        }

        /// The other device writes to a page no domain gives it.
        fn refused_write(&self, other: &Other) -> Result<(), (u64, u64)> {
            if self.transfer(other.registers, EDU_BUFFER, REACHED_AT, true) {
                Ok(())
            } else {
                Err((103, 0))
            }
        }

        /// The other device's group issued, behind no domain, and
        /// whoever hears of what it is refused.
        fn other(
            &mut self,
            info: &Info<'_>,
            (function, group): (Function, u16),
            config_at: u64,
            registers: u64,
        ) -> Result<Option<Other>, (u64, u64)> {
            self.open(info, function, config_at, registers)?;
            let device = self.slot()?;
            self.did(
                109,
                self.control,
                Method::IommuControlIssueDevice,
                &[u64::from(group), SlotAddr::root(device).raw()],
            )?;
            Ok(self.hears(device)?.map(|(bell, handler)| Other {
                device,
                bell,
                handler,
                number: function.number,
                registers,
            }))
        }

        /// The registers of a function mapped at `registers`, and the
        /// function let to answer there and to start transfers. Its
        /// configuration space is mapped at `config_at`. The command
        /// register's low half before the transfers.
        fn open(
            &mut self,
            info: &Info<'_>,
            function: Function,
            config_at: u64,
            registers: u64,
        ) -> Result<[u8; 4], (u64, u64)> {
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let write_access = u64::from(Access::Write.raw());
            let [bus, low] = function.number.to_be_bytes();
            let first = Identity::Pci {
                segment: function.segment,
                bus,
                device: low >> 3,
                function: low & 7,
                bar: 0,
            };
            let Some(range) = info.entries::<Device>().find(|d| d.of == first) else {
                return Err((5, 0));
            };
            let page = self.make(6, range.slot, ObjectType::Frame, 12)?;
            self.did(
                7,
                page,
                Method::FrameMap,
                &[at(self.space), registers | write_access, NO_SLOT],
            )?;
            // The device answers at its registers: firmware need not
            // have left that on for a device it drives nothing of.
            let command = config_at.wrapping_add(4);
            let was = read32(command).to_le_bytes();
            write16(command, u16::from_le_bytes([was[0] | 0b010, was[1]]));
            // The registers are the device's: it says what it is.
            let says = read32(registers);
            if says >> 24 != 1 || says & 0xff != 0xed {
                return Err((34, u64::from(says)));
            }
            // And it may start transfers: the loader took that from
            // it.
            let was = read32(command).to_le_bytes();
            write16(command, u16::from_le_bytes([was[0] | 0b110, was[1]]));
            Ok(was)
        }

        /// The group stands behind nothing and its device goes on
        /// writing (`sends`: one write, that does not arrive).
        /// Nobody answers for the first of them: the unit is told to
        /// say no more, and says no more, until the handler is
        /// answered for. Then the Device is given back while a write
        /// is on record and is issued again, with the device as it
        /// was: the next holder hears of its own time only.
        fn refusals(
            &mut self,
            group: u16,
            device: u32,
            (bell, handler): (u32, u32),
            number: u16,
            sends: impl Fn(&Self) -> Result<(), (u64, u64)>,
        ) -> Result<(), (u64, u64)> {
            let count = |d: &Self| {
                let word = d.kernel.asked(device, Method::DeviceRefused, &[]).1;
                word.map(|w| w & 0xffff_ffff)
            };
            for _ in 0..UNANSWERED {
                sends(self)?;
            }
            // (An emulated unit may still be saying the last.)
            for _ in 0..INTERRUPT_LOOKS {
                let _ = count(self);
            }
            sends(self)?;
            if let Some(more @ 1..) = count(self) {
                return Err((88, more));
            }
            self.did(89, handler, Method::IrqHandlerAck, &[])?;
            // The bit of the first, which is taken before the next.
            match self.kernel.wait(bell) {
                (0, 1) => {}
                (status, bits) => return Err((90, status << 8 | bits)),
            }
            sends(self)?;
            self.told(device, (bell, handler), number)?;

            sends(self)?;
            self.did(91, self.root, Method::CNodeDelete, &[u64::from(handler)])?;
            self.did(92, self.root, Method::CNodeDelete, &[u64::from(device)])?;
            sends(self)?;
            self.did(
                93,
                self.control,
                Method::IommuControlIssueDevice,
                &[u64::from(group), SlotAddr::root(device).raw()],
            )?;
            let Some((bell, handler)) = self.hears(device)? else {
                return Err((94, 0));
            };
            if let Some(more @ 1..) = count(self) {
                return Err((95, more));
            }
            sends(self)?;
            self.told(device, (bell, handler), number)?;
            self.did(96, self.root, Method::CNodeDelete, &[u64::from(handler)])?;
            self.did(97, self.root, Method::CNodeDelete, &[u64::from(bell)])
        }

        /// A device's interrupt reaches the driver that holds its
        /// handler (hardware layer design H5-16). The program takes
        /// a handler for the first entry of the group's interrupt
        /// table, on the core it runs on, and gives it a
        /// notification; the device is told to send that entry, and
        /// the notification has its bit: once when the interrupt
        /// came while the program ran, once when it came while the
        /// program waited for it with its core halted. With a
        /// second processor, a second entry goes to that one, which
        /// runs nothing.
        ///
        /// `Ok(false)` where the kernel delivers no device's
        /// interrupt.
        fn handled(
            &mut self,
            config_at: u64,
            registers: u64,
            device: u32,
        ) -> Result<bool, (u64, u64)> {
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let Some(irq) = self.irq else {
                return Ok(false);
            };
            let bell = self.make(52, self.block, ObjectType::Notification, 0)?;
            let handler = self.slot()?;
            let issue = [at(self.block), at(device), 0, 1, 0, at(handler)];
            match self
                .kernel
                .call(irq, Method::IrqControlIssueHandler, &issue)
            {
                0 => {}
                status if status == u64::from(Error::NoVector.raw()) => {
                    self.did(53, self.root, Method::CNodeDelete, &[u64::from(bell)])?;
                    return Ok(false);
                }
                status => return Err((53, status)),
            }
            self.did(54, handler, Method::IrqHandlerSetNotification, &[at(bell)])?;
            let (entry, off) = self.message_on(config_at, (0, 0))?;
            let waited = |d: &Driver, step: u64| match d.kernel.wait(bell) {
                (0, 1) => d.did(step + 1, handler, Method::IrqHandlerAck, &[]),
                (status, bits) => Err((step, status << 8 | bits)),
            };
            // While the program runs: the transfer is done and the
            // interrupt has had its time before the program asks.
            if !self.transfer_with(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS) {
                return Err((55, 0));
            }
            for _ in 0..INTERRUPT_LOOKS {
                let _ = read(registers.wrapping_add(EDU_COMMAND));
            }
            waited(self, 56)?;
            // While the program waits: the device takes its tenth of
            // a second, the core has nothing else to run and halts.
            self.start(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS);
            waited(self, 58)?;
            if !self.done(registers) {
                return Err((60, 0));
            }
            write16(entry.wrapping_add(2), u16::from_le_bytes(off));
            // To a core that runs nothing, for a thread of another.
            if self.cores > 1 {
                let second = self.slot()?;
                let issue = [at(self.block), at(device), 1, 1, 1, at(second)];
                self.did(61, irq, Method::IrqControlIssueHandler, &issue)?;
                self.did(62, second, Method::IrqHandlerSetNotification, &[at(bell)])?;
                let (entry, off) = self.message_on(config_at, (0, 1))?;
                self.start(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS);
                match self.kernel.wait(bell) {
                    (0, 1) => {}
                    (status, bits) => return Err((63, status << 8 | bits)),
                }
                self.did(64, second, Method::IrqHandlerAck, &[])?;
                if !self.done(registers) {
                    return Err((65, 0));
                }
                write16(entry.wrapping_add(2), u16::from_le_bytes(off));
                self.did(66, self.root, Method::CNodeDelete, &[u64::from(second)])?;
            }
            self.did(67, self.root, Method::CNodeDelete, &[u64::from(handler)])?;
            self.storm(config_at, registers, (irq, device, bell))?;
            self.did(68, self.root, Method::CNodeDelete, &[u64::from(bell)])?;
            Ok(true)
        }

        /// A device that interrupts without end costs the kernel a
        /// few arrivals and no more (H5-16, review finding C-H5-31).
        /// A handler has two entries, on a core that runs nothing
        /// where there is one. The device sends the first as often
        /// and as fast as it can, and nobody answers: the kernel
        /// switches the entries off, the storm runs out at the
        /// IOMMU, and the bit is there. Then the device sends the
        /// second without end while the program answers again and
        /// again, each answer letting a few more in, and the kernel
        /// of a test image says how long its lock was held for one
        /// and how long this program's calls waited for the lock:
        /// first of as many calls with the device quiet.
        ///
        /// How many of the device's interrupts the IOMMU let through
        /// is not seen from in here: the smoke test counts them in
        /// the emulator's trace.
        fn storm(
            &mut self,
            config_at: u64,
            registers: u64,
            (irq, device, bell): (u32, u32, u32),
        ) -> Result<(), (u64, u64)> {
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let storm = registers.wrapping_add(EDU_STORM);
            // A device with no such register (QEMU's `edu`) reads as
            // all ones there: no storm can be made.
            if read32(storm) == u32::MAX {
                Line::new()
                    .text("device-interrupt no-storm-to-make")
                    .say(self.kernel);
                return Ok(());
            }
            let handler = self.slot()?;
            let core = u64::from(self.cores > 1);
            let issue = [at(self.block), at(device), 2, 2, core, at(handler)];
            self.did(69, irq, Method::IrqControlIssueHandler, &issue)?;
            self.did(70, handler, Method::IrqHandlerSetNotification, &[at(bell)])?;
            let (entry, off) = self.message_on(config_at, (0, 2))?;
            // The IOMMUs' logs are emptied first, so that what the
            // kernel measures of the storm has nothing of the tests
            // before it in it.
            let _ = self.kernel.events();
            write32(storm, STORM);
            if !(0..EDU_LOOKS).any(|_| read32(storm) == 0) {
                return Err((71, u64::from(read32(storm))));
            }
            match self.kernel.wait(bell) {
                (0, 1) => {}
                (status, bits) => return Err((72, status << 8 | bits)),
            }
            write16(entry.wrapping_add(2), u16::from_le_bytes(off));
            self.did(73, handler, Method::IrqHandlerAck, &[])?;

            let (entry, off) = self.message_on(config_at, (0, 3))?;
            let measure = |d: &Driver| {
                let _ = d.kernel.trap(columen_abi::test_image::MEASURE, 0, 0);
            };
            let asks = |d: &Driver, step: u64| {
                (0..ASKS).try_for_each(|_| d.did(step, handler, Method::IrqHandlerAck, &[]))
            };
            measure(self);
            // What the handler's interrupts have cost so far is the
            // answer of `Ack`.
            let before = self.kernel.asked(handler, Method::IrqHandlerAck, &[]);
            asks(self, 74)?;
            Line::new()
                .text("device-interrupt measured-quiet")
                .say(self.kernel);
            measure(self);
            write32(storm, u32::MAX);
            // The device starts when it starts, which can be after
            // as many calls as are measured: those are made once its
            // first interrupt has been counted.
            let cost = |d: &Driver| d.kernel.asked(handler, Method::IrqHandlerAck, &[]);
            if !(0..STORM_LOOKS).any(|_| cost(self).1 > before.1) {
                return Err((80, before.1.unwrap_or(0)));
            }
            asks(self, 75)?;
            write32(storm, 0);
            Line::new()
                .text("device-interrupt measured-storm")
                .say(self.kernel);
            measure(self);
            // One more that the program waits for, so that the bit
            // is there whatever the storm left. Its answer is more
            // than before the storm: the storm cost the kernel time.
            match (
                before,
                self.kernel.asked(handler, Method::IrqHandlerAck, &[]),
            ) {
                ((0, Some(before)), (0, Some(after))) if after > before => {}
                (before, after) => {
                    return Err((76, before.1.unwrap_or(0) << 32 | after.1.unwrap_or(0)))
                }
            }
            Line::new()
                .text("device-interrupt cost-answered")
                .say(self.kernel);
            if !self.transfer_with(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS) {
                return Err((77, 0));
            }
            match self.kernel.wait(bell) {
                (0, 1) => {}
                (status, bits) => return Err((78, status << 8 | bits)),
            }
            write16(entry.wrapping_add(2), u16::from_le_bytes(off));
            self.did(79, self.root, Method::CNodeDelete, &[u64::from(handler)])?;
            Ok(())
        }

        /// A device does what its driver's domain lets it and
        /// nothing else (hardware layer design H5-11). The program
        /// finds the device in configuration space, lets it start
        /// transfers, puts its group behind a domain with one page
        /// of the program's in it, and has the device copy from the
        /// page and back to it: that works. The page is taken out of
        /// the domain, and when that call is back a copy to it
        /// writes nothing; put in again, a copy arrives; the group
        /// taken away from the domain, none does.
        ///
        /// Then the device is told to interrupt, and no interrupt
        /// arrives: the entry of its group lets none through (H5-9).
        /// That the device did interrupt is not seen from in here:
        /// the smoke test reads it in the emulator's own trace.
        ///
        /// `Ok(false)` if there is no such device to drive.
        fn run(&mut self, info: &Info<'_>) -> Result<bool, (u64, u64)> {
            let at = |slot: u32| SlotAddr::root(slot).raw();
            let write_access = u64::from(Access::Write.raw());
            let (config_at, registers, buffer) = (
                self.pages,
                self.pages.wrapping_add(0x1000),
                self.pages.wrapping_add(0x2000),
            );
            let other_at = self.pages.wrapping_add(0x3000);
            // The functions come in the order of their numbers, and
            // so do the pieces of configuration space: pages are
            // taken from a piece's front until the function's own.
            let mut piece: Option<(Config, u64)> = None;
            let mut found = [None; 2];
            let mut place = config_at;
            for function in info.entries::<Function>() {
                let Some(group) = function.group else {
                    continue;
                };
                let holds = |c: &Config| {
                    let pages = 1u64 << (u32::from(c.bits).saturating_sub(12));
                    c.segment == function.segment
                        && c.first <= function.number
                        && u64::from(function.number) < u64::from(c.first) + pages
                };
                let (inside, mut taken) = match piece {
                    Some((c, taken)) if holds(&c) => (c, taken),
                    _ => match info.entries::<Config>().find(holds) {
                        Some(c) => (c, 0),
                        None => continue,
                    },
                };
                let target = u64::from(function.number.wrapping_sub(inside.first));
                while taken < target {
                    let aligned = if taken == 0 {
                        9
                    } else {
                        taken.trailing_zeros()
                    };
                    let fits = 63u32.saturating_sub((target - taken).leading_zeros());
                    let bits = aligned.min(fits).min(9);
                    self.make(1, inside.slot, ObjectType::Frame, u64::from(bits) + 12)?;
                    taken += 1 << bits;
                }
                let page = self.make(2, inside.slot, ObjectType::Frame, 12)?;
                piece = Some((inside, taken + 1));
                self.did(
                    3,
                    page,
                    Method::FrameMap,
                    &[at(self.space), place | write_access, NO_SLOT],
                )?;
                if read32(place) == EDU {
                    let [first, second] = &mut found;
                    if first.is_none() {
                        *first = Some((function, group));
                        place = other_at;
                        continue;
                    }
                    *second = Some((function, group));
                    break;
                }
                self.did(4, page, Method::FrameUnmap, &[])?;
            }
            let [Some((function, group)), other] = found else {
                return Ok(false);
            };
            // How its messages go is said once for its group.
            let mut said = info
                .entries::<boot::Group>()
                .filter(|g| g.number == group);
            let as_here = boot::Group {
                number: group,
                entries: 64,
                lines: 0,
                first: 0,
                address: MESSAGES_AT,
            };
            if (said.next(), said.next()) != (Some(as_here), None) {
                return Err((111, u64::from(group)));
            }
            let was = self.open(info, function, config_at, registers)?;
            let command = config_at.wrapping_add(4);

            let device = self.slot()?;
            let domain = self.slot()?;
            self.did(
                8,
                self.control,
                Method::IommuControlIssueDevice,
                &[u64::from(group), at(device)],
            )?;
            self.did(
                9,
                self.control,
                Method::IommuControlMakeDomain,
                &[at(self.block), at(domain)],
            )?;
            for level in 1..=4u64 {
                let table = self.make(10, self.block, ObjectType::PageTable, 0)?;
                // A table is named by the first address it is for.
                let span = 1u64 << (57 - 9 * level);
                let place = REACHED_AT & !(span - 1);
                self.did(
                    10 + level,
                    domain,
                    Method::DmaDomainMapTable,
                    &[at(table), place, level],
                )?;
            }
            // One page, mapped for the program and, through a copy
            // of its capability, for the device.
            let own = self.make(15, self.block, ObjectType::Frame, 12)?;
            self.did(
                16,
                own,
                Method::FrameMap,
                &[at(self.space), buffer | write_access, NO_SLOT],
            )?;
            let theirs = self.slot()?;
            self.did(
                17,
                self.root,
                Method::CNodeCopy,
                &[at(own), u64::from(theirs), 3],
            )?;
            let reach = [at(domain), REACHED_AT | write_access, NO_SLOT];
            self.did(18, theirs, Method::FrameMap, &reach)?;
            self.did(19, domain, Method::DmaDomainAttach, &[at(device)])?;

            // Who hears of what the unit refuses the group.
            let hears = self.hears(device)?;

            // From the page to the device, and back.
            const SENT: u64 = 0x0dd5_eed5_c01d_cafe;
            write(buffer, SENT);
            if !self.transfer(registers, REACHED_AT, EDU_BUFFER, false) {
                return Err((20, 0));
            }
            write(buffer, 0);
            let back = |d: &Driver, step: u64, before: u64| {
                write(buffer, before);
                if d.transfer(registers, EDU_BUFFER, REACHED_AT, true) {
                    Ok(read(buffer))
                } else {
                    Err((step, 0))
                }
            };
            let arrived = back(self, 21, 0)?;
            if arrived != SENT {
                return Err((22, arrived));
            }
            // Nothing was refused so far, so the unit's log has
            // nothing; whatever it has is read away here.
            let mut before = 0u64;
            for _ in 0..16 {
                match self.kernel.events() {
                    (0, _) => break,
                    (logged, _) => before = before.wrapping_add(logged),
                }
            }
            if before != 0 {
                return Err((35, before));
            }
            if let (_, Some(refused @ 1..)) = self.kernel.asked(device, Method::DeviceRefused, &[])
            {
                return Err((36, refused));
            }
            // Out of the domain: when the call is back, nothing the
            // device sends arrives.
            self.did(23, theirs, Method::FrameUnmap, &[])?;
            let kept = back(self, 24, 0x1111)?;
            if kept != 0x1111 {
                return Err((25, kept));
            }
            // And whoever hears for the group is told (kernel spec
            // §7.5): a write, of this device, at that address.
            if let Some(who) = hears {
                self.told(device, who, function.number)?;
            }
            // In again: it arrives, so the device still sends.
            self.did(26, theirs, Method::FrameMap, &reach)?;
            let arrived = back(self, 27, 0x2222)?;
            if arrived != SENT {
                return Err((28, arrived));
            }
            // The device interrupts, in every way a message can ask
            // for, and the program runs on: nothing of a device's
            // gets past its group's entry.
            for message in MESSAGES {
                self.interrupt(config_at, registers, message)?;
            }
            // A device needs no message interrupt to write where
            // those are written: it copies there. What it copies is
            // taken for two messages, and refused like the others.
            write(buffer, FORGED);
            if !self.transfer(registers, REACHED_AT, EDU_BUFFER, false)
                || !self.transfer(registers, EDU_BUFFER, MESSAGES_AT, true)
            {
                return Err((45, 0));
            }
            // Nor does a driver get memory where a device's writes
            // are messages: the page is refused where interrupts
            // are written and in the range that is the bus's own.
            let probe = self.slot()?;
            self.did(
                48,
                self.root,
                Method::CNodeCopy,
                &[at(own), u64::from(probe), 3],
            )?;
            for (step, place) in [(49, MESSAGES_AT), (50, 0xfd_f800_0000)] {
                let refused = self.kernel.call(
                    probe,
                    Method::FrameMap,
                    &[at(domain), place | write_access, NO_SLOT],
                );
                if refused != u64::from(Error::BadArgument.raw()) {
                    return Err((step, refused));
                }
            }
            self.did(51, self.root, Method::CNodeDelete, &[u64::from(probe)])?;
            // Last the pin: with its message interrupt off the
            // device interrupts by its pin, which the smoke loader
            // has unmasked at the machine's interrupt controller.
            // That controller's interrupts pass the IOMMU under its
            // own number, whose entry lets none through either.
            if !self.transfer_with(registers, REACHED_AT, EDU_BUFFER, EDU_INTERRUPTS) {
                return Err((47, 0));
            }
            for _ in 0..INTERRUPT_LOOKS {
                let _ = read(registers.wrapping_add(EDU_COMMAND));
            }
            // And as it was, for the copies that follow.
            write(buffer, SENT);
            if !self.transfer(registers, REACHED_AT, EDU_BUFFER, false) {
                return Err((46, 0));
            }
            Line::new()
                .text("device-interrupt none-arrived ok")
                .say(self.kernel);
            // And the interrupts a handler was taken for do arrive.
            match self.handled(config_at, registers, device) {
                Ok(true) => Line::new()
                    .text("device-interrupt handled ok")
                    .say(self.kernel),
                Ok(false) => Line::new()
                    .text("device-interrupt none-delivered")
                    .say(self.kernel),
                Err(failed) => return Err(failed),
            }
            if let Some(who) = hears {
                let other = match other {
                    Some(other) => {
                        self.other(info, other, other_at, self.pages.wrapping_add(0x4000))?
                    }
                    None => None,
                };
                self.stormed(device, who, (config_at, registers), other.as_ref())?;
                if let Some(other) = other {
                    for slot in [other.handler, other.bell, other.device] {
                        self.did(110, self.root, Method::CNodeDelete, &[u64::from(slot)])?;
                    }
                }
            }
            // The group away from the domain: nothing arrives.
            self.did(29, domain, Method::DmaDomainDetach, &[at(device)])?;
            let kept = back(self, 30, 0x3333)?;
            if kept != 0x3333 {
                return Err((31, kept));
            }
            if let Some(who) = hears {
                self.told(device, who, function.number)?;
                let sends = |d: &Driver| match back(d, 86, 0x4444)? {
                    0x4444 => Ok(()),
                    kept => Err((87, kept)),
                };
                self.refusals(group, device, who, function.number, sends)?;
                Line::new().text("device-refused told ok").say(self.kernel);
            }
            // As it was: the device may start nothing.
            write16(command, u16::from_le_bytes([was[0] & !0b100, was[1]]));
            self.did(32, self.root, Method::CNodeDelete, &[u64::from(domain)])?;
            self.did(33, self.root, Method::CNodeDelete, &[u64::from(device)])?;
            Ok(true)
        }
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

        // Every number an interrupt instruction can name: none
        // reaches what the kernel has at that number, its timer and
        // the interrupt its cores send each other included. Each is
        // refused as the one above (review finding C-F-3). The
        // breakpoint's own instruction is refused the same way.
        let stubs = begins_at(columen_test_ints);
        let mut refused = 0u64;
        let mut odd = Fault {
            code: 0,
            error: 0,
            address: 0,
        };
        for n in 0..256u64 {
            let fault = probe!(
                kernel,
                ["lea rsi, [rip + 2f]", "jmp {stub}"],
                stub = stubs.wrapping_add(n.wrapping_mul(4)),
            );
            if (fault.code, fault.error, fault.address) == (13, n * 8 + 2, 0) {
                refused = refused.wrapping_add(1);
            } else {
                odd = fault;
            }
        }
        result(
            kernel,
            "int-every-number",
            refused == 256,
            [refused, odd.code, odd.error],
        );
        let fault = probe!(kernel, ["int3"]);
        faulted(
            kernel,
            "breakpoint-instruction",
            fault,
            &[(13, 3 * 8 + 2, 0)],
        );

        // What else a program can have the processor raise. A
        // division by nought.
        let fault = probe!(kernel, ["xor edx, edx", "xor ecx, ecx", "div ecx"]);
        faulted(kernel, "divide-by-nought", fault, &[(0, 0, 0)]);
        // A stack that is at no address there is: the access is
        // refused as the stack's.
        let fault = probe!(
            kernel,
            ["mov rsi, rsp", "mov rsp, {bad}", "mov rcx, [rsp]"] then ["mov rsp, rsi"],
            bad = 1u64 << 47,
        );
        faulted(kernel, "stack-at-no-address", fault, &[(12, 0, 0)]);
        // A SIMD division by nought with that exception unmasked
        // (the control word 0x1d80), and the default put back:
        // ldmxcsr [rsp]; pxor xmm1, xmm1; cvtsi2ss xmm0, esi;
        // divss xmm0, xmm1. The image is built without those
        // registers, so the compiler has nothing in them.
        let fault = probe!(
            kernel,
            [
                "sub rsp, 8",
                "mov dword ptr [rsp], 0x1d80",
                ".byte 0x0f, 0xae, 0x14, 0x24",
                ".byte 0x66, 0x0f, 0xef, 0xc9",
                "mov esi, 1",
                ".byte 0xf3, 0x0f, 0x2a, 0xc6",
                ".byte 0xf3, 0x0f, 0x5e, 0xc1"
            ] then [
                "mov dword ptr [rsp], 0x1f80",
                ".byte 0x0f, 0xae, 0x14, 0x24",
                "add rsp, 8"
            ],
        );
        faulted(kernel, "simd-exception", fault, &[(19, 0, 0)]);
        // The same in the older floating point (control word
        // 0x037b), which says so at the next instruction that waits
        // for it: fninit; fldcw [rsp]; fld1; fldz; fdivp; fwait.
        let fault = probe!(
            kernel,
            [
                "sub rsp, 8",
                "mov dword ptr [rsp], 0x037b",
                ".byte 0xdb, 0xe3",
                ".byte 0xd9, 0x2c, 0x24",
                ".byte 0xd9, 0xe8",
                ".byte 0xd9, 0xee",
                ".byte 0xde, 0xf9",
                ".byte 0x9b"
            ] then [".byte 0xdb, 0xe3", "add rsp, 8"],
        );
        faulted(kernel, "x87-exception", fault, &[(16, 0, 0)]);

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

        let (status, flags) = flag_kept(kernel, NESTED_TASK);
        result(
            kernel,
            "call-with-nested-task-flag",
            ok(status) && flags & NESTED_TASK != 0,
            [status, flags, 0],
        );

        // The flag that would open program memory to a kernel that
        // ran with it (review finding C-R-2): a call and a fault
        // made with it set. The program keeps it over the call; the
        // kernel stops the machine if it finds itself with it, and
        // a test image says how many such entries there were.
        let (status, flags) = flag_kept(kernel, ALIGNMENT);
        let fault = probe!(
            kernel,
            ["pushfq", "bts qword ptr [rsp], 18", "popfq", "mov rcx, [{at}]"]
                then ["pushfq", "btr qword ptr [rsp], 18", "popfq"],
            at = KERNELS,
        );
        let refused = [(14, 5, KERNELS), (14, 4, KERNELS)];
        result(
            kernel,
            "entries-with-access-flag",
            ok(status)
                && flags & ALIGNMENT != 0
                && refused.contains(&(fault.code, fault.error, fault.address)),
            [status, flags, fault.code],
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

        // The largest frame a `Retype` makes, 2 MiB: the most memory
        // one call has the kernel zero with its lock held, for the
        // test image to measure (review finding C-T-11).
        // The kernel zeroes it a step a call and says to call again
        // while there is more (kernel spec §3.4a): 32 steps for the
        // frame itself, and up to as many for the gap before it.
        let steps = (1u64 << 21) / columen_abi::ZERO_STEP;
        let mut again = 0u64;
        let made = loop {
            let status = kernel.call(
                block,
                Method::UntypedRetype,
                &[u64::from(ObjectType::Frame.raw()), 21, to],
            );
            if status != u64::from(Error::Preempted.raw()) || again > 2 * steps {
                break status;
            }
            again += 1;
        };
        let gone = kernel.call(root, Method::CNodeDelete, &[u64::from(free)]);
        result(
            kernel,
            "retype-largest-frame",
            ok(made) && ok(gone) && (steps - 1..2 * steps).contains(&again),
            [made, gone, again],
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

        // A thread of this program on another core: its time is on
        // that core, and once it is started (the test image's own
        // trap, since no call writes a thread's registers yet) that
        // core finds it in its queue. It counts while it runs.
        // Suspended from here it stops counting, and its core
        // idles; started again it counts again.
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
                kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(sched), columen_abi::ENDLESS, 0, core],
                ),
                kernel.call(thread, Method::ThreadSetSpace, &[at(space)]),
                kernel.call(thread, Method::ThreadSetRoot, &[at(root)]),
                kernel.call(thread, Method::ThreadBindSchedContext, &[at(sched)]),
            ];
            let first_bad = made.iter().position(|status| !ok(*status));
            // What interrupts have cost a core is an answer of one
            // word to whoever holds the control of time; a core
            // there is none of is refused.
            let (status, cost) = kernel.asked(control, Method::SchedControlInterruptTime, &[core]);
            let none = kernel.asked(control, Method::SchedControlInterruptTime, &[64]);
            result(
                kernel,
                "interrupt-time-answered",
                status == 0 && cost.is_some() && none == (error(Error::BadArgument), None),
                [status, cost.unwrap_or(u64::MAX), none.0],
            );
            let count = AtomicU64::new(0);
            let counted = core::ptr::from_ref(&count).expose_provenance();
            let begins = begins_at(columen_test_count);
            let run = |kernel: Kernel| {
                kernel.trap_with(
                    START,
                    at(thread),
                    0,
                    [begins, u64::try_from(counted).unwrap_or(0), 0, 0, 0, 0],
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

        // Notifications (the traps `Signal` and `Wait`). Bits that
        // are there are taken without waiting, all at once.
        let (control, _) = slot(What::SchedControl).unwrap_or((0, 0));
        let (thread, sched, bell) = (free, free.wrapping_add(1), free.wrapping_add(2));
        let at = |slot: u32| SlotAddr::root(slot).raw();
        let signal = |kernel: Kernel| kernel.trap(Trap::Signal.raw(), at(bell), 0);
        let made = kernel.call(
            block,
            Method::UntypedRetype,
            &[u64::from(ObjectType::Notification.raw()), 0, at(bell)],
        );
        let rung = [signal(kernel), signal(kernel)];
        let (status, bits) = kernel.wait(bell);
        result(
            kernel,
            "signal-then-wait",
            ok(made) && rung == [0, 0] && (status, bits) == (0, 1),
            [made, status, bits],
        );
        // A second thread with time on a core of the program's
        // choosing, which begins in `code` with the page of traps,
        // the notification and a word to count in where its stack
        // register points, and words to push on below.
        let count = AtomicU64::new(0);
        let block_of = |turns: u64| -> [AtomicU64; 16] {
            let words: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
            let counted = core::ptr::from_ref(&count).expose_provenance();
            for (n, word) in [
                kernel.page,
                at(bell),
                u64::try_from(counted).unwrap_or(0),
                turns,
            ]
            .into_iter()
            .enumerate()
            {
                if let Some(place) = words.get(8 + n) {
                    place.store(word, Ordering::Relaxed);
                }
            }
            words
        };
        // The time such a thread has: without an end, until a test
        // says a budget and a period.
        let time = core::cell::Cell::new((columen_abi::ENDLESS, 0u64));
        // And the two slots it and its time are made in.
        let places = core::cell::Cell::new((thread, sched));
        let begin = |kernel: Kernel, core: u64, code: u64, words: &[AtomicU64; 16]| {
            let (thread, sched) = places.get();
            let (budget, period) = time.get();
            let stack = words
                .get(8)
                .map_or(0, |word| core::ptr::from_ref(word).expose_provenance());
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
                kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(sched), budget, period, core],
                ),
                kernel.call(thread, Method::ThreadSetSpace, &[at(space)]),
                kernel.call(thread, Method::ThreadSetRoot, &[at(root)]),
                kernel.call(thread, Method::ThreadBindSchedContext, &[at(sched)]),
            ];
            kernel.trap_with(
                START,
                at(thread),
                0,
                [code, u64::try_from(stack).unwrap_or(0), 0, 0, 0, 0],
            );
            made.iter().all(|status| ok(*status))
        };
        let end = |kernel: Kernel| {
            let (thread, sched) = places.get();
            [
                kernel.method(thread, Method::ThreadSuspend),
                kernel.call(root, Method::CNodeDelete, &[u64::from(thread)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(sched)]),
            ] == [0, 0, 0]
        };
        let yields = |kernel: Kernel| kernel.trap(Trap::Yield.raw(), 0, 0);
        // Two threads on one core, with no clock to take the core
        // from either: the second runs only when this one yields,
        // waits at once, and this one goes on. Signalled, it is
        // ready and no more: it has counted nothing until this one
        // yields again, and then it has counted the one bit.
        let here = (0u64..)
            .zip(info.entries::<Processor>())
            .find(|(_, p)| p.boot)
            .map_or(0, |(number, _)| number);
        let words = block_of(0);
        let begun = begin(kernel, here, begins_at(columen_test_waits), &words);
        let before = count.load(Ordering::Relaxed);
        let first = yields(kernel);
        let waiting = count.load(Ordering::Relaxed);
        let rung = signal(kernel);
        let ready = count.load(Ordering::Relaxed);
        let second = yields(kernel);
        let woken = count.load(Ordering::Relaxed);
        let ended = end(kernel);
        result(
            kernel,
            "same-core-yield-wait",
            begun
                && ended
                && [first, rung, second] == [0, 0, 0]
                && [before, waiting, ready, woken] == [0, 0, 0, 1],
            [first << 8 | rung << 4 | second, ready, woken],
        );
        // The same with the second thread at a level above this one's
        // (kernel spec §8.3): it takes the core in the call that
        // raises it, and at every signal, with no yield. Its own
        // level set back to this one's, it is ready and no more.
        count.store(0, Ordering::Relaxed);
        let words = block_of(0);
        let begun = begin(kernel, here, begins_at(columen_test_waits), &words);
        let level = |kernel: Kernel, level: u64| {
            let words = [at(sched), level, level];
            kernel.call(control, Method::SchedControlSetPriority, &words)
        };
        let raised = level(kernel, 1);
        let rung = signal(kernel);
        let at_once = count.load(Ordering::Relaxed);
        let lowered = level(kernel, 0);
        let again = signal(kernel);
        let ready = count.load(Ordering::Relaxed);
        let yielded = yields(kernel);
        let woken = count.load(Ordering::Relaxed);
        let ended = end(kernel);
        result(
            kernel,
            "higher-thread-takes-the-core",
            begun
                && ended
                && [raised, rung, lowered, again, yielded] == [0; 5]
                && [at_once, ready, woken] == [1, 1, 2],
            [at_once, ready, woken],
        );
        // Every floating-point and vector register and both control
        // words (the note on vector registers, §3): this thread has
        // its own in them over a trap, and then over ten times that
        // the timer gives the core to a thread of a higher level
        // that writes them all; that one finds its own again too.
        let on = u64::from(extended_on());
        let (mut mine, mut others) = (Saved::new(), Saved::new());
        mine.fill(0x9e37_79b9_7f4a_7c15, on);
        others.fill(0xc2b2_ae3d_27d4_eb4f, on);
        let (mut over_trap, mut over_switch, mut theirs, mut usual) =
            (Saved::new(), Saved::new(), Saved::new(), Saved::new());
        let address = |s: &mut Saved| core::ptr::from_mut(s).expose_provenance() as u64;
        count.store(0, Ordering::Relaxed);
        let words = block_of(info.header().time_hz / 1000);
        for (n, saved) in [(12, &mut others), (13, &mut theirs)] {
            if let Some(word) = words.get(n) {
                word.store(address(saved), Ordering::Relaxed);
            }
        }
        let begun = begin(kernel, here, begins_at(columen_test_fills), &words);
        let raised = level(kernel, 1);
        let table = [
            address(&mut mine),
            address(&mut over_trap),
            address(&mut over_switch),
            address(&mut usual),
            kernel.page,
            core::ptr::from_ref(&count).expose_provenance() as u64,
            count.load(Ordering::Relaxed) + 10,
            1 << 30,
        ];
        // SAFETY: the function reads the table and the two forms to
        // load, and writes the two it is given to write, which are
        // of the size and at the boundary the instructions ask for
        // (checked against what the processor says below, and the
        // kernel turned on nothing larger); it keeps the registers a
        // function keeps, and this program is built without the
        // others.
        unsafe { columen_test_keeps(table.as_ptr()) };
        let turns = count.load(Ordering::Relaxed);
        let ended = end(kernel);
        let lost = [
            mine.differs(&over_trap, on),
            mine.differs(&over_switch, on),
            others.differs(&theirs, on),
        ];
        result(
            kernel,
            "all-registers-kept",
            begun && ended && raised == 0 && turns >= 10 && lost == [0; 3]
                // The two patterns are told apart in every part.
                && mine.differs(&others, on) > 48,
            [turns, lost[0] << 32 | lost[1], lost[2]],
        );
        if let Some(core) = other {
            // This thread runs on, with no call and no clock, and one
            // of a higher level waits on its core. A thread on
            // another core signals: this core is interrupted, and
            // the higher one counts the bit.
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            let begun = begin(kernel, here, begins_at(columen_test_waits), &words);
            let raised = level(kernel, 1);
            let before = count.load(Ordering::Relaxed);
            let rings = block_of(BEFORE_SIGNAL);
            let said = AtomicU64::new(0);
            let told = core::ptr::from_ref(&said).expose_provenance();
            rings[10].store(u64::try_from(told).unwrap_or(0), Ordering::Relaxed);
            places.set((free.wrapping_add(3), free.wrapping_add(4)));
            let ringing = begin(kernel, core, begins_at(columen_test_signals), &rings);
            let (moved, last) = moves(&count, 0);
            let silent = end(kernel);
            places.set((thread, sched));
            let ended = end(kernel);
            result(
                kernel,
                "other-core-wakes-a-higher",
                [begun, ringing, moved, silent, ended] == [true; 5]
                    && [raised, before, last] == [0, 0, 1],
                [raised, before, last],
            );
            // A thread on another core that waits: each signal from
            // here wakes that core for it, and it counts the bit.
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            let begun = begin(kernel, core, begins_at(columen_test_waits), &words);
            let first = signal(kernel);
            let (one, _) = moves(&count, 0);
            let second = signal(kernel);
            let (two, last) = moves(&count, 1);
            let ended = end(kernel);
            result(
                kernel,
                "other-core-waits",
                begun && ended && one && two && last == 2 && [first, second] == [0, 0],
                [first, second, last],
            );
            // And the other way round: this thread waits, its core
            // has nothing to run and idles, and the thread on the
            // other core signals after a while, which wakes this
            // core for this thread.
            count.store(0, Ordering::Relaxed);
            let words = block_of(BEFORE_SIGNAL);
            let begun = begin(kernel, core, begins_at(columen_test_signals), &words);
            let (status, bits) = kernel.wait(bell);
            let said = count.load(Ordering::Relaxed);
            let ended = end(kernel);
            result(
                kernel,
                "wait-for-other-core",
                begun && ended && (status, bits) == (0, 1) && said <= 1,
                [status, bits, said],
            );
        } else {
            Line::new()
                .text("other-core-waits none-to-run-on")
                .say(kernel);
            Line::new()
                .text("other-core-wakes-a-higher none-to-run-on")
                .say(kernel);
        }
        // A wait with a deadline (kernel spec §8.1). Nobody signals:
        // this thread's core has nothing else to run and halts, its
        // timer ends the halt at the count, and the wait ends with
        // `TimedOut`, not before the count and not long after it. A
        // fiftieth of a second ahead; "long" is a second, which a
        // machine that translates every instruction keeps too.
        let hz = info.header().time_hz;
        let deadline = now().wrapping_add(hz / 50);
        let (status, bits) = kernel.wait_until(bell, deadline);
        let after = now();
        result(
            kernel,
            "wait-times-out",
            status == error(Error::TimedOut)
                && after >= deadline
                && after.wrapping_sub(deadline) < hz,
            [status, bits, after.wrapping_sub(deadline)],
        );
        // The rate page (kernel spec §8.1): the same rate as the boot
        // information's, as a multiplier, and the wait just made is
        // by it a fiftieth of a second and less than a second. The
        // page is to be read and never written: a write is a fault.
        let (rate_slot, page) = slot(What::Rate).unwrap_or((0, 0));
        let rate = Rate::read(|n| read(page.wrapping_add((n as u64).wrapping_mul(8))));
        let second = rate.map_or(0, |r| r.nanoseconds(hz));
        let began = deadline.wrapping_sub(hz / 50);
        let waited = rate.map_or(0, |r| {
            r.nanoseconds(after).wrapping_sub(r.nanoseconds(began))
        });
        result(
            kernel,
            "rate-page-read",
            rate.is_some_and(|r| r.hz == hz && r.offset == 0)
                && (SECOND - 1..=SECOND).contains(&second)
                && (SECOND / 50 - 1..SECOND).contains(&waited),
            [second, waited, rate.map_or(0, |r| r.multiplier)],
        );
        // What all processors can do, in the same page: nothing this
        // one cannot, and the registers and their size as it has
        // them. Asked here of the processor itself.
        let told = Processors::read(|n| read(page.wrapping_add((n as u64).wrapping_mul(8))));
        let (on, size): (u32, u32) = (extended_on(), __cpuid_count(0xd, 0).ebx);
        let (first, seventh, more) = (
            __cpuid_count(1, 0),
            __cpuid_count(7, 0),
            __cpuid_count(0x8000_0001, 0),
        );
        let own = [
            (Can::Aes, first.ecx, 25),
            (Can::CountOnes, first.ecx, 23),
            (Can::Avx, first.ecx, 28),
            (Can::Avx2, seventh.ebx, 5),
            (Can::Avx512, seventh.ebx, 16),
            (Can::Sha256, seventh.ebx, 29),
            (Can::CountZeros, more.ecx, 5),
        ];
        let can = told.map_or(0, |t| t.can);
        let lies = own
            .iter()
            .filter(|(can_do, word, bit)| can & can_do.bit() != 0 && word >> bit & 1 == 0)
            .count();
        result(
            kernel,
            "processors-can",
            told.is_some_and(|t| {
                t.can != 0 && t.registers == u64::from(on) && t.saved == u64::from(size)
            }) && lies == 0,
            [can, u64::from(on), u64::from(size)],
        );
        let fault = probe!(kernel, ["mov [{at}], rcx"], at = page);
        result(
            kernel,
            "rate-page-not-written",
            page != 0 && fault.code == 14 && fault.error == 7 && fault.address == page,
            [fault.code, fault.error, fault.address],
        );
        // It is the kernel's own (review finding C-T-10): its
        // capability maps it to be read and in no other way, and it
        // is never sealed, since the kernel writes it again.
        let again = kernel.call(
            rate_slot,
            Method::FrameMap,
            &[
                SlotAddr::root(space).raw(),
                page.wrapping_add(0x1000) | u64::from(Access::Write.raw()),
                NO_SLOT,
            ],
        );
        let sealed = kernel.method(rate_slot, Method::FrameSeal);
        result(
            kernel,
            "rate-page-kernels-own",
            rate_slot != 0 && again == error(Error::WrongKind) && sealed == error(Error::WrongKind),
            [again, sealed, 0],
        );
        ports(kernel, info);
        // A deadline that has passed is an answer at once, nought
        // only asks, and bits that are there win over both.
        let late = kernel.wait_until(bell, now().wrapping_sub(1)).0;
        let asked = kernel.wait_until(bell, 0).0;
        let rung = signal(kernel);
        let had = kernel.wait_until(bell, 1);
        result(
            kernel,
            "wait-deadline-passed",
            late == error(Error::TimedOut)
                && asked == error(Error::NotReady)
                && rung == 0
                && had == (0, 1),
            [late, asked, had.0],
        );
        if let Some(core) = other {
            // A signal from the other core before the deadline: the
            // wait ends with the bit, and the timer that was set for
            // it interrupts nothing later (the next test would see a
            // wait end early).
            count.store(0, Ordering::Relaxed);
            let words = block_of(BEFORE_SIGNAL);
            let begun = begin(kernel, core, begins_at(columen_test_signals), &words);
            let far = now().wrapping_add(hz.saturating_mul(30));
            let (status, bits) = kernel.wait_until(bell, far);
            let early = now() < far;
            let ended = end(kernel);
            result(
                kernel,
                "signal-before-deadline",
                begun && ended && early && (status, bits) == (0, 1),
                [status, bits, u64::from(early)],
            );
            // And a thread on the other core that waits with a
            // deadline while this one only looks on: that core's
            // timer ends its wait, and it counts once.
            count.store(0, Ordering::Relaxed);
            let words = block_of(hz / 50);
            let begun = begin(kernel, core, begins_at(columen_test_times_out), &words);
            let (counted, last) = moves(&count, 0);
            let ended = end(kernel);
            result(
                kernel,
                "other-core-times-out",
                begun && ended && counted && last == u64::from(Error::TimedOut.raw()) + 1,
                [u64::from(counted), last, 0],
            );
        }
        // A thread with a budget that never calls the kernel (kernel
        // spec §8.2), on this thread's core: a fiftieth of a second
        // in every fifth. This thread yields, and has the core back
        // when the budget has ended and not before: the timer took
        // it. Out of time, the other does not run when this one
        // yields again, nor while this one runs on past the end of
        // the period; it runs again when this one yields after it.
        let (budget, period) = (hz / 50, hz / 5);
        time.set((budget, period));
        // It counts in the first word its stack register points at.
        let spun = |words: &[AtomicU64; 16]| words.get(8).map_or(0, |w| w.load(Ordering::Relaxed));
        let words = block_of(0);
        let none = spun(&words);
        // It runs with the flag that would open program memory to a
        // kernel that kept it, so the timer's interrupt finds it set.
        let begun = begin(kernel, here, begins_at(columen_test_count_open), &words);
        let before = now();
        let first = yields(kernel);
        let away = now().wrapping_sub(before);
        let ran = spun(&words);
        let second = yields(kernel);
        let still = spun(&words);
        let until = before.wrapping_add(period.saturating_mul(2));
        while now() < until {
            core::hint::spin_loop();
        }
        let waited = spun(&words);
        let third = yields(kernel);
        let again = spun(&words);
        let ended = end(kernel);
        result(
            kernel,
            "budget-ends",
            begun
                && ended
                && [first, second, third] == [0, 0, 0]
                && ran != none
                && away >= budget
                && away < hz.saturating_mul(30)
                && still == ran
                && waited == ran
                && again != ran,
            [away, ran, again.wrapping_sub(ran)],
        );
        // With a second SchedContext (kernel spec §8.4) it goes on
        // when the first is used up: this thread has the core back at
        // the end of the first, the other runs at its next yield,
        // on the second, and does not at the one after that. The
        // call that would make a chain of the two is refused.
        {
            let more = free.wrapping_add(3);
            let words = block_of(0);
            let begun = begin(kernel, here, begins_at(columen_test_count), &words);
            let link = |kernel: Kernel, first: u32, second: u64| {
                let words = [at(first), second];
                kernel.call(control, Method::SchedControlSetSecond, &words)
            };
            let made = [
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::SchedContext.raw()), 0, at(more)],
                ),
                kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(more), budget, period, here],
                ),
                link(kernel, sched, at(more)),
            ];
            let chain = link(kernel, more, at(sched));
            let mut seen = [0u64; 3];
            let start = now();
            for place in &mut seen {
                let _ = yields(kernel);
                *place = spun(&words);
            }
            let took = now().wrapping_sub(start);
            let cut = link(kernel, sched, NO_SLOT);
            let ended = end(kernel);
            let gone = kernel.call(root, Method::CNodeDelete, &[u64::from(more)]);
            let [first, second, third] = seen;
            result(
                kernel,
                "second-budget-goes-on",
                begun
                    && ended
                    && made == [0; 3]
                    && chain != 0
                    && [cut, gone] == [0, 0]
                    && first != 0
                    && second > first
                    && third == second
                    && took >= budget.saturating_mul(2),
                [first, second, third],
            );
        }
        if let Some(core) = other {
            // The same on the other core, where it is alone: it runs
            // for its budget of every period and stands still for
            // the rest, whoever looks on. Over three periods the
            // longest it was seen to stand still is at least half of
            // what a period leaves.
            let words = block_of(0);
            let none = spun(&words);
            let begun = begin(kernel, core, begins_at(columen_test_count), &words);
            let moved = words.get(8).is_some_and(|w| moves(w, none).0);
            let start = now();
            let (mut last, mut since, mut longest) = (spun(&words), start, 0u64);
            loop {
                let seen = spun(&words);
                let at = now();
                if seen != last {
                    longest = longest.max(at.wrapping_sub(since));
                    (last, since) = (seen, at);
                }
                if at.wrapping_sub(start) >= period.saturating_mul(3) {
                    break;
                }
                core::hint::spin_loop();
            }
            let ended = end(kernel);
            let rest = period.saturating_sub(budget);
            result(
                kernel,
                "other-core-budget",
                begun && ended && moved && longest >= rest / 2,
                [longest, rest, last.wrapping_sub(none)],
            );
        }
        time.set((columen_abi::ENDLESS, 0));
        // Messages (kernel spec §6.1): an endpoint, a Reply object
        // and a thread on this core that serves. A call leaves the
        // core to the server, which receives it, answers and waits
        // again; the caller has the sum when it runs. The header
        // comes back as it was sent.
        let (door, reply) = (free.wrapping_add(3), free.wrapping_add(4));
        let made = [
            kernel.call(
                block,
                Method::UntypedRetype,
                &[u64::from(ObjectType::Endpoint.raw()), 0, at(door)],
            ),
            kernel.call(
                block,
                Method::UntypedRetype,
                &[u64::from(ObjectType::Reply.raw()), 0, at(reply)],
            ),
        ];
        let header =
            columen_abi::MessageInfo::new(0x77, 2, 0).map_or(0, columen_abi::MessageInfo::raw);
        let serves = |words: &[AtomicU64; 16]| {
            for (n, word) in [(9, at(door)), (11, at(reply))] {
                if let Some(place) = words.get(n) {
                    place.store(word, Ordering::Relaxed);
                }
            }
        };
        count.store(0, Ordering::Relaxed);
        let words = block_of(0);
        serves(&words);
        let begun = begin(kernel, here, begins_at(columen_test_serves), &words);
        let first = kernel.message(Trap::Call, (door, 0), [3, 4], u64::MAX);
        let second = kernel.message(Trap::Call, (door, 0), [10, 20], u64::MAX);
        let served = count.load(Ordering::Relaxed);
        let ended = end(kernel);
        result(
            kernel,
            "call-answered",
            made == [0, 0]
                && begun
                && ended
                && first == [0, header, 7, 4]
                && second == [0, header, 30, 20]
                && served == 2,
            [first[0], first[2], served],
        );
        // A call to a server of a lower level is answered as well, and
        // the kernel counts it (kernel spec §8.3): the one such call in
        // this program, which the boot check looks for.
        count.store(0, Ordering::Relaxed);
        let words = block_of(0);
        serves(&words);
        let begun = begin(kernel, here, begins_at(columen_test_serves), &words);
        let mine = slot(What::Sched).map_or(0, |(s, _)| s);
        let level = |kernel: Kernel, level: u64| {
            let words = [at(mine), level, level];
            kernel.call(control, Method::SchedControlSetPriority, &words)
        };
        let raised = level(kernel, 1);
        let above = kernel.message(Trap::Call, (door, 0), [3, 4], u64::MAX);
        let lowered = level(kernel, 0);
        let alike = kernel.message(Trap::Call, (door, 0), [10, 20], u64::MAX);
        let ended = end(kernel);
        result(
            kernel,
            "lower-server-answers",
            begun
                && ended
                && [raised, lowered] == [0, 0]
                && above == [0, header, 7, 4]
                && alike == [0, header, 30, 20],
            [raised << 8 | lowered, above[2], alike[2]],
        );
        // Longer messages and capabilities (kernel spec §6.1.3).
        // Without a message buffer a thread sends neither. With one
        // (a frame of its own for each thread, both mapped here to
        // be looked at) the words beyond the registers go from the
        // caller's buffer to the server's and the answer's come
        // back; a capability each buffer names goes into the slot
        // the other names; and a thread whose buffer is taken back
        // has none.
        {
            use columen_abi::{buffer, MessageInfo, Rights, Taking, Transfer};
            let (mine, theirs) = (free.wrapping_add(5), free.wrapping_add(6));
            let (taken, back) = (free.wrapping_add(7), free.wrapping_add(8));
            let own = slot(What::Thread).map_or(0, |(slot, _)| slot);
            let long = |caps: u8| MessageInfo::new(0x77, 10, caps).map_or(0, MessageInfo::raw);
            let word = |base: u64, n: u16| base.wrapping_add(u64::from(n).wrapping_mul(8));
            let none = kernel.message_of(long(0), Trap::Call, (door, 0), [3, 4], u64::MAX)[0];
            let mut made = [0; 6];
            for ((frame, at_address, of), status) in [(mine, place, own), (theirs, fresh, thread)]
                .into_iter()
                .zip(made.chunks_mut(3))
            {
                let did = [
                    kernel.call(
                        block,
                        Method::UntypedRetype,
                        &[u64::from(ObjectType::Frame.raw()), 12, at(frame)],
                    ),
                    kernel.call(
                        frame,
                        Method::FrameMap,
                        &[
                            at(space),
                            at_address | u64::from(Access::Write.raw()),
                            NO_SLOT,
                        ],
                    ),
                    // The server's is set once there is a server.
                    if of == own {
                        kernel.call(of, Method::ThreadSetIpcBuffer, &[at(frame)])
                    } else {
                        0
                    },
                ];
                status.copy_from_slice(&did);
            }
            if made == [0; 6] {
                let copy = Transfer::Copy(Rights::READ.union(Rights::WRITE)).raw();
                let kinds = (1 << 56) - 1;
                let taking = Taking::new(1, false, true, kinds).map_or(0, Taking::raw);
                for (base, into) in [(place, back), (fresh, taken)] {
                    write(word(base, buffer::GIVEN), at(bell));
                    write(word(base, buffer::GIVEN + 1), copy);
                    write(word(base, buffer::TAKEN), at(into));
                    write(word(base, buffer::TAKING), taking);
                }
                for n in 0..5u16 {
                    write(word(place, buffer::MESSAGE + n), 100 + u64::from(n));
                    write(word(fresh, buffer::MESSAGE + n), 0xfeed);
                }
            }
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            serves(&words);
            if let Some(buffer) = words.get(12) {
                buffer.store(fresh, Ordering::Relaxed);
            }
            let begun = begin(kernel, here, begins_at(columen_test_serves), &words);
            let set = kernel.call(thread, Method::ThreadSetIpcBuffer, &[at(theirs)]);
            // Ten words, four of them by the buffers: the server has
            // them, counts the first up, and they come back.
            let first = kernel.message_of(long(0), Trap::Call, (door, 0), [3, 4], u64::MAX);
            let there = [0, 1, 2, 3, 4].map(|n| read(word(fresh, buffer::MESSAGE + n)));
            let here_now = [0, 1, 2, 3, 4].map(|n| read(word(place, buffer::MESSAGE + n)));
            result(
                kernel,
                "long-call-answered",
                none == error(Error::NotConfigured)
                    && made == [0; 6]
                    && begun
                    && set == 0
                    && first == [0, long(0), 7, 4]
                    && there == [101, 101, 102, 103, 0xfeed]
                    && here_now == [101, 101, 102, 103, 104],
                [first[0], there[0], here_now[0]],
            );
            // The same with a capability each way: a copy of the
            // notification's is in the slot each buffer names, and a
            // bit signalled through the one is there through the
            // other. The server's next receive names a slot that is
            // full now, so it is refused once its answer has gone.
            let second = kernel.message_of(long(1), Trap::Call, (door, 0), [5, 6], u64::MAX);
            let rung = kernel.trap(Trap::Signal.raw(), at(taken), 0);
            let heard = kernel.wait_until(back, 1);
            let served = count.load(Ordering::Relaxed);
            let ended = end(kernel);
            result(
                kernel,
                "capability-each-way",
                second == [0, long(1), 11, 6]
                    && rung == 0
                    && heard == (0, 1)
                    && served & 0xffff_ffff == 2
                    && served >> 32 != 0
                    && ended,
                [second[0], heard.1, served],
            );
            // A thread with a budget of ten microseconds, which on a
            // slow machine is less than the kernel's way out to it,
            // runs all the same when it has the core (kernel spec §8.2,
            // review finding C-B-16): what its time was charged is
            // read into this thread's buffer after each yield, and in
            // every turn that was charged it counted on. A few may be
            // lost to interrupts that were on their way already, or to a
            // host that took the processor. What
            // it runs beyond its budget is owed, so it has a turn in few
            // of its periods.
            time.set((hz / 100_000, hz / 20_000));
            let words = block_of(0);
            let begun = begin(kernel, here, begins_at(columen_test_count), &words);
            let charged = |kernel: Kernel| {
                let status = kernel.method(sched, Method::SchedContextConsumed);
                (status, read(word(place, buffer::MESSAGE)))
            };
            let (asked, mut ran) = charged(kernel);
            let (mut last, start) = (spun(&words), now());
            let (mut turns, mut lost) = (0u64, 0u64);
            while turns < 96 && now().wrapping_sub(start) < hz.saturating_mul(10) {
                let _ = yields(kernel);
                let (now_ran, seen) = (charged(kernel).1, spun(&words));
                if now_ran != ran {
                    turns = turns.wrapping_add(1);
                    lost = lost.wrapping_add(u64::from(seen == last));
                }
                (ran, last) = (now_ran, seen);
            }
            let took = now().wrapping_sub(start);
            let ended = end(kernel);
            time.set((columen_abi::ENDLESS, 0));
            result(
                kernel,
                "tiny-budget-runs",
                begun && ended && asked == 0 && turns >= 4 && lost <= turns / 3,
                [turns, lost, took],
            );
            // The frame taken back from everybody who has it from
            // this capability: this thread has no buffer again.
            let revoked = kernel.call(root, Method::CNodeRevoke, &[u64::from(mine)]);
            let lost = kernel.message_of(long(0), Trap::Call, (door, 0), [3, 4], u64::MAX)[0];
            let gone = [mine, theirs, taken, back]
                .map(|slot| kernel.call(root, Method::CNodeDelete, &[u64::from(slot)]));
            result(
                kernel,
                "buffer-taken-back",
                revoked == 0 && lost == error(Error::NotConfigured) && gone == [0; 4],
                [revoked, lost, gone[0]],
            );
        }
        // Nobody serves now. A send is not made, a receive that
        // only asks is told so, an answer finds no caller; a receive
        // and a call with a deadline end at it, not before and not
        // long after.
        let sent = kernel.message(Trap::Send, (door, 0), [1, 2], u64::MAX)[0];
        let asked = kernel.message(Trap::Recv, (door, reply), [0, 0], 0)[0];
        let answered = kernel.message(Trap::ReplyRecv, (reply, door), [0, 0], 0)[0];
        let until = now().wrapping_add(hz / 50);
        let received = kernel.message(Trap::Recv, (door, reply), [0, 0], until)[0];
        let after = now();
        let later = after.wrapping_add(hz / 50);
        let called = kernel.message(Trap::Call, (door, 0), [5, 6], later)[0];
        let last = now();
        result(
            kernel,
            "message-nobody-there",
            sent == error(Error::NotReady)
                && asked == error(Error::NotReady)
                && answered == error(Error::NotReady) | ANSWER_LOST
                && received == error(Error::TimedOut)
                && called == error(Error::TimedOut)
                && after >= until
                && last >= later
                && last.wrapping_sub(until) < hz,
            [sent | asked << 8 | answered << 16, received, called],
        );
        if let Some(core) = other {
            // The server on the other core: each call is taken there
            // and its answer comes back to this core's registers, a
            // hundred times over.
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            serves(&words);
            let begun = begin(kernel, core, begins_at(columen_test_serves), &words);
            let mut good = 0u64;
            let mut bad = [0; 4];
            for n in 0..100u64 {
                let got = kernel.message(Trap::Call, (door, 0), [n, 1000], u64::MAX);
                if got == [0, header, n.wrapping_add(1000), 1000] {
                    good = good.wrapping_add(1);
                } else {
                    bad = got;
                }
            }
            let served = count.load(Ordering::Relaxed);
            let ended = end(kernel);
            result(
                kernel,
                "other-core-call-answered",
                begun && ended && good == 100 && served == 100,
                [good, served, bad[0]],
            );
        }
        // A passive server (kernel spec §6.2): one call is served on
        // the server's own time; that time is then taken from it as
        // it waits, and every call after lends it the caller's: it
        // is served on this core, on this thread's time, and the
        // answer brings the time back. Started on the other core,
        // the server comes here with each call.
        for (core, name, calls) in [
            (Some(here), "passive-call-answered", 3u64),
            (other, "other-core-passive-call-answered", 100),
        ] {
            let Some(core) = core else {
                continue;
            };
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            serves(&words);
            let begun = begin(kernel, core, begins_at(columen_test_serves), &words);
            let own = kernel.message(Trap::Call, (door, 0), [1, 2], u64::MAX);
            let taken = kernel.method(sched, Method::SchedContextUnbind);
            let mut good = 0u64;
            let mut bad = [0; 4];
            for n in 0..calls {
                let got = kernel.message(Trap::Call, (door, 0), [n, 500], u64::MAX);
                if got == [0, header, n.wrapping_add(500), 500] {
                    good = good.wrapping_add(1);
                } else {
                    bad = got;
                }
            }
            let served = count.load(Ordering::Relaxed);
            let ended = end(kernel);
            result(
                kernel,
                name,
                begun
                    && ended
                    && own == [0, header, 3, 2]
                    && taken == 0
                    && good == calls
                    && served == calls.wrapping_add(1),
                [good, served, bad[0] | taken << 32],
            );
        }
        // A reserve (kernel spec §6.2b). A passive server is sent a
        // message that is no call: nothing is lent, and it has the
        // message and no time to look at it. Given a spare
        // SchedContext as its reserve it runs at once and counts the
        // message; its answer finds nobody and it receives all the
        // same, passive again: the call after that is served on
        // this thread's time, and with it the server is told of the
        // answer that reached nobody, once.
        for (core, name) in [
            (Some(here), "reserve-serves-a-message"),
            (other, "other-core-reserve-serves-a-message"),
        ] {
            let Some(core) = core else {
                continue;
            };
            let spare = free.wrapping_add(5);
            count.store(0, Ordering::Relaxed);
            let words = block_of(0);
            serves(&words);
            let begun = begin(kernel, core, begins_at(columen_test_serves), &words);
            let own = kernel.message(Trap::Call, (door, 0), [1, 2], u64::MAX);
            let taken = kernel.method(sched, Method::SchedContextUnbind);
            let sent = kernel.message(Trap::Send, (door, 0), [7, 8], u64::MAX)[0];
            let _ = yields(kernel);
            let _ = yields(kernel);
            let idle = count.load(Ordering::Relaxed);
            let set = [
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::SchedContext.raw()), 0, at(spare)],
                ),
                kernel.call(
                    control,
                    Method::SchedControlConfigure,
                    &[at(spare), columen_abi::ENDLESS, 0, core],
                ),
                kernel.call(thread, Method::ThreadSetReserve, &[at(spare)]),
            ];
            let want = 2;
            let mut served = count.load(Ordering::Relaxed);
            for _ in 0..4 {
                if served == want {
                    break;
                }
                let _ = yields(kernel);
                served = if core == here {
                    count.load(Ordering::Relaxed)
                } else {
                    moves(&count, served).1
                };
            }
            let after = kernel.message(Trap::Call, (door, 0), [4, 5], u64::MAX);
            let last = count.load(Ordering::Relaxed);
            let lost = words.get(13).map(|n| n.load(Ordering::Relaxed));
            let ended = end(kernel);
            let gone = kernel.call(root, Method::CNodeDelete, &[u64::from(spare)]);
            result(
                kernel,
                name,
                begun
                    && ended
                    && own == [0, header, 3, 2]
                    && taken == 0
                    && sent == 0
                    && idle == 1
                    && set == [0, 0, 0]
                    && served == want
                    && after == [0, header, 9, 5]
                    && last == 3
                    && lost == Some(1)
                    && gone == 0,
                [served, idle | sent << 8 | taken << 16, set[2] | gone << 8],
            );
        }
        // Faults as messages (kernel spec §4.3a). A thread whose
        // faults go to the endpoint, through a capability with a
        // badge, writes where nothing is mapped: this thread hears
        // of it (the kind, the kernel's mark, the address, the
        // processor's error code and number, the count), maps a
        // frame there and answers; the thread makes its write again
        // and goes on to an instruction that is none, which is heard
        // of next and never answered: the thread is suspended. On
        // this core it is then resumed with nowhere for its faults
        // to go, faults and is stopped, which the count of the fault
        // after that shows.
        {
            use columen_abi::{fault, Fault, MessageInfo, Rights, FAULT_REPORT};
            let (told, mine) = (free.wrapping_add(5), free.wrapping_add(6));
            const BADGE: u64 = 0x51;
            // This thread's own message buffer, mapped where it can
            // look: a thread's registers are read and written there.
            let own = slot(What::Thread).map_or(0, |(slot, _)| slot);
            let buffer = free.wrapping_add(7);
            let image = |n: u16| {
                let word = u64::from(columen_abi::buffer::MESSAGE.wrapping_add(n));
                place.wrapping_add(word.wrapping_mul(8))
            };
            let buffered = [
                kernel.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(ObjectType::Frame.raw()), 12, at(buffer)],
                ),
                kernel.call(
                    buffer,
                    Method::FrameMap,
                    &[at(space), place | u64::from(Access::Write.raw()), NO_SLOT],
                ),
                kernel.call(own, Method::ThreadSetIpcBuffer, &[at(buffer)]),
            ];
            let minted = kernel.call(
                root,
                Method::CNodeMint,
                &[
                    at(door),
                    u64::from(told),
                    u64::from(Rights::WRITE.raw()),
                    BADGE,
                ],
            );
            let kind = |kind: Fault| {
                MessageInfo::new(kind.raw(), fault::WORDS, 0).map_or(0, MessageInfo::raw)
                    | FAULT_REPORT
            };
            let code = begins_at(columen_test_faults);
            let within = |at: u64| at >= code && at < code.wrapping_add(96);
            let cores = [(here, true)]
                .into_iter()
                .chain(other.map(|core| (core, false)));
            for (core, alone) in cores {
                count.store(0, Ordering::Relaxed);
                let words = block_of(fresh);
                let begun = begin(kernel, core, code, &words);
                let set = kernel.call(thread, Method::ThreadSetFaultEndpoint, &[at(told)]);
                let rung = signal(kernel);
                let until = now().wrapping_add(hz.wrapping_mul(20));
                let first = kernel.heard(Trap::Recv, (door, reply), until);
                let made = [
                    kernel.call(
                        block,
                        Method::UntypedRetype,
                        &[u64::from(ObjectType::Frame.raw()), 12, at(mine)],
                    ),
                    kernel.call(
                        mine,
                        Method::FrameMap,
                        &[at(space), fresh | u64::from(Access::Write.raw()), NO_SLOT],
                    ),
                ];
                // The answer, and the wait for what comes next.
                let second = kernel.heard(Trap::ReplyRecv, (reply, door), until);
                let (written, counted) = (read(fresh), count.load(Ordering::Relaxed));
                result(
                    kernel,
                    if alone {
                        "fault-mended"
                    } else {
                        "other-core-fault-mended"
                    },
                    minted == 0
                        && begun
                        && set == 0
                        && rung == 0
                        && first[..3] == [0, BADGE, kind(Fault::Page)]
                        && within(first[3])
                        && first[4..] == [fresh, 0b110, 14, 1]
                        && made == [0, 0]
                        && written == 0x5a
                        && counted == 0x101,
                    [first[0], first[2], first[4]],
                );
                let stopped = kernel.method(thread, Method::ThreadSuspend);
                let nobody = kernel.message(Trap::ReplyRecv, (reply, door), [0, 0], 0)[0];
                result(
                    kernel,
                    if alone {
                        "fault-never-answered"
                    } else {
                        "other-core-fault-never-answered"
                    },
                    second[..3] == [0, BADGE, kind(Fault::UndefinedInstruction)]
                        && within(second[3])
                        && second[3] > first[3]
                        && second[4..] == [0, 0, 6, 2]
                        && stopped == 0
                        && nobody == error(Error::NotReady) | ANSWER_LOST,
                    [second[0], second[2], second[7]],
                );
                if alone {
                    let unset = kernel.call(thread, Method::ThreadSetFaultEndpoint, &[NO_SLOT]);
                    let resumed = kernel.method(thread, Method::ThreadResume);
                    // It runs, faults with nobody to hear of it, and
                    // is stopped: the core is this thread's again.
                    let yielded = yields(kernel);
                    // Nothing was said of that fault but its count,
                    // which this thread reads into its own buffer
                    // with whether they are reported (no).
                    let asked = kernel.method(thread, Method::ThreadReadFaults);
                    let counted = [read(image(0)), read(image(1))];
                    const NUMBER: u64 = 0x4242_0000_0051;
                    let words = [at(sched), NUMBER];
                    let numbered = kernel.call(control, Method::SchedControlSetNumber, &words);
                    let set = kernel.call(thread, Method::ThreadSetFaultEndpoint, &[at(told)]);
                    let again = kernel.method(thread, Method::ThreadResume);
                    let third = kernel.heard(Trap::Recv, (door, reply), until);
                    result(
                        kernel,
                        "fault-nowhere",
                        [unset, resumed, yielded, asked, set, again] == [0; 6]
                            && counted == [3, 0]
                            && third[..3] == [0, BADGE, kind(Fault::UndefinedInstruction)]
                            && third[3] == second[3]
                            && third[4..] == [0, 0, 6, 4],
                        [third[0], third[2], third[7]],
                    );
                    // Of itself this thread now reads that it was
                    // called through that badge, for the number the
                    // other's time was given before (§4.3c).
                    let asked = kernel.method(own, Method::ThreadReadFaults);
                    let whom = [read(image(2)), read(image(3)), read(image(4))];
                    result(
                        kernel,
                        "called-by-and-for-whom",
                        numbered == 0 && asked == 0 && whom == [BADGE, NUMBER, 0],
                        [asked, whom[0], whom[1]],
                    );
                    // The thread, held at its fault, is sent to jump
                    // into the kernel's half. It faults there, with
                    // its next instruction at that address, and is
                    // answered: it makes the same fault again, and
                    // the machine goes on (review finding C-FW-2).
                    // Then it is put back where it was.
                    const THERE: u64 = 0xffff_8000_0000_1234;
                    let moves_to = |rax: u64, instruction: u64| {
                        write(image(0), rax);
                        write(image(16), instruction);
                        kernel.method(thread, Method::ThreadWriteRegisters)
                    };
                    let got = kernel.method(thread, Method::ThreadReadRegisters);
                    let was = [read(image(0)), read(image(16))];
                    let sent = moves_to(THERE, begins_at(columen_test_jumps));
                    let jumped = kernel.heard(Trap::ReplyRecv, (reply, door), until);
                    let again = kernel.heard(Trap::ReplyRecv, (reply, door), until);
                    let [rax, instruction] = was;
                    let back = kernel.method(thread, Method::ThreadReadRegisters)
                        | moves_to(rax, instruction) << 8;
                    let home = kernel.heard(Trap::ReplyRecv, (reply, door), until);
                    let there = |heard: [u64; 8], count: u64| {
                        heard == [0, BADGE, kind(Fault::Page), THERE, THERE, 0b101, 14, count]
                    };
                    result(
                        kernel,
                        "fault-in-the-kernels-half-made-again",
                        [got, sent, back] == [0; 3]
                            && there(jumped, 5)
                            && there(again, 6)
                            && home[1..4] == [BADGE, kind(Fault::UndefinedInstruction), second[3]]
                            && home[7] == 7,
                        [jumped[3], again[0], again[7]],
                    );
                }
                // The handler moves the thread on (kernel spec
                // §4.3b). On this core it holds the fault already;
                // on the other the thread, suspended at its
                // instruction, is resumed and heard of once more.
                // Its registers are read into this thread's buffer,
                // the instruction's address is moved past the two
                // bytes, they are written back, and the fault is
                // answered: the thread counts what comes after.
                let held = if alone {
                    [0, BADGE, 0, second[3]]
                } else {
                    let resumed = kernel.method(thread, Method::ThreadResume);
                    let again = kernel.heard(Trap::Recv, (door, reply), until);
                    [resumed | again[0], again[1], 0, again[3]]
                };
                let got = kernel.method(thread, Method::ThreadReadRegisters);
                let was = read(image(16));
                write(image(16), was.wrapping_add(2));
                let put = kernel.method(thread, Method::ThreadWriteRegisters);
                let answered = kernel.message(Trap::ReplyRecv, (reply, door), [0, 0], 0)[0];
                let before = count.load(Ordering::Relaxed);
                yields(kernel);
                let (went_on, counted) = if before == 0x1_0101 {
                    (true, before)
                } else {
                    moves(&count, before)
                };
                result(
                    kernel,
                    if alone {
                        "fault-moved-past"
                    } else {
                        "other-core-fault-moved-past"
                    },
                    buffered == [0; 3]
                        && held[..2] == [0, BADGE]
                        && got == 0
                        && was == held[3]
                        && put == 0
                        && answered == columen_abi::REPLIED | error(Error::NotReady)
                        && went_on
                        && counted == 0x1_0101,
                    [got | put << 8, was, counted],
                );
                let after = count.load(Ordering::Relaxed);
                let ended = end(kernel);
                let unmapped = kernel.call(root, Method::CNodeDelete, &[u64::from(mine)]);
                result(
                    kernel,
                    if alone {
                        "fault-thread-ended"
                    } else {
                        "other-core-fault-thread-ended"
                    },
                    after == 0x1_0101 && ended && unmapped == 0,
                    [after, unmapped, 0],
                );
            }
            // Trap dispatch (kernel spec §5.2): a program in an
            // address space of its own, whose trap page has an entry
            // for calls that are not this kernel's.
            {
                const AT: u64 = 0x40_0000;
                const ENTRY: u64 = 0xfc0;
                const TABLES: usize = 1;
                const PAGE: usize = 5;
                const CODE: usize = 6;
                const STACK: usize = 9;
                let (grant, _) = slot(What::ExecGrant).unwrap_or((0, 0));
                let slots: [u32; 10] = core::array::from_fn(|n| {
                    buffer
                        .wrapping_add(1)
                        .wrapping_add(u32::try_from(n).unwrap_or(0))
                });
                let of = |n: usize| slots.get(n).map_or(0, |slot| at(*slot));
                let named = |n: usize| slots.get(n).copied().unwrap_or(0);
                let mut bad = [0u64; 3];
                let mut step = 0u64;
                let mut did = |status: u64| {
                    step = step.wrapping_add(1);
                    if !ok(status) && bad == [0; 3] {
                        bad = [step, status, 0];
                    }
                };
                let kinds = [ObjectType::AddressSpace]
                    .into_iter()
                    .chain([ObjectType::PageTable; 4])
                    .chain([ObjectType::Frame; 2]);
                for (n, kind) in kinds.enumerate() {
                    let bits = if kind == ObjectType::Frame { 12 } else { 0 };
                    let words = [u64::from(kind.raw()), bits, of(n)];
                    did(kernel.call(block, Method::UntypedRetype, &words));
                }
                for (n, level) in (TABLES..PAGE).zip(1u64..) {
                    let address = if level == 4 { AT } else { 0 };
                    let words = [of(n), address, level];
                    did(kernel.call(named(0), Method::AddressSpaceMapTable, &words));
                }
                // Each page is written where this thread sees it, and
                // sealed; then it is the other space's to run.
                let program = begins_at(columen_test_foreign);
                let pages = [
                    (PAGE, ENTRY, begins_at(columen_test_stands_in), AT),
                    (CODE, 0, program, AT.wrapping_add(0x1000)),
                ];
                for (n, offset, from, to) in pages {
                    let (page, ticket) = (named(n), of(n.wrapping_add(2)));
                    let mine = [at(space), fresh | u64::from(Access::Write.raw()), NO_SLOT];
                    did(kernel.call(page, Method::FrameMap, &mine));
                    let mut code = [0u8; 64];
                    for (bytes, word) in code.chunks_exact_mut(8).zip(0u64..) {
                        let from = from.wrapping_add(word.wrapping_mul(8));
                        bytes.copy_from_slice(&read(from).to_le_bytes());
                    }
                    for n in 0..code.len() {
                        if let Some(call @ [0xcc, 0xcc]) = code.get_mut(n..n.wrapping_add(2)) {
                            call.copy_from_slice(&[0x0f, 0x05]);
                        }
                    }
                    for (bytes, word) in code.chunks_exact(8).zip(0u64..) {
                        let to = fresh
                            .wrapping_add(offset)
                            .wrapping_add(word.wrapping_mul(8));
                        let word = bytes.try_into().map_or(0, u64::from_le_bytes);
                        write(to, word);
                    }
                    did(kernel.method(page, Method::FrameUnmap));
                    did(kernel.method(page, Method::FrameSeal));
                    did(kernel.call(grant, Method::ExecGrantEndorse, &[of(n), ticket]));
                    let theirs = [of(0), to | u64::from(Access::Exec.raw()), ticket];
                    did(kernel.call(page, Method::FrameMap, &theirs));
                }
                let words = [u64::from(ObjectType::Frame.raw()), 12, of(STACK)];
                did(kernel.call(block, Method::UntypedRetype, &words));
                let stack = AT.wrapping_add(0x2000) | u64::from(Access::Write.raw());
                let words = [of(0), stack, NO_SLOT];
                did(kernel.call(named(STACK), Method::FrameMap, &words));
                let words = [of(PAGE), ENTRY];
                did(kernel.call(named(0), Method::AddressSpaceSetTrapPage, &words));
                // On this core, so that it has not run yet when it is
                // stopped and moved to its own space and code.
                let begun = begin(kernel, here, program, &block_of(0));
                did(kernel.method(thread, Method::ThreadSuspend));
                did(kernel.call(thread, Method::ThreadSetSpace, &[of(0)]));
                did(kernel.method(thread, Method::ThreadReadRegisters));
                write(image(16), AT.wrapping_add(0x1000));
                did(kernel.method(thread, Method::ThreadWriteRegisters));
                did(kernel.method(thread, Method::ThreadResume));
                // It yields twice, in its entry, and is stopped at
                // its last instruction: nobody hears of its faults.
                let mut got = u64::MAX;
                for _ in 0..8 {
                    yields(kernel);
                    got = kernel.method(thread, Method::ThreadReadRegisters);
                    if ok(got) {
                        break;
                    }
                }
                did(got);
                let there = |code: u64| {
                    let into = code.wrapping_sub(program);
                    AT.wrapping_add(0x1000).wrapping_add(into)
                };
                let has = |n: u16| read(image(n));
                let answers = [has(14), has(15)];
                result(
                    kernel,
                    "foreign-calls-reach-the-entry",
                    bad == [0; 3]
                        && begun
                        && answers == [0x1000 + 39, 0x1000 + 6]
                        && [has(12), has(13)] == [0, 2]
                        && has(8) == there(begins_at(columen_test_foreign_back))
                        && has(9) & 0x202 == 0x202
                        && has(16) == there(begins_at(columen_test_foreign_end)),
                    if bad == [0; 3] {
                        [answers[0], answers[1], has(16)]
                    } else {
                        bad
                    },
                );
                // A third call, told to stop after each
                // instruction: the call itself is taken as any other,
                // and what stops the program is the first instruction
                // of the entry (three bytes, and it has counted).
                write(image(16), there(begins_at(columen_test_foreign_steps)));
                let put = kernel.method(thread, Method::ThreadWriteRegisters);
                let resumed = kernel.method(thread, Method::ThreadResume);
                yields(kernel);
                let got = kernel.method(thread, Method::ThreadReadRegisters);
                result(
                    kernel,
                    "foreign-call-in-single-steps",
                    [put, resumed, got] == [0; 3]
                        && has(16) == AT.wrapping_add(ENTRY).wrapping_add(3)
                        && has(13) == 3
                        && has(1) == there(begins_at(columen_test_foreign_stepped))
                        && has(17) & TRAP_FLAG != 0,
                    [has(16), has(13), has(17)],
                );
                let ended = end(kernel);
                let gone = slots
                    .iter()
                    .rev()
                    .map(|slot| kernel.call(root, Method::CNodeDelete, &[u64::from(*slot)]))
                    .fold(0, |all, status| all | status);
                result(
                    kernel,
                    "foreign-program-ended",
                    ended && gone == 0,
                    [gone, 0, 0],
                );
            }
            let gone = [
                kernel.call(root, Method::CNodeDelete, &[u64::from(told)]),
                kernel.call(root, Method::CNodeDelete, &[u64::from(buffer)]),
            ];
            result(
                kernel,
                "fault-capability-deleted",
                gone == [0, 0],
                [gone[0], gone[1], 0],
            );
        }
        // This thread bound to the notification (kernel spec §6.3a):
        // a receive is answered with bits that are there, under the
        // kernel's mark and with its Reply object left free; a
        // signal from the other core ends a receive that waits, the
        // same way; unbound, a receive hears nothing of a signal,
        // which is kept.
        {
            use columen_abi::NOTIFIED;
            let own = slot(What::Thread).map_or(0, |(slot, _)| slot);
            let bind = |to: u64| kernel.call(own, Method::ThreadBindNotification, &[to]);
            let bound = bind(at(bell));
            let rung = signal(kernel);
            let soon = now().wrapping_add(hz);
            let first = kernel.heard(Trap::Recv, (door, reply), soon);
            // Nothing more is there, and nobody calls: a receive
            // that only asks says so, with the same Reply object.
            let second = kernel.heard(Trap::Recv, (door, reply), 0);
            result(
                kernel,
                "receive-hears-bits",
                [bound, rung] == [0, 0]
                    && first[..3] == [0, 1, NOTIFIED]
                    && second[0] == error(Error::NotReady),
                [first[0], first[1], second[0]],
            );
            if let Some(core) = other {
                count.store(0, Ordering::Relaxed);
                let words = block_of(BEFORE_SIGNAL);
                let begun = begin(kernel, core, begins_at(columen_test_signals), &words);
                let far = now().wrapping_add(hz.saturating_mul(30));
                let woken = kernel.heard(Trap::Recv, (door, reply), far);
                let early = now() < far;
                let ended = end(kernel);
                let again = kernel.heard(Trap::Recv, (door, reply), 0);
                result(
                    kernel,
                    "receive-woken-by-signal",
                    begun
                        && ended
                        && early
                        && woken[..3] == [0, 1, NOTIFIED]
                        && again[0] == error(Error::NotReady),
                    [woken[0], woken[1], woken[2]],
                );
            }
            let unbound = bind(NO_SLOT);
            let rung = signal(kernel);
            let deaf = kernel.heard(Trap::Recv, (door, reply), 0);
            let (status, kept) = kernel.wait_until(bell, 0);
            result(
                kernel,
                "receive-unbound",
                [unbound, rung, status] == [0, 0, 0]
                    && deaf[0] == error(Error::NotReady)
                    && kept == 1,
                [deaf[0], status, kept],
            );
        }
        let gone = [
            kernel.call(root, Method::CNodeDelete, &[u64::from(door)]),
            kernel.call(root, Method::CNodeDelete, &[u64::from(reply)]),
        ];
        result(
            kernel,
            "endpoint-deleted",
            gone == [0, 0],
            [gone[0], gone[1], 0],
        );
        let gone = kernel.call(root, Method::CNodeDelete, &[u64::from(bell)]);
        result(kernel, "notification-deleted", ok(gone), [gone, 0, 0]);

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

        // A device driven through a domain.
        let mut driver = Driver {
            kernel,
            root,
            space,
            block,
            control,
            irq: slot(What::IrqControl).map(|(slot, _)| slot),
            cores: listed,
            next: free.wrapping_add(3),
            end: info.header().free_end,
            pages: fresh.wrapping_add(0x1000),
        };
        match driver.run(info) {
            Ok(true) => result(kernel, "device-dma", true, [0, 0, 0]),
            Ok(false) => Line::new().text("device-dma none-to-drive").say(kernel),
            Err((step, status)) => result(kernel, "device-dma", false, [step, status, 0]),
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
