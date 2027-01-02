//! The calls of those who may write, over a file system in memory whose
//! pens know whose they are.

use super::*;
use crate::service::READS_A_STEP;

/// As [`who`], of one that may write.
pub(super) fn writer(entry: u64, start: u64, place: usize) -> u64 {
    let badge = InstanceBadge::new(start << 5 | entry, writes(place).unwrap());
    badge.unwrap().raw()
}

/// Words with a path behind them.
fn with(words: &[u64], path: &[u8]) -> Vec<u64> {
    let mut all = words.to_vec();
    all.extend(vec![0; path.len().div_ceil(8)]);
    assert!(words::put(&mut all[words.len()..], 0, path));
    all
}

type Done<T = ()> = Result<T, u16>;

impl Store {
    fn asks(&mut self, badge: u64, label: u16, words: &[u64], count: usize) -> Done<Vec<u64>> {
        // Each call has a second of its own.
        self.now += SECOND;
        let (answer, words) = self.call(badge, label, words);
        if answer.label != DONE {
            return Err(answer.label);
        }
        assert_eq!(words.len(), count);
        Ok(words[1..].to_vec())
    }

    fn draft(&mut self, badge: u64, file: u64) -> Done<u64> {
        self.asks(badge, DRAFT, &[EPOCH, file], 2).map(|w| w[0])
    }

    /// All of these, in as many calls as it takes.
    fn write(&mut self, badge: u64, draft: u64, at: u64, bytes: &[u8]) -> Done {
        let mut done = 0;
        while done < bytes.len() {
            let part = &bytes[done..bytes.len().min(done + MOST_WRITTEN)];
            let words = [EPOCH, draft, at + done as u64, part.len() as u64];
            let now = self.asks(badge, WRITE, &with(&words, part), 2)?[0];
            assert!((1..=part.len() as u64).contains(&now));
            done += now as usize;
        }
        Ok(())
    }

    fn cut(&mut self, badge: u64, draft: u64, size: u64) -> Done {
        self.asks(badge, CUT, &[EPOCH, draft, size], 1).map(drop)
    }

    fn keep(&mut self, badge: u64, draft: u64, directory: u64, path: &str, how: u64) -> Done {
        let words = [EPOCH, draft, directory, how, 9, RUNS, path.len() as u64];
        let words = with(&words, path.as_bytes());
        self.asks(badge, KEEP, &words, 5).map(drop)
    }

    /// Make a directory, or remove something.
    fn change(&mut self, badge: u64, label: u16, directory: u64, path: &str) -> Done {
        let words = [EPOCH, directory, 9, path.len() as u64];
        let words = with(&words, path.as_bytes());
        self.asks(badge, label, &words, 1).map(drop)
    }

    fn rename(&mut self, badge: u64, one: (u64, &str), other: (u64, &str), how: u64) -> Done {
        let lengths = [one.1.len() as u64, other.1.len() as u64];
        let words = [EPOCH, one.0, other.0, how, 9, lengths[0], lengths[1]];
        let words = with(&with(&words, one.1.as_bytes()), other.1.as_bytes());
        self.asks(badge, MOVE, &words, 1).map(drop)
    }

    fn shut(&mut self, badge: u64, number: u64) -> Done {
        self.asks(badge, CLOSE, &[EPOCH, number], 1).map(drop)
    }

    fn all(&mut self, badge: u64, file: u64) -> Done<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            self.now += SECOND;
            let more = self.read(badge, file, all.len() as u64, u64::MAX)?;
            if more.is_empty() {
                return Ok(all);
            }
            all.extend(more);
        }
    }
}

fn equal(one: &[u8], other: &[u8]) {
    let differs = one.iter().zip(other).position(|(a, b)| a != b);
    assert_eq!((differs, one.len()), (None, other.len()));
}

/// Every name there is, and what it has.
fn everything(tree: &Tree) -> Vec<(String, Kind, Vec<u8>)> {
    let (mut all, mut left) = (Vec::new(), vec![(String::new(), 0)]);
    while let Some((path, at)) = left.pop() {
        let thing = &tree.things[at];
        all.push((path.clone(), thing.kind, thing.bytes.clone()));
        for (name, at) in &thing.names {
            let name = String::from_utf8(name.clone()).unwrap();
            left.push((format!("{path}/{name}"), *at));
        }
    }
    all
}

