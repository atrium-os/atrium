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
    /// Make a trap with up to six bytes' words in `x1` to `x6` and give
    /// back its status.
    fn trap(self, number: u64, capability: u64, info: u64, words: [u64; 5]) -> u64 {
        let [b, c, d, e, f] = words;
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
                out("x8") _, out("x9") _, out("x10") _, out("x30") _,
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
        let mut w = [0u64; 3];
        for (to, from) in w.iter_mut().zip(words) {
            *to = *from;
        }
        let [a, b, c] = w;
        // The words are in `x4` on; `x2` and `x3` are nought.
        self.trap(
            Trap::Call.raw(),
            SlotAddr::root(slot).raw(),
            info,
            [0, 0, a, b, c],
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
    // Nothing more to do: the thread stops itself, and the call does
    // not return while nobody resumes it.
    kernel.method(thread, Method::ThreadSuspend);
    stop()
}

/// The counter's count now (`CNTVCT_EL0`, which the kernel lets EL0
/// read).
fn now() -> u64 {
    let count: u64;
    // SAFETY: a read of the virtual counter changes nothing.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) count, options(nomem, nostack)) };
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
