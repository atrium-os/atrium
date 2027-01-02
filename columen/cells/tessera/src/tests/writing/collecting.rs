//! What the collector frees and what it doesn't, against a walk of all that
//! a disk has (docs/spec/columen-store-writing.md §4).

use super::*;
use tessera_decode::manifest::{
    Manifest, CHUNK_LIST, CHUNK_TREE, DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE, INLINE, SYMLINK,
};
use tessera_decode::pack;

/// The superblock that counts.
fn newest(picture: &Picture) -> [u8; BLOCK] {
    let both = (0..2).map(|at| picture.block(at));
    both.max_by_key(|block| long(block, 24)).unwrap()
}

/// The names of the packs of a disk, and which of them have nothing that
/// anything on the disk leads to: found without anything of what is tested.
pub(super) fn packs_of(picture: &Picture) -> (usize, usize) {
    let superblock = newest(picture);
    let unused = &mut Blocks::of(picture);
    let mut blobs = HashMap::<[u8; 32], (Vec<u8>, Vec<usize>)>::new();
    let packs = values(picture, long(&superblock, 96), unused);
    for (n, (_, entry)) in packs.iter().enumerate() {
        let runs = runs(picture, entry, unused).into_iter();
        let blocks = runs.flat_map(|(start, length)| start..start + length);
        let bytes: Vec<u8> = blocks.flat_map(|n| picture.block(n)).collect();
        let all = pack::open(&bytes).unwrap();
        for blob in 0..all.blob_count {
            let name = pack::blob_hash_at(&bytes, &all, blob).unwrap();
            let name = name.try_into().unwrap();
            let (at, size) = pack::lookup(&bytes, &all, &name).unwrap();
            let blob = blobs
                .entry(name)
                .or_insert_with(|| (bytes[at..at + size as usize].to_vec(), Vec::new()));
            blob.1.push(n);
        }
    }
    let mut left = Vec::new();
    let mut inodes = vec![long(&superblock, 80)];
    let snapshots = values(picture, long(&superblock, 208), unused);
    inodes.extend(snapshots.iter().map(|(_, value)| long(value, 16)));
    for root in inodes {
        for (_, inode) in values(picture, root, unused) {
            left.push((inode[72..104].to_vec(), true));
            left.push((inode[104..136].to_vec(), false));
        }
    }
    let mut needed = vec![false; packs.len()];
    let mut seen = BTreeSet::new();
    while let Some((name, walk)) = left.pop() {
        if name == [0; 32] || !seen.insert((name.clone(), walk)) {
            continue;
        }
        let (bytes, places) = &blobs[&name[..]];
        places.iter().for_each(|n| needed[*n] = true);
        if !walk {
            continue;
        }
        let it = Manifest::parse(bytes).unwrap();
        let of = |bytes: &[u8]| bytes[..32].to_vec();
        for n in 0..it.entry_count {
            match it.kind {
                CHUNK_LIST => left.push((of(it.chunk_at(n).unwrap()), false)),
                CHUNK_TREE => left.push((of(it.tree_at(n).unwrap()), true)),
                DIRECTORY_2L => left.push((of(&it.dir_bucket_at(n).unwrap()[8..]), true)),
                DIRECTORY_BTREE if it.dir_btree_is_leaf() == Some(false) => {
                    left.push((of(it.dir_btree_inner_at(n).unwrap()), true));
                }
                _ => {}
            }
        }
        let known = [INLINE, SYMLINK, CHUNK_LIST, CHUNK_TREE];
        let directories = [DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE, 7];
        assert!(known.contains(&it.kind) || directories.contains(&it.kind));
    }
    let dead = needed.iter().filter(|needed| !**needed).count();
    (packs.len(), dead)
}

/// How many packs the last state of a disk has.
fn packs(disk: &Paper) -> usize {
    let picture = &disk.0.borrow().certain;
    values(
        picture,
        long(&newest(picture), 96),
        &mut Blocks::of(picture),
    )
    .len()
}

/// Rounds until one is over that began when nothing was changed any more.
pub(super) fn quiet(store: &mut Writer<'_>, disk: &Paper, held: &[Held<'_, Node, Draft>]) {
    for _ in 0..2 {
        let mut steps = 0;
        while tends(store, disk, 256, held).unwrap() {
            steps += 1;
            assert!(steps < 10_000);
        }
        disk.takes();
    }
}

