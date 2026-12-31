//! A disk that is full, or full of what nobody needs any more
//! (docs/spec/columen-store-writing.md §14).

use super::*;

/// Do one call until it is done, as a client does whose service is told
/// that there are no free blocks. How many steps it took, too.
fn waits<T>(
    store: &mut Writer<'_>,
    disk: &Paper,
    draft: &mut Draft,
    mut it: impl FnMut(&mut Writer<'_>, &mut Draft) -> Result<T, Wrong>,
) -> (Result<T, Wrong>, u32) {
    let mut since = None;
    let mut steps = 0;
    loop {
        let done = asks(store, disk, |store| it(store, draft));
        if !matches!(done, Err(Wrong::NoBlocks)) {
            return (done, steps);
        }
        store.begins(Allowed { reads: 256, ..MUCH });
        since = store
            .frees(since, [Held::Draft(&*draft)].into_iter())
            .unwrap();
        disk.takes();
        if since.is_none() {
            return (done, steps);
        }
        steps += 1;
        assert!(steps < 5000, "it is never told");
    }
}

/// Make this file of these bytes: the answer, and the steps.
fn keeps(
    store: &mut Writer<'_>,
    disk: &Paper,
    name: &[u8],
    bytes: &[u8],
    time: u64,
) -> (Result<(), Wrong>, u32) {
    let root = at_path(store, disk, b"").unwrap();
    let mut draft = asks(store, disk, |store| store.drafts(None)).unwrap();
    let (mut done, mut steps) = (0, 0);
    while done < bytes.len() {
        let rest = &bytes[done..];
        let (now, more) = waits(store, disk, &mut draft, |store, draft| {
            store.writes(0, draft, done as u64, rest)
        });
        steps += more;
        match now {
            Ok(now) => done += now,
            Err(wrong) => {
                store.drops(0);
                return (Err(wrong), steps);
            }
        }
    }
    let (kept, more) = waits(store, disk, &mut draft, |store, draft| {
        store.keeps(0, draft, (&root, name), How::Any, false, time)
    });
    store.drops(0);
    disk.takes();
    (kept.map(drop), steps + more)
}

/// Whoever replaces one file for ever finds room for ever, though nobody
/// else tidies up, and what is written is right.
#[test]
fn a_disk_full_of_garbage_has_room() {
    let random = &mut Random(0x91);
    let (picture, mut tree) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    tends(store, &disk, 256, &[]).unwrap();
    let room = store.room();
    assert!(room > 4_000_000);
    let size = usize::try_from(room / 5).unwrap();
    let (mut steps, mut most) = (0, 0);
    for time in 1..=16 {
        let bytes = random.bytes(size);
        let act = Act::Keep(
            b"it".to_vec(),
            false,
            vec![Edit::Write(0, bytes.clone())],
            How::Any,
            false,
        );
        tree = model(&tree, &act, time).unwrap();
        let (done, now) = keeps(store, &disk, b"it", &bytes, time);
        assert_eq!(done, Ok(()), "time {time}");
        steps += now;
        most = most.max(now);
    }
    // It did find none now and then, and no wait was long.
    assert!(steps > 0 && most < 200, "{steps} {most}");
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&disk.0.borrow().certain, &tree);
}

/// On a disk that is really full whoever writes is told so, after a round
/// or two, each time; and no more when something was deleted, though nobody
/// has tidied up.
#[test]
fn a_disk_that_is_full_is_said_to_be() {
    let random = &mut Random(0x92);
    let (picture, _) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let mut time = 0;
    let mut files = Vec::new();
    loop {
        time += 1;
        let name = format!("file {time}").into_bytes();
        let (done, _) = keeps(store, &disk, &name, &random.bytes(700_000), time);
        match done {
            Ok(()) => files.push(name),
            Err(wrong) => {
                assert_eq!(wrong, Wrong::NoBlocks);
                break;
            }
        }
    }
    assert!(files.len() > 3);
    for _ in 0..4 {
        let bytes = random.bytes(2_000_000);
        let (done, steps) = keeps(store, &disk, b"more", &bytes, time);
        assert_eq!(done, Err(Wrong::NoBlocks));
        assert!((2..200).contains(&steps), "{steps}");
    }
    for name in files.iter().take(3) {
        time += 1;
        assert_eq!(does(store, &disk, &Act::Remove(name.clone()), time), Ok(()));
        disk.takes();
    }
    let bytes = random.bytes(2_000_000);
    assert_eq!(keeps(store, &disk, b"more", &bytes, time).0, Ok(()));
}

