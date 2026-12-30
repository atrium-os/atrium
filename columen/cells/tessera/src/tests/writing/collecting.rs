//! What the collector frees and what it doesn't, against a walk of all that
//! a disk has (docs/spec/columen-store-writing.md §4).

use super::*;
use tessera_decode::manifest::{
    Manifest, CHUNK_LIST, CHUNK_TREE, DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE, INLINE, SYMLINK,
};
use tessera_decode::pack;

/// The names of the packs of a disk, and which of them have nothing that
/// anything on the disk leads to: found without anything of what is tested.
pub(super) fn packs_of(picture: &Picture) -> (usize, usize) {
    let superblock = (0..2)
        .map(|at| picture.block(at))
        .max_by_key(|block| long(block, 24))
        .unwrap();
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
        let directories = [DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE];
        assert!(known.contains(&it.kind) || directories.contains(&it.kind));
    }
    let dead = needed.iter().filter(|needed| !**needed).count();
    (packs.len(), dead)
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
    let (mut most, mut freed) = (0, 0);
    for time in 5000..5000 + u64::from(acts) {
        let act = anything_to_do(random, &tree);
        if let Act::Tend(_) = act {
            for _ in 0..random.below(12) {
                let nodes = open.iter().map(|(node, _)| Held::Node(node));
                let held: Vec<_> = nodes.chain([Held::Draft(&draft)]).collect();
                tends(store, &disk, 256, &held).unwrap();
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
            let now = packs_of(&disk.0.borrow().certain).0;
            freed += usize::from(now < most);
            most = now;
            for (node, bytes) in &open {
                assert!(whole(store, &disk, node).as_ref() == Ok(bytes), "{act:?}");
            }
        }
        disk.takes();
    }
    assert!(freed > 2, "{freed}");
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
    assert_eq!(packs_of(&certain).1, 0);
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
