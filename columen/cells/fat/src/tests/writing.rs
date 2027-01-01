//! Changes, against a model and with the power gone at any moment.

use super::*;
use crate::desk::{Desk, Draft};
use columen_files::{Held as Has, How};

/// Everything that there is: a file's bytes, or nothing for a directory.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

const TIME: u64 = 1_700_000_001_000_000_000;

struct Writer {
    fat: Fat<'static, Stick>,
    bytes: Bytes,
    written: Written,
    epoch: Rc<Cell<u64>>,
    allowed: Allowed,
    held: Vec<Node>,
    drafts: Vec<Draft>,
    /// How often it was told to ask again.
    again: u32,
}

fn opens(bytes: Vec<u8>) -> Writer {
    let bytes = shared(bytes);
    let written: Written = Rc::new(RefCell::new(vec![Vec::new()]));
    let epoch = Rc::new(Cell::new(1));
    let stick = Stick {
        bytes: Rc::clone(&bytes),
        memory: RefCell::new(vec![0; 64 << 10]),
        epoch: Rc::clone(&epoch),
        seen: Cell::new(1),
        log: Rc::default(),
        writes: true,
        written: Rc::clone(&written),
    };
    let blocks = Blocks::new(stick, room(Held::NONE, 64));
    let desk = Box::leak(Box::new(Desk::NONE));
    let fat = Fat::new(blocks, room(0, LETTERS), room(0, PIECE)).with_desk(desk);
    Writer {
        fat,
        bytes,
        written,
        epoch,
        allowed: ENOUGH,
        held: Vec::new(),
        drafts: Vec::new(),
        again: 0,
    }
}

impl Writer {
    /// Ask until there is an answer, as the service and its client do.
    fn asks<T>(
        &mut self,
        mut call: impl FnMut(&mut Fat<'static, Stick>) -> Result<T, Wrong>,
    ) -> Result<T, Wrong> {
        let mut since = None;
        for _ in 0..100_000 {
            self.fat.begins(self.allowed);
            match call(&mut self.fat) {
                Err(Wrong::Later) => self.again += 1,
                Err(Wrong::NoBlocks) => {
                    self.fat.begins(self.allowed);
                    let nodes = self.held.iter().map(Has::Node);
                    let held = nodes.chain(self.drafts.iter().map(Has::Draft));
                    since = self.fat.frees(since, held).unwrap();
                    if since.is_none() {
                        return Err(Wrong::NoBlocks);
                    }
                }
                other => return other,
            }
        }
        panic!("it never ends")
    }

    fn at(&mut self, path: &str) -> Result<Node, Wrong> {
        let mut node = self.asks(|fat| fat.root())?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            node = self.asks(|fat| fat.child(&node, name.as_bytes()))?;
        }
        Ok(node)
    }

    fn above(&mut self, path: &str) -> Result<(Node, String), Wrong> {
        let (above, name) = path.rsplit_once('/').unwrap();
        Ok((self.at(above)?, name.to_owned()))
    }

    fn begins(&mut self, file: Option<&Node>) -> Result<Draft, Wrong> {
        let draft = self.asks(|fat| fat.drafts(file))?;
        self.drafts.push(draft);
        Ok(draft)
    }

    fn puts(&mut self, draft: &Draft, at: u64, bytes: &[u8]) -> Result<(), Wrong> {
        let mut done = 0;
        while done < bytes.len() {
            let now = &bytes[done..bytes.len().min(done + 2048)];
            let count = self.asks(|fat| fat.writes(0, &mut { *draft }, at + done as u64, now))?;
            assert!(count > 0 && count <= now.len());
            done += count;
        }
        Ok(())
    }

    fn keeps(&mut self, draft: &Draft, path: &str, how: How) -> Result<Facts, Wrong> {
        let (above, name) = self.above(path)?;
        let name = name.as_bytes();
        self.asks(|fat| fat.keeps(0, &mut { *draft }, (&above, name), how, false, TIME))
    }

    fn closes(&mut self, draft: &Draft) {
        self.drafts.retain(|has| has != draft);
    }

    /// A file with these bytes.
    fn makes(&mut self, path: &str, bytes: &[u8], how: How) -> Result<Facts, Wrong> {
        let draft = self.begins(None)?;
        let done = self.puts(&draft, 0, bytes);
        let done = done.and_then(|()| self.keeps(&draft, path, how));
        self.closes(&draft);
        done
    }

    fn makes_directory(&mut self, path: &str) -> Result<(), Wrong> {
        let (above, name) = self.above(path)?;
        self.asks(|fat| fat.makes_directory((&above, name.as_bytes()), TIME))
    }

    fn removes(&mut self, path: &str) -> Result<(), Wrong> {
        let (above, name) = self.above(path)?;
        self.asks(|fat| fat.removes((&above, name.as_bytes()), TIME))
    }

    fn moves(&mut self, path: &str, new: &str, how: How) -> Result<(), Wrong> {
        let (above, name) = self.above(path)?;
        let (to, new) = self.above(new)?;
        let (name, new) = (name.as_bytes(), new.as_bytes());
        self.asks(|fat| fat.moves((&above, name), (&to, new), how, TIME))
    }

    /// Go on until there is nothing to be done.
    fn tidies(&mut self) {
        for _ in 0..10_000 {
            self.fat.begins(self.allowed);
            let nodes = self.held.iter().map(Has::Node);
            let held = nodes.chain(self.drafts.iter().map(Has::Draft));
            if !self.fat.tends(held).unwrap() {
                return;
            }
        }
        panic!("it never ends")
    }

    fn content(&mut self, node: &Node) -> Result<Vec<u8>, Wrong> {
        content(&mut self.fat, node)
    }

    fn image(&self) -> Vec<u8> {
        self.bytes.borrow().clone()
    }
}

fn content(fat: &mut Fat<'static, Stick>, node: &Node) -> Result<Vec<u8>, Wrong> {
    let size = fat.facts(node).size;
    let mut all = Vec::new();
    while (all.len() as u64) < size {
        fat.begins(ENOUGH);
        match fat.read(node, all.len() as u64)? {
            Run::Bytes(bytes) => all.extend_from_slice(bytes),
            Run::Noughts(count) => all.resize(all.len() + count as usize, 0),
        }
    }
    Ok(all)
}