/// Files that somebody has open and drafts keep what they had, whatever
/// else is changed and freed.
fn nobody_loses_what_they_have(seed: u64, hash: &str, acts: u32) {
    let random = &mut Random(seed);
    let (picture, mut tree) = beginning(random, hash);
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let mut open: Vec<(Node, Vec<u8>)> = Vec::new();
    let mut draft = asks(store, &disk, |store| store.drafts(None)).unwrap();
    let mut written = Vec::new();
    let mut freed = 0;
    for time in 5000..5000 + u64::from(acts) {
        let act = anything_to_do(random, &tree);
        if let Act::Tend(_) = act {
            for _ in 0..random.below(12) {
                let nodes = open.iter().map(|(node, _)| Held::Node(node));
                let held: Vec<_> = nodes.chain([Held::Draft(&draft)]).collect();
                let before = packs(&disk);
                tends(store, &disk, 256, &held).unwrap();
                freed += u32::from(packs(&disk) < before);
            }
        } else {
            let wanted = model(&tree, &act, time);
            let result = does(store, &disk, &act, time);
            let expected = wanted.as_ref().map(drop).map_err(|wrong| *wrong);
            assert_eq!(result, expected, "{act:?}");
            tree = wanted.unwrap_or(tree);
        }
        // Somebody opens one, or closes one.
        if random.below(3) == 0 {
            let files: Vec<_> = tree
                .iter()
                .filter(|(_, is)| is.kind == Kind::File)
                .collect();
            if let Some((path, is)) = files.get(random.below(files.len() as u64 + 1) as usize) {
                let node = at_path(store, &disk, path).unwrap();
                open.push((node, is.bytes.clone()));
                // Often nobody else has it from then on.
                if random.below(2) == 0 {
                    let act = Act::Remove(path.to_vec());
                    assert_eq!(does(store, &disk, &act, time), Ok(()), "{act:?}");
                    tree = model(&tree, &act, time).unwrap();
                }
            }
        }
        if open.len() > 8 {
            open.swap_remove(random.below(9) as usize);
        }
        // And somebody writes at something large.
        if random.below(3) == 0 {
            let size = written.len() as u64;
            let count = 1 + random.below(150_000) as usize;
            let edit = match random.below(8) {
                0 => Edit::Rest,
                1 => Edit::Cut(random.below(size + 1)),
                _ => Edit::Write(random.below(size + 1), random.bytes(count)),
            };
            edits(&mut written, &edit);
            write_with(store, &disk, &mut draft, &edit);
        }
        if random.below(8) == 0 {
            packs_of(&disk.0.borrow().certain);
            for (node, bytes) in &open {
                assert!(whole(store, &disk, node).as_ref() == Ok(bytes), "{act:?}");
            }
        }
        disk.takes();
    }
    assert!(freed > 5, "{freed}");
    let nodes = open.iter().map(|(node, _)| Held::Node(node));
    let held: Vec<_> = nodes.chain([Held::Draft(&draft)]).collect();
    quiet(store, &disk, &held);
    for (node, bytes) in &open {
        assert!(whole(store, &disk, node).as_ref() == Ok(bytes));
    }
    let root = at_path(store, &disk, b"").unwrap();
    let kept = asks(store, &disk, |store| {
        store.keeps(1, &mut draft, (&root, b"kept"), How::Any, false, 9000)
    });
    assert!(kept.is_ok(), "{kept:?}");
    let act = Act::Keep(
        b"kept".to_vec(),
        false,
        vec![Edit::Write(0, written)],
        How::Any,
        false,
    );
    tree = model(&tree, &act, 9000).unwrap();
    quiet(store, &disk, &[]);
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    let certain = disk.0.borrow().certain.clone();
    let (before, dead) = packs_of(&certain);
    assert_eq!(dead, 0);
    others_agree(&certain, &tree);
    // Until nothing is left, but what a snapshot has.
    let paths: Vec<Vec<u8>> = tree.keys().filter(|p| !p.is_empty()).cloned().collect();
    for path in paths.into_iter().rev() {
        let act = Act::Remove(path);
        assert_eq!(does(store, &disk, &act, 9001), Ok(()), "{act:?}");
        tree = model(&tree, &act, 9001).unwrap();
    }
    quiet(store, &disk, &[]);
    let certain = disk.0.borrow().certain.clone();
    let (after, dead) = packs_of(&certain);
    assert_eq!(dead, 0);
    assert!(after < before && after <= 3, "{before} {after}");
    let has = (0..2).all(|at| long(&certain.block(at), 208) != 0);
    assert_eq!(has, hash.contains("snapshot"));
    others_agree(&certain, &tree);
}