/// Two clients with many drafts at once, against plain bytes: whoever
/// writes one finds in it what they wrote, and nobody finds it before it
/// has a name.
#[test]
fn drafts_have_what_was_written_and_files_what_was_kept() {
    let mut store = Store::new();
    let mut random = Random(21);
    let mut drafts: Vec<(u64, u64, Vec<u8>)> = Vec::new();
    let mut files = BTreeMap::<String, Vec<u8>>::new();
    for turn in 0..20_000u64 {
        // The second has no memory that it shares.
        let badge = [writer(3, 1, 0), writer(4, 1, 0)][random.below(2) as usize];
        let mine: Vec<usize> = (0..drafts.len())
            .filter(|n| drafts[*n].0 == badge)
            .collect();
        let which = mine.get(random.below(12) as usize).copied();
        let Some(which) = which else {
            if mine.len() < 6 {
                let name = files.iter().nth(random.below(12) as usize);
                let (from, bytes) = match name {
                    Some((name, bytes)) => {
                        let file = store.find(badge, OWN, name).unwrap()[0];
                        (file, bytes.clone())
                    }
                    None => (OWN, Vec::new()),
                };
                let number = store.draft(badge, from).unwrap();
                if from != OWN {
                    store.shut(badge, from).unwrap();
                }
                drafts.push((badge, number, bytes));
            }
            continue;
        };
        let (_, number, model) = &mut drafts[which];
        let number = *number;
        match random.below(12) {
            0..=3 => {
                let at = random.below(model.len() as u64 + 3000);
                let count = 1 + random.below(5000) as usize;
                let bytes: Vec<u8> = (0..count).map(|_| random.next() as u8).collect();
                store.write(badge, number, at, &bytes).unwrap();
                let end = at as usize + count;
                model.resize(model.len().max(end), 0);
                model[at as usize..end].copy_from_slice(&bytes);
            }
            4..=5 if badge == writer(3, 1, 0) => {
                let from = random.below(60_000);
                let count = 1 + random.below(65_536 - from);
                let count = count.min(9000);
                for byte in store.memory.0.get_mut(&3).unwrap() {
                    *byte = byte.wrapping_mul(31).wrapping_add(turn as u8);
                }
                let at = random.below(model.len() as u64 + 1);
                let words = [EPOCH, number, at, count, from];
                let done = store.asks(badge, WRITE_FROM, &words, 2).unwrap()[0];
                assert_eq!(done, count);
                let end = (at + count) as usize;
                model.resize(model.len().max(end), 0);
                let bytes = &store.memory.0[&3][from as usize..][..count as usize];
                model[at as usize..end].copy_from_slice(bytes);
            }
            6 => {
                let size = random.below(model.len() as u64 + 2000);
                store.cut(badge, number, size).unwrap();
                model.resize(size as usize, 0);
            }
            7 => equal(&store.all(badge, number).unwrap(), model),
            8..=9 => {
                let name = format!("file {}", random.below(12));
                let how = [NEW, ANY][random.below(2) as usize];
                let there = files.contains_key(&name);
                let done = store.keep(badge, number, OWN, &name, how);
                if there && how == NEW {
                    assert_eq!(done, Err(THERE));
                } else {
                    assert_eq!(done, Ok(()));
                    files.insert(name, model.clone());
                }
            }
            _ => {
                store.shut(badge, number).unwrap();
                assert_eq!(store.cut(badge, number, 1), Err(REFUSED));
                drafts.remove(which);
            }
        }
        if turn % 50 == 0 {
            let reader = who(5, 1, 0);
            for (name, bytes) in &files {
                let file = store.open(reader, name);
                equal(&store.all(reader, file).unwrap(), bytes);
                store.shut(reader, file).unwrap();
            }
            let names = store.list(reader, OWN).unwrap();
            let new = names.iter().filter(|name| name.starts_with(b"file "));
            assert_eq!(new.count(), files.len());
        }
    }
    assert_eq!(files.len(), 12);
}

