//! The device manager's program: it opens the device box, looks at what
//! is there, and serves the supervisor and the drivers for ever, on their
//! time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::boot::{Config, Function};
    use columen_abi::{Access, SlotAddr, FOREVER};
    use columen_devices::contents::{Contents, CONTENTS, PAGES_BITS};
    use columen_devices::{is_one_of, pieces, Counts, Found, Manager, Request, Space};
    use columen_devices::{PAGE_BITS, ROWS};
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_rt::arch::x86_64::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Frame, Kernel, Reply, Untyped};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Started};
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: the box is taken back, and the next one has it.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// The words that account for its CNode's slots, 1024 at most.
    const WORDS: usize = 16;

    static FOUND: Rows<Found, ROWS> = Rows::new();
    static BUSES: Rows<Option<Bus>, ROWS> = Rows::new();
    static FUNCTIONS: Rows<Function, ROWS> = Rows::new();

    /// The number it knows the log by.
    const TO_LOG: u32 = 1;
    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;

    /// The pages of some functions in a row.
    #[derive(Clone, Copy)]
    struct Bus {
        segment: u16,
        first: u16,
        at: Mapped,
    }

    /// Every piece that has a function in it.
    struct Buses(&'static [Option<Bus>]);

    impl Space for Buses {
        fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32> {
            let read = |bus: &Bus| {
                let n = number.checked_sub(bus.first)?;
                let here = usize::from(n).checked_shl(PAGE_BITS.into())?;
                // Beyond its end there is nothing.
                bus.at.read32(here.checked_add(at.into())?)
            };
            let mut buses = self.0.iter().flatten().filter(|b| b.segment == segment);
            buses.find_map(read)
        }
    }

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// What it makes objects from, and where it maps.
    struct Own<'a> {
        k: Kernel<'a, TrapPage>,
        memory: Untypeds,
        slots: Slots<WORDS>,
        space: OwnSpace<'a>,
        opened: SlotAddr,
    }

    impl Own<'_> {
        fn in_box(&self, slot: u32) -> Option<SlotAddr> {
            SlotAddr::within(self.opened.index(), slot)
        }

        fn map(&mut self, frame: Cap<Frame>, bits: u8) -> Option<Mapped> {
            let (memory, slots) = (&self.memory, &mut self.slots);
            let mapped = self.space.map(memory, slots, frame, bits, Access::Read);
            mapped.ok()
        }

        /// Map the configuration space of these functions.
        fn buses(
            &mut self,
            configs: impl Iterator<Item = Config>,
            functions: &[Function],
            into: &mut [Option<Bus>],
        ) -> Option<()> {
            let mut places = into.iter_mut();
            for config in configs {
                let from: Cap<Untyped> = Cap::at(self.in_box(config.slot)?);
                let from = Untypeds::of(from, config.bits);
                let (bits, all) = pieces(&config, functions);
                for piece in all {
                    let frame = from.make(&self.k, &mut self.slots, bits).ok()?;
                    if piece.used {
                        *places.next()? = Some(Bus {
                            segment: config.segment,
                            first: piece.first,
                            at: self.map(frame, bits)?,
                        });
                    }
                }
            }
            Some(())
        }

        /// Look at what is in the box. Nothing if there is more than can
        /// be looked after, or it can't be reached.
        fn open(&mut self) -> Option<Manager<'static, Buses>> {
            let pages = Cap::at(self.in_box(CONTENTS)?);
            let pages = self.map(pages, PAGES_BITS)?;
            let word = |n: usize| {
                let at = n.checked_mul(8)?;
                let (low, high) = (pages.read32(at)?, pages.read32(at.checked_add(4)?)?);
                Some(u64::from(high) << 32 | u64::from(low))
            };
            let contents = Contents::read(|n| word(n).unwrap_or(0))?;
            let nobody = Function {
                segment: 0,
                number: 0,
                group: None,
            };
            let functions = FUNCTIONS.take(nobody)?;
            let mut count = 0usize;
            for (to, from) in functions.iter_mut().zip(contents.functions()) {
                *to = from;
                count = count.saturating_add(1);
            }
            let functions = functions.get(..count)?;
            let buses = BUSES.take(None)?;
            self.buses(contents.configs(), functions, buses)?;
            let there = |of: &_| is_one_of(contents.devices(), of);
            let all = functions.iter().copied();
            Manager::over(Buses(buses), all, there, FOUND.take(Found::NONE)?)
        }
    }

    /// Say what there is: it is the one that knows.
    fn say(k: &Kernel<'_, TrapPage>, says: &mut Says, counts: Option<Counts>) {
        let Some(Counts {
            functions,
            bad,
            given,
        }) = counts
        else {
            let what = (Severity::Error, 0);
            return says.say(k, counter, what, "no device can be looked after");
        };
        let what = (Severity::Note, functions);
        says.say(k, counter, what, "functions there are");
        says.say(k, counter, (Severity::Note, given), "of them for drivers");
        if bad != 0 {
            let what = (Severity::Error, bad);
            says.say(k, counter, what, "of them can't be made out");
        }
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        let mut own = Own {
            k,
            memory,
            slots,
            space: started.own_space()?,
            opened: record.given(Given::DeviceBox)?.0,
        };
        let manager = own.open();
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);
        say(&k, &mut says, manager.as_ref().map(Manager::counts));
        let mut manager = match manager {
            Some(manager) => manager,
            // Every device is one that is not there.
            None => Manager::none(Buses(&[])),
        };

        // Its last call: from here on it has time only from who asks.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        if answer.label != HEARD {
            return None;
        }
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
            let answer = manager.handle(&Request {
                badge: m.badge,
                label: m.label,
                count: m.words,
                words: m.first,
            });
            let answer = Message {
                label: answer.label,
                words: answer.words(),
                caps: &[],
            };
            served = ipc::reply_recv(&k, reply, serving.endpoint, &answer, FOREVER).ok()?;
        }
    }
}
