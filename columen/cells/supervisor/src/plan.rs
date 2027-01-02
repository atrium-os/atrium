//! What there is to start, and what each may reach
//! (docs/spec/columen-supervisor.md §3).
//!
//! A plan is a `const` of the program: every name is looked up and
//! every rule looked at when that is built, so a wrong one is no
//! program, and the supervisor that runs has nothing to look up.

use crate::devices::Description;
use columen_abi::Taking;
use columen_loader::client::Named;
use columen_loader::{CELL_SLOT_BITS, MOST_ENTRIES as MOST_GIVEN, MOST_FILE, STACK_BITS};
use columen_rt::badge::ALL_RIGHTS;
use columen_scheduler::{Class, Manifest, MOST_DEADLINE};

/// The most entries of a plan.
pub const MOST_ENTRIES: usize = 32;
/// The most names one uses.
pub const MOST_USES: usize = 8;
/// The most cores a plan is made for. On a machine with more it fits
/// too.
pub const MOST_CORES: usize = 8;
/// The most interrupts all drivers together may have: they come to one
/// core, which has 192 vectors, and of those the kernel needs some itself.
pub const MOST_INTERRUPTS: u16 = 128;
/// The most that one may have: so many handlers the device manager has room
/// for. The kernel has 64 entries for a group.
pub const MOST_OF_ONE: u8 = 16;
/// The most pieces of memory that a client and a server share, in the whole
/// plan.
pub const MOST_REGIONS: usize = 16;
/// How large one can be, as a power of two.
pub const REGION_BITS: core::ops::RangeInclusive<u8> = 12..=20;
/// The memory that all of them are made from, likewise. The supervisor has
/// it from the root task for nothing else.
pub const REGIONS_BITS: u8 = 21;
/// What the kernel keeps for each at the end of that memory, in bytes.
const HEADER: u64 = 64;
/// The number by which a cell knows its way to the scheduler. No name
/// has it.
pub const TO_SCHEDULER: u32 = 0;

/// The least budget, and what a deadline's period is made shorter by, in
/// microseconds: the scheduler's ([`columen_scheduler::Bounds::of`]).
const LEAST: u32 = 380;
const LATE: u32 = 190;

/// The time a cell runs on, in microseconds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Time {
    /// [`Class::Reserve`] for a server that runs on its callers' time.
    pub class: Class,
    /// So much of every period.
    pub budget: u32,
    /// See `budget`.
    pub period: u32,
}

/// For [`Serves::most`]: as many as there are.
pub const EVERYBODY: u32 = u32::MAX;

/// The name a cell receives on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Serves {
    /// What others call it.
    pub name: &'static str,
    /// Which capabilities it takes with a message. Its runtime says so
    /// to the kernel before it hears the first.
    pub takes: Taking,
    /// How long its clients wait for an answer at most, in
    /// milliseconds: they stand in its queue while it is started again.
    pub patience: u32,
    /// How many entries may call it, or [`EVERYBODY`]: it does one thing at
    /// a time, and where that takes long, each waits for all the others.
    pub most: u32,
}

/// A name a cell may call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Uses {
    /// The name.
    pub name: &'static str,
    /// The number the cell knows it by, not [`TO_SCHEDULER`].
    pub number: u32,
    /// What it may do there, in its badge: what the bits mean is that
    /// service's to say.
    pub rights: u32,
    /// How much memory it shares with that service, for calls that say
    /// where in it something is: bytes as a power of two, within
    /// [`REGION_BITS`], or nought for none
    /// (docs/spec/columen-shared-memory.md). Every instance of either finds
    /// there what the ones before left: so nobody else is ever to be served
    /// by the same entry.
    pub shares: u8,
}

/// What a [`Region`] has for its size that is no memory but the
/// notification that the server's device rings and the client hears
/// ([`Entry::listens`]).
pub const BELL: u8 = 0;

/// Memory that a client and a server share, or [`BELL`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    /// The entry that uses the service.
    pub client: usize,
    /// Which of its uses that is.
    pub uses: usize,
    /// The entry that serves it.
    pub server: usize,
    /// How many bytes, as a power of two.
    pub bits: u8,
}