#[test]
fn a_file_is_replaced_only_if_it_is_still_the_same() {
    let mut store = Store::new();
    let (one, other) = (writer(3, 1, 1), writer(4, 1, 1));
    let begin = |store: &mut Store, who| {
        let file = store.open(who, "secret/key");
        store.draft(who, file).unwrap()
    };
    let (a, b) = (begin(&mut store, one), begin(&mut store, other));
    store.write(one, a, 0, b"one").unwrap();
    store.write(other, b, 0, b"other").unwrap();
    assert_eq!(store.keep(one, a, OWN, "secret/key", SAME), Ok(()));
    assert_eq!(store.keep(other, b, OWN, "secret/key", SAME), Err(CHANGED));
    // It is one of what was kept now.
    store.write(one, a, 0, b"two").unwrap();
    assert_eq!(store.keep(one, a, OWN, "secret/key", SAME), Ok(()));
    let file = store.open(other, "secret/key");
    assert!(store.all(other, file).unwrap().starts_with(b"two"));
    assert_eq!(store.keep(other, b, OWN, "secret/no", SAME), Err(CHANGED));
    assert_eq!(store.keep(other, b, OWN, "secret/key", ANY), Ok(()));
    assert_eq!(store.keep(other, b, OWN, "secret/key", 3), Err(REFUSED));
    // Who had it open reads what they found.
    assert!(store.all(other, file).unwrap().starts_with(b"two"));
}

#[test]
fn who_may_only_read_changes_nothing() {
    let mut store = Store::new();
    let before = everything(&store.tree);
    let badge = who(3, 1, 0);
    let file = store.open(badge, "small");
    assert_eq!(store.draft(badge, OWN), Err(REFUSED));
    assert_eq!(store.draft(badge, file), Err(REFUSED));
    assert_eq!(store.write(badge, file, 0, b"a"), Err(REFUSED));
    let words = [EPOCH, file, 0, 9, 0];
    assert_eq!(store.asks(badge, WRITE_FROM, &words, 2), Err(REFUSED));
    assert_eq!(store.cut(badge, file, 0), Err(REFUSED));
    assert_eq!(store.keep(badge, file, OWN, "new", ANY), Err(REFUSED));
    assert_eq!(
        store.change(badge, MAKE_DIRECTORY, OWN, "new"),
        Err(REFUSED)
    );
    assert_eq!(store.change(badge, REMOVE, OWN, "empty"), Err(REFUSED));
    let (one, other) = ((OWN, "empty"), (OWN, "new"));
    assert_eq!(store.rename(badge, one, other, ANY), Err(REFUSED));
    // Nor one that may write but not read.
    let odd = InstanceBadge::new(1 << 5 | 3, MAY_WRITE).unwrap().raw();
    assert_eq!(store.draft(odd, OWN), Err(REFUSED));
    // And who may write writes no file, only drafts.
    let badge = writer(3, 1, 0);
    let file = store.open(badge, "small");
    assert_eq!(store.write(badge, file, 0, b"a"), Err(NOT_THAT));
    assert_eq!(store.cut(badge, file, 0), Err(NOT_THAT));
    assert_eq!(store.keep(badge, file, OWN, "new", ANY), Err(NOT_THAT));
    assert_eq!(store.write(badge, OWN, 0, b"a"), Err(REFUSED));
    assert!(everything(&store.tree) == before);
}

