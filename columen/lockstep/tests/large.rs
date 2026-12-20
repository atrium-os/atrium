//! The rules of mapping that need addresses and large frames, which
//! the model has neither of (kernel spec §3.6; gate list item 7 of the
//! findings register). The kernel alone, on 4 MiB of memory: a frame
//! goes only where an entry is its size, a large page and a table
//! never share a place, and every refusal leaves the memory as it was.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions
)]

use columen_abi::{Access, Error, ObjectType, Rights};
use columen_core::{
    Boot, Fault, Header, Kernel, Keys, Mem, Phys, SlotName, Stop, BOOT_UNTYPED_INDEX, HEADER_BYTES,
    SLOT_BYTES,
};

/// Memory of any size: the array of the other tests would not fit a
/// test's stack.
#[derive(Clone, PartialEq, Eq)]
struct VecMem {
    base: u64,
    words: Vec<u64>,
}

impl VecMem {
    fn at(&self, at: Phys) -> Result<usize, Fault> {
        at.raw()
            .checked_sub(self.base)
            .map(|off| (off / 8) as usize)
            .filter(|i| *i < self.words.len())
            .ok_or(Fault::NoMemory(at))
    }
}

impl Mem for VecMem {
    fn load(&self, at: Phys) -> Result<u64, Fault> {
        Ok(self.words[self.at(at)?])
    }
    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault> {
        let i = self.at(at)?;
        self.words[i] = word;
        Ok(())
    }
    fn zero(&mut self, from: Phys, words: u64) -> Result<(), Fault> {
        for n in 0..words {
            self.store(from.word(n).ok_or(Fault::BadAddress(from.raw()))?, 0)?;
        }
        Ok(())
    }
}

const BASE: u64 = 0x40_0000;
const UNTYPED_BITS: u8 = 22;
const SLOT_COUNT_BITS: u8 = 5;
const ROOT_BODY: u64 = BASE + (1 << UNTYPED_BITS);
const ROOT_HEADER: u64 = ROOT_BODY + (SLOT_BYTES << SLOT_COUNT_BITS);
const UNTYPED_HEADER: u64 = ROOT_HEADER + HEADER_BYTES;
const NX: u64 = 1 << 63;

// The root CNode's slots.
const LARGE: u32 = 3;
const LARGE_COPY: u32 = 4;
const SMALL: u32 = 5;
const TWO_PAGES: u32 = 6;
const SPACE: u32 = 7;
const TOP: u32 = 8;
const SECOND: u32 = 9;
const THIRD: u32 = 10;
const LAST: u32 = 11;
const SPARE: u32 = 12;
const SMALL_COPY: u32 = 13;

/// An address in the second entry of the third level, above the
/// 64 KiB nothing is mapped in.
const HERE: u64 = 1 << 21;
/// The next large page.
const NEXT: u64 = 2 << 21;

struct World {
    k: Kernel<VecMem>,
    root: Header,
}

impl World {
    fn name(&self, index: u32) -> SlotName {
        SlotName {
            cnode: self.root,
            index,
        }
    }

    fn object(&self, index: u32) -> Header {
        let at = self.k.slot(self.name(index)).unwrap();
        self.k.cap(at).unwrap().unwrap().object
    }

    /// A large frame first, so that it lies on a large-page boundary,
    /// then two small ones, an address space and tables, of which the
    /// top three levels are installed.
    fn new() -> World {
        let words = ((UNTYPED_HEADER + HEADER_BYTES - BASE) / 8) as usize;
        let mem = VecMem {
            base: BASE,
            words: vec![0xa5a5_a5a5_a5a5_a5a5; words],
        };
        let (k, root) = Kernel::boot(
            mem,
            Keys::new(7, 11),
            Boot {
                root_header: Phys::new(ROOT_HEADER).unwrap(),
                root_body: Phys::new(ROOT_BODY).unwrap(),
                root_slot_bits: SLOT_COUNT_BITS,
                untyped_header: Phys::new(UNTYPED_HEADER).unwrap(),
                untyped_base: Phys::new(BASE).unwrap(),
                untyped_bits: UNTYPED_BITS,
                controls: None,
            },
        )
        .unwrap();
        let mut w = World { k, root };
        let u = w.name(BOOT_UNTYPED_INDEX);
        let make = |w: &mut World, kind, bits, slots: &[u32]| {
            let dsts: Vec<SlotName> = slots.iter().map(|s| w.name(*s)).collect();
            w.k.retype(u, kind, bits, &dsts).unwrap();
        };
        make(&mut w, ObjectType::Frame, 21, &[LARGE]);
        make(&mut w, ObjectType::Frame, 0, &[SMALL]);
        make(&mut w, ObjectType::Frame, 13, &[TWO_PAGES]);
        make(&mut w, ObjectType::AddressSpace, 0, &[SPACE]);
        make(
            &mut w,
            ObjectType::PageTable,
            0,
            &[TOP, SECOND, THIRD, LAST, SPARE],
        );
        for (from, to) in [(LARGE, LARGE_COPY), (SMALL, SMALL_COPY)] {
            w.k.copy(w.name(from), w.name(to), Rights::ALL).unwrap();
        }
        for (table, level) in [(TOP, 1), (SECOND, 2), (THIRD, 3)] {
            w.k.map_table(w.name(table), w.name(SPACE), 0, level)
                .unwrap();
        }
        assert!(w.object(LARGE).body(w.k.mem()).unwrap().aligned(21));
        w
    }

