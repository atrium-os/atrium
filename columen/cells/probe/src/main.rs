//! A cell of the tests. It makes one call to whoever started it, with
//! what it finds of itself, and ends by a fault: what it says is
//! held against what it must be by the root task's tour
//! (`columen_root_task::tour`).
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Error, ObjectType, Rights, SlotAddr, Transfer, FOREVER};
    use columen_memory::client::Account;
    use columen_rt::arch::own::{counter, held, hold, nought_then, stop, touch};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Reply, Sched, Thread, Untyped};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::Started;
    use columen_rt::Gate;
    use columen_scheduler::client::{No, Way};
    use columen_scheduler::Class;
    use core::sync::atomic::{AtomicU64, Ordering};

    include!(concat!(env!("OUT_DIR"), "/LISTED.rs"));

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// Words that are only read: more than a page of them and no two
    /// alike, so that a page in another's place is seen.
    static READ: [u64; 700] = words();

    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
    const fn words() -> [u64; 700] {
        // Worked out when this is compiled: an index that is wrong is
        // no program.
        let mut words = [0u64; 700];
        let mut word = 1u64;
        let mut n = 0;
        while n < words.len() {
            word = word.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            words[n] = word;
            n += 1;
        }
        words
    }

    /// What it begins with in the program's file, and is written.
    static WRITTEN: AtomicU64 = AtomicU64::new(0x1234);
    /// What the file has nothing for: noughts, over several pages.
    static NOUGHT: [AtomicU64; 1500] = [const { AtomicU64::new(0) }; 1500];

    fn main(started: Started) -> ! {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let numbers = started.record.all(Given::Service).map(|(_, number)| number);
        for number in numbers.filter(|number| number & A_MILLI != 0) {
            MILLI.store(number ^ A_MILLI, Ordering::Relaxed);
        }
        let read = READ.iter().enumerate().fold(0u64, |sum, (n, word)| {
            let turn = u32::try_from(n).unwrap_or(0) & 63;
            sum.wrapping_add(word.rotate_left(turn))
        });
        let before = WRITTEN.fetch_add(1, Ordering::Relaxed);
        let mut nought = 0u64;
        for word in &NOUGHT {
            nought |= word.fetch_add(1, Ordering::Relaxed);
        }
        let on_the_stack = u64::try_from((&raw const nought).addr()).unwrap_or(0);
        let (stack, end) = started.record.stack();
        let Some((parent, number)) = started.record.given(Given::Parent) else {
            stop()
        };
        let service = |of: u64| {
            let mut services = started.record.all(Given::Service);
            services.find(|(_, number)| *number == of).map(|(at, _)| at)
        };
        if let (Some(thread), Some(time)) = (service(STARTS_AGAIN), service(ITS_TIME)) {
            starts_again(&k, Cap::at(thread), Cap::at(time));
        }
        if let Some((serves, _)) = started.record.given(Given::Serves) {
            // Its Reply object, or memory to make one.
            let reply = match started.record.given(Given::Service) {
                Some((reply, KEEPER)) => reply,
                _ => own_reply(&k, &started).unwrap_or_else(|| stop()),
            };
            keeper(&k, Cap::at(serves), Cap::at(reply));
        }
        if let Some((way, CHOOSER)) = started.record.given(Given::Service) {
            choose(&k, Cap::at(parent), &started, Way(Cap::at(way)));
        }
        if let Some((server, WORKER)) = started.record.given(Given::Service) {
            worker(&k, Cap::at(parent), Cap::at(server));
        }
        if let Some((manager, HOG)) = started.record.given(Given::Service) {
            hog(&k, Cap::at(manager));
        }
        if let Some((loader, how @ (PESTER | PESTERS_ON | CUTS_OFF | CUTS_IN_TURN))) =
            started.record.given(Given::Service)
        {
            let mut services = started.record.all(Given::Service);
            let other = services.find(|(_, number)| *number != how && number & A_MILLI == 0);
            pester(&k, Cap::at(parent), (Cap::at(loader), how), other);
        }
        if let Some((loader, how @ (ASKS | ASKS_AND_WORKS))) = started.record.given(Given::Service)
        {
            asks(&k, Cap::at(loader), how == ASKS_AND_WORKS);
        }
        if let Some((own, _)) = started.record.given(Given::Account) {
            pages(&k, Cap::at(parent), Account(Cap::at(own)));
        }
        let words = [
            number,
            before,
            WRITTEN.load(Ordering::Relaxed),
            nought,
            read,
            u64::from((stack..end).contains(&on_the_stack)),
            full(&k),
        ];
        let say = Message {
            label: 1,
            words: &words,
            caps: &[],
        };
        // The answer says it was heard, and whether it is to go on
        // for ever. Else a fault of its own ends it.
        let answer = ipc::call(&k, Cap::at(parent), &say, FOREVER);
        if let Ok(a) = answer.as_ref() {
            if a.label == PACE {
                pace(&k, Cap::at(parent), a.first);
            }
        }
        while answer.is_ok_and(|a| a.label == STAY) {
            core::hint::spin_loop();
        }
        stop()
    }

    /// How many counts of the time counter a millisecond has, as whoever
    /// started this says it: it has no clock. As many as the software
    /// machine's where nobody does.
    static MILLI: AtomicU64 = AtomicU64::new(1_000_000);
    /// A service with this in its number is there for that: the rest of the
    /// number says it.
    const A_MILLI: u64 = 1 << 62;

    /// So many nanoseconds in counts.
    fn nanos(nanoseconds: u64) -> u64 {
        let milli = MILLI.load(Ordering::Relaxed);
        nanoseconds.saturating_mul(milli) / 1_000_000
    }

    /// Work until this thread ran so many counts itself: a step of `long`
    /// or more from one look at the counter to the next is somebody
    /// else's.
    fn run(counts: u64, long: u64) {
        let (mut ran, mut last) = (0u64, counter());
        while ran < counts {
            let now = counter();
            let step = now.saturating_sub(last);
            if step < long {
                ran = ran.saturating_add(step);
            }
            last = now;
        }
    }

    /// The number of a service that is a server to work with, and of the
    /// way of one who says who is in front.
    const WORKER: u64 = 5;
    const CHOOSER: u64 = 6;

    /// A Reply object from the memory it was given, where a slot is
    /// free.
    fn own_reply<G: Gate>(k: &Kernel<'_, G>, started: &Started) -> Option<SlotAddr> {
        let memory: Untypeds = Untypeds::of_record(&started.record, Given::Memory)?;
        let mut slots: Slots<1> = Slots::of_record(&started.record)?;
        let reply: Cap<Reply> = memory.make(k, &mut slots, 0).ok()?;
        Some(reply.slot())
    }

    /// Say who is in front, as often as it is told a name, and how that
    /// went with the next call: 1 for done, and in the second word
    /// whether it was refused a time, which it asks for once.
    fn choose<G: Gate>(k: &Kernel<'_, G>, parent: Cap<Endpoint>, started: &Started, way: Way) -> ! {
        let mut slots: Option<Slots<1>> = Slots::of_record(&started.record);
        let Some((_, free)) = slots.as_mut().and_then(Slots::take) else {
            stop()
        };
        let mine = (1, Class::Shared);
        let slice = nanos(1 << 20);
        let time = way.time(k, mine, (slice, slice), None, free, FOREVER);
        let refused = u64::from(time == Err(No::Refused));
        let mut done = 0u64;
        loop {
            let say = Message {
                label: 6,
                words: &[done, refused],
                caps: &[],
            };
            let Ok(name) = ipc::call(k, parent, &say, FOREVER) else {
                stop()
            };
            let [name, ..] = name.first;
            done = u64::from(way.front(k, Some(name), FOREVER).is_ok());
        }
    }

    /// Rounds of work, half of it its own and half done by a server it
    /// calls, whenever it is told how many: the work, the period, the
    /// rounds and when the first begins. With the next call it says the
    /// longest a round took from its beginning, and how many went
    /// wrong.
    fn worker<G: Gate>(k: &Kernel<'_, G>, parent: Cap<Endpoint>, server: Cap<Endpoint>) -> ! {
        let (mut longest, mut odd) = (0u64, 0u64);
        loop {
            let say = Message {
                label: 7,
                words: &[longest, odd],
                caps: &[],
            };
            let Ok(told) = ipc::call(k, parent, &say, FOREVER) else {
                stop()
            };
            let [work, period, rounds, mut begin, ..] = told.first;
            (longest, odd) = (0, 0);
            for round in 0..rounds {
                // Until then: a call that the root task does not hear, or
                // answers at once when it listens for somebody else.
                let nothing = Message::empty(5);
                let mut waited = ipc::call(k, parent, &nothing, begin);
                while waited.is_ok() && counter() < begin {
                    waited = ipc::call(k, parent, &nothing, begin);
                }
                let late = Err(columen_rt::Error::Kernel(Error::TimedOut));
                run(work / 2, period >> 9);
                let ask = Message {
                    label: 1,
                    words: &[round, work / 2],
                    caps: &[],
                };
                let done = ipc::call(k, server, &ask, FOREVER);
                let fine = done.is_ok_and(|a| a.first.starts_with(&[0, round]));
                odd = odd.saturating_add(u64::from(!fine || waited != late));
                longest = longest.max(counter().saturating_sub(begin));
                begin = begin.saturating_add(period);
            }
        }
    }

    /// The label of the answer after which it goes on for ever.
    const STAY: u16 = 9;
    /// The label of the answer after which it works at a pace.
    const PACE: u16 = 7;

    /// So many counts of work in every period, so many times, and how
    /// often that was not done within it, and the longest it took. It
    /// waits for each period with a call that nobody hears, until its
    /// deadline.
    fn pace<G: Gate>(
        k: &Kernel<'_, G>,
        parent: Cap<Endpoint>,
        [work, period, rounds, ..]: [u64; 6],
    ) -> ! {
        let mut release = counter().saturating_add(period);
        let (mut missed, mut longest, mut odd) = (0u64, 0u64, 0u64);
        for _ in 0..rounds {
            let nothing = Message {
                label: 5,
                words: &[],
                caps: &[],
            };
            let waited = ipc::call(k, parent, &nothing, release);
            if !waited.is_err_and(|e| e == columen_rt::Error::Kernel(Error::TimedOut)) {
                odd = odd.saturating_add(1);
            }
            run(work, period >> 9);
            let took = counter().saturating_sub(release);
            longest = longest.max(took);
            if took > period {
                missed = missed.saturating_add(1);
            }
            release = release.saturating_add(period);
        }
        let say = Message {
            label: 4,
            words: &[rounds, missed, longest, odd],
            caps: &[],
        };
        let _ = ipc::call(k, parent, &say, FOREVER);
        stop()
    }

    /// Which of the first 64 slots of its CNode have something in
    /// them, a bit for each: what is asked of each is refused, and
    /// why says it.
    fn full<G: Gate>(k: &Kernel<'_, G>) -> u64 {
        let mut full = 0u64;
        for n in 0..64u32 {
            let slot = SlotAddr::root(n);
            // Into the slot itself, which is not empty if this is
            // something frames can be made from.
            let made = Cap::<Untyped>::at(slot).retype(k, ObjectType::Frame, 12, &[slot]);
            let empty = [Error::EmptySlot, Error::InvalidSlot].map(columen_rt::Error::Kernel);
            if !made.is_err_and(|e| empty.contains(&e)) {
                full |= 1 << n;
            }
        }
        full
    }

    /// The number beside the Reply object of one that serves.
    const KEEPER: u64 = 4;
    /// What the server below keeps in its memory.
    static KEPT: AtomicU64 = AtomicU64::new(0);

    /// Serve calls of a word and a number of counts to work for. A
    /// word is kept in memory and in a vector register from each call's
    /// beginning to its end, and another from there to the next call's
    /// beginning: a core it leaves in between has an old one. An answer
    /// says how often either was not as kept, ever, and the call's word.
    fn keeper<G: Gate>(k: &Kernel<'_, G>, serves: Cap<Endpoint>, reply: Cap<Reply>) -> ! {
        let keep = |word: u64| {
            hold(word);
            KEPT.store(word, Ordering::Relaxed);
            word
        };
        let is = |word: u64| held() == word && KEPT.load(Ordering::Relaxed) == word;
        let mut odd = 0u64;
        let mut word = keep(1);
        let mut served = ipc::recv(k, serves, reply, FOREVER);
        loop {
            let Ok(Heard::Message(call)) = served.heard else {
                odd = odd.saturating_add(1);
                served = ipc::recv(k, serves, reply, FOREVER);
                continue;
            };
            odd = odd.saturating_add(u64::from(!is(word)));
            let [asked, counts, ..] = call.first;
            word = keep(asked);
            run(counts, (counts >> 3).max(1));
            odd = odd.saturating_add(u64::from(!is(word)));
            word = keep(!asked);
            let answer = Message {
                label: 0,
                words: &[odd, asked],
                caps: &[],
            };
            let Ok(next) = ipc::reply_recv(k, reply, serves, &answer, FOREVER) else {
                stop()
            };
            served = next;
        }
    }

    /// The number of a service that is the memory manager, to be asked
    /// for accounts that are not taken.
    const HOG: u64 = 3;

    /// Open accounts for ever, and say no place for what the answer
    /// hands over: each is one the memory manager has to take back.
    fn hog<G: Gate>(k: &Kernel<'_, G>, manager: Cap<Endpoint>) -> ! {
        loop {
            let open = Message {
                label: columen_memory::calls::OPEN,
                words: &[1],
                caps: &[],
            };
            let _ = ipc::call(k, manager, &open, FOREVER);
        }
    }

    /// The numbers of a service that is the loader, to be asked for its
    /// state for ever, which it answers alone: one call right after the
    /// other, or with a little work of its own in between.
    const ASKS: u64 = 7;
    const ASKS_AND_WORKS: u64 = 8;

    /// Ask the loader for its state for ever.
    fn asks<G: Gate>(k: &Kernel<'_, G>, loader: Cap<Endpoint>, works: bool) -> ! {
        const STATE: u16 = 7;
        let state = Message {
            label: STATE,
            words: &[],
            caps: &[],
        };
        loop {
            if ipc::call(k, loader, &state, FOREVER).is_err() {
                stop()
            }
            if works {
                run(nanos(1 << 18), nanos(1 << 17));
            }
        }
    }

    /// The numbers of two services that are a thread and the time bound
    /// to it.
    const STARTS_AGAIN: u64 = 9;
    const ITS_TIME: u64 = 10;

    /// Stop that thread and start it again, and take its time from it
    /// and give it back, in turn, each time this one has the core: what
    /// a program may try with a thread of its own to be rid of the
    /// turns that one owes.
    fn starts_again<G: Gate>(k: &Kernel<'_, G>, thread: Cap<Thread>, time: Cap<Sched>) -> ! {
        loop {
            ipc::yield_now(k);
            if thread.suspend(k).is_err() || thread.resume(k).is_err() {
                stop()
            }
            ipc::yield_now(k);
            if time.unbind(k).is_err() || thread.bind_sched(k, time).is_err() {
                stop()
            }
        }
    }

    /// The number of a service that is the loader, to be asked again
    /// and again.
    const PESTER: u64 = 2;
    /// The same, but it never says how it went and goes on.
    const PESTERS_ON: u64 = 11;
    /// That too, and it breaks each call off soon after it was made, and
    /// waits for a while: all else that is done for it is not on its time.
    const CUTS_OFF: u64 = 12;
    /// The same call by call, each when its parent lets it: in turn one
    /// for which the loader does nothing and one that is long work.
    const CUTS_IN_TURN: u64 = 13;
    /// How long it waits, in nanoseconds.
    const WAITS: u64 = 5_000_000;
    /// After so many calls that were cut short, and one of each kind
    /// that was not, it says how it went.
    const CUT: u64 = 16;

    /// Begin a cell with the loader, send a file that is none, and end
    /// it, over and over, while whoever started this one takes its
    /// time away. A call that this one's time was lent for at that
    /// moment ends with `Cancelled`: those are counted, and those that
    /// were answered, and any others; and which labels were done.
    ///
    /// With a time and the number of a cell that runs, it gives that
    /// cell this time over and over instead.
    ///
    /// (The labels are the loader's, `columen_loader::calls`: that
    /// crate is built with this program's file in its list.)
    fn pester<G: Gate>(
        k: &Kernel<'_, G>,
        parent: Cap<Endpoint>,
        (loader, how): (Cap<Endpoint>, u64),
        other: Option<(SlotAddr, u64)>,
    ) -> ! {
        const BEGIN: u16 = 1;
        const FILE: u16 = 2;
        const END: u16 = 6;
        const FAILED: u16 = 4;
        const RETIME: u16 = 8;
        const WORDS: usize = 200;
        const PARTS: u64 = 8;
        const BYTES: u64 = 1600;
        let [a, b, c, d] = LISTED;
        let begin = [1, PARTS * BYTES, 2, 5, 14, 0, a, b, c, d];
        /// Of no request: the loader looks at it and says no.
        const NONE: u16 = 99;
        // How soon it breaks one off: when the loader has just begun,
        // however fast the processor is. The way there is less than half
        // of a call for which nothing is done.
        let mut quickest = u64::MAX;
        let cuts = how == CUTS_OFF || how == CUTS_IN_TURN;
        if cuts {
            for _ in 0..16u32 {
                let from = counter();
                let _ = ipc::call(k, loader, &Message::empty(NONE), FOREVER);
                quickest = quickest.min(counter().saturating_sub(from));
            }
        }
        let after = quickest.saturating_mul(3) / 4;
        let ends = how == PESTER;
        let (mut done, mut cut, mut odd) = (0u64, 0u64, 0u64);
        // A bit for each label that was done once.
        let mut labels = 0u64;
        // How long the last call was under way: alone on its core, what
        // this cell ran for it.
        let mut took = 0u64;
        let all: u64 = if other.is_some() {
            1 << RETIME
        } else {
            1 << BEGIN | 1 << FILE | 1 << END
        };
        let mut ask = |label: u16, words: &[u64], caps: &[(SlotAddr, Transfer)]| {
            let say = Message { label, words, caps };
            if how == CUTS_IN_TURN {
                let waits = Message {
                    label: 9,
                    words: &[took],
                    caps: &[],
                };
                let _ = ipc::call(k, parent, &waits, FOREVER);
            }
            let from = counter();
            // In turn, the one for which nothing is done is let go to its
            // end: then no reserve has a part in it, on any machine.
            let whole = how == CUTS_IN_TURN && label == NONE;
            let until = if cuts && !whole {
                from.saturating_add(after)
            } else {
                FOREVER
            };
            let answer = ipc::call(k, loader, &say, until);
            took = counter().saturating_sub(from);
            if how == CUTS_OFF {
                // Its parent does not listen: it is a wait.
                let until = counter().saturating_add(nanos(WAITS));
                let _ = ipc::call(k, parent, &Message::empty(9), until);
            }
            match answer {
                Ok(a) if a.label != FAILED => {
                    done = done.saturating_add(1);
                    if a.label == 0 {
                        labels |= 1u64.checked_shl(label.into()).unwrap_or(0);
                    }
                }
                Err(columen_rt::Error::Kernel(Error::Cancelled)) => cut = cut.saturating_add(1),
                _ => odd = odd.saturating_add(1),
            }
            if ends && (cut >= CUT && labels == all || odd > CUT) {
                let say = Message {
                    label: 3,
                    words: &[done, cut, odd, labels],
                    caps: &[],
                };
                let _ = ipc::call(k, parent, &say, FOREVER);
                stop()
            }
            answer.map_or(1, |a| a.first[0])
        };
        loop {
            if let Some((time, cell)) = other {
                let change = Rights::READ.union(Rights::WRITE);
                ask(RETIME, &[cell], &[(time, Transfer::Copy(change))]);
                continue;
            }
            if how == CUTS_IN_TURN {
                ask(NONE, &[], &[]);
                // Not each of these is long work: a cell that is still
                // there is not begun, and one that is gone has no end.
                for _ in 0..2 {
                    ask(BEGIN, &begin, &[]);
                    ask(END, &[1], &[]);
                }
                continue;
            }
            ask(BEGIN, &begin, &[]);
            for n in 0..PARTS {
                let mut part = [n; WORDS + 2];
                part[0] = 1;
                part[1] = n.saturating_mul(BYTES);
                ask(FILE, &part, &[]);
            }
            for _ in 0..1000 {
                if ask(END, &[1], &[]) == 0 {
                    break;
                }
            }
        }
    }

    /// Get pages, write them, say so, and touch them once more after
    /// the answer: by then they may be gone.
    fn pages<G: Gate>(k: &Kernel<'_, G>, parent: Cap<Endpoint>, own: Account) {
        let Ok((at, pages)) = own.get(k, 3, FOREVER) else {
            stop()
        };
        let words = usize::try_from(pages).unwrap_or(0).saturating_mul(512);
        // SAFETY: the memory manager just gave them to this cell, to
        // be read and written, and no other code here knows of them.
        let nought = unsafe { nought_then(at, words, 0x5a5a) };
        let say = Message {
            label: 2,
            words: &[at, pages, u64::from(nought)],
            caps: &[],
        };
        let _ = ipc::call(k, parent, &say, FOREVER);
        // SAFETY: a page of this cell's, or none by now: then the cell
        // ends here, which is what is looked for.
        let _ = unsafe { touch(at) };
    }
}
