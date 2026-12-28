//! A thread of the loads as a cell. It is told by whoever started it
//! what to be and when, is that, and says what it noted. Never in a
//! system to run.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_loads::{calls, run, Kind, Machine, Room, Span, Thread, MOST_NOTES};
    use columen_rt::arch::x86_64::{counter, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Incoming, Message};
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::start::Started;
    use columen_rt::Gate;

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static NOTES: Rows<(u64, u64), MOST_NOTES> = Rows::new();

    /// How often it asks whether all are there, a millisecond or so
    /// apart: a bound that is only met if one of them is missing.
    const ASKS: u32 = 1 << 20;
    /// Some time between two of them, in counts of any counter.
    const PAUSE: u64 = 1 << 21;
    /// How long after the end the notes are said, in microseconds:
    /// whoever ends first is not to take time from the others.
    const AFTER: u64 = 100_000;

    /// It sleeps by a call that nobody hears.
    struct Cell<'a, G: Gate> {
        k: Kernel<'a, G>,
        nobody: Cap<Endpoint>,
    }

    impl<G: Gate> Machine for Cell<'_, G> {
        fn now(&self) -> u64 {
            counter()
        }

        fn sleep(&self, until: u64) {
            if until > counter() {
                // It ends with the deadline, whatever the kernel calls
                // that. An error of another kind is seen in the notes:
                // the thread is there too early.
                let _ = ipc::call(&self.k, self.nobody, &Message::empty(0), until);
            }
        }
    }

    fn main(started: Started) -> ! {
        let _ = be(&started);
        stop()
    }

    /// Nothing if it was not told what it needs.
    fn be(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let given = |what| started.record.given(what).map(|(slot, _)| slot);
        let parent: Cap<Endpoint> = Cap::at(given(Given::Parent)?);
        let nobody = Cap::at(given(Given::Service)?);
        let machine = Cell { k, nobody };
        let say = |label, words: &[u64]| -> Option<Incoming> {
            let caps = &[];
            ipc::call(&k, parent, &Message { label, words, caps }, FOREVER).ok()
        };

        let mut told = None;
        for _ in 0..ASKS {
            let answer = say(calls::HERE, &[])?;
            if answer.label == calls::GO {
                told = Some(answer.first);
                break;
            }
            machine.sleep(counter().saturating_add(PAUSE));
        }
        let [rate, start, end, kind, number, _] = told?;
        let kind = Kind::from_raw(kind)?;
        let span = Span { rate, start, end };
        let mut notes = Room::over(NOTES.take((0, 0))?);
        let thread = Thread {
            kind,
            core: 0,
            weight: 1,
        };
        let counted = run(&machine, (number, thread), span, &mut notes);

        machine.sleep(end.saturating_add(span.counts(AFTER)));
        for some in notes.pairs().chunks(calls::MOST) {
            let mut words = [0u64; calls::MOST * 2];
            for (place, (at, length)) in words.as_chunks_mut::<2>().0.iter_mut().zip(some) {
                *place = [*at, *length];
            }
            let words = words.get(..some.len().checked_mul(2)?)?;
            say(calls::NOTES, words)?;
        }
        say(calls::OVER, &[counted.off, notes.lost(), counted.short])?;
        // Until it is ended.
        let _ = ipc::call(&k, nobody, &Message::empty(0), FOREVER);
        None
    }
}