fn plain(tree: BTreeMap<String, (u64, Option<Vec<u8>>)>) -> Tree {
    let each = tree.into_iter();
    each.map(|(path, (_, content))| (path, content)).collect()
}

/// What each reader finds on a volume, which has to be the same.
fn found(reader: &mut Reader, bytes: &Bytes) -> Tree {
    reader.epoch.set(reader.epoch.get() + 1);
    reader.fat.begins(ENOUGH);
    let own = plain(reader.tree());
    let theirs = plain(Other::on(&bytes.borrow()).tree());
    assert!(own == theirs, "{:?} {:?}", own.keys(), theirs.keys());
    own
}

/// Which clusters are used by what is named, each by one alone; those that
/// are marked as used and are nobody's; and whether the volume says that it
/// is in use.
fn owners(bytes: &[u8]) -> (BTreeMap<u32, String>, Vec<u32>, bool) {
    let block: [u8; 512] = bytes[..512].try_into().unwrap();
    let is_ex = Layout::is_ex(&block);
    let size = bytes.len() as u64;
    let layout = if is_ex {
        Layout::of_ex(&block, size).unwrap()
    } else {
        Layout::of_fat(&block, size).unwrap()
    };
    let mut reader = reads(&shared(bytes.to_vec()));
    let stick = Stick {
        bytes: shared(bytes.to_vec()),
        memory: RefCell::new(vec![0; 4096]),
        epoch: Rc::new(Cell::new(1)),
        seen: Cell::new(1),
        log: Rc::default(),
        writes: false,
        written: Rc::default(),
    };
    let mut blocks = Blocks::new(stick, room(Held::NONE, 16));
    let mut after = |cluster: u32| {
        blocks.begins(ENOUGH);
        next(&mut blocks, &layout, cluster).unwrap()
    };
    let is_open = says_in_use(bytes, layout.format, layout.table as usize);
    let mut all: BTreeMap<u32, String> = BTreeMap::new();
    let mut takes = |chain: Chain, bytes: Option<u64>, who: &str| {
        let count = bytes.map(|bytes| bytes.div_ceil(layout.cluster));
        let (mut n, mut at) = (0, chain.first);
        while at != 0 && (!chain.flat || Some(n) < count) {
            let was = all.insert(at, who.to_owned());
            assert_eq!(was, None, "{at} is {who}'s too");
            n += 1;
            at = match after(at) {
                _ if chain.flat => at + 1,
                Next::Is(next) => next,
                Next::End => 0,
                other => panic!("{who} {at} {other:?}"),
            };
        }
        // A directory that grows has the next cluster before it says so.
        let grows = is_open && bytes.is_some_and(|bytes| bytes % layout.cluster == 0);
        let is_right = count.is_none_or(|count| count == n || grows && count < n);
        assert!(is_right, "{who} {count:?} {n}");
    };
    let root = reader.fat.root().unwrap();
    let chain = |first| Chain { first, flat: false };
    if let Root::Chain(first) = layout.root {
        takes(chain(first), None, "the root");
    }
    if is_ex {
        let marks = ex_places(bytes);
        let entry = |at: usize, by: usize| {
            u32::from_le_bytes(bytes[marks.root + at + by..][..4].try_into().unwrap())
        };
        takes(chain(entry(0, 20)), Some(entry(0, 24).into()), "the map");
        takes(chain(entry(32, 20)), Some(entry(32, 24).into()), "the case");
    }
    let mut ups = Vec::new();
    let mut open = vec![(String::new(), root)];
    while let Some((path, directory)) = open.pop() {
        for name in reader.names(&directory).unwrap() {
            reader.fat.begins(ENOUGH);
            let node = reader.fat.child(&directory, name.as_bytes()).unwrap();
            let path = format!("{path}/{name}");
            let is_directory = node.is_directory();
            let size = (!is_directory || is_ex).then_some(node.item.size);
            takes(node.item.chain, size, &path);
            if is_directory {
                let above = directory.item.chain.first;
                let above = if directory.is_root { 0 } else { above };
                ups.push((node.item.chain.first, above));
                open.push((path, node));
            }
        }
    }
    let mut lost = Vec::new();
    let map = is_ex.then(|| {
        let marks = ex_places(bytes);
        let first = u32::from_le_bytes(bytes[marks.root + 20..][..4].try_into().unwrap());
        layout.at(first).unwrap() as usize
    });
    for cluster in 2..layout.clusters + 2 {
        let n = cluster as usize - 2;
        let used = match map {
            // The map lies in one piece in the volumes made here.
            Some(map) => bytes[map + n / 8] >> (n % 8) & 1 != 0,
            None => after(cluster) != Next::Free,
        };
        assert!(
            used || !all.contains_key(&cluster),
            "{cluster} is not marked"
        );
        if used && !all.contains_key(&cluster) {
            lost.push(cluster);
        }
    }
    let table = layout.table as usize;
    let in_use = says_in_use(bytes, layout.format, table);
    if !is_ex {
        for (first, above) in ups.into_iter().filter(|_| !in_use) {
            let at = layout.at(first).unwrap() as usize + 32;
            let half = |by| u32::from(u16::from_le_bytes([bytes[at + by], bytes[at + by + 1]]));
            assert_eq!(&bytes[at..at + 3], b".. ");
            assert_eq!(half(26) | half(20) << 16, above, "the way up of {first}");
        }
        let apart = layout.apart as usize;
        let (one, other) = (
            &bytes[table..table + apart],
            &bytes[table + apart..][..apart],
        );
        // One has it a moment before the other; and of one that was closed
        // only the entries that say so may differ.
        assert!(in_use || one[8..] == other[8..], "the tables differ");
        assert!(in_use || one[..2] == other[..2], "the tables differ");
    }
    (all, lost, in_use)
}

fn says_in_use(bytes: &[u8], format: Format, table: usize) -> bool {
    match format {
        Format::Ex => bytes[106] & 2 != 0,
        Format::Twelve => bytes[37] & 1 != 0,
        Format::Sixteen => bytes[table + 3] & 0x80 == 0,
        Format::ThirtyTwo => bytes[table + 7] & 8 == 0,
    }
}

