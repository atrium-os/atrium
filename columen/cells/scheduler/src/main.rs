//! The scheduler's program. It says that it is there to whoever
//! started it, and serves. It has no time of its own but a reserve: it
//! runs on that of whoever calls it.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Error as Status, FOREVER};
    use columen_rt::arch::x86_64::{counter, stop};
    use columen_rt::cap::{Cap, Kernel, Sched};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::Started;
    use columen_rt::Error;
    use columen_scheduler::calls::READY;
    use columen_scheduler::{Bounds, Own, Row, Scheduler, CORES, TIMES};

    cell_entry!(main);

    /// A panic is a fault of this program's, which whoever started it
    /// hears of.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static ROWS: Rows<Row, TIMES> = Rows::new();
    static SPOKEN: Rows<u32, CORES> = Rows::new();
    /// What is set aside for the front, the same on every core.
    static SET_ASIDE: [u32; CORES] = [10; CORES];

    /// The words that account for its root CNode's slots.
    const WORDS: usize = 2;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let given = |what| record.given(what).map(|(slot, _)| slot);
        let parent = given(Given::Parent)?;
        let (control, rate) = record.given(Given::Control)?;

        let cores = usize::try_from(record.given(Given::Cores)?.1).ok()?;
        let spoken = SPOKEN.take(0)?;
        for (_, out) in record.all(Given::Spoken) {
            let core = usize::try_from(out >> 32).ok()?;
            *spoken.get_mut(core)? = u32::try_from(out & 0xffff_ffff).ok()?;
        }
        // More cores than there are rows for are not given out.
        let spoken = spoken.get(..cores.min(CORES))?;

        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;
        let reply = memory.make(&k, &mut slots, 0).ok()?;
        // Every time there can be, one after the other.
        let mut first = None;
        for n in 0..u32::try_from(TIMES).ok()? {
            let (slot, at) = slots.take()?;
            let first = *first.get_or_insert(slot);
            if slot.checked_sub(first) != Some(n) {
                return None;
            }
            let _: Cap<Sched> = memory.make_at(&k, at, 0).ok()?;
        }
        let own = Own {
            root: Cap::at(given(Given::Root)?),
            control: Cap::at(control),
            endpoint: Cap::at(given(Given::Serves)?),
            reply,
            first: first?,
            spoken,
            front: &SET_ASIDE,
            // The kernel cannot do it yet (kernel spec §8.4): a time in
            // front is answered `FAILED`, with this.
            link: &|_, _| Err(Error::Kernel(Status::Unsupported)),
            bounds: Bounds::of(rate),
            now: &counter,
        };
        let mut scheduler = Scheduler::over(k, own, ROWS.take(Row::EMPTY)?);

        let ready = Message {
            label: READY,
            words: &[u64::try_from(TIMES).ok()?],
            caps: &[],
        };
        // Its one call to the root task, which from then on is its
        // client: were each to wait for the other, neither would go
        // on. The way stays, because its faults go there; the
        // scheduler itself is not told of it.
        ipc::call(&k, Cap::at(parent), &ready, FOREVER).ok()?;
        scheduler.serve();
        None
    }
}
