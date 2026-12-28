//! Columen's memory manager, the part that decides (design:
//! `docs/spec/columen-memory-manager.md`).
//!
//! All of the machine's memory that the root task does not keep is
//! handled here in chunks of 2 MiB. A chunk is in one account or in
//! none. It comes back by one `Revoke` of the capability this holds
//! to it, whatever was made from it and by whomever, and is used
//! again only when the kernel has shown that it begins anew.
//!
//! There is no heap and no search without a bound: a fixed row for
//! each chunk and each account, and lists through them. Everything a
//! caller says is checked before it is used.
//!
//! What this program holds it holds in three CNodes, each with its
//! capability in the program's root CNode, as the kernel wants it for
//! the methods that change a slot:
//! - the root CNode itself, with a CNode for each chunk of pages;
//! - `chunks`: the capability to chunk `n` in slot `n + 1`;
//! - `held`: what belongs to accounts ([`HELD_BITS`]).
#![no_std]

pub mod calls;
pub mod client;
#[cfg(test)]
mod tests;

use calls::{
    ALLOW, CLOSE, DONE, FAILED, GET, HELD, LATER, LET_GO, LIMIT, MASTER, MOST_PAGES, OPEN, OPENER,
    REFUSED, SPACE, STATE,
};
use columen_abi::{
    Access, Error as Status, ObjectType, Rights, SlotAddr, Taking, Transfer, PAGE_SIZE,
};
use columen_rt::cap::{
    CNode, Cap, Endpoint, Frame, Kernel, PageTable, Reply, Space as SpaceKind, Untyped,
};
use columen_rt::ipc::{self, HandedOver, Heard, Incoming, Message, Served};
use columen_rt::memory::{frame_bits, Untypeds, MOST_BLOCKS};
use columen_rt::record::MOST_GIVEN;
use columen_rt::slots::Slots;
use columen_rt::{again, retype_tries, Error, Gate};

/// A chunk's size, as a power of two of bytes.
pub const CHUNK_BITS: u8 = 21;
/// The most chunks there can be: the slots of a CNode of
/// `2^`[`CHUNKS_BITS`], but the kernel's own and `FEW`, since a
/// chunk of pages takes one of the root CNode too. 32 GiB, less 194 MiB.
pub const MOST_CHUNKS: usize = 16287;
/// The slots of the root CNode that are not for chunks: the kernel's
/// own, what a manager is started with, with [`MOST_GIVEN`] entries in
/// its start record, and what it makes of it.
const FEW: usize = 96;
const _: () = assert!(FEW >= MOST_GIVEN + 32);
/// The slots of the CNode `chunks`, as a power of two.
pub const CHUNKS_BITS: u8 = 14;
const _: () = assert!(MOST_CHUNKS + 1 + FEW == 1 << CHUNKS_BITS);
/// The most accounts there can be at once.
pub const MOST_ACCOUNTS: usize = 256;
/// The slots of the CNode `held`, as a power of two: for each account
/// the capability its cell calls with and the one to its address
/// space, and two slots more.
pub const HELD_BITS: u8 = 10;
/// In `held`: from here on the accounts' own capabilities.
const CALLS: u32 = 1;
/// In `held`: from here on the address spaces.
const SPACES: u32 = 257;
/// In `held`: a chunk on its way to a cell.
pub const HANDOUT: u32 = 513;
/// In `held`: what a chunk that comes back is tried with.
const TRIAL: u32 = 514;
const _: () = assert!(MOST_ACCOUNTS == 256 && TRIAL < 1 << HELD_BITS);

/// Where the pages of a cell are in its address space: the second
/// 512 GiB. Chunk `n` has the `n`th 2 MiB, whoever has it, so that no
/// two chunks of an account meet.
pub const REGION: u64 = 1 << 39;

/// The slots of a page chunk's CNode, as a power of two: page `p` of
/// the chunk goes with slot `p + 1`.
const PAGES_BITS: u8 = 9;
/// The pages that CNode takes, at the chunk's start.
const CNODE_PAGES: u16 = 16;
/// The pages of a chunk that can be used. The kernel keeps 64 bytes
/// of each object at the end of the chunk: at most as many objects as
/// pages, so eight pages.
const TOP: u16 = 504;
const _: () = assert!(512 - TOP > (TOP << columen_abi::OBJECT_HEADER_BITS) >> 12);
/// What an account's first page chunk keeps free for page tables: one
/// for each GiB that chunks can be in.
const THIRDS: u32 = 32;
const _: () = assert!(MOST_CHUNKS.div_ceil(512) == 32);

/// The largest frame, as a power of two.
const FRAME_BITS: u8 = 16;
/// How many chunks are looked at for room, or for one that has come
/// back whole.
const LOOK: usize = 8;
/// How often a call the kernel puts off is made again within one
/// request; after that the caller is told to come again.
const TRIES: u32 = 64;

/// How often a chunk that came back is tried before the next is: one
/// that is held is a matter of other cores, and waiting for it is the
/// caller's to do.
const SOON: u32 = 4;

/// The most calls to the kernel [`Manager::settle`] makes: as many
/// tries as `SOON` to empty the slot, with the yields between, and
/// the end of an account with nothing in it.
pub const SETTLE_CALLS: u32 = 2 * SOON - 1 + 4;

/// No chunk.
const NONE: u16 = u16::MAX;

/// What a chunk is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Not cut from its block yet.
    Unmade,
    /// In no account, revoked, and not yet seen to begin anew.
    Returned,
    /// In an account; the cell makes its own objects from it.
    Allowance,
    /// In an account; its pages are the cell's.
    Pages,
    /// The kernel refused what it must not have. Used no more.
    Lost,
}

/// The row of one chunk.
#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    kind: Kind,
    /// The row of the account it is in.
    account: u16,
    /// The chunks before and after it in the list it is in.
    prev: u16,
    next: u16,
    /// Of a page chunk: the first page nothing was made from yet. It
    /// is where the kernel is too: page `p` of the chunk's addresses
    /// is page `p` of its memory.
    top: u16,
    /// Of a page chunk: how many `GET`s are still there. Of one that
    /// came back: how often it was tried in vain.
    live: u16,
    /// Of a page chunk: the slot of its CNode, in the root CNode.
    cnode: u32,
    /// Of a page chunk: a bit for each page at which something other
    /// than one `GET`'s frames in a row began: another `GET`, one that
    /// ended early, a page table. Never cleared while the account has
    /// the chunk. So the next mark after a `GET`'s own, or `top`, is
    /// where its frames end, whatever came or went since, and cut
    /// again up to there they are the same frames ([`frame_bits`]).
    starts: [u64; 8],
}

