//! The service over a file system in memory, the table over a disk in
//! memory that changes what it gave.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use crate::blocks::{Blocks, Disk, Flushed, Held, Is, BLOCK, MOST_STEPS, SECTOR};
use crate::calls::*;
use crate::names::{is_name, names};
use crate::service::{
    Answer, Client, Request, Service, Shares, MOST_OPEN, READS_A_CALL, READS_A_SECOND,
};
use crate::{damaged, words, Allowed, Facts, How, Kind, Run, Time, Volume, Wrong};
use columen_rt::badge::InstanceBadge;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

mod asking;
mod writing;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 3
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn words_have_the_bytes_that_were_put() {
    let mut random = Random(5);
    for _ in 0..20_000 {
        let mut all = [0u64; 9];
        for word in &mut all {
            *word = random.next();
        }
        let mut wanted: Vec<u8> = all.iter().flat_map(|word| word.to_le_bytes()).collect();
        let bytes: Vec<u8> = (0..random.below(40)).map(|n| n as u8 ^ 0xa5).collect();
        let at = random.below(90) as usize;
        let fits = at + bytes.len() <= 72;
        assert_eq!(words::put(&mut all, at, &bytes), fits);
        if fits {
            wanted[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        let mut now = vec![0u8; 72];
        assert!(words::take(&all, &mut now));
        assert_eq!(now, wanted);
        assert!(!words::take(&all, &mut [0u8; 73]));
        let mut few = vec![0u8; random.below(72) as usize];
        assert!(words::take(&all, &mut few));
        assert_eq!(few, wanted[..few.len()]);
    }
    assert!(!words::put(&mut [0; 2], usize::MAX, &[1, 2]));
}

#[test]
fn a_name_is_a_name() {
    for good in [
        &b"a"[..],
        b"...",
        b".a",
        b"..a",
        b"a b",
        b"\xff\xfe",
        &[b'x'; 255],
    ] {
        assert!(is_name(good), "{good:?}");
    }
    for bad in [
        &b""[..],
        b".",
        b"..",
        b"a/b",
        b"/",
        b"a\0",
        b"\0",
        &[b'x'; 256],
    ] {
        assert!(!is_name(bad), "{bad:?}");
    }
    let all = |path: &[u8]| names(path).map(|n| n.map(<[u8]>::to_vec).collect::<Vec<_>>());
    assert_eq!(all(b"a/bc/d").unwrap(), [&b"a"[..], b"bc", b"d"]);
    for bad in [
        &b""[..],
        b"/a",
        b"a/",
        b"a//b",
        b"a/../b",
        b"./a",
        b"a/..",
        b"a\0/b",
    ] {
        assert_eq!(all(bad), None, "{bad:?}");
    }
    let deep = |n: usize| vec!["d"; n].join("/").into_bytes();
    assert_eq!(all(&deep(32)).unwrap().len(), 32);
    assert_eq!(all(&deep(33)), None);
    let long = |n: usize| [vec![b'x'; 255].join_four(), vec![b'y'; n]].concat();
    assert_eq!(long(0).len(), 1023);
    assert_eq!(all(&[long(0), b"/".to_vec()].concat()), None);
    let path = [&vec![b'x'; 254].join_four()[..], b"/abc"].concat();
    assert_eq!((path.len(), all(&path).is_some()), (1023, true));
    let path = [&vec![b'x'; 254].join_four()[..], b"/abcd"].concat();
    assert_eq!((path.len(), all(&path).is_some()), (1024, true));
    let path = [&vec![b'x'; 254].join_four()[..], b"/abcde"].concat();
    assert_eq!((path.len(), all(&path).is_some()), (1025, false));
}

trait JoinFour {
    fn join_four(&self) -> Vec<u8>;
}

impl JoinFour for Vec<u8> {
    fn join_four(&self) -> Vec<u8> {
        [&self[..]; 4].join(&b'/')
    }
}

#[test]
fn rights_have_a_place() {
    for n in 0..256 {
        let rights = reads(n).unwrap();
        assert_eq!((place(rights), rights & MAY_READ), (n, MAY_READ));
        assert!(InstanceBadge::new(1, rights).unwrap().may(MAY_READ));
        assert_eq!(InstanceBadge::new(77, rights).unwrap().rights(), rights);
    }
    assert_eq!(reads(256), None);
}

// The table of blocks.

struct Rubble {
    bytes: Vec<u8>,
    memory: RefCell<Vec<u8>>,
    /// Which reads there were.
    log: Vec<(u64, u64)>,
    now: std::rc::Rc<Cell<u64>>,
    /// Reads that fail.
    fails: u32,
    /// Which start of the driver this is, and how often it was asked.
    epoch: u64,
    asked: u32,
    /// How often it doesn't say.
    silent: u32,
    /// One that failed is still being written: until it is asked, whatever
    /// is read is overwritten.
    late: bool,
}

impl Rubble {
    fn new(blocks: usize, room: usize) -> Rubble {
        let mut random = Random(99);
        Rubble {
            bytes: (0..blocks * BLOCK).map(|_| random.next() as u8).collect(),
            memory: RefCell::new(vec![0; room]),
            log: Vec::new(),
            now: std::rc::Rc::default(),
            fails: 0,
            epoch: 1,
            asked: 0,
            silent: 0,
            late: false,
        }
    }
}

impl Disk for &mut Rubble {
    fn asks(&mut self) -> Option<Is> {
        self.asked += 1;
        if self.silent > 0 {
            self.silent -= 1;
            return None;
        }
        self.late = false;
        Some(Is {
            sectors: (self.bytes.len() / SECTOR) as u64,
            epoch: self.epoch,
            writes: true,
        })
    }
    fn put(&mut self, at: usize, from: &[u8]) -> bool {
        let mut memory = self.memory.borrow_mut();
        let Some(to) = memory.get_mut(at..at + from.len()) else {
            return false;
        };
        to.copy_from_slice(from);
        true
    }
    fn write(&mut self, first: u64, count: u64) -> Option<u64> {
        let (at, length) = (first as usize * SECTOR, count as usize * SECTOR);
        self.bytes[at..at + length].copy_from_slice(&self.memory.borrow()[..length]);
        Some(self.epoch)
    }
    fn flush(&mut self) -> Flushed {
        Flushed::By(self.epoch)
    }
    fn room(&self) -> usize {
        self.memory.borrow().len()
    }
    fn read(&mut self, first: u64, count: u64) -> Option<u64> {
        self.log.push((first, count));
        if self.fails > 0 {
            self.fails -= 1;
            self.memory.borrow_mut().fill(0xee);
            self.late = true;
            return None;
        }
        let at = first as usize * SECTOR;
        let bytes = &self.bytes[at..at + count as usize * SECTOR];
        let mut memory = self.memory.borrow_mut();
        let room = memory.len().min(bytes.len());
        memory[..room].copy_from_slice(&bytes[..room]);
        if self.late {
            memory.fill(0xcc);
        }
        Some(self.epoch)
    }
    fn copy(&self, at: usize, into: &mut [u8]) -> bool {
        let mut memory = self.memory.borrow_mut();
        let Some(from) = memory.get(at..at + into.len()) else {
            into.fill(0xee);
            return false;
        };
        into.copy_from_slice(from);
        // Whoever looks a second time sees something else.
        memory.fill(0xdd);
        true
    }
    fn now(&self) -> u64 {
        self.now.get()
    }
}

const MUCH: Allowed = Allowed {
    reads: 1000,
    until: 1000,
};

#[test]
fn blocks_are_the_disks_and_the_last_ones_are_kept() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let bytes = disk.bytes.clone();
    let mut held = [Held::NONE; 5];
    let mut blocks = Blocks::new(&mut disk, &mut held);
    let mut random = Random(3);
    // The slow and plain table: the newest last.
    let mut kept: Vec<u64> = Vec::new();
    for _ in 0..3000 {
        blocks.begins(MUCH);
        let n = if random.below(3) == 0 {
            random.below(40)
        } else {
            random.below(6)
        };
        assert_eq!(
            blocks.block(n).unwrap()[..],
            bytes[n as usize * BLOCK..][..BLOCK]
        );
        let was = kept.iter().position(|k| *k == n);
        assert_eq!(
            blocks.reads(),
            u32::from(was.is_none()),
            "block {n} of {kept:?}"
        );
        if let Some(at) = was {
            kept.remove(at);
        } else if kept.len() == 5 {
            kept.remove(0);
        }
        kept.push(n);
    }
}

#[test]
fn bytes_of_a_disk_are_those_at_any_place() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let bytes = disk.bytes.clone();
    let end = bytes.len();
    let mut held = [Held::NONE; 5];
    let mut random = Random(3);
    let mut few = 0;
    for turn in 0..6000 {
        let mut blocks = Blocks::new(&mut disk, &mut held);
        blocks.begins(MUCH);
        let most = [600, BLOCK as u64 + 2, 9 * BLOCK as u64][turn % 3];
        let length = random.below(most) as usize;
        let at = match turn % 5 {
            0 => end - length,
            1 => random.below(40) as usize * BLOCK,
            _ => random.below((end - length) as u64) as usize,
        };
        let at = at.min(end - length);
        let mut into = vec![0u8; length];
        blocks.bytes(at as u64, &mut into).unwrap();
        assert!(into == bytes[at..at + length], "{length} at {at}");
        if length > BLOCK {
            let wanted = (at % SECTOR + length).div_ceil(4 * BLOCK);
            assert!(blocks.reads() as usize <= wanted + 1, "{length} at {at}");
            few += 1;
        }
    }
    assert!(few > 1000);
    let mut blocks = Blocks::new(&mut disk, &mut held);
    blocks.begins(MUCH);
    for (at, length) in [
        (end - 9, 10),
        (end - 5000, 5001),
        (end, 1),
        (usize::MAX - 3, 9),
    ] {
        let wrong = blocks.bytes(at as u64, &mut vec![0; length]);
        assert!(matches!(wrong, Err(Wrong::Damaged(_))), "{at}: {wrong:?}");
    }
    assert!(matches!(blocks.block(40), Err(Wrong::Damaged(_))));
    assert!(matches!(blocks.block(u64::MAX), Err(Wrong::Damaged(_))));
    assert!(blocks.block(39).is_ok());
}