/// What a cell has to do with the machine's devices
/// (docs/spec/columen-devices.md).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Devices {
    /// Nothing.
    None,
    /// It manages them: it gets the device box and its own address space.
    Manages,
    /// It drives that one, and asks for it by the name of whoever manages
    /// them.
    Drives(Description),
}

impl Devices {
    /// Whether it drives something, which may be this.
    #[must_use]
    pub const fn may_be(self, device: Description) -> bool {
        match self {
            Devices::Drives(own) => own.may_be(device),
            Devices::None | Devices::Manages => false,
        }
    }
}

/// Whether a cell is started again when it stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Again {
    /// It is not: it is done then, or has failed.
    Never,
    /// Unless it fails too often in the time that it ran: then it stays
    /// down until somebody starts it.
    Mostly,
    /// However often it fails. What fails too often waits a minute, and is
    /// counted anew. For who can be made to fail by somebody from outside,
    /// who could have it down for good otherwise.
    Always,
}

/// A cell's program (docs/spec/columen-store-programs.md §2). The build
/// writes it down from the file.
#[derive(Clone, Copy, Debug)]
pub struct Program {
    /// How long its file is and which hash it has: no other one is started
    /// for it.
    pub named: Named,
    /// Its bytes; or nothing if they are in the store, in the file whose
    /// name is the hash.
    pub bytes: Option<&'static [u8]>,
}

/// One service or app.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    /// What it is called where somebody reads it.
    pub name: &'static str,
    /// Its program.
    pub file: Program,
    /// The most chunks its account is to have.
    pub limit: u32,
    /// The slots of its CNode, as a power of two.
    pub slot_bits: u8,
    /// Its stack, likewise in bytes.
    pub stack_bits: u8,
    /// Whether it gets a way to its account.
    pub account: bool,
    /// Whether it gets a chunk of its account's memory for kernel objects
    /// of its own. Who receives needs one, for the Reply object.
    pub memory: bool,
    /// What it runs on. If that is a reserve it has a shared time as well
    /// from its start until it is ready: on a reserve it could not call
    /// others that have no more themselves (kernel spec §6.2e), and its
    /// start would be as slow as the reserve is small.
    pub time: Time,
    /// What it may ask the scheduler for, that time included unless it
    /// is a reserve. With room for no more than that it gets no way
    /// there.
    pub asks: Manifest,
    /// The name it receives on, if any.
    pub serves: Option<Serves>,
    /// The names it may call.
    pub uses: &'static [Uses],
    /// Whether it is started again when it stops.
    pub again: Again,
    /// Whether it brings the programs that are in the store. Then it, and
    /// whatever its calls can lead to, has to be in the image itself.
    pub fetches: bool,
    /// What it has to do with devices.
    pub devices: Devices,
    /// A driver begins by stopping whatever its device still does, through
    /// its registers. Of a device that has no reset nobody else may have
    /// it a second time.
    pub stops: bool,
    /// How many interrupts of its device a driver may have: a core has
    /// only so many for all of them ([`MOST_INTERRUPTS`]).
    pub interrupts: u8,
    /// Whether a driver may have its device reach memory: what it maps for
    /// it of its own.
    pub transfers: bool,
    /// Which of the services that it uses it hears where it receives. Of one
    /// that has an interrupt it hears the device, and that one has no other
    /// client. Another rings it by itself, and shares memory with it.
    pub listens: Option<&'static str>,
    /// Whether it gets a secret, the same for each of its instances until
    /// the machine starts again.
    pub secret: bool,
}

/// The machine a plan is made for, at least.
#[derive(Clone, Copy, Debug)]
pub struct Machine {
    /// The parts in 100 that are out on each of its cores before the
    /// first entry is started: the reserves of the cells below, and what
    /// the scheduler sets aside for the front.
    pub spoken: &'static [u32],
}