/// Who tidies up may do that and nothing else, nobody else may, and all that
/// anybody has open is told.
#[test]
fn who_tidies_up_does_nothing_else() {
    let mut store = Store::new();
    let tender = InstanceBadge::new(1 << 5 | 9, MAY_TEND).unwrap().raw();
    let before = everything(&store.tree);
    for badge in [who(3, 1, 0), writer(4, 1, 0)] {
        assert_eq!(store.asks(badge, TEND, &[], 2), Err(REFUSED));
    }
    assert_eq!(store.asks(tender, TEND, &[EPOCH], 2), Err(REFUSED));
    assert_eq!(store.find(tender, OWN, "small"), Err(REFUSED));
    assert_eq!(store.change(tender, REMOVE, OWN, "empty"), Err(REFUSED));
    assert_eq!(store.asks(tender, TEND, &[], 3), Ok(vec![0, 77]));
    assert_eq!(store.tree.held, (vec![], vec![]));

    let (one, other) = (who(3, 1, 0), writer(4, 1, 0));
    store.open(one, "small");
    let large = store.open(other, "large");
    let draft = store.draft(other, OWN).unwrap();
    store.write(other, draft, 0, b"new").unwrap();
    assert_eq!(store.asks(tender, TEND, &[], 3), Ok(vec![1, 77]));
    let files = vec![store.tree.at("own/small"), store.tree.at("own/large")];
    let number = store.tree.drafts;
    assert_eq!(store.tree.held, (files, vec![number]));
    // What was closed is nobody's any more, and nor is what one had that
    // was started again.
    store.shut(other, large).unwrap();
    store.shut(other, draft).unwrap();
    assert_eq!(store.asks(tender, TEND, &[], 3), Ok(vec![0, 77]));
    assert_eq!(store.tree.held, (vec![store.tree.at("own/small")], vec![]));
    store.open(who(3, 2, 0), "empty");
    assert_eq!(store.asks(tender, TEND, &[], 3), Ok(vec![0, 77]));
    assert_eq!(store.tree.held, (vec![store.tree.at("own/empty")], vec![]));

    // It costs no more than so much, nor in one second.
    store.tree.cost = READS_A_STEP;
    store.now += SECOND;
    for _ in 0..READS_A_SECOND / READS_A_STEP {
        assert_eq!(store.call(tender, TEND, &[]).0.label, DONE);
    }
    assert_eq!(store.call(tender, TEND, &[]).0.label, TOO_MUCH);
    assert_eq!(store.call(one, FIND, &[]).0.label, REFUSED);
    // Nor is a step begun for which less is left than it may cost.
    store.now += SECOND;
    store.tree.cost = 1;
    assert_eq!(store.call(tender, TEND, &[]).0.label, DONE);
    store.tree.cost = READS_A_STEP;
    for _ in 1..READS_A_SECOND / READS_A_STEP {
        assert_eq!(store.call(tender, TEND, &[]).0.label, DONE);
    }
    assert_eq!(store.call(tender, TEND, &[]).0.label, TOO_MUCH);
    store.now += SECOND;
    store.tree.cost = READS_A_STEP + 1;
    assert_eq!(store.asks(tender, TEND, &[], 3), Err(TOO_MUCH));
    store.tree.cost = 1;
    store.tree.wrong = Some(DAMAGE);
    assert_eq!(store.asks(tender, TEND, &[], 3), Err(DAMAGED));
    assert!(everything(&store.tree) == before);
}