#[test]
fn a_call_costs_no_more_than_it_may() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let now = disk.now.clone();
    let mut held = [Held::NONE; 5];
    let mut blocks = Blocks::new(&mut disk, &mut held);
    assert_eq!(
        blocks.block(1),
        Err(Wrong::TooMuch),
        "nothing before a call begins"
    );
    let three = Allowed {
        reads: 3,
        until: 10,
    };
    blocks.begins(three);
    for n in 0..3 {
        assert!(blocks.block(n).is_ok());
    }
    assert_eq!(blocks.block(3), Err(Wrong::TooMuch));
    assert_eq!(blocks.bytes(0, &mut vec![0; 9000]), Err(Wrong::TooMuch));
    // What is in the table is still to be had, but not for ever.
    let mut steps = 5;
    while blocks.block(0).is_ok() {
        steps += 1;
    }
    assert_eq!(steps, MOST_STEPS);
    blocks.begins(three);
    assert!(blocks.block(0).is_ok());
    now.set(9);
    assert!(blocks.block(0).is_ok());
    now.set(10);
    assert_eq!(blocks.block(0), Err(Wrong::TooMuch));
    assert_eq!(blocks.bytes(0, &mut vec![0; 9000]), Err(Wrong::TooMuch));
}

#[test]
fn what_failed_is_not_kept() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let bytes = disk.bytes.clone();
    disk.fails = 4;
    let mut held = [Held::NONE; 1];
    let mut blocks = Blocks::new(&mut disk, &mut held);
    blocks.begins(MUCH);
    assert_eq!(blocks.block(7), Err(Wrong::Failed));
    assert_eq!(blocks.bytes(7, &mut vec![0; 9000]), Err(Wrong::Failed));
    assert_eq!(blocks.block(7).unwrap()[..], bytes[7 * BLOCK..][..BLOCK]);
    assert_eq!(blocks.reads(), 5);
}