    fn map(&mut self, frame: u32, vaddr: u64, access: Access) -> Result<(), Stop> {
        self.k
            .map(self.name(frame), self.name(SPACE), vaddr, access, None)
    }

    /// The call is refused with `error` and changes nothing.
    fn refused(&self, error: Error, call: impl Fn(&mut World) -> Result<(), Stop>) {
        let mut copy = World {
            k: self.k.clone(),
            root: self.root,
        };
        match call(&mut copy) {
            Err(Stop::Refused(e)) => assert_eq!(e, error),
            other => panic!("not refused: {other:?}"),
        }
        assert!(copy.k == self.k, "a refused call changed the memory");
    }

    fn entry(&self, table: u32, index: u64) -> u64 {
        self.object(table).entry(self.k.mem(), index).unwrap()
    }

    fn body(&self, frame: u32) -> u64 {
        self.object(frame).body(self.k.mem()).unwrap().raw()
    }
}

/// Review finding C37-2. The level a frame goes to is the frame's, not
/// the caller's: a 4 KiB frame is an entry of the last level or nothing.
/// With only three levels installed it finds no table, and never
/// becomes an entry of the third level, where it would translate 2 MiB.
#[test]
fn a_small_frame_never_becomes_an_entry_of_a_higher_level() {
    let mut w = World::new();
    w.refused(Error::NotConfigured, |w| w.map(SMALL, HERE, Access::Read));
    assert_eq!(w.entry(THIRD, 1), 0);
    w.k.map_table(w.name(LAST), w.name(SPACE), HERE, 4).unwrap();
    w.map(SMALL, HERE, Access::Read).unwrap();
    // The third level points to the table; the page is in the last
    // level, user, readable, not writable, not executable, not large.
    assert_eq!(
        w.entry(THIRD, 1),
        w.body(LAST) | 7,
        "a pointer to the last table"
    );
    assert_eq!(w.entry(LAST, 0), w.body(SMALL) | NX | 5);
    assert_eq!(w.object(LAST).entries(w.k.mem()).unwrap(), 1);
    // A frame of two pages is two entries, in order, at a multiple of
    // its size, and not over what is there.
    w.refused(Error::BadArgument, |w| {
        w.map(TWO_PAGES, HERE + (3 << 12), Access::Write)
    });
    w.refused(Error::AlreadyMapped, |w| {
        w.map(TWO_PAGES, HERE, Access::Write)
    });
    w.map(TWO_PAGES, HERE + (2 << 12), Access::Write).unwrap();
    assert_eq!(w.entry(LAST, 2), w.body(TWO_PAGES) | NX | 7);
    assert_eq!(w.entry(LAST, 3), (w.body(TWO_PAGES) + 4096) | NX | 7);
    assert_eq!(w.entry(LAST, 4), 0);
    // Its second page is taken too.
    w.refused(Error::AlreadyMapped, |w| {
        w.map(SMALL_COPY, HERE + (3 << 12), Access::Read)
    });
    assert_eq!(w.object(LAST).entries(w.k.mem()).unwrap(), 2);
    assert_eq!(w.object(TWO_PAGES).cpu_writers(w.k.mem()).unwrap(), 1);
    // Unmapping clears both, and the count of writers.
    w.k.unmap(w.name(TWO_PAGES)).unwrap();
    assert_eq!((w.entry(LAST, 2), w.entry(LAST, 3)), (0, 0));
    assert_eq!(w.object(TWO_PAGES).cpu_writers(w.k.mem()).unwrap(), 0);
    assert_eq!(w.object(LAST).entries(w.k.mem()).unwrap(), 1);
}

