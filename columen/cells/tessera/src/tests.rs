//! Volumes that Atrium's C core has made (`volume/volume.c`), against the
//! plan they were made by and the boot loader's reader; and the same
//! volumes with something wrong.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use crate::packs::{MOST_BLOB, MOST_MANIFEST};
use crate::volume::{Node, Slot, Tessera};
use columen_files::blocks::{Blocks, Disk, Flushed, Held, Is as DiskIs, BLOCK};
use columen_files::calls::{BEGINNING, END};
use columen_files::names::is_name;
use columen_files::{Allowed, Kind, Run, Volume, Wrong};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use tessera_decode::crc::crc32;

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

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 5) as u8).collect()
    }
}

/// A directory of a test, which is gone with it.
struct Place(PathBuf);

impl Place {
    fn new() -> Place {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("columen-tessera-{}-{n}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Place(path)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The maker of volumes, built once.
fn tool() -> &'static Path {
    static TOOL: OnceLock<PathBuf> = OnceLock::new();
    TOOL.get_or_init(|| {
        // Beside this test's own program, where cargo builds.
        let here = std::env::current_exe().unwrap();
        let out = here.with_extension("volume");
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/volume/build.sh");
        let done = Command::new("sh").arg(script).arg(&out).status();
        assert!(done.unwrap().success());
        out
    })
}

/// What a file is to be.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Is {
    kind: Kind,
    runs: bool,
    changed: u64,
    bytes: Vec<u8>,
}

/// All of a volume by path. The root's is empty.
type Tree = BTreeMap<Vec<u8>, Is>;

/// A volume that is to be made, and what is to be in it.
struct Plan {
    place: Place,
    text: String,
    files: u32,
    inode: u32,
    last: Option<(u32, u32, Vec<u8>)>,
}

impl Plan {
    fn new() -> Plan {
        Plan {
            place: Place::new(),
            text: String::new(),
            files: 0,
            inode: 10,
            last: None,
        }
    }