#[test]
fn a_read_that_failed_is_over_before_the_next_begins() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let bytes = disk.bytes.clone();
    disk.fails = 1;
    disk.silent = 1;
    let mut held = [Held::NONE; 2];
    let mut blocks = Blocks::new(&mut disk, &mut held);
    blocks.begins(MUCH);
    assert_eq!(blocks.block(7).unwrap()[..], bytes[7 * BLOCK..][..BLOCK]);
    let mut into = vec![0; 9000];
    blocks.disk.fails = 1;
    blocks.bytes(5, &mut into).unwrap();
    assert!(into == bytes[5..9005]);
    // First one that says nothing and one that does, then one each.
    assert_eq!((blocks.reads(), blocks.disk.asked), (4, 4));
    // It says nothing at all.
    blocks.disk.fails = 1;
    blocks.disk.silent = 2;
    assert_eq!(blocks.block(8), Err(Wrong::Failed));
    assert_eq!(blocks.block(8).unwrap()[..], bytes[8 * BLOCK..][..BLOCK]);
}

/// Whatever is in the table is from one start of the driver, though nobody
/// has to read.
#[test]
fn what_another_start_of_the_driver_has_read_is_forgotten() {
    let mut disk = Rubble::new(40, 4 * BLOCK);
    let now = disk.now.clone();
    let bytes = disk.bytes.clone();
    // The first driver reads something wrong.
    disk.bytes.fill(1);
    let mut held = [Held::NONE; 5];
    let mut blocks = Blocks::new(&mut disk, &mut held);
    let call = |until| Allowed { reads: 9, until };
    blocks.begins(call(10));
    for n in 0..3 {
        assert_eq!(blocks.block(n).unwrap()[..], [1; BLOCK]);
    }
    blocks.disk.bytes.clone_from(&bytes);
    blocks.disk.epoch = 2;
    // Nobody knows as long as it isn't asked, but not for longer than one
    // call may take.
    now.set(9);
    blocks.begins(call(19));
    assert_eq!(blocks.block(1).unwrap()[..], [1; BLOCK]);
    now.set(10);
    blocks.begins(call(20));
    for n in 0..3 {
        assert_eq!(
            blocks.block(n).unwrap()[..],
            bytes[n as usize * BLOCK..][..BLOCK]
        );
    }
    assert_eq!((blocks.reads(), blocks.disk.asked), (3, 2));
    // The same one says the same: that costs no reads.
    now.set(20);
    blocks.begins(call(30));
    assert!(blocks.block(0).is_ok());
    assert_eq!((blocks.reads(), blocks.disk.asked), (0, 3));
    // A read that another start did is none, and what was there goes too.
    blocks.disk.epoch = 3;
    assert!(blocks.block(9).is_ok());
    assert_eq!((blocks.reads(), blocks.disk.asked), (2, 4));
    assert!(blocks.block(0).is_ok());
    assert_eq!(blocks.reads(), 3);
    blocks.forgets();
    assert!(blocks.block(0).is_ok());
    assert_eq!(blocks.reads(), 4);
}

#[test]
fn a_row_that_was_to_have_another_block_is_nobodys() {
    let mut disk = Rubble::new(40, BLOCK);
    let mut held = [Held::NONE; 1];
    for (room, number, there) in [(BLOCK, 0, true), (100, 1, false), (BLOCK, 0, true)] {
        // One in which there is no room fails to copy.
        disk.memory = RefCell::new(vec![0; room.max(SECTOR)]);
        let wanted = disk.bytes[number * BLOCK..][..BLOCK].to_vec();
        let mut blocks = Blocks::new(&mut disk, &mut held);
        blocks.begins(MUCH);
        let has = blocks.block(number as u64).map(|is| is[..] == wanted);
        assert_eq!(has.ok(), there.then_some(true));
    }
}

// The service.

#[derive(Clone)]
struct Thing {
    kind: Kind,
    bytes: Vec<u8>,
    names: Vec<(Vec<u8>, usize)>,
    /// From this byte or name on it is damaged.
    good: usize,
}

struct Tree {
    things: Vec<Thing>,
    random: Random,
    allowed: Allowed,
    /// How many reads each look costs.
    cost: u32,
    reads: u32,
    /// How often something was damaged.
    doubts: u32,
    /// It says that there is more, and gives nothing.
    stuck: bool,
    /// What each pen has: whose, and all the bytes of that.
    pens: Vec<Option<(u64, Vec<u8>)>>,
    drafts: u64,
    /// What the next change is answered with.
    wrong: Option<Wrong>,
    /// What somebody had at the last step of tidying up: files and drafts.
    held: (Vec<usize>, Vec<u64>),
    /// What whoever found no room gets, the next one last, and what they
    /// came with.
    frees: Vec<Result<Option<u64>, Wrong>>,
    since: Vec<Option<u64>>,
}

/// Of something in the tree, or of nothing.
#[derive(Clone, Copy)]
struct Draft {
    number: u64,
    is: Option<usize>,
    began: Option<usize>,
}

const DAMAGE: Wrong = damaged("on purpose", 7);

impl Tree {
    fn new() -> Tree {
        let thing = |kind| Thing {
            kind,
            bytes: Vec::new(),
            names: Vec::new(),
            good: usize::MAX,
        };
        let mut tree = Tree {
            things: vec![thing(Kind::Directory)],
            random: Random(11),
            allowed: Allowed { reads: 0, until: 0 },
            cost: 1,
            reads: 0,
            doubts: 0,
            stuck: false,
            pens: vec![None; 2],
            drafts: 0,
            wrong: None,
            held: (vec![], vec![]),
            frees: vec![],
            since: vec![],
        };
        // /own is what the first place names, and /secret is beside it.
        let own = tree.add(0, "own", thing(Kind::Directory));
        let secret = tree.add(0, "secret", thing(Kind::Directory));
        let bytes = |n: usize, by: u8| (0..n).map(|at| (at as u8).wrapping_mul(by)).collect();
        let file = |n, by| Thing {
            bytes: bytes(n, by),
            ..thing(Kind::File)
        };
        tree.add(secret, "key", file(100, 3));
        tree.add(own, "empty", file(0, 0));
        tree.add(own, "small", file(700, 5));
        tree.add(own, "large", file(70_000, 7));
        tree.add(own, "noughts", file(9000, 0));
        let link = Thing {
            bytes: b"../secret/key".to_vec(),
            ..thing(Kind::Link)
        };
        tree.add(own, "link", link);
        tree.add(own, "door", thing(Kind::Other));
        let bad = Thing {
            good: 5000,
            ..file(9000, 9)
        };
        tree.add(own, "bad", bad);
        let mut at = own;
        for _ in 0..4 {
            at = tree.add(at, "deep", thing(Kind::Directory));
            tree.add(at, "file", file(10, 1));
        }
        let many = tree.add(own, "many", thing(Kind::Directory));
        for n in 0..500usize {
            let name = format!("{n}-{}", "n".repeat(n * 7 % 250));
            tree.add(many, &name, file(n, 1));
        }
        tree
    }