/// A round that began before somebody was refused is not the one that they
/// wait for.
#[test]
fn a_round_that_is_under_way_is_not_enough() {
    let random = &mut Random(0x93);
    let (picture, _) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let bytes = random.bytes(700_000);
    assert_eq!(keeps(store, &disk, b"it", &bytes, 1).0, Ok(()));
    let mut steps = 0;
    while !store.desk.as_ref().unwrap().collector.is_at_it() {
        store.begins(Allowed { reads: 8, ..MUCH });
        assert!(store.tends([].into_iter()).is_ok() && steps < 100);
        steps += 1;
    }
    // What it has marked already is garbage now.
    assert_eq!(does(store, &disk, &Act::Remove(b"it".to_vec()), 2), Ok(()));
    disk.takes();
    let room = store.room();
    let mut since = None;
    let mut last = 0;
    loop {
        store.begins(Allowed { reads: 256, ..MUCH });
        since = store.frees(since, [].into_iter()).unwrap();
        disk.takes();
        if since.is_none() {
            break;
        }
        last += 1;
        assert!(last < 1000);
    }
    assert!(store.room() >= room + 700_000);
}

/// If each round is broken off, by whatever others do, whoever waits for
/// one is told in the end.
#[test]
fn rounds_that_never_end_are_not_waited_for() {
    let (picture, _) = beginning(&mut Random(0x94), "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let begun = |store: &Writer<'_>| store.desk.as_ref().unwrap().collector.begun();
    let first = begun(store);
    let mut since = None;
    let mut asked = 0;
    loop {
        store.begins(Allowed { reads: 8, ..MUCH });
        since = store.frees(since, [].into_iter()).unwrap_or(since);
        asked += 1;
        if store.desk.as_ref().unwrap().collector.is_at_it() {
            store.stops_collecting();
        }
        if asked > 3 && since.is_none() {
            break;
        }
        assert!(asked < 100, "for ever");
    }
    // But not at once either.
    assert_eq!(begun(store), first + 5);
}

/// A change that finds no room leaves nothing of itself, however often it is
/// asked for: neither blocks that are taken nor anything in the pack.
#[test]
fn a_change_without_room_leaves_nothing() {
    let random = &mut Random(0x95);
    let (picture, mut tree) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let act = Act::Directory(b"before".to_vec());
    assert_eq!(does(store, &disk, &act, 1), Ok(()));
    tree = model(&tree, &act, 1).unwrap();
    let state = |store: &Writer<'_>| {
        let desk = store.desk.as_ref().unwrap();
        let runs: Vec<_> = desk
            .runs
            .all()
            .iter()
            .map(|r| (r.start, r.length))
            .collect();
        let names: BTreeSet<_> = desk.making.names().copied().collect();
        let making = (desk.making.blocks(), desk.making.at_hand());
        (runs, names, making, desk.nodes.free())
    };
    let root = at_path(store, &disk, b"").unwrap();
    let (mut refused, mut made, mut others) = (0, 0, 0);
    for n in 0..60 {
        let place = ["tree", "two", "flat"][n % 3 * usize::from(n % 7 != 3)];
        // Somebody's pieces are in the pack already. Its tail has room for
        // all that the change adds, or not.
        let few = [600, 2000, 40_000][n / 3 % 3];
        // Now and then it is so full that the change begins another one: all
        // of 1024 blocks but 5, with 64 bytes before each piece, and the
        // list of them.
        let pieces = if n % 7 == 3 { 63 } else { 1 };
        let few = if pieces == 1 {
            few
        } else {
            5 * 4096 + 70 * 64 + 4000
        };
        let bytes = random.bytes((pieces + 1) * 65_536 - few);
        let mut draft = asks(store, &disk, |store| store.drafts(None)).unwrap();
        let edits = [Edit::Write(0, bytes.clone()), Edit::Rest];
        writes(store, &disk, &mut draft, &edits).unwrap();
        // The nodes end sooner or later on the way: in the change itself, or
        // when the pack has been ended for it.
        let desk = store.desk.as_mut().unwrap();
        let kept = crate::nodes::KEPT + n as u64 % 17;
        let free = desk.nodes.has_free(kept);
        let before = state(store);
        assert!(!before.1.is_empty());
        let act = Act::Directory(format!("{place}/new {n}").into_bytes());
        let done = does(store, &disk, &act, 2);
        if done == Ok(()) {
            made += 1;
            tree = model(&tree, &act, 2).unwrap();
        } else {
            refused += 1;
            assert_eq!(done, Err(Wrong::NoBlocks));
            if pieces != 1 && !store.desk.as_ref().unwrap().making.begun() {
                // The full pack was ended, by a commit of its own.
                others += 1;
            } else {
                assert_eq!(state(store), before, "{n}");
            }
        }
        let desk = store.desk.as_mut().unwrap();
        let now = desk.nodes.free();
        desk.nodes.has_free(free + now - kept);
        // And all goes on from there: what they had is as they wrote it.
        let name = format!("kept {n}").into_bytes();
        asks(store, &disk, |store| {
            store.keeps(0, &mut draft, (&root, &name), How::New, false, 3)
        })
        .unwrap();
        store.drops(0);
        disk.takes();
        let act = Act::Keep(name, false, vec![Edit::Write(0, bytes)], How::New, false);
        tree = model(&tree, &act, 3).unwrap();
    }
    assert!(
        refused >= 10 && made >= 5 && others >= 2,
        "{refused} {made} {others}"
    );
    disk.takes();
    let (all, wrong) = look(store, &disk, 100);
    assert_eq!(wrong, BTreeMap::new());
    same(&all, &tree);
    others_agree(&disk.0.borrow().certain, &tree);
}