    fn data(&mut self, bytes: &[u8]) -> String {
        self.files += 1;
        let path = self.place.0.join(self.files.to_string());
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn next(&mut self) -> u32 {
        self.inode += 1;
        self.inode
    }

    /// A file, `how` it is kept: `inline 0 0`, `list CHUNK 0`, `tree CHUNK
    /// FANOUT`, `none 0 0`.
    fn file(&mut self, mode: u32, how: &str, bytes: &[u8]) -> u32 {
        let (inode, data) = (self.next(), self.data(bytes));
        let changed = time(inode);
        writeln!(self.text, "file {inode} {mode:o} {changed} {how} {data}").unwrap();
        inode
    }

    fn link(&mut self, to: &str) -> u32 {
        let (inode, data) = (self.next(), self.data(to.as_bytes()));
        writeln!(self.text, "link {inode} {} {data}", time(inode)).unwrap();
        inode
    }

    fn directory(&mut self, inode: u32, form: &str, names: &[(Vec<u8>, u32)]) {
        let count = names.len();
        writeln!(self.text, "dir {inode} {} {form} {count}", time(inode)).unwrap();
        for (name, child) in names {
            write!(self.text, "{child} ").unwrap();
            for byte in name {
                write!(self.text, "{byte:02x}").unwrap();
            }
            self.text.push('\n');
        }
    }

    /// A file that is there gets something more.
    fn attributes(&mut self, inode: u32, bytes: &[u8]) {
        let data = self.data(bytes);
        writeln!(self.text, "attributes {inode} {data}").unwrap();
    }

    fn raw(&mut self, inode: u32, mode: u32, size: u64, manifest: &[u8]) {
        let data = self.data(manifest);
        let changed = time(inode);
        writeln!(self.text, "raw {inode} {mode:o} {changed} {size} {data}").unwrap();
    }

    fn blob(&mut self, bytes: &[u8]) -> [u8; 32] {
        let data = self.data(bytes);
        writeln!(self.text, "blob {data}").unwrap();
        columen_blake3::hash(bytes)
    }

    fn pack(&mut self, pieces: u32) {
        writeln!(self.text, "pack {pieces}").unwrap();
    }

    /// All that is there at the end is in a snapshot too.
    fn snapshot(&mut self) {
        writeln!(self.text, "snapshot").unwrap();
    }

    fn index(&mut self, how: &str) {
        writeln!(self.text, "index {how}").unwrap();
    }

    fn path(&self) -> PathBuf {
        self.place.0.join("volume")
    }

    fn make(&self, hash: &str) -> Vec<u8> {
        let mut tool = Command::new(tool());
        tool.arg("make").arg(self.path()).args(["96", hash]);
        let mut child = tool.stdin(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(self.text.as_bytes()).unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
        std::fs::read(self.path()).unwrap()
    }

    /// What the loader's reader finds in it.
    fn dump(&self) -> Tree {
        let mut tool = Command::new(tool());
        let out = tool.arg("dump").arg(self.path()).output().unwrap();
        assert!(out.status.success());
        let mut rest = &out.stdout[..];
        let mut all = BTreeMap::new();
        while !rest.is_empty() {
            let length = u32::from_le_bytes(take(&mut rest, 4).try_into().unwrap());
            let path = take(&mut rest, length as usize);
            let mode = u32::from_le_bytes(take(&mut rest, 4).try_into().unwrap());
            let changed = u64::from_le_bytes(take(&mut rest, 8).try_into().unwrap());
            let size = u64::from_le_bytes(take(&mut rest, 8).try_into().unwrap());
            let kind = match mode >> 12 {
                8 => Kind::File,
                4 => Kind::Directory,
                10 => Kind::Link,
                _ => Kind::Other,
            };
            let size = if kind == Kind::Directory { 0 } else { size };
            let is = Is {
                kind,
                runs: kind == Kind::File && mode & 0o111 != 0,
                changed,
                bytes: take(&mut rest, size as usize),
            };
            assert!(all.insert(path, is).is_none());
        }
        all
    }
}

fn take(rest: &mut &[u8], n: usize) -> Vec<u8> {
    let (now, later) = rest.split_at(n);
    *rest = later;
    now.to_vec()
}

fn time(inode: u32) -> u64 {
    1_700_000_000_000_000_000 + u64::from(inode) * 1_000_003
}

/// What a tree is to be made of.
#[derive(Clone)]
enum Make {
    File(u32, String, Vec<u8>),
    Link(String),
    Directory(&'static str, Vec<(Vec<u8>, Make)>),
    /// The same inode as the last file.
    Again,
}

impl Plan {
    /// Put this in, and note what it is under this path.
    fn put(&mut self, make: &Make, path: &[u8], all: &mut Tree) -> u32 {
        let at_root = path.is_empty();
        let (inode, kind, runs, bytes) = match make {
            Make::File(mode, how, bytes) => {
                let inode = self.file(*mode, how, bytes);
                self.last = Some((inode, *mode, bytes.clone()));
                (inode, Kind::File, mode & 0o111 != 0, bytes.clone())
            }
            Make::Link(to) => (self.link(to), Kind::Link, false, to.clone().into_bytes()),
            Make::Again => {
                let (inode, mode, bytes) = self.last.clone().unwrap();
                (inode, Kind::File, mode & 0o111 != 0, bytes)
            }
            Make::Directory(form, entries) => {
                let mut names = Vec::new();
                for (name, make) in entries {
                    let mut path = path.to_vec();
                    if !at_root {
                        path.push(b'/');
                    }
                    path.extend(name);
                    names.push((name.clone(), self.put(make, &path, all)));
                }
                let inode = if at_root { 2 } else { self.next() };
                self.directory(inode, form, &names);
                (inode, Kind::Directory, false, Vec::new())
            }
        };
        let changed = time(inode);
        let is = Is {
            kind,
            runs,
            changed,
            bytes,
        };
        assert_eq!(all.insert(path.to_vec(), is), None);
        inode
    }
}

/// A disk with a volume. Its clock goes on by one with each read.
#[derive(Clone)]
struct Rubble {
    bytes: Rc<RefCell<Vec<u8>>>,
    memory: Rc<RefCell<Vec<u8>>>,
    reads: Rc<std::cell::Cell<u64>>,
    epoch: Rc<std::cell::Cell<u64>>,
}

impl Rubble {
    fn new(bytes: Vec<u8>) -> Rubble {
        Rubble {
            bytes: Rc::new(RefCell::new(bytes)),
            memory: Rc::new(RefCell::new(vec![0; 64 * 1024])),
            reads: Rc::default(),
            epoch: Rc::default(),
        }
    }
}

impl Disk for Rubble {
    fn asks(&mut self) -> Option<DiskIs> {
        Some(DiskIs {
            sectors: self.bytes.borrow().len() as u64 / 512,
            epoch: self.epoch.get(),
            writes: true,
        })
    }
    fn put(&mut self, at: usize, from: &[u8]) -> bool {
        self.memory.borrow_mut()[at..at + from.len()].copy_from_slice(from);
        true
    }
    fn write(&mut self, _: u64, _: u64) -> Option<u64> {
        None
    }
    fn flush(&mut self) -> Flushed {
        Flushed::Refused
    }
    fn room(&self) -> usize {
        self.memory.borrow().len()
    }
    fn read(&mut self, first: u64, count: u64) -> Option<u64> {
        self.reads.set(self.reads.get() + 1);
        let (at, length) = (first as usize * 512, count as usize * 512);
        self.memory.borrow_mut()[..length].copy_from_slice(&self.bytes.borrow()[at..at + length]);
        Some(self.epoch.get())
    }
    fn copy(&self, at: usize, into: &mut [u8]) -> bool {
        into.copy_from_slice(&self.memory.borrow()[at..at + into.len()]);
        true
    }
    fn now(&self) -> u64 {
        self.reads.get()
    }
}

/// The memory of a store.
struct Memory {
    held: Vec<Held>,
    blobs: Vec<Vec<u8>>,
}

impl Memory {
    fn new() -> Memory {
        Memory {
            held: vec![Held::NONE; 64],
            blobs: vec![
                vec![0; MOST_MANIFEST],
                vec![0; MOST_MANIFEST],
                vec![0; MOST_MANIFEST],
                vec![0; MOST_BLOB],
            ],
        }
    }

    fn open<D: Disk>(&mut self, disk: D) -> Tessera<'_, D> {
        self.held.fill(Held::NONE);
        let mut blobs = self.blobs.iter_mut().map(|blob| Slot::new(blob));
        let manifests = std::array::from_fn(|_| blobs.next().unwrap());
        let content = blobs.next().unwrap();
        Tessera::new(Blocks::new(disk, &mut self.held), manifests, content)
    }
}

type Store<'m> = Tessera<'m, Rubble>;

const MUCH: Allowed = Allowed {
    reads: 1024,
    until: u64::MAX,
};

/// Do one call, which has to keep to its limit.
fn call<'a, 'm, T, D: Disk>(
    store: &'a mut Tessera<'m, D>,
    it: impl FnOnce(&'a mut Tessera<'m, D>) -> Result<T, Wrong>,
    reads: &D,
) -> Result<T, Wrong> {
    let before = reads.now();
    store.begins(MUCH);
    let result = it(store);
    assert!(reads.now() - before <= u64::from(MUCH.reads));
    result
}

/// The bytes of a file from there on, some at least.
fn some<D: Disk>(
    store: &mut Tessera<'_, D>,
    disk: &D,
    node: &Node,
    from: u64,
) -> Result<Vec<u8>, Wrong> {
    let left = (store.facts(node).size - from) as usize;
    let run = call(store, |store| store.read(node, from), disk)?;
    let mut bytes = match run {
        Run::Bytes(bytes) => bytes.to_vec(),
        // Of a hole that has no end, a piece will do.
        Run::Noughts(count) => vec![0; count.min(1 << 20) as usize],
    };
    assert!(!bytes.is_empty());
    bytes.truncate(left);
    Ok(bytes)
}

fn whole<D: Disk>(store: &mut Tessera<'_, D>, disk: &D, node: &Node) -> Result<Vec<u8>, Wrong> {
    let mut all = Vec::new();
    while (all.len() as u64) < store.facts(node).size {
        all.extend(some(store, disk, node, all.len() as u64)?);
        assert!(all.len() <= 1 << 25);
    }
    Ok(all)
}

/// The names in a directory, so many a call.
fn names<D: Disk>(
    store: &mut Tessera<'_, D>,
    disk: &D,
    directory: &Node,
    most: usize,
) -> Result<Vec<Vec<u8>>, Wrong> {
    let (mut at, mut all) = (BEGINNING, Vec::new());
    for _ in 0..100_000 {
        if at == END {
            return Ok(all);
        }
        let mut now = 0;
        let each = |name: &[u8]| {
            if now == most {
                return false;
            }
            now += 1;
            all.push(name.to_vec());
            true
        };
        call(store, |store| store.list(directory, &mut at, each), disk)?;
    }
    panic!("a directory without end");
}

/// All that a store has, and what is wrong with the rest.
fn look<D: Disk>(
    store: &mut Tessera<'_, D>,
    disk: &D,
    most: usize,
) -> (Tree, BTreeMap<Vec<u8>, Wrong>) {
    let (mut all, mut wrong) = (Tree::new(), BTreeMap::new());
    let mut left = Vec::new();
    match call(store, |store| store.root(), disk) {
        Ok(root) => left.push((Vec::new(), root)),
        Err(it) => drop(wrong.insert(Vec::new(), it)),
    }
    while let Some((path, node)) = left.pop() {
        // A tree that goes in circles has no end.
        if path.len() > 1000 || all.len() > 10_000 {
            continue;
        }
        let facts = store.facts(&node);
        let bytes = match facts.kind {
            Kind::File | Kind::Link if facts.size <= 1 << 25 => whole(store, disk, &node),
            _ => Ok(Vec::new()),
        };
        let listed = if facts.kind == Kind::Directory {
            names(store, disk, &node, most)
        } else {
            Ok(Vec::new())
        };
        match bytes {
            Ok(bytes) => {
                let is = Is {
                    kind: facts.kind,
                    runs: facts.runs,
                    changed: facts.changed,
                    bytes,
                };
                all.insert(path.clone(), is);
            }
            Err(it) => drop(wrong.insert(path.clone(), it)),
        }
        let listed = listed.unwrap_or_else(|it| {
            wrong.insert(path.clone(), it);
            Vec::new()
        });
        for name in listed {
            let mut path = path.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend(&name);
            match call(store, |store| store.child(&node, &name), disk) {
                Ok(child) => left.push((path, child)),
                Err(it) => drop(wrong.insert(path, it)),
            }
        }
    }
    (all, wrong)
}

fn same(all: &Tree, wanted: &Tree) {
    for (path, is) in wanted {
        let has = all.get(path);
        let path = String::from_utf8_lossy(path);
        let has = has.unwrap_or_else(|| panic!("{path} is not there"));
        let facts = |is: &Is| (is.kind, is.runs, is.changed, is.bytes.len());
        assert_eq!(facts(has), facts(is), "{path}");
        assert!(has.bytes == is.bytes, "the bytes of {path}");
    }
    assert_eq!(all.len(), wanted.len());
}

/// Atrium's checker, where somebody has built it, finds nothing.
fn checks(path: &Path) {
    if let Some(checker) = std::env::var_os("TESSERA_FSCK") {
        let out = Command::new(checker).arg(path).output().unwrap();
        let said = String::from_utf8(out.stdout).unwrap();
        let bad = |line: &&str| line.starts_with("    - ");
        assert_eq!(said.lines().find(bad), None);
        assert!(said.contains("result:"), "{said}");
    }
}

/// Hold a plan against both readers.
fn agrees(plan: &Plan, wanted: &Tree, hash: &str, random: &mut Random) -> Vec<u8> {
    let volume = plan.make(hash);
    checks(&plan.path());
    let mut loaders = plan.dump();
    // The loader follows no links and gives noughts for one.
    for (path, is) in &mut loaders {
        if is.kind == Kind::Link && is.bytes.iter().all(|byte| *byte == 0) {
            let to = &wanted[path].bytes;
            assert_eq!(is.bytes.len(), to.len());
            is.bytes.clone_from(to);
        }
    }
    same(&loaders, wanted);
    let disk = Rubble::new(volume.clone());
    let mut memory = Memory::new();
    let store = &mut memory.open(disk.clone());
    let (all, wrong) = look(store, &disk, 1 + random.below(40) as usize);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, wanted);
    for (path, is) in wanted {
        // Any place of it, and a name that isn't there.
        let mut node = call(store, Volume::root, &disk).unwrap();
        for name in path.split(|b| *b == b'/').filter(|name| !name.is_empty()) {
            node = call(store, |store| store.child(&node, name), &disk).unwrap();
        }
        let size = is.bytes.len() as u64;
        for _ in 0..size.min(12) {
            let from = match random.below(3) {
                0 => random.below(size),
                1 => (random.below(size) & !0xfff).saturating_sub(random.below(2)),
                _ => size - 1 - random.below(size.min(3)),
            };
            let bytes = some(store, &disk, &node, from).unwrap();
            assert!(is.bytes[from as usize..].starts_with(&bytes));
        }
        if is.kind == Kind::Directory {
            let name = random.bytes(6);
            let nothing = call(store, |store| store.child(&node, &name), &disk);
            assert_eq!(nothing.err(), Some(Wrong::Nothing));
        }
    }
    volume
}

/// Bytes with holes in them.
fn with_holes(random: &mut Random, chunks: usize, chunk: usize, last: usize) -> Vec<u8> {
    let mut all = Vec::new();
    for n in 0..chunks {
        let length = if n + 1 == chunks { last } else { chunk };
        if random.below(3) == 0 {
            all.resize(all.len() + length, 0);
        } else {
            all.extend(random.bytes(length));
        }
    }
    all
}

/// Something of each kind that there is.
fn each_kind(random: &mut Random) -> Make {
    let name = |name: &str| name.as_bytes().to_vec();
    let file = |how: &str, bytes| Make::File(0o644, how.into(), bytes);
    let mut many = |n: usize| -> Vec<(Vec<u8>, Make)> {
        (0..n)
            .map(|n| {
                let bytes = random.bytes(n % 5);
                (format!("name {n}").into_bytes(), file("inline 0 0", bytes))
            })
            .collect()
    };
    let (flat, two, tree) = (many(7), many(65), many(100));
    let long = vec![0xff; 255];
    Make::Directory(
        "flat",
        vec![
            (name("inline"), file("inline 0 0", b"some bytes".to_vec())),
            (name("empty inline"), file("inline 0 0", vec![])),
            (name("empty"), file("none 0 0", vec![])),
            (name("empty list"), file("list 4096 0", vec![])),
            (name("list"), file("list 4096 0", random.bytes(9000))),
            (name("one chunk"), file("list 4096 0", random.bytes(4096))),
            (name("hole"), file("list 4096 0", vec![0; 10_000])),
            (
                name("holes"),
                file("list 4096 0", with_holes(random, 9, 4096, 1)),
            ),
            (
                name("tree"),
                file("tree 4096 3", with_holes(random, 40, 4096, 17)),
            ),
            (
                name("largest"),
                file("list 1048576 0", random.bytes((1 << 20) + 300_000)),
            ),
            (
                name("largest inline"),
                file("inline 0 0", random.bytes(1 << 18)),
            ),
            (
                name("program"),
                Make::File(0o755, "tree 512 2".into(), random.bytes(512 * 5)),
            ),
            (name("again"), Make::Again),
            (name("link"), Make::Link("flat/name 3".into())),
            (long, Make::Link("/".into())),
            (name("none"), Make::Directory("flat", vec![])),
            (name("none of two"), Make::Directory("two", vec![])),
            (name("none of a tree"), Make::Directory("tree", vec![])),
            (name("flat"), Make::Directory("flat", flat)),
            (name("two"), Make::Directory("two", two)),
            (
                name("tree of names"),
                Make::Directory(
                    "tree",
                    vec![
                        (name("in"), Make::Directory("tree", tree)),
                        (vec![0xc3], Make::Again),
                    ],
                ),
            ),
        ],
    )
}

#[test]
fn each_kind_of_file_and_directory_is_what_the_loader_finds() {
    let random = &mut Random(77);
    let make = each_kind(random);
    std::thread::scope(|scope| {
        for (n, index) in ["", "good", "stale"].into_iter().enumerate() {
            for hash in ["sha256", "blake3"] {
                let make = &make;
                scope.spawn(move || {
                    let mut plan = Plan::new();
                    let mut wanted = Tree::new();
                    plan.put(make, b"", &mut wanted);
                    plan.pack([1, 4, 300][n]);
                    if !index.is_empty() {
                        plan.index(index);
                    }
                    agrees(&plan, &wanted, hash, &mut Random(5 + n as u64));
                });
            }
        }
    });
}

/// Something at random, with so many levels below it at most.
fn anything(random: &mut Random, levels: u64) -> Make {
    match random.below(if levels == 0 { 5 } else { 8 }) {
        0 => Make::Link("x".repeat(1 + random.below(300) as usize)),
        1 => {
            let length = random.below(5000) as usize;
            Make::File(0o600, "inline 0 0".into(), random.bytes(length))
        }
        2..5 => {
            let chunk = 512 << random.below(4);
            let (chunks, last) = (1 + random.below(20) as usize, 1 + random.below(chunk));
            let bytes = with_holes(random, chunks, chunk as usize, last as usize);
            let how = match random.below(2) {
                0 => format!("list {chunk} 0"),
                _ => format!("tree {chunk} {}", 2 + random.below(6)),
            };
            let mode = [0o644, 0o711][random.below(2) as usize];
            Make::File(mode, how, bytes)
        }
        _ => {
            let form = ["flat", "two", "tree"][random.below(3) as usize];
            let mut names = BTreeSet::new();
            let most = [4, 12, 80][random.below(3) as usize];
            for _ in 0..random.below(most) {
                let length = 1 + random.below(12) as usize;
                let mut name = random.bytes(length);
                name.retain(|byte| !matches!(byte, b'/' | 0));
                if is_name(&name) {
                    names.insert(name);
                }
            }
            let entries = names.into_iter().map(|name| {
                let below = random.below(levels);
                (name, anything(random, below))
            });
            Make::Directory(form, entries.collect())
        }
    }
}

#[test]
fn trees_at_random_are_what_the_loader_finds() {
    std::thread::scope(|scope| {
        for part in 0..4 {
            scope.spawn(move || {
                for seed in 0..8 {
                    let random = &mut Random(1000 * (part * 8 + seed + 1) + 7);
                    let make = loop {
                        let make = anything(random, 3);
                        if matches!(&make, Make::Directory(_, names) if names.len() > 3) {
                            break make;
                        }
                    };
                    let mut plan = Plan::new();
                    let mut wanted = Tree::new();
                    plan.put(&make, b"", &mut wanted);
                    plan.pack(1 + random.below(9) as u32);
                    match random.below(3) {
                        0 => plan.index("good"),
                        1 => plan.index("stale"),
                        _ => {}
                    }
                    let hash = ["sha256", "blake3"][random.below(2) as usize];
                    agrees(&plan, &wanted, hash, random);
                }
            });
        }
    });
}

#[test]
fn a_directory_of_thousands_and_hundreds_of_packs() {
    let mut plan = Plan::new();
    let mut wanted = Tree::new();
    let mut names = Vec::new();
    // Each in its own pack, in more than one leaf of the table of packs.
    for n in 0..150u32 {
        let bytes = n.to_le_bytes().to_vec();
        let inode = plan.file(0o644, "inline 0 0", &bytes);
        plan.pack(1 + n % 2);
        names.push((format!("{n}").into_bytes(), inode, bytes));
    }
    for n in 150..5000 {
        let (_, inode, bytes) = names[n % 150].clone();
        names.push((format!("{n}").into_bytes(), inode, bytes));
    }
    for (name, inode, bytes) in &names {
        let is = Is {
            kind: Kind::File,
            runs: false,
            changed: time(*inode),
            bytes: bytes.clone(),
        };
        wanted.insert(name.clone(), is);
    }
    let kind = Kind::Directory;
    let (runs, bytes) = (false, Vec::new());
    wanted.insert(
        Vec::new(),
        Is {
            kind,
            runs,
            changed: time(2),
            bytes,
        },
    );
    let entries: Vec<_> = names
        .into_iter()
        .map(|(name, inode, _)| (name, inode))
        .collect();
    plan.directory(2, "tree", &entries);
    plan.index("good");
    agrees(&plan, &wanted, "blake3", &mut Random(3));
}

/// Put a word somewhere, and have the checksum right again.
fn mend(block: &mut [u8]) {
    let at = match block {
        [b'T', b'E', b'S', b'S', ..] => 4060,
        [b'T', b'B', b'T', b'R', ..] => 24,
        [b'T', b'P', b'A', b'C', b'K', 0, ..] => 88,
        [b'T', b'P', b'E', b'L', ..] => 4092,
        _ => return,
    };
    let sum = crc32(&block[..at]);
    block[at..at + 4].copy_from_slice(&sum.to_le_bytes());
}

/// Whether what a block says decides which files there are: the
/// superblocks, and the table of inodes.
fn decides(number: usize, block: &[u8]) -> bool {
    number < 2 || (block.starts_with(b"TBTR") && block[7] == 0)
}

#[test]
fn a_changed_disk_gives_what_is_right_or_an_error() {
    let small = |random: &mut Random| {
        let file = |how: &str, bytes| Make::File(0o644, how.into(), bytes);
        let name = |n: usize| format!("{n}").into_bytes();
        let names = |random: &mut Random, count| -> Vec<_> {
            (0..count)
                .map(|n| (name(n), file("inline 0 0", random.bytes(3 + n % 4))))
                .collect()
        };
        Make::Directory(
            "flat",
            vec![
                (name(1), file("list 512 0", with_holes(random, 5, 512, 9))),
                (name(2), file("tree 512 2", with_holes(random, 7, 512, 9))),
                (name(3), Make::Link("2".into())),
                (name(4), Make::Directory("flat", names(random, 3))),
                (name(5), Make::Directory("two", names(random, 22))),
                (name(6), Make::Directory("tree", names(random, 36))),
            ],
        )
    };
    std::thread::scope(|scope| {
        for part in 0..4usize {
            scope.spawn(move || {
                let random = &mut Random(part as u64 * 31 + 5);
                let mut plan = Plan::new();
                let mut wanted = Tree::new();
                plan.put(&small(random), b"", &mut wanted);
                plan.pack([1, 3, 260, 2][part]);
                if part % 2 == 1 {
                    plan.index("good");
                }
                let hash = ["sha256", "blake3"][part / 2];
                let volume = agrees(&plan, &wanted, hash, random);
                let has = |block: &[u8]| block.iter().any(|byte| *byte != 0);
                let blocks = volume.chunks(BLOCK).enumerate();
                let blocks: Vec<_> = blocks.filter(|(_, block)| has(block)).collect();
                let disk = Rubble::new(volume.clone());
                let mut memory = Memory::new();
                let (mut same, mut less, mut other) = (0, 0, 0);
                for _ in 0..1500 {
                    let (number, block) = blocks[random.below(blocks.len() as u64) as usize];
                    let mut changed = block.to_vec();
                    for _ in 0..=random.below(2) {
                        let room = [96, 400, BLOCK as u64][random.below(3) as usize];
                        let at = random.below(room / 4) as usize * 4;
                        let was = u32::from_le_bytes(changed[at..at + 4].try_into().unwrap());
                        let is = match random.below(7) {
                            0 => 0,
                            1 => u32::MAX,
                            2 => was.wrapping_add(1),
                            3 => was.wrapping_sub(1),
                            4 => was ^ 1 << random.below(32),
                            // Some other place of the disk.
                            5 => blocks[random.below(blocks.len() as u64) as usize].0 as u32,
                            _ => random.next() as u32,
                        };
                        changed[at..at + 4].copy_from_slice(&is.to_le_bytes());
                    }
                    mend(&mut changed);
                    let at = number * BLOCK;
                    disk.bytes.borrow_mut()[at..at + BLOCK].copy_from_slice(&changed);
                    let store = &mut memory.open(disk.clone());
                    let (all, wrong) = look(store, &disk, 5);
                    disk.bytes.borrow_mut()[at..at + BLOCK].copy_from_slice(block);
                    if all == wanted && wrong.is_empty() {
                        same += 1;
                        continue;
                    }
                    if decides(number, block) {
                        other += 1;
                        continue;
                    }
                    less += 1;
                    // What there is is right, and what isn't there is
                    // missed: it, or a directory above it, is wrong.
                    for (path, is) in &all {
                        assert!(wanted[path] == *is, "block {number}");
                    }
                    for path in wanted.keys().filter(|path| !all.contains_key(*path)) {
                        let above = |bad: &Vec<u8>| bad.is_empty() || path.starts_with(bad);
                        assert!(wrong.keys().any(above), "block {number}");
                    }
                    assert!(!wrong.values().any(|it| *it == Wrong::Nothing));
                }
                // Each of the three has to have happened, or this says little.
                assert!(
                    same > 50 && less > 50 && other > 50,
                    "{same} {less} {other}"
                );
            });
        }
    });
}

fn manifest(kind: u8, count: u32, body: &[u8]) -> Vec<u8> {
    let mut all = vec![0; 32];
    all[..4].copy_from_slice(b"TMFT");
    all[4] = 1;
    all[6] = kind;
    all[24..28].copy_from_slice(&count.to_le_bytes());
    all.extend(body);
    all
}

fn chunk(name: [u8; 32], begin: u64, size: u32, flags: u32) -> Vec<u8> {
    let mut all = name.to_vec();
    all.extend(begin.to_le_bytes());
    all.extend(size.to_le_bytes());
    all.extend(flags.to_le_bytes());
    all
}

fn entry(inode: u64, name: &[u8]) -> Vec<u8> {
    let mut all = inode.to_le_bytes().to_vec();
    all.extend((name.len() as u16).to_le_bytes());
    all.extend(name);
    all
}

fn hashed(hash: u64, inode: u64, name: &[u8]) -> Vec<u8> {
    [&hash.to_le_bytes()[..], &entry(inode, name)].concat()
}

/// A node of a directory that is a tree.
fn node(leaf: bool, count: u32, entries: &[Vec<u8>]) -> Vec<u8> {
    let head = [u8::from(leaf), 0, 0, 0, 0, 0, 0, 0];
    manifest(9, count, &[&head[..], &entries.concat()].concat())
}

fn under(last: u64, name: [u8; 32]) -> Vec<u8> {
    [&last.to_le_bytes()[..], &name].concat()
}

/// A volume whose root has these inodes by their number, and it opened.
struct Made {
    disk: Rubble,
    memory: Memory,
}

impl Made {
    fn new(plan: &mut Plan, inodes: &[u32], pieces: u32) -> Made {
        let names = inodes.iter().map(|n| (n.to_string().into_bytes(), *n));
        plan.directory(2, "flat", &names.collect::<Vec<_>>());
        plan.pack(pieces);
        let disk = Rubble::new(plan.make("blake3"));
        let memory = Memory::new();
        Made { disk, memory }
    }

