//! Changes of volumes, against a plain model: what a disk has that lost its
//! power at any moment, what the C core's reader finds and what Atrium's
//! checker says (docs/spec/columen-store-writing.md §8).

use super::*;
use crate::commit::Desk;
use crate::pens::{Draft, Pen};
use columen_files::{Damage, Held, How};
use std::collections::HashMap;
use tessera_decode::codec::off;

mod collecting;

type Sector = [u8; 512];

/// Some sectors over others.
struct Layer {
    has: HashMap<u64, Sector>,
    below: Option<Rc<Layer>>,
    deep: u32,
}

/// All of a disk, as it was once.
#[derive(Clone)]
struct Picture {
    base: Rc<Vec<u8>>,
    over: Option<Rc<Layer>>,
}

impl Picture {
    fn sector(&self, number: u64) -> &[u8] {
        let mut over = self.over.as_ref();
        while let Some(layer) = over {
            if let Some(has) = layer.has.get(&number) {
                return has;
            }
            over = layer.below.as_ref();
        }
        &self.base[number as usize * 512..][..512]
    }

    fn with(&self, has: HashMap<u64, Sector>) -> Picture {
        let mut layer = Layer {
            has,
            below: self.over.clone(),
            deep: self.over.as_ref().map_or(0, |over| over.deep + 1),
        };
        if layer.deep == 24 {
            let mut below = layer.below.take();
            while let Some(next) = below {
                for (number, bytes) in &next.has {
                    layer.has.entry(*number).or_insert(*bytes);
                }
                below = next.below.clone();
            }
            layer.deep = 0;
        }
        let base = self.base.clone();
        let over = Some(Rc::new(layer));
        Picture { base, over }
    }

    fn block(&self, number: u64) -> [u8; BLOCK] {
        let mut all = [0; BLOCK];
        for (to, sector) in all.chunks_mut(512).zip(number * 8..) {
            to.copy_from_slice(self.sector(sector));
        }
        all
    }

    fn bytes(&self) -> Vec<u8> {
        let count = self.base.len() as u64 / 512;
        (0..count).flat_map(|n| self.sector(n).to_vec()).collect()
    }
}

/// What was done with a disk.
#[derive(Clone)]
enum Did {
    Write(u64, Vec<u8>),
    Flush,
}

/// Lay these writes over a picture.
fn laid<'a>(picture: &Picture, writes: impl Iterator<Item = (u64, &'a [u8])>) -> Picture {
    let mut has = HashMap::new();
    for (first, bytes) in writes {
        for (sector, number) in bytes.as_chunks::<512>().0.iter().zip(first..) {
            has.insert(number, *sector);
        }
    }
    picture.with(has)
}

/// How a disk fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    /// The next transfer is refused, and not done.
    Refused,
    /// It is done, but there is no answer in time.
    Unheard,
    /// The driver was started again: what no flush has kept is gone, and
    /// this isn't done.
    Reset,
    /// The same, but all is there.
    Restart,
    /// It is refused, and what no flush has kept is gone if this was a
    /// flush, but the driver goes on.
    Lost,
    /// The same, and there is no answer in time.
    LostUnheard,
}

/// A disk that has what was written in no order until it is flushed.
struct Platter {
    /// What is there for certain.
    certain: Picture,
    /// And with what was written since.
    now: Picture,
    did: Vec<Did>,
    memory: Vec<u8>,
    epoch: u64,
    count: u64,
    /// The blocks that a state needs which a superblock may name.
    needed: Blocks,
    /// It is a volume where that can be found out.
    is_good: bool,
    /// The packs that were found good.
    good: BTreeSet<Vec<u8>>,
    /// After so many more transfers.
    fault: Option<(u64, Fault)>,
    /// The same, counted from the next superblock that is written.
    later: Option<(u64, Fault)>,
    /// The same, counted from the first of them.
    second: Option<(u64, Fault)>,
    faults: u32,
    /// The start of the driver that has refused a flush last, since the
    /// store was opened.
    refused: u64,
}

#[derive(Clone)]
struct Paper(Rc<RefCell<Platter>>);

impl Paper {
    fn new(certain: Picture) -> Paper {
        Paper(Rc::new(RefCell::new(Platter::of(certain, true))))
    }

    /// What was done since the last time, and what there was then for
    /// certain.
    fn takes(&self) -> Vec<Did> {
        std::mem::take(&mut self.0.borrow_mut().did)
    }

    /// The driver is started again, and nothing is lost. Whether it had
    /// refused a flush.
    fn starts_again(&self) -> bool {
        let all = &mut *self.0.borrow_mut();
        all.epoch += 1;
        std::mem::take(&mut all.refused) != 0
    }
}

impl Platter {
    /// This one. Whether what it needs is to be found out: that can't be if
    /// it is no good volume.
    fn of(certain: Picture, good: bool) -> Platter {
        let needed = if good {
            needs(&certain)
        } else {
            Blocks::of(&certain)
        };
        Platter {
            now: certain.clone(),
            certain,
            did: Vec::new(),
            memory: vec![0; 1 << 16],
            epoch: 1,
            count: 0,
            needed,
            is_good: good,
            good: BTreeSet::new(),
            fault: None,
            later: None,
            second: None,
            faults: 0,
            refused: 0,
        }
    }

    /// Whether something goes wrong now.
    fn fails(&mut self) -> Option<Fault> {
        self.count += 1;
        let (left, fault) = self.fault?;
        if left > 0 {
            self.fault = Some((left - 1, fault));
            return None;
        }
        self.fault = self.second.take();
        self.faults += 1;
        match fault {
            Fault::Reset => {
                self.now = self.certain.clone();
                self.epoch += 1;
            }
            Fault::Restart => self.epoch += 1,
            _ => {}
        }
        Some(fault)
    }
}