/// What is wrong with a plan, and with which of its entries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// More than [`MOST_ENTRIES`].
    Entries,
    /// More than [`MOST_CORES`], or none.
    Cores,
    /// A size the loader does not make.
    Size(usize),
    /// More things to give it than it has slots for, or than its start
    /// record has room for.
    TooMuch(usize),
    /// A time the scheduler does not give, or not by its own badge.
    Time(usize),
    /// Another serves that name before it.
    Twice(usize),
    /// A name nobody serves.
    Nobody(usize),
    /// A right there is no bit for.
    Rights(usize),
    /// Two names by one number, or one by [`TO_SCHEDULER`].
    Number(usize),
    /// It would wait for itself in the end.
    Circle(usize),
    /// It is to receive, and has no memory for what that takes.
    Memory(usize),
    /// It would call whoever serves so many entries at most, and as many do.
    Most(usize),
    /// Its clients would not wait for an answer.
    Patience(usize),
    /// No core has room for its time.
    Full(usize),
    /// A second that manages the devices, or one that nobody can ask; a
    /// driver that has no way to whoever does, or whose device is another
    /// entry's too.
    Devices(usize),
    /// Its program is in the store and nobody fetches it, or whoever does
    /// can't without this one; or it is a second one that does.
    Fetches(usize),
    /// It may have its device reach memory, and has no device or no
    /// memory.
    Transfers(usize),
    /// It shares memory of a size that is none, or twice with one server;
    /// or one of the two maps nothing itself, or has no memory to; or it is
    /// too much, all up to it.
    Shares(usize),
    /// It hears a service that it does not use, that has an interrupt and
    /// another client too, or that has none and shares nothing with it; or
    /// there is no room for one more.
    Listens(usize),
    /// It may have interrupts and drives nothing, or it is too many of
    /// them, its own or all up to it.
    Interrupts(usize),
}

/// A plan with nothing wrong in it.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    entries: &'static [Entry],
    /// For each entry and each of its uses, who serves that.
    servers: [[u8; MOST_USES]; MOST_ENTRIES],
    /// For each entry, a bit for everybody its calls can lead to.
    leads: [u32; MOST_ENTRIES],
    /// Who manages the devices.
    manager: Option<usize>,
    /// Who fetches programs from the store.
    fetcher: Option<usize>,
    /// What is shared, the largest first: so nothing is lost between two.
    regions: [Option<Region>; MOST_REGIONS],
}

/// The check, which runs when a plan is built.
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    reason = "a plan is a `const`: what goes wrong here is an error of the build"
)]
impl Plan {
    /// The plan these entries are.
    ///
    /// # Errors
    /// What is wrong with it. To be asked in a `const`.
    pub const fn new(entries: &'static [Entry], machine: &Machine) -> Result<Plan, Wrong> {
        if entries.len() > MOST_ENTRIES {
            return Err(Wrong::Entries);
        }
        let mut plan = Plan {
            entries,
            servers: [[0; MOST_USES]; MOST_ENTRIES],
            leads: [0; MOST_ENTRIES],
            manager: None,
            fetcher: None,
            regions: [None; MOST_REGIONS],
        };
        let mut n = 0;
        while n < entries.len() {
            if !entries[n].is_sized() {
                return Err(Wrong::Size(n));
            }
            let gives = entries[n].gives() + entries[n].account as usize;
            // In its record are its way to its parent and what is empty
            // too, and in its CNode the kernel's own slot and that way.
            let slots = 1usize << entries[n].slot_bits;
            if entries[n].uses.len() > MOST_USES || gives > MOST_GIVEN - 2 || gives > slots - 2 {
                return Err(Wrong::TooMuch(n));
            }
            if let Err(wrong) = plan.names(n) {
                return Err(wrong);
            }
            n += 1;
        }
        if let Err(wrong) = plan.shares() {
            return Err(wrong);
        }
        if let Err(wrong) = plan.devices() {
            return Err(wrong);
        }
        // Of two that may lead to one device the second waits for the first.
        let mut waits = plan.leads;
        let mut n = 0;
        while n < entries.len() {
            if let Devices::Drives(device) = entries[n].devices {
                let mut before = 0;
                while before < n {
                    if entries[before].devices.may_be(device) {
                        waits[n] |= 1 << before;
                    }
                    before += 1;
                }
            }
            n += 1;
        }
        plan.leads = closed(plan.leads);
        waits = closed(waits);
        if let Err(wrong) = plan.fetches(&waits) {
            return Err(wrong);
        }
        let mut n = 0;
        while n < entries.len() {
            if waits[n] >> n & 1 == 1 {
                return Err(Wrong::Circle(n));
            }
            n += 1;
        }
        match plan.fits(machine) {
            Ok(()) => Ok(plan),
            Err(wrong) => Err(wrong),
        }
    }