const LONGER: [&str; 6] = [
    "short",
    "SHOUTED.TXT",
    "a name of some length.txt",
    "a name of some length.text",
    "a name that has so many letters that its entries are more than those that one sector \
     has room for, in the older formats, in which each of them has thirteen, and there may \
     be twenty.txt",
    "ein süßer Name mit Umlauten und 日本語.dat",
];

/// Change things at random and hold what is found to a model.
fn plays(kind: (Format, u32, u8, usize), seed: u64, rounds: u32, allowed: Allowed) {
    let mut random = Random(seed);
    let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
    writer.allowed = allowed;
    let mut reader = reads(&writer.bytes);
    let mut model = Tree::new();
    // What somebody has open, and what is to be in it.
    let mut held: Vec<(Node, Vec<u8>)> = Vec::new();
    let most = (u64::from(kind.1) * u64::from(kind.2) * 512 / 40).min(200_000);
    let mut did = [0u32; 8];
    for round in 0..rounds {
        let mut directories: Vec<String> = vec![String::new()];
        directories.extend(
            model
                .iter()
                .filter(|(_, c)| c.is_none())
                .map(|(p, _)| p.clone()),
        );
        let paths: Vec<String> = model.keys().cloned().collect();
        let files: Vec<&String> = paths.iter().filter(|path| model[*path].is_some()).collect();
        let above = &directories[random.below(directories.len() as u64) as usize];
        let new = LONGER[random.below(6) as usize];
        let path = format!("{above}/{}{new}", random.below(7));
        let has = model.get(&path).cloned();
        let what = random.below(8) as usize;
        match what {
            0 | 1 => {
                let content = random.bytes(random.0 as usize % most as usize);
                let made = writer.makes(&path, &content, How::Any);
                match has {
                    Some(None) => assert_eq!(made, Err(Wrong::NotThat)),
                    _ => {
                        assert_eq!(made.unwrap().size, content.len() as u64);
                        model.insert(path, Some(content));
                    }
                }
            }
            2 => {
                let made = writer.makes_directory(&path);
                if has.is_some() {
                    assert_eq!(made, Err(Wrong::There));
                } else {
                    made.unwrap();
                    model.insert(path, None);
                }
            }
            3 if !paths.is_empty() => {
                let path = &paths[random.below(paths.len() as u64) as usize];
                let below = format!("{path}/");
                let is_full = paths.iter().any(|path| path.starts_with(&below));
                let gone = writer.removes(path);
                if is_full {
                    assert_eq!(gone, Err(Wrong::NotEmpty));
                } else {
                    gone.unwrap();
                    model.remove(path);
                }
            }
            4 if !paths.is_empty() => {
                let from = &paths[random.below(paths.len() as u64) as usize];
                let how = [How::New, How::Any][random.below(2) as usize];
                let moved = writer.moves(from, &path, how);
                let below = format!("{from}/");
                let content = model[from].clone();
                if content.is_none() && (*above == *from || above.starts_with(&below)) {
                    assert_eq!(moved, Err(Wrong::NotThat), "{from} {path}");
                } else if *from == path {
                    moved.unwrap();
                } else if has.is_some() && how == How::New {
                    assert_eq!(moved, Err(Wrong::There));
                } else if has.is_some() && (content.is_none() || has == Some(None)) {
                    assert_eq!(moved, Err(Wrong::NotThat));
                } else {
                    moved.unwrap();
                    let all: Vec<String> = paths
                        .iter()
                        .filter(|path| *path == from || path.starts_with(&below))
                        .cloned()
                        .collect();
                    for was in all {
                        let content = model.remove(&was).unwrap();
                        model.insert(format!("{path}{}", &was[from.len()..]), content);
                    }
                }
            }
            5 if !files.is_empty() => {
                // A change of a file, here and there.
                let path = files[random.below(files.len() as u64) as usize].clone();
                let node = writer.at(&path).unwrap();
                let draft = writer.begins(Some(&node)).unwrap();
                let mut content = model[&path].clone().unwrap();
                for _ in 0..random.below(4) {
                    let at = random.below(content.len() as u64 + most / 8 + 1) as usize;
                    if random.below(3) == 0 {
                        writer
                            .asks(|fat| fat.cuts(0, &mut { draft }, at as u64))
                            .unwrap();
                        content.resize(at, 0);
                    } else {
                        let count = 1 + random.below(3000) as usize;
                        let more = random.bytes(count);
                        writer.puts(&draft, at as u64, &more).unwrap();
                        content.resize(content.len().max(at + more.len()), 0);
                        content[at..at + more.len()].copy_from_slice(&more);
                    }
                    if random.below(3) == 0 {
                        let node = writer.asks(|fat| fat.rests(0, &mut { draft })).unwrap();
                        assert!(writer.content(&node).unwrap() == content);
                    }
                }
                let kept = writer.keeps(&draft, &path, How::Same).unwrap();
                assert_eq!(kept.size, content.len() as u64);
                writer.closes(&draft);
                model.insert(path, Some(content));
            }
            6 if !files.is_empty() && held.len() < 6 => {
                let path = files[random.below(files.len() as u64) as usize];
                let node = writer.at(path).unwrap();
                held.push((node, model[path].clone().unwrap()));
                writer.held.push(node);
            }
            7 => writer.tidies(),
            _ if !held.is_empty() => {
                let which = random.below(held.len() as u64) as usize;
                let (node, content) = held.swap_remove(which);
                writer.held.swap_remove(which);
                assert!(writer.content(&node).unwrap() == content);
            }
            _ => {}
        }
        did[what] += 1;
        let now = found(&mut reader, &writer.bytes);
        assert!(now == model, "{kind:?} {seed} {round} {what}");
        for (node, content) in &held {
            assert!(writer.content(node).unwrap() == *content, "{round} {what}");
        }
    }
    writer.held.clear();
    writer.tidies();
    let (_, lost, in_use) = owners(&writer.bytes.borrow());
    assert_eq!((lost, in_use), (Vec::new(), false), "{kind:?} {seed}");
}