/// With the other pen.
fn write_with(store: &mut Writer<'_>, disk: &Paper, draft: &mut Draft, edit: &Edit) {
    match edit {
        Edit::Write(at, bytes) => {
            let mut done = 0;
            while done < bytes.len() {
                let (at, rest) = (at + done as u64, &bytes[done..]);
                done += asks(store, disk, |store| store.writes(1, draft, at, rest)).unwrap();
            }
        }
        Edit::Cut(size) => asks(store, disk, |store| store.cuts(1, draft, *size)).unwrap(),
        Edit::Rest => drop(asks(store, disk, |store| store.rests(1, draft)).unwrap()),
    }
}

#[test]
fn nobody_loses_what_they_have_open() {
    nobody_loses_what_they_have(0x91, "blake3", 300);
}

#[test]
fn nobody_loses_what_they_have_open_without_an_index() {
    nobody_loses_what_they_have(0x92, "sha256", 300);
}

#[test]
fn nobody_loses_what_a_snapshot_has() {
    nobody_loses_what_they_have(0x93, "blake3 and a snapshot", 200);
}

#[test]
fn nobody_loses_what_a_snapshot_has_without_an_index() {
    nobody_loses_what_they_have(0x94, "sha256 and a snapshot", 200);
}

/// The disk fails while somebody writes and others tidy up. What is lost of
/// a draft is no damage of the volume, and the next one goes on.
#[test]
fn a_draft_that_is_lost_is_no_damage() {
    let random = &mut Random(0x95);
    let (picture, tree) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let mut store = table.open(&disk);
    let node = at_path(&mut store, &disk, b"inline").unwrap();
    let held = Held::Node(&node);
    let mut draft = asks(&mut store, &disk, |store| store.drafts(None)).unwrap();
    let (mut lost, mut kept, mut unsure) = (0, 0, 0);
    for n in 0..600 {
        let fault = [Fault::Refused, Fault::Unheard, Fault::Reset, Fault::Lost];
        if random.below(3) == 0 {
            let fault = fault[random.below(4) as usize];
            disk.0.borrow_mut().fault = Some((random.below(60), fault));
        }
        // Or a superblock doesn't arrive, and nobody can say so.
        if random.below(2) == 0 {
            disk.0.borrow_mut().later = Some((0, Fault::Unheard));
            disk.0.borrow_mut().second = Some((random.below(3), Fault::Refused));
        }
        let bytes = random.bytes(100_000);
        let at = random.below(1_000_000);
        let done = asks(&mut store, &disk, |store| {
            store.writes(1, &mut draft, at, &bytes)
        });
        for _ in 0..random.below(5) {
            // With little a round takes many steps.
            let reads = [256, 24][random.below(2) as usize];
            match tends(&mut store, &disk, reads, &[held, Held::Draft(&draft)]) {
                Ok(_) | Err(Wrong::Failed | Wrong::Later) => {}
                Err(Wrong::Unsure(_)) => unsure += 1,
                Err(Wrong::ReadOnly(_)) => {
                    drop(store);
                    disk.starts_again();
                    store = table.open(&disk);
                    // What a pen has is gone then.
                    draft = asks(&mut store, &disk, |store| store.drafts(None)).unwrap();
                }
                Err(wrong) => panic!("{n}: {wrong:?}"),
            }
        }
        {
            let mut disk = disk.0.borrow_mut();
            (disk.fault, disk.later, disk.second) = (None, None, None);
        }
        disk.takes();
        if let Err(wrong) = done {
            assert!(!matches!(wrong, Wrong::Damaged(_)), "{n}: {wrong:?}");
            store.drops(1);
            let next = asks(&mut store, &disk, |store| store.drafts(None));
            draft = if let Err(Wrong::ReadOnly(_)) = next {
                drop(store);
                disk.starts_again();
                store = table.open(&disk);
                asks(&mut store, &disk, |store| store.drafts(None)).unwrap()
            } else {
                next.unwrap()
            };
            lost += 1;
        } else {
            kept += 1;
        }
        let is = whole(&mut store, &disk, &node);
        assert!(is.as_ref() == Ok(&tree[&b"inline"[..]].bytes), "{n}");
    }
    assert!(lost > 20 && kept > 100, "{lost} {kept}");
    assert!(unsure > 3, "{unsure}");
    drop(store);
    disk.starts_again();
    let store = &mut table.open(&disk);
    quiet(store, &disk, &[]);
    let certain = disk.0.borrow().certain.clone();
    assert_eq!(packs_of(&certain).1, 0);
    others_agree(&certain, &tree);
}