    /// Look up who fetches programs from the store. Whoever it has to wait
    /// for, in whichever way, can't be one of those.
    const fn fetches(&mut self, waits: &[u32; MOST_ENTRIES]) -> Result<(), Wrong> {
        let entries = self.entries;
        let mut n = 0;
        while n < entries.len() {
            if entries[n].fetches {
                if self.fetcher.is_some() {
                    return Err(Wrong::Fetches(n));
                }
                self.fetcher = Some(n);
            }
            n += 1;
        }
        let mut n = 0;
        while n < entries.len() {
            let may = match self.fetcher {
                Some(f) => n != f && waits[f] >> n & 1 == 0,
                None => false,
            };
            if entries[n].file.bytes.is_none() && !may {
                return Err(Wrong::Fetches(n));
            }
            n += 1;
        }
        Ok(())
    }

    /// Look up what is shared.
    const fn shares(&mut self) -> Result<(), Wrong> {
        let entries = self.entries;
        let (mut n, mut count, mut bytes) = (0, 0, 0u64);
        while n < entries.len() {
            let mut i = 0;
            while i < entries[n].uses.len() {
                let bits = entries[n].uses[i].shares;
                if bits == 0 {
                    i += 1;
                    continue;
                }
                let region = Region {
                    client: n,
                    uses: i,
                    server: self.servers[n][i] as usize,
                    bits,
                };
                let sized = *REGION_BITS.start() <= bits && bits <= *REGION_BITS.end();
                if !sized || count == MOST_REGIONS {
                    return Err(Wrong::Shares(n));
                }
                // The size of each is a multiple of every later one's.
                bytes += (1 << bits) + HEADER;
                if bytes > 1 << REGIONS_BITS {
                    return Err(Wrong::Shares(n));
                }
                let mut at = count;
                let mut before = 0;
                while before < count {
                    if let Some(other) = self.regions[before] {
                        // The server knows the client by its entry.
                        if other.client == n && other.server == region.server {
                            return Err(Wrong::Shares(n));
                        }
                    }
                    before += 1;
                }
                while at > 0 && matches!(self.regions[at - 1], Some(r) if r.bits < bits) {
                    self.regions[at] = self.regions[at - 1];
                    at -= 1;
                }
                self.regions[at] = Some(region);
                count += 1;
                i += 1;
            }
            n += 1;
        }
        if let Err(wrong) = self.bells(count, bytes) {
            return Err(wrong);
        }
        let mut n = 0;
        while n < entries.len() {
            let entry = &entries[n];
            let (of, bells) = self.regions_of(n);
            if of != 0 && (entry.account || !entry.memory) {
                return Err(Wrong::Shares(n));
            }
            let maps = (of != 0 && !entry.has_space()) as usize;
            let gives = entry.gives() + entry.account as usize + of + maps + bells;
            if gives > MOST_GIVEN - 2 || gives > (1usize << entry.slot_bits) - 2 {
                return Err(Wrong::TooMuch(n));
            }
            n += 1;
        }
        Ok(())
    }

    /// How many pieces of memory entry `n` shares, as either of the two, and
    /// how many bells.
    const fn regions_of(&self, n: usize) -> (usize, usize) {
        let (mut r, mut of, mut bells) = (0, 0, 0);
        while r < MOST_REGIONS {
            if let Some(region) = self.regions[r] {
                let its = (region.client == n || region.server == n) as usize;
                if region.bits == BELL {
                    bells += its;
                } else {
                    of += its;
                }
            }
            r += 1;
        }
        (of, bells)
    }

