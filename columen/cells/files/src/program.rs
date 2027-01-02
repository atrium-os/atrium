//! What the programs of all file systems have in common: the disk by its
//! driver's leave, the memory that is shared with clients, and serving them
//! on their time.

use crate::blocks::{Disk, Flushed, Is};
use crate::calls::ROOM;
use crate::service::{Client, Request, Service as Files, Shares};
use crate::{Damage, Run, Volume};
use columen_abi::{Access, FOREVER};
use columen_disk::client::{No, Sectors, Wide};
use columen_log::calls::Severity;
use columen_log::client::Says;
use columen_rt::arch::own::{counter, TrapPage};
use columen_rt::cap::{Cap, Endpoint, Kernel, Reply};
use columen_rt::ipc::{self, Heard, Message};
use columen_rt::memory::Untypeds;
use columen_rt::record::Given;
use columen_rt::slots::Slots;
use columen_rt::start::{Mapped, Service, Serving, Shared, Started, With};
use columen_supervisor::calls::{HEARD, READY};
use columen_supervisor::places::PLACES;

/// The number by which such a program knows its disk.
pub const TO_DISK: u32 = 1;
/// And the log.
pub const TO_LOG: u32 = 2;
/// How often in a row its receive may fail before that is its end.
const TRIES: u32 = 10_000;
/// How many clients one serves, each of which may share memory with it.
pub const CLIENTS: usize = 8;
/// How many damaged places it names in the log.
const NAMED: usize = 16;

type Own<'a> = Kernel<'a, TrapPage>;

/// The disk, and the memory that its driver reads into.
pub struct Medium<'a> {
    k: Own<'a>,
    disk: Sectors,
    memory: Mapped,
    bytes: usize,
    /// The way to read into that, from when it last said what it is.
    wide: Option<Wide>,
}

impl Disk for Medium<'_> {
    fn asks(&mut self) -> Option<Is> {
        self.wide = None;
        let is = Wide::over(&self.k, self.disk, self.memory, counter());
        let (size, wide) = is.ok()?;
        self.wide = Some(wide);
        Some(Is {
            sectors: size.sectors,
            epoch: size.epoch,
            writes: !size.read_only,
        })
    }

    fn room(&self) -> usize {
        self.bytes
    }

    fn read(&mut self, first: u64, count: u64) -> Option<u64> {
        let wide = self.wide.as_ref()?;
        wide.read(&self.k, (first, count), 0, counter()).ok()
    }

    fn copy(&self, at: usize, into: &mut [u8]) -> bool {
        take(&self.memory, at, into)
    }

    fn put(&mut self, at: usize, from: &[u8]) -> bool {
        let end = at.checked_add(from.len());
        let is_inside = end.is_some_and(|end| end <= self.bytes);
        if is_inside {
            put(&self.memory, at, from);
        }
        is_inside
    }

    fn write(&mut self, first: u64, count: u64) -> Option<u64> {
        let wide = self.wide.as_ref()?;
        wide.write(&self.k, (first, count), 0, counter()).ok()
    }

    fn flush(&mut self) -> Flushed {
        match self.disk.flush(&self.k, counter()) {
            Ok(epoch) => Flushed::By(epoch),
            Err(No::Failed(_) | No::Refused) => Flushed::Refused,
            // Of one that waits for its place the driver began
            // anew.
            Err(No::Call(_) | No::Answer(_) | No::Waits) => Flushed::Unheard,
        }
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

    fn take(&self, entry: usize, at: u64, into: &mut [u8]) {
        let there = self.of(entry).zip(usize::try_from(at).ok());
        if !there.is_some_and(|((.., memory), at)| take(memory, at, into)) {
            into.fill(0);
        }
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

/// Copy the bytes from there on, by the word where that can be. Whether
/// all of them are there.
fn take(memory: &Mapped, at: usize, into: &mut [u8]) -> bool {
    let before = into.len().min(at.wrapping_neg() % 4);
    let (first, rest) = into.split_at_mut(before);
    let (words, last) = rest.as_chunks_mut::<4>();
    let mut at = at;
    let byte = |at: &mut usize, to: &mut u8| {
        let byte = memory.read8(*at);
        *to = byte.unwrap_or(0);
        *at = at.saturating_add(1);
        byte.is_some()
    };
    if !first.iter_mut().all(|to| byte(&mut at, to)) {
        return false;
    }
    for to in words {
        let Some(word) = memory.read32(at) else {
            return false;
        };
        *to = word.to_le_bytes();
        at = at.saturating_add(4);
    }
    last.iter_mut().all(|to| byte(&mut at, to))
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

/// Serve what `volume` makes of the disk. Nothing if the program was not
/// given what it needs; else for ever.
pub fn serve<'a, V: Volume>(
    started: &'a Started,
    clients: &mut [Client<V::Node, V::Draft>],
    volume: impl FnOnce(Medium<'a>) -> Option<V>,
) -> Option<()> {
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
        wide: None,
    };
    let mut volume = volume(medium)?;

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
        if let Some(what) = volume.notes() {
            says.say(&k, counter, (Severity::Warning, 0), what);
        }
        let answer = Message {
            label: answer.label,
            words: room.get(..answer.count)?,
            caps: &[],
        };
        served = ipc::reply_recv(&k, reply, serving.endpoint, &answer, FOREVER).ok()?;
    }
}