/// A round has begun with a piece of a draft that nothing names yet, and the
/// piece is lost with the disk's driver before the round comes to it.
#[test]
fn a_piece_that_is_lost_in_a_round_is_no_damage() {
    let random = &mut Random(0x97);
    let (picture, _) = beginning(random, "blake3");
    let mut gave_up = 0;
    for reads in 1..25 {
        let disk = Paper::new(picture.clone());
        let mut table = Table::new();
        let store = &mut table.open(&disk);
        let act = Act::Directory(b"new".to_vec());
        assert_eq!(does(store, &disk, &act, 1), Ok(()));
        let mut draft = asks(store, &disk, |store| store.drafts(None)).unwrap();
        // The first two pieces are in the pack that is open.
        let edit = Edit::Write(0, random.bytes(150_000));
        write_with(store, &disk, &mut draft, &edit);
        if reads % 4 == 0 {
            // And what names them too.
            write_with(store, &disk, &mut draft, &Edit::Rest);
        }
        let first = tends(store, &disk, reads, &[Held::Draft(&draft)]);
        assert!(matches!(first, Ok(true) | Err(Wrong::TooMuch)), "{first:?}");
        disk.0.borrow_mut().fault = Some((0, Fault::Reset));
        let bytes = random.bytes(100_000);
        let lost = (0..9u64).find_map(|n| {
            let at = 150_000 + n * 100_000;
            asks(store, &disk, |store| {
                store.writes(1, &mut draft, at, &bytes)
            })
            .err()
        });
        // If it only read what it had, the next change finds out.
        let lost = lost.or_else(|| {
            let act = Act::Directory(b"other".to_vec());
            does(store, &disk, &act, 1).err()
        });
        assert_eq!(lost, Some(Wrong::Failed));
        let mut steps = 0;
        loop {
            match tends(store, &disk, 256, &[Held::Draft(&draft)]) {
                Ok(true) => {}
                Ok(false) => break,
                Err(Wrong::Failed) => gave_up += 1,
                Err(wrong) => panic!("{reads}: {wrong:?}"),
            }
            steps += 1;
            assert!(steps < 1000);
        }
    }
    assert!(gave_up != 0);
}

/// Two files with one content have it in two packs, and the table of blobs
/// names the later. Whichever goes, the other file is read at every step:
/// when the later pack can't even be opened any more, and when nobody needs
/// it.
#[test]
fn one_content_in_two_packs() {
    for hurt in [false, true] {
        let random = &mut Random(0x98);
        let disk = Paper::new(beginning(random, "blake3").0);
        let mut table = Table::new();
        let bytes = random.bytes(150_000);
        let names = |disk: &Paper| -> Vec<_> {
            let picture = &disk.0.borrow().certain;
            let root = long(&newest(picture), 96);
            values(picture, root, &mut Blocks::of(picture))
        };
        let keep = |path: &[u8]| {
            let all = vec![Edit::Write(0, bytes.clone())];
            Act::Keep(path.to_vec(), false, all, How::New, false)
        };
        let mut store = table.open(&disk);
        let first = names(&disk);
        assert_eq!(does(&mut store, &disk, &keep(b"one"), 1), Ok(()));
        let before = names(&disk);
        let earlier = before.iter().find(|is| !first.contains(is)).unwrap();
        assert_eq!(does(&mut store, &disk, &keep(b"other"), 1), Ok(()));
        let later = names(&disk);
        let later: Vec<_> = later.iter().filter(|is| !before.contains(is)).collect();
        let [(name, entry)] = later[..] else {
            panic!("{} packs", later.len());
        };
        {
            let picture = &disk.0.borrow().certain;
            let root = long(&newest(picture), 2336);
            let all = values(picture, root, &mut Blocks::of(picture));
            assert!(all.iter().filter(|(_, pack)| pack == name).count() >= 4);
        }
        // From here on it is only the later pack that has a name for it.
        let act = Act::Remove(b"other".to_vec());
        assert_eq!(does(&mut store, &disk, &act, 1), Ok(()));
        if hurt {
            drop(store);
            let start = long(entry, 16);
            let noughts = [0; BLOCK];
            let mut all = disk.0.borrow_mut();
            for block in start..start + long(entry, 24) {
                all.certain = laid(&all.certain, [(block * 8, &noughts[..])].into_iter());
            }
            all.now = all.certain.clone();
            all.is_good = false;
            drop(all);
            store = table.open(&disk);
        }
        let mut steps = 0;
        loop {
            let one = at_path(&mut store, &disk, b"one").unwrap();
            assert!(whole(&mut store, &disk, &one).as_ref() == Ok(&bytes));
            if !tends(&mut store, &disk, 60, &[]).unwrap() {
                break;
            }
            steps += 1;
            assert!(steps < 1000);
        }
        let one = at_path(&mut store, &disk, b"one").unwrap();
        assert!(whole(&mut store, &disk, &one).as_ref() == Ok(&bytes));
        // One of the two is gone.
        let left = names(&disk);
        assert_eq!(left.iter().any(|(is, _)| is == name), !hurt);
        assert_eq!(left.contains(earlier), hurt);
    }
}

