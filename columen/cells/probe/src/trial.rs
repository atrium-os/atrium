//! A cell of the supervisor's boot test (`columen_supervisor::trial`):
//! which of them it is, what it was given says. It is started, stops or
//! is done, and tells the witness what it saw.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod asks;
#[cfg(target_os = "none")]
mod carries;
#[cfg(target_os = "none")]
mod changes;
#[cfg(target_os = "none")]
mod chats;
#[cfg(target_os = "none")]
mod lanes;
#[cfg(target_os = "none")]
mod placed;
#[cfg(target_os = "none")]
mod reads;
#[cfg(target_os = "none")]
mod speeds;

#[cfg(target_os = "none")]
mod program {
    use crate::asks::Asks;
    use crate::carries::Carries;
    use crate::changes::{tidies, Changes};
    use crate::chats::Chats;
    use crate::lanes::{Kind, Lane};
    use crate::placed::Placed;
    use crate::reads::Reads as ReadsFiles;
    use crate::speeds::{Speeds, Way as Goes};
    use columen_abi::{Access, Error as Status, FOREVER};
    use columen_devices::calls::WROTE;
    use columen_devices::client::{Devices, No as NoDevice, Piece};
    use columen_devices::reach::{Buffer, Reach};
    use columen_disk::client::{No as NoDisk, Sectors, Size, Wide};
    use columen_disk::{SECTOR, SECTOR_WORDS};
    use columen_log::calls::{Severity, MOST_TEXT};
    use columen_log::client::{No, Reads, Says};
    use columen_rt::arch::own::{counter, order, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Shared, Started, With};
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
                let words = [HOLDS.into(), given.into(), more.into(), 0, 0];
                call(&k, witness, TELL, &words).ok()?;
                let devices = Devices(to(TO_DEVICES)?);
                let device = devices.claim(&k, counter()).err();
                let word = devices.config(&k, 0, counter()).err();
                let no = (device, word) == (Some(NoDevice::Refused), Some(NoDevice::Refused));
                let words = [LOOKS.into(), no.into(), epoch, 0, 0];
                call(&k, witness, TELL, &words).ok()?;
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
            DRIVES => {
                let devices = Devices(to(TO_DEVICES)?);
                let device = devices.claim(&k, counter()).ok()?;
                let first = devices.config(&k, 0, counter());
                let beyond = devices.config(&k, 0x1000, counter());
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let mut space = started.own_space()?;
                let into = slots.take()?.1;
                let piece = devices.registers(&k, 0, into, counter()).ok()?;
                let (value, bad, registers) = computes(&mut space, &memory, &mut slots, piece)?;
                // It has one piece of registers and no more.
                let into = slots.take()?.1;
                let more = devices.registers(&k, 1, into, counter()).err();
                let all = [beyond.err(), more].map(|e| e == Some(NoDevice::Refused));
                let ways = (devices, &memory, device.interrupts);
                let hears = hears(&k, ways, &mut slots, &registers).is_some();
                // Else the two entries that name it by its place try nothing.
                let known = PLACES.iter().any(|p| p.raw()[2] == device.place);
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                let pause = |millis: u64| {
                    let all = devices.0.patience.saturating_mul(millis);
                    let ticks = all.checked_div(PATIENCE.into()).unwrap_or(0);
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(ticks));
                };
                let moves = Moves {
                    devices,
                    registers,
                    pause,
                };
                let with = (&mut space, &memory, &mut slots);
                let (went, last) = moves
                    .all(&k, with)
                    .map_or_else(|n| (n, None), |b| (0, Some(b)));
                let odd = u64::from(all != [true; 2] || bad || !known || !hears) | went << 8;
                tell([device.ids, first.ok()?.into(), odd, value])?;
                // It has its device until it is ended, which writes to its
                // memory meanwhile.
                loop {
                    if let Some(last) = last {
                        let _ = moves.start(LESSONS, last.at, TO_MEMORY);
                    }
                    (moves.pause)(150);
                }
            }
            BLOCKS => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                let disk = Sectors(to(TO_DISK)?);
                let shared = Shared::of_record(record, With::Service(TO_DISK))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let mapped = mapped.ok()?;
                // It is asked again for as long as the driver begins.
                let over = |_: u32| Wide::over(&k, disk, mapped, counter()).ok();
                let (_, wide) = (0..3).find_map(over)?;
                let blocks = Blocks { k, disk, wide };
                let to_read = Sectors(to(TO_DISK_TO_READ)?);
                let for_nothing = Sectors(to(TO_DISK_FOR_NOTHING)?);
                let (new, mut wrong) = match blocks.first(to_read, for_nothing) {
                    Ok(new) => (new, 0),
                    Err(wrong) => (false, wrong),
                };
                if wrong == 0 {
                    match blocks.wide() {
                        Ok([found, a, b, c]) => {
                            let words = [WIDE.into(), found, a, b, c];
                            call(&k, witness, TELL, &words).ok()?;
                        }
                        Err(is) => wrong = is,
                    }
                }
                if wrong == 0 {
                    let costs = blocks.costs().unwrap_or([0; 4]);
                    let [a, b, c, d] = costs;
                    call(&k, witness, TELL, &[COSTS.into(), a, b, c, d]).ok()?;
                }
                // Nothing is written to a disk that is not the one.
                let (mut at, mut lost) = (0, 0u64);
                loop {
                    if wrong == 0 {
                        match blocks.round() {
                            Ok(epoch) => at = epoch,
                            // The driver ended under way, or began again.
                            Err(0) => lost = lost.saturating_add(1),
                            Err(is) => wrong = is,
                        }
                    }
                    if at != 0 || wrong != 0 {
                        tell([at, lost, wrong, new.into()])?;
                    }
                    let pause = witness.patience.checked_div(100)?;
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(pause));
                }
            }
            PLACED => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                let shared = Shared::of_record(record, With::Service(TO_PLACES))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let mut volumes = [(); 2].map(|()| None);
                for (to_it, number) in volumes.iter_mut().zip(TO_VOLUMES) {
                    let shared = Shared::of_record(record, With::Service(number))?;
                    let (frame, bits) = (shared.frame, shared.bits);
                    let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                    *to_it = Some(Changes::new(k, to(number)?, mapped.ok()?));
                }
                let [Some(fat), Some(exfat)] = volumes else {
                    return None;
                };
                let way = |n| to(TO_PLACES.saturating_add(n));
                let ways = [way(0)?, way(1)?, way(2)?, way(3)?];
                let mut placed = Placed::new(k, ways, mapped.ok()?, [fat, exfat]);
                let (mut at, mut lost, mut wrong) = (0, 0u64, 0);
                loop {
                    if wrong == 0 {
                        match placed.round() {
                            Ok(epoch) => at = epoch,
                            // Somebody ended under way, or the places are
                            // not known yet.
                            Err(0) => lost = lost.saturating_add(1),
                            Err(is) => wrong = is,
                        }
                    }
                    if at != 0 || wrong != 0 {
                        tell([at, lost, wrong, placed.rounds()])?;
                    }
                    let pause = witness.patience.checked_div(100)?;
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(pause));
                }
            }
            CARRIES => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                quiet(&k, witness, (nobody, reply));
                let shared = Shared::of_record(record, With::Service(TO_NETWORK))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let inside = memory.make(&k, &mut slots, 4).ok()?;
                let mut it = Carries::new(k, to(TO_NETWORK)?, mapped.ok()?, inside);
                let (mut at, mut lost, mut wrong) = (0, 0u64, 0);
                let (mut said, mut woken) = (0u64, 0u64);
                // A batch in some 50 milliseconds.
                let apart = witness.patience.checked_div(300)?;
                loop {
                    if wrong == 0 {
                        let last = it.epoch();
                        match it.round(apart) {
                            Ok(()) if it.epoch() != last => {
                                (said, woken) = (it.counts.good, it.counts.woken);
                            }
                            Ok(()) => {}
                            // The driver ended under way, or is not there
                            // yet; but not for minutes.
                            Err(0) if lost < 4_000 => lost = lost.saturating_add(1),
                            Err(0) => wrong = 12,
                            Err(is) => wrong = is,
                        }
                    }
                    // Enough answers in this epoch, and it was woken more
                    // often than an interrupt rings that nobody answers.
                    let rang = it.counts.woken.saturating_sub(woken) >= 8;
                    let good = it.counts.good.saturating_sub(said);
                    if wrong == 0 && good >= 16 && it.counts.own != 0 && rang {
                        (said, woken) = (it.counts.good, it.counts.woken);
                        match it.link() {
                            Ok(()) => at = it.epoch(),
                            Err(is) => wrong = is,
                        }
                        if wrong == 0 {
                            let all = it.counts.own << 32 | it.counts.empty;
                            tell([at, lost, 0, all])?;
                        }
                    }
                    if wrong != 0 {
                        tell([at, lost, wrong, 0])?;
                    }
                    if wrong != 0 || it.epoch() == 0 {
                        let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(apart));
                    }
                }
            }
            QUIET | FLOODS => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let shared = Shared::of_record(record, With::Service(TO_FILTER))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let inside = memory.make(&k, &mut slots, 4).ok()?;
                let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
                let kind = if role == QUIET {
                    Kind::Quiet
                } else {
                    Kind::Floods
                };
                let way = to(TO_FILTER)?;
                let mut it = Lane::new(k, (kind, way), mapped.ok()?, inside);
                // A batch in some 50 milliseconds.
                let apart = witness.patience.checked_div(300)?;
                let (mut wrong, mut lost, mut next) = (0u64, 0u64, 0u64);
                loop {
                    if wrong == 0 {
                        match it.round(apart) {
                            Ok(()) => {}
                            // The filter ended under way, or is not there
                            // yet; but not for minutes.
                            Err(0) if lost < 4_000 => lost = lost.saturating_add(1),
                            Err(0) => wrong = 12,
                            Err(is) => wrong = is,
                        }
                    }
                    let now = counter();
                    if now >= next {
                        next = now.saturating_add(apart);
                        let c = it.counts;
                        tell([it.epoch(), c.good, wrong, it.blocks])?;
                        let more = [
                            u64::from(role.saturating_add(MORE_OF)),
                            c.worst,
                            c.flooded,
                            c.refused,
                            c.near,
                        ];
                        call(&k, witness, TELL, &more).ok()?;
                    }
                    if wrong != 0 || it.epoch() == 0 {
                        let _ = ipc::wait(&k, nobody, now.saturating_add(apart));
                    }
                }
            }
            PLAIN if option_env!("COLUMEN_SPEEDS").is_some() => {
                let second = witness.patience.checked_div(15)?;
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let shared = Shared::of_record(record, With::Service(TO_STACK))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let mapped = mapped.ok()?;
                let inside = memory.make(&k, &mut slots, 4).ok()?;
                let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
                let mut all = [0u64; 4];
                loop {
                    let it = Speeds::new(k, to(TO_STACK)?, mapped, inside);
                    if let Some(mut it) = it {
                        for (to, way) in all.iter_mut().zip([Goes::Out, Goes::In, Goes::Turns]) {
                            let until = counter().saturating_add(second);
                            let calls = it.calls;
                            let many = it.goes(way, until, second.checked_div(20)?);
                            // How many, and how many calls that took.
                            *to = many.unwrap_or(0) << 32 | it.calls.saturating_sub(calls);
                        }
                        let [_, _, _, rounds] = &mut all;
                        *rounds = rounds.saturating_add(1);
                        tell(all)?;
                    }
                    let _ = ipc::wait(&k, nobody, counter().saturating_add(second));
                }
            }
            CHATS | PLAIN | APART => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let shared = Shared::of_record(record, With::Service(TO_STACK))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let inside = memory.make(&k, &mut slots, 4).ok()?;
                let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
                let mut it = Chats::new(k, (role != PLAIN, to(TO_STACK)?), mapped.ok()?, inside);
                // A batch in some 50 milliseconds.
                let apart = witness.patience.checked_div(300)?;
                let (mut wrong, mut lost, mut next) = (0u64, 0u64, 0u64);
                loop {
                    if wrong == 0 {
                        match it.round(apart) {
                            Ok(()) => {}
                            // The stack ended under way, or is not there yet;
                            // but not for minutes.
                            Err(0) if lost < 4_000 => lost = lost.saturating_add(1),
                            Err(0) => wrong = 12,
                            Err(is) => wrong = is,
                        }
                    }
                    let now = counter();
                    if now >= next {
                        next = now.saturating_add(apart);
                        let c = it.counts;
                        let more = c.refused << 32 | c.closed << 16 | c.echoes & 0xffff;
                        tell([it.epoch(), c.good, wrong, more])?;
                    }
                    if wrong != 0 || it.epoch() == 0 {
                        let _ = ipc::wait(&k, nobody, now.saturating_add(apart));
                    }
                }
            }
            SEEKS => {
                // Fifteen seconds: see the plan.
                let second = witness.patience.checked_div(15)?;
                let apart = second.checked_div(8)?;
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
                let mut it = Asks::new(k, to(TO_NAMES)?, second);
                let (mut wrong, mut lost) = (0u64, 0u64);
                loop {
                    if wrong == 0 {
                        match it.round() {
                            Ok(()) => lost = 0,
                            // The cell ended under way, or is not there yet;
                            // but not for minutes.
                            Err(0) if lost < 1_000 => lost = lost.saturating_add(1),
                            Err(0) => wrong = 12,
                            Err(is) => wrong = is,
                        }
                    }
                    let c = it.counts;
                    let more = c.nobody << 32 | c.guessed << 16 | c.none & 0xffff;
                    tell([it.epoch, c.good, wrong, more])?;
                    let _ = ipc::wait(&k, nobody, counter().saturating_add(apart));
                }
            }
            READS => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                quiet(&k, witness, (nobody, reply));
                let shared = Shared::of_record(record, With::Service(TO_FILES))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let reads = ReadsFiles::new(k, to(TO_FILES)?, mapped.ok()?);
                let (mut fine, mut lost, mut wrong) = (0u64, 0u64, 0);
                loop {
                    if wrong == 0 {
                        match reads.round() {
                            Ok(()) => fine = fine.saturating_add(1),
                            // The store or the disk's driver ended under
                            // way, or it took too long.
                            Err(0) => lost = lost.saturating_add(1),
                            Err(is) => wrong = is,
                        }
                    }
                    if fine != 0 || wrong != 0 {
                        tell([fine, lost, wrong, 0])?;
                    }
                    let pause = witness.patience.checked_div(100)?;
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(pause));
                }
            }
            CHANGES => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                quiet(&k, witness, (nobody, reply));
                let shared = Shared::of_record(record, With::Service(TO_FILES))?;
                let mut space = started.own_space()?;
                let (frame, bits) = (shared.frame, shared.bits);
                let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
                let mut changes = Changes::new(k, to(TO_FILES)?, mapped.ok()?);
                let (mut rounds, mut lost, mut wrong) = (0u64, 0u64, 0);
                loop {
                    if wrong == 0 {
                        match changes.round() {
                            Ok(round) => rounds = round,
                            // As for whoever reads.
                            Err(0) => lost = lost.saturating_add(1),
                            Err(is) => wrong = is,
                        }
                    }
                    if rounds != 0 || wrong != 0 {
                        tell([rounds, lost, wrong, 0])?;
                    }
                    let pause = witness.patience.checked_div(100)?;
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(pause));
                }
            }
            TIDIES => {
                let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
                let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
                let nobody: Cap<Endpoint> = memory.make(&k, &mut slots, 0).ok()?;
                quiet(&k, witness, (nobody, reply));
                let (mut rounds, mut lost, mut wrong) = (0u64, 0u64, 0);
                let mut least = u64::MAX;
                loop {
                    let mut more = false;
                    if wrong == 0 {
                        match tidies(&k, to(TO_FILES)?) {
                            Ok(tended) => {
                                least = least.min(tended.room.unwrap_or(u64::MAX));
                                more = tended.more;
                                rounds = rounds.saturating_add(u64::from(!more));
                            }
                            Err(0) => lost = lost.saturating_add(1),
                            Err(is) => wrong = is,
                        }
                    }
                    if more {
                        continue;
                    }
                    tell([rounds, lost, wrong, least])?;
                    let pause = witness.patience.checked_div(50)?;
                    let _ = ipc::recv(&k, nobody, reply, counter().saturating_add(pause));
                }
            }
            LACKS => {
                tell([epoch, 0, 0, 0])?;
            }
            _ => {}
        }
        None
    }

    /// Whoever uses the disk.
    struct Blocks<'a, G: Gate> {
        k: Kernel<'a, G>,
        disk: Sectors,
        wide: Wide,
    }

    /// The last word of what is shared: how many instances of this cell
    /// were there before.
    const BEFORE: usize = (1 << SHARES) - 4;

    /// Which of the two these sectors are, all of them: as the script made
    /// them, or written.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Are {
        Made,
        Written,
    }

    /// The words of the sectors from `first` on.
    fn sectors<const N: usize>(first: u64, are: Are) -> [u64; N] {
        let each = u64::try_from(SECTOR_WORDS).unwrap_or(1);
        let mut n = 0u64;
        [(); N].map(|()| {
            let sector = n.checked_div(each).unwrap_or(0).saturating_add(first);
            let word = sector_word(sector, n.checked_rem(each).unwrap_or(0));
            n = n.saturating_add(1);
            if are == Are::Made {
                word
            } else {
                !word
            }
        })
    }

    impl<G: Gate> Blocks<'_, G> {
        /// Read `N` words from this sector on: the epoch, and which they
        /// are.
        fn read<const N: usize>(&self, first: u64) -> Result<(u64, Option<Are>), NoDisk> {
            let mut into = [0; N];
            let epoch = self.disk.read(&self.k, first, &mut into, counter())?;
            let is = |are: &Are| into == sectors::<N>(first, *are);
            Ok((epoch, [Are::Made, Are::Written].into_iter().find(is)))
        }

        /// What is only done once: whether the disk is the one, what it
        /// refuses, and what is written once. Whether nobody had written
        /// that before; or which of these was not so.
        fn first(&self, to_read: Sectors, for_nothing: Sectors) -> Result<bool, u64> {
            const LAST: u64 = SECTORS - 1;
            const THREE: usize = 3 * SECTOR_WORDS;
            let k = &self.k;
            let is = |good: bool, n: u64| if good { Ok(()) } else { Err(n) };
            // Before anything is written.
            let size = self.disk.size(k, counter()).map_err(|_| 1u64)?;
            is((size.sectors, size.read_only) == (SECTORS, false), 2)?;
            for first in [0, 1, 1000, LAST - 3] {
                let (_, are) = self.read::<THREE>(first).map_err(|_| 3u64)?;
                is(are == Some(Are::Made), 4)?;
            }
            let (_, are) = self.read::<THREE>(WRITTEN).map_err(|_| 5u64)?;
            let (_, last) = self.read::<SECTOR_WORDS>(LAST).map_err(|_| 6u64)?;
            is(are.is_some() && last == are, 7)?;
            // Beyond its end, and without the right.
            let refused = Err(NoDisk::Refused);
            let mut two = [0; 2 * SECTOR_WORDS];
            for first in [LAST, SECTORS, u64::MAX] {
                let read = self.disk.read(k, first, &mut two, counter());
                let write = self.disk.write(k, first, &two, counter());
                is((read, write) == (refused, refused), 8)?;
            }
            let write = to_read.write(k, 1, &two, counter());
            let flush = to_read.flush(k, counter());
            is((write, flush) == (refused, refused), 9)?;
            is(to_read.read(k, 1, &mut two, counter()).is_ok(), 10)?;
            is(two == sectors(1, Are::Made), 11)?;
            let read = for_nothing.read(k, 1, &mut two, counter());
            let write = for_nothing.write(k, 1, &two, counter());
            is((read, write) == (refused, refused), 12)?;
            let size: Result<Size, NoDisk> = for_nothing.size(k, counter());
            is(size == Err(NoDisk::Refused), 13)?;

            let three: [u64; THREE] = sectors(WRITTEN, Are::Written);
            let wrote = self.disk.write(k, WRITTEN, &three, counter());
            let one: [u64; SECTOR_WORDS] = sectors(LAST, Are::Written);
            let last = self.disk.write(k, LAST, &one, counter());
            is(wrote.is_ok() && last == wrote, 14)?;
            is(self.disk.flush(k, counter()) == wrote, 15)?;
            Ok(are == Some(Are::Made))
        }

        /// Whether these sectors are at the byte `at` of what is shared, as
        /// the script made them or, of the three, as they were written.
        fn shows(&self, (first, count): (u64, u64), at: usize) -> bool {
            let halves = |sector: u64, n: usize| {
                let made = sector_word(sector, u64::try_from(n).unwrap_or(0));
                let written = (WRITTEN..WRITTEN.saturating_add(3)).contains(&sector);
                let [a, b, c, d, e, f, g, h] = if written { !made } else { made }.to_le_bytes();
                [[a, b, c, d], [e, f, g, h]].map(u32::from_ne_bytes)
            };
            let mut offset = at;
            for sector in (first..).take(usize::try_from(count).unwrap_or(0)) {
                for n in 0..SECTOR_WORDS {
                    for half in halves(sector, n) {
                        if self.wide.memory().read32(offset) != Some(half) {
                            return false;
                        }
                        offset = offset.saturating_add(4);
                    }
                }
            }
            true
        }

        /// Read and write in what is shared, once; what is refused there;
        /// and what it costs. How many were here before, and the costs; or
        /// what was not so.
        fn wide(&self) -> Result<[u64; 4], u64> {
            const WHOLE: u64 = 1 << SHARES;
            const FROM: usize = 7 * SECTOR;
            let (k, wide) = (&self.k, &self.wide);
            let is = |good: bool, n: u64| if good { Ok(()) } else { Err(n) };
            let before = wide.memory().read32(BEFORE).ok_or(20u64)?;
            let [three, _, most] = WIDE_READS;
            let read = wide.read(k, (MADE, most), 0, counter());
            is(read.is_ok() && self.shows((MADE, most), 0), 21)?;
            for (sectors, at) in [
                ((MADE, most.saturating_add(1)), 0),
                ((MADE, 1), WHOLE),
                ((MADE, 1), 8),
                ((MADE, 0), 0),
                ((SECTORS - 1, 2), 0),
                ((u64::MAX, 1), 0),
                ((MADE, 1), u64::MAX - 511),
            ] {
                let read = wide.read(k, sectors, at, counter());
                let write = wide.write(k, sectors, at, counter());
                is(
                    (read, write) == (Err(NoDisk::Refused), Err(NoDisk::Refused)),
                    22,
                )?;
            }
            is(self.shows((MADE, most), 0), 23)?;
            // What is there already, from another place.
            let written: [u64; 3 * SECTOR_WORDS] = sectors(WRITTEN, Are::Written);
            for (at, word) in (FROM..).step_by(8).zip(written) {
                let [a, b, c, d, e, f, g, h] = word.to_le_bytes();
                for (at, half) in (at..).step_by(4).zip([[a, b, c, d], [e, f, g, h]]) {
                    let half = u32::from_ne_bytes(half);
                    wide.memory().write32(at, half).ok_or(24u64)?;
                }
            }
            let from = u64::try_from(FROM).map_err(|_| 24u64)?;
            let wrote = wide.write(k, (WRITTEN, three), from, counter());
            let epoch = wrote.map_err(|_| 25u64)?;
            is(self.disk.flush(k, counter()) == Ok(epoch), 26)?;
            is(self.around(0) == Ok((epoch, true)), 27)?;
            let mut costs = [before.into(), 0, 0, 0];
            for (to, count) in costs.iter_mut().skip(1).zip(WIDE_READS) {
                let mut counts = [0u64; COSTED];
                for to in &mut counts {
                    let before = counter();
                    let read = wide.read(k, (MADE, count), 0, counter());
                    *to = counter().saturating_sub(before);
                    is(read.is_ok(), 28)?;
                }
                *to = cost(&mut counts);
            }
            let mark = wide.memory().write32(BEFORE, before.saturating_add(1));
            mark.ok_or(29u64)?;
            Ok(costs)
        }

        /// Read the three and those around them to this place in what is
        /// shared: the epoch, and whether they are as they should be.
        fn around(&self, at: usize) -> Result<(u64, bool), NoDisk> {
            let sectors = (WRITTEN - 2, 8);
            let to = u64::try_from(at).map_err(|_| NoDisk::Refused)?;
            let epoch = self.wide.read(&self.k, sectors, to, counter())?;
            Ok((epoch, self.shows(sectors, at)))
        }

        /// What calls cost, in counts of the time counter.
        fn costs(&self) -> Option<[u64; 4]> {
            const THREE: usize = 3 * SECTOR_WORDS;
            let (k, disk) = (&self.k, self.disk);
            let mut three: [u64; THREE] = sectors(WRITTEN, Are::Written);
            let mut one = [0; SECTOR_WORDS];
            let each = |does: &mut dyn FnMut() -> bool| {
                let mut counts = [0u64; COSTED];
                for count in &mut counts {
                    let before = counter();
                    if !does() {
                        return None;
                    }
                    *count = counter().saturating_sub(before);
                }
                Some(cost(&mut counts))
            };
            Some([
                each(&mut || disk.size(k, counter()).is_ok())?,
                each(&mut || disk.read(k, 0, &mut one, counter()).is_ok())?,
                each(&mut || disk.read(k, WRITTEN, &mut three, counter()).is_ok())?,
                each(&mut || disk.write(k, WRITTEN, &three, counter()).is_ok())?,
            ])
        }

        /// Write the sector of this epoch, and read that and what was
        /// written before. The epoch; or nought if the driver was another
        /// one in between, or else what was not so.
        fn round(&self) -> Result<u64, u64> {
            const THREE: usize = 3 * SECTOR_WORDS;
            let k = &self.k;
            let gone = |no: NoDisk| -> u64 {
                if let NoDisk::Call(_) = no {
                    0
                } else {
                    16
                }
            };
            let epoch = self.disk.size(k, counter()).map_err(gone)?.epoch;
            let mine = EPOCHS.saturating_add(epoch);
            if epoch == 0 || epoch > 100 {
                return Err(17);
            }
            let one: [u64; SECTOR_WORDS] = sectors(mine, Are::Written);
            let wrote = self.disk.write(k, mine, &one, counter()).map_err(gone)?;
            let flushed = self.disk.flush(k, counter()).map_err(gone)?;
            let (at, is) = self.read::<SECTOR_WORDS>(mine).map_err(gone)?;
            let (then, all) = self.read::<THREE>(WRITTEN).map_err(gone)?;
            let (shared, there) = self.around(3 * SECTOR).map_err(gone)?;
            if [wrote, flushed, at, then, shared] != [epoch; 5] {
                return Err(0);
            }
            if !there {
                return Err(19);
            }
            let good = (is, all) == (Some(Are::Written), Some(Are::Written));
            good.then_some(epoch).ok_or(18)
        }
    }

    /// Have the device for lessons compute something. The answer: what it
    /// computed, and above bit 32 what was in its first register that can
    /// be written, before this wrote there; and whether something was
    /// wrong.
    fn computes(
        space: &mut OwnSpace<'_>,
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

    /// Where the device for lessons has room of its own, as its transfers
    /// name it; and which way one goes.
    const LESSONS: u64 = 0x4_0000;
    const TO_MEMORY: u32 = 2;
    /// How many bytes one is of.
    const LONG: u32 = 64;

    /// The transfers of the device for lessons.
    struct Moves<P> {
        devices: Devices,
        registers: Mapped,
        pause: P,
    }

    impl<P: Fn(u64)> Moves<P> {
        const COMMAND: usize = 0x98;

        /// Begin one, if none is under way.
        fn start(&self, from: u64, to: u64, way: u32) -> Option<()> {
            if self.registers.read32(Self::COMMAND)? & 1 != 0 {
                return None;
            }
            let low = |address| u32::try_from(address).ok();
            self.registers.write32(0x80, low(from)?)?;
            self.registers.write32(0x88, low(to)?)?;
            self.registers.write32(0x90, LONG)?;
            order();
            self.registers.write32(Self::COMMAND, 1 | way)
        }

        /// One, until it is over.
        fn one(&self, from: u64, to: u64, way: u32) -> Option<()> {
            self.start(from, to, way)?;
            for _ in 0..1000u32 {
                if self.registers.read32(Self::COMMAND)? & 1 == 0 {
                    order();
                    return Some(());
                }
                (self.pause)(5);
            }
            None
        }

        /// Whether the last thing its device was refused was at this
        /// address, and a write or not.
        fn strayed<G: Gate>(&self, k: &Kernel<'_, G>, at: u64, wrote: bool) -> bool {
            for _ in 0..100u32 {
                match self.devices.strays(k, counter()) {
                    Ok(strays) if strays.count != 0 => {
                        let is = |address: u64| address >> 12;
                        return is(strays.address) == is(at) && (strays.how & WROTE != 0) == wrote;
                    }
                    Ok(_) => (self.pause)(5),
                    Err(_) => return false,
                }
            }
            false
        }

        /// What the device may reach it does, and nothing else. The buffer
        /// it may write to; else which of these was not so.
        fn all<G: Gate>(
            &self,
            k: &Kernel<'_, G>,
            (space, memory, slots): (&mut OwnSpace<'_>, &Untypeds, &mut Slots<1>),
        ) -> Result<Buffer, u64> {
            const AWAY: u64 = 0x0e00_0000;
            let is = |good: bool, n: u64| if good { Ok(()) } else { Err(n) };
            let into = slots.take().ok_or(1u64)?.1;
            let domain = self
                .devices
                .transfers(k, into, counter())
                .map_err(|_| 2u64)?;
            // Asked for again it is the same one, whose memory this is.
            let into = slots.take().ok_or(1u64)?.1;
            is(self.devices.transfers(k, into, counter()).is_ok(), 3)?;
            let reach = Reach::over(k, (memory, &mut *slots), domain);
            let mut reach = reach.map_err(|_| 4u64)?;
            let mut buffer = |access| {
                let with = (&mut *space, memory, &mut *slots);
                reach.buffer(k, with, 12, access)
            };
            let ours = buffer(Access::Write).map_err(|_| 5u64)?;
            let read = buffer(Access::Read).map_err(|_| 6u64)?;
            let last = buffer(Access::Write).map_err(|_| 7u64)?;
            let end = 1usize << 12;
            // Whatever a device wrote for the driver before this one.
            let whole = |b: &Buffer, value: &dyn Fn(usize) -> u32| {
                let mut all = (0..end).step_by(4);
                all.all(|at| b.mapped.read32(at) == Some(value(at)))
            };
            let nought = |_: usize| 0u32;
            is([ours, read, last].iter().all(|b| whole(b, &nought)), 8)?;
            let says = |at: usize| u32::try_from(at).unwrap_or(0) ^ 0xa5a5_0000;
            for at in (0..end).step_by(4) {
                read.mapped.write32(at, says(at)).ok_or(9u64)?;
            }
            // There and back.
            self.one(read.at, LESSONS, 0).ok_or(10u64)?;
            self.one(LESSONS, ours.at, TO_MEMORY).ok_or(11u64)?;
            let long = usize::try_from(LONG).unwrap_or(0);
            let came = |at: usize| if at < long { says(at) } else { 0 };
            is(whole(&ours, &came), 12)?;
            let none = self.devices.strays(k, counter());
            is(none.is_ok_and(|strays| strays.count == 0), 13)?;
            // It may read there, and not write: nothing else than what it
            // holds is written, so what is there is changed first.
            for at in (0..end).step_by(4) {
                read.mapped.write32(at, !says(at)).ok_or(9u64)?;
            }
            order();
            self.one(LESSONS, read.at, TO_MEMORY).ok_or(14u64)?;
            is(self.strayed(k, read.at, true), 15)?;
            is(whole(&read, &|at| !says(at)), 16)?;
            // Nothing is there, for a write or a read.
            self.one(LESSONS, AWAY, TO_MEMORY).ok_or(17u64)?;
            is(self.strayed(k, AWAY, true), 18)?;
            self.one(AWAY, LESSONS, 0).ok_or(19u64)?;
            is(self.strayed(k, AWAY, false), 20)?;
            // Nor is this one any more, once that was answered.
            is(reach.hide(k, &ours) == Ok(()), 21)?;
            ours.mapped.write32(0, 1).ok_or(22u64)?;
            order();
            self.one(LESSONS, ours.at, TO_MEMORY).ok_or(23u64)?;
            is(self.strayed(k, ours.at, true), 24)?;
            is(ours.mapped.read32(0) == Some(1), 25)?;
            let twice = Err(Error::Kernel(Status::NotMapped));
            is(reach.hide(k, &ours) == twice, 26)?;
            // The last is for whoever ends this one.
            self.one(LESSONS, STRAYS_TO, TO_MEMORY).ok_or(27u64)?;
            Ok(last)
        }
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

    /// Wait until those that stop each time are given up, or for as long as
    /// that may take. Whoever works for ever begins then: a slow machine
    /// would not come to six starts within a minute beside it, and more of
    /// them would be right.
    fn quiet<G: Gate>(
        k: &Kernel<'_, G>,
        witness: Service,
        (nobody, reply): (Cap<Endpoint>, Cap<Reply>),
    ) {
        for _ in 0..10_000u32 {
            let told = |role: u32| call(k, witness, LOOK, &[role.into()]).unwrap_or([0; 6]);
            let ([.., end, _], [_, _, starts, ..]) = (told(HOPES), told(LOUD));
            if end != 0 && starts >= STARTS {
                break;
            }
            let pause = witness.patience / 200;
            let _ = ipc::recv(k, nobody, reply, counter().saturating_add(pause));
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