/// Nothing on the way to anybody's own directory is made, removed, moved or
/// replaced, however it is reached; and nobody changes what isn't in theirs.
#[test]
fn the_way_to_a_place_stays_as_it_is() {
    let mut store = Store::new();
    let all = writer(3, 1, 1);
    let own = writer(4, 1, 0);
    let before = everything(&store.tree);
    let draft = store.draft(all, OWN).unwrap();
    let mine = store.draft(own, OWN).unwrap();
    let directory = store.open(all, "own");
    // What the places are, there or not: own, own/deep, gone, own/small,
    // own/link/a.
    let paths = [
        (all, OWN, "own"),
        (all, OWN, "own/deep"),
        (all, OWN, "gone"),
        (all, OWN, "own/small"),
        (all, OWN, "own/link"),
        (all, directory, "deep"),
        (all, directory, "small"),
        (own, OWN, "deep"),
        (own, OWN, "small"),
        (own, OWN, "link"),
    ];
    for (who, from, path) in paths {
        let draft = if who == all { draft } else { mine };
        for how in [NEW, ANY, SAME] {
            assert_eq!(store.keep(who, draft, from, path, how), Err(REFUSED));
        }
        assert_eq!(store.change(who, MAKE_DIRECTORY, from, path), Err(REFUSED));
        assert_eq!(store.change(who, REMOVE, from, path), Err(REFUSED));
        let free = if who == all { "own/empty" } else { "empty" };
        for how in [NEW, ANY] {
            let (one, other) = ((from, path), (OWN, free));
            assert_eq!(store.rename(who, one, other, how), Err(REFUSED));
            assert_eq!(store.rename(who, other, one, how), Err(REFUSED));
        }
    }
    // Outside of its own there is nothing for a client.
    for path in ["../secret/key", "/secret/key", "secret/key", "own", ""] {
        assert_ne!(store.change(own, REMOVE, OWN, path), Ok(()), "{path}");
    }
    assert!(everything(&store.tree) == before);
    // The same names elsewhere are names like others.
    for path in ["own/gone", "secret/own", "own/deep/small", "own/many/deep"] {
        assert_eq!(store.change(all, MAKE_DIRECTORY, OWN, path), Ok(()));
        assert_eq!(store.change(all, REMOVE, OWN, path), Ok(()));
    }
    assert_eq!(store.keep(own, mine, OWN, "deep/own", NEW), Ok(()));
    let (one, other) = ((OWN, "deep/own"), (OWN, "own"));
    assert_eq!(store.rename(own, one, other, NEW), Ok(()));
    assert_eq!(store.change(own, REMOVE, OWN, "own"), Ok(()));
    assert!(everything(&store.tree) == before);
    // If it can't be found out, it is not done.
    store.tree.cost = READS_A_CALL / 2;
    let done = store.change(own, MAKE_DIRECTORY, OWN, "new");
    assert_eq!(done, Err(TOO_MUCH));
    assert!(everything(&store.tree) == before);
}

/// Each writer has a pen of its own, for as long as it has drafts.
#[test]
fn there_are_so_many_pens() {
    let mut store = Store::new();
    let badge = |entry, start| writer(entry, start, 0);
    let write = |store: &mut Store, who, text: &[u8]| {
        let draft = store.draft(who, OWN)?;
        store.write(who, draft, 0, text).map(|()| draft)
    };
    let a = write(&mut store, badge(3, 1), b"a").unwrap();
    let b = write(&mut store, badge(4, 1), b"b").unwrap();
    assert_eq!(write(&mut store, badge(5, 1), b"c"), Err(FULL));
    assert_eq!(store.all(badge(3, 1), a).unwrap(), b"a");
    assert_eq!(store.all(badge(4, 1), b).unwrap(), b"b");
    // Not while it has another draft.
    let more = write(&mut store, badge(3, 1), b"d").unwrap();
    store.shut(badge(3, 1), more).unwrap();
    assert_eq!(write(&mut store, badge(5, 2), b"c"), Err(FULL));
    store.shut(badge(3, 1), a).unwrap();
    let c = write(&mut store, badge(5, 2), b"c").unwrap();
    assert_eq!(write(&mut store, badge(3, 1), b"a"), Err(FULL));
    // Another instance of the same has nothing of the one before.
    assert_eq!(store.write(badge(4, 2), b, 0, b"x"), Err(REFUSED));
    let a = write(&mut store, badge(3, 1), b"e").unwrap();
    assert_eq!(store.all(badge(3, 1), a).unwrap(), b"e");
    assert_eq!(store.all(badge(5, 2), c).unwrap(), b"c");
}