const FEW: Allowed = Allowed {
    reads: 100,
    until: u64::MAX,
};

#[test]
fn changes_are_what_a_model_says() {
    for (n, kind) in KINDS.into_iter().enumerate() {
        plays(kind, 40 + n as u64, 60, ENOUGH);
    }
}

#[test]
fn changes_that_take_many_calls_are_the_same() {
    for kind in [KINDS[0], KINDS[3], KINDS[6], KINDS[7]] {
        plays(kind, 7, 60, FEW);
    }
}

// The power.

/// What may be on the disk if the power goes at any moment after `base`.
/// Each is given to `check` as bytes that are put back afterwards.
fn cuts(
    base: Vec<u8>,
    written: &[Vec<(usize, [u8; 512])>],
    random: &mut Random,
    mut check: impl FnMut(&Bytes),
) -> usize {
    let bytes = shared(base);
    let mut count = 0;
    for between in written {
        // What each sector may be: as before, or as it was written at any
        // time since.
        let mut sectors: BTreeMap<usize, Vec<[u8; 512]>> = BTreeMap::new();
        for (at, sector) in between {
            let now = bytes.borrow()[at * 512..][..512].try_into().unwrap();
            sectors
                .entry(*at)
                .or_insert_with(|| vec![now])
                .push(*sector);
        }
        let all: usize = sectors
            .values()
            .map(Vec::len)
            .try_fold(1usize, |all, n| {
                all.checked_mul(n).filter(|all| *all <= 256)
            })
            .unwrap_or(usize::MAX);
        let tries = if all == usize::MAX { 24 } else { all };
        for n in 0..tries {
            let mut n = n;
            for (at, ways) in &sectors {
                let way = if all == usize::MAX {
                    // Sometimes nearly all, sometimes a few.
                    let few = random.below(4) == 0;
                    if few == (n % 2 == 0) {
                        0
                    } else {
                        ways.len() - 1
                    }
                } else {
                    let way = n % ways.len();
                    n /= ways.len();
                    way
                };
                bytes.borrow_mut()[at * 512..][..512].copy_from_slice(&ways[way]);
            }
            check(&bytes);
            count += 1;
        }
        for (at, ways) in &sectors {
            bytes.borrow_mut()[at * 512..][..512].copy_from_slice(ways.last().unwrap());
        }
    }
    count
}

/// A volume with a few files, on which one change is made; and what may be
/// there if the power goes.
fn cut(
    kind: (Format, u32, u8, usize),
    prepare: impl Fn(&mut Writer),
    change: impl Fn(&mut Writer),
    both: bool,
) {
    let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
    prepare(&mut writer);
    writer.tidies();
    let base = writer.image();
    let mut reader = reads(&writer.bytes);
    let before = found(&mut reader, &writer.bytes);
    *writer.written.borrow_mut() = vec![Vec::new()];
    change(&mut writer);
    writer.tidies();
    let after = found(&mut reader, &writer.bytes);
    assert!(before != after);
    let mut union = before.clone();
    union.extend(after.clone());
    let written = writer.written.borrow().clone();
    let mut random = Random(11);
    let mut seen = [0; 3];
    let mut last = None;
    let table = writer.at("").unwrap().volume.table as usize;
    let count = cuts(base, &written, &mut random, |bytes| {
        let (_, reader) = last.get_or_insert_with(|| ((), reads(bytes)));
        let now = found(reader, bytes);
        let which = if now == before {
            0
        } else if now == after {
            1
        } else {
            assert!(both && now == union, "{kind:?} {:?}", now.keys());
            2
        };
        seen[which] += 1;
        // What has a name has all that it says and shares it with nobody,
        // but for what has two names; and one that says that it was closed
        // has nothing that is lost.
        let bytes = bytes.borrow();
        let is_closed = !says_in_use(&bytes, kind.0, table);
        assert!(!is_closed || which != 2, "{kind:?}");
        if which != 2 {
            let (_, lost, _) = owners(&bytes);
            assert!(!is_closed || lost.is_empty(), "{kind:?} {lost:?}");
        }
    });
    assert!(count > 4 && seen[0] > 0 && seen[1] > 0, "{kind:?} {seen:?}");
    assert_eq!(both, seen[2] > 0, "{kind:?} {seen:?}");
    let (_, lost, in_use) = owners(&writer.bytes.borrow());
    assert_eq!((lost, in_use), (Vec::new(), false), "{kind:?}");
}

const SMALL: [(Format, u32, u8, usize); 4] = [
    (Format::Twelve, 300, 1, 0),
    (Format::Sixteen, 4200, 1, 3),
    (Format::ThirtyTwo, 65_600, 1, 0),
    (Format::Ex, 300, 1, 5),
];

/// A name whose entries take two sectors for certain in the older formats,
/// and one that does in exFAT.
fn longest() -> String {
    "n".repeat(250)
}

#[test]
fn a_new_file_is_there_whole_or_not_at_all() {
    for kind in SMALL {
        for name in [
            "/NEW",
            "/a new one with a longer name",
            &format!("/{}", longest()),
        ] {
            let content = Random(1).bytes(1700);
            cut(
                kind,
                |writer| {
                    writer.makes("/first", &[1; 700], How::New).unwrap();
                },
                |writer| {
                    writer.makes(name, &content, How::New).unwrap();
                },
                false,
            );
        }
    }
}

/// Behind the end of a directory there can be anything, and what is new may
/// have to begin a little behind it, in the next sector.
#[test]
fn what_is_behind_the_end_of_a_directory_does_not_come_back() {
    for kind in [SMALL[0], SMALL[1], (Format::Ex, 300, 8, 5)] {
        for files in 0..16 {
            // Three entries or four, or two sectors.
            let long = if files % 3 == 0 {
                longest()
            } else {
                "a name of thirty letters or so".to_owned()
            };
            cut(
                kind,
                |writer| {
                    for n in 0..files {
                        writer.makes(&format!("/F{n}"), &[], How::New).unwrap();
                    }
                    writer.makes("/GHOST", &[], How::New).unwrap();
                    writer.tidies();
                    let root = writer.at("").unwrap();
                    let layout = root.volume;
                    let at = match layout.root {
                        Root::Fixed(at, _) => at,
                        Root::Chain(first) => layout.at(first).unwrap(),
                    } as usize;
                    let mut bytes = writer.bytes.borrow_mut();
                    let all = &mut bytes[at..at + 7 * 512];
                    let end = all.chunks(32).position(|entry| entry[0] == 0).unwrap() * 32;
                    let set = if kind.0 == Format::Ex { 96 } else { 32 };
                    let ghost = all[end - set..end].to_vec();
                    all[end - set..].fill(0);
                    for place in all[end - set + 32..].chunks_exact_mut(set) {
                        place.copy_from_slice(&ghost);
                    }
                    writer.epoch.set(writer.epoch.get() + 1);
                },
                |writer| {
                    writer.makes(&format!("/{long}"), &[], How::New).unwrap();
                },
                false,
            );
        }
    }
}

