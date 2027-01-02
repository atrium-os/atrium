//! The cell that looks up names for the apps of one persona
//! (docs/spec/columen-names.md). It hears its apps and its stack in one
//! receive, and runs on its own time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, Error as Status, FOREVER, NO_WAIT};
    use columen_filter::address::Address;
    use columen_filter::lines::Lines;
    use columen_filter::packet::Kind;
    use columen_filter::queue::Queue;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_names::calls::{ASK_ROOM, DONE, REFUSED, TO_LOG, TO_STACK};
    use columen_names::post::{Broken, Post, Slots as Memory};
    use columen_names::questions::{Open, Questions, Sockets, MOST_OPEN};
    use columen_names::service::{Answer, Names, Request};
    use columen_names::MOST_APPS;
    use columen_net::{Give, Wakes, SLOT};
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Reply};
    use columen_rt::ipc::{self, HandedOver, Heard, Message, Nobody};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::secret::Secret;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, Service, Serving, Shared, Started, With};
    use columen_rt::{cell_entry, Error};
    use columen_stack::client::Stack;
    use columen_stack::work::MOST_APP_SLOTS;
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of.
    /// The apps ask the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static OPEN: Rows<[Option<Open>; MOST_OPEN], MOST_APPS> = Rows::new();

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;
    /// Of 64 slots each: one for each app, and a few for itself.
    const WORDS: usize = 1;
    /// How long until a stack is asked again that didn't answer, as a part
    /// of a second.
    const AGAIN: u64 = 5;
    /// How long the stack may take at most, in seconds: one that is started
    /// again has to be waited for, but the apps wait for this cell all the
    /// while, each for some seconds only.
    const ANSWERS: u64 = 2;
    /// How long the log may take, as a part of a second.
    const LOGS: u64 = 50;
    /// What is said in the log, each with a number that grows. Never a name.
    const TEXTS: [&str; 4] = [
        "no server answers, or none that can help",
        "answers that are to no question of ours",
        "a server leaves out large letters or cookie",
        "the stack ended, or said what can't be",
    ];
    /// What the stack is to wake it for: also for what was sent, as a question
    /// may wait for such a slot.
    const HEARS: Wakes = Wakes {
        filled: true,
        sent: true,
    };

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    /// The memory that is shared with the stack.
    struct Region(Mapped);

    impl Region {
        fn of(slot: u8) -> Option<usize> {
            usize::from(slot).checked_mul(usize::try_from(SLOT).ok()?)
        }
    }

    impl Memory for Region {
        fn read(&self, slot: u8, into: &mut [u8]) -> Option<()> {
            self.0.read_bytes(Region::of(slot)?, into)
        }

        fn write(&mut self, slot: u8, bytes: &[u8]) -> Option<()> {
            self.0.write_bytes(Region::of(slot)?, bytes)
        }
    }

    /// The sockets, which are the stack's.
    struct Opens<'s, 'k> {
        k: &'s Own<'k>,
        stack: Stack,
        epoch: u64,
        /// One may not be closed: with the next epoch all are.
        lost: bool,
    }

    impl Sockets for Opens<'_, '_> {
        fn open(&mut self, server: Address) -> Option<u64> {
            let only = Some((server, 53));
            let what = (Kind::Udp, only);
            // If the stack has ended, the next exchange says so too.
            let opened = self.stack.open(self.k, self.epoch, what, counter());
            opened.ok().map(|(number, _)| number)
        }

        fn close(&mut self, number: u64) {
            let closed = self.stack.close(self.k, (self.epoch, number), counter());
            self.lost |= closed.is_err();
        }
    }

    /// The stack, as far as it is known.
    struct Lane {
        stack: Stack,
        /// How many slots are shared with it.
        slots: u8,
        region: Region,
        /// The epoch, and the slots, if there is a stack.
        begun: Option<(u64, Post)>,
        /// How often one ended, or said what can't be.
        ended: u64,
        /// The number of changes that is known, and of networks.
        changes: Option<u64>,
        networks: Option<(u64, [[u8; 4]; 3])>,
        /// When to look for one.
        next: u64,
        /// It has rung since it was asked last.
        rang: bool,
        hz: u64,
    }

    /// The stack says what can't be, or nothing.
    struct Lost;

    impl From<Broken> for Lost {
        fn from(_: Broken) -> Lost {
            Lost
        }
    }

    impl Lane {
        /// Look whether there is a stack, if it is time for that.
        fn look(&mut self, k: &Own<'_>) {
            let now = counter();
            if self.begun.is_some() || !self.rang && now < self.next {
                return;
            }
            self.rang = false;
            self.next = now.saturating_add(self.hz.checked_div(AGAIN).unwrap_or(0));
            let Ok(begun) = self.stack.begin_listening(k, now) else {
                return;
            };
            let post = Post::new(begun.many).filter(|_| begun.many <= self.slots);
            self.begun = post.map(|post| (begun.epoch, post));
            (self.changes, self.networks) = (None, None);
            self.rang = self.begun.is_some();
        }

        /// Whether something could be sent if it was to be.
        fn can_send(&self) -> bool {
            self.begun.as_ref().is_some_and(|(_, post)| post.can_send())
        }

        /// Give it what there is for it, and have back what it is done with,
        /// if there is a reason to. Whether something came back.
        fn exchange(&mut self, k: &Own<'_>, names: &mut Names) -> bool {
            let Some((epoch, post)) = self.begun else {
                return false;
            };
            let due = post.can_send() && names.questions.next(true) <= counter();
            if !core::mem::take(&mut self.rang) && !due {
                return false;
            }
            if let Ok((post, came)) = self.exchanges(k, (epoch, post), names) {
                self.begun = Some((epoch, post));
                return came;
            }
            // Another one is there, or will be. It rings when it is.
            self.begun = None;
            self.ended = self.ended.saturating_add(1);
            names.network(None, counter());
            false
        }

        fn exchanges(
            &mut self,
            k: &Own<'_>,
            (epoch, mut post): (u64, Post),
            names: &mut Names,
        ) -> Result<(Post, bool), Lost> {
            let stack = self.stack;
            let mut gives = [(0u8, Give::Fill); MOST_APP_SLOTS];
            let mut sockets = Opens {
                k,
                stack,
                epoch,
                lost: false,
            };
            let with = (&mut self.region, &mut sockets);
            let count = post.gives(&mut names.questions, with, counter(), &mut gives)?;
            if sockets.lost {
                return Err(Lost);
            }
            let gives = gives.get(..count).unwrap_or(&[]);
            let backs = stack.exchange(k, (epoch, HEARS), gives, counter());
            let backs = backs.map_err(|_| Lost)?;
            let mut came = false;
            for back in backs.iter() {
                came = true;
                post.back(back, &mut names.questions, &self.region, counter())?;
            }
            if self.changes != Some(backs.changes) {
                let about = stack.about(k, counter()).map_err(|_| Lost)?;
                self.changes = Some(about.changes);
                let is = Some((about.networks, about.names));
                if self.networks != is {
                    self.networks = is;
                    names.network(Some(&about), counter());
                }
            }
            Ok((post, came))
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
        let nobody = Nobody::make(&k, &memory, &mut slots).ok()?;

        let mut space = started.own_space()?;
        let shared = Shared::of_record(record, With::Service(TO_STACK))?;
        let many = 1u32.checked_shl(shared.bits.into())?.checked_div(SLOT)?;
        let (frame, bits) = (shared.frame, shared.bits);
        let region = space.map(&memory, &mut slots, frame, bits, Access::Write);
        let region = Region(region.ok()?);
        // One receives, and one is there for each app that waits. They are
        // made when they are needed first.
        let first: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;

        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, hz, ..] = answer.first;
        if answer.label != HEARD || hz == 0 {
            return None;
        }
        let stack = Service::of_record(record, TO_STACK)?;
        let stack = Stack(Service {
            patience: stack.patience.min(hz.saturating_mul(ANSWERS)),
            ..stack
        });
        let open = OPEN.take([None; MOST_OPEN])?.try_into().ok()?;
        // The counter goes on over all instances, so none draws the numbers of
        // the one before.
        let questions = Questions::new(open, secret, counter(), hz);
        let log = Service::of_record(record, TO_LOG).map(|log| Service {
            patience: hz.checked_div(LOGS).unwrap_or(0),
            ..log
        });
        serving.say(started.buffer).ok()?;
        let mut whole = Whole {
            k,
            endpoint: serving.endpoint,
            nobody,
            free: first,
            held: [None; MOST_APPS],
            spare: Queue::NONE,
            memory,
            slots,
            names: Names::new(epoch, questions),
            lane: Lane {
                stack,
                slots: u8::try_from(many).unwrap_or(u8::MAX),
                region,
                begun: None,
                ended: 0,
                changes: None,
                networks: None,
                next: 0,
                rang: false,
                hz,
            },
            says: Says::new(log, Some(serving)),
            which: Lines::new(hz),
        };
        whole.run()
    }

    struct Whole<'a> {
        k: Own<'a>,
        endpoint: Cap<Endpoint>,
        nobody: Nobody,
        /// The Reply object that receives.
        free: Cap<Reply>,
        /// Those that hold an app's call.
        held: [Option<Cap<Reply>>; MOST_APPS],
        /// Those that hold nobody.
        spare: Queue<Cap<Reply>, MOST_APPS>,
        memory: Untypeds,
        slots: Slots<WORDS>,
        names: Names,
        lane: Lane,
        says: Says,
        which: Lines<{ TEXTS.len() }>,
    }

    impl Whole<'_> {
        fn run(&mut self) -> Option<()> {
            let mut failed = 0u32;
            let mut busy = false;
            loop {
                let until = if busy {
                    NO_WAIT
                } else {
                    let look = match self.lane.begun {
                        Some(_) => u64::MAX,
                        None => self.lane.next,
                    };
                    let next = self.names.questions.next(self.lane.can_send());
                    next.min(look).min(self.which.next())
                };
                match ipc::recv(&self.k, self.endpoint, self.free, until).heard {
                    Ok(Heard::Message(m)) => {
                        let mut words = [0; ASK_ROOM];
                        for (n, word) in words.iter_mut().enumerate().take(m.words.into()) {
                            *word = m.word(&self.k, n).unwrap_or(0);
                        }
                        let request = Request {
                            badge: m.badge,
                            label: m.label,
                            count: m.words.into(),
                        };
                        self.hear(request, &words);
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
                busy = self.turn();
            }
        }

        /// What is to be done by now, and who is to hear of it. Whether there
        /// is more to do.
        fn turn(&mut self) -> bool {
            self.lane.look(&self.k);
            self.names.questions.is_late(counter());
            let came = self.lane.exchange(&self.k, &mut self.names);
            while let Some((app, heard)) = self.names.answers() {
                let (words, count) = heard.words();
                let words = words.get(..count).unwrap_or(&[]);
                let went = self.take(app).and_then(|r| self.say(r, (DONE, words)));
                self.names.arrived(app, heard.number, went);
            }
            self.lines();
            came || self.lane.rang
        }

        /// Say one line that is new.
        fn lines(&mut self) {
            let questions = &self.names.questions;
            let all = [
                questions.nobody,
                questions.strange,
                questions.less,
                self.lane.ended,
            ];
            let now = counter();
            for (n, is) in all.iter().enumerate() {
                self.which.sees(n, *is, now, (10, 0));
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

        /// The Reply object that holds this app's call, which is to be
        /// answered now.
        fn take(&mut self, app: usize) -> Option<Cap<Reply>> {
            let reply = self.held.get_mut(app)?.take()?;
            // There is a place for each.
            let _ = self.spare.put(reply);
            Some(reply)
        }

        /// This app waits, and another object receives from now on. If there
        /// is none, it is refused: it has asked for more than there is.
        fn holds(&mut self, app: usize) -> Option<()> {
            let other = match self.spare.take() {
                Some(other) => other,
                None => self.memory.make(&self.k, &mut self.slots, 0).ok()?,
            };
            *self.held.get_mut(app)? = Some(core::mem::replace(&mut self.free, other));
            Some(())
        }

        fn hear(&mut self, request: Request, words: &[u64; ASK_ROOM]) {
            let handled = self.names.handle(request, words, counter());
            if let Some(held) = handled.ends.and_then(|app| self.take(app)) {
                let _ = self.say(held, (REFUSED, &[]));
            }
            match handled.answer {
                Answer::Now(label, words, count) => {
                    let words = words.get(..count).unwrap_or(&[]);
                    let _ = self.say(self.free, (label, words));
                }
                Answer::Later(app) => {
                    if self.holds(app).is_none() {
                        self.names.arrived(app, 0, None);
                        let _ = self.say(self.free, (REFUSED, &[]));
                    }
                }
            }
        }

        /// Answer. Whoever is gone by now is that one's own matter.
        fn say(&mut self, to: Cap<Reply>, (label, words): (u16, &[u64])) -> Option<HandedOver> {
            let message = Message {
                label,
                words,
                caps: &[],
            };
            // What rings meanwhile is heard here, and by nothing after this.
            let mut rang = 0;
            let went = ipc::hand_over(&self.k, to, &self.nobody, &message, &mut rang);
            self.lane.rang |= rang != 0;
            went.ok()
        }
    }
}