    /// Look up who hears whose device. What is shared with `count` and
    /// `bytes` is there, and larger.
    const fn bells(&mut self, mut count: usize, mut bytes: u64) -> Result<(), Wrong> {
        let entries = self.entries;
        let mut n = 0;
        while n < entries.len() {
            let Some(name) = entries[n].listens else {
                n += 1;
                continue;
            };
            let mut uses = 0;
            while uses < entries[n].uses.len() && !same(entries[n].uses[uses].name, name) {
                uses += 1;
            }
            if uses == entries[n].uses.len() {
                return Err(Wrong::Listens(n));
            }
            let server = self.servers[n][uses] as usize;
            // A device rings one notification, and whoever else uses it would
            // not be rung. A service that rings by itself has one for each.
            let device = entries[server].interrupts != 0;
            if !device && entries[n].uses[uses].shares == 0 {
                return Err(Wrong::Listens(n));
            }
            let mut other = if device { 0 } else { entries.len() };
            while other < entries.len() {
                let mut i = 0;
                while i < entries[other].uses.len() {
                    if other != n && self.servers[other][i] as usize == server {
                        return Err(Wrong::Listens(n));
                    }
                    i += 1;
                }
                other += 1;
            }
            bytes += 1 + HEADER;
            let room = count < MOST_REGIONS && bytes <= 1 << REGIONS_BITS;
            if !room {
                return Err(Wrong::Listens(n));
            }
            self.regions[count] = Some(Region {
                client: n,
                uses,
                server,
                bits: BELL,
            });
            count += 1;
            n += 1;
        }
        Ok(())
    }

    /// Look up who manages the devices, and who has which.
    const fn devices(&mut self) -> Result<(), Wrong> {
        let entries = self.entries;
        let (mut n, mut all) = (0, 0);
        while n < entries.len() {
            let most = entries[n].interrupts;
            all += most as u16;
            let drives = matches!(entries[n].devices, Devices::Drives(_));
            if most > MOST_OF_ONE || all > MOST_INTERRUPTS || most != 0 && !drives {
                return Err(Wrong::Interrupts(n));
            }
            if entries[n].transfers && !(drives && entries[n].memory) {
                return Err(Wrong::Transfers(n));
            }
            n += 1;
        }
        let mut n = 0;
        while n < entries.len() {
            if let Devices::Manages = entries[n].devices {
                // Its address space is its own to map in, and not the
                // memory manager's.
                let asked = entries[n].serves.is_some() && !entries[n].account;
                if !asked || self.manager.is_some() {
                    return Err(Wrong::Devices(n));
                }
                self.manager = Some(n);
            }
            n += 1;
        }
        let mut n = 0;
        while n < entries.len() {
            if let Devices::Drives(device) = entries[n].devices {
                let Some(manager) = self.manager else {
                    return Err(Wrong::Devices(n));
                };
                let (mut i, mut asks) = (0, false);
                while i < entries[n].uses.len() {
                    asks |= self.servers[n][i] as usize == manager;
                    i += 1;
                }
                let mut before = 0;
                while before < n {
                    if let Devices::Drives(other) = entries[before].devices {
                        if other.is(device) {
                            return Err(Wrong::Devices(n));
                        }
                    }
                    before += 1;
                }
                if !asks {
                    return Err(Wrong::Devices(n));
                }
            }
            n += 1;
        }
        Ok(())
    }

    /// Look up what entry `n` serves and uses.
    const fn names(&mut self, n: usize) -> Result<(), Wrong> {
        let entry = &self.entries[n];
        if let Some(serves) = &entry.serves {
            if !entry.memory {
                return Err(Wrong::Memory(n));
            }
            if serves.patience == 0 {
                return Err(Wrong::Patience(n));
            }
            if let Some(first) = server(self.entries, serves.name) {
                if first != n {
                    return Err(Wrong::Twice(n));
                }
            }
        }
        let mut i = 0;
        while i < entry.uses.len() {
            let Uses {
                name,
                number,
                rights,
                shares: _,
            } = entry.uses[i];
            if rights > ALL_RIGHTS {
                return Err(Wrong::Rights(n));
            }
            let mut before = 0;
            while before < i {
                if entry.uses[before].number == number {
                    return Err(Wrong::Number(n));
                }
                before += 1;
            }
            if number == TO_SCHEDULER {
                return Err(Wrong::Number(n));
            }
            let Some(to) = server(self.entries, name) else {
                return Err(Wrong::Nobody(n));
            };
            let most = match &self.entries[to].serves {
                Some(serves) => serves.most,
                None => 0,
            };
            // With this one, and each entry once.
            let mut clients = 1;
            let mut other = 0;
            while other < n {
                clients += self.leads[other] >> to & 1;
                other += 1;
            }
            if clients > most {
                return Err(Wrong::Most(n));
            }
            self.servers[n][i] = to as u8;
            self.leads[n] |= 1 << to;
            i += 1;
        }
        Ok(())
    }

