//! Volumes made here, filled by Atrium's own `capsa-fat`, and read by both.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use crate::chains::{next, Chain, Next, Places};
use crate::directory::{set_sum, Entry};
use crate::layout::{Format, Layout, Root};
use crate::names::{of_short, sum, Case, Units};
use crate::times::{time, zoned};
use crate::volume::{Fat, Node, LETTERS, PIECE};
use capsa_fat::exfat::ExVolume;
use capsa_fat::{BlockDev, DirRef};
use columen_files::blocks::{Blocks, Disk, Flushed, Held, Is};
use columen_files::calls::END;
use columen_files::{Allowed, Facts, Kind, Run, Volume, Wrong};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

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
    fn bytes(&mut self, count: usize) -> Vec<u8> {
        (0..count).map(|_| self.next() as u8).collect()
    }
}

// A disk.

/// The bytes of a disk that somebody else may change too.
type Bytes = Rc<RefCell<Vec<u8>>>;

struct Stick {
    bytes: Bytes,
    memory: RefCell<Vec<u8>>,
    epoch: Rc<Cell<u64>>,
    seen: Cell<u64>,
    /// Every read that there was, in sectors.
    log: Rc<RefCell<Vec<(u64, u64)>>>,
    /// Whether it can be written; and what was, between each two flushes.
    writes: bool,
    written: Written,
}

/// Sectors as they were written, in order; a new list after each flush.
type Written = Rc<RefCell<Vec<Vec<(usize, [u8; 512])>>>>;

impl Disk for Stick {
    fn asks(&mut self) -> Option<Is> {
        Some(Is {
            sectors: self.bytes.borrow().len() as u64 / 512,
            epoch: self.epoch.get(),
            writes: self.writes,
        })
    }
    fn room(&self) -> usize {
        self.memory.borrow().len()
    }
    fn read(&mut self, first: u64, count: u64) -> Option<u64> {
        self.log.borrow_mut().push((first, count));
        let bytes = self.bytes.borrow();
        // Whoever reads beyond the end is found out here.
        let from = &bytes[first as usize * 512..(first + count) as usize * 512];
        self.memory.borrow_mut()[..from.len()].copy_from_slice(from);
        Some(self.epoch.get())
    }
    fn copy(&self, at: usize, into: &mut [u8]) -> bool {
        into.copy_from_slice(&self.memory.borrow()[at..at + into.len()]);
        true
    }
    fn put(&mut self, at: usize, from: &[u8]) -> bool {
        self.memory.borrow_mut()[at..at + from.len()].copy_from_slice(from);
        true
    }
    fn write(&mut self, first: u64, count: u64) -> Option<u64> {
        assert!(self.writes);
        let mut bytes = self.bytes.borrow_mut();
        let memory = self.memory.borrow();
        let mut written = self.written.borrow_mut();
        for n in 0..count as usize {
            let sector: [u8; 512] = memory[n * 512..][..512].try_into().unwrap();
            let at = first as usize + n;
            // One that is as it was can't be told from one not written.
            if bytes[at * 512..][..512] != sector {
                bytes[at * 512..][..512].copy_from_slice(&sector);
                written.last_mut().unwrap().push((at, sector));
            }
        }
        Some(self.epoch.get())
    }
    fn flush(&mut self) -> Flushed {
        assert!(self.writes);
        self.written.borrow_mut().push(Vec::new());
        Flushed::By(self.epoch.get())
    }
    fn now(&self) -> u64 {
        // A long time goes by while a driver is started again.
        if self.seen.replace(self.epoch.get()) == self.epoch.get() {
            0
        } else {
            u64::MAX
        }
    }
}

/// The reader over some bytes, with what one looks at beside it.
struct Reader {
    fat: Fat<'static, Stick>,
    epoch: Rc<Cell<u64>>,
    log: Rc<RefCell<Vec<(u64, u64)>>>,
}

const ENOUGH: Allowed = Allowed {
    reads: 1024,
    until: u64::MAX,
};

/// Room for good: a test has few of these.
fn room<T: Copy>(with: T, count: usize) -> &'static mut [T] {
    Box::leak(vec![with; count].into_boxed_slice())
}

fn reads(bytes: &Bytes) -> Reader {
    let epoch = Rc::new(Cell::new(1));
    let log = Rc::default();
    let stick = Stick {
        bytes: bytes.clone(),
        memory: RefCell::new(vec![0; 64 << 10]),
        epoch: Rc::clone(&epoch),
        seen: Cell::new(1),
        log: Rc::clone(&log),
        writes: false,
        written: Rc::default(),
    };
    let blocks = Blocks::new(stick, room(Held::NONE, 16));
    let mut fat = Fat::new(blocks, room(0, LETTERS), room(0, PIECE));
    fat.begins(ENOUGH);
    Reader { fat, epoch, log }
}

impl Reader {
    fn at(&mut self, path: &str) -> Result<Node, Wrong> {
        self.fat.begins(ENOUGH);
        let mut node = self.fat.root()?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            node = self.fat.child(&node, name.as_bytes())?;
        }
        Ok(node)
    }

    fn names(&mut self, directory: &Node) -> Result<Vec<String>, Wrong> {
        let mut all = Vec::new();
        let mut from = [0; 2];
        while from != END {
            self.fat.begins(ENOUGH);
            // A few at a time, so that it has to go on.
            let mut left = 3;
            self.fat.list(directory, &mut from, |name| {
                if left == 0 {
                    return false;
                }
                left -= 1;
                all.push(String::from_utf8(name.to_vec()).unwrap());
                true
            })?;
        }
        Ok(all)
    }

    fn content(&mut self, file: &Node) -> Result<Vec<u8>, Wrong> {
        let size = self.fat.facts(file).size;
        let mut all = Vec::new();
        while (all.len() as u64) < size {
            self.fat.begins(ENOUGH);
            match self.fat.read(file, all.len() as u64)? {
                Run::Bytes(bytes) => {
                    assert!(!bytes.is_empty());
                    all.extend_from_slice(bytes);
                }
                Run::Noughts(count) => {
                    assert_ne!(count, 0);
                    all.resize(all.len() + count as usize, 0);
                }
            }
        }
        assert_eq!(all.len() as u64, size);
        Ok(all)
    }

    /// Everything that there is, by its path.
    fn tree(&mut self) -> BTreeMap<String, (u64, Option<Vec<u8>>)> {
        let mut all = BTreeMap::new();
        let root = self.fat.root().unwrap();
        let mut open = vec![(String::new(), root)];
        while let Some((path, directory)) = open.pop() {
            for name in self.names(&directory).unwrap() {
                self.fat.begins(ENOUGH);
                let node = self.fat.child(&directory, name.as_bytes()).unwrap();
                let facts = self.fat.facts(&node);
                let path = format!("{path}/{name}");
                let is_directory = facts.kind == Kind::Directory;
                let content = (!is_directory).then(|| self.content(&node).unwrap());
                assert!(all.insert(path.clone(), (facts.changed, content)).is_none());
                if is_directory {
                    open.push((path, node));
                }
            }
        }
        all
    }
}

// Volumes.

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put2(image: &mut [u8], at: usize, value: u16) {
    put(image, at, &value.to_le_bytes());
}

fn put4(image: &mut [u8], at: usize, value: u32) {
    put(image, at, &value.to_le_bytes());
}