    fn open(&mut self) -> (Store<'_>, Rubble) {
        (self.memory.open(self.disk.clone()), self.disk.clone())
    }

    /// The first block for which this holds.
    fn block(&self, is: impl Fn(&[u8]) -> bool) -> usize {
        self.disk.bytes.borrow().chunks(BLOCK).position(is).unwrap()
    }

    /// Change a block and have its checksum right.
    fn change(&self, number: usize, how: impl FnOnce(&mut [u8])) {
        let mut bytes = self.disk.bytes.borrow_mut();
        let block = &mut bytes[number * BLOCK..][..BLOCK];
        how(block);
        mend(block);
    }

    /// What is wrong with the volume as a whole.
    fn wrong(&mut self) -> Option<&'static str> {
        let (mut store, disk) = self.open();
        what(call(&mut store, Volume::root, &disk))
    }
}

/// What is damaged, or nothing if all is well.
fn what<T>(result: Result<T, Wrong>) -> Option<&'static str> {
    match result {
        Ok(_) => None,
        Err(Wrong::Damaged(damage)) => Some(damage.what),
        Err(wrong) => panic!("{wrong:?}"),
    }
}

fn find(store: &mut Store<'_>, disk: &Rubble, inode: u32) -> Node {
    let root = call(store, Volume::root, disk).unwrap();
    let name = inode.to_string().into_bytes();
    call(store, |store| store.child(&root, &name), disk).unwrap()
}