    /// Whether every time that is a part of a core has its place when
    /// they are asked for in turn, each on the core with the most room,
    /// which is how the scheduler gives them.
    const fn fits(&self, machine: &Machine) -> Result<(), Wrong> {
        let spoken = machine.spoken;
        if spoken.is_empty() || spoken.len() > MOST_CORES {
            return Err(Wrong::Cores);
        }
        let mut out = [u32::MAX; MOST_CORES];
        let mut core = 0;
        while core < spoken.len() {
            out[core] = spoken[core];
            core += 1;
        }
        let mut n = 0;
        while n < self.entries.len() {
            let Some(parts) = self.entries[n].parts() else {
                return Err(Wrong::Time(n));
            };
            let (mut core, mut best) = (1, 0);
            while core < spoken.len() {
                if out[core] < out[best] {
                    best = core;
                }
                core += 1;
            }
            out[best] = out[best].saturating_add(parts);
            if parts != 0 && out[best] > MOST_DEADLINE {
                return Err(Wrong::Full(n));
            }
            n += 1;
        }
        Ok(())
    }
}

/// Whoever leads to `over` leads to all that `over` leads to.
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "as above"
)]
const fn closed(mut leads: [u32; MOST_ENTRIES]) -> [u32; MOST_ENTRIES] {
    let mut over = 0;
    while over < MOST_ENTRIES {
        let mut n = 0;
        while n < MOST_ENTRIES {
            if leads[n] >> over & 1 == 1 {
                leads[n] |= leads[over];
            }
            n += 1;
        }
        over += 1;
    }
    leads
}

/// Which entry serves that name first.
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "as above"
)]
const fn server(entries: &[Entry], name: &str) -> Option<usize> {
    let mut n = 0;
    while n < entries.len() {
        if let Some(serves) = &entries[n].serves {
            if same(serves.name, name) {
                return Some(n);
            }
        }
        n += 1;
    }
    None
}

const fn same(a: &str, b: &str) -> bool {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a, b) {
            ([], []) => return true,
            ([x, more_a @ ..], [y, more_b @ ..]) if *x == *y => (a, b) = (more_a, more_b),
            _ => return false,
        }
    }
}