/// A draft that couldn't be finished is lost, and says so; the others are
/// not.
#[test]
fn a_lost_draft_is_in_nobodys_way() {
    let mut store = Store::new();
    let badge = writer(3, 1, 0);
    let a = store.draft(badge, OWN).unwrap();
    let b = store.draft(badge, OWN).unwrap();
    store.write(badge, a, 0, b"abc").unwrap();
    // Too much for now is not the end of it.
    for wrong in [Wrong::TooMuch, Wrong::Later, Wrong::NoRoom] {
        store.tree.wrong = Some(wrong);
        let label = store.write(badge, b, 0, b"x").unwrap_err();
        assert!([TOO_MUCH, LATER, NO_ROOM].contains(&label));
        assert_eq!(store.tree.wrong, None);
    }
    store.write(badge, b, 0, b"b").unwrap();
    assert_eq!(store.all(badge, a).unwrap(), b"abc");
    // Its own failure is said to whoever writes it, who may go on.
    store.tree.wrong = Some(Wrong::Failed);
    assert_eq!(store.cut(badge, a, 2), Err(FAILED));
    store.cut(badge, a, 2).unwrap();
    store.tree.wrong = Some(Wrong::Failed);
    store.write(badge, b, 1, b"c").unwrap();
    for _ in 0..2 {
        assert_eq!(store.write(badge, a, 0, b"x"), Err(FAILED));
        assert_eq!(store.all(badge, a), Err(FAILED));
        assert_eq!(store.keep(badge, a, OWN, "new", ANY), Err(FAILED));
        assert_eq!(store.draft(badge, a), Err(NOT_THAT));
    }
    store.shut(badge, a).unwrap();
    assert_eq!(store.all(badge, b).unwrap(), b"bc");
}

/// How each of what may be wrong is said, and what of it is for the log.
#[test]
fn what_is_wrong_with_a_change_is_said() {
    let mut store = Store::new();
    let badge = writer(3, 1, 0);
    let why = crate::Damage { what: "why", at: 3 };
    let all = [
        (Wrong::NoRoom, NO_ROOM, None),
        (Wrong::ReadOnly(why), READ_ONLY, Some(why)),
        (Wrong::Fixed, READ_ONLY, None),
        (Wrong::Unsure(why), FAILED, Some(why)),
        (Wrong::Failed, FAILED, None),
        (Wrong::Damaged(why), DAMAGED, Some(why)),
        (Wrong::There, THERE, None),
        (Wrong::Changed, CHANGED, None),
        (Wrong::NotEmpty, NOT_EMPTY, None),
        (Wrong::Later, LATER, None),
        (Wrong::TooMuch, TOO_MUCH, None),
    ];
    for (wrong, label, damage) in all {
        store.now += SECOND;
        store.tree.wrong = Some(wrong);
        let words = with(&[EPOCH, OWN, 9, 3], b"new");
        let (answer, _) = store.call(badge, MAKE_DIRECTORY, &words);
        assert_eq!((answer.label, answer.damage), (label, damage));
        assert_eq!(answer.count, 1);
    }
    assert_eq!(store.change(badge, MAKE_DIRECTORY, OWN, "new"), Ok(()));
    assert_eq!(store.change(badge, MAKE_DIRECTORY, OWN, "new"), Err(THERE));
    assert_eq!(store.change(badge, REMOVE, OWN, "many"), Err(NOT_EMPTY));
    assert_eq!(store.change(badge, REMOVE, OWN, "no"), Err(NOTHING));
}

/// Requests of which one word is wrong, or that end too early or too late.
#[test]
fn what_is_no_request_changes_nothing() {
    let mut store = Store::new();
    let badge = writer(3, 1, 0);
    let draft = store.draft(badge, OWN).unwrap();
    store.write(badge, draft, 0, b"text").unwrap();
    let before = everything(&store.tree);
    let paths = with(&with(&[], b"empty"), b"a longer new name");
    let mut rename = vec![EPOCH, OWN, OWN, NEW, 9, 5, 17];
    rename.extend(paths);
    let good = [
        (WRITE, with(&[EPOCH, draft, 0, 9], b"123456789"), &[3][..]),
        (WRITE_FROM, vec![EPOCH, draft, 0, 100, 65_436], &[3, 4]),
        (CUT, vec![EPOCH, draft, 3], &[]),
        (
            KEEP,
            with(&[EPOCH, draft, OWN, NEW, 9, 0, 3], b"new"),
            &[3, 5, 6],
        ),
        (MAKE_DIRECTORY, with(&[EPOCH, OWN, 9, 3], b"dir"), &[3]),
        (MOVE, rename, &[3, 5, 6]),
        (REMOVE, with(&[EPOCH, OWN, 9, 7], b"noughts"), &[3]),
        (DRAFT, vec![EPOCH, OWN], &[]),
    ];
    for (label, words, exact) in &good {
        let mut bad = Vec::new();
        for n in 0..words.len() {
            bad.push(words[..n].to_vec());
        }
        bad.push([&words[..], &[0]].concat());
        for at in *exact {
            for odd in [0, 1 << 40, u64::MAX, words[*at] + 8] {
                let mut other = words.clone();
                // The shared memory begins with nought.
                if other[*at] != odd && (*at != 4 || odd != 0) {
                    other[*at] = odd;
                    bad.push(other);
                }
            }
        }
        for words in bad {
            store.now += SECOND;
            let (answer, _) = store.call(badge, *label, &words);
            assert_eq!(answer.label, REFUSED, "{label}: {words:?}");
        }
        let mut old = words.clone();
        old[0] = EPOCH - 1;
        if old.contains(&draft) {
            store.now += SECOND;
            assert_eq!(store.call(badge, *label, &old).0.label, STALE);
        }
    }
    assert!(everything(&store.tree) == before);
    // It is refused for what was wrong with it.
    for (label, words, _) in &good {
        store.now += SECOND;
        assert_eq!(store.call(badge, *label, words).0.label, DONE, "{label}");
    }
}