impl Chunk {
    /// A row to begin with.
    pub const EMPTY: Chunk = Chunk {
        kind: Kind::Unmade,
        account: NONE,
        prev: NONE,
        next: NONE,
        top: 0,
        live: 0,
        cnode: 0,
        starts: [0; 8],
    };

    fn bit(page: u16) -> (usize, u64) {
        (usize::from(page >> 6), 1u64 << (page & 63))
    }

    fn mark(&mut self, page: u16) {
        let (word, bit) = Chunk::bit(page);
        if let Some(word) = self.starts.get_mut(word) {
            *word |= bit;
        }
    }

    fn marked(&self, page: u16) -> bool {
        let (word, bit) = Chunk::bit(page);
        self.starts.get(word).is_some_and(|w| w & bit != 0)
    }
}

/// The row of one account.
#[derive(Clone, Copy, Debug)]
pub struct Account {
    /// Its number, or nought for a row that is free.
    number: u64,
    /// The badge of who opened it.
    opener: u64,
    limit: u32,
    held: u32,
    /// The first of its chunks.
    first: u16,
    /// Its first page chunk, which also has the page tables above
    /// those of the others and so goes last.
    home: u16,
    /// A page chunk with nothing left in it that is being taken back.
    going: u16,
    /// How many page chunks it has.
    pages: u32,
    /// A bit for each GiB of the region that has its table.
    thirds: u32,
    /// Its address space's capability is there.
    space: bool,
    /// Its cell's capability is there.
    calls: bool,
    closing: bool,
}

impl Account {
    /// A row to begin with.
    pub const EMPTY: Account = Account {
        number: 0,
        opener: 0,
        limit: 0,
        held: 0,
        first: NONE,
        home: NONE,
        going: NONE,
        pages: 0,
        thirds: 0,
        space: false,
        calls: false,
        closing: false,
    };
}

/// A block of the machine's memory that chunks are cut from.
#[derive(Clone, Copy)]
struct Block {
    memory: Cap<Untyped>,
    /// The first chunk of it, how many it has, how many are cut.
    first: usize,
    count: usize,
    made: usize,
}

/// The capabilities the manager works with.
#[derive(Clone, Copy, Debug)]
pub struct Own {
    /// Its root CNode, with the read and the write right.
    pub root: Cap<CNode>,
    /// An empty CNode with a slot more than there are chunks.
    pub chunks: Cap<CNode>,
    /// An empty CNode of `2^`[`HELD_BITS`] slots.
    pub held: Cap<CNode>,
    /// The endpoint it serves, without a badge.
    pub endpoint: Cap<Endpoint>,
    /// Who is being served.
    pub reply: Cap<Reply>,
    /// An empty slot of the root CNode, where a caller's capability
    /// arrives.
    pub landing: u32,
}

/// What was asked, by whom.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// The badge.
    pub badge: u64,
    /// The label.
    pub label: u16,
    /// How many words there are.
    pub count: u8,
    /// The first of them. No call has more.
    pub word: u64,
    /// Whether a capability arrived with it: a copy of one to an
    /// address space, by what is taken ([`TAKEN`]).
    pub took: bool,
}

/// The capability an answer hands over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gift {
    /// The account in this row to its opener.
    Account(usize),
    /// This chunk, of the account in this row.
    Chunk(usize, usize),
}

/// What is answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// The label.
    pub label: u16,
    words: [u64; 6],
    count: usize,
    gift: Option<Gift>,
}

impl Answer {
    /// Whether it hands a capability over, which is in slot
    /// [`HANDOUT`] of the CNode `held` then: for whoever carries
    /// messages without [`Manager::serve`].
    #[must_use]
    pub const fn gives(&self) -> bool {
        self.gift.is_some()
    }

    fn of(label: u16) -> Answer {
        Answer {
            label,
            words: [0; 6],
            count: 0,
            gift: None,
        }
    }

    fn done(words: &[u64]) -> Answer {
        let mut answer = Answer::of(DONE);
        for (to, from) in answer.words.iter_mut().zip(words) {
            *to = *from;
        }
        answer.count = words.len().min(answer.words.len());
        answer
    }

    fn failed(e: Error) -> Answer {
        match e {
            Error::Kernel(e) | Error::Spent(e) if e.retryable() => Answer::of(LATER),
            e => Answer {
                label: FAILED,
                words: [e.kernel().map_or(0, |e| u64::from(e.raw())), 0, 0, 0, 0, 0],
                count: 1,
                gift: None,
            },
        }
    }

    /// Its words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        self.words.get(..self.count).unwrap_or(&[])
    }
}

/// What the manager takes with a message: one copy of a capability to
/// an address space, never the owner's. The kernel refuses any other
/// before the manager hears of it.
pub const TAKEN: Option<Taking> = Taking::new(1, false, false, 1 << ObjectType::AddressSpace.raw());

/// What there is, in chunks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// That can be used.
    pub all: u32,
    /// Of those, in no account.
    pub free: u32,
    /// The sum of the accounts' limits.
    pub promised: u32,
    /// Not in `all` any more: the kernel refused to make something
    /// from them for a reason it must not have. Anything but nought is
    /// a fault of this program's or the kernel's.
    pub lost: u32,
    /// Came back and did not begin anew in [`STUCK`] tries or more:
    /// some core or the IOMMU does not answer the kernel. They are
    /// tried on, and are free.
    pub stuck: u32,
}

/// How often a chunk that came back is tried before that is said
/// ([`State::stuck`]).
pub const STUCK: u16 = 1000;

/// The memory manager.
pub struct Manager<'a, G: Gate> {
    k: Kernel<'a, G>,
    own: Own,
    /// The free slots of the root CNode.
    slots: Slots<256>,
    blocks: [Option<Block>; MOST_BLOCKS],
    chunks: &'a mut [Chunk],
    accounts: &'a mut [Account],
    /// The chunks that came back, oldest first.
    returned: (u16, u16),
    /// Chunks that can be used, and those of them in an account.
    all: u32,
    in_accounts: u32,
    lost: u32,
    stuck: u32,
    promised: u32,
    next_number: u64,
    /// A capability that came with a request is in the landing slot.
    landed: bool,
    /// What an answer did not hand over and is not taken back yet.
    unsettled: Option<Gift>,
}

/// Whether the kernel puts the call off.
fn put_off(e: Error) -> bool {
    matches!(e, Error::Kernel(e) | Error::Spent(e) if e.retryable())
}