#[test]
fn files_that_no_writer_makes() {
    const FILE: u32 = 0o100_644;
    let mut plan = Plan::new();
    let ten = plan.blob(b"0123456789");
    let hole = |begin, size| chunk([0; 32], begin, size, 4);
    let list = |count, chunks: &[Vec<u8>]| manifest(2, count, &chunks.concat());
    let odd = Some("a manifest");
    let ends = Some("a file is shorter than its inode says");
    let mut cases = vec![
        // The inode decides how long a file is.
        (3, manifest(1, 0, b"abcdef"), Ok(b"abc".to_vec())),
        (7, manifest(1, 0, b"abcdef"), Err(ends)),
        (1, manifest(1, 0, b""), Err(ends)),
        (4, list(1, &[chunk(ten, 0, 10, 0)]), Ok(b"0123".to_vec())),
        // A chunk's record may say less than its blob, but not more.
        (4, list(1, &[chunk(ten, 0, 4, 0)]), Ok(b"0123".to_vec())),
        (
            10,
            list(1, &[chunk(ten, 0, 11, 0)]),
            Err(Some("a chunk is too short")),
        ),
        (11, list(1, &[chunk(ten, 0, 10, 0)]), Err(ends)),
        (1, list(1, &[chunk(ten, 0, 0, 0)]), Err(ends)),
        (1, list(0, &[]), Err(ends)),
        // A beginning that nobody has, and a gap.
        (12, list(1, &[chunk(ten, 2, 10, 0)]), Err(ends)),
        (13, list(2, &[chunk(ten, 0, 10, 0), hole(12, 3)]), Err(ends)),
        (
            12,
            list(2, &[chunk(ten, 0, 10, 0), hole(10, 2)]),
            Ok(b"0123456789\0\0".to_vec()),
        ),
        // More than there is.
        (1, list(2, &[chunk(ten, 0, 10, 0)]), Err(odd)),
        (1, list(u32::MAX, &[chunk(ten, 0, 10, 0)]), Err(odd)),
        (1, list(1, &[]), Err(odd)),
        (
            1,
            list(1, &[chunk([7; 32], 0, 10, 0)]),
            Err(Some("a blob is gone")),
        ),
        // Nothing that a file could be made of.
        (1, manifest(4, 0, b""), Err(odd)),
        (1, manifest(6, 0, b"something"), Err(odd)),
        (1, manifest(200, 1, b"something"), Err(odd)),
        (1, b"0123456789".to_vec(), Err(odd)),
        (1, vec![], Err(odd)),
        (1, node(true, 0, &[]), Err(odd)),
    ];
    // So many levels, and one more.
    let mut name = plan.blob(&list(1, &[chunk(ten, 0, 10, 0)]));
    for levels in 2..8 {
        let made = manifest(3, 1, &chunk(name, 0, 0, 0)[..40]);
        name = plan.blob(&made);
        let deep = Err(Some("a file is too deep"));
        let is = if levels > 6 {
            deep
        } else {
            Ok(b"0123456789".to_vec())
        };
        cases.push((10, made, is));
    }
    // A file in its manifest that is a part of one.
    let part = plan.blob(&manifest(1, 0, b"0123456789"));
    cases.push((10, manifest(3, 1, &chunk(part, 0, 0, 0)[..40]), Err(odd)));
    let mut inodes = Vec::new();
    for (size, bytes, _) in &cases {
        inodes.push(plan.next());
        plan.raw(*inodes.last().unwrap(), FILE, *size, bytes);
    }
    let mut made = Made::new(&mut plan, &inodes, 1);
    let (mut store, disk) = made.open();
    for ((_, bytes, is), inode) in cases.iter().zip(&inodes) {
        let node = find(&mut store, &disk, *inode);
        // Twice: what was refused isn't kept.
        for _ in 0..2 {
            let has = whole(&mut store, &disk, &node);
            let has = has.map_err(|wrong| what(Err::<(), _>(wrong)));
            assert_eq!(has, *is, "{bytes:?}");
        }
    }
}