impl Disk for Paper {
    fn asks(&mut self) -> Option<DiskIs> {
        let all = self.0.borrow();
        Some(DiskIs {
            sectors: all.now.base.len() as u64 / 512,
            epoch: all.epoch,
            writes: true,
        })
    }
    fn room(&self) -> usize {
        self.0.borrow().memory.len()
    }
    fn read(&mut self, first: u64, count: u64) -> Option<u64> {
        let all = &mut *self.0.borrow_mut();
        if all.fails().is_some() {
            return None;
        }
        for (to, sector) in all.memory.chunks_mut(512).zip(first..first + count) {
            to.copy_from_slice(all.now.sector(sector));
        }
        Some(all.epoch)
    }
    fn copy(&self, at: usize, into: &mut [u8]) -> bool {
        into.copy_from_slice(&self.0.borrow().memory[at..at + into.len()]);
        true
    }
    fn put(&mut self, at: usize, from: &[u8]) -> bool {
        self.0.borrow_mut().memory[at..at + from.len()].copy_from_slice(from);
        true
    }
    fn write(&mut self, first: u64, count: u64) -> Option<u64> {
        let all = &mut *self.0.borrow_mut();
        if first < 16 {
            all.fault = all.later.take().or(all.fault);
        }
        let fault = all.fails();
        if matches!(fault, Some(fault) if fault != Fault::Unheard) {
            return None;
        }
        assert_eq!((first % 8, count % 8), (0, 0));
        for block in first / 8..(first + count) / 8 {
            assert!(!all.needed.0[block as usize], "block {block} is needed");
        }
        let bytes = all.memory[..count as usize * 512].to_vec();
        all.now = laid(&all.now, [(first, &bytes[..])].into_iter());
        if first < 16 && all.is_good {
            assert_eq!(count, 8, "both superblocks at once");
            packs_are_good(&all.now, first / 8, &mut all.good);
            // The one before this may be there still, or this.
            let more = needs(&all.now);
            for (has, more) in all.needed.0.iter_mut().zip(more.0) {
                *has |= more;
            }
        }
        all.did.push(Did::Write(first, bytes));
        fault.is_none().then_some(all.epoch)
    }
    fn flush(&mut self) -> Flushed {
        let all = &mut *self.0.borrow_mut();
        if all.refused == all.epoch {
            return Flushed::Refused;
        }
        let fault = all.fails();
        match fault {
            Some(Fault::Reset | Fault::Restart) => return Flushed::Unheard,
            Some(Fault::Refused | Fault::Lost | Fault::LostUnheard) => {
                all.refused = all.epoch;
                if fault == Some(Fault::Refused) {
                    return Flushed::Refused;
                }
                all.now = all.certain.clone();
                return match fault {
                    Some(Fault::Lost) => Flushed::Refused,
                    _ => Flushed::Unheard,
                };
            }
            Some(Fault::Unheard) | None => {}
        }
        all.certain = all.now.clone();
        if all.is_good {
            all.needed = needs(&all.now);
        }
        all.did.push(Did::Flush);
        match fault {
            None => Flushed::By(all.epoch),
            Some(_) => Flushed::Unheard,
        }
    }
    /// The time goes on with each transfer.
    fn now(&self) -> u64 {
        self.0.borrow().count
    }
}

/// Some blocks of a disk.
struct Blocks(Vec<bool>);

impl Blocks {
    fn of(picture: &Picture) -> Blocks {
        Blocks(vec![false; picture.base.len() / BLOCK])
    }

    fn adds(&mut self, start: u64, length: u64) {
        self.0[start as usize..(start + length) as usize].fill(true);
    }
}

/// The entries of a node, whatever it is of: a leaf's values are what is
/// behind its keys.
#[allow(clippy::type_complexity)]
fn node_of(block: &[u8]) -> (bool, Vec<(Vec<u8>, Vec<u8>)>) {
    let half = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(&block[..4], b"TBTR");
    let leaf = block[off::BH_NODE_KIND] == 0;
    let (key, value) = (half(off::BH_KEY_SIZE), half(off::BH_VALUE_SIZE));
    let count = half(off::BH_ENTRY_COUNT);
    let entries = block[64..].chunks(key + value).take(count);
    let part = |entry: &[u8]| (entry[..key].to_vec(), entry[key..].to_vec());
    (leaf, entries.map(part).collect())
}

fn long(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// All values of a tree. Its blocks go to `blocks`.
fn values(picture: &Picture, root: u64, blocks: &mut Blocks) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (mut all, mut left) = (Vec::new(), vec![root]);
    while let Some(at) = left.pop().filter(|at| *at != 0) {
        blocks.adds(at, 1);
        let (leaf, entries) = node_of(&picture.block(at));
        if leaf {
            all.extend(entries);
        } else {
            left.extend(entries.iter().rev().map(|(_, child)| long(child, 0)));
        }
    }
    all
}

/// Which blocks the states have that the superblocks name: found without
/// anything of what is tested.
fn needs(picture: &Picture) -> Blocks {
    let mut all = Blocks::of(picture);
    for at in 0..2 {
        let block = picture.block(at);
        let sum = u32::from_le_bytes(block[4060..4064].try_into().unwrap());
        if sum != crc32(&block[..4060]) {
            continue;
        }
        // Inodes, free, snapshots, quotas, the index: their nodes.
        for root in [80, 112, 240, 2336] {
            values(picture, long(&block, root), &mut all);
        }
        for (_, value) in values(picture, long(&block, 208), &mut all) {
            for root in [16, 24, 32] {
                values(picture, long(&value, root), &mut all);
            }
        }
        for (_, pack) in values(picture, long(&block, 96), &mut all) {
            for (start, length) in runs(picture, &pack, &mut all) {
                all.adds(start, length);
            }
        }
    }
    all
}

/// Where a pack's bytes are. The blocks that say so go to `blocks`.
fn runs(picture: &Picture, pack: &[u8], blocks: &mut Blocks) -> Vec<(u64, u64)> {
    let (start, length) = (long(pack, 16), long(pack, 24));
    if pack[60] & 4 == 0 {
        return vec![(start, length)];
    }
    let (mut list, mut all) = (start, Vec::new());
    while list != 0 {
        blocks.adds(list, 1);
        let has = picture.block(list);
        let count = u32::from_le_bytes(has[off::PEL_EXTENT_COUNT..][..4].try_into().unwrap());
        let pieces = has[off::PEL_EXTENTS..].chunks(16).take(count as usize);
        all.extend(pieces.map(|piece| (long(piece, 0), long(piece, 8))));
        list = long(&has, 24);
    }
    all
}