#[test]
fn a_file_that_is_replaced_is_the_old_one_or_the_new_one() {
    for kind in SMALL {
        for name in [
            "/FILE",
            "/a file with a longer name",
            &format!("/{}", longest()),
        ] {
            let content = Random(2).bytes(1500);
            // In exFAT entries in two sectors can't be changed at once, but
            // the name is the same: a reader sees one of the two.
            let is_long = kind.0 == Format::Ex && name.len() > 200;
            if is_long {
                continue;
            }
            cut(
                kind,
                |writer| {
                    writer.makes(name, &[1; 1100], How::New).unwrap();
                },
                |writer| {
                    writer.makes(name, &content, How::Any).unwrap();
                },
                false,
            );
        }
    }
}

#[test]
fn what_is_removed_is_there_or_gone() {
    for kind in SMALL {
        for name in [
            "/FILE",
            "/a file with a longer name",
            &format!("/{}", longest()),
        ] {
            cut(
                kind,
                |writer| {
                    writer.makes(name, &[1; 1100], How::New).unwrap();
                    writer.makes("/other", &[2; 1100], How::New).unwrap();
                },
                |writer| writer.removes(name).unwrap(),
                false,
            );
        }
        cut(
            kind,
            |writer| writer.makes_directory("/inner").unwrap(),
            |writer| writer.removes("/inner").unwrap(),
            false,
        );
    }
}

#[test]
fn a_new_directory_is_there_or_not() {
    for kind in SMALL {
        cut(
            kind,
            |writer| writer.makes_directory("/inner").unwrap(),
            |writer| writer.makes_directory("/inner/a deeper one").unwrap(),
            false,
        );
    }
}

#[test]
fn what_moves_has_one_name_or_the_other_or_both() {
    for kind in SMALL {
        // Within one sector.
        cut(
            kind,
            |writer| {
                writer.makes("/one", &[1; 1100], How::New).unwrap();
            },
            |writer| writer.moves("/one", "/two", How::New).unwrap(),
            false,
        );
        cut(
            kind,
            |writer| {
                writer.makes_directory("/inner").unwrap();
                writer.makes("/one", &[1; 1100], How::New).unwrap();
            },
            |writer| writer.moves("/one", "/inner/two", How::New).unwrap(),
            true,
        );
        // In place of another file: that one is gone when the new one has
        // its name.
        cut(
            kind,
            |writer| {
                writer.makes("/one", &[1; 1100], How::New).unwrap();
                writer.makes("/two", &[2; 900], How::New).unwrap();
            },
            |writer| writer.moves("/one", "/two", How::Any).unwrap(),
            false,
        );
    }
}

#[test]
fn a_directory_that_grows_loses_nothing() {
    for kind in SMALL {
        // One cluster has room for sixteen entries, less those that lead up.
        let name = |n: u32| format!("/inner/{n} is the number of this");
        cut(
            kind,
            |writer| {
                writer.makes_directory("/inner").unwrap();
                let full = if kind.0 == Format::Ex { 4 } else { 3 };
                for n in 0..full {
                    writer.makes(&name(n), &[], How::New).unwrap();
                }
            },
            |writer| {
                for n in 7..8 {
                    writer.makes(&name(n), &[9; 600], How::New).unwrap();
                }
            },
            false,
        );
    }
}

#[test]
fn a_handle_of_a_directory_goes_on_when_it_grows_or_moves() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        writer.makes_directory("/one").unwrap();
        writer.makes_directory("/two").unwrap();
        let handle = writer.at("/one").unwrap();
        writer.held.push(handle);
        for n in 0..30 {
            let draft = writer.begins(None).unwrap();
            let name = format!("number {n}");
            let name = (&handle, name.as_bytes());
            writer
                .asks(|fat| fat.keeps(0, &mut { draft }, name, How::New, false, TIME))
                .unwrap();
            writer.closes(&draft);
            if n == 10 {
                writer.moves("/one", "/two/three", How::New).unwrap();
            }
        }
        let mut names = 0;
        writer.fat.begins(ENOUGH);
        writer
            .fat
            .list(&handle, &mut [0; 2], |_| {
                names += 1;
                true
            })
            .unwrap();
        assert_eq!(names, 30, "{kind:?}");
        assert!(writer.at("/two/three/number 29").is_ok());
        // One that was removed can't be changed.
        for n in 0..30 {
            writer.removes(&format!("/two/three/number {n}")).unwrap();
        }
        writer.removes("/two/three").unwrap();
        let made = writer.asks(|fat| fat.makes_directory((&handle, b"a"), TIME));
        assert_eq!(made, Err(Wrong::Nothing), "{kind:?}");
        writer.held.clear();
        writer.tidies();
        let (_, lost, in_use) = owners(&writer.bytes.borrow());
        assert_eq!((lost, in_use), (Vec::new(), false), "{kind:?}");
    }
}