/// An empty volume with so many clusters of so many sectors, on a disk that
/// has `more` sectors behind it.
fn volume(format: Format, clusters: u32, each: u8, more: usize) -> Vec<u8> {
    if format == Format::Ex {
        return ex_volume(clusters, each, more);
    }
    let bits: u64 = match format {
        Format::Twelve => 12,
        Format::Sixteen => 16,
        _ => 32,
    };
    let is_32 = bits == 32;
    // An odd number of them, so that clusters begin anywhere in a block.
    let reserved = if is_32 { 33 } else { 1 };
    let names = if is_32 { 0 } else { 112u16 };
    let table = ((u64::from(clusters) + 2) * bits).div_ceil(8 * 512) as u32;
    let data = reserved + 2 * table + u32::from(names) / 16;
    let total = data + clusters * u32::from(each);
    let mut image = vec![0; (total as usize + more) * 512];
    put(&mut image, 0, &[0xeb, 0x3c, 0x90]);
    put2(&mut image, 11, 512);
    image[13] = each;
    put2(&mut image, 14, reserved as u16);
    image[16] = 2;
    put2(&mut image, 17, names);
    image[21] = 0xf8;
    put4(&mut image, 32, total);
    if is_32 {
        put4(&mut image, 36, table);
        put4(&mut image, 44, 2);
        put2(&mut image, 48, 1);
        put2(&mut image, 50, 6);
        image[66] = 0x29;
        put4(&mut image, 67, 0x1234_5678);
        put(&mut image, 71, b"NO NAME    FAT32   ");
        put4(&mut image, 512, 0x4161_5252);
        put4(&mut image, 512 + 484, 0x6141_7272);
        put4(&mut image, 512 + 488, u32::MAX);
        put4(&mut image, 512 + 492, u32::MAX);
        put2(&mut image, 512 + 510, 0xaa55);
    } else {
        put2(&mut image, 22, table as u16);
        image[38] = 0x29;
        put4(&mut image, 39, 0x1234_5678);
        put(&mut image, 43, b"NO NAME    FAT     ");
    }
    put2(&mut image, 510, 0xaa55);
    for copy in 0..2 {
        let at = (reserved + copy * table) as usize * 512;
        let first: &[u8] = match format {
            Format::Twelve => &[0xf8, 0xff, 0xff],
            Format::Sixteen => &[0xf8, 0xff, 0xff, 0xff],
            _ => &[
                0xf8, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f,
            ],
        };
        put(&mut image, at, first);
    }
    image
}

fn turned(bytes: impl Iterator<Item = u8>) -> u32 {
    bytes.fold(0u32, |sum, byte| {
        sum.rotate_right(1).wrapping_add(byte.into())
    })
}

/// Make both beginnings of an exFAT volume right again.
fn sums_ex(image: &mut [u8]) {
    let bytes = image[..11 * 512].iter().enumerate();
    let bytes = bytes.filter(|(at, _)| ![106, 107, 112].contains(at));
    let sum = turned(bytes.map(|(_, byte)| *byte));
    for n in 0..128 {
        put4(image, 11 * 512 + n * 4, sum);
    }
    image.copy_within(..12 * 512, 12 * 512);
}

/// The table of case with the letters that Unicode has one other letter for.
fn letters() -> Vec<u16> {
    (0..=u16::MAX).map(|unit| Case::Own.upper(unit)).collect()
}

