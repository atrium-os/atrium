//! A cell of the tests. It makes one call to whoever started it, with
//! what it finds of itself, and ends by a fault: what it says is
//! held against what it must be by the root task's tour
//! (`columen_root_task::tour`).
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_rt::arch::x86_64::stop;
    use columen_rt::cap::{Cap, Kernel};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::record::Given;
    use columen_rt::start::Started;
    use core::sync::atomic::{AtomicU64, Ordering};

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// Words that are only read: more than a page of them and no two
    /// alike, so that a page in another's place is seen.
    static READ: [u64; 700] = words();

    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
    const fn words() -> [u64; 700] {
        // Worked out when this is compiled: an index that is wrong is
        // no program.
        let mut words = [0u64; 700];
        let mut word = 1u64;
        let mut n = 0;
        while n < words.len() {
            word = word.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            words[n] = word;
            n += 1;
        }
        words
    }

    /// What it begins with in the program's file, and is written.
    static WRITTEN: AtomicU64 = AtomicU64::new(0x1234);
    /// What the file has nothing for: noughts, over several pages.
    static NOUGHT: [AtomicU64; 1500] = [const { AtomicU64::new(0) }; 1500];

    fn main(started: Started) -> ! {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let read = READ.iter().enumerate().fold(0u64, |sum, (n, word)| {
            let turn = u32::try_from(n).unwrap_or(0) & 63;
            sum.wrapping_add(word.rotate_left(turn))
        });
        let before = WRITTEN.fetch_add(1, Ordering::Relaxed);
        let mut nought = 0u64;
        for word in &NOUGHT {
            nought |= word.fetch_add(1, Ordering::Relaxed);
        }
        let on_the_stack = u64::try_from((&raw const nought).addr()).unwrap_or(0);
        let (stack, end) = started.record.stack();
        let Some((parent, number)) = started.record.given(Given::Parent) else {
            stop()
        };
        let words = [
            number,
            before,
            WRITTEN.load(Ordering::Relaxed),
            nought,
            read,
            u64::from((stack..end).contains(&on_the_stack)),
        ];
        let say = Message {
            label: 1,
            words: &words,
            caps: &[],
        };
        // The answer says it was heard. A fault of its own ends it.
        let _ = ipc::call(&k, Cap::at(parent), &say, FOREVER);
        stop()
    }
}
