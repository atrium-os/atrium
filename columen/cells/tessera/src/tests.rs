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

use crate::packs::MOST_BLOB;
use crate::volume::{Node, Slot, Tessera};
use columen_files::blocks::{Blocks, Disk, Held, BLOCK};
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
        let out = here.with_extension(format!("volume-{}", std::process::id()));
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
        // Atrium's checker, where somebody has built it.
        if let Some(checker) = std::env::var_os("TESSERA_FSCK") {
            let out = Command::new(checker).arg(self.path()).output().unwrap();
            let said = String::from_utf8(out.stdout).unwrap();
            // How many links an inode has is not said by the plan.
            let bad = |line: &&str| line.starts_with("    - ") && !line.contains("nlink");
            assert_eq!(said.lines().find(bad), None);
            assert!(said.contains("result:"), "{said}");
        }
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
}

impl Rubble {
    fn new(bytes: Vec<u8>) -> Rubble {
        Rubble {
            bytes: Rc::new(RefCell::new(bytes)),
            memory: Rc::new(RefCell::new(vec![0; 64 * 1024])),
            reads: Rc::default(),
        }
    }
}

impl Disk for Rubble {
    fn sectors(&self) -> u64 {
        self.bytes.borrow().len() as u64 / 512
    }
    fn room(&self) -> usize {
        self.memory.borrow().len()
    }
    fn read(&mut self, first: u64, count: u64) -> bool {
        self.reads.set(self.reads.get() + 1);
        let (at, length) = (first as usize * 512, count as usize * 512);
        self.memory.borrow_mut()[..length].copy_from_slice(&self.bytes.borrow()[at..at + length]);
        true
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
            blobs: vec![vec![0; MOST_BLOB]; 4],
        }
    }

    fn open(&mut self, disk: Rubble) -> Tessera<'_, Rubble> {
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
fn call<'a, 'm, T>(
    store: &'a mut Store<'m>,
    it: impl FnOnce(&'a mut Store<'m>) -> Result<T, Wrong>,
    reads: &Rubble,
) -> Result<T, Wrong> {
    let before = reads.reads.get();
    store.begins(MUCH);
    let result = it(store);
    assert!(reads.reads.get() - before <= u64::from(MUCH.reads));
    result
}

/// The bytes of a file from there on, some at least.
fn some(store: &mut Store<'_>, disk: &Rubble, node: &Node, from: u64) -> Result<Vec<u8>, Wrong> {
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

fn whole(store: &mut Store<'_>, disk: &Rubble, node: &Node) -> Result<Vec<u8>, Wrong> {
    let mut all = Vec::new();
    while (all.len() as u64) < store.facts(node).size {
        all.extend(some(store, disk, node, all.len() as u64)?);
        assert!(all.len() <= 1 << 24);
    }
    Ok(all)
}

/// The names in a directory, so many a call.
fn names(
    store: &mut Store<'_>,
    disk: &Rubble,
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
fn look(store: &mut Store<'_>, disk: &Rubble, most: usize) -> (Tree, BTreeMap<Vec<u8>, Wrong>) {
    let (mut all, mut wrong) = (Tree::new(), BTreeMap::new());
    let mut left = Vec::new();
    match call(store, Volume::root, disk) {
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
            Kind::File | Kind::Link if facts.size <= 1 << 24 => whole(store, disk, &node),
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

/// Hold a plan against both readers.
fn agrees(plan: &Plan, wanted: &Tree, hash: &str, random: &mut Random) -> Vec<u8> {
    let volume = plan.make(hash);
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
                file("list 262144 0", random.bytes(300_000)),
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