impl Plan {
    /// Its entries.
    #[must_use]
    pub const fn entries(&self) -> &'static [Entry] {
        self.entries
    }

    /// The memory that is shared, in the order that it is made in, and the
    /// bells after it.
    pub fn regions(&self) -> impl Iterator<Item = &Region> {
        self.regions.iter().flatten()
    }

    /// Whether entry `n` gets its own address space, to map registers in or
    /// what it shares: whoever has to do with either, but for one whose
    /// space is the memory manager's to map in.
    #[must_use]
    pub fn has_space(&self, n: usize) -> bool {
        let its = |r: &Region| r.bits != BELL && (r.client == n || r.server == n);
        let shares = self.regions().any(its);
        shares || self.entries.get(n).is_some_and(Entry::has_space)
    }

    /// Which entry manages the devices.
    #[must_use]
    pub const fn manager(&self) -> Option<usize> {
        self.manager
    }

    /// Which entry fetches programs from the store.
    #[must_use]
    pub const fn fetcher(&self) -> Option<usize> {
        self.fetcher
    }

    /// Who serves the `i`th name that entry `n` uses.
    #[must_use]
    pub fn server(&self, n: usize, i: usize) -> Option<usize> {
        self.entries.get(n)?.uses.get(i)?;
        self.servers.get(n)?.get(i).map(|s| usize::from(*s))
    }

    /// Whether a call of entry `n` can have something done by `server`,
    /// itself or through others.
    #[must_use]
    pub fn leads(&self, n: usize, server: usize) -> bool {
        self.leads.get(n).is_some_and(|to| bit(server) & to != 0)
    }

    /// Which of the names that entry `n` uses lead to `server`: a bit
    /// for each.
    #[must_use]
    pub fn ways(&self, n: usize, server: usize) -> u32 {
        let leads = |i: &usize| {
            let to = self.server(n, *i);
            to.is_some_and(|to| to == server || self.leads(to, server))
        };
        (0..MOST_USES)
            .filter(leads)
            .fold(0, |ways, i| ways | bit(i))
    }

    /// How often `server` can be made to stop within a minute by those
    /// whose calls lead to it before the last of them is cut off (note
    /// §5a), if none of them is started again meanwhile.
    #[must_use]
    pub fn harm(&self, server: usize) -> u32 {
        let who = self.leads.iter().filter(|to| bit(server) & **to != 0);
        u32::try_from(who.count())
            .unwrap_or(u32::MAX)
            .saturating_mul(3)
    }
}

/// The bit for this number of an entry or a use.
pub(crate) fn bit(n: usize) -> u32 {
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    1u32.checked_shl(n).unwrap_or(0)
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    reason = "what the check above works with"
)]
impl Entry {
    /// How many times its first one is to the scheduler.
    const fn first_times(&self) -> u8 {
        match self.time.class {
            Class::Reserve => 0,
            Class::Front => 2,
            Class::Deadline | Class::Shared | Class::Background => 1,
        }
    }

    /// Whether it gets a way to the scheduler.
    #[must_use]
    pub const fn has_scheduler(&self) -> bool {
        self.asks.most > self.first_times()
    }

    /// How many things are given to it, its account not counted.
    const fn gives(&self) -> usize {
        self.uses.len()
            + self.serves.is_some() as usize
            + self.memory as usize
            + self.has_scheduler() as usize
            + self.has_space() as usize
            + 2 * self.secret as usize
            // The box.
            + matches!(self.devices, Devices::Manages) as usize
    }

    /// Whether it gets its own address space because of a device.
    const fn has_space(&self) -> bool {
        !matches!(self.devices, Devices::None) && !self.account
    }

    /// The parts of a core that its time is, or nothing if the scheduler
    /// would refuse it.
    const fn parts(&self) -> Option<u32> {
        let (class, asks) = (self.time.class, self.asks);
        let (budget, period) = (self.time.budget, self.time.period);
        // A slice is its own period.
        let (longest, slice) = match class {
            Class::Deadline | Class::Reserve => (100_000, false),
            Class::Shared | Class::Front => (4_000, true),
            Class::Background => (2_000, true),
        };
        if budget < LEAST || budget > period || period > longest || slice && budget != period {
            return None;
        }
        // The kernel is told a shorter one for a deadline.
        let period = match class {
            Class::Deadline => period - LATE,
            _ => period,
        };
        let parts = (budget * 100).div_ceil(period);
        let may = match class {
            Class::Reserve => true,
            Class::Deadline => budget <= period && parts <= asks.deadlines as u32,
            Class::Front => asks.window,
            Class::Shared | Class::Background => true,
        };
        if !may || asks.most < self.first_times() {
            return None;
        }
        Some(if slice { 0 } else { parts })
    }

    const fn is_sized(&self) -> bool {
        let (slots, stack) = (self.slot_bits as u64, self.stack_bits as u64);
        *CELL_SLOT_BITS.start() <= slots
            && slots <= *CELL_SLOT_BITS.end()
            && *STACK_BITS.start() <= stack
            && stack <= *STACK_BITS.end()
            && self.limit != 0
            && self.file.named.length != 0
            && self.file.named.length as u64 <= MOST_FILE
            && match self.file.bytes {
                Some(bytes) => bytes.len() == self.file.named.length,
                None => true,
            }
    }
}