/// A table of case with runs of letters that stay as they are in short.
fn packed(letters: &[u16]) -> Vec<u8> {
    let mut units = Vec::new();
    let mut at = 0;
    while at < letters.len() {
        let same = letters[at..].iter().zip(at..);
        let same = same
            .take_while(|(upper, n)| usize::from(**upper) == *n)
            .count();
        if same > 2 {
            // 0xffff for so many can't be said in one.
            let same = same.min(0xfffe);
            units.extend([0xffff, same as u16]);
            at += same;
        } else {
            units.push(letters[at]);
            at += 1;
        }
    }
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

/// Where the table of case and the first directory are in [`ex_volume`].
struct Marks {
    case: usize,
    root: usize,
    data: usize,
}

fn ex_places(image: &[u8]) -> Marks {
    let word = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize;
    let cluster = 512usize << image[109];
    let data = word(88) * 512;
    let root = data + (word(96) - 2) * cluster;
    Marks {
        case: data + (word(root + 32 + 20) - 2) * cluster,
        root,
        data,
    }
}

fn ex_volume(clusters: u32, each: u8, more: usize) -> Vec<u8> {
    let table = 25usize;
    let length = ((clusters as usize + 2) * 4).div_ceil(512);
    // The clusters begin at an odd sector.
    let data = (table + length) | 1;
    let total = data + clusters as usize * usize::from(each);
    let cluster = usize::from(each) * 512;
    let mut image = vec![0; (total + more) * 512];
    put(&mut image, 0, b"\xeb\x76\x90EXFAT   ");
    put(&mut image, 72, &(total as u64).to_le_bytes());
    put4(&mut image, 80, table as u32);
    put4(&mut image, 84, length as u32);
    put4(&mut image, 88, data as u32);
    put4(&mut image, 92, clusters);
    put4(&mut image, 100, 0x8765_4321);
    put2(&mut image, 104, 0x100);
    image[108] = 9;
    image[109] = each.trailing_zeros() as u8;
    image[110] = 1;
    put2(&mut image, 510, 0xaa55);
    let map = (clusters as usize).div_ceil(8);
    let case = packed(&letters());
    let sizes = [map, case.len(), 1].map(|size| size.div_ceil(cluster));
    let firsts = [2, 2 + sizes[0], 2 + sizes[0] + sizes[1]];
    let used = sizes.iter().sum::<usize>();
    put4(&mut image, 96, firsts[2] as u32);
    let table = table * 512;
    put4(&mut image, table, 0xffff_fff8);
    put4(&mut image, table + 4, u32::MAX);
    for (first, size) in firsts.into_iter().zip(sizes) {
        for n in first..first + size {
            let next = if n + 1 == first + size {
                u32::MAX
            } else {
                n as u32 + 1
            };
            put4(&mut image, table + n * 4, next);
        }
    }
    let at = |n: usize| data * 512 + (n - 2) * cluster;
    for n in 0..used {
        image[at(2) + n / 8] |= 1 << (n % 8);
    }
    put(&mut image, at(firsts[1]), &case);
    let root = at(firsts[2]);
    image[root] = 0x81;
    put4(&mut image, root + 20, 2);
    put4(&mut image, root + 24, map as u32);
    image[root + 32] = 0x82;
    put4(&mut image, root + 32 + 4, turned(case.iter().copied()));
    put4(&mut image, root + 32 + 20, firsts[1] as u32);
    put4(&mut image, root + 32 + 24, case.len() as u32);
    sums_ex(&mut image);
    image
}

/// Each format, with clusters of several sizes; the last has sectors beyond
/// its end that make no whole block.
const KINDS: [(Format, u32, u8, usize); 9] = [
    (Format::Twelve, 2000, 1, 0),
    (Format::Twelve, 300, 8, 3),
    (Format::Sixteen, 5000, 1, 0),
    (Format::Sixteen, 4085, 4, 1),
    (Format::ThirtyTwo, 65_525, 1, 0),
    (Format::ThirtyTwo, 66_000, 2, 5),
    (Format::Ex, 3000, 1, 0),
    (Format::Ex, 1000, 8, 2),
    (Format::Ex, 60, 64, 7),
];

/// What `capsa-fat` lets one do, whichever format it is.
enum Other {
    Old(Box<capsa_fat::Volume<Vec<u8>>>),
    Ex(Box<ExVolume<Lent>>, Bytes),
}

/// A disk that can still be looked at when a volume has it.
struct Lent(Bytes);

impl BlockDev for Lent {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> capsa_fat::Result<()> {
        self.0.borrow_mut().read_at(off, buf)
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> capsa_fat::Result<()> {
        self.0.borrow_mut().write_at(off, buf)
    }

    fn len(&self) -> u64 {
        self.0.borrow().len() as u64
    }
}

impl Other {
    fn on(bytes: &[u8]) -> Other {
        if &bytes[3..11] == b"EXFAT   " {
            let all = Rc::new(RefCell::new(bytes.to_vec()));
            let volume = ExVolume::open(Lent(Rc::clone(&all))).unwrap();
            Other::Ex(Box::new(volume), all)
        } else {
            Other::Old(Box::new(capsa_fat::Volume::open(bytes.to_vec()).unwrap()))
        }
    }

    fn done(self, bytes: &mut Vec<u8>) {
        match self {
            Other::Old(mut volume) => {
                volume.sync().unwrap();
                *bytes = (*volume).into_inner();
            }
            Other::Ex(mut volume, all) => {
                volume.sync().unwrap();
                *bytes = all.take();
            }
        }
    }

    fn makes(&mut self, directory: &str, name: &str, is_directory: bool, now: i64) -> bool {
        match self {
            Other::Old(volume) => {
                let at = old_directory(volume, directory);
                volume.create(at, name, is_directory, now).is_ok()
            }
            Other::Ex(volume, _) => {
                let at = match volume.resolve(directory).unwrap() {
                    Some(entry) => entry.as_dir().unwrap(),
                    None => volume.root(),
                };
                volume.create(at, name, is_directory, now).is_ok()
            }
        }
    }

    fn writes(&mut self, path: &str, at: u64, bytes: &[u8], now: i64) -> bool {
        match self {
            Other::Old(volume) => {
                let mut entry = volume.resolve(path).unwrap().unwrap();
                volume.write(&mut entry, at, bytes, now).ok() == Some(bytes.len())
            }
            Other::Ex(volume, _) => {
                let mut entry = volume.resolve(path).unwrap().unwrap();
                volume.write(&mut entry, at, bytes, now).ok() == Some(bytes.len())
            }
        }
    }

    fn removes(&mut self, path: &str) {
        match self {
            Other::Old(volume) => {
                let entry = volume.resolve(path).unwrap().unwrap();
                volume.unlink(&entry).unwrap();
            }
            Other::Ex(volume, _) => {
                let entry = volume.resolve(path).unwrap().unwrap();
                volume.unlink(&entry).unwrap();
            }
        }
    }

    /// Everything, as [`Reader::tree`] has it.
    fn tree(&mut self) -> BTreeMap<String, (u64, Option<Vec<u8>>)> {
        let mut all = BTreeMap::new();
        let mut open = vec![String::new()];
        while let Some(path) = open.pop() {
            let found: Vec<(String, i64, Option<Vec<u8>>)> = match self {
                Other::Old(volume) => {
                    let at = old_directory(volume, &path);
                    let entries = volume.read_dir(at).unwrap();
                    let each = entries.into_iter().map(|entry| {
                        let mut bytes = vec![0; entry.size as usize];
                        let mut at = 0;
                        while !entry.is_dir() && at < bytes.len() {
                            at += volume.read(&entry, at as u64, &mut bytes[at..]).unwrap();
                        }
                        let content = (!entry.is_dir()).then_some(bytes);
                        (entry.name, entry.mtime, content)
                    });
                    each.collect()
                }
                Other::Ex(volume, _) => {
                    let at = match volume.resolve(&path).unwrap() {
                        Some(entry) => entry.as_dir().unwrap(),
                        None => volume.root(),
                    };
                    let entries = volume.read_dir(at).unwrap();
                    let each = entries.into_iter().map(|entry| {
                        let is_directory = entry.is_dir();
                        let size = if is_directory { 0 } else { entry.len };
                        let mut bytes = vec![0; size as usize];
                        let mut at = 0;
                        while at < bytes.len() {
                            at += volume.read(&entry, at as u64, &mut bytes[at..]).unwrap();
                        }
                        let content = (!is_directory).then_some(bytes);
                        (entry.name, entry.mtime, content)
                    });
                    each.collect()
                }
            };
            for (name, changed, content) in found {
                let path = format!("{path}/{name}");
                if content.is_none() {
                    open.push(path.clone());
                }
                let changed = changed as u64 * 1_000_000_000;
                assert!(all.insert(path, (changed, content)).is_none());
            }
        }
        all
    }
}

fn old_directory(volume: &mut capsa_fat::Volume<Vec<u8>>, path: &str) -> DirRef {
    match volume.resolve(path).unwrap() {
        Some(entry) => volume.dir_of(&entry).unwrap(),
        None => volume.root(),
    }
}

fn shared(bytes: Vec<u8>) -> Bytes {
    Rc::new(RefCell::new(bytes))
}

const NAMES: [&str; 12] = [
    "A.TXT",
    "readme",
    "Photo of a cat.jpeg",
    "żółć i gęś.txt",
    "日本語のとても長い名前のファイル.dat",
    "x",
    "exactly thirte",
    "exactlythirte",
    "UPPER.low",
    "ends with.many.dots.tar.gz",
    "😀 smile",
    "ÀÉÎ",
];

/// A volume with files in directories, written a little here and a little
/// there, so that their chains go to and fro; and the files.
fn filled(
    (format, clusters, each, more): (Format, u32, u8, usize),
    seed: u64,
) -> (Vec<u8>, BTreeMap<String, Vec<u8>>, Vec<String>) {
    let mut random = Random(seed);
    let mut bytes = volume(format, clusters, each, more);
    let mut other = Other::on(&bytes);
    let mut directories = vec![String::new()];
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let start = 1_700_000_000i64;
    let room = u64::from(clusters) * u64::from(each) * 512 / 3;
    let mut used = 0;
    for round in 0..160 {
        let now = start + 2 * round * 977;
        let directory = directories[random.below(directories.len() as u64) as usize].clone();
        let name = NAMES[random.below(12) as usize];
        let name = format!("{}{name}", random.below(9));
        let path = format!("{directory}/{name}");
        let known = files.contains_key(&path) || directories.contains(&path);
        match random.below(8) {
            0 if !known && directories.len() < 6 => {
                assert!(other.makes(&directory, &name, true, now));
                directories.push(path);
            }
            1 if files.contains_key(&path) => {
                other.removes(&path);
                files.remove(&path);
            }
            2..=3 if !known && files.len() < 40 && used < room => {
                if other.makes(&directory, &name, false, now) {
                    files.insert(path, Vec::new());
                }
            }
            _ if !files.is_empty() && used < room => {
                let which = random.below(files.len() as u64) as usize;
                let (path, content) = files.iter_mut().nth(which).unwrap();
                let count = random.below(3 * 512 * u64::from(each)) as usize;
                let more = random.bytes(count);
                let at = random.below(content.len() as u64 + 1) as usize;
                assert!(other.writes(path, at as u64, &more, now), "{path}");
                content.resize(content.len().max(at + count), 0);
                content[at..at + count].copy_from_slice(&more);
                used += count as u64;
            }
            _ => {}
        }
    }
    other.done(&mut bytes);
    (bytes, files, directories)
}

#[test]
fn what_another_wrote_is_read() {
    for (n, kind) in KINDS.into_iter().enumerate() {
        for seed in 1..=3 {
            let (bytes, files, directories) = filled(kind, seed * 77 + n as u64);
            assert!(
                files.len() > 3 && directories.len() > 1,
                "{kind:?} {} {}",
                files.len(),
                directories.len()
            );
            let second = Other::on(&bytes).tree();
            let mut reader = reads(&shared(bytes));
            let tree = reader.tree();
            assert_eq!(tree.len(), files.len() + directories.len() - 1, "{kind:?}");
            for (path, content) in &files {
                assert!(tree[path].1.as_ref() == Some(content), "{kind:?} {path}");
            }
            for path in &directories[1..] {
                assert!(tree[path].1.is_none(), "{kind:?} {path}");
            }
            for (path, is) in &tree {
                assert!(
                    second.get(path) == Some(is),
                    "{kind:?} {path} {} {:?}",
                    is.0,
                    second.get(path).map(|is| is.0)
                );
            }
            assert_eq!(tree.len(), second.len());
            // From any place, and with another case.
            let mut random = Random(seed);
            for (path, content) in &files {
                let node = reader.at(&path.to_uppercase()).unwrap();
                for _ in 0..4 {
                    let from = random.below(content.len() as u64 + 1);
                    if from == content.len() as u64 {
                        continue;
                    }
                    let Run::Bytes(run) = reader.fat.read(&node, from).unwrap() else {
                        panic!("{kind:?} {path}")
                    };
                    assert!(!run.is_empty());
                    assert!(content[from as usize..].starts_with(run), "{kind:?} {path}");
                }
            }
        }
    }
}

#[test]
fn a_name_that_is_not_there_is_not_found() {
    let mut bytes = volume(Format::Twelve, 300, 1, 0);
    let mut other = Other::on(&bytes);
    assert!(other.makes("", "one", false, 0) && other.makes("", "Two of them", true, 0));
    other.done(&mut bytes);
    let mut reader = reads(&shared(bytes));
    for path in [
        "on",
        "onee",
        "two",
        "Two of them/one",
        "\u{fffd}",
        "TWOOFT~1",
    ] {
        assert_eq!(reader.at(path).err(), Some(Wrong::Nothing), "{path}");
    }
    let root = reader.fat.root().unwrap();
    assert_eq!(reader.fat.child(&root, b"\xff"), Err(Wrong::Nothing));
    let file = reader.at("ONE").unwrap();
    assert_eq!(reader.fat.child(&file, b"a"), Err(Wrong::NotThat));
    assert_eq!(
        reader.fat.list(&file, &mut [0; 2], |_| true),
        Err(Wrong::NotThat)
    );
    let directory = reader.at("two OF them").unwrap();
    assert_eq!(reader.fat.read(&directory, 0), Err(Wrong::NotThat));
    assert_eq!(reader.names(&directory).unwrap(), Vec::<String>::new());
    let again = reader.at("Two of them").unwrap();
    assert!(reader.fat.is_same(&directory, &again));
    assert!(!reader.fat.is_same(&directory, &root));
}

/// An entry of the older formats with this short name.
fn old_entry(name: &[u8; 11], says: u8, first: u32, size: u32) -> Entry {
    let mut entry = [0; 32];
    put(&mut entry, 0, name);
    entry[11] = says;
    put2(&mut entry, 20, (first >> 16) as u16);
    put2(&mut entry, 26, first as u16);
    put4(&mut entry, 28, size);
    entry
}

/// The pieces of a long name for this short one, the last one first.
fn pieces(name: &str, short: &[u8; 11]) -> Vec<Entry> {
    let mut units: Vec<u16> = name.encode_utf16().collect();
    if !units.len().is_multiple_of(13) {
        units.push(0);
    }
    units.resize(units.len().next_multiple_of(13), 0xffff);
    let all = units.chunks(13).enumerate();
    let last = units.len() / 13;
    let mut entries: Vec<Entry> = all
        .map(|(n, units)| {
            let mut entry = [0; 32];
            entry[0] = n as u8 + 1 + if n + 1 == last { 0x40 } else { 0 };
            entry[11] = 15;
            entry[13] = sum(short);
            let places = (1..11).chain(14..26).chain(28..32);
            let places: Vec<usize> = places.collect();
            let bytes = units.iter().flat_map(|unit| unit.to_le_bytes());
            for (at, byte) in places.into_iter().zip(bytes) {
                entry[at] = byte;
            }
            entry
        })
        .collect();
    entries.reverse();
    entries
}

/// The names in the first directory of a volume that has these entries
/// there.
fn listed(entries: &[Entry]) -> Vec<String> {
    let mut bytes = volume(Format::Twelve, 100, 1, 0);
    let at = 3 * 512;
    put(&mut bytes, at, entries.as_flattened());
    let mut reader = reads(&shared(bytes));
    let root = reader.fat.root().unwrap();
    reader.names(&root).unwrap()
}

#[test]
fn a_long_name_counts_only_as_a_whole() {
    let short = *b"LONGNA~1TXT";
    let long = "A long name, of three pieces.txt";
    let entry = old_entry(&short, 0x20, 0, 0);
    let good: Vec<Entry> = pieces(long, &short).into_iter().chain([entry]).collect();
    assert_eq!(good.len(), 4);
    assert_eq!(listed(&good), [long]);
    let by_short = ["LONGNA~1.TXT"];
    // One is missing, or struck out, or they are in another order.
    for n in 0..3 {
        let mut some = good.clone();
        some.remove(n);
        assert_eq!(listed(&some), by_short, "{n}");
        let mut some = good.clone();
        some[n][0] = 0xe5;
        assert_eq!(listed(&some), by_short, "{n}");
        let mut some = good.clone();
        some[n][13] ^= 1;
        assert_eq!(listed(&some), by_short, "{n}");
    }
    let mut some = good.clone();
    some.swap(1, 2);
    assert_eq!(listed(&some), by_short);
    // It is the name of something else.
    let mut some = good.clone();
    some[3] = old_entry(b"OTHER   TXT", 0x20, 0, 0);
    assert_eq!(listed(&some), ["OTHER.TXT"]);
    // Another entry is between it and what it is the name of.
    let mut some = good.clone();
    some.insert(3, old_entry(b"BETWEEN    ", 0x20, 0, 0));
    assert_eq!(listed(&some), ["BETWEEN", "LONGNA~1.TXT"]);
    // Something behind its end, a letter that is none, a half of one.
    let mut some = good.clone();
    put2(&mut some[0], 30, 0x41);
    assert_eq!(listed(&some), by_short);
    let mut some = good.clone();
    put2(&mut some[1], 3, 0xffff);
    assert_eq!(listed(&some), by_short);
    let mut some = good.clone();
    put2(&mut some[1], 3, 0xd800);
    assert_eq!(listed(&some), by_short);
    for bad in ["with/a stroke", "with\na line", "..", "."] {
        let all: Vec<Entry> = pieces(bad, &short).into_iter().chain([entry]).collect();
        assert_eq!(listed(&all), by_short, "{bad:?}");
    }
    // As long as can be, and more than that.
    for (count, wanted) in [(255, 255), (256, 12)] {
        let long = "n".repeat(count);
        let all: Vec<Entry> = pieces(&long, &short).into_iter().chain([entry]).collect();
        assert_eq!(listed(&all)[0].len(), wanted, "{count}");
    }
    // Too long in UTF-8.
    let long = "語".repeat(86);
    let all: Vec<Entry> = pieces(&long, &short).into_iter().chain([entry]).collect();
    assert_eq!(listed(&all), by_short);
    // A number of pieces that there can't be.
    let mut some = good;
    some[0][0] = 0x40 | 31;
    assert_eq!(listed(&some), by_short);
    some[0][0] = 0x40;
    assert_eq!(listed(&some), by_short);
}

#[test]
fn a_short_name_is_read_as_it_was_meant() {
    let text = |name: &[u8; 11], small| {
        let units = of_short(name, small);
        String::from_utf16(units.all()).unwrap()
    };
    for (name, small, wanted) in [
        (b"README  TXT", 0, "README.TXT"),
        (b"README  TXT", 8, "readme.TXT"),
        (b"README  TXT", 16, "README.txt"),
        (b"README  TXT", 24, "readme.txt"),
        (b"README     ", 24, "readme"),
        (b"A B     C  ", 0, "A B.C"),
        (b"\x05BC        ", 0, "\u{3c3}BC"),
        (b"\x80\x8e\xff  a  \xe1  ", 0, "ÇÄ\u{a0}  a.ß"),
        (b"\x9a       TXT", 8, "Ü.TXT"),
    ] {
        assert_eq!(text(name, small), wanted);
    }
    // Turned right by one bit, and the next letter added to it.
    for name in [*b"README  TXT", [0xff; 11], [0; 11]] {
        let wanted = name.iter().fold(0u32, |sum, letter| {
            (sum / 2 + sum % 2 * 128 + u32::from(*letter)) % 256
        });
        assert_eq!(u32::from(sum(&name)), wanted);
    }
    // What isn't a file: struck out, the volume's own name, the ways to
    // itself and up; and nothing behind the end.
    let entries = [
        old_entry(b"\xe5NE        ", 0x20, 0, 0),
        old_entry(b"VOLUME     ", 8, 0, 0),
        old_entry(b".          ", 16, 0, 0),
        old_entry(b"..         ", 16, 0, 0),
        old_entry(b"THIS       ", 0x20, 0, 0),
        old_entry(b"SL/SH      ", 0x20, 0, 0),
        old_entry(b"           ", 0x20, 0, 0),
        old_entry(b"THAT       ", 0x20, 0, 0),
        [0; 32],
        old_entry(b"BEHIND     ", 0x20, 0, 0),
    ];
    assert_eq!(listed(&entries), ["THIS", "THAT"]);
}

#[test]
fn names_that_can_not_be_used_are_told_of_once() {
    let good = old_entry(b"THIS       ", 0x20, 0, 0);
    for (name, says) in [(b"THAT       ", false), (b"SL/SH      ", true)] {
        let entries = [good, old_entry(name, 0x20, 0, 0)];
        let mut bytes = volume(Format::Twelve, 100, 1, 0);
        put(&mut bytes, 3 * 512, entries.as_flattened());
        let mut reader = reads(&shared(bytes));
        let root = reader.fat.root().unwrap();
        for look in 0..2 {
            reader.names(&root).unwrap();
            let note = reader.fat.notes();
            assert_eq!(note.is_some(), says && look == 0, "{name:?}");
        }
    }
}

#[test]
fn letters_differ_in_case_alone() {
    let like = |one: &str, other: &str, case: &Case<'_>| {
        let of = |name: &str| Units::of(name.as_bytes()).unwrap();
        of(one).is_like(&of(other), case)
    };
    let own = &Case::Own;
    assert!(like("Photo", "pHOTO", own) && like("żółć", "ŻÓŁĆ", own));
    assert!(!like("Photo", "Photos", own) && !like("a", "b", own));
    // This has two for one, and these two are not one's.
    assert!(!like("ß", "SS", own) && !like("😀", "😁", own));
    let mut table: Vec<u16> = (0..=u16::MAX).collect();
    table[usize::from(b'a')] = b'b'.into();
    let volume = &Case::Volume(&table);
    assert!(like("a", "b", volume) && !like("x", "X", volume));
    assert!(Units::of("n".repeat(256).as_bytes()).is_none());
    assert!(Units::of(b"\xc3").is_none());
}

#[test]
fn a_volumes_own_table_of_case_is_taken_if_it_is_right() {
    let mut bytes = volume(Format::Ex, 500, 1, 0);
    let mut other = Other::on(&bytes);
    assert!(other.makes("", "bird", false, 0));
    other.done(&mut bytes);
    let places = ex_places(&bytes);
    let finds = |bytes: &[u8]| {
        let mut reader = reads(&shared(bytes.to_vec()));
        ["bird", "BIRD", "qird"].map(|name| reader.at(name).is_ok())
    };
    assert_eq!(finds(&bytes), [true, true, false]);
    // On this volume a q is a small b, and nothing else has another case.
    let with = |sum: u32, table: &[u8]| {
        let mut bytes = bytes.clone();
        put(&mut bytes, places.case, table);
        put4(&mut bytes, places.root + 32 + 4, sum);
        put4(&mut bytes, places.root + 32 + 24, table.len() as u32);
        bytes
    };
    let mut letters: Vec<u16> = (0..=u16::MAX).collect();
    letters[usize::from(b'q')] = b'b'.into();
    let table = packed(&letters);
    let sum = turned(table.iter().copied());
    assert_eq!(finds(&with(sum, &table)), [true, false, true]);
    assert_eq!(finds(&with(sum ^ 1, &table)), [true, true, false]);
    // The last letters are not said: they are as they are.
    let few = &table[..table.len() - 4];
    let sum = turned(few.iter().copied());
    assert_eq!(finds(&with(sum, few)), [true, false, true]);
    // More letters than there are, or half of one.
    let many: Vec<u8> = [&table[..], &[1, 0]].concat();
    let sum = turned(many.iter().copied());
    assert_eq!(finds(&with(sum, &many)), [true, true, false]);
    let half = &table[..table.len() - 1];
    let sum = turned(half.iter().copied());
    assert_eq!(finds(&with(sum, half)), [true, true, false]);
    // It leads nowhere, or there is none.
    let mut none = bytes.clone();
    put4(&mut none, places.root + 32 + 20, 0);
    assert_eq!(finds(&none), [true, true, false]);
    none[places.root + 32] = 2;
    assert_eq!(finds(&none), [true, true, false]);
}

/// A set of entries for a file in exFAT.
fn set(name: &str, flat: bool, first: u32, written: u64, size: u64) -> Vec<Entry> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut set = vec![[0u8; 32]; 2 + units.len().div_ceil(15)];
    set[0][0] = 0x85;
    set[0][1] = set.len() as u8 - 1;
    set[0][4] = 0x20;
    set[1][0] = 0xc0;
    set[1][1] = 1 | u8::from(flat) << 1;
    set[1][3] = units.len() as u8;
    put(&mut set[1], 8, &written.to_le_bytes());
    put4(&mut set[1], 20, first);
    put(&mut set[1], 24, &size.to_le_bytes());
    for (n, units) in units.chunks(15).enumerate() {
        set[2 + n][0] = 0xc1;
        for (at, unit) in units.iter().enumerate() {
            put2(&mut set[2 + n], 2 + at * 2, *unit);
        }
    }
    let sum = set_sum(&set);
    assert_eq!(
        sum,
        capsa_fat::exfat::entry_set_checksum(set.as_flattened())
    );
    put2(&mut set[0], 2, sum);
    set
}