    fn add(&mut self, to: usize, name: &str, thing: Thing) -> usize {
        self.things.push(thing);
        let at = self.things.len() - 1;
        self.things[to].names.push((name.as_bytes().to_vec(), at));
        at
    }

    fn at(&self, path: &str) -> usize {
        path.split('/')
            .filter(|n| !n.is_empty())
            .fold(0, |at, name| {
                let names = &self.things[at].names;
                names.iter().find(|n| n.0 == name.as_bytes()).unwrap().1
            })
    }

    fn costs(&mut self) -> Result<(), Wrong> {
        self.reads += self.cost;
        if self.reads > self.allowed.reads {
            self.reads = self.allowed.reads;
            return Err(Wrong::TooMuch);
        }
        Ok(())
    }
}

impl Tree {
    fn fails(&mut self) -> Result<(), Wrong> {
        self.costs()?;
        self.wrong.take().map_or(Ok(()), Err)
    }

    /// What this pen has, which is of this draft or of none.
    fn pen(&mut self, pen: usize, draft: &Draft) -> &mut Vec<u8> {
        let bytes = draft.is.map(|is| self.things[is].bytes.clone());
        let has = self.pens[pen].get_or_insert((draft.number, bytes.unwrap_or_default()));
        assert_eq!(has.0, draft.number, "a pen with two drafts");
        &mut has.1
    }

    /// The place of a name in its directory.
    fn place(&self, (directory, name): (&usize, &[u8])) -> Option<usize> {
        assert!(is_name(name));
        assert_eq!(self.things[*directory].kind, Kind::Directory);
        let names = &self.things[*directory].names;
        names.iter().position(|has| has.0 == name)
    }

    fn puts_name(&mut self, name: (&usize, &[u8]), is: usize) {
        let place = self.place(name);
        let names = &mut self.things[*name.0].names;
        match place {
            Some(place) => names[place].1 = is,
            None => names.push((name.1.to_vec(), is)),
        }
    }

    fn new_thing(&mut self, kind: Kind, bytes: Vec<u8>) -> usize {
        self.things.push(Thing {
            kind,
            bytes,
            names: Vec::new(),
            good: usize::MAX,
        });
        self.things.len() - 1
    }
}

impl Volume for Tree {
    type Node = usize;
    type Draft = Draft;

    fn is_same(&self, one: &usize, other: &usize) -> bool {
        one == other
    }
    fn pens(&self) -> usize {
        self.pens.len()
    }
    fn drafts(&mut self, file: Option<&usize>) -> Result<Draft, Wrong> {
        self.fails()?;
        if file.is_some_and(|file| self.things[*file].kind != Kind::File) {
            return Err(Wrong::NotThat);
        }
        self.drafts += 1;
        Ok(Draft {
            number: self.drafts,
            is: file.copied(),
            began: file.copied(),
        })
    }
    fn writes(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        at: u64,
        bytes: &[u8],
    ) -> Result<usize, Wrong> {
        self.fails()?;
        assert!(!bytes.is_empty());
        if at > 1 << 20 {
            return Err(Wrong::NoRoom);
        }
        let now = 1 + self.random.below(bytes.len() as u64) as usize;
        let (at, end) = (at as usize, at as usize + now);
        let has = self.pen(pen, draft);
        has.resize(has.len().max(end), 0);
        has[at..end].copy_from_slice(&bytes[..now]);
        Ok(now)
    }
    fn cuts(&mut self, pen: usize, draft: &mut Draft, size: u64) -> Result<(), Wrong> {
        self.fails()?;
        if size > 1 << 20 {
            return Err(Wrong::NoRoom);
        }
        self.pen(pen, draft).resize(size as usize, 0);
        Ok(())
    }
    fn rests(&mut self, pen: usize, draft: &mut Draft) -> Result<usize, Wrong> {
        self.fails()?;
        let bytes = self.pen(pen, draft).clone();
        self.pens[pen] = None;
        let is = self.new_thing(Kind::File, bytes);
        draft.is = Some(is);
        Ok(is)
    }
    fn drops(&mut self, pen: usize) {
        self.pens[pen] = None;
    }
    fn keeps(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        name: (&usize, &[u8]),
        how: How,
        _runs: bool,
        _time: Time,
    ) -> Result<Facts, Wrong> {
        self.fails()?;
        let there = self.place(name).map(|at| self.things[*name.0].names[at].1);
        match (there, how) {
            (Some(_), How::New) => return Err(Wrong::There),
            (there, How::Same) if there.is_none() || there != draft.began => {
                return Err(Wrong::Changed)
            }
            (Some(there), _) if self.things[there].kind != Kind::File => {
                return Err(Wrong::NotThat)
            }
            _ => {}
        }
        let is = self.rests(pen, draft)?;
        self.puts_name(name, is);
        draft.began = Some(is);
        Ok(self.facts(&is))
    }
    fn makes_directory(&mut self, name: (&usize, &[u8]), _time: Time) -> Result<(), Wrong> {
        self.fails()?;
        if self.place(name).is_some() {
            return Err(Wrong::There);
        }
        let is = self.new_thing(Kind::Directory, Vec::new());
        self.puts_name(name, is);
        Ok(())
    }
    fn removes(&mut self, name: (&usize, &[u8]), _time: Time) -> Result<(), Wrong> {
        self.fails()?;
        let at = self.place(name).ok_or(Wrong::Nothing)?;
        let is = self.things[*name.0].names[at].1;
        if !self.things[is].names.is_empty() {
            return Err(Wrong::NotEmpty);
        }
        self.things[*name.0].names.remove(at);
        Ok(())
    }
    fn moves(
        &mut self,
        name: (&usize, &[u8]),
        new: (&usize, &[u8]),
        how: How,
        _time: Time,
    ) -> Result<(), Wrong> {
        self.fails()?;
        assert!(how != How::Same);
        let at = self.place(name).ok_or(Wrong::Nothing)?;
        let is = self.things[*name.0].names[at].1;
        if self.place(new).is_some_and(|_| how == How::New) {
            return Err(Wrong::There);
        }
        if self.things[is].kind == Kind::Directory || self.place(new).is_some() {
            // The file systems have their own tests of these.
            return Err(Wrong::NotThat);
        }
        self.things[*name.0].names.remove(at);
        self.puts_name(new, is);
        Ok(())
    }

