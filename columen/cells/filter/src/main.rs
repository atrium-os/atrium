//! The program between the network card and the stacks: it hears the card,
//! the lanes and the uplink in one receive, and does one turn of somebody's
//! between two of these (docs/spec/columen-network-filter.md §7). It runs on
//! its own time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, Error as Status, Rights, SlotAddr, Transfer, FOREVER, NO_WAIT};
    use columen_filter::calls::{LOOK, REFUSED, ROOM, TO_LOG, TO_NETWORK};
    use columen_filter::flows::{Flow, Flows, Times, FLOWS};
    use columen_filter::judge::World;
    use columen_filter::packet::Why;
    use columen_filter::rounds::{Broken, Place, Slots as Memory, Step, Work};
    use columen_filter::service::{Answer, Filter, Request};
    use columen_filter::MOST_LANES;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_net::client::Network;
    use columen_net::{Give, Wakes, MOST_SLOTS, SLOT};
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification, Reply};
    use columen_rt::ipc::{self, Heard, Message, Nobody};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::secret::Secret;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, Service, Serving, Shared, Started, With};
    use columen_rt::{cell_entry, Error};
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of.
    /// Until the next one is there nothing goes in or out.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// What every lane asked for.
    static ASKED: Rows<Option<Flow>, { FLOWS * MOST_LANES }> = Rows::new();
    static WORK: Rows<Work, 1> = Rows::new();
    static WORLD: Rows<World, 1> = Rows::new();
    /// It is made on the stack before it goes there.
    /// The plan gives this cell 64 KiB.
    const _: () = assert!(size_of::<Work>() <= 40 << 10);

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;
    /// Of 64 slots each: two for each lane, and a few for itself and for the
    /// tables of what it maps.
    const WORDS: usize = 2;
    const EACH_SLOT: usize = 2048;
    const _: () = assert!(SLOT == 2048);
    /// How long a driver that may not be there is waited for, and how long
    /// until it is asked again, if it doesn't ring before: as parts of a
    /// second. Nobody has anything of this cell meanwhile, as without a card
    /// there is nothing to do. But it is to be enough for an answer on a slow
    /// machine: one that is given up each time never comes.
    const LOOKS: u64 = 20;
    const AGAIN: u64 = 5;
    /// How long the log may take.
    const LOGS: u64 = 500;
    /// So many rings a second that bring nothing are worth a line.
    const IDLE: u64 = 1_000;
    /// More than one other network in so many seconds is, too: each ends all
    /// connections.
    const CALM: u64 = 60;

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    /// The memory that is shared with the driver, and with each lane.
    struct Regions {
        card: Mapped,
        lanes: [Option<Mapped>; MOST_LANES],
    }

    impl Regions {
        /// Where this slot begins, and in which of them.
        fn of(&self, place: Place) -> Option<(Mapped, usize)> {
            let (mapped, slot) = match place {
                Place::Card(slot) => (self.card, slot),
                Place::Lane(lane, slot) => ((*self.lanes.get(usize::from(lane))?)?, slot),
            };
            Some((mapped, usize::from(slot).checked_mul(EACH_SLOT)?))
        }
    }

    impl Memory for Regions {
        fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()> {
            let (mapped, slot) = self.of(from)?;
            mapped.read_bytes(slot.checked_add(at)?, into)
        }

        fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()> {
            let (mapped, slot) = self.of(to)?;
            mapped.write_bytes(slot.checked_add(at)?, bytes)
        }

        fn copy(&mut self, from: Place, to: Place, start: usize, end: usize) -> Option<()> {
            let ((from, a), (to, b)) = (self.of(from)?, self.of(to)?);
            let (a, b) = (a.checked_add(start)?, b.checked_add(start)?);
            from.copy(a, &to, b, end.checked_sub(start)?)
        }
    }

    /// The driver, as far as it is known.
    struct Card {
        network: Network,
        /// How many bytes are shared with it.
        bytes: u32,
        /// The epoch, if there is a driver.
        epoch: Option<u64>,
        /// When to look for one.
        next: u64,
        /// What it is to ring for.
        wakes: Wakes,
        /// It has rung since it was asked last.
        rang: bool,
        /// When the cable may be asked about again.
        cable: u64,
        /// Rings that brought nothing.
        idle: u64,
        hz: u64,
    }

    impl Card {
        /// Look whether there is a driver, if it is time for that.
        fn look(&mut self, k: &Own<'_>, filter: &mut Filter<'_>) {
            let now = counter();
            if self.epoch.is_some() || !self.rang && now < self.next {
                return;
            }
            self.rang = false;
            self.next = now.saturating_add(self.hz.checked_div(AGAIN).unwrap_or(0));
            // Its clients stand in its queue while there is none: not long.
            let patience = self.hz.checked_div(LOOKS).unwrap_or(0);
            let short = Network(Service {
                patience,
                ..self.network.0
            });
            let Ok(begun) = short.begin_listening(k, now) else {
                return;
            };
            if u32::from(begun.slots).saturating_mul(SLOT) > self.bytes {
                return;
            }
            let many = (begun.slots, begun.sends, begun.fills);
            if let Ok(()) = filter.work.card_begins(begun.address, many, begun.given) {
                self.epoch = Some(begun.epoch);
                // What it rings for is said with the first exchange.
                self.rang = true;
                self.cable(k, filter);
            }
        }

        /// Ask whether the cable is in, and whether that is new.
        /// At most once a second: the uplink can ask for it as often as it
        /// likes.
        fn cable(&mut self, k: &Own<'_>, filter: &mut Filter<'_>) -> bool {
            let now = counter();
            if self.epoch.is_none() || now < self.cable {
                return false;
            }
            self.cable = now.saturating_add(self.hz);
            match self.network.link(k, counter()) {
                Ok(link) => filter.cable(link.is_in),
                Err(_) => false,
            }
        }

        /// Give it what there is for it, and have back what it is done with,
        /// if there is a reason to. Whether something came back.
        fn exchange(&mut self, k: &Own<'_>, filter: &mut Filter<'_>) -> bool {
            let Some(epoch) = self.epoch else {
                return false;
            };
            let wakes = filter.work.card_wakes();
            if !self.rang && !filter.work.gives() && wakes == self.wakes {
                return false;
            }
            let mut gives = [(0u8, Give::Fill); MOST_SLOTS];
            let mut count = 0usize;
            for to in &mut gives {
                let Some(give) = filter.work.give() else {
                    break;
                };
                *to = give;
                count = count.saturating_add(1);
            }
            let rang = core::mem::take(&mut self.rang);
            let gives = gives.get(..count).unwrap_or(&[]);
            let went = self.network.exchange(k, (epoch, wakes), gives, counter());
            let Ok(backs) = went else {
                // Another one is there, or will be. What this one had is
                // lost, and it is said who has what when it begins.
                self.epoch = None;
                self.next = counter();
                return false;
            };
            self.wakes = wakes;
            let mut came = false;
            for (slot, how) in backs.iter() {
                came = true;
                if filter.work.back(slot, how).is_err() {
                    // It says what can't be: it is asked who has what, and
                    // not at once, or it could have all of our time.
                    self.epoch = None;
                    self.next = counter().saturating_add(self.hz);
                    return false;
                }
            }
            // It also rings when the cable is put in or pulled.
            if rang && !came && count == 0 && !self.cable(k, filter) {
                self.idle = self.idle.saturating_add(1);
            }
            came
        }
    }

    /// What is said in the log, at most once a second for each.
    struct Lines {
        says: Says,
        refused: [(u64, u64); MOST_LANES],
        strange: (u64, u64),
        idle: (u64, u64),
        changes: (u64, u64),
        hz: u64,
    }

    const LANES: [&str; MOST_LANES] = [
        "refused packets of lane 0",
        "refused packets of lane 1",
        "refused packets of lane 2",
        "refused packets of lane 3",
        "refused packets of lane 4",
        "refused packets of lane 5",
        "refused packets of lane 6",
        "refused packets of lane 7",
    ];

    /// Whether it is time to say this number: it is another by more than
    /// `least`, and the last time was `apart` ago.
    fn is_due(
        (said, next): &mut (u64, u64),
        is: u64,
        (now, apart): (u64, u64),
        least: u64,
    ) -> bool {
        if now < *next || is == *said {
            return false;
        }
        let due = is.saturating_sub(*said) > least;
        (*said, *next) = (is, now.saturating_add(apart));
        due
    }

    impl Lines {
        /// Say what is new.
        fn say(&mut self, k: &Own<'_>, filter: &Filter<'_>, idle: u64) {
            let at = (counter(), self.hz);
            for ((n, last), text) in (0u8..).zip(&mut self.refused).zip(LANES) {
                let refused = filter.work.counts(n).refused;
                let _: [u64; Why::ALL.len()] = refused;
                let all = refused.iter().fold(0, |all: u64, n| all.saturating_add(*n));
                if is_due(last, all, at, 0) {
                    self.says.say(k, counter, (Severity::Warning, all), text);
                }
            }
            let strange = filter.work.strange();
            if is_due(&mut self.strange, strange, at, 0) {
                let text = "frames that were for nobody here";
                self.says.say(k, counter, (Severity::Note, strange), text);
            }
            if is_due(&mut self.idle, idle, at, IDLE) {
                let text = "the driver rang for nothing";
                self.says.say(k, counter, (Severity::Warning, idle), text);
            }
            let changes = filter.networks();
            let at = (at.0, self.hz.saturating_mul(CALM));
            if is_due(&mut self.changes, changes, at, 1) {
                let text = "the network became another one again and again";
                self.says
                    .say(k, counter, (Severity::Warning, changes), text);
            }
        }
    }

    /// The Reply objects: one that receives, and one for each lane that waits.
    struct Replies {
        all: [Cap<Reply>; MOST_LANES + 1],
        /// Which of them holds the call of each lane.
        of: [Option<Cap<Reply>>; MOST_LANES],
    }

    impl Replies {
        /// One that holds nobody: there is one more than there are lanes.
        fn free(&self) -> Option<Cap<Reply>> {
            let held = |reply: &Cap<Reply>| self.of.iter().flatten().any(|r| r == reply);
            self.all.iter().find(|reply| !held(reply)).copied()
        }

        /// The one that holds this lane's call, which is to be answered now.
        fn take(&mut self, lane: u8) -> Option<Cap<Reply>> {
            self.of.get_mut(usize::from(lane))?.take()
        }
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        let secret = Secret::of_record(record)?;
        let network = Network(Service::of_record(record, TO_NETWORK)?);
        let nobody = Nobody::make(&k, &memory, &mut slots).ok()?;
        let first: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let mut replies = Replies {
            all: [first; MOST_LANES + 1],
            of: [None; MOST_LANES],
        };
        for reply in replies.all.iter_mut().skip(1) {
            *reply = memory.make(&k, &mut slots, 0).ok()?;
        }
        // One for each lane.
        let first: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
        let mut bells = [first; MOST_LANES];
        for bell in bells.iter_mut().skip(1) {
            *bell = memory.make(&k, &mut slots, 0).ok()?;
        }

        let mut space = started.own_space()?;
        let mut map = |shared: Shared| {
            let (frame, bits) = (shared.frame, shared.bits);
            let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
            mapped.ok()
        };
        let shared = Shared::of_record(record, With::Service(TO_NETWORK))?;
        let bytes = 1u32.checked_shl(shared.bits.into())?;
        let mut regions = Regions {
            card: map(shared)?,
            lanes: [None; MOST_LANES],
        };
        // In the order of the record, which is the plan's.
        let mut lanes = [None; MOST_LANES];
        let mut free = lanes.iter_mut().zip(&mut regions.lanes);
        for (entry, shared) in Shared::with_clients(record) {
            let (lane, region) = free.next()?;
            *region = Some(map(shared)?);
            let bytes = 1u64.checked_shl(shared.bits.into())?;
            *lane = Some((usize::try_from(entry).ok()?, bytes));
        }

        // Its last call to who started it, which it may make only now: it is
        // ready, whether there is a card or not.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, hz, ..] = answer.first;
        if answer.label != HEARD || hz == 0 {
            return None;
        }
        let times = Times::new(hz);
        let mut rows = ASKED.take(None)?.chunks_mut(FLOWS);
        let mut all: [Option<Flows<'_>>; MOST_LANES] = [const { None }; MOST_LANES];
        for flows in &mut all {
            *flows = Some(Flows::again(rows.next()?, times));
        }
        let [Some(a), Some(b), Some(c), Some(d), Some(e), Some(f), Some(g), Some(h)] = all else {
            return None;
        };
        let flows = [a, b, c, d, e, f, g, h];
        let large = (
            WORK.take_each(Work::new)?.first_mut()?,
            WORLD.take(World::NONE)?.first_mut()?,
        );
        let filter = Filter::new(large, lanes.iter().flatten().copied(), flows, (secret, hz))?;
        let log = Service::of_record(record, TO_LOG).map(|log| Service {
            patience: hz.checked_div(LOGS).unwrap_or(0),
            ..log
        });
        serving.say(started.buffer).ok()?;
        let mut whole = Whole {
            k,
            endpoint: serving.endpoint,
            nobody,
            replies,
            bells,
            regions,
            filter,
            card: Card {
                network,
                bytes,
                epoch: None,
                next: 0,
                wakes: Wakes {
                    filled: false,
                    sent: false,
                },
                rang: false,
                cable: 0,
                idle: 0,
                hz,
            },
            lines: Lines {
                says: Says::new(log, Some(serving)),
                refused: [(0, 0); MOST_LANES],
                strange: (0, 0),
                idle: (0, 0),
                changes: (0, 0),
                hz,
            },
        };
        whole.filter.epoch = epoch;
        whole.run()
    }

    struct Whole<'a, 'f> {
        k: Own<'a>,
        endpoint: Cap<Endpoint>,
        nobody: Nobody,
        replies: Replies,
        bells: [Cap<Notification>; MOST_LANES],
        regions: Regions,
        filter: Filter<'f>,
        card: Card,
        lines: Lines,
    }

    impl Whole<'_, '_> {
        fn run(&mut self) -> Option<()> {
            let mut failed = 0u32;
            let mut busy = false;
            loop {
                let reply = self.replies.free()?;
                let until = match (busy, self.card.epoch) {
                    (true, _) => NO_WAIT,
                    (false, None) => self.card.next.min(self.filter.next()),
                    (false, Some(_)) => self.filter.next(),
                };
                match ipc::recv(&self.k, self.endpoint, reply, until).heard {
                    Ok(Heard::Message(m)) => {
                        let mut room = [0; ROOM];
                        for (n, word) in room.iter_mut().enumerate().take(m.words.into()) {
                            *word = m.word(&self.k, n).unwrap_or(0);
                        }
                        let request = Request {
                            badge: m.badge,
                            label: m.label,
                            count: m.words.into(),
                        };
                        self.hear(reply, request, &mut room)?;
                        failed = 0;
                    }
                    Ok(Heard::Notified(_)) => {
                        self.card.rang = true;
                        failed = 0;
                    }
                    Err(Error::Kernel(Status::NotReady | Status::TimedOut)) => failed = 0,
                    Ok(Heard::Fault(_)) | Err(_) => {
                        failed = failed.saturating_add(1);
                        if failed > TRIES {
                            return None;
                        }
                    }
                }
                busy = self.turn().ok()?;
            }
        }

        /// Somebody's turn, and who is to hear of it. Whether there is more
        /// to do.
        fn turn(&mut self) -> Result<bool, Broken> {
            self.card.look(&self.k, &mut self.filter);
            self.filter.is_late(counter());
            let step = self.filter.step(&mut self.regions, counter())?;
            let mut room = [0; ROOM];
            while let Some((lane, count)) = self.filter.answers(&mut room) {
                if let Some(reply) = self.replies.take(lane) {
                    let words = room.get(..count).ok_or(Broken)?;
                    self.say(reply, (columen_filter::calls::DONE, words), None);
                }
            }
            while let Some(lane) = self.filter.wakes() {
                self.ring(lane);
            }
            if step == Step::Did {
                return Ok(true);
            }
            let came = self.card.exchange(&self.k, &mut self.filter);
            self.lines.say(&self.k, &self.filter, self.card.idle);
            // With nothing to do and nobody to hear, the next receive waits.
            Ok(step == Step::Round || came || self.card.epoch.is_none() && self.card.rang)
        }

        fn ring(&self, lane: u8) {
            if let Some(bell) = self.bells.get(usize::from(lane)) {
                // It is there as long as this cell.
                let _ = ipc::signal(&self.k, *bell);
            }
        }

        fn hear(
            &mut self,
            reply: Cap<Reply>,
            request: Request,
            room: &mut [u64; ROOM],
        ) -> Option<()> {
            // The driver doesn't ring for it, so it is looked at when somebody
            // wants to know.
            if request.label == LOOK {
                self.card.cable(&self.k, &mut self.filter);
            }
            let heard = self.filter.handle(request, room, counter());
            if let Some(held) = heard.ends.and_then(|lane| self.replies.take(lane)) {
                self.say(held, (REFUSED, &[]), None);
            }
            match heard.answer {
                Answer::Now(label, count) => {
                    self.say(reply, (label, room.get(..count)?), None);
                }
                Answer::Bell(whose, count) => {
                    let bell = self.bells.get(whose)?.slot();
                    let done = columen_filter::calls::DONE;
                    self.say(reply, (done, room.get(..count)?), Some(bell));
                }
                Answer::Later(lane) => {
                    *self.replies.of.get_mut(usize::from(lane))? = Some(reply);
                }
            }
            Some(())
        }

        /// Answer. Whoever is gone by now, or takes no bell, is that one's
        /// own matter.
        fn say(&self, to: Cap<Reply>, (label, words): (u16, &[u64]), bell: Option<SlotAddr>) {
            let caps = bell.map(|bell| (bell, Transfer::Copy(Rights::READ)));
            let message = Message {
                label,
                words,
                caps: caps.as_slice(),
            };
            let _ = ipc::hand_over(&self.k, to, &self.nobody, &message);
        }
    }
}