#[test]
fn a_file_in_one_piece_needs_no_chain_and_ends_in_noughts() {
    let mut bytes = volume(Format::Ex, 500, 2, 0);
    let places = ex_places(&bytes);
    let mut random = Random(9);
    // From cluster 100 on, five clusters, of which three and a half were
    // written. The table says nothing of them.
    let content = random.bytes(5 * 1024);
    put(&mut bytes, places.data + 98 * 1024, &content);
    let sets = [
        set("flat", true, 100, 3584, 5000),
        set("empty", true, 0, 0, 0),
        set("nothing written", true, 100, 0, 70_000),
        // Says that more is written than there is.
        set("more", true, 100, 9000, 5000),
        set("beyond", true, 500, 2048, 2048),
        set("too long", true, 498, 9000, 9000),
        set("no chain", false, 100, 3584, 5000),
    ];
    put(&mut bytes, places.root + 64, sets.concat().as_flattened());
    let mut reader = reads(&shared(bytes));
    let node = reader.at("flat").unwrap();
    let mut wanted = content[..5000].to_vec();
    wanted[3584..].fill(0);
    assert!(reader.content(&node).unwrap() == wanted);
    assert_eq!(reader.fat.read(&node, 3584), Ok(Run::Noughts(5000 - 3584)));
    let node = reader.at("empty").unwrap();
    assert_eq!(reader.content(&node).unwrap(), []);
    let node = reader.at("nothing written").unwrap();
    assert!(reader.content(&node).unwrap() == vec![0; 70_000]);
    let node = reader.at("more").unwrap();
    assert!(reader.content(&node).unwrap() == content[..5000]);
    // The last two clusters are there, but not what is behind them.
    let node = reader.at("too long").unwrap();
    assert!(matches!(reader.fat.read(&node, 0), Ok(Run::Bytes(run)) if run.len() == 4096));
    for (name, from) in [("too long", 4096), ("no chain", 1024)] {
        let node = reader.at(name).unwrap();
        let read = reader.fat.read(&node, from);
        assert!(matches!(read, Err(Wrong::Damaged(_))), "{name} {read:?}");
    }
    let node = reader.at("beyond").unwrap();
    assert!(matches!(reader.fat.read(&node, 0), Ok(Run::Bytes(_))));
}

