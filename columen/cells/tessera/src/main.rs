//! The store's program: it reads the Tessera volume on one disk, by the
//! disk driver's leave, and serves the files on it on its clients' time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, FOREVER};
    use columen_disk::client::{Sectors, Size, Wide};
    use columen_files::blocks::{Blocks, Disk, Held};
    use columen_files::calls::ROOM;
    use columen_files::service::{Client, Request, Service as Files, Shares};
    use columen_files::{Damage, Run};
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, Service, Serving, Shared, Started, With};
    use columen_supervisor::calls::{HEARD, READY};
    use columen_supervisor::places::PLACES;
    use columen_tessera::packs::MOST_BLOB;
    use columen_tessera::volume::{Node, Slot, Tessera, MANIFESTS};
    use columen_tessera::{TO_DISK, TO_LOG};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: it starts the next one.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;
    /// How many clients it serves, each of which may share memory with it.
    const CLIENTS: usize = 8;
    /// How many damaged places it names in the log.
    const NAMED: usize = 16;

    static HELD: Rows<Held, 64> = Rows::new();
    static BLOBS: Rows<u8, { (MANIFESTS + 1) * MOST_BLOB }> = Rows::new();
    static OPEN: Rows<Client<Node>, CLIENTS> = Rows::new();

    type Own<'a> = Kernel<'a, TrapPage>;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// The disk, and the memory that its driver reads into.
    struct Medium<'a> {
        k: Own<'a>,
        disk: Sectors,
        memory: Mapped,
        bytes: usize,
        /// What disk it is, once it has said so.
        is: Option<(Size, Wide)>,
    }

    impl Medium<'_> {
        /// It is asked first what it is, and again after whatever went
        /// wrong: until it has answered, it may still be at work for the
        /// call before.
        fn is(&mut self) -> Option<(Size, Wide)> {
            if self.is.is_none() {
                self.is = Wide::over(&self.k, self.disk, self.memory, counter()).ok();
            }
            self.is
        }
    }

    impl Disk for Medium<'_> {
        fn sectors(&mut self) -> Option<u64> {
            self.is().map(|(size, _)| size.sectors)
        }

        fn room(&self) -> usize {
            self.bytes
        }

        /// Twice at most: a driver that was started again has lost nothing
        /// that matters to whoever only reads.
        fn read(&mut self, first: u64, count: u64) -> bool {
            (0..2).any(|_| {
                let Some((size, wide)) = self.is() else {
                    return false;
                };
                let read = wide.read(&self.k, (first, count), 0, counter());
                let good = read == Ok(size.epoch);
                if !good {
                    self.is = None;
                }
                good
            })
        }

        fn copy(&self, at: usize, into: &mut [u8]) -> bool {
            let (words, rest) = into.as_chunks_mut::<4>();
            let mut next = (at..).step_by(4);
            for (to, at) in words.iter_mut().zip(&mut next) {
                let Some(word) = self.memory.read32(at) else {
                    return false;
                };
                *to = word.to_le_bytes();
            }
            let Some(last) = next.next() else {
                return false;
            };
            (last..).zip(rest).all(|(at, to)| {
                let byte = self.memory.read8(at);
                *to = byte.unwrap_or(0);
                byte.is_some()
            })
        }

        fn now(&self) -> u64 {
            counter()
        }
    }

    /// What it shares with clients, by their entries.
    struct Regions([Option<(usize, u64, Mapped)>; CLIENTS]);

    impl Regions {
        fn of(&self, entry: usize) -> Option<&(usize, u64, Mapped)> {
            self.0.iter().flatten().find(|(of, ..)| *of == entry)
        }
    }

    impl Shares for Regions {
        fn room(&self, entry: usize) -> u64 {
            self.of(entry).map_or(0, |(_, bytes, _)| *bytes)
        }

        fn put(&mut self, entry: usize, at: u64, what: Run<'_>) {
            let (Some((.., memory)), Ok(at)) = (self.of(entry), usize::try_from(at)) else {
                return;
            };
            match what {
                Run::Bytes(bytes) => put(memory, at, bytes),
                Run::Noughts(count) => {
                    let mut left = usize::try_from(count).unwrap_or(usize::MAX);
                    let mut at = at;
                    let noughts = [0u8; 64];
                    while left != 0 {
                        // Beside a multiple of four only once.
                        let now = left.min(noughts.len());
                        put(memory, at, noughts.get(..now).unwrap_or(&[]));
                        at = at.saturating_add(now);
                        left = left.saturating_sub(now);
                    }
                }
            }
        }
    }

    /// Put these bytes there, by the word where that can be. What would lie
    /// behind the end is put nowhere.
    fn put(memory: &Mapped, at: usize, bytes: &[u8]) {
        let before = at.wrapping_neg() % 4;
        let (first, rest) = bytes.split_at_checked(before).unwrap_or((bytes, &[]));
        let (words, last) = rest.as_chunks::<4>();
        let mut at = at;
        for byte in first {
            let _ = memory.write8(at, *byte);
            at = at.saturating_add(1);
        }
        for word in words {
            let _ = memory.write32(at, u32::from_le_bytes(*word));
            at = at.saturating_add(4);
        }
        for byte in last {
            let _ = memory.write8(at, *byte);
            at = at.saturating_add(1);
        }
    }

    /// The damage that is in the log already.
    struct Named([Option<Damage>; NAMED]);

    impl Named {
        /// Whether it is to be said: once each, and not without end.
        fn is_new(&mut self, damage: Damage) -> bool {
            let named = self.0.iter().any(|has| *has == Some(damage));
            let free = self.0.iter_mut().find(|has| has.is_none());
            match free {
                Some(place) if !named => {
                    *place = Some(damage);
                    true
                }
                _ => false,
            }
        }
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);

        let mut space = started.own_space()?;
        let mut map = |shared: Shared| {
            let (frame, bits) = (shared.frame, shared.bits);
            let mapped = space.map(&memory, &mut slots, frame, bits, Access::Write);
            Some((1usize.checked_shl(bits.into())?, mapped.ok()?))
        };
        let (bytes, with_disk) = map(Shared::of_record(record, With::Service(TO_DISK))?)?;
        let mut regions = Regions([None; CLIENTS]);
        let mut to = regions.0.iter_mut();
        for (entry, shared) in Shared::with_clients(record) {
            let (bytes, mapped) = map(shared)?;
            let entry = usize::try_from(entry).ok()?;
            *to.next()? = Some((entry, u64::try_from(bytes).ok()?, mapped));
        }

        let medium = Medium {
            k,
            disk: Sectors(Service::of_record(record, TO_DISK)?),
            memory: with_disk,
            bytes,
            is: None,
        };
        let mut blobs = BLOBS.take(0)?.chunks_exact_mut(MOST_BLOB);
        let mut slot = || blobs.next().map(Slot::new);
        let manifests = [slot()?, slot()?, slot()?];
        let content = slot()?;
        let blocks = Blocks::new(medium, HELD.take(Held::NONE)?);
        let mut volume = Tessera::new(blocks, manifests, content);
        let clients = OPEN.take(Client::NONE)?;

        // Its last call before others: from here on it has time only from
        // who asks. What is on the disk it looks at when somebody does.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, second, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        let mut files = Files::new(epoch, PLACES, clients, second);
        let mut named = Named([None; NAMED]);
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
            let answer = files.handle(&mut volume, &mut regions, request, counter(), &mut room);
            if let Some(damage) = answer.damage.filter(|damage| named.is_new(*damage)) {
                let what = (Severity::Error, damage.at);
                says.say(&k, counter, what, damage.what);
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