/// Each pack that the state of this superblock has can be opened by those
/// who look at all of it.
fn packs_are_good(picture: &Picture, superblock: u64, good: &mut BTreeSet<Vec<u8>>) {
    let root = long(&picture.block(superblock), 96);
    for (_, pack) in values(picture, root, &mut Blocks::of(picture)) {
        if !good.insert(pack.clone()) {
            continue;
        }
        let (start, length) = (long(&pack, 16), long(&pack, 24));
        if pack[60] & 4 == 0 {
            let blocks = start..start + length;
            let bytes: Vec<u8> = blocks.flat_map(|n| picture.block(n)).collect();
            let opened = tessera_decode::pack::open(&bytes);
            assert!(opened.is_ok(), "{:?} {start} {length}", opened.err());
        }
    }
}

/// Make something large where it stays.
fn large<T: Send + 'static>(make: fn() -> T) -> Box<T> {
    let thread = std::thread::Builder::new().stack_size(1 << 26);
    thread
        .spawn(move || Box::new(make()))
        .unwrap()
        .join()
        .unwrap()
}

/// The memory of a store that writes.
struct Table {
    memory: Memory,
    desk: Box<Desk>,
    pens: Box<[Pen; 2]>,
}

impl Table {
    fn new() -> Table {
        Table {
            memory: Memory::new(),
            desk: large(|| Desk::NONE),
            pens: large(|| [const { Pen::NONE }; 2]),
        }
    }

    fn open(&mut self, disk: &Paper) -> Tessera<'_, Paper> {
        self.desk.forgets();
        self.desk.closed = None;
        for pen in self.pens.iter_mut() {
            pen.clears();
        }
        let store = self.memory.open(disk.clone());
        store.with_desk(&mut self.desk, &mut self.pens[..])
    }
}

type Writer<'m> = Tessera<'m, Paper>;

/// Do one call, and again if it wasn't done yet.
fn asks<T>(
    store: &mut Writer<'_>,
    disk: &Paper,
    mut it: impl FnMut(&mut Writer<'_>) -> Result<T, Wrong>,
) -> Result<T, Wrong> {
    for _ in 0..1000 {
        match call(store, &mut it, disk) {
            Err(Wrong::Later) => {}
            other => return other,
        }
    }
    panic!("it is never done");
}

/// What has this path.
fn at_path(store: &mut Writer<'_>, disk: &Paper, path: &[u8]) -> Result<Node, Wrong> {
    let mut node = call(store, |store| store.root(), disk)?;
    for name in path.split(|b| *b == b'/').filter(|name| !name.is_empty()) {
        node = call(store, |store| store.child(&node, name), disk)?;
    }
    Ok(node)
}

/// The directory of a path, and the name in it.
fn parts(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|b| *b == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (&[], path),
    }
}

/// A change of a file's bytes.
#[derive(Clone)]
enum Edit {
    Write(u64, Vec<u8>),
    Cut(u64),
    Rest,
}

/// One change of a volume.
#[derive(Clone)]
enum Act {
    /// A file of this path, from the one that is there or from nothing.
    Keep(Vec<u8>, bool, Vec<Edit>, How, bool),
    Directory(Vec<u8>),
    Remove(Vec<u8>),
    Move(Vec<u8>, Vec<u8>, How),
    /// A step of freeing what nobody needs, with so many transfers.
    Tend(u32),
}

impl std::fmt::Debug for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Edit::Write(at, bytes) => write!(f, "{} bytes at {at}", bytes.len()),
            Edit::Cut(size) => write!(f, "cut at {size}"),
            Edit::Rest => write!(f, "rest"),
        }
    }
}

impl std::fmt::Debug for Act {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
        match self {
            Act::Keep(path, from_there, all, how, _) => {
                write!(f, "keep {} {from_there} {all:?} {how:?}", text(path))
            }
            Act::Directory(path) => write!(f, "directory {}", text(path)),
            Act::Remove(path) => write!(f, "remove {}", text(path)),
            Act::Move(path, to, how) => write!(f, "move {} {} {how:?}", text(path), text(to)),
            Act::Tend(reads) => write!(f, "tend {reads}"),
        }
    }
}

/// Write into a model as into a draft.
fn edits(bytes: &mut Vec<u8>, edit: &Edit) {
    match edit {
        Edit::Write(at, new) => {
            let (at, end) = (*at as usize, *at as usize + new.len());
            if at > bytes.len() || end > bytes.len() {
                bytes.resize(bytes.len().max(end), 0);
            }
            bytes[at..end].copy_from_slice(new);
        }
        Edit::Cut(size) => bytes.resize(*size as usize, 0),
        Edit::Rest => {}
    }
}

fn below<'a>(tree: &'a Tree, path: &'a [u8]) -> impl Iterator<Item = &'a Vec<u8>> {
    let is = move |has: &&Vec<u8>| has.starts_with(path) && has.get(path.len()) == Some(&b'/');
    tree.keys().filter(is)
}

/// What an act does to a model, or why not.
fn model(tree: &Tree, act: &Act, time: u64) -> Result<Tree, Wrong> {
    let mut new = tree.clone();
    let kind = |path: &[u8]| tree.get(path).map(|is| is.kind);
    let touch = |new: &mut Tree, path: &[u8]| {
        new.get_mut(parts(path).0).unwrap().changed = time;
    };
    match act {
        Act::Keep(path, from_there, all, how, runs) => {
            let there = tree.get(path);
            let mut bytes = there
                .filter(|_| *from_there)
                .map_or(vec![], |is| is.bytes.clone());
            all.iter().for_each(|edit| edits(&mut bytes, edit));
            match (there, how) {
                (Some(_), How::New) => return Err(Wrong::There),
                (None, How::Same) => return Err(Wrong::Changed),
                (Some(_), How::Same) if !from_there => return Err(Wrong::Changed),
                (Some(is), _) if is.kind != Kind::File => return Err(Wrong::NotThat),
                (Some(_), _) => {}
                (None, _) => touch(&mut new, path),
            }
            let is = Is {
                kind: Kind::File,
                runs: *runs,
                changed: time,
                bytes,
            };
            new.insert(path.clone(), is);
        }
        Act::Directory(path) => {
            if tree.contains_key(path) {
                return Err(Wrong::There);
            }
            touch(&mut new, path);
            let is = Is {
                kind: Kind::Directory,
                runs: false,
                changed: time,
                bytes: vec![],
            };
            new.insert(path.clone(), is);
        }
        Act::Remove(path) => {
            if !tree.contains_key(path) {
                return Err(Wrong::Nothing);
            }
            if below(tree, path).next().is_some() {
                return Err(Wrong::NotEmpty);
            }
            touch(&mut new, path);
            new.remove(path);
        }
        Act::Move(path, to, how) => {
            let is = kind(path).ok_or(Wrong::Nothing)?;
            let inside = to == path || (to.starts_with(path) && to[path.len()] == b'/');
            match kind(to) {
                Some(_) if *how == How::New => return Err(Wrong::There),
                Some(there) if is == Kind::Directory || there == Kind::Directory => {
                    return Err(Wrong::NotThat)
                }
                Some(_) if path == to => return Err(Wrong::There),
                None if inside => return Err(Wrong::NotThat),
                _ => {}
            }
            touch(&mut new, path);
            touch(&mut new, to);
            for old in below(tree, path).chain([path]) {
                let is = new.remove(old).unwrap();
                new.insert([to, &old[path.len()..]].concat(), is);
            }
        }
        Act::Tend(_) => {}
    }
    Ok(new)
}