/// A list of pieces that has no room together with the tree above it is not
/// written alone, again and again.
#[test]
fn a_list_without_its_tree_is_not_written() {
    let random = &mut Random(0x96);
    let (picture, _) = beginning(random, "blake3");
    let disk = Paper::new(picture);
    let mut table = Table::new();
    let store = &mut table.open(&disk);
    let mut draft = asks(store, &disk, |store| store.drafts(None)).unwrap();
    // Two lists of noughts, and a piece in each. The first is still in the
    // pen, and has to be in a content before the second.
    let size = 300 * 65536;
    let mut at = 0;
    while at < size {
        at = size.min(at + (1 << 20));
        asks(store, &disk, |store| store.cuts(0, &mut draft, at)).unwrap();
    }
    let piece = random.bytes(65536);
    writes(store, &disk, &mut draft, &[Edit::Write(0, piece.clone())]).unwrap();
    writes(
        store,
        &disk,
        &mut draft,
        &[Edit::Write(65536, piece.clone())],
    )
    .unwrap();
    let desk = store.desk.as_mut().unwrap();
    let all: Vec<_> = desk.runs.all().to_vec();
    let mut run = desk.making.run().unwrap();
    // So much that the piece and the list fit, but no more.
    run.length = desk.making.blocks() + 16 + 1 + 4 + crate::runs::KEPT;
    desk.runs.clear();
    desk.runs.puts(run);
    let mut was = None;
    for _ in 0..20 {
        let far = 280 * 65536;
        let done = asks(store, &disk, |store| {
            store.writes(0, &mut draft, far, &piece)
        });
        assert_eq!(done, Err(Wrong::NoBlocks));
        let blocks = store.desk.as_ref().unwrap().making.blocks();
        assert_eq!(*was.get_or_insert(blocks), blocks);
    }
    let desk = store.desk.as_mut().unwrap();
    desk.runs.clear();
    all.iter().for_each(|run| desk.runs.puts(*run));
    writes(store, &disk, &mut draft, &[Edit::Write(280 * 65536, piece)]).unwrap();
}