/// Nobody changes a tree outside a commit, since those who read would find
/// what never comes to the disk.
#[test]
fn trees_are_changed_in_a_commit_alone() {
    let random = &mut Random(0x99);
    let (picture, tree) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let act = Act::Directory(b"new".to_vec());
    assert_eq!(does(store, &disk, &act, 1), Ok(()));
    let empty = |store: &mut Writer<'_>| {
        store.trees(|_, next| {
            next.inodes = 0;
            Ok(())
        })
    };
    assert_eq!(empty(store), Err(Wrong::Failed));
    // Nor after one that came to nothing.
    let refused = store.commits(false, |_| Err::<(), _>(Wrong::NoRoom));
    assert_eq!(refused, Err(Wrong::NoRoom));
    assert_eq!(empty(store), Err(Wrong::Failed));
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &model(&tree, &act, 1).unwrap());
}

/// What only a kernel can say of what is needed is left to it.
#[test]
fn contents_that_are_kept_by_name_are_left_alone() {
    for (body, count) in [(vec![], 0), (vec![0x40; 64], 1)] {
        let (mut plan, mut wanted) = (Plan::new(), Tree::new());
        let make = Make::Directory("flat", vec![]);
        plan.put(&make, &[], &mut wanted);
        plan.raw(1, 0o100_600, 0, &manifest(7, count, &body));
        plan.blob(b"nobody needs this");
        plan.pack(1);
        plan.blob(b"nor this");
        let base = Rc::new(plan.make("blake3"));
        let disk = Paper::new(Picture { base, over: None });
        let mut table = Table::new();
        let store = &mut table.open(&disk);
        let act = Act::Directory(b"new".to_vec());
        assert_eq!(does(store, &disk, &act, 1), Ok(()));
        let before = packs_of(&disk.0.borrow().certain).0;
        if count == 0 {
            quiet(store, &disk, &[]);
            assert!(packs_of(&disk.0.borrow().certain).0 < before);
        } else {
            for _ in 0..3 {
                let wrong = (0..100).find_map(|_| tends(store, &disk, 256, &[]).err());
                assert_eq!(wrong, Some(Wrong::Fixed));
            }
            assert_eq!(packs_of(&disk.0.borrow().certain).0, before);
        }
    }
}

/// If the room for nodes becomes little during a round, the round is given
/// up, and its nodes with it.
#[test]
fn a_round_gives_way() {
    let random = &mut Random(0x96);
    let (picture, _) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let act = |n: u32| Act::Directory(format!("new {n}").into_bytes());
    assert_eq!(does(store, &disk, &act(0), 1), Ok(()));
    let free = |store: &Writer<'_>| store.desk.as_ref().unwrap().nodes.free();
    let before = free(store);
    // As far as it comes with little.
    assert_eq!(tends(store, &disk, 30, &[]), Ok(true));
    for n in 1..20 {
        assert_eq!(does(store, &disk, &act(n), 1), Ok(()));
    }
    let with = free(store);
    assert!(with + 3 < before);
    store.desk.as_mut().unwrap().collector.has_least(with + 100);
    assert_eq!(does(store, &disk, &act(20), 1), Ok(()));
    assert!(free(store) + 3 > before, "{before} {with} {}", free(store));
    quiet(store, &disk, &[]);
    assert_eq!(packs_of(&disk.0.borrow().certain).1, 0);
}

