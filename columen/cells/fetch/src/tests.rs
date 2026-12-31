//! A store that is whole, slow, changed under way, gone; and one that says
//! what it likes.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::*;
use std::string::String;
use std::vec::Vec;
use std::{assert, assert_eq, format, vec};

const ROOM: usize = 1 << 13;

/// A store with files, in which every call may fail.
struct Fake {
    files: Vec<(String, Vec<u8>)>,
    kind: Kind,
    /// What its size is said to be more.
    longer: u64,
    /// It gives so many bytes at once at most.
    most: usize,
    memory: Vec<u8>,
    /// What comes of the next calls, the last one first; then all is well.
    fails: Vec<Option<No>>,
    /// The numbers of the files that are open, and the next.
    open: Vec<(usize, usize)>,
    next: usize,
    calls: usize,
    pauses: usize,
    begins: usize,
    /// So many pauses there is time for.
    time: usize,
}

impl Fake {
    fn new(files: &[&[u8]]) -> Fake {
        let named = |bytes: &&[u8]| (text(&wanted(bytes, 0)), bytes.to_vec());
        Fake {
            files: files.iter().map(named).collect(),
            kind: Kind::File,
            longer: 0,
            most: usize::MAX,
            memory: vec![0x55; ROOM],
            fails: vec![],
            open: vec![],
            next: 0,
            calls: 0,
            pauses: 0,
            begins: 0,
            time: 20,
        }
    }

    fn call(&mut self) -> Result<(), No> {
        self.calls += 1;
        self.fails.pop().flatten().map_or(Ok(()), Err)
    }
}

impl Shop for Fake {
    type File = usize;

    fn room(&self) -> u64 {
        self.memory.len() as u64
    }

    fn find(&mut self, name: &[u8]) -> Result<(usize, Facts), No> {
        self.call()?;
        let is = |(n, _): &(String, Vec<u8>)| n.as_bytes() == name;
        let at = self.files.iter().position(is).ok_or(No::Nothing)?;
        self.next += 1;
        self.open.push((self.next, at));
        assert!(self.open.len() < 3, "it keeps files open");
        let facts = Facts {
            kind: self.kind,
            size: self.files[at].1.len() as u64 + self.longer,
            changed: 0,
            runs: false,
        };
        Ok((self.next, facts))
    }

    fn read(&mut self, file: usize, (from, count): (u64, u64), at: u64) -> Result<u64, No> {
        self.call()?;
        let (from, count, at) = (from as usize, count as usize, at as usize);
        assert!(count > 0 && at + count <= self.memory.len());
        let open = self.open.iter().find(|(n, _)| *n == file);
        let (_, which) = open.ok_or(No::Stale)?;
        let bytes = &self.files[*which].1;
        let there = bytes.get(from..).unwrap_or(&[]);
        let there = &there[..there.len().min(count).min(self.most)];
        self.memory[at..at + there.len()].copy_from_slice(there);
        Ok(there.len() as u64)
    }

