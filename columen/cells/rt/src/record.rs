//! A cell's start record: what its first thread is told of the cell
//! it finds itself in (docs/spec/columen-memory-manager.md §5).
//!
//! One sealed page, written by whoever builds the cell and read by
//! the runtime before the program's first own line. It names
//! addresses and slots and gives nothing: what is in a slot is the
//! kernel's to say. Both sides are in this one file.

use columen_abi::{SlotAddr, PAGE_SIZE};

/// The first word: `columcel`, least byte first.
const MAGIC: u64 = u64::from_le_bytes(*b"columcel");
/// The second: this layout.
const VERSION: u64 = 1;
/// The words before the first entry: the two above, the trap page,
/// the message buffer, the stack's first address and its end, the
/// number of entries, and one that is nought.
const HEAD: usize = 8;
/// The most capabilities a record names.
pub const MOST_GIVEN: usize = 60;
/// The words of the longest record.
pub const MOST_WORDS: usize = 128;
const _: () = assert!(HEAD + 2 * MOST_GIVEN == MOST_WORDS);
/// The bytes of the longest record: what is written of the page.
pub const MOST_BYTES: usize = 1024;
const _: () = assert!(8 * MOST_WORDS == MOST_BYTES);

/// What a capability a cell was started with is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Given {
    /// An endpoint of whoever started the cell, for the cell to call:
    /// to say that it is ready, or how it ended. Its faults are told
    /// there too, but not through this: the thread has a copy of its
    /// own, and the cell may delete this one.
    Parent = 1,
    /// Its own root CNode, to be read and written.
    Root = 2,
    /// Untyped memory for its own objects, with the owner's right.
    /// The number: its size as a power of two.
    Memory = 3,
    /// Untyped memory it is to look after for others, with the
    /// owner's right. The number: its size as a power of two. There
    /// can be many.
    Block = 4,
    /// The endpoint it serves, with every right and no badge.
    Serves = 5,
    /// No capability: from this slot up to the number, not included,
    /// the slots of its root CNode are empty.
    Free = 6,
    /// Its account with the memory manager
    /// (docs/spec/columen-memory-manager.md §4).
    Account = 7,
    /// An endpoint to call or a notification to signal, of a service.
    /// The number says of which: whoever starts the cell and the cell
    /// agree on it.
    Service = 8,
    /// Its own address space, to map into. Nothing is mapped in the
    /// `2^`[`crate::window::WINDOW_BITS`] bytes from
    /// [`crate::start::WINDOW_AT`] on.
    Space = 9,
    /// The right to vouch for code: to endorse, and no more.
    Exec = 10,
    /// The trap page, to be read, for the cells it starts.
    TrapPage = 11,
    /// No capability of its own: how many counts of the time counter
    /// it is to wait at most for an answer from what is in this slot.
    Patience = 12,
    /// What puts time into contexts, with the right to use it. The
    /// number: how many counts of the time counter a second has.
    Control = 13,
    /// No capability: how many cores there are.
    Cores = 14,
    /// No capability: some of a core's time is out already. The
    /// number: the parts in 100, and above bit 32 the core. A core
    /// that is not named has none out.
    Spoken = 15,
    /// The device box, to use what is in it
    /// (docs/spec/columen-devices.md §2): a CNode.
    DeviceBox = 16,
    /// A frame that the cell shares with one other, to read and to write
    /// (docs/spec/columen-shared-memory.md). The number says with whom:
    /// [`crate::start::Shared`].
    Shared = 17,
    /// The notification that a service of its rings, whose number goes with
    /// it, to take bits from. Its thread is bound to it: a receive hears it
    /// too ([`crate::ipc::Heard::Notified`]).
    Listens = 18,
    /// The same one, for the service: to ring it. With it goes the client's
    /// entry. It is there before either of the two, and after.
    Rings = 19,
    /// No capability: half of a secret that each instance of the cell is
    /// given again, and no other cell. The first one is the first half.
    Secret = 20,
}