#[test]
fn a_directory_does_not_go_into_itself() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        for path in ["/a", "/a/b", "/a/b/c", "/d"] {
            writer.makes_directory(path).unwrap();
        }
        for (from, to) in [
            ("/a", "/a/x"),
            ("/a", "/a/b/x"),
            ("/a", "/a/b/c/x"),
            ("/a/b", "/a/b/c/x"),
        ] {
            assert_eq!(writer.moves(from, to, How::New), Err(Wrong::NotThat));
        }
        // By a handle that was found when it was somewhere else.
        let handle = writer.at("/a/b").unwrap();
        writer.moves("/a/b", "/d/b", How::New).unwrap();
        let root = writer.fat.root().unwrap();
        let moved = writer.asks(|fat| fat.moves((&root, b"d"), (&handle, b"x"), How::New, TIME));
        assert_eq!(moved, Err(Wrong::Changed));
        let handle = writer.at("/d/b").unwrap();
        let moved = writer.asks(|fat| fat.moves((&root, b"d"), (&handle, b"x"), How::New, TIME));
        assert_eq!(moved, Err(Wrong::NotThat));
        let file = writer.moves("/d", "/a/d", How::New);
        assert_eq!(file, Ok(()));
        let mut reader = reads(&writer.bytes);
        let all: Vec<String> = found(&mut reader, &writer.bytes).into_keys().collect();
        assert_eq!(all, ["/a", "/a/d", "/a/d/b", "/a/d/b/c"]);
    }
}

#[test]
fn a_volume_that_was_not_closed_is_written_and_nothing_of_it_is_freed() {
    for kind in SMALL {
        let mut bytes = volume(kind.0, kind.1, kind.2, kind.3);
        let mut other = Other::on(&bytes);
        assert!(other.makes("", "one", false, 0) && other.makes("", "two", false, 0));
        assert!(other.writes("/one", 0, &[7; 2000], 0) && other.writes("/two", 0, &[8; 10], 0));
        other.done(&mut bytes);
        // Both have one chain.
        let mut reader = reads(&shared(bytes.clone()));
        let one = reader.at("one").unwrap();
        let two = reader.at("two").unwrap();
        let mut item = two.item;
        item.chain = one.item.chain;
        (item.size, item.written) = (2000, 2000);
        let mut set = making_of(&bytes, &item);
        if kind.0 == Format::Ex {
            crate::making::says_ex(&mut set, &item);
        } else {
            crate::making::says_old(set.last_mut().unwrap(), &item);
        }
        for (at, entry) in item.spot.all().zip(&set) {
            put(&mut bytes, at as usize, entry);
        }
        // And the volume says that it is in use.
        let table = u16::from_le_bytes([bytes[14], bytes[15]]) as usize * 512;
        match kind.0 {
            Format::Ex => bytes[106] |= 2,
            Format::Twelve => bytes[37] |= 1,
            Format::Sixteen => bytes[table + 3] &= 0x7f,
            Format::ThirtyTwo => bytes[table + 7] &= 0xf7,
        }
        let mut writer = opens(bytes);
        assert_eq!(writer.fat.notes(), None, "{kind:?}");
        writer.removes("/one").unwrap();
        // The log says so, once.
        let said = "the volume was not closed: nothing on it is freed";
        assert_eq!(writer.fat.notes(), Some(said), "{kind:?}");
        writer.tidies();
        let more = Random(3).bytes(40_000);
        writer.makes("/new", &more, How::New).unwrap();
        writer.makes("/new", &more[1..], How::Any).unwrap();
        writer.tidies();
        let mut reader = reads(&writer.bytes);
        let tree = found(&mut reader, &writer.bytes);
        assert!(tree["/two"] == Some(vec![7; 2000]), "{kind:?}");
        assert!(tree["/new"].as_deref() == Some(&more[1..]), "{kind:?}");
        let (_, _, in_use) = owners(&writer.bytes.borrow());
        assert!(in_use, "{kind:?}");
        assert_eq!(writer.fat.notes(), None, "{kind:?}");
        // One that was closed is nothing to speak of.
        let mut closed = opens(volume(kind.0, kind.1, kind.2, kind.3));
        closed.makes("/new", b"new", How::New).unwrap();
        closed.tidies();
        closed.makes("/more", b"more", How::New).unwrap();
        assert_eq!(closed.fat.notes(), None, "{kind:?}");
    }
}

/// A draft that is lost keeps its clusters, and only a checker finds them.
#[test]
fn a_volume_that_lost_something_is_not_closed() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        let draft = writer.begins(None).unwrap();
        writer.puts(&draft, 0, &[1; 3000]).unwrap();
        // With this it is on the disk.
        writer.makes("/before", &[], How::New).unwrap();
        // This isn't, when the driver is another one.
        writer.puts(&draft, 3000, &[1; 3000]).unwrap();
        writer.epoch.set(writer.epoch.get() + 1);
        writer.drafts.clear();
        writer.makes("/file", &[2; 2000], How::New).unwrap();
        writer.tidies();
        let (_, lost, in_use) = owners(&writer.bytes.borrow());
        assert!(!lost.is_empty() && in_use, "{kind:?} {lost:?} {in_use}");
    }
}

/// The entries that this has on the disk.
fn making_of(bytes: &[u8], item: &crate::directory::Item) -> Vec<Entry> {
    let all = item.spot.all();
    all.map(|at| bytes[at as usize..][..32].try_into().unwrap())
        .collect()
}

#[test]
fn a_full_volume_says_so_and_has_room_again() {
    for kind in [
        KINDS[0],
        (Format::Sixteen, 4200, 1, 3),
        (Format::Ex, 300, 1, 5),
    ] {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        let all = u64::from(kind.1) * u64::from(kind.2) * 512;
        let half = vec![5; all as usize / 2 - 20_000];
        writer.makes("/one", &half, How::New).unwrap();
        writer.makes("/two", &half, How::New).unwrap();
        let third = writer.makes("/three", &half, How::New);
        assert_eq!(third, Err(Wrong::NoBlocks), "{kind:?}");
        // Somebody still reads it: its room is not to be had.
        let one = writer.at("/one").unwrap();
        writer.held.push(one);
        writer.removes("/one").unwrap();
        let third = writer.makes("/three", &half, How::New);
        assert_eq!(third, Err(Wrong::NoBlocks), "{kind:?}");
        assert!(writer.content(&one).unwrap() == half);
        writer.held.clear();
        writer.makes("/three", &half, How::New).unwrap();
        writer.tidies();
        let (_, lost, in_use) = owners(&writer.bytes.borrow());
        assert_eq!((lost, in_use), (Vec::new(), false), "{kind:?}");
    }
}