/// How many chunks a block of `2^bits` bytes is cut into. Each is
/// aligned to its size and has its header at the block's end, so the
/// last one does not fit.
fn chunks_of(bits: u8) -> u64 {
    1u64.checked_shl(u32::from(bits.saturating_sub(CHUNK_BITS)))
        .unwrap_or(1)
        .saturating_sub(1)
}

/// What a manager of some blocks has to be started with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Needs {
    /// The slots of its root CNode, as a power of two.
    pub slot_bits: u8,
    /// Its own memory, as a power of two of bytes: what
    /// [`Manager::begin`] makes objects from, and nothing else does.
    pub own_bits: u8,
    chunk_slots: u8,
}

impl Needs {
    /// For blocks of these sizes, each a power of two of bytes.
    #[must_use]
    pub fn of(blocks: impl Iterator<Item = u8>) -> Needs {
        let chunks = blocks.fold(0u64, |n, bits| n.saturating_add(chunks_of(bits)));
        let chunks = usize::try_from(chunks).unwrap_or(MOST_CHUNKS);
        let slots = |more: usize| {
            let all = chunks.min(MOST_CHUNKS).saturating_add(more);
            let bits = all.next_power_of_two().trailing_zeros();
            u8::try_from(bits).unwrap_or(CHUNKS_BITS)
        };
        let chunk_slots = slots(1);
        // The larger CNode first and the other behind it, then small
        // things: together less than twice the larger.
        let larger = chunk_slots.max(HELD_BITS).saturating_add(CNODE_SLOT);
        Needs {
            slot_bits: slots(FEW),
            own_bits: larger.saturating_add(if chunk_slots > HELD_BITS { 1 } else { 2 }),
            chunk_slots,
        }
    }
}

/// The bytes of one slot of a CNode, as a power of two.
const CNODE_SLOT: u8 = 7;
const _: () = assert!(columen_abi::MAX_CNODE_SLOTS << CNODE_SLOT == 1 << 21);