/// Do it with a store.
fn does(store: &mut Writer<'_>, disk: &Paper, act: &Act, time: u64) -> Result<(), Wrong> {
    match act {
        Act::Keep(path, from_there, all, how, runs) => {
            let (directory, name) = parts(path);
            let directory = at_path(store, disk, directory)?;
            let there = if *from_there {
                match at_path(store, disk, path) {
                    Err(Wrong::Nothing) => None,
                    other => Some(other?),
                }
            } else {
                None
            };
            let there = there.filter(|node| store.facts(node).kind == Kind::File);
            let mut draft = asks(store, disk, |store| store.drafts(there.as_ref()))?;
            let done = writes(store, disk, &mut draft, all).and_then(|()| {
                asks(store, disk, |store| {
                    store.keeps(0, &mut draft, (&directory, name), *how, *runs, time)
                })
            });
            store.drops(0);
            done.map(drop)
        }
        Act::Directory(path) => {
            let (directory, name) = parts(path);
            let directory = at_path(store, disk, directory)?;
            asks(store, disk, |store| {
                store.makes_directory((&directory, name), time)
            })
        }
        Act::Remove(path) => {
            let (directory, name) = parts(path);
            let directory = at_path(store, disk, directory)?;
            asks(store, disk, |store| store.removes((&directory, name), time))
        }
        Act::Move(path, to, how) => {
            let ((from, name), (to, new)) = (parts(path), parts(to));
            let from = at_path(store, disk, from)?;
            let to = at_path(store, disk, to)?;
            asks(store, disk, |store| {
                store.moves((&from, name), (&to, new), *how, time)
            })
        }
        Act::Tend(reads) => tends(store, disk, *reads, &[]).map(drop),
    }
}