    fn word(&self, at: u64) -> Option<u64> {
        let bytes = self.memory.get(at as usize..at as usize + 8)?;
        Some(u64::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn close(&mut self, file: usize) {
        self.open.retain(|(n, _)| *n != file);
    }

    fn pause(&mut self) -> bool {
        self.pauses += 1;
        self.pauses < self.time
    }

    fn begins(&mut self) {
        self.pauses = 0;
        self.begins += 1;
    }
}

/// No hash, but another for each content.
fn wanted(bytes: &[u8], from: u64) -> Wanted {
    let mut hash = [0x0102_0304_0506_0708u64, 0, 0, 0xfedc_ba98_7654_3210];
    for (n, byte) in bytes.iter().enumerate() {
        hash[1 + n % 2] = hash[1 + n % 2].rotate_left(7) ^ u64::from(*byte);
    }
    Wanted {
        from,
        length: bytes.len() as u64,
        hash,
    }
}

fn text(wanted: &Wanted) -> String {
    let word = |w: &u64| format!("{:016x}", w.swap_bytes());
    wanted.hash.iter().map(word).collect()
}

fn file(n: u8, length: usize) -> Vec<u8> {
    let byte = |i: usize| (i as u8).wrapping_mul(31).wrapping_add((i >> 8) as u8 ^ n);
    (0..length).map(byte).collect()
}

/// All of a file, part by part, as the supervisor asks for it.
fn whole(fetches: &mut Fetches<Fake>, bytes: &[u8]) -> Result<Vec<u8>, NoFile> {
    let mut all = vec![];
    let mut part = [0; MOST_PART];
    while all.len() < bytes.len() {
        let count = fetches.bring(&wanted(bytes, all.len() as u64), &mut part)?;
        let left = bytes.len() - all.len();
        assert_eq!(count, left.div_ceil(8).min(MOST_PART));
        let words = part[..count].iter().flat_map(|w| w.to_le_bytes());
        all.extend(words.take(left));
    }
    Ok(all)
}

const PART: usize = MOST_PART * 8;

#[test]
fn a_name_is_the_digits_of_the_hash() {
    let words = [7, 9, 0x0102_0304_0506_0708, 1, 2, 0xfedc_ba98_7654_3210];
    let wanted = Wanted::read(words).unwrap();
    assert_eq!((wanted.from, wanted.length), (7, 9));
    assert_eq!(
        &wanted.name()[..],
        b"0807060504030201010000000000000002000000000000001032547698badcfe"
    );
    assert_eq!(wanted.name(), text(&wanted).as_bytes());
    assert_eq!(Wanted::read([9, 9, 0, 0, 0, 0]), None);
    assert_eq!(Wanted::read([0, 0, 0, 0, 0, 0]), None);
}

#[test]
fn what_is_brought_is_the_file() {
    for length in [1, 7, 8, 9, PART - 1, PART, PART + 1, ROOM, ROOM + 1, 50_000] {
        for most in [usize::MAX, 4096, 1000, 13, 1] {
            let (one, two) = (file(1, length), file(2, length + 3));
            let mut shop = Fake::new(&[&one, &two]);
            shop.most = most;
            let mut fetches = Fetches::new(shop);
            assert_eq!(whole(&mut fetches, &one), Ok(one.clone()));
            let calls = fetches.shop.calls;
            if most == usize::MAX {
                // One to find it, and one for as much as there is room for;
                // what is left of the memory behind the last whole part is
                // read once more.
                let each = ROOM / PART * PART;
                let rooms = 1 + length.saturating_sub(ROOM).div_ceil(each);
                assert_eq!(calls, 1 + rooms);
            }
            assert_eq!(whole(&mut fetches, &two), Ok(two));
            assert_eq!(fetches.shop.open.len(), 1);
            assert_eq!(whole(&mut fetches, &one), Ok(one));
        }
    }
}

/// From any byte that is wanted: the one before it stopped there.
#[test]
fn it_begins_anywhere() {
    let one = file(3, 30_000);
    let mut part = [0; MOST_PART];
    let mut fetches = Fetches::new(Fake::new(&[&one]));
    for from in [PART * 3, 0, PART * 9, PART, 3, 29_999] {
        let count = fetches.bring(&wanted(&one, from as u64), &mut part);
        let words = part[..count.unwrap()].iter().flat_map(|w| w.to_le_bytes());
        let there = &one[from..];
        assert!(words.zip(there).all(|(a, b)| a == *b), "{from}");
    }
}

#[test]
fn what_is_not_the_file_is_said() {
    let (one, two) = (file(4, 5000), file(5, 5000));
    let of = |change: fn(&mut Fake)| {
        let mut shop = Fake::new(&[&one]);
        change(&mut shop);
        let mut fetches = Fetches::new(shop);
        let done = whole(&mut fetches, &one).unwrap_err();
        assert_eq!(fetches.shop.open, []);
        assert_eq!(fetches.shop.pauses, 0);
        done
    };
    assert_eq!(of(|shop| shop.files.clear()), NoFile::Absent);
    assert_eq!(of(|shop| shop.kind = Kind::Directory), NoFile::Absent);
    assert_eq!(of(|shop| shop.longer = 1), NoFile::Length);
    // It says that it is as long, and ends before that.
    assert_eq!(
        of(|shop| {
            shop.longer = 1;
            shop.files[0].1.pop();
        }),
        NoFile::Length
    );
    assert_eq!(of(|shop| shop.memory.clear()), NoFile::Gone);
    let mut fetches = Fetches::new(Fake::new(&[&one]));
    assert_eq!(whole(&mut fetches, &two), Err(NoFile::Absent));
    assert_eq!(whole(&mut fetches, &one), Ok(one));
}

/// Whatever fails at each of its calls: what says something about the file
/// ends it, and all else is asked again until it is there, or until there is
/// no more time. Then that is said, and not that the file is not there.
#[test]
fn what_the_store_can_not_say_is_asked_again() {
    let one = file(6, 20_000);
    let call = |status| No::Call(Error::Kernel(status));
    let ends = [
        (No::Nothing, NoFile::Absent),
        (No::NotThat, NoFile::Absent),
        (No::Damaged, NoFile::Damaged),
        (No::Refused, NoFile::Gone),
        (call(Status::EmptySlot), NoFile::Gone),
    ];
    let again = [
        call(Status::PeerGone),
        call(Status::TimedOut),
        call(Status::NotConfigured),
        No::Stale,
        No::Failed,
        No::TooMuch,
        No::Full,
        No::Later,
        No::Answer(77),
    ];
    for at in 0..4 {
        let fails = |no: No, times: usize| {
            let mut shop = Fake::new(&[&one]);
            shop.fails = vec![Some(no); times];
            shop.fails.extend(vec![None; at]);
            Fetches::new(shop)
        };
        for (no, not) in ends {
            let mut fetches = fails(no, 1);
            assert_eq!(whole(&mut fetches, &one), Err(not), "{no:?} at {at}");
            assert_eq!(fetches.shop.open, []);
        }
        for no in again {
            let mut fetches = fails(no, 5);
            assert_eq!(whole(&mut fetches, &one), Ok(one.clone()), "{no:?} at {at}");
            let mut fetches = fails(no, 10_000);
            assert_eq!(whole(&mut fetches, &one), Err(NoFile::Later));
            assert_eq!(fetches.shop.pauses, 20);
            assert_eq!(fetches.shop.open, []);
            fetches.shop.fails.clear();
            assert_eq!(whole(&mut fetches, &one), Ok(one.clone()));
        }
    }
}

/// A clock that stands still does not keep it for ever.
#[test]
fn it_comes_to_an_end_without_a_clock() {
    let one = file(7, 100);
    let mut shop = Fake::new(&[&one]);
    shop.fails = vec![Some(No::Later); 100_000];
    shop.time = usize::MAX;
    let mut fetches = Fetches::new(shop);
    assert_eq!(whole(&mut fetches, &one), Err(NoFile::Later));
    assert_eq!(fetches.shop.calls, MOST_TIMES as usize);
}

/// A store that says that it read what it can't have: nothing of it leads
/// out of the memory, or on for ever.
#[test]
fn a_store_that_gives_fewer_or_more_ends_too() {
    struct Odd(u64);
    impl Shop for Odd {
        type File = ();
        fn room(&self) -> u64 {
            4096
        }
        fn find(&mut self, _: &[u8]) -> Result<((), Facts), No> {
            let kind = Kind::File;
            let size = 5000;
            let (changed, runs) = (0, false);
            Ok((
                (),
                Facts {
                    kind,
                    size,
                    changed,
                    runs,
                },
            ))
        }
        fn read(&mut self, (): (), _: (u64, u64), at: u64) -> Result<u64, No> {
            assert!(at < 4096);
            Ok(self.0)
        }
        fn word(&self, at: u64) -> Option<u64> {
            assert!(at < 4096);
            Some(at)
        }
        fn close(&mut self, (): ()) {}
        fn pause(&mut self) -> bool {
            true
        }
        fn begins(&mut self) {}
    }
    let wanted = Wanted {
        from: 0,
        length: 5000,
        hash: [0; 4],
    };
    let mut part = [0; MOST_PART];
    for (more, is) in [
        (0, Err(NoFile::Length)),
        (1, Ok(MOST_PART)),
        (4096, Ok(MOST_PART)),
        (u64::MAX, Ok(MOST_PART)),
    ] {
        assert_eq!(Fetches::new(Odd(more)).bring(&wanted, &mut part), is);
    }
}
