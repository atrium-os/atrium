//! A cell of the supervisor's boot test (`columen_supervisor::trial`):
//! which of them it is, what it was given says. It is started, stops or
//! is done, and tells the witness what it saw.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Error as Status, FOREVER};
    use columen_devices::client::{Devices, No as NoDevice};
    use columen_log::calls::{Severity, MOST_TEXT};
    use columen_log::client::{No, Reads, Says};
    use columen_rt::arch::own::{counter, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Service, Serving, Started};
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
                let device = devices.claim(&k, counter());
                let first = devices.config(&k, 0, counter());
                let beyond = devices.config(&k, 0x1000, counter());
                let odd = u64::from(beyond != Err(NoDevice::Refused));
                tell([device.ok()?.ids, first.ok()?.into(), odd, epoch])?;
                // It has its device until it is ended.
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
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