/// One step of the collector.
fn tends(
    store: &mut Writer<'_>,
    disk: &Paper,
    reads: u32,
    held: &[Held<'_, Node, Draft>],
) -> Result<bool, Wrong> {
    for _ in 0..1000 {
        let before = disk.now();
        store.begins(Allowed { reads, ..MUCH });
        let done = store.tends(held.iter().copied());
        let cost = disk.now() - before;
        // The last of a commit is done whatever it costs.
        assert!(cost <= u64::from(reads) + 4, "{cost} of {reads}: {done:?}");
        if matches!(done, Err(Wrong::Unsure(_))) {
            // Nothing is known, and so nothing is kept either.
            assert!(!store.desk.as_ref().unwrap().collector.is_at_it());
        }
        if done != Err(Wrong::Later) {
            return done;
        }
    }
    panic!("it is never done");
}

fn writes(
    store: &mut Writer<'_>,
    disk: &Paper,
    draft: &mut Draft,
    all: &[Edit],
) -> Result<(), Wrong> {
    for edit in all {
        match edit {
            Edit::Write(at, bytes) => {
                let mut done = 0;
                while done < bytes.len() {
                    let (at, rest) = (at + done as u64, &bytes[done..]);
                    let now = asks(store, disk, |store| store.writes(0, draft, at, rest))?;
                    assert!(now > 0);
                    done += now;
                }
            }
            Edit::Cut(size) => asks(store, disk, |store| store.cuts(0, draft, *size))?,
            Edit::Rest => drop(asks(store, disk, |store| store.rests(0, draft))?),
        }
    }
    Ok(())
}

/// Something to do with this volume.
fn anything_to_do(random: &mut Random, tree: &Tree) -> Act {
    if random.below(4) == 0 {
        return Act::Tend(256 << random.below(3));
    }
    let paths: Vec<&Vec<u8>> = tree.keys().filter(|path| !path.is_empty()).collect();
    let some = |random: &mut Random| paths[random.below(paths.len() as u64) as usize].clone();
    let kind = |path: &Vec<u8>| tree[path].kind;
    let directories: Vec<&Vec<u8>> = tree.keys().filter(|p| kind(p) == Kind::Directory).collect();
    let files: Vec<&Vec<u8>> = tree.keys().filter(|p| kind(p) == Kind::File).collect();
    let new = |random: &mut Random| {
        let mut path = directories[random.below(directories.len() as u64) as usize].clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        let name = match random.below(4) {
            0 => format!("{}", random.below(20)),
            1 => format!("{:0>1$}", random.below(500), random.below(250) as usize + 1),
            _ => format!("name {}", random.below(10_000)),
        };
        path.extend(name.into_bytes());
        path
    };
    let how = [How::New, How::Any, How::Same][random.below(3) as usize];
    match random.below(10) {
        0..=1 => Act::Directory(new(random)),
        2..=3 => Act::Remove(some(random)),
        4 => {
            let how = if how == How::Same { How::Any } else { how };
            let to = if random.below(3) == 0 {
                some(random)
            } else {
                new(random)
            };
            Act::Move(some(random), to, how)
        }
        5..=6 if !files.is_empty() => {
            let path = files[random.below(files.len() as u64) as usize].clone();
            let mut bytes = tree[&path].bytes.clone();
            let mut all = Vec::new();
            for _ in 0..1 + random.below(4) {
                let size = bytes.len() as u64;
                let edit = match random.below(6) {
                    0 => Edit::Cut(random.below(size + 1)),
                    1 => Edit::Cut(size + random.below(200_000)),
                    2 => Edit::Rest,
                    _ => {
                        let behind = random.below(2) * 100_000;
                        let at = random.below(size + 1 + behind);
                        let most = [10, 5000, 150_000][random.below(3) as usize];
                        let count = 1 + random.below(most) as usize;
                        let mut new = random.bytes(count);
                        if random.below(5) == 0 {
                            new.fill(0);
                        }
                        Edit::Write(at, new)
                    }
                };
                edits(&mut bytes, &edit);
                all.push(edit);
            }
            let how = if how == How::New { How::Same } else { how };
            Act::Keep(path, true, all, how, random.below(2) == 0)
        }
        _ => {
            let path = if random.below(5) == 0 {
                some(random)
            } else {
                new(random)
            };
            let most = [1, 100, 3000, 60_000, 250_000][random.below(5) as usize];
            let count = random.below(most) as usize;
            let all = vec![Edit::Write(0, random.bytes(count))];
            let empty = tree.get(&path).is_some_and(|is| is.bytes.is_empty());
            let how = if empty { How::Any } else { how };
            Act::Keep(path, false, all, how, random.below(2) == 0)
        }
    }
}

/// What this disk has, by a store that only reads.
fn found(memory: &mut Memory, picture: Picture) -> Tree {
    let disk = Paper::new(picture);
    let store = &mut memory.open(disk.clone());
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    all
}

/// Which of the last writes a disk has that lost its power: all of them,
/// none, or any, and any may be there in part.
fn power(random: &mut Random, certain: &Picture, open: &[(u64, Vec<u8>)]) -> Vec<Picture> {
    let all = |open: &[(u64, Vec<u8>)]| {
        let writes: Vec<_> = open.iter().map(|(at, bytes)| (*at, &bytes[..])).collect();
        laid(certain, writes.into_iter())
    };
    let mut cuts = vec![all(open)];
    if open.is_empty() {
        return cuts;
    }
    cuts.push(certain.clone());
    for _ in 0..3 {
        let mut has = Vec::new();
        for (at, bytes) in open {
            match random.below(4) {
                0 => {}
                1 => has.push((*at, bytes.clone())),
                // From one sector to another.
                2 => {
                    let count = bytes.len() as u64 / 512;
                    let first = random.below(count);
                    let end = first + 1 + random.below(count - first);
                    let bytes = bytes[first as usize * 512..end as usize * 512].to_vec();
                    has.push((at + first, bytes));
                }
                // Any of them.
                _ => {
                    for (n, sector) in (0u64..).zip(bytes.chunks(512)) {
                        if random.below(2) == 0 {
                            has.push((at + n, sector.to_vec()));
                        }
                    }
                }
            }
        }
        cuts.push(all(&has));
    }
    cuts
}

/// Atrium's own readers find this too.
fn others_agree(picture: &Picture, wanted: &Tree) {
    let plan = Plan::new();
    std::fs::write(plan.path(), picture.bytes()).unwrap();
    checks(&plan.path());
    let mut loaders = plan.dump();
    for (path, is) in &mut loaders {
        if is.kind == Kind::Link {
            is.bytes.clone_from(&wanted[path].bytes);
        }
    }
    same(&loaders, wanted);
}

/// A volume to begin with, with a directory of each form.
fn beginning(random: &mut Random, hash: &str) -> (Picture, Tree) {
    let name = |name: &str| name.as_bytes().to_vec();
    let file = |how: &str, bytes| Make::File(0o644, how.into(), bytes);
    let mut many = |n: usize| -> Vec<(Vec<u8>, Make)> {
        let one = |n| {
            let bytes = random.bytes(n % 5);
            (format!("name {n}").into_bytes(), file("inline 0 0", bytes))
        };
        (0..n).map(one).collect()
    };
    let (flat, two, tree) = (many(9), many(70), many(100));
    let make = Make::Directory(
        "flat",
        vec![
            (name("flat"), Make::Directory("flat", flat)),
            (name("two"), Make::Directory("two", two)),
            (name("tree"), Make::Directory("tree", tree)),
            (name("none of two"), Make::Directory("two", vec![])),
            (name("inline"), file("inline 0 0", random.bytes(200_000))),
            (name("list"), file("list 4096 0", random.bytes(50_000))),
            (
                name("holes"),
                file("list 8192 0", with_holes(random, 9, 8192, 77)),
            ),
            (name("link"), Make::Link("flat/name 3".into())),
        ],
    );
    let (mut plan, mut wanted) = (Plan::new(), Tree::new());
    plan.put(&make, &[], &mut wanted);
    plan.pack(3);
    let (hash, snapshot) = match hash.strip_suffix(" and a snapshot") {
        Some(hash) => (hash, true),
        None => (hash, false),
    };
    if snapshot {
        plan.snapshot();
    }
    if hash == "blake3" {
        plan.index("all");
    }
    let base = Rc::new(plan.make(hash));
    (Picture { base, over: None }, wanted)
}

fn at_random(seed: u64, hash: &str, acts: u32) {
    let random = &mut Random(seed);
    let (picture, mut tree) = beginning(random, hash);
    let disk = Paper::new(picture.clone());
    let (mut table, mut other) = (Table::new(), Table::new());
    let mut reader = Memory::new();
    let store = &mut table.open(&disk);
    let mut certain = picture;
    // What was written since then.
    let mut open: Vec<(u64, Vec<u8>)> = Vec::new();
    let (mut done, mut cut, mut time) = (0, 0, 5_000);
    for _ in 0..acts {
        time += 1;
        let act = anything_to_do(random, &tree);
        let wanted = model(&tree, &act, time);
        let result = does(store, &disk, &act, time);
        assert_eq!(
            result,
            wanted.as_ref().map(drop).map_err(|wrong| *wrong),
            "{act:?}"
        );
        let after = wanted.unwrap_or_else(|_| tree.clone());
        done += u32::from(result.is_ok());

        // At any moment of that.
        let did = disk.takes();
        let count = did.len();
        for (n, did) in did.into_iter().enumerate() {
            let is_flush = matches!(did, Did::Flush);
            if is_flush || n + 4 > count || random.below(4) == 0 {
                for has in power(random, &certain, &open) {
                    let found = found(&mut reader, has.clone());
                    let good = found == tree || found == after;
                    assert!(good, "neither before nor after: {act:?}");
                    cut += 1;
                    if random.below(40) == 0 {
                        // And it goes on from there.
                        goes_on(random, &mut other, has, found, time + 1);
                    }
                }
            }
            match did {
                Did::Write(at, bytes) => open.push((at, bytes)),
                Did::Flush => {
                    let writes = open.iter().map(|(at, bytes)| (*at, &bytes[..]));
                    certain = laid(&certain, writes);
                    open.clear();
                }
            }
        }
        assert!(open.is_empty() || result.is_err());
        // What was answered is there.
        if result.is_ok() {
            let now = found(&mut reader, certain.clone());
            same(&now, &after);
        }
        tree = after;
    }
    assert!(done > acts / 3 && cut > acts, "{done} {cut}");
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&certain, &tree);
}