/// Review finding C19-4. A frame of one large page is one entry of the
/// third level, marked as a page. Where it is, no table goes and no
/// small frame; where a table is, it does not go.
#[test]
fn a_large_page_and_a_table_never_share_a_place() {
    let mut w = World::new();
    // Not at an address inside a large page.
    w.refused(Error::BadArgument, |w| {
        w.map(LARGE, HERE + (1 << 12), Access::Read)
    });
    w.map(LARGE, HERE, Access::Write).unwrap();
    assert_eq!(w.entry(THIRD, 1), w.body(LARGE) | NX | 0x87);
    assert_eq!(w.object(THIRD).below(w.k.mem(), 1).unwrap(), 0);
    assert_eq!(w.object(THIRD).entries(w.k.mem()).unwrap(), 1);
    // A table where the large page is.
    w.refused(Error::AlreadyMapped, |w| {
        w.k.map_table(w.name(LAST), w.name(SPACE), HERE, 4)
    });
    // A small frame under the large page: there is no table to walk
    // to, and the answer is not "install one".
    w.refused(Error::AlreadyMapped, |w| w.map(SMALL, HERE, Access::Read));
    // The large page where a table is.
    w.k.map_table(w.name(LAST), w.name(SPACE), NEXT, 4).unwrap();
    w.refused(Error::AlreadyMapped, |w| {
        w.map(LARGE_COPY, NEXT, Access::Read)
    });
    // A table that holds a large page does not come out.
    w.refused(Error::NotEmpty, |w| w.k.unmap_table(w.name(THIRD)));
    // Sealing waits for the writable mapping to go, and then no
    // writable mapping is made through any capability.
    w.refused(Error::MappingConflict, |w| w.k.seal(w.name(LARGE)));
    w.k.unmap(w.name(LARGE)).unwrap();
    assert_eq!(w.entry(THIRD, 1), 0);
    w.k.seal(w.name(LARGE)).unwrap();
    w.refused(Error::Sealed, |w| w.map(LARGE_COPY, HERE, Access::Write));
    w.map(LARGE_COPY, HERE, Access::Read).unwrap();
    assert_eq!(w.entry(THIRD, 1), w.body(LARGE) | NX | 0x85);
    // And once the page is gone a table goes there.
    w.k.delete(w.name(LARGE_COPY), 9).unwrap();
    assert_eq!(w.entry(THIRD, 1), 0);
    w.k.map_table(w.name(SPARE), w.name(SPACE), HERE, 4)
        .unwrap();
}

/// Review finding C19-3, as far as it can be asked before threads: no
/// frame goes to an address that is not the user's, and an executable
/// mapping is not to be had without a grant.
#[test]
fn no_frame_goes_outside_the_users_addresses() {
    let mut w = World::new();
    w.k.map_table(w.name(LAST), w.name(SPACE), HERE, 4).unwrap();
    for vaddr in [1 << 47, 256 << 39, u64::MAX << 47, u64::MAX << 12, 1 << 63] {
        w.refused(Error::BadArgument, |w| w.map(SMALL, vaddr, Access::Read));
        w.refused(Error::BadArgument, |w| w.map(LARGE, vaddr, Access::Read));
    }
    // Not a multiple of a page.
    w.refused(Error::BadArgument, |w| w.map(SMALL, 8, Access::Read));
    w.refused(Error::NoRights, |w| w.map(SMALL, HERE, Access::Exec));
    // The last user page of the table is the user's.
    w.map(SMALL, HERE + (511 << 12), Access::Write).unwrap();
    assert_eq!(w.entry(LAST, 511), w.body(SMALL) | NX | 7);
    // Review finding C-K2b-3. Nothing is mapped in the first 64 KiB,
    // table or no table there, small frame or large page; the page
    // after is the first that can be.
    w.refused(Error::BadArgument, |w| w.map(LARGE, 0, Access::Read));
    w.k.map_table(w.name(SPARE), w.name(SPACE), 0, 4).unwrap();
    for page in [0, 1, 15] {
        w.refused(Error::BadArgument, |w| {
            w.map(SMALL_COPY, page << 12, Access::Read)
        });
    }
    assert_eq!(w.object(SPARE).entries(w.k.mem()).unwrap(), 0);
    w.map(SMALL_COPY, 16 << 12, Access::Read).unwrap();
    assert_eq!(w.entry(SPARE, 16), w.body(SMALL) | NX | 5);
}