    fn tends<'a>(
        &mut self,
        held: impl Iterator<Item = crate::Held<'a, usize, Draft>>,
    ) -> Result<bool, Wrong> {
        self.held = (vec![], vec![]);
        for one in held {
            match one {
                crate::Held::Node(node) => self.held.0.push(*node),
                crate::Held::Draft(draft) => self.held.1.push(draft.number),
            }
        }
        self.fails()?;
        Ok(self.held.0.len() > 1)
    }

    fn frees<'a>(
        &mut self,
        since: Option<u64>,
        held: impl Iterator<Item = crate::Held<'a, usize, Draft>>,
    ) -> Result<Option<u64>, Wrong> {
        self.since.push(since);
        let gives = self.frees.pop().unwrap();
        self.reads += 4 * self.cost;
        let _ = self.tends(held);
        gives
    }

    fn room(&self) -> u64 {
        77
    }

    fn begins(&mut self, allowed: Allowed) {
        self.allowed = allowed;
        self.reads = 0;
    }
    fn reads(&self) -> u32 {
        self.reads
    }
    fn doubts(&mut self) {
        self.doubts += 1;
    }
    fn root(&mut self) -> Result<usize, Wrong> {
        Ok(0)
    }
    fn facts(&self, node: &usize) -> Facts {
        let thing = &self.things[*node];
        Facts {
            kind: thing.kind,
            size: thing.bytes.len() as u64,
            changed: *node as u64 * 1000,
            runs: node % 2 == 1,
        }
    }
    fn child(&mut self, directory: &usize, name: &[u8]) -> Result<usize, Wrong> {
        assert!(is_name(name));
        self.costs()?;
        let thing = &self.things[*directory];
        assert_eq!(thing.kind, Kind::Directory);
        let found = thing.names.iter().find(|n| n.0 == name);
        found.map(|n| n.1).ok_or(Wrong::Nothing)
    }
    fn read(&mut self, file: &usize, from: u64) -> Result<Run<'_>, Wrong> {
        self.costs()?;
        let most = 1 + self.random.below(3000) as usize;
        let thing = &self.things[*file];
        let from = from as usize;
        assert!(from < thing.bytes.len());
        if from >= thing.good {
            return Err(DAMAGE);
        }
        let end = thing.bytes.len().min(from + most).min(thing.good);
        let run = &thing.bytes[from..end];
        if run.iter().all(|byte| *byte == 0) {
            // At the end more than there are: whoever asks is to cut it.
            let more = if end == thing.bytes.len() { 3 } else { 0 };
            return Ok(Run::Noughts(run.len() as u64 + more));
        }
        Ok(Run::Bytes(run))
    }
    fn list(
        &mut self,
        directory: &usize,
        from: &mut [u64; 2],
        mut each: impl FnMut(&[u8]) -> bool,
    ) -> Result<(), Wrong> {
        if self.stuck {
            return Ok(());
        }
        let thing = &self.things[*directory];
        while let Some((name, _)) = thing.names.get(from[0] as usize) {
            if from[0] as usize >= thing.good {
                return Err(DAMAGE);
            }
            if !each(name) {
                return Ok(());
            }
            from[0] += 1;
        }
        *from = END;
        Ok(())
    }
}

/// The memory of each entry, with what was put there.
struct Memory(BTreeMap<usize, Vec<u8>>);

impl Shares for Memory {
    fn room(&self, entry: usize) -> u64 {
        self.0.get(&entry).map_or(0, |bytes| bytes.len() as u64)
    }
    fn put(&mut self, entry: usize, at: u64, what: Run<'_>) {
        let to = &mut self.0.get_mut(&entry).unwrap()[at as usize..];
        match what {
            Run::Bytes(bytes) => to[..bytes.len()].copy_from_slice(bytes),
            Run::Noughts(count) => to[..count as usize].fill(0),
        }
    }
    fn take(&self, entry: usize, at: u64, into: &mut [u8]) {
        into.copy_from_slice(&self.0[&entry][at as usize..][..into.len()]);
    }
}

const SECOND: u64 = 1000;
const EPOCH: u64 = 41;
const PLACES: &[&[u8]] = &[
    b"own",
    b"",
    b"own/deep",
    b"gone",
    b"own/small",
    b"own/link/a",
];

struct Store {
    tree: Tree,
    memory: Memory,
    service: Service<'static, usize, Draft>,
    now: u64,
}

impl Store {
    fn new() -> Store {
        let clients = Vec::leak(vec![Client::NONE; 4]);
        Store {
            tree: Tree::new(),
            memory: Memory([(3, vec![0xcc; 65536])].into()),
            service: Service::new(EPOCH, PLACES, clients, SECOND),
            now: 5,
        }
    }

    fn call(&mut self, badge: u64, label: u16, words: &[u64]) -> (Answer, Vec<u64>) {
        let mut room = [0xabab_abab; ROOM];
        room[..words.len()].copy_from_slice(words);
        let request = Request {
            badge,
            label,
            count: words.len(),
        };
        let (tree, memory) = (&mut self.tree, &mut self.memory);
        let answer = self
            .service
            .handle(tree, memory, request, self.now, &mut room);
        let words = room[..answer.count].to_vec();
        if answer.label != REFUSED {
            assert_eq!(words[0], EPOCH);
        }
        assert!(answer.damage.is_some() || answer.label != DAMAGED);
        (answer, words)
    }