#[test]
fn a_hole_as_long_as_a_number_can_be() {
    let mut plan = Plan::new();
    let holes = chunk([0; 32], 0, u32::MAX, 4);
    let far = chunk([0; 32], u64::MAX - 5, 9, 4);
    let inode = plan.next();
    let body = [holes, far].concat();
    plan.raw(inode, 0o100_644, u64::MAX, &manifest(2, 2, &body));
    let mut made = Made::new(&mut plan, &[inode], 1);
    let (mut store, disk) = made.open();
    let node = find(&mut store, &disk, inode);
    let mut at = |from| {
        call(
            &mut store,
            |store| match store.read(&node, from)? {
                Run::Noughts(count) => Ok(count),
                Run::Bytes(bytes) => panic!("{bytes:?}"),
            },
            &disk,
        )
    };
    assert_eq!(at(0), Ok(u64::from(u32::MAX)));
    assert_eq!(at(u64::from(u32::MAX) - 1), Ok(1));
    assert!(what(at(u64::from(u32::MAX))).is_some());
    assert_eq!(at(u64::MAX - 1), Ok(5));
}

#[test]
fn directories_that_no_writer_makes() {
    const DIRECTORY: u32 = 0o040_755;
    let mut plan = Plan::new();
    let it = plan.file(0o644, "inline 0 0", b"it");
    let other = plan.file(0o644, "inline 0 0", b"other");
    let (one, two) = (u64::from(it), u64::from(other));
    let hash = |name: &[u8]| {
        let hash = columen_sha256::Sha256::of(name);
        u64::from_be_bytes(*hash.first_chunk().unwrap())
    };
    let flat = |entries: &[Vec<u8>]| manifest(4, entries.len() as u32, &entries.concat());
    let odd = Some("a manifest");
    let order = Some("a directory out of order");
    let gone = Some("a name of an inode that is gone");
    // By their hashes: which of two names comes first.
    let mut two_names = [&b"x"[..], b"y"];
    two_names.sort_by_key(|name| hash(name));
    let [low, high] = two_names;
    let leaf = |names: &[&[u8]]| {
        let entries: Vec<_> = names
            .iter()
            .map(|name| hashed(hash(name), one, name))
            .collect();
        node(true, names.len() as u32, &entries)
    };
    let low_leaf = plan.blob(&leaf(&[low]));
    let high_leaf = plan.blob(&leaf(&[high]));
    let inner = |kids: &[(u64, [u8; 32])]| {
        let kids: Vec<_> = kids
            .iter()
            .map(|(last, name)| under(*last, *name))
            .collect();
        node(false, kids.len() as u32, &kids)
    };
    let n = |names: &[&[u8]]| -> Vec<Vec<u8>> { names.iter().map(|n| n.to_vec()).collect() };
    let same = |name: &[u8], inode| hashed(hash(name), inode, name);
    let a_leaf = Some(u64::from(it));
    // What it is; what a list has, and what is wrong at its end; which
    // inode each name of `low` and `high` is, or what is wrong with it.
    type Is = Result<Option<u64>, Option<&'static str>>;
    type Case = (Vec<u8>, Vec<Vec<u8>>, Option<&'static str>, [Is; 2]);
    let cases: Vec<Case> = vec![
        // A name twice: the first is it.
        (
            flat(&[entry(one, low), entry(two, low)]),
            n(&[low, low]),
            None,
            [Ok(Some(one)), Ok(None)],
        ),
        // The last one is cut off.
        (
            manifest(
                4,
                2,
                &[entry(one, low), entry(one, high)[..10].to_vec()].concat(),
            ),
            n(&[low]),
            odd,
            [Ok(Some(one)), Err(odd)],
        ),
        (
            manifest(4, 1, &[1, 2, 3]),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // Inodes that are not there, and that can't be.
        (
            flat(&[entry(999, low), entry(1 << 32 | one, high)]),
            n(&[low, high]),
            None,
            [Err(gone), Err(Some("an inode"))],
        ),
        // Not a directory at all.
        (
            manifest(1, 0, b"some bytes"),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // One of two levels in which one of the lower isn't flat.
        (
            manifest(
                8,
                2,
                &[
                    under(0, plan.blob(&flat(&[entry(one, low)]))),
                    under(hash(high), low_leaf),
                ]
                .concat(),
            ),
            n(&[low]),
            odd,
            [Ok(Some(one)), Err(odd)],
        ),
        (
            manifest(8, u32::MAX, &under(0, low_leaf)),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // One of the lower ones has bytes that would do, and is a file.
        (
            manifest(
                8,
                1,
                &under(0, plan.blob(&manifest(1, 0, &entry(one, low)))),
            ),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // One that lies at the hash of another.
        (
            node(true, 1, &[hashed(hash(low), one, b"another")]),
            n(&[b"another"]),
            None,
            [Ok(None), Ok(None)],
        ),
        // A flat one in a tree.
        (
            inner(&[(u64::MAX, plan.blob(&flat(&[entry(one, low)])))]),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // What is before the first bucket is in it.
        (
            manifest(8, 1, &under(u64::MAX, plan.blob(&flat(&[entry(one, low)])))),
            n(&[low]),
            None,
            [Ok(a_leaf), Ok(None)],
        ),
        // A node says that it goes on to where the one above it does not.
        (
            inner(&[
                (hash(low), plan.blob(&inner(&[(u64::MAX, low_leaf)]))),
                (u64::MAX, high_leaf),
            ]),
            n(&[low, high]),
            None,
            [Ok(a_leaf), Ok(a_leaf)],
        ),
        // Trees of names. Backwards in a leaf:
        (
            leaf(&[high, low]),
            n(&[high]),
            order,
            [Ok(a_leaf), Ok(a_leaf)],
        ),
        // twice, of which a list can stop after the first:
        (
            node(true, 2, &[same(low, one), same(low, two)]),
            n(&[low, low]),
            None,
            [Ok(Some(one)), Ok(None)],
        ),
        // children backwards, the second of which nobody can get to:
        (
            inner(&[(u64::MAX, high_leaf), (hash(low), low_leaf)]),
            n(&[high]),
            None,
            [Ok(None), Ok(a_leaf)],
        ),
        // the last child ends early:
        (
            inner(&[(hash(low), low_leaf)]),
            n(&[low]),
            None,
            [Ok(a_leaf), Ok(None)],
        ),
        // fewer than it says, none, and no end of them:
        (
            node(true, 3, &[same(low, one)]),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        (node(false, 0, &[]), n(&[]), odd, [Err(odd), Err(odd)]),
        (
            node(false, u32::MAX, &[]),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
        // and one that has a file below it.
        (
            inner(&[(u64::MAX, plan.blob(&manifest(1, 0, b"x")))]),
            n(&[]),
            odd,
            [Err(odd), Err(odd)],
        ),
    ];
    let mut inodes = vec![it, other];
    for (bytes, ..) in &cases {
        inodes.push(plan.next());
        plan.raw(*inodes.last().unwrap(), DIRECTORY, 0, bytes);
    }
    // One that is too deep for a name, and for a list.
    let mut deep = low_leaf;
    for _ in 0..8 {
        deep = plan.blob(&inner(&[(u64::MAX, deep)]));
    }
    let last = plan.next();
    inodes.push(last);
    plan.raw(last, DIRECTORY, 0, &inner(&[(u64::MAX, deep)]));

    let mut made = Made::new(&mut plan, &inodes, 1);
    let (mut store, disk) = made.open();
    let numbers = [one, two].map(|inode| find(&mut store, &disk, inode as u32));
    for (number, ((bytes, listed, wrong, is), inode)) in cases.iter().zip(&inodes[2..]).enumerate()
    {
        let node = find(&mut store, &disk, *inode);
        for most in [1, 2, 50] {
            let mut all = Vec::new();
            let mut at = BEGINNING;
            let mut ends = None;
            for call_number in 0.. {
                assert!(call_number < 20, "case {number} has no end");
                if at == END {
                    break;
                }
                let mut left = most;
                let each = |name: &[u8]| {
                    let more = left > 0;
                    if more {
                        left -= 1;
                        all.push(name.to_vec());
                    }
                    more
                };
                let result = call(&mut store, |store| store.list(&node, &mut at, each), &disk);
                if result.is_err() {
                    ends = what(result);
                    break;
                }
            }
            assert_eq!((&all, ends), (listed, *wrong), "case {number} {most}");
        }
        for (name, is) in [low, high].into_iter().zip(is) {
            let has = call(&mut store, |store| store.child(&node, name), &disk);
            let has = match has {
                Ok(child) => {
                    let which = numbers
                        .iter()
                        .position(|n| store.facts(n) == store.facts(&child));
                    Ok(Some([one, two][which.unwrap()]))
                }
                Err(Wrong::Nothing) => Ok(None),
                Err(wrong) => Err(what(Err::<(), _>(wrong))),
            };
            assert_eq!(has, *is, "case {number} {bytes:?}");
        }
    }
    let node = find(&mut store, &disk, last);
    let deep = Some("a directory is too deep");
    assert_eq!(
        what(call(&mut store, |store| store.child(&node, low), &disk)),
        deep
    );
    assert_eq!(what(names(&mut store, &disk, &node, 9)), deep);
}

#[test]
fn trees_that_go_in_circles_end() {
    let is_inner = |kind: u8| {
        move |block: &[u8]| block.starts_with(b"TBTR") && block[6] == 1 && block[7] == kind
    };
    let mut plan = Plan::new();
    let inodes: Vec<_> = (0..150)
        .map(|n| {
            let inode = plan.file(0o644, "inline 0 0", &[n as u8, 3]);
            plan.pack(1);
            inode
        })
        .collect();
    let mut made = Made::new(&mut plan, &inodes, 1);
    assert_eq!(made.wrong(), None);
    let good = made.disk.bytes.borrow().clone();
    for (kind, key, name) in [(0, 4, "a table of inodes"), (1, 16, "a table of packs")] {
        // The newest of them is the root, and is the last on the disk.
        let blocks = good.chunks(BLOCK).enumerate();
        let roots: Vec<_> = blocks.filter(|(_, block)| is_inner(kind)(block)).collect();
        assert!(!roots.is_empty());
        for (number, block) in roots {
            let count = u32::from_le_bytes(block[8..12].try_into().unwrap()) as usize;
            made.change(number, |block| {
                for child in 0..count {
                    let at = 64 + child * (key + 8) + key;
                    block[at..at + 8].copy_from_slice(&(number as u64).to_le_bytes());
                }
            });
        }
        let (mut store, disk) = made.open();
        let root = call(&mut store, Volume::root, &disk);
        let result = root.and_then(|root| names(&mut store, &disk, &root, 5));
        assert_eq!(what(result), Some(name));
        made.disk.bytes.borrow_mut().copy_from_slice(&good);
    }
}

#[test]
fn tables_in_no_order_end_too() {
    let mut plan = Plan::new();
    let mut inodes = Vec::new();
    for n in 0..150u8 {
        inodes.push(plan.file(0o644, "inline 0 0", &[n, 3]));
        plan.pack(1);
    }
    // One that would lie before the first there is.
    inodes.push(1);
    let mut made = Made::new(&mut plan, &inodes, 1);
    {
        let (mut store, disk) = made.open();
        let (all, wrong) = look(&mut store, &disk, 9);
        assert_eq!((all.len(), wrong.len()), (151, 1));
        let gone = Some("a name of an inode that is gone");
        assert_eq!(what(Err::<(), _>(wrong[&b"1"[..]])), gone);
    }
    // Every table of packs backwards, in its nodes and in its leaves. What
    // is then not found is said to be gone, without going round.
    let bytes = made.disk.bytes.borrow().clone();
    let is_packs = |block: &[u8]| block.starts_with(b"TBTR") && block[7] == 1;
    let tables = bytes.chunks(BLOCK).enumerate();
    for (number, _) in tables.filter(|(_, block)| is_packs(block)) {
        made.change(number, |block| {
            let size = if block[6] == 0 { 80 } else { 24 };
            let count = usize::from(block[8]);
            let entries: Vec<_> = block[64..].chunks(size).take(count).rev().collect();
            let entries = entries.concat();
            block[64..64 + entries.len()].copy_from_slice(&entries);
        });
    }
    let (mut store, disk) = made.open();
    let root = call(&mut store, Volume::root, &disk).unwrap();
    let gone = call(&mut store, |store| store.child(&root, b"9"), &disk);
    assert_eq!(what(gone), Some("a blob is gone"));
}

#[test]
fn a_pack_lies_where_it_may() {
    let mut plan = Plan::new();
    let bytes = Random(9).bytes(3_000_000);
    let inode = plan.file(0o644, "list 4096 0", &bytes);
    let mut made = Made::new(&mut plan, &[inode], 600);
    let good = made.disk.bytes.borrow().clone();
    let last = good.len() / BLOCK;
    let head = |block: &[u8]| block.starts_with(b"TPELEVP1") && block[16..24] != [0; 8];
    let head = made.block(head);
    let end = |block: &[u8]| block.starts_with(b"TPELEVP1") && block[24..32] == [0; 8];
    let end = made.block(end);
    let word = |block: &mut [u8], at: usize, is: u64| {
        block[at..at + 8].copy_from_slice(&is.to_le_bytes());
    };
    let mut try_it = |number: usize, at: usize, is: u64| {
        made.change(number, |block| word(block, at, is));
        let (mut store, disk) = made.open();
        let (all, wrong) = look(&mut store, &disk, 9);
        // Whatever is wrong, no other bytes.
        for is in all.values().filter(|is| is.kind == Kind::File) {
            assert!(is.bytes == bytes);
        }
        made.disk.bytes.borrow_mut().copy_from_slice(&good);
        let mut wrong = wrong.into_values();
        what(wrong.next().map_or(Ok(()), Err))
    };
    let list = Some("a list of a pack's pieces");
    assert_eq!(
        try_it(
            head,
            24,
            u64::from_le_bytes(good[head * BLOCK + 24..][..8].try_into().unwrap())
        ),
        None
    );
    // The next list: none, beyond the end, and itself, which has other
    // pieces than those that belong there.
    assert_eq!(try_it(head, 24, 0), list);
    let other = Some("a blob is not what its name says");
    assert_eq!(try_it(head, 24, head as u64), other);
    assert_eq!(try_it(head, 24, last as u64), list);
    assert_eq!(try_it(head, 24, u64::MAX), list);
    // The first piece: beyond the end, no length, more than numbers have.
    assert_eq!(try_it(head, 32, last as u64), list);
    assert_eq!(try_it(head, 32, u64::MAX), list);
    assert_eq!(try_it(head, 40, 0), list);
    assert_eq!(try_it(head, 32 + 16 + 8, u64::MAX), list);
    // Not what a pack begins with.
    assert_eq!(try_it(head, 32, 0), Some("a pack's head"));
    // How many pieces a list has.
    let version = |count: u64| count << 32 | 1;
    assert_eq!(try_it(head, 8, version(0)), list);
    assert_eq!(try_it(head, 8, version(254)), list);
    assert_eq!(try_it(end, 8, version(1)), list);
    // What nobody looks at but the checksum.
    made.disk.bytes.borrow_mut()[head * BLOCK + 4090] ^= 1;
    let (mut store, disk) = made.open();
    assert_eq!(what(call(&mut store, Volume::root, &disk)), None);
    let (_, wrong) = look(&mut store, &disk, 9);
    assert_eq!(what(Err::<(), _>(wrong[&b""[..]])), list);
}

#[test]
fn a_pack_for_a_group_is_nobodys_here() {
    let mut plan = Plan::new();
    let inode = plan.file(0o644, "inline 0 0", b"it");
    let mut made = Made::new(&mut plan, &[inode], 1);
    let is_packs = |block: &[u8]| block.starts_with(b"TBTR") && block[7] == 1;
    let bytes = made.disk.bytes.borrow().clone();
    let tables = bytes.chunks(BLOCK).enumerate();
    for (number, _) in tables.filter(|(_, block)| is_packs(block)) {
        made.change(number, |block| {
            let count = usize::from(block[8]);
            for entry in block[64..].chunks_mut(80).take(count) {
                entry[16 + 60] |= 1 << 3;
            }
        });
    }
    let (mut store, disk) = made.open();
    let (all, wrong) = look(&mut store, &disk, 9);
    assert_eq!(all.len(), 1);
    assert_eq!(what(Err::<(), _>(wrong[&b""[..]])), Some("a blob is gone"));
}

#[test]
fn a_damaged_pack_does_not_hide_another() {
    for index in ["", "good", "stale"] {
        let mut plan = Plan::new();
        let one = plan.file(0o644, "inline 0 0", b"one");
        plan.pack(1);
        let two = plan.file(0o644, "inline 0 0", b"two");
        plan.pack(1);
        plan.directory(2, "flat", &[(b"1".to_vec(), one), (b"2".to_vec(), two)]);
        plan.pack(1);
        if !index.is_empty() {
            plan.index(index);
        }
        let made = Made {
            disk: Rubble::new(plan.make("sha256")),
            memory: Memory::new(),
        };
        let good = made.disk.bytes.borrow().clone();
        let is_pack = |(_, block): &(usize, &[u8])| block.starts_with(b"TPACK\0");
        let packs = good.chunks(BLOCK).enumerate().filter(is_pack);
        let packs: Vec<_> = packs.map(|(number, _)| number).collect();
        // The first is from when the volume was made.
        assert_eq!(packs.len(), 4);
        let mut memory = made.memory;
        for (pack, hurt) in packs[1..].iter().zip([Some(&b"1"[..]), Some(b"2"), None]) {
            // That it has a great many blobs.
            let at = pack * BLOCK;
            let mut bytes = good.clone();
            bytes[at + 48..at + 52].fill(0xff);
            mend(&mut bytes[at..at + BLOCK]);
            let disk = Rubble::new(bytes);
            let mut store = memory.open(disk.clone());
            let (all, wrong) = look(&mut store, &disk, 9);
            let Some(hurt) = hurt else {
                assert_eq!(wrong.len(), 1);
                assert_eq!(what(Err::<(), _>(wrong[&b""[..]])), Some("a pack's head"));
                continue;
            };
            assert_eq!(wrong.keys().collect::<Vec<_>>(), [hurt]);
            assert_eq!(what(Err::<(), _>(wrong[hurt])), Some("a pack's head"));
            assert_eq!(all.len(), 2);
        }
    }
}

#[test]
fn the_newer_superblock_that_is_whole_counts() {
    let mut plan = Plan::new();
    let inode = plan.file(0o644, "inline 0 0", b"it");
    let mut made = Made::new(&mut plan, &[inode], 1);
    let good = made.disk.bytes.borrow().clone();
    let generation = |n: usize| u64::from_le_bytes(good[n * BLOCK + 24..][..8].try_into().unwrap());
    let newer = usize::from(generation(1) > generation(0));
    let older = 1 - newer;
    let count = |made: &mut Made| {
        let (mut store, disk) = made.open();
        look(&mut store, &disk, 9).0.len()
    };
    assert_eq!(count(&mut made), 2);
    // The one before has an empty root; and what has a wrong checksum
    // doesn't count, however new it says that it is.
    made.disk.bytes.borrow_mut()[newer * BLOCK + 300] ^= 1;
    assert_eq!(count(&mut made), 1);
    made.disk.bytes.borrow_mut()[older * BLOCK + 300] ^= 1;
    assert_eq!(made.wrong(), Some("no Tessera volume"));
    made.disk.bytes.borrow_mut().copy_from_slice(&good);

    let last = (good.len() / BLOCK) as u64;
    let other = Some("a volume that is sealed or of another make");
    let bad = Some("a superblock");
    for (at, is, wrong) in [
        // Which make of it, and what one has to know to read it.
        (8, 2, other),
        (20, 1 | 2, other),
        (20, 1 << 31 | 1, other),
        (56, 512, other),
        // Names by one hash with the mark of another.
        (20, 0, bad),
        (2332, 0, bad),
        (2332, 2, bad),
        // As long as the disk, and longer.
        (48, last as u32, None),
        (48, last as u32 + 1, bad),
        (52, 1, bad),
        // A table that is beyond the disk.
        (84, 1, Some("a place beyond the disk")),
        (80, 0, Some("a table of inodes")),
    ] {
        made.change(newer, |block| {
            block[at..at + 4].copy_from_slice(&u32::to_le_bytes(is));
        });
        assert_eq!(made.wrong(), wrong, "{at} {is}");
        made.disk.bytes.borrow_mut().copy_from_slice(&good);
    }
}

/// The state that one start of the disk's driver has read is not what the
/// next one is held to; nor is it after something was damaged.
#[test]
fn a_wrong_read_does_not_stay_for_everybody() {
    let mut plan = Plan::new();
    let inode = plan.file(0o644, "inline 0 0", b"it");
    let mut made = Made::new(&mut plan, &[inode], 1);
    let good = made.disk.bytes.borrow().clone();
    let generation = |n: usize| u64::from_le_bytes(good[n * BLOCK + 24..][..8].try_into().unwrap());
    let newer = usize::from(generation(1) > generation(0));
    let short = |disk: &Rubble| Allowed {
        reads: 100,
        until: disk.reads.get() + 50,
    };
    let count = |store: &mut Store<'_>| {
        let root = store.root().unwrap();
        let mut names = 0;
        let each = |_: &[u8]| {
            names += 1;
            true
        };
        store.list(&root, &mut [0; 2], each).unwrap();
        names
    };
    for doubt in [false, true] {
        // As if the newer superblock was read wrong: the older one has no
        // file yet.
        made.disk.bytes.borrow_mut()[newer * BLOCK + 300] ^= 1;
        let (mut store, disk) = made.open();
        store.begins(short(&disk));
        assert_eq!(count(&mut store), 0);
        disk.bytes.borrow_mut().copy_from_slice(&good);
        store.begins(short(&disk));
        assert_eq!(count(&mut store), 0);
        if doubt {
            store.doubts();
        } else {
            disk.epoch.set(disk.epoch.get() + 1);
            disk.reads.set(disk.reads.get() + 100);
        }
        store.begins(short(&disk));
        assert_eq!(count(&mut store), 1);
    }
}

#[test]
fn an_inode_says_which_it_is() {
    let mut plan = Plan::new();
    let inode = plan.file(0o644, "inline 0 0", b"it");
    let mut made = Made::new(&mut plan, &[inode], 1);
    let number = made.block(|b| b.starts_with(b"TBTR") && b[7] == 0 && b[8] == 2);
    made.change(number, |block| block[64 + 148 + 4] ^= 1);
    let (mut store, disk) = made.open();
    let (all, wrong) = look(&mut store, &disk, 9);
    assert_eq!((all.len(), wrong.len()), (1, 1));
    let wrong = wrong.into_values().next().unwrap();
    assert_eq!(what(Err::<(), _>(wrong)), Some("an inode"));
}

#[test]
fn a_call_costs_what_it_may_and_no_more() {
    let mut plan = Plan::new();
    let bytes = Random(4).bytes(700_000);
    let file = plan.file(0o644, "list 262144 0", &bytes);
    let mut made = Made::new(&mut plan, &[file], 1);
    let (mut store, disk) = made.open();
    let node = find(&mut store, &disk, file);
    for reads in 0..200 {
        for (reads, time) in [(reads, u64::MAX), (1000, u64::from(reads))] {
            let mut store = made.memory.open(disk.clone());
            let before = disk.reads.get();
            let until = before.saturating_add(time);
            store.begins(Allowed { reads, until });
            let result = store.read(&node, 300_000).map(|run| match run {
                Run::Bytes(is) => bytes[300_000..].starts_with(is),
                Run::Noughts(_) => false,
            });
            let used = disk.reads.get() - before;
            assert_eq!(used, u64::from(store.reads()));
            assert!(used <= u64::from(reads).min(time));
            match result {
                Err(wrong) => assert_eq!(wrong, Wrong::TooMuch),
                Ok(right) => {
                    assert!(right && used > 5);
                    if time == u64::MAX {
                        continue;
                    }
                    // What it had is good for the next: no read more.
                    let before = disk.reads.get();
                    let from = 300_001;
                    assert_eq!(
                        some(&mut store, &disk, &node, from).unwrap()[..9],
                        bytes[from as usize..][..9]
                    );
                    assert_eq!(disk.reads.get(), before);
                    return;
                }
            }
        }
    }
    panic!("it was never enough");
}

#[test]
fn what_is_on_the_way_to_a_file_is_read_once() {
    let mut plan = Plan::new();
    let bytes = Random(8).bytes(200 * 512);
    // Two lists of a hundred chunks, each too long for the table of blocks.
    let file = plan.file(0o644, "tree 512 100", &bytes);
    let mut made = Made::new(&mut plan, &[file], 1);
    let (mut store, disk) = made.open();
    let node = find(&mut store, &disk, file);
    let before = disk.reads.get();
    assert!(whole(&mut store, &disk, &node).unwrap() == bytes);
    // The content is in 25 blocks or 26.
    let reads = disk.reads.get() - before;
    assert!(reads < 50, "{reads}");
}
