//! What the root task's checks start in the memory manager's place, to
//! see what it does about one that is late, silent or stops; or a large
//! program that does nothing, to measure the loader with. Which it
//! is, `COLUMEN_STAND_IN` says when this is built.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_memory::calls::READY;
    use columen_rt::arch::x86_64::{counter, stop};
    use columen_rt::cap::{Cap, Kernel};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::record::Given;
    use columen_rt::start::Started;

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// The software machine's time counter counts so many in a second.
    const SECOND: u64 = 1_000_000_000;

    /// How long it waits before it says that it is ready, and whether
    /// it then stops: nothing else than one of the three is built.
    const HOW: (u64, bool) = match option_env!("COLUMEN_STAND_IN") {
        Some(how) => match how.as_bytes() {
            b"late" => (SECOND / 10 * 45, false),
            b"silent" => (u64::MAX, false),
            b"large" => (u64::MAX, false),
            b"stops" => (0, true),
            _ => panic!("COLUMEN_STAND_IN is late, silent, large or stops"),
        },
        None => (0, true),
    };

    /// More than two of the loader's longest steps, only read, if it is to be large.
    const WORDS: usize = match option_env!("COLUMEN_STAND_IN") {
        Some(how) if matches!(how.as_bytes(), b"large") => 5 << 14,
        _ => 1,
    };
    static LARGE: [u64; WORDS] = [0x5851_f42d_4c95_7f2d; WORDS];

    fn wait(counts: u64) {
        let from = counter();
        while counter().wrapping_sub(from) < counts {
            core::hint::spin_loop();
        }
    }

    fn main(started: Started) -> ! {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let Some((parent, _)) = started.record.given(Given::Parent) else {
            stop()
        };
        core::hint::black_box(&LARGE);
        let (late, stops) = HOW;
        wait(late);
        let ready = Message {
            label: READY,
            words: &[1, 0],
            caps: &[],
        };
        let _ = ipc::call(&k, Cap::at(parent), &ready, FOREVER);
        if stops {
            // The root task serves by now.
            wait(SECOND);
            stop()
        }
        wait(u64::MAX);
        stop()
    }
}