    fn find(&mut self, badge: u64, directory: u64, path: &str) -> Result<Vec<u64>, u16> {
        let mut words = vec![EPOCH, directory, path.len() as u64];
        words.extend(vec![0; path.len().div_ceil(8)]);
        assert!(words::put(&mut words[3..], 0, path.as_bytes()));
        let (answer, words) = self.call(badge, FIND, &words);
        if answer.label == DONE {
            assert_eq!(words.len(), 6);
            Ok(words[1..].to_vec())
        } else {
            Err(answer.label)
        }
    }

    fn open(&mut self, badge: u64, path: &str) -> u64 {
        self.find(badge, OWN, path).unwrap()[0]
    }

    fn read(&mut self, badge: u64, file: u64, from: u64, count: u64) -> Result<Vec<u8>, u16> {
        let (answer, words) = self.call(badge, READ, &[EPOCH, file, from, count]);
        if answer.label != DONE {
            return Err(answer.label);
        }
        let mut bytes = vec![0; words[1] as usize];
        assert_eq!(words.len(), 2 + bytes.len().div_ceil(8));
        assert!(words::take(&words[2..], &mut bytes));
        Ok(bytes)
    }

    fn list(&mut self, badge: u64, directory: u64) -> Result<Vec<Vec<u8>>, u16> {
        let mut from = BEGINNING;
        let mut all = Vec::new();
        while from != END {
            let asked = [EPOCH, directory, from[0], from[1]];
            let (answer, words) = self.call(badge, LIST, &asked);
            if answer.label != DONE {
                return Err(answer.label);
            }
            from = [words[1], words[2]];
            let mut bytes = vec![0; (words.len() - 4) * 8];
            assert!(words::take(&words[4..], &mut bytes));
            let mut at = 0;
            assert!(words[3] > 0 || from == END);
            for _ in 0..words[3] {
                let length = bytes[at] as usize;
                all.push(bytes[at + 1..][..length].to_vec());
                at += 1 + length;
            }
            assert_eq!(at.div_ceil(8), bytes.len() / 8);
        }
        Ok(all)
    }
}

/// The badge of this start of an entry, whose directory is that place.
fn who(entry: u64, start: u64, place: usize) -> u64 {
    let badge = InstanceBadge::new(start << 5 | entry, reads(place).unwrap());
    badge.unwrap().raw()
}

#[test]
fn files_are_found_and_read_whole() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    for name in [
        "empty",
        "small",
        "large",
        "noughts",
        "link",
        "deep/deep/deep/file",
    ] {
        let at = store.tree.at(&format!("own/{name}"));
        let thing = store.tree.things[at].clone();
        let is = store.find(me, OWN, name).unwrap();
        let kind = if name == "link" { LINK } else { FILE };
        let size = thing.bytes.len() as u64;
        assert_eq!(is[1..], [kind, size, at as u64 * 1000, at as u64 % 2]);
        let file = is[0];
        assert_eq!(store.call(me, IS, &[EPOCH, file]).1[1..], is[1..]);
        for asked in [1, 7, 700, MOST_BYTES as u64, u64::MAX] {
            store.now += SECOND;
            let mut all = Vec::new();
            loop {
                store.now += SECOND / 2;
                let now = store.read(me, file, all.len() as u64, asked).unwrap();
                if now.is_empty() {
                    break;
                }
                assert!(now.len() as u64 <= asked);
                all.extend(now);
                if asked < 700 && all.len() > 2000 {
                    break;
                }
            }
            assert!(thing.bytes.starts_with(&all), "{name} by {asked}");
            assert!(asked < 700 || all.len() == thing.bytes.len());
        }
        assert_eq!(store.read(me, file, u64::MAX, 9).unwrap(), []);
        assert_eq!(store.read(me, file, 0, 0), Err(REFUSED));
        assert_eq!(store.call(me, CLOSE, &[EPOCH, file]).0.label, DONE);
        assert_eq!(store.call(me, CLOSE, &[EPOCH, file]).0.label, REFUSED);
        assert_eq!(store.read(me, file, 0, 1), Err(REFUSED));
    }
}

#[test]
fn files_are_read_into_memory_that_is_shared() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    let mut random = Random(8);
    for name in ["large", "noughts"] {
        let file = store.open(me, name);
        let bytes = store.tree.things[store.tree.at(&format!("own/{name}"))]
            .bytes
            .clone();
        for _ in 0..300 {
            store.now += SECOND;
            let (from, count) = (random.below(72_000), 1 + random.below(65_536));
            let at = random.below(65_537 - count);
            store.memory.0.get_mut(&3).unwrap().fill(0xcc);
            let asked = [EPOCH, file, from, count, at];
            let (answer, words) = store.call(me, READ_TO, &asked);
            assert_eq!(answer.label, DONE);
            let from = bytes.len().min(from as usize);
            let end = bytes.len().min(from + count as usize);
            assert_eq!(words[1] as usize, end - from);
            let memory = &store.memory.0[&3];
            let (before, rest) = memory.split_at(at as usize);
            let (there, behind) = rest.split_at(end - from);
            assert!(there == &bytes[from..end]);
            assert!(before.iter().chain(behind).all(|byte| *byte == 0xcc));
        }
        for (count, at) in [(65_537, 0), (1, 65_536), (2, 65_535), (u64::MAX, 2), (0, 0)] {
            let asked = [EPOCH, file, 0, count, at];
            assert_eq!(store.call(me, READ_TO, &asked).0.label, REFUSED);
        }
    }
    // One that shares nothing.
    let other = who(4, 1, 0);
    let file = store.open(other, "small");
    let asked = [EPOCH, file, 0, 1, 0];
    assert_eq!(store.call(other, READ_TO, &asked).0.label, REFUSED);
}