#[test]
fn a_set_that_is_not_whole_is_no_file() {
    let base = volume(Format::Ex, 200, 1, 0);
    let at = ex_places(&base).root + 64;
    let good = set("a name with more than fifteen", true, 9, 1, 1);
    let next = set("next", true, 9, 1, 1);
    let listed = |set: &[Entry]| {
        let mut bytes = base.clone();
        put(&mut bytes, at, set.as_flattened());
        put(&mut bytes, at + set.len() * 32, next.as_flattened());
        let mut reader = reads(&shared(bytes));
        let root = reader.fat.root().unwrap();
        reader.names(&root).unwrap()
    };
    assert_eq!(listed(&good), ["a name with more than fifteen", "next"]);
    // Any bit of it, but those that say that it is there or how long.
    for entry in 0..4 {
        for byte in 0..32 {
            let mut bad = good.clone();
            bad[entry][byte] ^= 4;
            assert_eq!(listed(&bad), ["next"], "{entry} {byte}");
        }
    }
    // Sums that are right over what is wrong.
    let summed = |mut set: Vec<Entry>| {
        let sum = set_sum(&set);
        put2(&mut set[0], 2, sum);
        listed(&set)
    };
    let mut bad = good.clone();
    bad[1][3] = 0;
    assert_eq!(summed(bad), ["next"]);
    let mut bad = good.clone();
    bad[1][3] = 31;
    assert_eq!(summed(bad), ["next"]);
    let mut bad = good.clone();
    bad[1][0] = 0xc1;
    assert_eq!(summed(bad), ["next"]);
    let mut bad = good.clone();
    bad[3][0] = 0x41;
    assert_eq!(summed(bad), ["next"]);
    let mut bad = good.clone();
    put2(&mut bad[2], 4, b'/'.into());
    assert_eq!(summed(bad), ["next"]);
    // Something of a maker's own behind the name is no harm.
    let mut more = good;
    more[0][1] += 1;
    more.push([0xe0; 32]);
    assert_eq!(summed(more), ["a name with more than fifteen", "next"]);
}