/// Where a blob has to be looked for in too many packs, all of them are
/// put into their table first.
#[test]
fn many_packs_without_an_index() {
    let random = &mut Random(0x97);
    let (mut plan, mut tree) = (Plan::new(), Tree::new());
    for n in 0..900 {
        plan.blob(format!("nobody needs {n}").as_bytes());
        plan.pack(1);
    }
    let file = |bytes| Make::File(0o644, "list 4096 0".into(), bytes);
    let files = (0..20).map(|n| (vec![b'a' + n], file(random.bytes(9000))));
    let make = Make::Directory("flat", files.collect());
    plan.put(&make, &[], &mut tree);
    let base = Rc::new(plan.make("sha256"));
    let disk = Paper::new(Picture { base, over: None });
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let index = |disk: &Paper| {
        let picture = &disk.0.borrow().certain;
        let root = long(&newest(picture), 2336);
        values(picture, root, &mut Blocks::of(picture)).len()
    };
    let mut most = 0;
    for _ in 0..1000 {
        if !tends(store, &disk, 256, &[]).unwrap() {
            break;
        }
        most = most.max(index(&disk));
    }
    assert!(most > 900, "{most}");
    let certain = disk.0.borrow().certain.clone();
    let (packs, dead) = packs_of(&certain);
    assert_eq!(dead, 0);
    assert!(packs <= 2, "{packs}");
    // And their names are gone with them.
    assert!(index(&disk) < 100);
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&certain, &tree);
}

/// What an inode has besides its content is needed as well.
#[test]
fn attributes_are_kept() {
    let (mut plan, mut tree) = (Plan::new(), Tree::new());
    let file = Make::File(0o644, "inline 0 0".into(), b"content".to_vec());
    let make = Make::Directory("flat", vec![(b"file".to_vec(), file)]);
    plan.put(&make, &[], &mut tree);
    plan.pack(1);
    plan.attributes(plan.inode, &manifest(6, 0, &[]));
    plan.pack(1);
    plan.blob(b"nobody needs this");
    let base = Rc::new(plan.make("blake3"));
    let disk = Paper::new(Picture { base, over: None });
    // The empty root of a new volume is in one of its own.
    assert_eq!(packs_of(&disk.0.borrow().certain), (4, 2));
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    quiet(store, &disk, &[]);
    assert_eq!(packs_of(&disk.0.borrow().certain), (2, 0));
    let (all, _) = look(store, &disk, 100);
    same(&all, &tree);
}

/// A pack of a group with a key of its own stays: whether anybody needs
/// what is in it can't be known here.
#[test]
fn packs_of_groups_are_left_alone() {
    let (mut plan, mut tree) = (Plan::new(), Tree::new());
    plan.put(&Make::Directory("flat", vec![]), &[], &mut tree);
    for blob in [b"nobody needs this", b"nor knows of this"] {
        plan.pack(1);
        plan.blob(blob);
    }
    let base = Rc::new(plan.make("blake3"));
    let picture = Picture { base, over: None };
    let root = long(&picture.block(0), 96);
    let (leaf, entries) = node_of(&picture.block(root));
    assert!(leaf && entries.len() == 4);
    let has = |picture: &Picture, n: usize| {
        let (_, all) = node_of(&picture.block(long(&newest(picture), 96)));
        all.iter().any(|(name, _)| *name == entries[n].0)
    };
    let after = |picture: Picture| {
        let disk = Paper(Rc::new(RefCell::new(Platter::of(picture, true))));
        let mut table = Table::new();
        quiet(&mut table.open(&disk), &disk, &[]);
        let certain = &disk.0.borrow().certain;
        [0, 1, 2, 3].map(|n| has(certain, n))
    };
    let kept = after(picture.clone());
    assert_eq!(kept.iter().filter(|kept| **kept).count(), 1);
    // Each of them in turn is said to be one: it stays then, whatever is
    // in it, and the others go as before.
    for n in 0..4 {
        let picture = changed(&picture, root, |block| {
            block[64 + 80 * n + 16 + 60] |= 1 << 3
        });
        let left = after(picture);
        assert!(left[n], "{n}");
        // What the root has is in two of them, and one can be read.
        assert_eq!(left.iter().filter(|left| **left).count(), 2);
        assert!(kept[n] || left.iter().zip(kept).all(|(left, kept)| *left || !kept));
    }
}