impl<'a, G: Gate> Manager<'a, G> {
    /// Over `blocks`, as [`Manager::over`], with everything else it
    /// works with made here: from `memory`, which is of the size
    /// [`Needs::of`] the blocks says, into `slots`.
    ///
    /// # Errors
    /// [`Error::NoSlot`]; the kernel's.
    #[allow(
        clippy::too_many_arguments,
        reason = "each is a thing it owns from here on"
    )]
    pub fn begin(
        k: Kernel<'a, G>,
        root: Cap<CNode>,
        endpoint: Cap<Endpoint>,
        memory: &Untypeds,
        mut slots: Slots<256>,
        blocks: &Untypeds<MOST_BLOCKS>,
        chunks: &'a mut [Chunk],
        accounts: &'a mut [Account],
    ) -> Result<(Manager<'a, G>, u64), Error> {
        let needs = Needs::of(blocks.blocks().map(|(_, bits)| bits));
        let (chunk_slots, held) = if needs.chunk_slots > HELD_BITS {
            let first = memory.make(&k, &mut slots, needs.chunk_slots)?;
            (first, memory.make(&k, &mut slots, HELD_BITS)?)
        } else {
            let first = memory.make(&k, &mut slots, HELD_BITS)?;
            (memory.make(&k, &mut slots, needs.chunk_slots)?, first)
        };
        let own = Own {
            root,
            chunks: chunk_slots,
            held,
            endpoint,
            reply: memory.make(&k, &mut slots, 0)?,
            landing: slots.take().ok_or(Error::NoSlot)?.0,
        };
        Ok(Manager::over(k, own, slots, blocks, chunks, accounts))
    }

    /// Over the blocks of `memory`, which nobody else makes anything
    /// from, with a row for each chunk in `chunks` and for each
    /// account in `accounts`, all [`Chunk::EMPTY`] and
    /// [`Account::EMPTY`], and the free slots of the root CNode.
    ///
    /// The second word is how many chunks the blocks have beyond the
    /// rows: memory that is not used, for whoever starts this to say.
    #[must_use]
    pub fn over(
        k: Kernel<'a, G>,
        own: Own,
        slots: Slots<256>,
        memory: &Untypeds<MOST_BLOCKS>,
        chunks: &'a mut [Chunk],
        accounts: &'a mut [Account],
    ) -> (Manager<'a, G>, u64) {
        let most = chunks.len().min(MOST_CHUNKS);
        let mut blocks = [None; MOST_BLOCKS];
        let (mut first, mut beyond) = (0usize, 0u64);
        for (place, (memory, bits)) in blocks.iter_mut().zip(memory.blocks()) {
            let fit = chunks_of(bits);
            let count = usize::try_from(fit)
                .unwrap_or(usize::MAX)
                .min(most.saturating_sub(first));
            let used = u64::try_from(count).unwrap_or(0);
            beyond = beyond.saturating_add(fit.saturating_sub(used));
            *place = Some(Block {
                memory,
                first,
                count,
                made: 0,
            });
            first = first.saturating_add(count);
        }
        let manager = Manager {
            k,
            own,
            slots,
            blocks,
            chunks,
            accounts,
            returned: (NONE, NONE),
            all: u32::try_from(first).unwrap_or(0),
            in_accounts: 0,
            lost: 0,
            stuck: 0,
            promised: 0,
            next_number: 1,
            landed: false,
            unsettled: None,
        };
        (manager, beyond)
    }

    /// What there is.
    #[must_use]
    pub fn state(&self) -> State {
        State {
            all: self.all,
            free: self.all.saturating_sub(self.in_accounts),
            promised: self.promised,
            lost: self.lost,
            stuck: self.stuck,
        }
    }

    // ---- lists -----------------------------------------------------

    fn chunk(&self, n: u16) -> Option<&Chunk> {
        self.chunks.get(usize::from(n))
    }

    fn chunk_mut(&mut self, n: u16) -> Option<&mut Chunk> {
        self.chunks.get_mut(usize::from(n))
    }

    /// The capability to chunk `n`, and its slot in `chunks`.
    fn memory(&self, n: u16) -> Result<(Cap<Untyped>, u32), Error> {
        let slot = u32::from(n).saturating_add(1);
        let at = SlotAddr::within(self.own.chunks.slot().index(), slot).ok_or(Error::NoSlot)?;
        Ok((Cap::at(at), slot))
    }

    /// The address of slot `slot` in `held`.
    fn held(&self, slot: u32) -> Result<SlotAddr, Error> {
        SlotAddr::within(self.own.held.slot().index(), slot).ok_or(Error::NoSlot)
    }

    /// Put chunk `n`, which is in no list, into account `a`.
    fn enter(&mut self, a: usize, n: u16, kind: Kind) {
        let Some(account) = self.accounts.get_mut(a) else {
            return;
        };
        let next = account.first;
        account.first = n;
        account.held = account.held.saturating_add(1);
        self.in_accounts = self.in_accounts.saturating_add(1);
        if let Some(chunk) = self.chunk_mut(n) {
            chunk.kind = kind;
            chunk.account = u16::try_from(a).unwrap_or(NONE);
            chunk.prev = NONE;
            chunk.next = next;
        }
        if let Some(after) = self.chunk_mut(next) {
            after.prev = n;
        }
    }

    /// Take chunk `n`, which nothing is made from any more, out of
    /// account `a` and among those that came back.
    fn leave(&mut self, a: usize, n: u16) {
        let Some(chunk) = self.chunk(n).copied() else {
            return;
        };
        let Some(account) = self.accounts.get_mut(a) else {
            return;
        };
        account.held = account.held.saturating_sub(1);
        if account.first == n {
            account.first = chunk.next;
        }
        if chunk.kind == Kind::Pages {
            account.pages = account.pages.saturating_sub(1);
            if account.home == n {
                account.home = NONE;
                account.thirds = 0;
            }
            if account.going == n {
                account.going = NONE;
            }
            self.slots.give_back(chunk.cnode);
        }
        self.in_accounts = self.in_accounts.saturating_sub(1);
        if let Some(before) = self.chunk_mut(chunk.prev) {
            before.next = chunk.next;
        }
        if let Some(after) = self.chunk_mut(chunk.next) {
            after.prev = chunk.prev;
        }
        self.come_back(n);
    }

    /// Put chunk `n`, which is in no list, last among those that came
    /// back.
    fn come_back(&mut self, n: u16) {
        let (first, last) = self.returned;
        if let Some(chunk) = self.chunk_mut(n) {
            *chunk = Chunk {
                kind: Kind::Returned,
                prev: last,
                ..Chunk::EMPTY
            };
        }
        if let Some(before) = self.chunk_mut(last) {
            before.next = n;
        }
        self.returned = (if first == NONE { n } else { first }, n);
    }

    /// The first of those that came back, in no list any more.
    fn first_back(&mut self) -> Option<u16> {
        let (n, last) = self.returned;
        let next = self.chunk(n)?.next;
        self.returned = if next == NONE {
            (NONE, NONE)
        } else {
            (next, last)
        };
        if let Some(after) = self.chunk_mut(next) {
            after.prev = NONE;
        }
        Some(n)
    }

    // ---- chunks ----------------------------------------------------

    /// One step of taking back everything made from chunk `n`:
    /// whether it is done.
    fn step_back(&self, n: u16) -> Result<bool, Error> {
        let (_, slot) = self.memory(n)?;
        match self.own.chunks.revoke(&self.k, slot) {
            Ok(()) => Ok(true),
            Err(e) if put_off(e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// As many steps as one request may take.
    fn take_back(&self, n: u16) -> Result<bool, Error> {
        for _ in 0..TRIES {
            if self.step_back(n)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether chunk `n`, which came back, begins anew.
    ///
    /// What was made from it is gone, but the kernel holds a frame
    /// until every core and the IOMMU have forgotten it, and until
    /// then the chunk goes on behind it. So it is tried with half of
    /// it at once, for which there is room at the start alone: the
    /// other half has the headers at its end.
    fn begins_anew(&self, n: u16) -> Result<(), Error> {
        let (memory, _) = self.memory(n)?;
        let trial = self.held(TRIAL)?;
        // A trial that was cut short left its half here, perhaps
        // another chunk's, and what it left unfinished may be the
        // revoke of this one.
        if !self.take_back(n)? {
            return Err(Error::Spent(Status::Preempted));
        }
        let (k, held) = (self.k, self.own.held);
        again(TRIES, || held.delete(&k, TRIAL), || ipc::yield_now(&k))?;
        let half = CHUNK_BITS.saturating_sub(1);
        let made = again(
            SOON,
            || memory.retype(&self.k, ObjectType::Untyped, half, &[trial]),
            || ipc::yield_now(&self.k),
        );
        match made {
            Ok(()) => {}
            // No room while something is still held: the kernel says
            // `Busy` where it can tell and this where it cannot.
            Err(Error::Kernel(Status::NoMemory)) => return Err(Error::Spent(Status::Busy)),
            Err(e) => return Err(e),
        }
        if self.take_back(n)? {
            Ok(())
        } else {
            Err(Error::Spent(Status::Preempted))
        }
    }

    /// A chunk that begins anew and is in no list. It has to go into
    /// one: [`Manager::enter`] or [`Manager::come_back`].
    fn fresh(&mut self) -> Result<u16, Error> {
        let mut why = Error::Kernel(Status::NoMemory);
        let mut held = NONE;
        for _ in 0..LOOK {
            if held != NONE && self.returned.0 == held {
                // Each was tried once.
                break;
            }
            let Some(n) = self.first_back() else { break };
            let mut tried = 0;
            if let Some(chunk) = self.chunk_mut(n) {
                core::mem::swap(&mut tried, &mut chunk.live);
            }
            let anew = self.begins_anew(n);
            if tried >= STUCK && !anew.is_err_and(put_off) {
                self.stuck = self.stuck.saturating_sub(1);
            }
            match anew {
                Ok(()) => return Ok(n),
                Err(e) if put_off(e) => {
                    self.come_back(n);
                    let tried = tried.saturating_add(1);
                    if let Some(chunk) = self.chunk_mut(n) {
                        chunk.live = tried;
                    }
                    if tried == STUCK {
                        self.stuck = self.stuck.saturating_add(1);
                    }
                    why = e;
                    if held == NONE {
                        held = n;
                    }
                }
                Err(_) => {
                    // Not in use and never again, and said.
                    self.lost = self.lost.saturating_add(1);
                    if let Some(chunk) = self.chunk_mut(n) {
                        chunk.kind = Kind::Lost;
                    }
                    self.all = self.all.saturating_sub(1);
                }
            }
        }
        for b in 0..self.blocks.len() {
            let Some(Some(block)) = self.blocks.get(b).copied() else {
                break;
            };
            if block.made == block.count {
                continue;
            }
            let n = u16::try_from(block.first.saturating_add(block.made)).map_err(|_| why)?;
            let (chunk, _) = self.memory(n)?;
            again(
                retype_tries(CHUNK_BITS),
                || {
                    let untyped = ObjectType::Untyped;
                    block
                        .memory
                        .retype(&self.k, untyped, CHUNK_BITS, &[chunk.slot()])
                },
                || ipc::yield_now(&self.k),
            )?;
            if let Some(Some(block)) = self.blocks.get_mut(b) {
                block.made = block.made.saturating_add(1);
            }
            return Ok(n);
        }
        Err(why)
    }

    /// The slot of page `page` in a chunk's CNode.
    fn page_slot(cnode: u32, page: u16) -> Result<SlotAddr, Error> {
        SlotAddr::within(cnode, u32::from(page).saturating_add(1)).ok_or(Error::NoSlot)
    }

    /// A page table out of the next page of chunk `n`, into the
    /// address space of account `a`.
    fn table(&mut self, a: usize, n: u16, address: u64, level: u8) -> Result<(), Error> {
        let (memory, _) = self.memory(n)?;
        let space: Cap<SpaceKind> = Cap::at(self.held(slot_of(SPACES, a))?);
        let k = self.k;
        let chunk = self.chunk_mut(n).ok_or(Error::NoSlot)?;
        let slot = Self::page_slot(chunk.cnode, chunk.top)?;
        let table: Cap<PageTable> = Untypeds::of(memory, CHUNK_BITS).make_at(&k, slot, 0)?;
        // The `GET` before it, in an account's first chunk, ends here.
        chunk.mark(chunk.top);
        chunk.top = chunk.top.saturating_add(1);
        again(
            TRIES,
            || space.map_table(&k, table, address, level),
            || ipc::yield_now(&k),
        )
    }

    /// A new page chunk for account `a`, with its tables.
    fn page_chunk(&mut self, a: usize) -> Result<u16, Error> {
        let n = self.fresh()?;
        let Some((cnode, _)) = self.slots.take() else {
            self.come_back(n);
            return Err(Error::NoSlot);
        };
        self.enter(a, n, Kind::Pages);
        if let Some(chunk) = self.chunk_mut(n) {
            chunk.cnode = cnode;
            chunk.top = CNODE_PAGES;
        }
        if let Some(account) = self.accounts.get_mut(a) {
            account.pages = account.pages.saturating_add(1);
            if account.home == NONE {
                account.home = n;
            }
        }
        let made = self.furnish(a, n, cnode);
        if let Err(e) = made {
            // It goes as one with nothing left in it goes.
            self.go(a, n);
            return Err(e);
        }
        Ok(n)
    }

    /// Make the CNode of page chunk `n` and the tables on the way to
    /// its pages.
    fn furnish(&mut self, a: usize, n: u16, cnode: u32) -> Result<(), Error> {
        let (memory, _) = self.memory(n)?;
        let _: Cap<CNode> =
            Untypeds::of(memory, CHUNK_BITS).make_at(&self.k, SlotAddr::root(cnode), PAGES_BITS)?;
        let account = *self.accounts.get(a).ok_or(Error::NoSlot)?;
        if account.home == n {
            self.table(a, n, REGION, 2)?;
        }
        let third = u32::from(n >> 9);
        let bit = 1u32.checked_shl(third).ok_or(Error::NoSlot)?;
        if account.thirds & bit == 0 {
            let at = REGION.saturating_add(u64::from(third) << 30);
            self.table(a, account.home, at, 3)?;
            if let Some(account) = self.accounts.get_mut(a) {
                account.thirds |= bit;
            }
        }
        self.table(a, n, address(n, 0), 4)
    }

    /// How many pages chunk `n` of `account` still has for a `GET`.
    fn room(&self, account: &Account, n: u16) -> u16 {
        let Some(chunk) = self.chunk(n) else { return 0 };
        if chunk.kind != Kind::Pages {
            return 0;
        }
        let kept = if account.home == n {
            THIRDS.saturating_sub(account.thirds.count_ones())
        } else {
            0
        };
        TOP.saturating_sub(u16::try_from(kept).unwrap_or(TOP))
            .saturating_sub(chunk.top)
    }

    /// Page chunk `n` of account `a` has nothing left in it: take it
    /// back, now if that is quick. Whether none is going any more.
    fn go(&mut self, a: usize, n: u16) -> bool {
        if let Some(account) = self.accounts.get_mut(a) {
            account.going = n;
        }
        self.gone(a)
    }

    /// Go on with the page chunk of account `a` that is going: whether
    /// none is any more. The account's first page chunk goes when it
    /// has nothing left and is the last: the others are beneath its
    /// tables.
    fn gone(&mut self, a: usize) -> bool {
        // The one that is going, and then perhaps the first.
        for _ in 0..2 {
            let Some(account) = self.accounts.get(a).copied() else {
                return true;
            };
            if account.going == NONE {
                return true;
            }
            if !matches!(self.take_back(account.going), Ok(true)) {
                return false;
            }
            self.leave(a, account.going);
            let last = account.pages == 2 && account.home != account.going;
            let empty = self.chunk(account.home).is_some_and(|c| c.live == 0);
            if last && empty {
                if let Some(now) = self.accounts.get_mut(a) {
                    now.going = account.home;
                }
            }
        }
        true
    }

    // ---- what a cell asks ------------------------------------------

    /// Whether whoever asked has gone.
    fn asker_gone(&self) -> bool {
        self.own.reply.meeting(&self.k) == Ok(0)
    }

    fn get(&mut self, a: usize, pages: u64) -> Answer {
        let Some(account) = self.accounts.get(a).copied() else {
            return Answer::of(REFUSED);
        };
        let Some(pages) = u16::try_from(pages)
            .ok()
            .filter(|p| *p != 0 && u64::from(*p) <= MOST_PAGES && account.space)
        else {
            return Answer::of(REFUSED);
        };
        if !self.gone(a) {
            return Answer::of(LATER);
        }
        let Some(account) = self.accounts.get(a).copied() else {
            return Answer::of(REFUSED);
        };
        let mut n = account.first;
        let mut found = None;
        for _ in 0..LOOK {
            let Some(chunk) = self.chunk(n) else { break };
            if self.room(&account, n) >= pages {
                found = Some(n);
                break;
            }
            n = chunk.next;
        }
        let n = match found {
            Some(n) => n,
            None if account.held >= account.limit => return Answer::of(LIMIT),
            None => match self.page_chunk(a) {
                Ok(n) => n,
                Err(e) => return Answer::failed(e),
            },
        };
        let Some(start) = self.chunk(n).map(|c| c.top) else {
            return Answer::of(REFUSED);
        };
        let (done, why) = self.fill(a, n, start, pages);
        let asker_gone = done != 0 && self.asker_gone();
        if let Some(chunk) = self.chunk_mut(n).filter(|_| done != 0) {
            chunk.mark(start);
            chunk.live = chunk.live.saturating_add(1);
        }
        if asker_gone {
            // Nobody would ever know the address.
            return self.let_go(a, address(n, start));
        }
        if done == 0 {
            if self.chunk(n).is_some_and(|c| c.live == 0) {
                self.empty(a, n);
            }
            return Answer::failed(why.unwrap_or(Error::NoSlot));
        }
        Answer::done(&[address(n, start), u64::from(done)])
    }

    /// Fill page chunk `n` from page `start`, its `top`, with frames
    /// that are mapped for account `a`: how many of `pages` pages are
    /// done, and why not all. A page that was used and not mapped is
    /// behind them and belongs to nothing.
    fn fill(&mut self, a: usize, n: u16, start: u16, pages: u16) -> (u16, Option<Error>) {
        let mut done = 0u16;
        while done < pages {
            // Between two frames is where giving up is cheap.
            if done != 0 && self.asker_gone() {
                break;
            }
            let page = start.saturating_add(done);
            let left = u64::from(pages.saturating_sub(done)).saturating_mul(PAGE_SIZE);
            let bits = frame_bits(address(n, page), left, FRAME_BITS);
            if let Err(e) = self.frame(a, n, page, bits) {
                return (done, Some(e));
            }
            done = done.saturating_add(pages_of(bits));
        }
        (done, None)
    }

    /// One frame of `2^bits` bytes at page `page` of chunk `n`, its
    /// `top`.
    fn frame(&mut self, a: usize, n: u16, page: u16, bits: u8) -> Result<(), Error> {
        let k = self.k;
        let (memory, _) = self.memory(n)?;
        let space: Cap<SpaceKind> = Cap::at(self.held(slot_of(SPACES, a))?);
        let chunk = self.chunk_mut(n).ok_or(Error::NoSlot)?;
        let slot = Self::page_slot(chunk.cnode, page)?;
        let frame: Cap<Frame> = Untypeds::of(memory, CHUNK_BITS).make_at(&k, slot, bits)?;
        chunk.top = page.saturating_add(pages_of(bits));
        let mapped = again(
            TRIES,
            || frame.map(&k, space, address(n, page), Access::Write, None),
            || ipc::yield_now(&k),
        );
        if mapped.is_err() {
            // Where the `GET` before it ends is seen by this mark, and
            // with it how its frames were cut. There is no frame here,
            // so nobody can let it go.
            chunk.mark(page);
            let cnode: Cap<CNode> = Cap::at(SlotAddr::root(chunk.cnode));
            let _ = again(
                TRIES,
                || cnode.delete(&k, slot.index()),
                || ipc::yield_now(&k),
            );
        }
        mapped
    }

    /// Nothing is left in page chunk `n`: it goes, if it may.
    fn empty(&mut self, a: usize, n: u16) {
        let Some(account) = self.accounts.get(a) else {
            return;
        };
        if account.home != n || account.pages == 1 {
            self.go(a, n);
        }
    }

    fn let_go(&mut self, a: usize, at: u64) -> Answer {
        let refused = Answer::of(REFUSED);
        let Some(offset) = at.checked_sub(REGION) else {
            return refused;
        };
        let page = u16::try_from((offset >> 12) & 511).unwrap_or(0);
        let Ok(n) = u16::try_from(offset >> CHUNK_BITS) else {
            return refused;
        };
        if at & PAGE_SIZE.saturating_sub(1) != 0 {
            return refused;
        }
        let Some(chunk) = self.chunk(n).copied() else {
            return refused;
        };
        // A cell may name any address: another's chunk, or one its own
        // `GET` did not answer with.
        if chunk.kind != Kind::Pages || usize::from(chunk.account) != a {
            return refused;
        }
        if !chunk.marked(page) {
            return refused;
        }
        if !self.gone(a) {
            return Answer::of(LATER);
        }
        let end = (page.saturating_add(1)..chunk.top)
            .find(|p| chunk.marked(*p))
            .unwrap_or(chunk.top);
        // The frames it was filled with: cut the same way again. The
        // first goes last, so that what was let go in part is let go
        // the rest of the way when it is asked again.
        let mut frames = [0u16; MOST_FRAMES];
        let mut count = 0usize;
        let mut next = page;
        while next < end {
            let left = u64::from(end.saturating_sub(next)).saturating_mul(PAGE_SIZE);
            if let Some(frame) = frames.get_mut(count) {
                *frame = next;
            }
            count = count.saturating_add(1);
            next = next.saturating_add(pages_of(frame_bits(address(n, next), left, FRAME_BITS)));
        }
        let k = self.k;
        let cnode: Cap<CNode> = Cap::at(SlotAddr::root(chunk.cnode));
        for frame in frames.iter().take(count).rev() {
            if *frame == page {
                // Whether this is still the caller's at all: to delete
                // what is not there is no error, to unmap it is one.
                let unmapped = Self::page_slot(chunk.cnode, page).and_then(|at| {
                    let first: Cap<Frame> = Cap::at(at);
                    again(TRIES, || first.unmap(&k), || ipc::yield_now(&k))
                });
                match unmapped {
                    Ok(()) | Err(Error::Kernel(Status::NotMapped)) => {}
                    // Let go before, never filled, or a page table.
                    Err(Error::Kernel(Status::EmptySlot | Status::WrongKind)) => return refused,
                    Err(e) => return Answer::failed(e),
                }
            }
            let slot = u32::from(*frame).saturating_add(1);
            let deleted = again(TRIES, || cnode.delete(&k, slot), || ipc::yield_now(&k));
            if let Err(e) = deleted {
                return Answer::failed(e);
            }
        }
        let live = chunk.live.saturating_sub(1);
        if let Some(chunk) = self.chunk_mut(n) {
            chunk.live = live;
        }
        if live == 0 {
            self.empty(a, n);
        }
        Answer::done(&[])
    }

    // ---- what an opener asks ---------------------------------------

    fn open(&mut self, opener: u64, limit: u64) -> Answer {
        let Some(limit) = u32::try_from(limit).ok().filter(|l| *l != 0) else {
            return Answer::of(REFUSED);
        };
        if self.unsettled.is_some() {
            return Answer::of(LATER);
        }
        if !self.calls_ended() {
            return Answer::of(LATER);
        }
        if limit > self.all.saturating_sub(self.promised) {
            return Answer::of(LIMIT);
        }
        let Some(a) = self.accounts.iter().position(|a| a.number == 0) else {
            return Answer::of(LIMIT);
        };
        let number = self.next_number;
        if number >= OPENER {
            return Answer::of(LIMIT);
        }
        if let Err(e) = self.empty_handout() {
            return Answer::failed(e);
        }
        // An owner's copy of the account's own, and what the cell gets
        // beneath it: one `Revoke` ends that and every copy of it. A
        // capability with a badge can never be revoked itself.
        let (k, held) = (self.k, self.own.held);
        let slot = slot_of(CALLS, a);
        let rights = Rights::WRITE.union(Rights::REVOKE);
        if let Err(e) = held.copy_owner(&k, self.own.endpoint.slot(), slot, rights) {
            return Answer::failed(e);
        }
        let minted = self
            .held(slot)
            .and_then(|own| held.mint(&k, own, HANDOUT, Rights::WRITE, number));
        if let Err(e) = minted {
            let _ = again(TRIES, || held.delete(&k, slot), || ipc::yield_now(&k));
            return Answer::failed(e);
        }
        self.next_number = number.saturating_add(1);
        self.promised = self.promised.saturating_add(limit);
        if let Some(account) = self.accounts.get_mut(a) {
            *account = Account {
                number,
                opener,
                limit,
                calls: true,
                ..Account::EMPTY
            };
        }
        Answer {
            gift: Some(Gift::Account(a)),
            ..Answer::done(&[number, u64::from(CHUNK_BITS)])
        }
    }

    /// While the way in of an account that is closing is being taken
    /// back, the kernel makes no copy of the endpoint. So whoever
    /// opens one goes on with that, and waits for no other opener.
    /// Whether it is done.
    fn calls_ended(&mut self) -> bool {
        for a in 0..self.accounts.len() {
            let ending = |a: Option<&Account>| a.is_some_and(|a| a.closing && a.calls);
            if ending(self.accounts.get(a)) {
                self.close(a);
                if ending(self.accounts.get(a)) {
                    return false;
                }
            }
        }
        true
    }

    fn space(&mut self, a: usize) -> Answer {
        let k = self.k;
        let Some(account) = self.accounts.get_mut(a) else {
            return Answer::of(REFUSED);
        };
        if account.space || !self.landed {
            return Answer::of(REFUSED);
        }
        let landing = SlotAddr::root(self.own.landing);
        match self.own.held.move_in(&k, landing, slot_of(SPACES, a)) {
            Ok(()) => {
                account.space = true;
                self.landed = false;
                Answer::done(&[])
            }
            Err(e) => Answer::failed(e),
        }
    }

    fn allow(&mut self, a: usize) -> Answer {
        if self
            .accounts
            .get(a)
            .is_none_or(|account| account.held >= account.limit)
        {
            return Answer::of(LIMIT);
        }
        if let Err(e) = self.empty_handout() {
            return Answer::failed(e);
        }
        let n = match self.fresh() {
            Ok(n) => n,
            Err(e) => return Answer::failed(e),
        };
        self.enter(a, n, Kind::Allowance);
        let given = self.memory(n).and_then(|(memory, _)| {
            let held = self.own.held;
            held.copy_owner(&self.k, memory.slot(), HANDOUT, Rights::ALL)
        });
        if let Err(e) = given {
            self.leave(a, n);
            return Answer::failed(e);
        }
        Answer {
            gift: Some(Gift::Chunk(a, usize::from(n))),
            ..Answer::done(&[u64::from(CHUNK_BITS)])
        }
    }

    /// What was not taken by who it was for goes, if it is there.
    fn empty_handout(&self) -> Result<(), Error> {
        let (k, held) = (self.k, self.own.held);
        again(TRIES, || held.delete(&k, HANDOUT), || ipc::yield_now(&k))
    }

    /// One step of ending account `a`: how many are left at least.
    fn close(&mut self, a: usize) -> Answer {
        let Some(account) = self.accounts.get_mut(a) else {
            return Answer::of(REFUSED);
        };
        account.closing = true;
        let account = *account;
        let left = |held: u32| Answer::done(&[u64::from(held).saturating_add(1)]);
        let (k, held) = (self.k, self.own.held);
        if account.calls {
            // The cell's own copies of it may be many.
            let slot = slot_of(CALLS, a);
            let ended = held.revoke(&k, slot).and_then(|()| held.delete(&k, slot));
            return match ended {
                Ok(()) => {
                    if let Some(account) = self.accounts.get_mut(a) {
                        account.calls = false;
                    }
                    left(account.held)
                }
                Err(e) if put_off(e) => left(account.held.saturating_add(1)),
                Err(e) => Answer::failed(e),
            };
        }
        // The first page chunk has tables above the others' and comes
        // after them only by chance: nothing is asked of the order,
        // since the address space's cell has ended or is ending.
        if account.first != NONE {
            return match self.step_back(account.first) {
                Ok(true) => {
                    self.leave(a, account.first);
                    left(account.held.saturating_sub(1))
                }
                Ok(false) => left(account.held),
                Err(e) => Answer::failed(e),
            };
        }
        if account.space {
            match held.delete(&k, slot_of(SPACES, a)) {
                Ok(()) => {}
                Err(e) if put_off(e) => return left(0),
                Err(e) => return Answer::failed(e),
            }
        }
        self.promised = self.promised.saturating_sub(account.limit);
        if let Some(account) = self.accounts.get_mut(a) {
            *account = Account::EMPTY;
        }
        Answer::done(&[0])
    }

    // ---- requests --------------------------------------------------

    /// The row of the account with this number.
    fn row(&self, number: u64) -> Option<usize> {
        if number == 0 {
            return None;
        }
        self.accounts.iter().position(|a| a.number == number)
    }

    /// Do what is asked.
    pub fn handle(&mut self, request: &Request) -> Answer {
        self.landed |= request.took;
        let answer = if request.badge & OPENER != 0 {
            self.opener(request)
        } else {
            self.cell(request)
        };
        if self.landed {
            // It was not asked for, or not used.
            let _ = self.empty_landing();
        }
        answer
    }

    fn empty_landing(&mut self) -> Result<(), Error> {
        let (k, root, landing) = (self.k, self.own.root, self.own.landing);
        again(TRIES, || root.delete(&k, landing), || ipc::yield_now(&k))?;
        self.landed = false;
        Ok(())
    }

    fn opener(&mut self, request: &Request) -> Answer {
        let refused = Answer::of(REFUSED);
        match (request.label, request.count) {
            (OPEN, 1) => return self.open(request.badge, request.word),
            (STATE, 0) => {
                let state = self.state();
                return Answer::done(&[
                    u64::from(state.all),
                    u64::from(state.free),
                    u64::from(state.promised),
                    u64::from(CHUNK_BITS),
                    u64::from(state.lost),
                    u64::from(state.stuck),
                ]);
            }
            (SPACE | ALLOW | CLOSE, 1) => {}
            _ => return refused,
        }
        let Some(a) = self.row(request.word) else {
            return refused;
        };
        let Some(account) = self.accounts.get(a) else {
            return refused;
        };
        if account.opener != request.badge && request.badge != MASTER {
            return refused;
        }
        // The slot it is in is the one to hand over with, and its
        // account is not to end or grow around it.
        if self.unsettled.is_some() {
            return Answer::of(LATER);
        }
        match request.label {
            CLOSE => self.close(a),
            _ if account.closing => refused,
            SPACE => self.space(a),
            _ => self.allow(a),
        }
    }

    fn cell(&mut self, request: &Request) -> Answer {
        let refused = Answer::of(REFUSED);
        let Some(a) = self.row(request.badge) else {
            return refused;
        };
        let Some(account) = self.accounts.get(a).filter(|a| !a.closing) else {
            return refused;
        };
        match (request.label, request.count) {
            (GET, 1) => self.get(a, request.word),
            (LET_GO, 1) => self.let_go(a, request.word),
            (HELD, 0) => Answer::done(&[
                u64::from(account.held),
                u64::from(account.limit),
                u64::from(CHUNK_BITS),
            ]),
            _ => refused,
        }
    }

    /// What `answer` was to hand over was taken, or was not: then it
    /// was never given. At most [`SETTLE_CALLS`] calls to the kernel:
    /// this is on the time of whoever asks next.
    ///
    /// # Errors
    /// The kernel's. What it was stays the account's, and the next
    /// request goes on with this where it stopped.
    pub fn settle(&mut self, answer: &Answer, taken: bool) -> Result<(), Error> {
        if !taken && answer.gift.is_some() {
            self.unsettled = answer.gift;
        }
        self.go_on_settling()
    }

    /// Settle what is left of the last answer nobody took. There is
    /// one at most: nothing else is handed over while there is.
    fn go_on_settling(&mut self) -> Result<(), Error> {
        let Some(gift) = self.unsettled else {
            return Ok(());
        };
        let (k, held) = (self.k, self.own.held);
        again(SOON, || held.delete(&k, HANDOUT), || ipc::yield_now(&k))?;
        match gift {
            Gift::Chunk(a, n) => {
                // That was the only one: nothing was made from it.
                let n = u16::try_from(n).map_err(|_| Error::NoSlot)?;
                self.leave(a, n);
            }
            Gift::Account(a) => {
                // Nothing is ever in such an account: two steps.
                for _ in 0..2 {
                    if self.accounts.get(a).is_some_and(|a| a.number != 0) {
                        self.close(a);
                    }
                }
                if self.accounts.get(a).is_some_and(|a| a.number != 0) {
                    return Err(Error::Spent(Status::Busy));
                }
            }
        }
        self.unsettled = None;
        Ok(())
    }

    /// Serve for ever. Back only with an error that stays.
    pub fn serve(&mut self) -> Error {
        let mut answer: Option<Answer> = None;
        let mut failed = 0u32;
        loop {
            match self.next(answer.take()) {
                Ok(request) => {
                    failed = 0;
                    answer = request.map(|request| self.handle(&request));
                }
                Err(e) => {
                    failed = failed.saturating_add(1);
                    if failed >= SERVE_TRIES {
                        return e;
                    }
                    // Refused for want of time, it runs again only
                    // with its reserve filled: to give that up would
                    // cost whoever waits another period.
                    if e != Error::Kernel(Status::NotConfigured) {
                        ipc::yield_now(&self.k);
                    }
                }
            }
        }
    }

    /// Give the last answer and wait for the next request; nothing
    /// for what is none.
    fn next(&mut self, answer: Option<Answer>) -> Result<Option<Request>, Error> {
        let k = self.k;
        let Own {
            endpoint, reply, ..
        } = self.own;
        let taking = TAKEN.filter(|_| !self.landed);
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        match taking {
            Some(taking) => buffer.take_into(&[SlotAddr::root(self.own.landing)], taking)?,
            None => buffer.take_into(&[], Taking::new(0, false, false, 0).ok_or(Error::NoSlot)?)?,
        }
        let served = match &answer {
            None => ipc::recv(&k, endpoint, reply, columen_abi::FOREVER),
            Some(answer) => {
                let gift = match answer.gift {
                    None => None,
                    Some(_) => Some([(self.held(HANDOUT)?, Transfer::Give)]),
                };
                let message = Message {
                    label: answer.label,
                    words: answer.words(),
                    caps: gift.as_ref().map_or(&[], |g| g.as_slice()),
                };
                ipc::reply_recv(&k, reply, endpoint, &message, columen_abi::FOREVER)?
            }
        };
        self.heard(answer.as_ref(), &served)
    }

    /// The request in `served`, once what became of the answer `before`
    /// it is written down: on the time of whoever asks now, and before
    /// anything reads the books. The marks that say it come once, beside
    /// an error as well.
    fn heard(
        &mut self,
        before: Option<&Answer>,
        served: &Served,
    ) -> Result<Option<Request>, Error> {
        // Where this fails the next request goes on with it, and
        // whoever asks now is to have an answer all the same.
        let _ = match before {
            Some(before) => self.settle(before, served.handed_over() == Some(HandedOver::Whole)),
            None => self.go_on_settling(),
        };
        match served.heard? {
            Heard::Message(message) => Ok(Some(request(&message))),
            // Its endpoint is nobody's for faults and its thread
            // listens to no notification.
            Heard::Fault(_) | Heard::Notified(_) => Ok(None),
        }
    }
}

/// How often the server's own receive may fail, one time after the
/// other, before that is its end.
const SERVE_TRIES: u32 = 10_000;

/// The most frames one `GET` is made of: up to four to the first
/// multiple of 64 KiB, sixteen whole, four for the rest.
const MOST_FRAMES: usize = 24;

/// The request a message is.
fn request(message: &Incoming) -> Request {
    Request {
        badge: message.badge,
        label: message.label,
        count: message.words,
        word: message.first.first().copied().unwrap_or(0),
        took: message.caps != 0,
    }
}

/// The slot of the account in row `a`, counted from `first`.
fn slot_of(first: u32, a: usize) -> u32 {
    first.saturating_add(u32::try_from(a).unwrap_or(0))
}

/// Where page `page` of chunk `n` is in whose address space it is.
fn address(n: u16, page: u16) -> u64 {
    REGION
        .saturating_add(u64::from(n) << CHUNK_BITS)
        .saturating_add(u64::from(page).saturating_mul(PAGE_SIZE))
}

/// The pages of a frame of `2^bits` bytes.
fn pages_of(bits: u8) -> u16 {
    1u16.checked_shl(u32::from(bits.saturating_sub(12)))
        .unwrap_or(1)
}
