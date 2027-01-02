//! The network driver's program: it has one virtio network card on PCI, by
//! the device manager's leave, and carries its one client's frames on that
//! one's time. The client hears the card's interrupt itself.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, Rights, Transfer, FOREVER};
    use columen_devices::client::{Devices, No};
    use columen_devices::reach::Reach;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_net::calls::{ROOM, TO_DEVICES, TO_LOG};
    use columen_net::card::{Buffers, Card, Machine};
    use columen_net::service::{handle, Request, Slots as Shares};
    use columen_net::Wrong;
    use columen_rt::arch::own::{counter, order, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, IrqHandler, Kernel, Notification, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Shared, Started};
    use columen_supervisor::calls::{DONE, HEARD, READY};
    use columen_virtio::pci::{Lacks, Places};
    use columen_virtio::pieces::Pieces;
    use columen_virtio::Buffer;

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: the device is taken back and brought to rest, and the next one
    /// has it.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // Whoever comes here has nothing more to serve.
        stop()
    }

    /// The card's interrupt, and the time.
    struct Waits<'a> {
        k: Own<'a>,
        handler: Cap<IrqHandler>,
        /// How long the card may take to send a frame, in counts of the
        /// time counter: as long as whoever manages the devices may take
        /// over an answer.
        patience: u64,
    }

    impl Machine for Waits<'_> {
        fn order(&self) {
            order();
        }

        fn heard(&mut self) -> Option<()> {
            self.handler.ack(&self.k).ok().map(drop)
        }

        fn now(&self) -> u64 {
            counter()
        }

        fn patience(&self) -> u64 {
            self.patience
        }
    }

    /// Why there is no card to serve.
    enum Without {
        /// The device lacks something, and the next driver will find the
        /// same.
        Lacks(Lacks),
        /// Something else went wrong: what was not to be had.
        Fails(&'static str),
    }

    impl From<Lacks> for Without {
        fn from(lacks: Lacks) -> Without {
            Without::Lacks(lacks)
        }
    }

    /// What it makes objects from, and where it maps.
    struct Has<'a> {
        k: Own<'a>,
        memory: Untypeds,
        slots: Slots<1>,
        space: OwnSpace<'a>,
    }

    /// The card, and what its interrupt rings.
    type Whole<'a> = (Card<Pieces, Mapped, Waits<'a>>, Cap<Notification>);

    impl<'a> Has<'a> {
        /// A page that the device may read, or write too.
        fn buffer(&mut self, reach: &mut Reach, device: Access) -> Option<Buffer<Mapped>> {
            let with = (&mut self.space, &self.memory, &mut self.slots);
            let buffer = reach.buffer(&self.k, with, 12, device).ok()?;
            Some(Buffer {
                here: buffer.mapped,
                there: buffer.at,
            })
        }

        /// Begin the card, which is at rest. It reaches what is shared with
        /// the client from here on, and this program never does. Its
        /// interrupt rings what the client listens to, if there is that.
        fn card(
            &mut self,
            devices: Devices,
            (shared, rings): (Shared, Option<Cap<Notification>>),
        ) -> Result<Whole<'a>, Without> {
            let k = self.k;
            let fails = Without::Fails;
            let claimed = devices.claim(&k, counter());
            claimed.map_err(|_| fails("no claim on the card"))?;
            let registers_at = Places::find(|at| devices.config(&k, at, counter()).ok());
            let registers_at = registers_at.ok_or(Lacks::Registers)?;
            let with = (&mut self.space, &self.memory, &mut self.slots);
            let registers = Pieces::of(&k, with, devices, &registers_at);
            let registers = registers.ok_or(fails("no registers of the card"))?;

            let bell: Cap<Notification> = match rings {
                Some(given) => given,
                None => {
                    let made = self.memory.make(&k, &mut self.slots, 0);
                    made.map_err(|_| fails("no notification"))?
                }
            };
            let into = self.slots.take().ok_or(fails("no slot"))?.1;
            let handler = match devices.interrupt(&k, 0, into, counter()) {
                Err(No::Refused) => return Err(Lacks::Interrupt.into()),
                handler => handler.map_err(|_| fails("no interrupt"))?,
            };
            let set = handler.set_notification(&k, bell);
            set.map_err(|_| fails("no interrupt"))?;

            let into = self.slots.take().ok_or(fails("no slot"))?.1;
            let domain = devices.transfers(&k, into, counter());
            let domain = domain.map_err(|_| fails("no domain"))?;
            let reach = Reach::over(&k, (&self.memory, &mut self.slots), domain);
            let mut reach = reach.map_err(|_| fails("no slots for the domain"))?;
            let mut buffer = |device| self.buffer(&mut reach, device).ok_or(fails("no buffer"));
            let reads = [buffer(Access::Read)?, buffer(Access::Read)?];
            let writes = [buffer(Access::Write)?, buffer(Access::Write)?];
            let nought = buffer(Access::Read)?.there;
            let headers = buffer(Access::Write)?;
            let slots = reach.shared(&k, &self.memory, shared);
            let buffers = Buffers {
                orders: reads,
                answers: writes,
                nought,
                headers,
                slots: slots.map_err(|_| fails("the client's memory is not for the card"))?,
            };
            let machine = Waits {
                k,
                handler,
                patience: devices.0.patience,
            };
            let card = Card::begin(registers, registers_at, buffers, machine)?;
            Ok((card, bell))
        }
    }

    /// What it lacks, for whoever reads the log.
    const fn why(lacks: Lacks) -> &'static str {
        match lacks {
            Lacks::Registers => "the card's registers are not where it says",
            Lacks::Reset => "the card does not come to rest",
            Lacks::Version => "the card is of an older version",
            Lacks::Guard => "the card does not go through the IOMMU",
            Lacks::Features => "the card does not take what it offered",
            Lacks::Queue => "the card has no queues that will do",
            Lacks::Interrupt => "the card takes no interrupt",
            Lacks::Changes => "the card says another thing each time",
            Lacks::Address => "the card has no address of its own",
            Lacks::Frames => "the card's frames are too short",
            // No card is asked for these.
            Lacks::Blocks => "the card is none",
        }
    }

    /// How it came to the end, likewise.
    const fn how(wrong: Wrong) -> &'static str {
        match wrong {
            Wrong::Broken => "the card said what can't be",
            Wrong::Late => "the card did not send in time",
            Wrong::Lost => "the card asks for a reset",
        }
    }

    /// Nothing if it was not given what it needs, or the disk is broken;
    /// else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);
        let devices = Devices(Service::of_record(record, TO_DEVICES)?);
        let mut has = Has {
            k,
            memory,
            slots,
            space: started.own_space()?,
        };
        // One client, or the plan is wrong.
        let mut all = Shared::with_clients(record);
        let (entry, shared) = all.next().filter(|_| all.next().is_none())?;
        let bytes = 1u64.checked_shl(shared.bits.into())?;
        let mut slots = Shares::of(usize::try_from(entry).ok()?, bytes)?;
        // The client of the driver before this one may wait there, and hears
        // of this one by it.
        let rings = record.given(Given::Rings).map(|(at, _)| Cap::at(at));
        let (mut card, bell) = match has.card(devices, (shared, rings)) {
            Ok(card) => card,
            Err(Without::Lacks(lacks)) => {
                // To begin again would change nothing.
                says.say(&k, counter, (Severity::Error, 0), why(lacks));
                let _ = ipc::call(&k, parent, &Message::empty(DONE), FOREVER);
                return None;
            }
            Err(Without::Fails(what)) => {
                says.say(&k, counter, (Severity::Error, 0), what);
                return None;
            }
        };

        // Its last call: from here on it has time only from who asks.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        [slots.epoch, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        serving.say(started.buffer).ok()?;
        if let Some(rings) = rings {
            ipc::signal(&k, rings).ok()?;
        }

        // To wait there, and nothing else. This program never does. Who
        // listens to it has it already.
        let wakes = [(bell.slot(), Transfer::Copy(Rights::READ))];
        let mut room = [0; ROOM];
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
            for (n, word) in room.iter_mut().enumerate().take(m.words.into()) {
                *word = m.word(&k, n).unwrap_or(0);
            }
            let request = Request {
                badge: m.badge,
                label: m.label,
                count: m.words.into(),
            };
            let answer = handle(&mut card, &mut slots, request, &mut room);
            let message = Message {
                label: answer.label,
                words: room.get(..answer.count)?,
                caps: if answer.wakes && rings.is_none() {
                    &wakes
                } else {
                    &[]
                },
            };
            if let Some(wrong) = answer.ends {
                // Whoever asked did not do it, and is not to be taken for it.
                let what = (Severity::Error, slots.epoch);
                says.say(&k, counter, what, how(wrong));
                let now = counter();
                let _ = ipc::reply_recv(&k, reply, serving.endpoint, &message, now);
                return None;
            }
            served = ipc::reply_recv(&k, reply, serving.endpoint, &message, FOREVER).ok()?;
        }
    }
}