#[test]
fn a_name_that_other_systems_do_not_take_is_not_made() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        for bad in [
            "a:b", "what?", "a*", "end.", "end ", "a\\b", "a\"", "<", "a|b", "\u{1}",
        ] {
            let made = writer.makes(&format!("/{bad}"), &[], How::New);
            assert_eq!(made, Err(Wrong::Fixed), "{bad:?}");
        }
        // A short name that another's long one has already.
        for name in [
            "a long name",
            "a long name too",
            "ALONGN~1",
            "ALONGN~2",
            "alongn~3",
        ] {
            writer
                .makes(&format!("/{name}"), name.as_bytes(), How::New)
                .unwrap();
        }
        for n in 0..14 {
            let name = format!("/many of a kind, this is {n}");
            writer.makes(&name, &[], How::New).unwrap();
        }
        let mut reader = reads(&writer.bytes);
        let tree = found(&mut reader, &writer.bytes);
        assert_eq!(tree.len(), 19);
        assert!(tree["/ALONGN~1"].as_deref() == Some(b"ALONGN~1"));
        if kind.0 != Format::Ex {
            let names = 0..tree.len();
            let mut shorts: Vec<[u8; 11]> = tree
                .keys()
                .map(|path| reader.at(path).unwrap().item.short)
                .collect();
            shorts.sort_unstable();
            shorts.dedup();
            assert_eq!(shorts.len(), names.len(), "{kind:?}");
        }
    }
}

/// Its set of entries says how long it is, and is in two sectors: it goes to
/// another place, and is there all the time, for a moment twice.
#[test]
fn a_directory_with_a_long_name_grows() {
    let long = longest();
    let kind = SMALL[3];
    let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
    // The directory above has room for both.
    for n in 0..20 {
        writer.makes(&format!("/{n}"), &[], How::New).unwrap();
    }
    for n in 0..20 {
        writer.removes(&format!("/{n}")).unwrap();
    }
    writer.makes_directory(&format!("/{long}")).unwrap();
    for n in 0..5 {
        let name = format!("/{long}/{n}");
        writer.makes(&name, &[], How::New).unwrap();
    }
    writer.tidies();
    let base = writer.image();
    *writer.written.borrow_mut() = vec![Vec::new()];
    writer.makes(&format!("/{long}/5"), &[], How::New).unwrap();
    writer.tidies();
    let written = writer.written.borrow().clone();
    let mut seen = [0; 3];
    cuts(base, &written, &mut Random(5), |bytes| {
        let mut reader = reads(bytes);
        let root = reader.fat.root().unwrap();
        let names = reader.names(&root).unwrap();
        assert!(names.iter().all(|name| *name == long) && names.len() < 3);
        let inner = reader.at(&long).unwrap();
        let inside = reader.names(&inner).unwrap();
        assert!((5..=6).contains(&inside.len()), "{inside:?}");
        seen[names.len()] += 1;
    });
    assert!(seen[0] == 0 && seen[1] > 0 && seen[2] > 0, "{seen:?}");
    let (_, lost, in_use) = owners(&writer.bytes.borrow());
    assert_eq!((lost, in_use), (Vec::new(), false));
}

/// Whoever changed a file that is another one now hears of it.
#[test]
fn what_was_replaced_meanwhile_is_not_overwritten() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        writer.makes("/one", &[1; 700], How::New).unwrap();
        for (other, long) in [([2; 700], 700), ([3; 700], 600), ([4; 700], 0)] {
            let node = writer.at("/one").unwrap();
            let draft = writer.begins(Some(&node)).unwrap();
            writer.puts(&draft, 0, &[9; 10]).unwrap();
            writer.makes("/one", &other[..long], How::Any).unwrap();
            let kept = writer.keeps(&draft, "/one", How::Same);
            assert_eq!(kept, Err(Wrong::Changed), "{kind:?} {long}");
            writer.closes(&draft);
            let now = writer.at("/one").unwrap();
            assert!(writer.content(&now).unwrap() == other[..long]);
            writer.makes("/one", &[1; 700], How::Any).unwrap();
        }
    }
}

/// What was in the clusters before is not in a directory that gets them.
#[test]
fn a_cluster_for_a_directory_is_all_noughts() {
    for kind in [(Format::Sixteen, 4200, 4, 3), (Format::Ex, 300, 32, 5)] {
        let mut bytes = volume(kind.0, kind.1, kind.2, kind.3);
        let mut reader = reads(&shared(bytes.clone()));
        let layout = reader.fat.root().unwrap().volume;
        // Whatever is marked as used in a new volume is at its beginning.
        let from = layout.at(12).unwrap() as usize;
        bytes[from..].fill(0xe7);
        let mut writer = opens(bytes);
        writer
            .makes("/first", &vec![1; layout.cluster as usize * 12], How::New)
            .unwrap();
        writer.makes_directory("/inner").unwrap();
        let first = writer.at("/inner").unwrap().item.chain.first;
        assert!(first >= 12);
        let at = layout.at(first).unwrap() as usize;
        let entries = if kind.0 == Format::Ex { 0 } else { 64 };
        let all = &writer.bytes.borrow()[at..at + layout.cluster as usize];
        assert!(all[entries..].iter().all(|byte| *byte == 0), "{kind:?}");
    }
}

/// The places in a chain that are kept are not those of the next one that
/// begins with the same cluster.
#[test]
fn a_chain_that_begins_where_another_did_is_its_own() {
    // Those in which clusters come round again soon.
    for kind in SMALL.into_iter().filter(|kind| kind.1 == 300) {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        let mut firsts = std::collections::BTreeSet::new();
        let mut again = 0;
        for round in 0..150u8 {
            // Two that take turns, so that neither is in one piece.
            let (one, two) = (writer.begins(None).unwrap(), writer.begins(None).unwrap());
            for part in 0..8 {
                let step = 1 + usize::from(round) % 3;
                let bytes = vec![round ^ part; 512 * step];
                let at = u64::from(part) * bytes.len() as u64;
                writer.puts(&one, at, &bytes).unwrap();
                writer.puts(&two, at, &bytes).unwrap();
            }
            writer.keeps(&one, "/one", How::New).unwrap();
            writer.closes(&one);
            writer.closes(&two);
            let node = writer.at("/one").unwrap();
            again += u32::from(!firsts.insert(node.item.chain.first));
            let step = 512 * (1 + usize::from(round) % 3);
            let content = writer.content(&node).unwrap();
            for (part, bytes) in (0..8).zip(content.chunks(step)) {
                assert!(bytes.iter().all(|byte| *byte == round ^ part), "{kind:?}");
            }
            writer.removes("/one").unwrap();
            writer.tidies();
        }
        assert!(again > 0, "{kind:?}");
    }
}

