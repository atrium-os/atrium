//! The disk driver's program: it has one virtio block device on PCI, by
//! the device manager's leave, and serves its sectors on its clients' time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, FOREVER};
    use columen_devices::client::{Devices, No};
    use columen_devices::reach::Reach;
    use columen_disk::areas::Areas;
    use columen_disk::block::{Buffer, Buffers, Requests};
    use columen_disk::calls::{TO_DEVICES, TO_LOG};
    use columen_disk::driver::{Disk, Machine};
    use columen_disk::pci::{Device, Lacks, Places, Registers};
    use columen_disk::queue::Queue;
    use columen_disk::service::{handle, Clients, Request, With, MOST_SHARED, ROOM};
    use columen_disk::Wrong;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_rt::arch::own::{counter, order, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, IrqHandler, Kernel, Notification, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Shared, Started};
    use columen_supervisor::calls::{DONE, HEARD, READY};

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
    /// How many pieces of registers it looks at, and has mapped at most.
    const PIECES: u64 = 32;
    const MAPPED: usize = 8;

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // Whoever comes here has nothing more to serve.
        stop()
    }

    /// A piece of the device's registers.
    #[derive(Clone, Copy)]
    struct Piece {
        range: u8,
        from: u64,
        at: Mapped,
    }

    /// The device's registers, as far as there are any for a driver.
    struct Pieces([Option<Piece>; MAPPED]);

    impl Pieces {
        /// Do this in the piece that has this place.
        fn at<T>(
            &self,
            (range, at): (u8, u32),
            mut does: impl FnMut(&Mapped, usize) -> Option<T>,
        ) -> Option<T> {
            self.0.iter().flatten().find_map(|piece| {
                let inside = u64::from(at).checked_sub(piece.from)?;
                let inside = usize::try_from(inside).ok()?;
                (piece.range == range).then(|| does(&piece.at, inside))?
            })
        }
    }

    impl Registers for Pieces {
        fn read8(&self, range: u8, at: u32) -> Option<u8> {
            self.at((range, at), Mapped::read8)
        }
        fn read16(&self, range: u8, at: u32) -> Option<u16> {
            self.at((range, at), Mapped::read16)
        }
        fn read32(&self, range: u8, at: u32) -> Option<u32> {
            self.at((range, at), Mapped::read32)
        }
        fn write8(&self, range: u8, at: u32, value: u8) -> Option<()> {
            self.at((range, at), |piece, at| piece.write8(at, value))
        }
        fn write16(&self, range: u8, at: u32, value: u16) -> Option<()> {
            self.at((range, at), |piece, at| piece.write16(at, value))
        }
        fn write32(&self, range: u8, at: u32, value: u32) -> Option<()> {
            self.at((range, at), |piece, at| piece.write32(at, value))
        }
    }

    /// The device's interrupt, and the time.
    struct Waits<'a> {
        k: Own<'a>,
        bell: Cap<Notification>,
        handler: Cap<IrqHandler>,
        /// How long the device may take over one request, in counts of the
        /// time counter: as long as whoever manages the devices may take
        /// over an answer. The plan says it, and that the disk's clients
        /// wait longer.
        patience: u64,
        until: u64,
    }

    impl Machine for Waits<'_> {
        fn order(&self) {
            order();
        }

        fn begins(&mut self) {
            self.until = counter().saturating_add(self.patience);
        }

        fn waits(&mut self) -> bool {
            let heard = ipc::wait(&self.k, self.bell, self.until).is_ok();
            // Before the ring is looked at: what comes after that is
            // heard then.
            heard && self.handler.ack(&self.k).is_ok() && counter() < self.until
        }
    }

    /// Why there is no disk to serve.
    enum Without {
        /// The device lacks something, and the next driver will find the
        /// same.
        Lacks(Lacks),
        /// Something else went wrong.
        Fails,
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

    type Whole<'a> = Disk<Pieces, Mapped, Waits<'a>>;

    impl<'a> Has<'a> {
        /// The registers that are needed.
        fn pieces(&mut self, devices: Devices, places: &Places) -> Option<Pieces> {
            let mut pieces = [None; MAPPED];
            let mut to = pieces.iter_mut();
            for n in 0..PIECES {
                let into = self.slots.take()?.1;
                let piece = match devices.registers(&self.k, n, into, counter()) {
                    Ok(piece) => piece,
                    Err(No::Refused) => return Some(Pieces(pieces)),
                    Err(No::Call(_)) => return None,
                };
                let range = u8::try_from(piece.range).ok()?;
                if !places.needs(range) {
                    continue;
                }
                let (memory, slots) = (&self.memory, &mut self.slots);
                let write = Access::Write;
                let at = self
                    .space
                    .map(memory, slots, piece.frame, piece.bits, write);
                *to.next()? = Some(Piece {
                    range,
                    from: piece.from,
                    at: at.ok()?,
                });
            }
            // There may be more, which it does without.
            Some(Pieces(pieces))
        }

        /// A page that the device may read, or write too.
        fn buffer(&mut self, reach: &mut Reach, device: Access) -> Option<Buffer<Mapped>> {
            let with = (&mut self.space, &self.memory, &mut self.slots);
            let buffer = reach.buffer(&self.k, with, 12, device).ok()?;
            Some(Buffer {
                here: buffer.mapped,
                there: buffer.at,
            })
        }

        /// Begin the device, which is at rest. It reaches what is shared
        /// with the clients from here on, and this program never does.
        fn disk(
            &mut self,
            devices: Devices,
            shared: [Option<Shared>; MOST_SHARED],
        ) -> Result<Whole<'a>, Without> {
            let k = self.k;
            let fails = Without::Fails;
            devices.claim(&k, counter()).map_err(|_| Without::Fails)?;
            let registers_at = Places::find(|at| devices.config(&k, at, counter()).ok());
            let registers_at = registers_at.ok_or(Lacks::Registers)?;
            let registers = self.pieces(devices, &registers_at).ok_or(fails)?;

            let bell = self.memory.make(&k, &mut self.slots, 0);
            let bell: Cap<Notification> = bell.map_err(|_| Without::Fails)?;
            let into = self.slots.take().ok_or(Without::Fails)?.1;
            let handler = match devices.interrupt(&k, 0, into, counter()) {
                Err(No::Refused) => return Err(Lacks::Interrupt.into()),
                handler => handler.map_err(|_| Without::Fails)?,
            };
            let set = handler.set_notification(&k, bell);
            set.map_err(|_| Without::Fails)?;

            let into = self.slots.take().ok_or(Without::Fails)?.1;
            let domain = devices.transfers(&k, into, counter());
            let domain = domain.map_err(|_| Without::Fails)?;
            let reach = Reach::over(&k, (&self.memory, &mut self.slots), domain);
            let mut reach = reach.map_err(|_| Without::Fails)?;
            let mut buffer = |device| self.buffer(&mut reach, device).ok_or(Without::Fails);
            let buffers = Buffers {
                orders: buffer(Access::Read)?,
                out: buffer(Access::Read)?,
                answers: buffer(Access::Write)?,
                into: buffer(Access::Write)?,
            };
            let mut places = [None; MOST_SHARED];
            for (place, shared) in places.iter_mut().zip(shared) {
                if let Some(shared) = shared {
                    let at = reach.shared(&k, &self.memory, shared);
                    *place = Some(at.map_err(|_| Without::Fails)?);
                }
            }
            let reaches = Queue::places(buffers.orders.there, buffers.answers.there);
            let reaches = reaches.ok_or(Without::Fails)?;
            let (device, queue, is) = Device::begin(registers, registers_at, reaches)?;
            Ok(Disk {
                refused: false,
                device,
                requests: Requests::new(queue, buffers, places),
                is,
                machine: Waits {
                    k,
                    bell,
                    handler,
                    patience: devices.0.patience,
                    until: 0,
                },
            })
        }
    }

    /// What it lacks, for whoever reads the log.
    const fn why(lacks: Lacks) -> &'static str {
        match lacks {
            Lacks::Registers => "the disk's registers are not where it says",
            Lacks::Reset => "the disk does not come to rest",
            Lacks::Version => "the disk is of an older version",
            Lacks::Guard => "the disk does not go through the IOMMU",
            Lacks::Features => "the disk does not take what it offered",
            Lacks::Queue => "the disk has no queue that will do",
            Lacks::Interrupt => "the disk takes no interrupt",
            Lacks::Blocks => "the disk's blocks are larger than 512 bytes",
            Lacks::Changes => "the disk has another size each time",
        }
    }

    /// How it came to the end, likewise.
    const fn how(wrong: Wrong) -> &'static str {
        match wrong {
            Wrong::Failed => "the disk failed",
            Wrong::Broken => "the disk said what can't be",
            Wrong::Late => "the disk did not answer in time",
            Wrong::Lost => "the disk asks for a reset",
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
        let mut clients = Clients {
            epoch: 0,
            with: [None; MOST_SHARED],
            areas: Areas::NONE,
        };
        let mut shared = [None; MOST_SHARED];
        for (n, (entry, with)) in (0..).zip(Shared::with_clients(record)) {
            // More than it has places for: the plan is wrong.
            *shared.get_mut(n)? = Some(with);
            *clients.with.get_mut(n)? = Some(With {
                entry: usize::try_from(entry).ok()?,
                bytes: 1u64.checked_shl(with.bits.into())?,
            });
        }
        let mut disk = match has.disk(devices, shared) {
            Ok(disk) => disk,
            Err(Without::Lacks(lacks)) => {
                // To begin again would change nothing.
                says.say(&k, counter, (Severity::Error, 0), why(lacks));
                let _ = ipc::call(&k, parent, &Message::empty(DONE), FOREVER);
                return None;
            }
            Err(Without::Fails) => return None,
        };
        says.say(&k, counter, (Severity::Note, disk.is.sectors), "sectors");

        // Its last call: from here on it has time only from who asks.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        [clients.epoch, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        serving.say(started.buffer).ok()?;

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
            for (n, word) in room.iter_mut().enumerate() {
                *word = m.word(&k, n).unwrap_or(0);
            }
            let request = Request {
                badge: m.badge,
                label: m.label,
                count: m.words.into(),
            };
            let answer = handle(&mut disk, &mut clients, request, &mut room);
            if let Some(wrong) = answer.ends {
                // Whoever asked waits still, and the supervisor sees who.
                let what = (Severity::Error, clients.epoch);
                says.say(&k, counter, what, how(wrong));
                return None;
            }
            let answer = Message {
                label: answer.label,
                words: room.get(..answer.count)?,
                caps: &[],
            };
            served = ipc::reply_recv(&k, reply, serving.endpoint, &answer, FOREVER).ok()?;
        }
    }
}