fn goes_on(random: &mut Random, table: &mut Table, has: Picture, mut tree: Tree, time: u64) {
    let disk = Paper::new(has);
    let store = &mut table.open(&disk);
    for time in time..time + 3 {
        let act = anything_to_do(random, &tree);
        let wanted = model(&tree, &act, time);
        let result = does(store, &disk, &act, time);
        assert_eq!(
            result,
            wanted.as_ref().map(drop).map_err(|wrong| *wrong),
            "{act:?}"
        );
        tree = wanted.unwrap_or(tree);
    }
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    let certain = disk.0.borrow().certain.clone();
    others_agree(&certain, &tree);
}

#[test]
fn a_power_cut_leaves_what_was_before_a_change_or_after_it() {
    at_random(0x51, "blake3", 40);
}

#[test]
fn a_power_cut_with_the_other_hash() {
    at_random(0x52, "sha256", 40);
}

#[test]
fn a_power_cut_in_other_changes() {
    at_random(0x53, "blake3", 40);
}

/// A volume with one directory of this form and so many names in it.
fn with_names(form: &'static str, count: usize) -> (Picture, Tree) {
    let one = |n| {
        let file = Make::File(0o644, "none 0 0".into(), vec![]);
        (format!("name {n}").into_bytes(), file)
    };
    let names = Make::Directory(form, (0..count).map(one).collect());
    let make = Make::Directory("flat", vec![(b"d".to_vec(), names)]);
    let (mut plan, mut wanted) = (Plan::new(), Tree::new());
    plan.put(&make, &[], &mut wanted);
    plan.pack(1);
    plan.index("all");
    let base = Rc::new(plan.make("blake3"));
    (Picture { base, over: None }, wanted)
}

/// Do many things, and look at the end alone.
fn many_acts(
    picture: Picture,
    mut tree: Tree,
    acts: impl Iterator<Item = Act>,
) -> (Rc<RefCell<Platter>>, Tree) {
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    for (time, act) in (5000u64..).zip(acts) {
        let wanted = model(&tree, &act, time);
        let result = does(store, &disk, &act, time);
        let expected = wanted.as_ref().map(drop).map_err(|wrong| *wrong);
        assert_eq!(result, expected, "{act:?}");
        tree = wanted.unwrap_or(tree);
        disk.takes();
    }
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&disk.0.borrow().certain, &tree);
    (disk.0, tree)
}

/// Names come and go until there are many, and then until there is none.
fn names_come_and_go(form: &'static str, count: usize) {
    let random = &mut Random(0x61);
    let (picture, tree) = with_names(form, count);
    let mut there: Vec<Vec<u8>> = tree.keys().filter(|p| p.len() > 1).cloned().collect();
    let mut acts = Vec::new();
    for n in 0..1200 {
        let grows = n < 500;
        if there.is_empty() || random.below(10) < if grows { 8 } else { 1 } {
            let long = if random.below(30) == 0 { 200 } else { 0 };
            let path = format!("d/{:0>1$} of these", random.below(1 << 40), long);
            there.push(path.clone().into_bytes());
            acts.push(Act::Directory(path.into_bytes()));
        } else {
            let one = random.below(there.len() as u64) as usize;
            acts.push(Act::Remove(there.swap_remove(one)));
        }
    }
    acts.extend(there.into_iter().map(Act::Remove));
    acts.push(Act::Remove(b"d".to_vec()));
    acts.push(Act::Directory(b"d".to_vec()));
    let (_, tree) = many_acts(picture, tree, acts.into_iter());
    assert_eq!(tree.len(), 2);
}

#[test]
fn names_come_and_go_in_a_directory_that_becomes_a_tree() {
    names_come_and_go("flat", 3);
}

#[test]
fn names_come_and_go_in_a_directory_of_two_levels() {
    names_come_and_go("two", 200);
}

#[test]
fn names_come_and_go_in_a_tree() {
    names_come_and_go("tree", 900);
}