impl Given {
    /// What this number stands for, if anything.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Option<Given> {
        Some(match raw {
            1 => Given::Parent,
            2 => Given::Root,
            3 => Given::Memory,
            4 => Given::Block,
            5 => Given::Serves,
            6 => Given::Free,
            7 => Given::Account,
            8 => Given::Service,
            9 => Given::Space,
            10 => Given::Exec,
            11 => Given::TrapPage,
            12 => Given::Patience,
            13 => Given::Control,
            14 => Given::Cores,
            15 => Given::Spoken,
            16 => Given::DeviceBox,
            17 => Given::Shared,
            18 => Given::Listens,
            19 => Given::Rings,
            20 => Given::Secret,
            _ => return None,
        })
    }

    /// The number that stands for it.
    #[must_use]
    pub const fn raw(self) -> u32 {
        match self {
            Given::Parent => 1,
            Given::Root => 2,
            Given::Memory => 3,
            Given::Block => 4,
            Given::Serves => 5,
            Given::Free => 6,
            Given::Account => 7,
            Given::Service => 8,
            Given::Space => 9,
            Given::Exec => 10,
            Given::TrapPage => 11,
            Given::Patience => 12,
            Given::Control => 13,
            Given::Cores => 14,
            Given::Spoken => 15,
            Given::DeviceBox => 16,
            Given::Shared => 17,
            Given::Listens => 18,
            Given::Rings => 19,
            Given::Secret => 20,
        }
    }
}

/// A capability a cell was started with: a slot of its root CNode,
/// what it is for, and a number that goes with it (what of, the
/// purpose says).
pub type Entry = (Given, u32, u64);

/// Where in the cell's address space its first thread's things are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Places {
    /// The registered trap page.
    pub trap_page: u64,
    /// The message buffer.
    pub buffer: u64,
    /// The first address of the stack.
    pub stack: u64,
    /// The end of the stack.
    pub stack_end: u64,
}

impl Places {
    /// Pages at addresses that are pages', and a stack.
    fn sound(&self) -> bool {
        let page = |at: u64| at != 0 && at & PAGE_SIZE.saturating_sub(1) == 0;
        page(self.trap_page)
            && page(self.buffer)
            && page(self.stack)
            && page(self.stack_end)
            && self.stack < self.stack_end
    }
}

/// Write a record: the bytes to put at the start of a page of
/// noughts. Nothing for more entries than [`MOST_GIVEN`], a slot that
/// is nought (the kernel's own) or places that are no pages.
#[must_use]
pub fn write(places: &Places, given: &[Entry]) -> Option<[u8; MOST_BYTES]> {
    if given.len() > MOST_GIVEN || !places.sound() {
        return None;
    }
    let mut words = [0u64; MOST_WORDS];
    let (head, entries) = words.split_at_mut(HEAD);
    head.copy_from_slice(&[
        MAGIC,
        VERSION,
        places.trap_page,
        places.buffer,
        places.stack,
        places.stack_end,
        u64::try_from(given.len()).ok()?,
        0,
    ]);
    for (entry, (what, slot, value)) in entries.as_chunks_mut::<2>().0.iter_mut().zip(given) {
        if *slot == 0 {
            return None;
        }
        *entry = [u64::from(what.raw()) | u64::from(*slot) << 32, *value];
    }
    let mut bytes = [0u8; MOST_BYTES];
    for (to, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    Some(bytes)
}

/// A record as the cell reads it.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    places: Places,
    entries: &'a [u64],
}

impl<'a> Record<'a> {
    /// The record these words begin with, or nothing if they are none
    /// of this version or one that [`write()`] does not write.
    #[must_use]
    pub fn read(words: &'a [u64]) -> Option<Record<'a>> {
        let (head, rest) = words.split_at_checked(HEAD)?;
        let [magic, version, trap_page, buffer, stack, stack_end, count, 0] = *head else {
            return None;
        };
        let places = Places {
            trap_page,
            buffer,
            stack,
            stack_end,
        };
        let count = usize::try_from(count).ok()?;
        if magic != MAGIC || version != VERSION || !places.sound() {
            return None;
        }
        Some(Record {
            places,
            entries: rest.get(..count.checked_mul(2)?)?,
        })
    }

    /// Where the trap page is.
    #[must_use]
    pub const fn trap_page(&self) -> u64 {
        self.places.trap_page
    }

    /// Where the first thread's message buffer is.
    #[must_use]
    pub const fn buffer(&self) -> u64 {
        self.places.buffer
    }

    /// The first thread's stack, from its first address to its end.
    #[must_use]
    pub const fn stack(&self) -> (u64, u64) {
        (self.places.stack, self.places.stack_end)
    }

    /// The first capability that is for this, and its number.
    #[must_use]
    pub fn given(&self, what: Given) -> Option<(SlotAddr, u64)> {
        self.all(what).next()
    }

    /// Every capability that is for this, and its number.
    pub fn all(&self, what: Given) -> impl Iterator<Item = (SlotAddr, u64)> + 'a {
        let entries = self.entries.as_chunks::<2>().0.iter();
        entries.filter_map(move |[name, value]| {
            let slot = u32::try_from(name >> 32).ok()?;
            let named = name & 0xffff_ffff == u64::from(what.raw());
            named.then_some((SlotAddr::root(slot), *value))
        })
    }
}