#[test]
fn a_chain_in_a_circle_ends() {
    for kind in [
        (Format::Twelve, 100, 1, 0),
        (Format::Sixteen, 4100, 1, 0),
        (Format::ThirtyTwo, 65_600, 1, 0),
        (Format::Ex, 100, 1, 0),
    ] {
        let mut bytes = volume(kind.0, kind.1, kind.2, 0);
        let mut other = Other::on(&bytes);
        assert!(other.makes("", "file", false, 0) && other.makes("", "inner", true, 0));
        assert!(other.writes("/file", 0, &[7; 3000], 0));
        for n in 0..14 {
            assert!(other.makes("/inner", &format!("{n}"), false, 0));
        }
        other.done(&mut bytes);
        let mut block = [0; 512];
        block.copy_from_slice(&bytes[..512]);
        let layout = if kind.0 == Format::Ex {
            Layout::of_ex(&block, bytes.len() as u64).unwrap()
        } else {
            Layout::of_fat(&block, bytes.len() as u64).unwrap()
        };
        assert_eq!(layout.format, kind.0);
        // Every cluster is followed by itself, or by one that is not there,
        // or is free.
        for value in [None, Some(1), Some(kind.1 + 2), Some(0)] {
            let mut bytes = bytes.clone();
            for cluster in 2..kind.1 + 2 {
                sets(&mut bytes, &layout, cluster, value.unwrap_or(cluster));
            }
            if kind.0 == Format::Ex {
                // Its first cluster has to be read as long as it goes on.
                sums_ex(&mut bytes);
            }
            let mut reader = reads(&shared(bytes));
            let file = reader.at("file").unwrap();
            let read = reader.content(&file);
            let flat = kind.0 == Format::Ex;
            match value {
                None => assert_eq!(read.unwrap(), [7; 3000]),
                _ if flat => {}
                Some(_) => assert!(matches!(read, Err(Wrong::Damaged(_))), "{kind:?} {read:?}"),
            }
            let inner = reader.at("inner").unwrap();
            let mut from = [0; 2];
            reader.fat.begins(ENOUGH);
            let mut names = 0u32;
            let list = reader.fat.list(&inner, &mut from, |_| {
                names += 1;
                names < 200_000
            });
            // A set in exFAT has at least three entries.
            assert!(names <= 65_536, "{kind:?} {value:?} {names} {list:?}");
        }
    }
}

/// Have the table say that this follows.
fn sets(bytes: &mut [u8], layout: &Layout, cluster: u32, value: u32) {
    let (table, n) = (layout.table as usize, cluster as usize);
    match layout.format {
        Format::Twelve => {
            let at = table + n + n / 2;
            let old = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let value = value as u16 & 0xfff;
            let new = if n % 2 == 0 {
                old & 0xf000 | value
            } else {
                old & 0xf | value << 4
            };
            put2(bytes, at, new);
        }
        Format::Sixteen => put2(bytes, table + n * 2, value as u16),
        _ => put4(bytes, table + n * 4, value),
    }
}

#[test]
fn the_table_says_what_follows() {
    for format in [
        Format::Twelve,
        Format::Sixteen,
        Format::ThirtyTwo,
        Format::Ex,
    ] {
        let clusters = match format {
            Format::Twelve => 3000,
            Format::Sixteen => 5000,
            Format::ThirtyTwo => 65_600,
            Format::Ex => 4000,
        };
        let mut bytes = volume(format, clusters, 1, 0);
        let block: [u8; 512] = bytes[..512].try_into().unwrap();
        let size = bytes.len() as u64;
        let layout = match format {
            Format::Ex => Layout::of_ex(&block, size).unwrap(),
            _ => Layout::of_fat(&block, size).unwrap(),
        };
        let last = clusters + 1;
        // Some values around where a block of the table ends.
        let (end, bad) = match format {
            Format::Twelve => (0xff8, 0xff7),
            Format::Sixteen => (0xfff8, 0xfff7),
            Format::ThirtyTwo => (0x0fff_fff8, 0x0fff_fff7),
            Format::Ex => (0xffff_fff8, 0xffff_fff7),
        };
        let mut wanted = BTreeMap::new();
        for (n, cluster) in [2, 3, 340, 341, 342, 1023, 1024, 2047, 2048, 2730, last]
            .into_iter()
            .enumerate()
        {
            let all = [
                (last, Next::Is(last)),
                (end, Next::End),
                (0, Next::Free),
                (1, Next::Odd),
                (last + 1, Next::Odd),
                (bad, Next::Odd),
                (2, Next::Is(2)),
                (end | 7, Next::End),
            ];
            for (more, (value, next)) in all.into_iter().enumerate() {
                if more == n % 8 {
                    sets(&mut bytes, &layout, cluster, value);
                    wanted.insert(cluster, next);
                }
            }
        }
        if format == Format::ThirtyTwo {
            // Four bits are not the table's.
            let at = layout.table as usize + 2 * 4 + 3;
            bytes[at] |= 0xf0;
        }
        let stick = Stick {
            bytes: shared(bytes),
            memory: RefCell::new(vec![0; 4096]),
            epoch: Rc::new(Cell::new(1)),
            seen: Cell::new(1),
            log: Rc::default(),
            writes: false,
            written: Rc::default(),
        };
        let mut blocks = Blocks::new(stick, room(Held::NONE, 4));
        blocks.begins(ENOUGH);
        for (cluster, wanted) in wanted {
            let found = next(&mut blocks, &layout, cluster).unwrap();
            assert_eq!(found, wanted, "{format:?} {cluster}");
        }
        for cluster in [0, 1, last + 1, u32::MAX] {
            assert_eq!(next(&mut blocks, &layout, cluster), Ok(Next::Odd));
        }
    }
}

/// A FAT32 volume with one file that has all other clusters, one after the
/// other from the end to the beginning.
fn backwards() -> (Vec<u8>, u32) {
    let count = 200_000u32;
    let mut bytes = volume(Format::ThirtyTwo, count + 1, 1, 0);
    let block: [u8; 512] = bytes[..512].try_into().unwrap();
    let layout = Layout::of_fat(&block, bytes.len() as u64).unwrap();
    for n in 0..count {
        // The clusters are 3 to count + 2, and every one has its number.
        let cluster = count + 2 - n;
        let next = if cluster == 3 {
            0x0fff_ffff
        } else {
            cluster - 1
        };
        sets(&mut bytes, &layout, cluster, next);
        let at = layout.at(cluster).unwrap() as usize;
        put4(&mut bytes, at, n);
    }
    let Root::Chain(2) = layout.root else {
        panic!("{layout:?}")
    };
    let entry = old_entry(b"FILE       ", 0x20, count + 2, count * 512);
    let at = layout.at(2).unwrap() as usize;
    put(&mut bytes, at, &entry);
    (bytes, count)
}