/// Files of more pieces than one list has, longer, shorter and with holes.
#[test]
fn files_of_many_lists() {
    let random = &mut Random(0x62);
    const LIST: u64 = 256 * 65_536;
    let file = |how: &str, bytes| Make::File(0o644, how.into(), bytes);
    let make = Make::Directory(
        "flat",
        vec![
            (
                b"small".to_vec(),
                file("tree 4096 256", random.bytes(1_300_000)),
            ),
            (
                b"wide".to_vec(),
                file("list 1048576 0", random.bytes(2_500_000)),
            ),
        ],
    );
    let (mut plan, mut tree) = (Plan::new(), Tree::new());
    plan.put(&make, &[], &mut tree);
    plan.pack(1);
    let base = Rc::new(plan.make("blake3"));
    let picture = Picture { base, over: None };
    let name = |name: &str| name.as_bytes().to_vec();
    let mut write = |at: u64, count: usize| Edit::Write(at, random.bytes(count));
    let keep =
        |path: &str, from_there, all| Act::Keep(name(path), from_there, all, How::Any, false);
    let acts = vec![
        // From one list into the next, in one go and over again.
        keep(
            "new",
            false,
            vec![
                write(0, 300_000),
                Edit::Cut(LIST - 70_000),
                write(LIST - 100_000, 200_000),
            ],
        ),
        keep(
            "new",
            true,
            vec![write(LIST - 5, 10), write(3, 9), write(LIST + 1, 5)],
        ),
        keep("new", true, vec![Edit::Cut(LIST + 1)]),
        keep("new", true, vec![Edit::Cut(LIST), write(LIST, 1)]),
        keep(
            "new",
            true,
            vec![
                Edit::Cut(LIST),
                Edit::Rest,
                Edit::Cut(100_000),
                write(200_000, 9),
            ],
        ),
        keep(
            "new",
            true,
            vec![Edit::Cut(LIST + 70_000), Edit::Cut(5), Edit::Cut(LIST + 1)],
        ),
        keep("new", true, vec![Edit::Cut(9)]),
        // Lists of a megabyte, as a mount may be told to make them.
        keep(
            "small",
            true,
            vec![write(1_048_570, 10), write(1_300_000, 1_000_000)],
        ),
        keep(
            "small",
            true,
            vec![Edit::Cut(3_000_000), write(2_999_999, 9000)],
        ),
        keep("small", true, vec![Edit::Cut(1_048_576)]),
        keep(
            "small",
            true,
            vec![write(1_048_576, 4097), Edit::Cut(1_048_577)],
        ),
        // Pieces of a megabyte.
        keep(
            "wide",
            true,
            vec![write(1_048_570, 10), write(2_500_000, 1_000_000)],
        ),
        keep("wide", true, vec![Edit::Cut(1_500_000)]),
        keep("wide", true, vec![Edit::Cut(0), write(10, 70_000)]),
        Act::Move(name("wide"), name("new"), How::Any),
    ];
    many_acts(picture, tree, acts.into_iter());
}

/// Whatever fails, and whenever: what was answered is so, and all goes on.
fn with_a_failing_disk(seed: u64, hash: &str, acts: u32) {
    let random = &mut Random(seed);
    let (picture, mut tree) = beginning(random, hash);
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let mut reader = Memory::new();
    let mut store = table.open(&disk);
    let mut seen = BTreeMap::<&str, u32>::new();
    for time in 0..u64::from(acts) {
        let act = anything_to_do(random, &tree);
        let wanted = model(&tree, &act, time);
        let most = [5, 30, 100][random.below(3) as usize];
        let after = random.below(most);
        let fault = [
            Fault::Refused,
            Fault::Unheard,
            Fault::Reset,
            Fault::Restart,
            Fault::Lost,
            Fault::LostUnheard,
        ][random.below(6) as usize];
        if random.below(3) == 0 {
            disk.0.borrow_mut().later = Some((after % 4, fault));
        } else {
            disk.0.borrow_mut().fault = Some((after, fault));
        }
        if random.below(3) == 0 {
            disk.0.borrow_mut().second = Some((random.below(4), Fault::Refused));
        }
        let result = does(&mut store, &disk, &act, time);
        disk.0.borrow_mut().fault = None;
        disk.0.borrow_mut().later = None;
        disk.0.borrow_mut().second = None;
        disk.takes();
        let now = found(&mut reader, disk.0.borrow().now.clone());
        let certain = found(&mut reader, disk.0.borrow().certain.clone());
        let what = format!("{act:?} {after} {fault:?} {result:?}");
        let is = match result {
            Ok(()) => {
                let after = wanted.expect(&what);
                assert!(certain == after, "answered, and not there: {what}");
                assert!(now == after, "{what}");
                tree = after;
                "done"
            }
            Err(Wrong::Failed) => {
                assert!(now == tree, "failed, and there: {what}");
                assert!(certain == tree, "failed, and there: {what}");
                "failed"
            }
            Err(Wrong::Unsure(_)) => {
                let after = wanted.expect(&what);
                assert!(now == tree || now == after, "{what}");
                assert!(certain == tree || certain == after, "{what}");
                // Then the one or the other comes to be so for certain.
                let all = &mut *disk.0.borrow_mut();
                if random.below(2) == 0 {
                    all.certain = all.now.clone();
                    all.needed = needs(&all.now);
                    tree = now;
                } else {
                    all.now = all.certain.clone();
                    all.epoch += 1;
                    tree = certain;
                }
                "unsure"
            }
            Err(Wrong::ReadOnly(_)) => {
                assert!(now == tree && certain == tree, "{what}");
                // Only what the driver has refused is a reason for that. It
                // is written again when both were started again.
                assert!(disk.starts_again(), "{what}");
                drop(store);
                store = table.open(&disk);
                "read only"
            }
            Err(wrong) => {
                assert_eq!(Some(wrong), wanted.err(), "{what}");
                assert!(now == tree && certain == tree, "{what}");
                "not done"
            }
        };
        *seen.entry(is).or_default() += 1;
    }
    println!("{seen:?} {} faults", disk.0.borrow().faults);
    assert_eq!(seen.len(), 5, "{seen:?}");
    let last = Act::Directory(b"last".to_vec());
    tree = model(&tree, &last, 1).unwrap();
    drop(store);
    disk.starts_again();
    let mut store = table.open(&disk);
    assert_eq!(does(&mut store, &disk, &last, 1), Ok(()));
    let (all, wrong) = look(&mut store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&disk.0.borrow().certain, &tree);
}

#[test]
fn a_disk_that_fails_at_any_time() {
    with_a_failing_disk(0x71, "blake3", 220);
}

#[test]
fn a_disk_that_fails_at_any_time_with_the_other_hash() {
    with_a_failing_disk(0x72, "sha256", 160);
}

#[test]
fn a_disk_that_fails_at_other_times() {
    with_a_failing_disk(0x73, "blake3", 220);
}

