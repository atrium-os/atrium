//! The log's program: it takes the lines of whoever has its name, on
//! their time, for ever.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_log::rings::Row;
    use columen_log::{Log, Request, ALL_RINGS, ENTRIES};
    use columen_rt::arch::x86_64::{counter, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Serving, Started};
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: it starts the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static ROWS: Rows<Row, ENTRIES> = Rows::new();
    static RINGS: Rows<u64, ALL_RINGS> = Rows::new();

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        let (rows, rings) = (ROWS.take(Row::new(0))?, RINGS.take(0)?);

        // Its one call, and the last thing it does on time of its own.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        let mut log = Log::over(epoch, rows, rings)?;
        serving.say(started.buffer).ok()?;

        let mut served = ipc::recv(&k, serving.endpoint, reply, FOREVER);
        let mut failed = 0u32;
        loop {
            let Ok(Heard::Message(m)) = served.heard else {
                failed = failed.saturating_add(1);
                if failed > TRIES {
                    return None;
                }
                served = ipc::recv(&k, serving.endpoint, reply, FOREVER);
                continue;
            };
            failed = 0;
            let answer = log.handle(&Request::of(&k, &m), counter());
            let answer = Message {
                label: answer.label,
                words: answer.words(),
                caps: &[],
            };
            served = ipc::reply_recv(&k, reply, serving.endpoint, &answer, FOREVER).ok()?;
        }
    }
}