#[test]
fn whoever_goes_on_reading_does_not_begin_at_the_beginning() {
    let (bytes, count) = backwards();
    let mut reader = reads(&shared(bytes));
    let file = reader.at("file").unwrap();
    let said = |reader: &mut Reader, n: u32| {
        let Run::Bytes(run) = reader.fat.read(&file, u64::from(n) * 512)? else {
            panic!("{n}")
        };
        Ok::<_, Wrong>(u32::from_le_bytes(run[..4].try_into().unwrap()))
    };
    // To the end it takes a read for each block of the table, 1024 each.
    reader.fat.begins(ENOUGH);
    reader.log.borrow_mut().clear();
    assert_eq!(said(&mut reader, count - 1), Ok(count - 1));
    let first = reader.log.borrow().len();
    assert!((190..=200).contains(&first), "{first}");
    // Now two read, one from the middle on, and one from the beginning.
    // The first time each has to go there; then it is a step.
    assert_eq!(said(&mut reader, 100_000), Ok(100_000));
    for n in 1..400 {
        reader.log.borrow_mut().clear();
        reader.fat.begins(Allowed {
            reads: 4,
            until: u64::MAX,
        });
        assert_eq!(said(&mut reader, 100_000 + n), Ok(100_000 + n));
        assert_eq!(said(&mut reader, n - 1), Ok(n - 1));
    }
    // Who may not do it in one call gets there in some.
    reader.epoch.set(2);
    let mut calls = 0;
    loop {
        reader.fat.begins(Allowed {
            reads: 40,
            until: u64::MAX,
        });
        calls += 1;
        match said(&mut reader, 150_000) {
            Ok(n) => break assert_eq!(n, 150_000),
            Err(wrong) => assert_eq!(wrong, Wrong::TooMuch),
        }
    }
    assert!((4..=6).contains(&calls), "{calls}");
}

#[test]
fn places_are_kept_for_many_chains() {
    let (bytes, count) = backwards();
    let layout = Layout::of_fat(bytes[..512].try_into().unwrap(), bytes.len() as u64).unwrap();
    let log = Rc::<RefCell<Vec<_>>>::default();
    let stick = Stick {
        bytes: shared(bytes),
        memory: RefCell::new(vec![0; 4096]),
        epoch: Rc::new(Cell::new(1)),
        seen: Cell::new(1),
        log: Rc::clone(&log),
        writes: false,
        written: Rc::default(),
    };
    let mut blocks = Blocks::new(stick, room(Held::NONE, 2));
    let mut places = Places::NONE;
    // Chains that begin within the one, each 2000 clusters further on.
    let chain = |n: u32| Chain {
        first: count + 2 - n * 2000,
        flat: false,
    };
    let mut find = |n: u32, steps: u32| {
        blocks.begins(ENOUGH);
        let found = places.find(&mut blocks, &layout, chain(n), steps);
        assert_eq!(found, Ok(Some(chain(n).first - steps)));
    };
    for n in 0..60 {
        find(n, 20_000);
    }
    log.borrow_mut().clear();
    for n in 0..60 {
        find(n, 20_001);
    }
    let again = log.borrow().len();
    assert!(again <= 60, "{again}");
    // The end of a chain, and what is behind it.
    let mut find = |steps: u32| {
        blocks.begins(ENOUGH);
        places.find(&mut blocks, &layout, chain(99), steps)
    };
    assert_eq!(find(1999), Ok(Some(3)));
    assert_eq!(find(2000), Ok(None));
    let nowhere = Chain {
        first: 1,
        flat: false,
    };
    let found = places.find(&mut blocks, &layout, nowhere, 0);
    assert!(matches!(found, Err(Wrong::Damaged(_))));
}

#[test]
fn a_file_in_one_piece_is_read_in_large_ones() {
    for kind in [KINDS[1], KINDS[5], KINDS[7]] {
        let mut bytes = volume(kind.0, kind.1, kind.2, kind.3);
        let mut other = Other::on(&bytes);
        let content = Random(3).bytes(300_000);
        assert!(other.makes("", "file", false, 0));
        assert!(other.writes("/file", 0, &content, 0));
        other.done(&mut bytes);
        let mut reader = reads(&shared(bytes));
        let file = reader.at("file").unwrap();
        reader.log.borrow_mut().clear();
        assert!(reader.content(&file).unwrap() == content);
        // Five for the content, and what the table takes.
        let count = reader.log.borrow().len();
        assert!(count <= 9, "{kind:?} {count}");
    }
}

#[test]
fn a_driver_that_starts_again_and_a_disk_that_is_another_one() {
    let (bytes, files, _) = filled(KINDS[3], 5);
    let bytes = shared(bytes);
    let mut reader = reads(&bytes);
    let (path, content) = files.iter().max_by_key(|(_, bytes)| bytes.len()).unwrap();
    let node = reader.at(path).unwrap();
    assert!(reader.content(&node).unwrap() == *content);
    // The driver asks its disk again when it is asked, so it is told by the
    // next call of which it is not known what was before it.
    reader.epoch.set(2);
    assert!(reader.content(&node).unwrap() == *content);
    // Another disk of the same size: its files are its own.
    let (other, ..) = filled((Format::Sixteen, 4085, 4, 1), 6);
    *bytes.borrow_mut() = other;
    put4(&mut bytes.borrow_mut(), 39, 77);
    reader.epoch.set(3);
    reader.fat.begins(ENOUGH);
    let read = reader.fat.read(&node, 0);
    assert!(matches!(read, Err(Wrong::Damaged(_))), "{read:?}");
    assert!(!reader.tree().is_empty());
}

#[test]
fn a_first_sector_with_anything_wrong_is_no_volume() {
    // Two bytes of every place have some values that are at the edge. What
    // comes out is a layout within the disk, or none.
    let mut random = Random(4);
    for (format, clusters, each, more) in KINDS {
        let base = volume(format, clusters, each, more);
        let disk = base.len() as u64;
        let mut taken = 0;
        for at in 0..511 {
            for value in [
                0, 1, 2, 0x7f, 0x80, 0xff, 0x100, 0xfff, 0x7fff, 0x8000, 0xffff,
            ] {
                let mut block: [u8; 512] = base[..512].try_into().unwrap();
                put2(&mut block, at, value);
                if random.below(3) == 0 {
                    put4(
                        &mut block,
                        random.below(128) as usize * 4,
                        random.next() as u32,
                    );
                }
                let layout = if format == Format::Ex {
                    Layout::of_ex(&block, disk)
                } else {
                    Layout::of_fat(&block, disk)
                };
                let Ok(layout) = layout else { continue };
                taken += 1;
                let last = layout.at(layout.clusters + 1).unwrap();
                assert!(last + layout.cluster <= disk);
                assert_eq!(layout.at(layout.clusters + 2), None);
                let bits = match layout.format {
                    Format::Twelve => 12,
                    Format::Sixteen => 16,
                    _ => 32,
                };
                let table = (u64::from(layout.clusters) + 2) * bits;
                assert!(layout.table >= 512);
                assert!(layout.table + table.div_ceil(8) <= layout.data);
                match layout.root {
                    Root::Fixed(at, count) => {
                        assert!(count > 0 && at + u64::from(count) * 32 <= layout.data);
                    }
                    Root::Chain(first) => assert!(layout.has(first)),
                }
            }
        }
        assert!(taken > 100, "{format:?}");
    }
}

