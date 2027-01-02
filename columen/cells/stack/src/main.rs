//! The network stack of one persona (docs/spec/columen-stack.md): it hears
//! its apps and the filter in one receive, and does one turn of somebody's
//! between two of these. It runs on its own time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, Error as Status, Rights, SlotAddr, Transfer, FOREVER, NO_WAIT};
    use columen_filter::client::Filter;
    use columen_filter::lines::Lines;
    use columen_filter::rounds::{LONGEST, MOST_LANE_SLOTS};
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_net::{Give, SLOT};
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification, Reply};
    use columen_rt::ipc::{self, Heard, Message, Nobody};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::secret::Secret;
    use columen_rt::slots::Slots;
    use columen_rt::start::{bell_of, Mapped, Service, Serving, Shared, Started, With};
    use columen_rt::{cell_entry, Error};
    use columen_stack::calls::{DONE, REFUSED, ROOM, TO_FILTER, TO_LOG};
    use columen_stack::service::{Answer, Request, Stack};
    use columen_stack::sockets::{
        Closed, Socket, Sockets, Tables as Ports, ALL_CLOSED, ALL_PORTS, ALL_SOCKETS,
    };
    use columen_stack::work::{App, Network, Place, Slots as Memory, Step, Tables, Work, HEARS};
    use columen_stack::MOST_APPS;
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of.
    /// The persona's apps begin anew with the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static PORTS: Rows<u16, ALL_PORTS> = Rows::new();
    static SOCKETS: Rows<Option<Socket>, ALL_SOCKETS> = Rows::new();
    static CLOSED: Rows<Closed, ALL_CLOSED> = Rows::new();
    static APPS: Rows<App, MOST_APPS> = Rows::new();
    static NETWORK: Rows<Network, 1> = Rows::new();
    /// What is made on the stack, perhaps with a copy or two.
    const _: () = assert!(size_of::<Work>() + size_of::<Sockets>() <= 6 << 10);

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;
    /// Of 64 slots each: two for each app, and a few for itself and for the
    /// tables of what it maps.
    const WORDS: usize = 2;
    /// How long until a filter is asked again that didn't answer, as a part
    /// of a second.
    const AGAIN: u64 = 5;
    /// How long the log may take, likewise.
    const LOGS: u64 = 50;
    /// What is said in the log, each with a number that grows.
    const TEXTS: [&str; 2] = [
        "the filter ended, or said what can't be",
        "packets for nobody here, or damaged",
    ];

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    /// The memory that is shared with the filter, and with each app.
    struct Regions {
        lane: Mapped,
        apps: [Option<Mapped>; MOST_APPS],
    }

    impl Regions {
        /// Where this slot begins, and in which of them.
        fn of(&self, place: Place) -> Option<(Mapped, usize)> {
            let (mapped, slot) = match place {
                Place::Lane(slot) => (self.lane, slot),
                Place::App(app, slot) => ((*self.apps.get(usize::from(app))?)?, slot),
            };
            let each = usize::try_from(SLOT).ok()?;
            Some((mapped, usize::from(slot).checked_mul(each)?))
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
    }

    /// The Reply objects: one that receives, and one for each app that waits.
    struct Replies {
        all: [Option<Cap<Reply>>; MOST_APPS + 1],
        /// Which of them holds the call of each app.
        of: [Option<Cap<Reply>>; MOST_APPS],
    }

    impl Replies {
        /// One that holds nobody. There always is: one more is made than there
        /// are apps, and none has two calls waiting.
        fn free(&self) -> Option<Cap<Reply>> {
            let held = |reply: &Cap<Reply>| self.of.iter().flatten().any(|r| r == reply);
            self.all
                .iter()
                .flatten()
                .find(|reply| !held(reply))
                .copied()
        }

        /// The one that holds this app's call, which is to be answered now.
        fn take(&mut self, app: u8) -> Option<Cap<Reply>> {
            self.of.get_mut(usize::from(app))?.take()
        }
    }

    /// The filter, as far as it is known.
    struct Lane {
        filter: Filter,
        /// How many slots are shared with it.
        slots: u8,
        /// The epoch, if there is a filter.
        epoch: Option<u64>,
        /// How often one ended, or said what can't be.
        ended: u64,
        /// The number of changes that the apps have heard of.
        changes: Option<u64>,
        /// When to look for one.
        next: u64,
        /// It has rung since it was asked last.
        rang: bool,
        hz: u64,
    }

    /// The filter says what can't be, or nothing.
    struct Lost;

    impl Lane {
        /// Look whether there is a filter, if it is time for that, and what it
        /// says of the network.
        fn look(&mut self, k: &Own<'_>, stack: &mut Stack) -> Result<(), Lost> {
            let now = counter();
            if self.epoch.is_some() || !self.rang && now < self.next {
                return Ok(());
            }
            self.rang = false;
            self.next = now.saturating_add(self.hz.checked_div(AGAIN).unwrap_or(0));
            let begun = self.filter.begin_listening(k, now).map_err(|_| Lost)?;
            if begun.many > self.slots || begun.longest != LONGEST {
                return Err(Lost);
            }
            stack.work.lane_begins(begun.many).map_err(|_| Lost)?;
            (self.epoch, self.changes, self.rang) = (Some(begun.epoch), None, true);
            Ok(())
        }

        /// Give it what there is for it, and have back what it is done with,
        /// if there is a reason to. Whether something came back.
        fn exchange(
            &mut self,
            k: &Own<'_>,
            stack: &mut Stack,
            regions: &mut Regions,
        ) -> Result<bool, Lost> {
            let Some(epoch) = self.epoch else {
                return Ok(false);
            };
            let rang = core::mem::take(&mut self.rang);
            if !rang && !stack.work.gives() {
                return Ok(false);
            }
            let went = self.exchanges(k, epoch, stack, regions);
            if went.is_err() {
                // Another one is there, or will be. It rings when it is.
                self.epoch = None;
                self.ended = self.ended.saturating_add(1);
            }
            went
        }

        fn exchanges(
            &mut self,
            k: &Own<'_>,
            epoch: u64,
            stack: &mut Stack,
            regions: &mut Regions,
        ) -> Result<bool, Lost> {
            let mut gives = [(0u8, Give::Fill); MOST_LANE_SLOTS];
            let mut count = 0usize;
            for to in &mut gives {
                let Some(give) = stack.work.give() else {
                    break;
                };
                *to = give;
                count = count.saturating_add(1);
            }
            let gives = gives.get(..count).unwrap_or(&[]);
            let backs = self.filter.exchange(k, (epoch, HEARS), gives, counter());
            let backs = backs.map_err(|_| Lost)?;
            let mut came = false;
            for (slot, how) in backs.iter() {
                came = true;
                stack.work.back(slot, how, regions).map_err(|_| Lost)?;
            }
            if self.changes != Some(backs.changes) {
                let about = self.filter.about(k, counter()).map_err(|_| Lost)?;
                self.changes = Some(about.changes);
                stack.network(&about);
            }
            Ok(came)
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
        let filter = Filter(Service::of_record(record, TO_FILTER)?);
        let nobody = Nobody::make(&k, &memory, &mut slots).ok()?;

        let mut space = started.own_space()?;
        let shared = Shared::of_record(record, With::Service(TO_FILTER))?;
        let lanes = 1u32.checked_shl(shared.bits.into())?.checked_div(SLOT)?;
        let (frame, bits) = (shared.frame, shared.bits);
        let lane = space.map(&memory, &mut slots, frame, bits, Access::Write);
        let mut regions = Regions {
            lane: lane.ok()?,
            apps: [None; MOST_APPS],
        };
        let mut replies = Replies {
            all: [None; MOST_APPS + 1],
            of: [None; MOST_APPS],
        };
        let mut bells: [Option<Cap<Notification>>; MOST_APPS] = [None; MOST_APPS];
        let (first, others) = replies.all.split_first_mut()?;
        *first = Some(memory.make(&k, &mut slots, 0).ok()?);
        // In the order of the record, which is the plan's.
        let mut apps = [None; MOST_APPS];
        let mut listens = [false; MOST_APPS];
        let theirs = bells.iter_mut().zip(&mut listens);
        let theirs = others.iter_mut().zip(theirs);
        let mut free = apps.iter_mut().zip(&mut regions.apps).zip(theirs);
        for (entry, shared) in Shared::with_clients(record) {
            let ((app, region), (reply, (bell, listens))) = free.next()?;
            let (frame, bits) = (shared.frame, shared.bits);
            let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
            *region = Some(mapped.ok()?);
            *reply = Some(memory.make(&k, &mut slots, 0).ok()?);
            let its = bell_of(record, entry);
            *listens = its.is_some();
            *bell = match its {
                Some(its) => Some(its),
                None => Some(memory.make(&k, &mut slots, 0).ok()?),
            };
            let bytes = 1u64.checked_shl(shared.bits.into())?;
            *app = Some((usize::try_from(entry).ok()?, bytes));
        }

        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, hz, ..] = answer.first;
        if answer.label != HEARD || hz == 0 {
            return None;
        }
        // The counter goes on over all instances, so none draws the ports of
        // the one before.
        let sockets = Sockets::new(
            Ports {
                ports: PORTS.take(0)?.try_into().ok()?,
                sockets: SOCKETS.take(None)?.try_into().ok()?,
                closed: CLOSED.take(Closed::NONE)?.try_into().ok()?,
            },
            secret,
            counter(),
        );
        let work = Work::new(Tables {
            apps: APPS.take(App::NONE)?.try_into().ok()?,
            sockets,
            network: NETWORK.take(Network::NONE)?.first_mut()?,
        });
        let stack = Stack::new(work, apps.iter().flatten().copied(), epoch)?;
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
            listens,
            regions,
            stack,
            lane: Lane {
                filter,
                slots: u8::try_from(lanes).unwrap_or(u8::MAX),
                epoch: None,
                ended: 0,
                changes: None,
                next: 0,
                rang: false,
                hz,
            },
            says: Says::new(log, Some(serving)),
            which: Lines::new(hz),
            hz,
        };
        whole.run()
    }

    struct Whole<'a> {
        k: Own<'a>,
        endpoint: Cap<Endpoint>,
        nobody: Nobody,
        replies: Replies,
        bells: [Option<Cap<Notification>>; MOST_APPS],
        /// Which of the apps listen to theirs from their start.
        listens: [bool; MOST_APPS],
        regions: Regions,
        stack: Stack,
        lane: Lane,
        says: Says,
        which: Lines<{ TEXTS.len() }>,
        hz: u64,
    }

    impl Whole<'_> {
        fn second(&self) -> u32 {
            let second = counter().checked_div(self.hz).unwrap_or(0);
            u32::try_from(second).unwrap_or(u32::MAX)
        }

        fn run(&mut self) -> Option<()> {
            let mut failed = 0u32;
            let mut busy = false;
            loop {
                let reply = self.replies.free()?;
                let until = match (busy, self.lane.epoch) {
                    (true, _) => NO_WAIT,
                    (false, None) => self.lane.next,
                    (false, Some(_)) => FOREVER,
                };
                let until = until.min(self.which.next());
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
                        self.lane.rang = true;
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
                busy = self.turn()?;
            }
        }

        /// Somebody's turn, and who is to hear of it. Whether there is more
        /// to do.
        fn turn(&mut self) -> Option<bool> {
            // Whoever isn't there rings when it is, and is looked for now and
            // then besides.
            let _ = self.lane.look(&self.k, &mut self.stack);
            let step = self.stack.work.step(&mut self.regions).ok()?;
            let mut room = [0; ROOM];
            while let Some((app, count)) = self.stack.answers(&mut room) {
                if let Some(reply) = self.replies.take(app) {
                    self.say(reply, (DONE, room.get(..count)?), None);
                }
            }
            self.rings();
            if step == Step::Did {
                return Some(true);
            }
            let lane = &mut self.lane;
            let went = lane.exchange(&self.k, &mut self.stack, &mut self.regions);
            let came = went.unwrap_or(false);
            self.rings();
            self.lines();
            // With nothing to do and nobody to hear, the next receive waits.
            Some(step == Step::Round || came || self.lane.rang)
        }

        /// Say one line that is new.
        fn lines(&mut self) {
            let all = [self.lane.ended, self.stack.work.strange()];
            let now = counter();
            for (n, is) in all.iter().enumerate() {
                self.which.sees(n, *is, now, (1, 0));
            }
            let Some(n) = self.which.owed(now) else {
                return;
            };
            let (text, is) = (TEXTS.get(n), all.get(n));
            let what = (Severity::Warning, is.copied().unwrap_or(0));
            let text = text.unwrap_or(&"");
            let arrived = self.says.say(&self.k, counter, what, text);
            self.which.went(n, arrived, counter());
        }

        /// The bells that are to be rung now.
        fn rings(&mut self) {
            while let Some(app) = self.stack.wakes() {
                if let Some(Some(bell)) = self.bells.get(usize::from(app)) {
                    // It is there as long as this cell.
                    let _ = ipc::signal(&self.k, *bell);
                }
            }
        }

        fn hear(
            &mut self,
            reply: Cap<Reply>,
            request: Request,
            room: &mut [u64; ROOM],
        ) -> Option<()> {
            let second = self.second();
            let heard = self.stack.handle(request, room, second);
            if let Some(held) = heard.ends.and_then(|app| self.replies.take(app)) {
                self.say(held, (REFUSED, &[]), None);
            }
            match heard.answer {
                Answer::Now(label, count) => {
                    self.say(reply, (label, room.get(..count)?), None);
                }
                Answer::Bell(whose, count) => {
                    let has = *self.listens.get(whose)?;
                    let bell = (*self.bells.get(whose)?).filter(|_| !has);
                    let words = room.get(..count)?;
                    self.say(reply, (DONE, words), bell.map(|bell| bell.slot()));
                }
                Answer::Later(app) => {
                    *self.replies.of.get_mut(usize::from(app))? = Some(reply);
                }
            }
            Some(())
        }

        /// Answer. Whoever is gone by now, or takes no bell, is that one's
        /// own matter.
        fn say(&mut self, to: Cap<Reply>, (label, words): (u16, &[u64]), bell: Option<SlotAddr>) {
            let caps = bell.map(|bell| (bell, Transfer::Copy(Rights::READ)));
            let message = Message {
                label,
                words,
                caps: caps.as_slice(),
            };
            // What rings meanwhile is heard here, and by nothing after this.
            let mut rang = 0;
            let _ = ipc::hand_over(&self.k, to, &self.nobody, &message, &mut rang);
            self.lane.rang |= rang != 0;
        }
    }
}
