//! A cell of the supervisor's boot test (`columen_supervisor::trial`):
//! which of them it is, what it was given says. It is started, stops or
//! is done, and tells the witness what it saw.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, Error as Status, FOREVER};
    use columen_devices::client::{Devices, No as NoDevice, Piece};
    use columen_log::calls::{Severity, MOST_TEXT};
    use columen_log::client::{No, Reads, Says};
    use columen_rt::arch::own::{counter, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Started};
    use columen_rt::{Error, Gate};
    use columen_scheduler::client::Way;
    use columen_scheduler::Class;
    use columen_supervisor::calls::{DONE, HEARD, READY};
    use columen_supervisor::trial::*;

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    fn main(started: Started) -> ! {
        let _ = run(&started);
        // Whoever has nothing to do any more has stopped.
        stop()
    }

    /// A call of these words: the answer's first ones.
    fn call<G: Gate>(
        k: &Kernel<'_, G>,
        service: Service,
        label: u16,
        words: &[u64],
    ) -> Result<[u64; 6], Error> {
        let until = counter().saturating_add(service.patience);
        let say = Message {
            label,
            words,
            caps: &[],
        };
        ipc::call(k, service.way, &say, until).map(|answer| answer.first)
    }

    /// A Reply object, from the memory a server is given.
    fn reply<G: Gate>(
        k: &Kernel<'_, G>,
        started: &Started,
        slots: &mut Slots<1>,
    ) -> Option<Cap<Reply>> {
        let memory: Untypeds = Untypeds::of_record(&started.record, Given::Memory)?;
        memory.make(k, slots, 0).ok()
    }

    fn run(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let to = |number| Service::of_record(record, number);
        let own = |role: &u32| to(WITNESS.saturating_add(*role)).is_some();
        let role = (0..).take(ROLES).find(own);

        // What it takes is said before anything can come.
        let serving = Serving::of_record(record, &mut slots);
        if let Some(serving) = &serving {
            serving.say(started.buffer).ok()?;
        }
        let parent_hears = |label| {
            let answer = ipc::call(&k, parent, &Message::empty(label), FOREVER).ok()?;
            let [epoch, ..] = answer.first;
            (answer.label == HEARD).then_some(epoch)
        };
        let Some(role) = role else {
            let reply = reply(&k, started, &mut slots)?;
            parent_hears(READY)?;
            witness(&k, serving?.endpoint, reply);
        };
        let witness = to(WITNESS.saturating_add(role))?;
        let log = to(TO_LOG);
        let patient = counter().saturating_add(witness.patience);
        // Whoever may only say lines is told no. Until the log is there
        // to say so, it waits: no line is to be lost for that.
        let refused = log.map(|log| {
            let reads = Reads(log);
            let read = reads.read(&k, (0, 0), patient).err();
            let bounds = reads.bounds(&k, 0, patient).err();
            u64::from((read, bounds) == (Some(No::Refused), Some(No::Refused)))
        });
        // What is said to the log leaves what a server takes as it was.
        if let Some(serving) = &serving {
            serving.say(started.buffer).ok()?;
        }
        let serves = serving.as_ref().map(|serving| serving.endpoint);
        let mut says = Says::new(log, serving);
        let tell = |[a, b, c, d]: [u64; 4]| {
            let words = [u64::from(role), a, b, c, d];
            call(&k, witness, TELL, &words).ok()
        };
        // On its reserve, which is all it has once it is ready, it could
        // not call the witness, which has no more either.
        if role == NEVER {
            tell([0; 4])?;
        }
        let epoch = parent_hears(READY)?;
        let note = |code| (Severity::Note, code);
        match role {
            ASKS => {
                let store = to(TO_STORE)?;
                let (mut fine, mut odd, mut last) = (0u64, 0u64, 0u64);
                loop {
                    match call(&k, store, ASK, &[]) {
                        // One is never served by an older one than before.
                        Ok([now, ..]) if now >= last => {
                            last = now;
                            fine = fine.saturating_add(1);
                        }
                        _ => odd = odd.saturating_add(1),
                    }
                    if fine.checked_rem(64) == Some(1) {
                        says.say(&k, counter, note(fine), "I was served");
                    }
                    tell([fine, odd, last, epoch])?;
                }
            }
            BREAKS => {
                let store = to(TO_STORE)?;
                let (mut let_go, mut others) = (0u64, 0u64);
                // With an end if it is never cut off.
                while let_go.saturating_add(others) < 10 {
                    match call(&k, store, STOP, &[]) {
                        Err(Error::Kernel(Status::PeerGone)) => {
                            let_go = let_go.saturating_add(1);
                        }
                        Err(Error::Kernel(Status::EmptySlot)) => break,
                        _ => others = others.saturating_add(1),
                    }
                }
                tell([let_go, epoch, others, 0])?;
                parent_hears(DONE)?;
            }
            STORE => {
                let reply = reply(&k, started, &mut slots)?;
                store(&k, (serves?, reply), says, epoch);
            }
            WRITES => {
                let text = [b'w'; MOST_TEXT];
                let text = core::str::from_utf8(&text).ok()?;
                for n in 0..LINES {
                    says.say(&k, counter, note(n), text);
                }
                tell([refused?, epoch, 0, 0])?;
                parent_hears(DONE)?;
            }
            // It never comes to hear anybody.
            NEVER => {}
            HOPES => {
                let never = to(TO_NEVER)?;
                let (mut answers, mut others) = (0u64, 0u64);
                loop {
                    match call(&k, never, ASK, &[]) {
                        Ok(_) => answers = answers.saturating_add(1),
                        Err(Error::Kernel(Status::EmptySlot)) => break,
                        Err(_) => others = others.saturating_add(1),
                    }
                }
                tell([answers, others, 1, 0])?;
                parent_hears(DONE)?;
            }
            LOUD => {
                tell([epoch, 0, 0, 0])?;
                parent_hears(READY)?;
                // It was answered, which it must not be.
                tell([epoch, 1, 0, 0])?;
            }
            HOLDS => {
                let to_scheduler = to(columen_supervisor::plan::TO_SCHEDULER)?;
                let way = Way(to_scheduler.way);
                let into = slots.take()?.1;
                // A slice of 2 milliseconds: the time it runs on has the
                // number 1.
                let ask = |number, into, counts| {
                    let words = (counts, counts);
                    way.time(&k, (number, Class::Shared), words, None, into, FOREVER)
                };
                let slice = witness.patience.checked_div(PATIENCE_SLICES)?;
                let given = ask(2, into, slice).is_ok();
                let into = slots.take()?.1;
                let more = ask(3, into, slice).is_ok();
                tell([u64::from(given), u64::from(more), 0, 0])?;
                parent_hears(DONE)?;
            }
            DRIVES => {
                let devices = Devices(to(TO_DEVICES)?);
                let device = devices.claim(&k, counter()).ok()?;
                let first = devices.config(&k, 0, counter());
                let beyond = devices.config(&k, 0x1000, counter());
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let space = started.own_space()?;
                let into = slots.take()?.1;
                let piece = devices.registers(&k, 0, into, counter()).ok()?;
                let (value, bad, registers) = computes(space, &memory, &mut slots, piece)?;
                // It has one piece of registers and no more.
                let into = slots.take()?.1;
                let more = devices.registers(&k, 1, into, counter()).err();
                let all = [beyond.err(), more].map(|e| e == Some(NoDevice::Refused));
                let ways = (devices, &memory, device.interrupts);
                let hears = hears(&k, ways, &mut slots, &registers).is_some();
                // Else the two entries that name it by its place try nothing.
                let known = PLACES.iter().any(|p| p.raw()[2] == device.place);
                let odd = u64::from(all != [true; 2] || bad || !known || !hears);
                tell([device.ids, first.ok()?.into(), odd, value])?;
                // It has its device until it is ended.
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                loop {
                    let _ = ipc::recv(&k, nobody, reply, FOREVER);
                }
            }
            LOOKS => {
                let devices = Devices(to(TO_DEVICES)?);
                let device = devices.claim(&k, counter()).err();
                let word = devices.config(&k, 0, counter()).err();
                let refused = (device, word) == (Some(NoDevice::Refused), Some(NoDevice::Refused));
                tell([u64::from(refused), epoch, 0, 0])?;
                parent_hears(DONE)?;
            }
            LACKS => {
                tell([epoch, 0, 0, 0])?;
            }
            _ => {}
        }
        None
    }

    /// Have the device for lessons compute something. The answer: what it
    /// computed, and above bit 32 what was in its first register that can
    /// be written, before this wrote there; and whether something was
    /// wrong.
    fn computes(
        mut space: OwnSpace<'_>,
        memory: &Untypeds,
        slots: &mut Slots<1>,
        piece: Piece,
    ) -> Option<(u64, bool, Mapped)> {
        /// It gives back every bit of what is written there turned round.
        const LIVES: usize = 4;
        /// Computes the product of the numbers up to the one written.
        const PRODUCT: usize = 8;
        /// The lowest bit is set while it computes.
        const STATUS: usize = 0x20;
        const WORD: u32 = 0x5a5a_1234;
        let mapped = space.map(memory, slots, piece.frame, piece.bits, Access::Write);
        let registers = mapped.ok()?;
        let before = registers.read32(LIVES)?;
        registers.write32(LIVES, WORD)?;
        let lives = registers.read32(LIVES)? == !WORD && before != !WORD;
        registers.write32(PRODUCT, PRODUCT_OF)?;
        for _ in 0..10_000_000u32 {
            if registers.read32(STATUS)? & 1 == 0 {
                break;
            }
        }
        let product = registers.read32(PRODUCT)?;
        let whole = (piece.range, piece.from) == (0, 0);
        let value = u64::from(before) << 32 | u64::from(product);
        Some((value, !lives || !whole, registers))
    }

    /// Have the device for lessons interrupt, and hear it: twice, since the
    /// second comes only if the first was answered. And no more interrupts
    /// than there are for it.
    fn hears<G: Gate>(
        k: &Kernel<'_, G>,
        (devices, memory, has): (Devices, &Untypeds, u64),
        slots: &mut Slots<1>,
        registers: &Mapped,
    ) -> Option<()> {
        /// Why it interrupts; a write to the next raises one for these
        /// reasons, and to the last one takes them away.
        const WHY: usize = 0x24;
        const RAISE: usize = 0x60;
        const DOWN: usize = 0x64;
        let bell: Cap<Notification> = memory.make(k, slots, 0).ok()?;
        let into = slots.take()?.1;
        let handler = devices.interrupt(k, 0, into, counter()).ok()?;
        handler.set_notification(k, bell).ok()?;
        for why in [0x11, 0x2400] {
            registers.write32(RAISE, why)?;
            let mut looks = 0u32;
            // A notification is a hint: the device says what it is.
            while registers.read32(WHY)? != why || looks == 0 {
                let until = counter().saturating_add(devices.0.patience);
                ipc::wait(k, bell, until).ok()?;
                looks = looks.checked_add(1).filter(|looks| *looks < 8)?;
            }
            registers.write32(DOWN, why)?;
            if registers.read32(WHY)? != 0 {
                return None;
            }
            handler.ack(k).ok()?;
        }
        let beyond = has.min(columen_supervisor::trial::INTERRUPTS.into());
        let into = slots.take()?.1;
        let more = devices.interrupt(k, u8::try_from(beyond).ok()?, into, counter());
        (more.err() == Some(NoDevice::Refused)).then_some(())
    }

    /// Serve, or stop with the caller waiting, as each asks.
    fn store<G: Gate>(
        k: &Kernel<'_, G>,
        (at, reply): (Cap<Endpoint>, Cap<Reply>),
        mut says: Says,
        epoch: u64,
    ) -> ! {
        let mut served = ipc::recv(k, at, reply, FOREVER);
        loop {
            match served.heard {
                Ok(Heard::Message(m)) if m.label == ASK => {
                    let answer = Message {
                        label: 0,
                        words: &[epoch],
                        caps: &[],
                    };
                    match ipc::reply_recv(k, reply, at, &answer, FOREVER) {
                        Ok(next) => served = next,
                        Err(_) => stop(),
                    }
                }
                Ok(Heard::Message(m)) if m.label == STOP => {
                    // On the time of whoever told it to.
                    says.say(k, counter, (Severity::Error, epoch), LAST_WORDS);
                    stop()
                }
                _ => served = ipc::recv(k, at, reply, FOREVER),
            }
        }
    }

    /// Keep what each says, and tell whoever asks.
    fn witness<G: Gate>(k: &Kernel<'_, G>, at: Cap<Endpoint>, reply: Cap<Reply>) -> ! {
        let mut table = [[0u64; 6]; ROLES];
        let mut served = ipc::recv(k, at, reply, FOREVER);
        loop {
            let mut answer = [0u64; 6];
            if let Ok(Heard::Message(m)) = served.heard {
                let [role, a, b, c, d, _] = m.first;
                let role = usize::try_from(role).unwrap_or(usize::MAX);
                match (m.label, table.get_mut(role)) {
                    (TELL, Some(row)) => {
                        let [_, times, ..] = *row;
                        *row = [m.badge, times.saturating_add(1), a, b, c, d];
                    }
                    (LOOK, Some(row)) => answer = *row,
                    _ => {}
                }
                let answer = Message {
                    label: 0,
                    words: &answer,
                    caps: &[],
                };
                match ipc::reply_recv(k, reply, at, &answer, FOREVER) {
                    Ok(next) => served = next,
                    Err(_) => stop(),
                }
            } else {
                served = ipc::recv(k, at, reply, FOREVER);
            }
        }
    }
}