/// Files until there is no room: then it says so, all is as it was, and
/// everything can be deleted still.
#[test]
fn a_full_disk() {
    let random = &mut Random(0x81);
    let (picture, mut tree) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let mut time = 1;
    let mut full = 0;
    for n in 0..1000 {
        time += 1;
        // Smaller ones when there is no room for large ones.
        let size = [3_000_000, 70_000, 1][full];
        let path = format!("tree/full {n}").into_bytes();
        let all = vec![Edit::Write(0, random.bytes(size))];
        let act = Act::Keep(path, false, all, How::New, false);
        match does(store, &disk, &act, time) {
            Ok(()) => tree = model(&tree, &act, time).unwrap(),
            Err(wrong) => {
                assert_eq!(wrong, Wrong::NoBlocks);
                full += 1;
                if full == 3 {
                    break;
                }
            }
        }
        disk.takes();
    }
    assert_eq!(full, 3);
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&disk.0.borrow().certain, &tree);
    // The deepest first.
    let paths: Vec<Vec<u8>> = tree.keys().filter(|p| !p.is_empty()).cloned().collect();
    for path in paths.into_iter().rev() {
        time += 1;
        // Now and then somebody tidies up.
        while time.is_multiple_of(16) && tends(store, &disk, 256, &[]) == Ok(true) {}
        let act = Act::Remove(path);
        assert_eq!(does(store, &disk, &act, time), Ok(()), "{act:?}");
        tree = model(&tree, &act, time).unwrap();
        disk.takes();
    }
    assert_eq!(tree.len(), 1);
    collecting::quiet(store, &disk, &[]);
    let (all, _) = look(store, &disk, 100);
    same(&all, &tree);
    let certain = disk.0.borrow().certain.clone();
    others_agree(&certain, &tree);
    // And all of the room is there again.
    assert!(collecting::packs_of(&certain).0 <= 2);
    let large = random.bytes(3_000_000);
    let act = Act::Keep(
        b"new".to_vec(),
        false,
        vec![Edit::Write(0, large)],
        How::New,
        false,
    );
    assert_eq!(does(store, &disk, &act, time), Ok(()));
}

mod full;

/// A block of a picture as something else.
fn changed(picture: &Picture, at: u64, change: impl FnOnce(&mut [u8; BLOCK])) -> Picture {
    let mut block = picture.block(at);
    change(&mut block);
    laid(picture, [(at * 8, &block[..])].into_iter())
}

/// Both superblocks changed, and good for whoever looks at them alone.
fn says(picture: &Picture, change: impl Fn(&mut [u8; BLOCK])) -> Picture {
    (0..2).fold(picture.clone(), |picture, at| {
        changed(&picture, at, |block| {
            change(block);
            let sum = crc32(&block[..4060]);
            block[4060..4064].copy_from_slice(&sum.to_le_bytes());
        })
    })
}

fn puts_long(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Volumes whose tables don't fit together. Nothing on them is changed, and
/// they are read as before.
#[test]
fn a_volume_that_contradicts_itself_is_not_written() {
    let random = &mut Random(0x82);
    let (picture, tree) = beginning(random, "blake3");
    let first = picture.block(0);
    let root = |at: usize| long(&first, at);
    let free = root(112);
    let (inodes, packs, blobs) = (root(80), root(96), root(2336));
    let (_, entries) = node_of(&picture.block(free));
    let start = long(&entries[0].0, 0);
    let pack = {
        let (leaf, all) = node_of(&picture.block(packs));
        assert!(leaf);
        long(&all[0].1, 16)
    };
    // The first entry of the table of free blocks.
    let run = |start: u64, length: u64| {
        changed(&picture, free, |block| {
            puts_long(block, 64, start);
            puts_long(block, 72, length);
        })
    };
    let journal = root(64);
    let zone = root(128);
    let end = zone + root(136);
    let damage = |what| Wrong::Damaged(Damage { what, at: 0 });
    let closed = |what| Wrong::ReadOnly(Damage { what, at: 0 });
    let all = [
        (
            "nothing to do for a kernel",
            changed(&picture, journal, |block| {
                let head = off::JH_HEAD_BLOCK;
                let more = long(block, head) + 1;
                puts_long(block, head, more);
                let sum = crc32(&block[..off::JH_CRC32]);
                block[off::JH_CRC32..][..4].copy_from_slice(&sum.to_le_bytes());
            }),
            closed("a volume that was not closed properly"),
        ),
        (
            "a journal that is none",
            changed(&picture, journal, |block| block[0] ^= 1),
            closed("a volume that was not closed properly"),
        ),
        (
            "nothing is free",
            says(&picture, |block| puts_long(block, 112, 0)),
            closed("no table of free blocks"),
        ),
        (
            "a backup",
            says(&picture, |block| block[16] |= 1 << 4),
            closed("a backup of others"),
        ),
        (
            "a pack is free",
            run(pack, 1),
            damage("a pack in free blocks"),
        ),
        ("before the zone", run(zone - 1, 9), damage("free blocks")),
        ("behind it", run(end - 1, 2), damage("free blocks")),
        ("without end", run(start, u64::MAX), damage("free blocks")),
        (
            "one tree for two",
            says(&picture, |block| puts_long(block, 2336, inodes)),
            damage("a node of two trees"),
        ),
        (
            "a table where files are",
            says(&picture, |block| puts_long(block, 240, zone + 1)),
            damage("a root"),
        ),
        (
            "a table in a table",
            changed(&picture, inodes, |block| {
                assert_ne!(block[off::BH_NODE_KIND], 0);
                puts_long(block, 64 + 4, blobs);
            }),
            damage("a table of inodes"),
        ),
        (
            "an inode's number twice",
            says(&picture, |block| puts_long(block, 144, 12)),
            damage("the next inode is there"),
        ),
        (
            "the root's number",
            says(&picture, |block| puts_long(block, 144, 1)),
            damage("the next inode is there"),
        ),
    ];
    for (name, picture, wanted) in all {
        // The two superblocks are allowed to become one here.
        let disk = Paper(Rc::new(RefCell::new(Platter::of(picture.clone(), false))));
        let mut table = Table::new();
        let store = &mut table.open(&disk);
        for _ in 0..2 {
            let act = Act::Directory(b"new".to_vec());
            let wrong = does(store, &disk, &act, 1).unwrap_err();
            let without_place = |wrong| match wrong {
                Wrong::Damaged(is) => Wrong::Damaged(Damage { at: 0, ..is }),
                Wrong::ReadOnly(is) => Wrong::ReadOnly(Damage { at: 0, ..is }),
                other => other,
            };
            assert_eq!(without_place(wrong), wanted, "{name}");
        }
        for did in disk.takes() {
            if let Did::Write(at, _) = did {
                assert!(at < 16 && name.contains("number"), "{name}: {at}");
            }
        }
        if name != "a table in a table" {
            let (all, wrong) = look(store, &disk, 100);
            assert_eq!(wrong, BTreeMap::new(), "{name}");
            same(&all, &tree);
        }
    }
}