#[test]
fn a_disk_that_starts_again_loses_drafts_and_nothing_else() {
    for kind in SMALL {
        let mut writer = opens(volume(kind.0, kind.1, kind.2, kind.3));
        writer.makes("/one", &[1; 5000], How::New).unwrap();
        let draft = writer.begins(None).unwrap();
        writer.puts(&draft, 0, &[2; 3000]).unwrap();
        writer.epoch.set(2);
        writer.allowed.until = u64::MAX;
        writer.fat.doubts();
        // It is asked what it is again when the time of a call is over.
        let kept = writer.keeps(&draft, "/two", How::New);
        if kept.is_err() {
            assert_eq!(kept, Err(Wrong::Failed), "{kind:?}");
        }
        writer.closes(&draft);
        writer.makes("/three", &[3; 3000], How::New).unwrap();
        writer.tidies();
        let mut reader = reads(&writer.bytes);
        let tree = found(&mut reader, &writer.bytes);
        assert!(tree["/one"] == Some(vec![1; 5000]) && tree["/three"] == Some(vec![3; 3000]));
    }
}

#[test]
fn a_file_that_can_not_be_changed_is_not() {
    for kind in SMALL {
        let mut bytes = volume(kind.0, kind.1, kind.2, kind.3);
        let mut other = Other::on(&bytes);
        assert!(other.makes("", "one", false, 0));
        other.done(&mut bytes);
        let one = reads(&shared(bytes.clone())).at("one").unwrap();
        let mut item = one.item;
        item.says |= 1;
        let mut set = making_of(&bytes, &item);
        if kind.0 == Format::Ex {
            crate::making::says_ex(&mut set, &item);
        } else {
            crate::making::says_old(set.last_mut().unwrap(), &item);
        }
        for (at, entry) in item.spot.all().zip(&set) {
            put(&mut bytes, at as usize, entry);
        }
        let mut writer = opens(bytes);
        assert_eq!(writer.removes("/one"), Err(Wrong::Fixed));
        assert_eq!(writer.moves("/one", "/two", How::New), Err(Wrong::Fixed));
        assert_eq!(writer.makes("/one", &[1], How::Any), Err(Wrong::Fixed));
        writer.makes("/two", &[1], How::New).unwrap();
        assert_eq!(writer.moves("/two", "/one", How::Any), Err(Wrong::Fixed));
    }
}

/// Have another's program do something with these bytes in a file: what it
/// made of them, and whether it was content. Nothing if it isn't there:
/// nobody needs it to build anything.
fn runs(program: &str, with: &[&str], bytes: &[u8]) -> Option<(Vec<u8>, bool, String)> {
    let name = format!("columen-fat-{}-{program}", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, bytes).unwrap();
    let run = std::process::Command::new(program)
        .args(with)
        .arg(&path)
        .output();
    let now = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let run = run.ok()?;
    let said = [run.stdout, run.stderr].concat();
    let said = String::from_utf8_lossy(&said).into_owned();
    Some((now, run.status.success(), said))
}

#[test]
fn the_checkers_of_others_find_nothing() {
    let mut volumes = Vec::new();
    for kind in [KINDS[1], KINDS[3], KINDS[4], KINDS[7]] {
        volumes.push((kind.0, volume(kind.0, kind.1, kind.2, 0)));
    }
    // And volumes that others made.
    for (format, program, with, size) in [
        (Format::Twelve, "mkfs.fat", &["-F", "12"][..], 2 << 20),
        (Format::Sixteen, "mkfs.fat", &["-F", "16"], 20 << 20),
        (
            Format::ThirtyTwo,
            "mkfs.fat",
            &["-F", "32", "-s", "1"],
            40 << 20,
        ),
        (Format::Ex, "mkfs.exfat", &[], 8 << 20),
    ] {
        if let Some((bytes, good, said)) = runs(program, with, &vec![0; size]) {
            assert!(good, "{program} {said}");
            volumes.push((format, bytes));
        }
    }
    for (format, bytes) in volumes {
        let mut writer = opens(bytes);
        for n in 0..30 {
            let above = if n % 3 == 0 { "" } else { "/inner" };
            if n == 1 {
                writer.makes_directory("/inner").unwrap();
            }
            let name = LONGER[n % 6];
            let content = Random(n as u64 + 1).bytes(n * 500);
            writer
                .makes(&format!("{above}/{n}{name}"), &content, How::New)
                .unwrap();
        }
        writer.moves("/inner", "/moved", How::New).unwrap();
        writer.removes("/0short").unwrap();
        writer.tidies();
        let mut bytes = writer.bytes.borrow().clone();
        assert_eq!(reads(&shared(bytes.clone())).tree().len(), 30);
        let program = if format == Format::Ex {
            "fsck.exfat"
        } else {
            "fsck.fat"
        };
        let Some((_, good, said)) = runs(program, &["-n"], &bytes) else {
            continue;
        };
        assert!(good, "{format:?} {said}");
        // It would have found something.
        let layout = writer.fat.state.unwrap().layout;
        let file = writer.at("/3a name of some length.text").unwrap();
        sets(&mut bytes, &layout, file.item.chain.first, 0);
        if format == Format::Ex {
            let map = writer.fat.state.unwrap().map.unwrap();
            let bit = file.item.chain.first as usize - 2;
            bytes[layout.at(map.first).unwrap() as usize + bit / 8] ^= 1 << (bit % 8);
        }
        let (_, good, said) = runs(program, &["-n"], &bytes).unwrap();
        assert!(!good, "{format:?} {said}");
    }
}