#[test]
fn each_rule_for_the_first_sector_has_a_volume_that_breaks_it() {
    let refused = |format, changes: &[(usize, u32, usize)]| {
        let (clusters, each) = match format {
            Format::ThirtyTwo => (65_600, 1),
            Format::Sixteen => (5000, 1),
            _ => (3000, 1),
        };
        let mut bytes = volume(format, clusters, each, 0);
        for (at, value, count) in changes {
            put(&mut bytes, *at, &value.to_le_bytes()[..*count]);
        }
        if format == Format::Ex {
            sums_ex(&mut bytes);
        }
        let result = reads(&shared(bytes)).fat.root();
        assert!(
            matches!(result, Ok(_) | Err(Wrong::Damaged(_))),
            "{result:?}"
        );
        result.is_err()
    };
    let old = [Format::Twelve, Format::Sixteen, Format::ThirtyTwo];
    for format in old {
        assert!(!refused(format, &[]));
        for change in [
            (510, 0, 2),
            (0, 0, 1),
            (11, 1024, 2),
            (13, 0, 1),
            (13, 3, 1),
            (14, 0, 2),
            (16, 0, 1),
            (16, 5, 1),
            (32, 0, 4),
            (32, 20, 4),
            (32, u32::MAX, 4),
        ] {
            assert!(refused(format, &[change]), "{format:?} {change:?}");
        }
    }
    for change in [(17, 0, 2), (22, 0, 2)] {
        assert!(refused(Format::Sixteen, &[change]), "{change:?}");
    }
    let wide = Format::ThirtyTwo;
    for change in [
        (17, 16, 2),
        (42, 1, 2),
        (44, 1, 4),
        (44, 65_602, 4),
        (40, 0x82, 2),
    ] {
        assert!(refused(wide, &[change]), "{change:?}");
    }
    assert!(!refused(wide, &[(40, 0x0f, 2)]) && !refused(wide, &[(44, 65_601, 4)]));
    for change in [
        (11, 1, 1),
        (63, 1, 1),
        (510, 0, 2),
        (108, 12, 1),
        (109, 17, 1),
        (109, 200, 1),
        (104, 0x200, 2),
        (110, 0, 1),
        (110, 3, 1),
        (106, 1, 2),
        (80, 23, 4),
        (84, 23, 4),
        (84, 200, 4),
        (88, 26, 4),
        (92, 0, 4),
        (92, 3001, 4),
        (72, 100, 4),
        (76, 1, 4),
        (96, 1, 4),
        (96, 3002, 4),
    ] {
        assert!(refused(Format::Ex, &[change]), "{change:?}");
    }
    assert!(!refused(Format::Ex, &[]) && !refused(Format::Ex, &[(106, 2, 2)]));
}

#[test]
fn the_table_that_is_in_use_is_read() {
    let mut bytes = volume(Format::ThirtyTwo, 65_600, 1, 0);
    let mut other = Other::on(&bytes);
    let content = Random(8).bytes(5000);
    assert!(other.makes("", "file", false, 0) && other.writes("/file", 0, &content, 0));
    other.done(&mut bytes);
    let table = u32::from_le_bytes(bytes[36..40].try_into().unwrap()) as usize * 512;
    // The first one is gone.
    bytes[33 * 512..33 * 512 + table].fill(0);
    let reads_file = |bytes: &[u8]| {
        let mut reader = reads(&shared(bytes.to_vec()));
        let file = reader.at("file")?;
        reader.content(&file)
    };
    assert!(reads_file(&bytes).is_err());
    put2(&mut bytes, 40, 0x81);
    assert!(reads_file(&bytes).unwrap() == content);
}

#[test]
fn the_second_beginning_of_an_exfat_volume_is_as_good() {
    let (mut bytes, files, _) = filled(KINDS[7], 3);
    // What changes in use is not in the sum.
    bytes[112] = 50;
    bytes[106] = 2;
    let paths = |bytes: &[u8]| {
        let mut reader = reads(&shared(bytes.to_vec()));
        reader.fat.root().map(|_| reader.tree().len())
    };
    assert!(paths(&bytes).unwrap() >= files.len());
    for at in [64, 600, 11 * 512 + 100] {
        let mut bytes = bytes.clone();
        bytes[at] ^= 1;
        assert!(paths(&bytes).unwrap() >= files.len(), "{at}");
        bytes[12 * 512 + at] ^= 1;
        assert!(matches!(paths(&bytes), Err(Wrong::Damaged(_))), "{at}");
    }
}

#[test]
fn a_disk_with_anything_on_it_is_read_without_harm() {
    // Bytes that are not in files are changed at random; each call ends
    // within what it may cost, and the disk itself panics at a read that is
    // beyond it.
    for (n, kind) in KINDS.into_iter().enumerate() {
        let (base, files, _) = filled(kind, 900 + n as u64);
        let block: [u8; 512] = base[..512].try_into().unwrap();
        let size = base.len() as u64;
        let layout = if kind.0 == Format::Ex {
            Layout::of_ex(&block, size).unwrap()
        } else {
            Layout::of_fat(&block, size).unwrap()
        };
        let mut random = Random(n as u64 + 1);
        let bytes = shared(base.clone());
        let mut reader = reads(&bytes);
        let paths: Vec<&String> = files.keys().collect();
        let mut wrong = 0;
        for round in 0..60 {
            bytes.borrow_mut().copy_from_slice(&base);
            for _ in 0..1 + random.below(40) {
                let mut bytes = bytes.borrow_mut();
                let from = [0, layout.table, layout.table, layout.data];
                let which = random.below(4) as usize;
                let length = [512, 3000, 3000, size - layout.data][which];
                let at = (from[which] + random.below(length)) as usize;
                bytes[at] = [0, 1, 0xff, 0x40, random.next() as u8][random.below(5) as usize];
            }
            if kind.0 == Format::Ex {
                sums_ex(&mut bytes.borrow_mut());
            }
            reader.epoch.set(round + 2);
            reader.fat.begins(ENOUGH);
            let Ok(root) = reader.fat.root() else {
                wrong += 1;
                continue;
            };
            let from = [random.next(), random.next()];
            for mut from in [[0; 2], from, [random.below(500), 0]] {
                reader.fat.begins(ENOUGH);
                let list = reader.fat.list(&root, &mut from, |_| true);
                assert!(list.is_err() || from == END);
            }
            for path in &paths {
                let Ok(node) = reader.at(path) else {
                    wrong += 1;
                    continue;
                };
                if reader.fat.facts(&node).kind != Kind::File {
                    continue;
                }
                let size = reader.fat.facts(&node).size;
                for from in [0, size / 2, size.saturating_sub(1), random.below(size + 1)] {
                    reader.fat.begins(ENOUGH);
                    if from < size {
                        match reader.fat.read(&node, from) {
                            Ok(Run::Bytes(run)) => assert!(!run.is_empty()),
                            Ok(Run::Noughts(count)) => assert!(count > 0),
                            Err(_) => wrong += 1,
                        }
                    }
                }
                assert!(reader.fat.reads() <= 1024);
            }
        }
        assert!(wrong > 5, "{kind:?} {wrong}");
    }
}

#[test]
fn a_time_is_what_it_says() {
    let mut random = Random(6);
    // Every day there is, one after the other from the first one on, which
    // is ten years after the time that all is counted from.
    let mut days = 3652;
    for year in 0..128u16 {
        let leap = year % 4 == 0 && year != 120;
        for (month, long) in (1..).zip([31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
            for day in 1..=long + u16::from(leap && month == 2) {
                let date = year << 9 | month << 5 | day;
                let [hour, minute, two] = [24, 60, 30].map(|end| random.below(end));
                let clock = (hour << 11 | minute << 5 | two) as u16;
                let is = (days * 86_400 + hour * 3600 + minute * 60 + two * 2) * 1_000_000_000;
                assert_eq!(time(date, clock, 0), is);
                assert_eq!(time(date, clock, 150), is + 1_500_000_000);
                days += 1;
            }
        }
    }
    assert_eq!(time(0, 77, 7), 0);
    let hour = 3600 * 1_000_000_000;
    let noon = time(0x5d21, 12 << 11, 0);
    assert_eq!(zoned(0x5d21, 12 << 11, 0, 0), noon);
    assert_eq!(zoned(0x5d21, 12 << 11, 0, 4), noon);
    // India is five and a half hours ahead, New York five behind.
    assert_eq!(zoned(0x5d21, 12 << 11, 0, 0x80 | 22), noon - hour * 11 / 2);
    assert_eq!(
        zoned(0x5d21, 12 << 11, 0, 0x80 | (128 - 20)),
        noon + hour * 5
    );
    assert_eq!(zoned(0, 0, 0, 0x80 | 22), 0);
}