/// Whoever finds no free blocks pays for a step of freeing some and is to
/// ask again, until there is nothing more to wait for. What they have come
/// to is theirs alone, and is forgotten with the answer.
#[test]
fn who_finds_no_room_helps_to_make_some() {
    let mut store = Store::new();
    let (one, other) = (writer(3, 1, 0), writer(4, 1, 0));
    let file = store.open(other, "small");
    let draft = store.draft(one, OWN).unwrap();
    let full = |store: &mut Store, badge, gives| {
        store.tree.wrong = Some(Wrong::NoBlocks);
        store.tree.frees = vec![gives];
        store.change(badge, REMOVE, OWN, "empty")
    };
    assert_eq!(full(&mut store, one, Ok(Some(5))), Err(LATER));
    // All that anybody has open is held, and their own draft too.
    let held = (vec![store.tree.at("own/small")], vec![store.tree.drafts]);
    assert_eq!(store.tree.held, held);
    assert_eq!(full(&mut store, other, Ok(Some(6))), Err(LATER));
    assert_eq!(full(&mut store, one, Ok(Some(9))), Err(LATER));
    // Something else that goes wrong isn't the answer yet.
    assert_eq!(full(&mut store, one, Err(Wrong::Failed)), Err(FAILED));
    assert_eq!(full(&mut store, one, Ok(None)), Err(NO_ROOM));
    assert_eq!(full(&mut store, one, Ok(Some(9))), Err(LATER));
    let since = [None, None, Some(5), Some(9), Some(9), None];
    assert_eq!(store.tree.since, since);

    // What is done forgets it, and so does another instance.
    store.tree.since.clear();
    store.find(one, OWN, "small").unwrap();
    assert_eq!(full(&mut store, one, Ok(Some(3))), Err(LATER));
    let again = writer(3, 2, 0);
    assert_eq!(full(&mut store, again, Ok(Some(3))), Err(LATER));
    assert_eq!(full(&mut store, other, Ok(None)), Err(NO_ROOM));
    assert_eq!(store.tree.since, [None, None, Some(6)]);

    // What a file can't have for its size is no matter of blocks.
    store.tree.wrong = Some(Wrong::NoRoom);
    assert_eq!(store.change(again, REMOVE, OWN, "empty"), Err(NO_ROOM));
    assert_eq!(store.tree.since.len(), 3);

    // The step is on their own account, and none is begun that is too much.
    store.now += SECOND;
    store.tree.cost = 60;
    let words = with(&[EPOCH, OWN, 9, 5], b"empty");
    let mut steps = 0;
    loop {
        store.tree.wrong = Some(Wrong::NoBlocks);
        store.tree.frees = vec![Ok(Some(1))];
        match store.call(again, REMOVE, &words).0.label {
            LATER => steps += 1,
            label => break assert_eq!(label, TOO_MUCH),
        }
        assert!(steps < 100);
    }
    // Each has cost the change's looks and the step's.
    assert_eq!(steps, 4);
    // The step was not begun.
    assert_eq!(store.tree.frees.len(), 1);
    let _ = (file, draft);
}