#[test]
fn a_directory_is_listed_whole() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    for (path, kind) in [
        ("many", true),
        ("deep", true),
        ("small", false),
        ("link", false),
    ] {
        let directory = store.open(me, path);
        let at = store.tree.at(&format!("own/{path}"));
        let wanted: Vec<_> = store.tree.things[at]
            .names
            .iter()
            .map(|n| n.0.clone())
            .collect();
        let wanted = if kind { Ok(wanted) } else { Err(NOT_THAT) };
        assert_eq!(store.list(me, directory), wanted);
    }
    assert_eq!(store.list(me, OWN).unwrap().len(), 9);
    assert_eq!(
        store.list(who(4, 1, 1), OWN).unwrap(),
        [&b"own"[..], b"secret"]
    );
    let many = store.open(me, "many");
    store.tree.stuck = true;
    assert_eq!(store.list(me, many), Err(DAMAGED));
}

#[test]
fn names_from_the_disk_are_held_to_the_rule() {
    for bad in [
        &b""[..],
        b".",
        b"..",
        b"a/b",
        b"../secret",
        b"a\0b",
        &[b'x'; 256],
    ] {
        let mut store = Store::new();
        let me = who(3, 1, 0);
        let many = store.tree.at("own/many");
        store.tree.things[many].names[300].0 = bad.to_vec();
        let directory = store.open(me, "many");
        assert_eq!(store.list(me, directory), Err(DAMAGED), "{bad:?}");
        // Those before it are told all the same.
        let mut from = BEGINNING;
        loop {
            let asked = [EPOCH, directory, from[0], from[1]];
            let (answer, words) = store.call(me, LIST, &asked);
            if answer.label == DAMAGED {
                break;
            }
            from = [words[1], words[2]];
        }
        assert_eq!(from, [300, 0]);
    }
}

#[test]
fn nothing_beside_its_own_directory_is_a_clients() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    for (path, wanted) in [
        ("../secret/key", REFUSED),
        ("..", REFUSED),
        (".", REFUSED),
        ("", REFUSED),
        ("/secret/key", REFUSED),
        ("deep/../../secret", REFUSED),
        ("secret", NOTHING),
        ("own", NOTHING),
        ("small/x", NOT_THAT),
        ("link/x", NOT_THAT),
        ("door/x", NOT_THAT),
        ("deep/nothing", NOTHING),
    ] {
        assert_eq!(store.find(me, OWN, path), Err(wanted), "{path}");
    }
    assert_eq!(store.find(me, OWN, "door").unwrap()[1], OTHER);
    let deep = who(4, 1, 2);
    assert_eq!(store.find(deep, OWN, "file").unwrap()[2], 10);
    assert_eq!(store.find(deep, OWN, "small"), Err(NOTHING));
    let all = who(5, 1, 1);
    assert_eq!(store.find(all, OWN, "secret/key").unwrap()[2], 100);
    // Places that are not there, are no directory, have a link on the way.
    for (place, wanted) in [(3, NOTHING), (4, NOT_THAT), (5, NOT_THAT), (6, REFUSED)] {
        let badge = who(6, 1, place);
        assert_eq!(store.find(badge, OWN, "file"), Err(wanted));
        assert_eq!(store.list(badge, OWN), Err(wanted));
        assert_eq!(store.call(badge, IS, &[0, OWN]).0.label, wanted);
    }
    // Without the right to read there is nothing.
    let badge = InstanceBadge::new(1 << 5 | 3, reads(0).unwrap() & !MAY_READ);
    let badge = badge.unwrap().raw();
    assert_eq!(store.find(badge, OWN, "small"), Err(REFUSED));
    assert_eq!(store.call(badge, IS, &[0, OWN]).0.label, REFUSED);
}

#[test]
fn a_number_is_one_clients_and_one_files() {
    let mut store = Store::new();
    let (me, other) = (who(3, 1, 0), who(4, 1, 0));
    let small = store.open(me, "small");
    let large = store.open(me, "large");
    assert_eq!(store.read(other, small, 0, 1), Err(REFUSED));
    // Closed, its place is another file's, and not the number.
    assert_eq!(store.call(me, CLOSE, &[EPOCH, small]).0.label, DONE);
    let empty = store.open(me, "empty");
    assert_eq!((empty & 0xff, empty != small), (small & 0xff, true));
    assert_eq!(store.read(me, small, 0, 1), Err(REFUSED));
    for odd in [0xff, 0x100, 0x1ff, large + 1, large + 0x100, u64::MAX] {
        assert_eq!(store.read(me, odd, 0, 1), Err(REFUSED), "{odd:#x}");
        assert_eq!(store.call(me, CLOSE, &[EPOCH, odd]).0.label, REFUSED);
    }
    // Of another epoch, but the own directory needs none.
    for label in [IS, CLOSE] {
        assert_eq!(store.call(me, label, &[EPOCH - 1, large]).0.label, STALE);
    }
    assert_eq!(
        store.call(me, READ, &[EPOCH + 1, large, 0, 1]).0.label,
        STALE
    );
    assert_eq!(store.call(me, IS, &[0, OWN]).0.label, DONE);
    assert_eq!(store.call(me, LIST, &[0, OWN, 0, 0]).0.label, DONE);
    assert_eq!(store.call(me, READ, &[0, OWN, 0, 1]).0.label, NOT_THAT);
    assert_eq!(store.call(me, CLOSE, &[EPOCH, OWN]).0.label, REFUSED);
    // The next instance has none of them, and the one before nothing more.
    let next = who(3, 2, 0);
    assert_eq!(store.read(next, large, 0, 1), Err(REFUSED));
    assert_eq!(store.find(me, OWN, "small"), Err(REFUSED));
    assert_eq!(store.read(me, large, 0, 1), Err(REFUSED));
    let again = store.open(next, "small");
    assert!(![small, large, empty].contains(&again));
    // The last number there is, is the newest.
    let last = who(3, (1 << 39) - 1, 0);
    assert_eq!(store.read(last, again, 0, 1), Err(REFUSED));
    assert!(store.find(last, OWN, "small").is_ok());
    assert_eq!(store.find(next, OWN, "small"), Err(REFUSED));
}

#[test]
fn an_instance_has_so_many_open_and_a_store_so_many_clients() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    let open: Vec<_> = (0..MOST_OPEN).map(|_| store.open(me, "small")).collect();
    assert_eq!(store.find(me, OWN, "small"), Err(FULL));
    assert_eq!(store.call(me, CLOSE, &[EPOCH, open[17]]).0.label, DONE);
    let again = store.open(me, "empty");
    assert_eq!(store.find(me, OWN, "small"), Err(FULL));
    for file in open.iter().filter(|file| **file != open[17]) {
        assert_eq!(store.read(me, *file, 0, 1).unwrap().len(), 1);
    }
    assert_eq!(store.read(me, again, 0, 1).unwrap(), []);
    for entry in 4..7 {
        assert!(store.find(who(entry, 1, 0), OWN, "small").is_ok());
    }
    assert_eq!(store.find(who(7, 1, 0), OWN, "small"), Err(FULL));
    assert!(store.find(who(6, 9, 0), OWN, "small").is_ok());
}

#[test]
fn what_is_damaged_is_said_and_what_is_before_it_given() {
    let mut store = Store::new();
    let me = who(3, 1, 0);
    let file = store.open(me, "bad");
    let mut all = 0;
    let end = loop {
        match store.read(me, file, all, 1000) {
            Ok(bytes) => all += bytes.len() as u64,
            Err(label) => break label,
        }
    };
    assert_eq!((all, end), (5000, DAMAGED));
    let (answer, _) = store.call(me, READ, &[EPOCH, file, 5000, 1]);
    assert_eq!(answer.damage.map(|d| d.at), Some(7));
    // The end of the reading above was one too.
    assert_eq!(store.tree.doubts, 2);
    let many = store.tree.at("own/many");
    store.tree.things[many].good = 3;
    let many = store.open(me, "many");
    assert_eq!(store.call(me, LIST, &[EPOCH, many, 0, 0]).1[3], 3);
    assert_eq!(store.call(me, LIST, &[EPOCH, many, 3, 0]).0.label, DAMAGED);
    assert_eq!(store.call(me, LIST, &[EPOCH, many, 9, 4]).0.label, DAMAGED);
    assert_eq!(store.call(me, LIST, &[EPOCH, many, 900, 4]).0.label, DONE);
}

#[test]
fn one_that_costs_much_waits_for_the_next_second_alone() {
    let mut store = Store::new();
    store.tree.cost = 600;
    let (me, other) = (who(3, 1, 0), who(4, 1, 0));
    // Two looks are more than a call may cost, whoever makes it.
    assert_eq!(
        store.tree.at("own/deep/file"),
        store.tree.at("own/deep/file")
    );
    assert_eq!(store.find(me, OWN, "small"), Err(TOO_MUCH));
    assert_eq!(store.tree.allowed.reads, READS_A_CALL);
    assert_eq!(store.tree.allowed.until, store.now + SECOND / 2);
    for _ in 0..3 {
        assert_eq!(store.find(me, OWN, "small"), Err(TOO_MUCH));
    }
    assert_eq!(READS_A_SECOND, 4 * READS_A_CALL);
    store.tree.cost = 1;
    assert_eq!(store.find(me, OWN, "small"), Err(TOO_MUCH));
    assert_eq!(store.tree.allowed.reads, 0);
    assert!(store.find(other, OWN, "small").is_ok());
    store.now += SECOND - 1;
    assert_eq!(store.find(me, OWN, "small"), Err(TOO_MUCH));
    // A new instance has the account of the one before.
    assert_eq!(store.find(who(3, 2, 0), OWN, "small"), Err(TOO_MUCH));
    store.now += 1;
    assert!(store.find(who(3, 2, 0), OWN, "small").is_ok());
}

/// Any words at all, against rules that are written out once more.
#[test]
fn whatever_is_asked_is_answered() {
    let mut store = Store::new();
    let mut random = Random(4);
    let mut said = BTreeMap::<u16, u32>::new();
    let mut all = vec![vec![OWN]; 4];
    for _ in 0..200_000 {
        store.now += random.below(30);
        let entry = 3 + random.below(4);
        let place = [0, 0, 0, 0, 1, 2, 3, 4, 5, 6][random.below(10) as usize];
        let badge = if random.below(4) == 0 {
            who(entry, 1, place)
        } else {
            writing::writer(entry, 1, place)
        };
        let numbers = &mut all[entry as usize - 3];
        let label = random.below(17) as u16;
        let right = [3, 4, 2, 4, 5, 4, 2, 2, 5, 5, 3, 8, 5, 5, 9, 0, 1][label as usize];
        let count = if random.below(9) == 0 {
            random.below(11)
        } else {
            right
        };
        let mut words: Vec<u64> = (0..count)
            .map(|n| match (n, random.below(8)) {
                (0, 0) => random.next(),
                (0, _) => EPOCH,
                (1, 0..=6) => numbers[random.below(numbers.len() as u64) as usize],
                (_, 0..=4) => random.below(12),
                (_, 5) => random.below(70_000),
                _ => random.next(),
            })
            .collect();
        if label == FIND && random.below(4) != 0 && words.len() > 3 {
            words.truncate(4);
            let name = ["small", "deep", "many", "bad"][random.below(4) as usize];
            words[1] = OWN;
            words[2] = name.len() as u64;
            words[3] = 0;
            assert!(words::put(&mut words[3..], 0, name.as_bytes()));
        }
        let (answer, back) = store.call(badge, label, &words);
        *said.entry(answer.label).or_default() += 1;
        if answer.label == DONE && matches!(label, FIND | DRAFT) {
            numbers.push(back[1]);
            if numbers.len() > 60 {
                numbers.remove(1 + random.below(59) as usize);
            }
        }
        assert!(answer.count <= ROOM);
        assert!(answer.label == DONE || answer.count <= 1);
        // No word of the request comes back that is not said to be one.
        assert!(!back.contains(&0xabab_abab));
    }
    for label in [DONE, REFUSED, NOTHING, NOT_THAT, FULL, STALE] {
        assert!(
            said.get(&label).is_some_and(|n| *n > 20),
            "{label}: {said:?}"
        );
    }
    assert!((DONE..=NOT_EMPTY).contains(said.keys().last().unwrap()));
}
