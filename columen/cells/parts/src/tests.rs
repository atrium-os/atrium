//! Tables that are in order, those of another program, and every kind of
//! damage.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use crate::keep::{Driver, Keeper, News, Said};
use crate::new::Sum;
use crate::table::{read, Is, Odd, Table};
use crate::wanted::{Finds, Want, Which};
use crate::*;
use columen_disk::areas::{Area, Areas};
use std::boxed::Box;
use std::vec;
use std::vec::Vec;

const SECTORS: u64 = 4096;

/// A disk of a few sectors that are not nought, and which can't be read.
#[derive(Clone)]
struct Image {
    sectors: u64,
    all: std::collections::BTreeMap<u64, Block>,
    fails: Vec<(u64, Missed)>,
    reads: u32,
}

impl Image {
    fn of(sectors: u64) -> Image {
        Image {
            sectors,
            all: Default::default(),
            fails: Vec::new(),
            reads: 0,
        }
    }

    fn put(&mut self, sector: u64, at: usize, bytes: &[u8]) {
        for (n, byte) in bytes.iter().enumerate() {
            let place = at + n;
            let block = self.all.entry(sector + (place / SECTOR) as u64);
            block.or_insert([0; SECTOR])[place % SECTOR] = *byte;
        }
    }

    fn get(&self, sector: u64, at: usize, count: usize) -> Vec<u8> {
        let of = |place: usize| self.all.get(&(sector + (place / SECTOR) as u64));
        let byte = |place| of(place).map_or(0, |block| block[place % SECTOR]);
        (at..at + count).map(byte).collect()
    }
}

impl Disk for Image {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, into: &mut Block) -> Result<(), Missed> {
        assert!(sector < self.sectors, "it reads {sector}");
        self.reads += 1;
        if let Some((_, missed)) = self.fails.iter().find(|(at, _)| *at == sector) {
            into.fill(0x5a);
            return Err(*missed);
        }
        *into = self.all.get(&sector).copied().unwrap_or([0; SECTOR]);
        Ok(())
    }
}

/// Numbers that look random and are the same each time.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

const DATA: [u8; 16] = *b"what is in it..!";
const BOOT: [u8; 16] = *b"the first to run";

/// A row: its number, what is in it, first and last sector, attributes.
/// Its identity is sixteen times its number.
/// Something that is done to a disk.
type Harm = Box<dyn Fn(&mut Image)>;
type Row = (u32, [u8; 16], u64, u64, u64);

/// How a table of the new kind is laid out.
#[derive(Clone, Copy)]
struct Shape {
    count: u32,
    each: u32,
    /// Where the rows of the first and of the second are.
    rows: [u64; 2],
    usable: (u64, u64),
}

const SHAPE: Shape = Shape {
    count: 128,
    each: 128,
    rows: [2, SECTORS - 33],
    usable: (34, SECTORS - 34),
};

fn guard(image: &mut Image) {
    let count = (image.sectors - 1).min(u32::MAX.into()) as u32;
    let row = [
        &[0, 0, 2, 0, 0xee, 255, 255, 255, 1, 0, 0, 0][..],
        &count.to_le_bytes(),
    ];
    image.put(0, 446, &row.concat());
    image.put(0, 510, &[0x55, 0xaa]);
}

/// Sum the header in this sector again.
fn seal(image: &mut Image, here: u64) {
    image.put(here, 16, &[0; 4]);
    let length = image.get(here, 12, 4);
    let length = u32::from_le_bytes(length.try_into().unwrap()) as usize;
    let sum = Sum::NONE
        .and(&image.get(here, 0, length.min(SECTOR)))
        .done();
    image.put(here, 16, &sum.to_le_bytes());
}

/// Sum the rows again that the header here has.
fn seal_rows(image: &mut Image, here: u64) {
    let word = |at| u32::from_le_bytes(image.get(here, at, 4).try_into().unwrap());
    let bytes = word(80) as usize * word(84) as usize;
    let sum = Sum::NONE.and(&image.get(word(72).into(), 0, bytes)).done();
    image.put(here, 88, &sum.to_le_bytes());
    seal(image, here);
}

fn new(sectors: u64, shape: Shape, rows: &[Row]) -> Image {
    let mut image = Image::of(sectors);
    guard(&mut image);
    for (n, at) in shape.rows.into_iter().enumerate() {
        let (here, other) = [(1, sectors - 1), (sectors - 1, 1)][n];
        for (number, kind, first, last, attributes) in rows {
            let words = [*first, *last, *attributes].map(u64::to_le_bytes).concat();
            let row = [
                &kind[..],
                &[(*number as u8).wrapping_mul(16).max(*number as u8); 16],
                &words,
            ]
            .concat();
            image.put(at, ((number - 1) * shape.each) as usize, &row);
        }
        image.put(here, 0, b"EFI PART\0\0\x01\0\x5c\0\0\0");
        let (first, last) = shape.usable;
        for (at, word) in [(24, here), (32, other), (40, first), (48, last), (72, at)] {
            image.put(here, at, &word.to_le_bytes());
        }
        image.put(here, 56, b"this is the disk");
        image.put(here, 80, &shape.count.to_le_bytes());
        image.put(here, 84, &shape.each.to_le_bytes());
        seal_rows(&mut image, here);
    }
    image
}

const ROWS: &[Row] = &[
    (1, BOOT, 40, 99, 0),
    (2, DATA, 100, 100, 1 << 60),
    // Not in the order of the disk, and one is left out.
    (4, DATA, 2000, SECTORS - 34, 1),
    (128, DATA, 200, 1999, 0),
];

/// Everything that a table has: by the numbers up to that of the last row.
fn all(disk: &mut Image) -> (Result<Table, No>, Vec<(u32, Area)>) {
    let mut room = vec![(0, 0); MOST];
    let mut spans = Spans::over(&mut room);
    let mut result = None;
    let mut found = Vec::new();
    for from in (1..=132).step_by(31) {
        let wants: Vec<Want> = (from..from + 31)
            .map(|n| Want {
                place: 1,
                which: Which::Number(n),
                writable: true,
            })
            .collect();
        let mut finds = Finds::new(&wants);
        let is = read(disk, &mut spans, &mut finds);
        assert!(result.is_none_or(|before| before == is));
        result = Some(is);
        let numbered = (from..).zip(finds.all().map(|(_, area)| area));
        found.extend(numbered.filter(|(_, area)| area.count != 0));
    }
    for (n, (_, area)) in found.iter().enumerate() {
        assert!(area.first + area.count <= disk.sectors);
        for (_, other) in &found[..n] {
            let apart =
                area.first + area.count <= other.first || other.first + other.count <= area.first;
            assert!(apart, "{area:?} {other:?}");
        }
    }
    (result.unwrap(), found)
}

fn area(first: u64, last: u64, writable: bool) -> Area {
    Area {
        first,
        count: last - first + 1,
        writable,
    }
}

fn those(rows: &[Row]) -> Vec<(u32, Area)> {
    let area = |(n, _, first, last, more): &Row| (*n, area(*first, *last, more >> 60 & 1 == 0));
    rows.iter().map(area).collect()
}

fn table(is: Is, identity: &[u8], odd: Odd) -> Result<Table, No> {
    let mut all = [0; 16];
    all[..identity.len()].copy_from_slice(identity);
    Ok(Table {
        is,
        sectors: SECTORS,
        identity: all,
        odd,
    })
}

const ID: &[u8] = b"this is the disk";

#[test]
fn a_sum_is_as_everybody_has_it() {
    assert_eq!(Sum::NONE.and(b"123456789").done(), 0xcbf4_3926);
    assert_eq!(Sum::NONE.and(b"1234").and(b"56789").done(), 0xcbf4_3926);
    assert_eq!(Sum::NONE.done(), 0);
}

#[test]
fn a_new_table_has_its_partitions() {
    let mut disk = new(SECTORS, SHAPE, ROWS);
    assert_eq!(
        all(&mut disk),
        (table(Is::New, ID, Odd::Nothing), those(ROWS))
    );
    // Rows of other lengths, as many as there can be, and none.
    for (count, each, long) in [
        (256, 512, 256),
        (1024, 128, 256),
        (32, 4096, 256),
        (3, 1024, 6),
        (0, 128, 0),
    ] {
        let shape = Shape {
            count,
            each,
            rows: [2, SECTORS - 1 - long],
            usable: (300, 3000),
        };
        let rows = [(1, DATA, 300, 300, 0), (3, BOOT, 301, 3000, 0)];
        let rows = if count == 0 { &[] } else { &rows[..] };
        let mut disk = new(SECTORS, shape, rows);
        let is = all(&mut disk);
        assert_eq!(
            is,
            (table(Is::New, ID, Odd::Nothing), those(rows)),
            "{count} {each}"
        );
    }
    // As many partitions as rows, each beside the next.
    let rows: Vec<Row> = (1..=128)
        .rev()
        .map(|n| (n, DATA, 34 + u64::from(n), 34 + u64::from(n), 0))
        .collect();
    let (is, mut found) = all(&mut new(SECTORS, SHAPE, &rows));
    assert_eq!(is, table(Is::New, ID, Odd::Nothing));
    found.reverse();
    assert_eq!(found, those(&rows));
}

#[test]
fn what_is_wanted_is_found_or_is_nothing() {
    let mut disk = new(SECTORS, SHAPE, ROWS);
    let mut room = vec![(0, 0); MOST];
    let mut spans = Spans::over(&mut room);
    let want = |place, which, writable| Want {
        place,
        which,
        writable,
    };
    let wants = [
        want(3, Which::Unique([64; 16]), true),
        want(1, Which::Unique([64; 16]), false),
        want(2, Which::First(Kind::New(DATA)), true),
        want(4, Which::First(Kind::New(BOOT)), true),
        want(5, Which::Number(128), true),
        want(6, Which::Number(3), true),
        want(7, Which::Unique([0; 16]), true),
        want(8, Which::First(Kind::New([0; 16])), true),
        want(9, Which::First(Kind::Old(0xee)), true),
        want(10, Which::Unique([32; 16]), true),
    ];
    let nothing = Area {
        first: 0,
        count: 0,
        writable: false,
    };
    let mut must = vec![
        (3, area(2000, SECTORS - 34, true)),
        (1, area(2000, SECTORS - 34, false)),
        (2, area(100, 100, false)),
        (4, area(40, 99, true)),
        (5, area(200, 1999, true)),
        (6, nothing),
        (7, nothing),
        (8, nothing),
        (9, nothing),
        (10, area(100, 100, false)),
    ];
    let mut finds = Finds::new(&wants);
    // The second time it finds the same and not each twice.
    for _ in 0..2 {
        read(&mut disk, &mut spans, &mut finds).unwrap();
        assert_eq!(finds.all().collect::<Vec<_>>(), must);
    }
    // Two of the same identity are neither, whoever else is found.
    for (here, at) in [(1, 2), (SECTORS - 1, SECTORS - 33)] {
        disk.put(at, 127 * 128 + 16, &[64; 16]);
        seal_rows(&mut disk, here);
    }
    read(&mut disk, &mut spans, &mut finds).unwrap();
    (must[0].1, must[1].1) = (nothing, nothing);
    assert_eq!(finds.all().collect::<Vec<_>>(), must);
    // After an error there is nothing of what was there before.
    disk.fails = vec![(0, Missed::Gone)];
    assert_eq!(read(&mut disk, &mut spans, &mut finds), Err(No::Gone));
    assert!(finds.all().all(|(_, area)| area == nothing));
}

/// Each thing that can be wrong with one of the two tables, whose sums are
/// right: the other one is used, and without it there is none.
#[test]
fn a_damaged_table_is_not_used_and_the_other_one_is() {
    let good = new(SECTORS, SHAPE, ROWS);
    let last = SECTORS - 1;
    let long = |word: u64| word.to_le_bytes().to_vec();
    let short = |word: u32| word.to_le_bytes().to_vec();
    // In the header: where, what, and whether a table can be so.
    let headers: Vec<(usize, Vec<u8>)> = [
        (0, b"EFI PARU".to_vec()),
        (8, short(0x2_0000)),
        (12, short(91)),
        (12, short(0)),
        (12, short(513)),
        (12, short(u32::MAX)),
        (24, long(2)),
        (24, long(0)),
        (40, long(3000)),
        (40, long(0)),
        (40, long(1)),
        (40, long(u64::MAX)),
        (48, long(SECTORS)),
        (48, long(last)),
        (48, long(u64::MAX)),
        (48, long(33)),
        (72, long(0)),
        (72, long(1)),
        (72, long(20)),
        (72, long(3000)),
        (72, long(last)),
        (72, long(SECTORS)),
        (72, long(SECTORS - 20)),
        (72, long(u64::MAX)),
        (72, long(u64::MAX - 31)),
        (80, short(1025)),
        (80, short(u32::MAX)),
        (80, short(1 << 25)),
        (84, short(0)),
        (84, short(64)),
        (84, short(192)),
        (84, short(8192)),
        (84, short(u32::MAX)),
        (88, short(1)),
    ]
    .to_vec();
    // In the rows, whose sum is right too.
    let rows: Vec<(usize, Vec<u8>)> = [
        (32, long(33)),
        (32, long(0)),
        (32, long(101)),
        (40, long(39)),
        (40, long(100)),
        (40, long(SECTORS - 33)),
        (40, long(u64::MAX)),
        (128 + 40, long(200)),
        (
            2 * 128,
            [DATA.to_vec(), vec![9; 16], long(50), long(60)].concat(),
        ),
        (
            2 * 128,
            [DATA.to_vec(), vec![9; 16], long(34), long(SECTORS - 34)].concat(),
        ),
    ]
    .to_vec();
    let both = |n: usize| [(1, 2), (last, SECTORS - 33)][n];
    let mut damaged: [Vec<Harm>; 2] = [Vec::new(), Vec::new()];
    for (n, damaged) in damaged.iter_mut().enumerate() {
        let (here, at) = both(n);
        for (place, bytes) in headers.clone() {
            // Of the second one these are something else.
            if n == 1 && place == 24 && bytes == long(last) {
                continue;
            }
            damaged.push(Box::new(move |image| {
                image.put(here, place, &bytes);
                seal(image, here);
            }));
        }
        for (place, bytes) in rows.clone() {
            damaged.push(Box::new(move |image| {
                image.put(at, place, &bytes);
                seal_rows(image, here);
            }));
        }
        // A sum that is not right, and what can't be read.
        for (sector, place) in [(here, 16), (here, 60), (here, 91), (at, 0), (at + 31, 511)] {
            damaged.push(Box::new(move |image| {
                let is = image.get(sector, place, 1)[0];
                image.put(sector, place, &[is ^ 4]);
            }));
        }
        for sector in [here, at, at + 31] {
            damaged.push(Box::new(move |image| {
                image.fails.push((sector, Missed::Failed))
            }));
        }
    }
    let [firsts, seconds] = &damaged[..] else {
        panic!()
    };
    for (n, first) in firsts.iter().enumerate() {
        let mut disk = good.clone();
        first(&mut disk);
        assert_eq!(
            all(&mut disk),
            (table(Is::New, ID, Odd::First), those(ROWS)),
            "{n}"
        );
        for (m, second) in seconds.iter().enumerate() {
            let mut disk = disk.clone();
            second(&mut disk);
            assert_eq!(all(&mut disk), (Err(No::Damaged), vec![]), "{n} {m}");
        }
    }
    for (n, second) in seconds.iter().enumerate() {
        let mut disk = good.clone();
        second(&mut disk);
        let (is, found) = all(&mut disk);
        let is = is.unwrap();
        assert_eq!((is.is, found), (Is::New, those(ROWS)), "{n}");
        // Of its rows only the sum is looked at now.
        let rows = headers.len()..headers.len() + rows.len();
        // That the first sector for partitions is another one can be.
        let must = if rows.contains(&n) || headers.get(n) == Some(&(40, long(3000))) {
            Odd::Unlike
        } else if n < headers.len() - 1 || is.odd == Odd::Second {
            Odd::Second
        } else {
            is.odd
        };
        assert_eq!(is.odd, must, "{n}");
    }
}

#[test]
fn a_disk_that_has_grown_is_read_by_its_first_table() {
    let mut disk = new(SECTORS, SHAPE, ROWS);
    disk.sectors = 2 * SECTORS;
    let is = |odd| {
        let mut is = table(Is::New, ID, odd).unwrap();
        is.sectors = 2 * SECTORS;
        Ok(is)
    };
    assert_eq!(all(&mut disk), (is(Odd::Nothing), those(ROWS)));
    // Its rows are damaged, and it still knows where the other one is.
    disk.put(2, 5, &[1]);
    assert_eq!(all(&mut disk), (is(Odd::First), those(ROWS)));
    disk.put(1, 5, &[1]);
    assert_eq!(all(&mut disk), (Err(No::Damaged), vec![]));
    // One that has shrunk has partitions that are not there.
    let mut disk = new(SECTORS, SHAPE, ROWS);
    disk.sectors = SECTORS - 34;
    assert_eq!(all(&mut disk), (Err(No::Damaged), vec![]));
    // The first one says that the second one is itself, or not there.
    for other in [0, 1, SECTORS, u64::MAX] {
        let mut disk = new(SECTORS, SHAPE, ROWS);
        disk.put(1, 32, &other.to_le_bytes());
        seal(&mut disk, 1);
        assert_eq!(
            all(&mut disk),
            (table(Is::New, ID, Odd::Second), those(ROWS))
        );
    }
}

/// Status, type, first, count.
type Old = (u8, u8, u32, u32);
/// The rows of tables of the old kind, and what is found by them.
type Cut<'a> = (&'a [Old], &'a [(u32, Area)]);

fn put_old(image: &mut Image, sector: u64, rows: &[Old]) {
    for (n, (status, kind, first, count)) in rows.iter().enumerate() {
        let row = [
            &[*status, 1, 2, 3, *kind, 4, 5, 6][..],
            &first.to_le_bytes(),
            &count.to_le_bytes(),
        ];
        image.put(sector, 446 + 16 * n, &row.concat());
    }
    image.put(sector, 510, &[0x55, 0xaa]);
}

fn old(rows: &[Old]) -> Image {
    let mut image = Image::of(SECTORS);
    put_old(&mut image, 0, rows);
    image.put(0, 440, &[1, 2, 3, 4]);
    image
}

#[test]
fn an_old_table_has_its_partitions_and_those_within() {
    let rows = [
        (0x80, 0x0c, 63, 937),
        (0, 5, 1000, 1000),
        (0, 0, 7, 0),
        (0, 0x83, 2000, 2096),
    ];
    let mut disk = old(&rows);
    put_old(&mut disk, 1000, &[(0, 7, 10, 90), (0, 5, 100, 100)]);
    // One without a partition of its own.
    put_old(&mut disk, 1100, &[(0, 0, 0, 0), (0, 5, 200, 800)]);
    put_old(&mut disk, 1200, &[(0, 0x83, 1, 799)]);
    let is = |odd| table(Is::Old, &[1, 2, 3, 4], odd);
    let first = [
        (1, area(63, 999, true)),
        (4, area(2000, 4095, true)),
        (5, area(1010, 1099, true)),
    ];
    let whole = [&first[..], &[(6, area(1201, 1999, true))]].concat();
    assert_eq!(all(&mut disk), (is(Odd::Nothing), whole.clone()));
    let mut found = None;
    for kind in [Kind::Old(0x83), Kind::Old(0x0c), Kind::Old(5), Kind::Whole] {
        let wants = [Want {
            place: 1,
            which: Which::First(kind),
            writable: false,
        }];
        let mut finds = Finds::new(&wants);
        read(&mut disk, &mut Spans::over(&mut [(0, 0); 200]), &mut finds).unwrap();
        let (_, area) = finds.all().next().unwrap();
        found = found.or(Some(area.first));
        assert_eq!(area.count == 0, matches!(kind, Kind::Old(5) | Kind::Whole));
        assert!(!area.writable);
    }
    assert_eq!(found, Some(2000));
    // A chain that is not in order ends where it is not.
    let cuts: [Cut<'_>; 8] = [
        // Back, to itself, and to where the partition before is.
        (&[(0, 0, 0, 0), (0, 5, 0, 800)], &[]),
        (&[(0, 0, 0, 0), (0, 5, 100, 800)], &[]),
        (&[(0, 0, 0, 0), (0, 5, 50, 800)], &[]),
        (
            &[(0, 7, 10, 90), (0, 5, 150, 800)],
            &[(6, area(1110, 1199, true))],
        ),
        // Out of it.
        (&[(0, 0, 0, 0), (0, 5, 200, 801)], &[]),
        (&[(0, 0, 0, 0), (0, 5, 1000, 1)], &[]),
        (&[(0, 7, 10, 891), (0, 0, 0, 0)], &[]),
        // What leads on is no chain.
        (
            &[(0, 7, 10, 890), (0, 7, 200, 1)],
            &[(6, area(1110, 1999, true))],
        ),
    ];
    for (n, (rows, more)) in cuts.into_iter().enumerate() {
        let mut disk = disk.clone();
        disk.put(1100, 446, &[0; 32]);
        put_old(&mut disk, 1100, rows);
        let must = [&first[..], more].concat();
        assert_eq!(all(&mut disk), (is(Odd::Chain), must), "{n}");
    }
    let mut unsigned = disk.clone();
    unsigned.put(1200, 510, &[0]);
    assert_eq!(all(&mut unsigned), (is(Odd::Chain), first.to_vec()));
    disk.fails = vec![(1200, Missed::Failed)];
    assert_eq!(all(&mut disk), (is(Odd::Chain), first.to_vec()));
    disk.fails = vec![(1200, Missed::Gone)];
    assert_eq!(all(&mut disk), (Err(No::Gone), vec![]));
    // The longest chain, and a longer one.
    for (links, odd) in [(128, Odd::Nothing), (129, Odd::Chain)] {
        let mut disk = old(&[(0, 0x0f, 1000, 3000)]);
        for n in 0..links {
            let next = if n + 1 < links {
                (0, 5, 2 * n + 2, 2)
            } else {
                (0, 0, 0, 0)
            };
            put_old(&mut disk, u64::from(1000 + 2 * n), &[(0, 7, 1, 1), next]);
        }
        let (is, found) = all(&mut disk);
        assert_eq!((is.unwrap().odd, found.len()), (odd, 128));
    }
}

#[test]
fn an_old_table_that_can_not_be_is_none() {
    for rows in [
        [(0x81, 7, 10, 10), (0, 0, 0, 0)],
        [(1, 0, 0, 0), (0, 7, 10, 10)],
        [(0, 7, 0, 10), (0, 0, 0, 0)],
        [(0, 7, 10, 0), (0, 0, 0, 0)],
        [(0, 7, 10, 4087), (0, 0, 0, 0)],
        [(0, 7, u32::MAX, u32::MAX), (0, 0, 0, 0)],
        [(0, 7, 10, 10), (0, 7, 19, 1)],
        [(0, 7, 15, 1), (0, 5, 10, 10)],
    ] {
        assert_eq!(all(&mut old(&rows)), (Err(No::Damaged), vec![]), "{rows:?}");
    }
    // To the last sector, beside each other, and none at all.
    let (is, found) = all(&mut old(&[(0, 7, 10, 10), (0, 7, 20, 4076)]));
    assert_eq!((is.unwrap().is, found.len()), (Is::Old, 2));
    let (is, found) = all(&mut old(&[]));
    assert_eq!((is.unwrap().is, found.len()), (Is::Old, 0));
    // Two that have a chain: the first one's is followed.
    let mut disk = old(&[(0, 5, 100, 100), (0, 5, 200, 100)]);
    put_old(&mut disk, 100, &[(0, 7, 1, 1)]);
    put_old(&mut disk, 200, &[(0, 7, 1, 1)]);
    let (is, found) = all(&mut disk);
    assert_eq!(
        (is.unwrap().odd, found),
        (Odd::Chain, vec![(5, area(101, 101, true))])
    );
    // A disk too large for it, and one that has no sector.
    let mut disk = old(&[(0, 7, u32::MAX, u32::MAX)]);
    disk.sectors = 1 << 40;
    let end = u64::from(u32::MAX) * 2 - 1;
    assert_eq!(all(&mut disk).1, [(1, area(u32::MAX.into(), end, true))]);
    let (is, found) = all(&mut Image::of(0));
    assert_eq!((is.unwrap().is, found.len()), (Is::Nothing, 0));
}

#[test]
fn a_disk_without_a_table_is_one_partition_or_nothing() {
    let whole = |disk: &mut Image| {
        let must = vec![(1, area(0, SECTORS - 1, true))];
        assert_eq!(all(disk), (table(Is::Whole, &[], Odd::Nothing), must));
    };
    let mut disk = Image::of(SECTORS);
    assert_eq!(
        all(&mut disk),
        (table(Is::Nothing, &[], Odd::Nothing), vec![])
    );
    let fat = [
        &[0xeb, 0x58, 0x90][..],
        b"whatever",
        &[0, 2, 8, 32, 0, 2, 0, 0, 0, 0, 0xf8],
    ]
    .concat();
    disk.put(0, 0, &fat);
    assert_eq!(
        all(&mut disk),
        (table(Is::Nothing, &[], Odd::Nothing), vec![])
    );
    disk.put(0, 510, &[0x55, 0xaa]);
    whole(&mut disk);
    // What stands where the rows would be is a message there.
    let text = (0..64).map(|n| b"This is not a bootable disk. "[n % 29]);
    disk.put(0, 446, &text.collect::<Vec<_>>());
    whole(&mut disk);
    for (name, jump) in [
        (b"EXFAT   ", [0xeb, 0x76, 0x90]),
        (b"NTFS    ", [0xe9, 1, 2]),
    ] {
        let mut disk = disk.clone();
        disk.put(0, 0, &[&jump[..], name, &[0; 53]].concat());
        whole(&mut disk);
    }
    // It has rows that are in order: then it is a table.
    let mut disk = old(&[(0, 7, 10, 10)]);
    disk.put(0, 0, &fat);
    let (is, found) = all(&mut disk);
    assert_eq!((is.unwrap().is, found.len()), (Is::Old, 1));
    // The same text in what is no volume is damage.
    for (at, byte) in [
        (0, 0x33),
        (12, 3),
        (13, 3),
        (13, 0),
        (14, 0),
        (16, 0),
        (16, 3),
        (21, 0x12),
    ] {
        let mut disk = Image::of(SECTORS);
        disk.put(0, 0, &fat);
        disk.put(0, at, &[byte]);
        disk.put(0, 446, b"no table at all.");
        disk.put(0, 510, &[0x55, 0xaa]);
        assert_eq!(all(&mut disk).0, Err(No::Damaged), "{at}");
    }
    disk.fails = vec![(0, Missed::Failed)];
    assert_eq!(all(&mut disk).0, Err(No::Damaged));
}

/// Whatever is on the disk: no sector is read that isn't there, nothing
/// that is found is outside or meets another one (`all` looks), and it has
/// an end.
#[test]
fn whatever_a_disk_says_nothing_worse_comes_of_it() {
    std::thread::scope(|all| {
        for seed in 0..4 {
            all.spawn(move || whatever(Random(0x00c0_ffee + seed)));
        }
    });
}

fn whatever(mut random: Random) {
    let mut tables = [0u32; 3];
    let mut old = old(&[(0, 7, 63, 937), (0, 5, 1000, 1000), (0, 7, 2000, 9)]);
    put_old(&mut old, 1000, &[(0, 7, 10, 90), (0, 5, 100, 100)]);
    put_old(&mut old, 1100, &[(0, 7, 10, 90), (0, 0, 0, 0)]);
    let new = new(SECTORS, SHAPE, ROWS);
    for round in 0..8_000 {
        let is_old = round % 2 == 0;
        let mut disk = if is_old { old.clone() } else { new.clone() };
        for _ in 0..1 + random.below(3) {
            let (sector, at) = match (is_old, random.below(3)) {
                (true, 0) => (0, 446 + random.below(66)),
                (true, _) => (1000 + 100 * random.below(2), 446 + random.below(66)),
                (false, 0) => ([1, SECTORS - 1][random.below(2) as usize], random.below(96)),
                (false, _) => (
                    [2, SECTORS - 33][random.below(2) as usize],
                    random.below(512),
                ),
            };
            let word = [random.next(), random.below(5000), u64::MAX, 0][random.below(4) as usize];
            let bytes = [1, 4, 8][random.below(3) as usize];
            disk.put(
                sector,
                at as usize,
                &word.to_le_bytes()[..bytes.min(512 - at as usize)],
            );
        }
        if !is_old && random.below(4) != 0 {
            for here in [1, SECTORS - 1] {
                let small = disk.get(here, 82, 2) == [0, 0] && disk.get(here, 86, 2) == [0, 0];
                if small {
                    seal_rows(&mut disk, here);
                }
            }
        }
        let mut finds = Finds::new(&[]);
        let is = read(&mut disk, &mut Spans::over(&mut [(0, 0); 200]), &mut finds);
        assert!(disk.reads < 700);
        let _ = all(&mut disk);
        tables[match is {
            Err(_) => 0,
            Ok(table) if table.odd == Odd::Nothing => 1,
            Ok(_) => 2,
        }] += 1;
    }
    assert!(tables.iter().all(|n| *n > 150), "{tables:?}");
    // Sectors of nothing but chance.
    for _ in 0..12_000 {
        let mut disk = Image::of(1 + random.below(SECTORS));
        for sector in [0, 1, disk.sectors - 1] {
            let bytes: Vec<u8> = (0..64).flat_map(|_| random.next().to_le_bytes()).collect();
            disk.put(sector, 0, &bytes);
        }
        disk.put(0, 510, &[0x55, 0xaa]);
        for row in 0..4 {
            disk.put(0, 446 + 16 * row, &[0]);
            disk.put(
                0,
                454 + 16 * row,
                &(random.below(5000) as u32).to_le_bytes(),
            );
            disk.put(
                0,
                458 + 16 * row,
                &(random.below(3000) as u32).to_le_bytes(),
            );
        }
        let _ = read(
            &mut disk,
            &mut Spans::over(&mut [(0, 0); 200]),
            &mut Finds::new(&[]),
        );
    }
}

/// The driver of a disk, which can begin anew at any call.
struct Model {
    image: Image,
    epoch: u64,
    /// After so many more calls it does.
    ends: Option<u32>,
    away: bool,
    areas: Areas,
    said: u32,
}

impl Model {
    fn of(image: Image) -> Model {
        Model {
            image,
            epoch: 5,
            ends: None,
            away: false,
            areas: Areas::NONE,
            said: 0,
        }
    }

    fn begins_anew(&mut self) {
        (self.epoch, self.areas) = (self.epoch + 1, Areas::NONE);
    }

    fn step(&mut self) {
        match &mut self.ends {
            Some(0) => {
                self.ends = None;
                self.begins_anew();
            }
            Some(n) => *n -= 1,
            None => {}
        }
    }
}

impl Driver for Model {
    fn asks(&mut self) -> Option<(u64, u64)> {
        self.step();
        (!self.away).then_some((self.epoch, self.image.sectors))
    }

    fn read(&mut self, sector: u64, into: &mut Block) -> Result<u64, Missed> {
        self.step();
        let one = Area {
            first: sector,
            count: 1,
            writable: false,
        };
        if self.away || self.areas.meets(one) {
            return Err(Missed::Gone);
        }
        Disk::read(&mut self.image, sector, into).map(|()| self.epoch)
    }

    fn says(&mut self, place: u8, area: Area, epoch: u64) -> Said {
        self.step();
        self.said += 1;
        let sectors = self.image.sectors;
        if self.away {
            Said::Gone
        } else if epoch != self.epoch || self.areas.say(place.into(), area, sectors) {
            Said::In(self.epoch)
        } else {
            Said::Otherwise
        }
    }
}

const WANTS: &[Want] = &[
    Want {
        place: 1,
        which: Which::Number(4),
        writable: true,
    },
    Want {
        place: 2,
        which: Which::First(Kind::New(BOOT)),
        writable: false,
    },
    Want {
        place: 9,
        which: Which::Number(77),
        writable: true,
    },
];

fn right(model: &Model) {
    let is = [1, 2, 9].map(|n| model.areas.at(n));
    let must = [area(2000, SECTORS - 34, true), area(40, 99, false)];
    assert_eq!(is[..2], must.map(Some));
    assert_eq!(is[2].map(|area| area.count), Some(0));
}

fn none_is(model: &Model) {
    let is = [1, 2, 9].map(|n| model.areas.at(n).map(|area| area.count));
    assert_eq!(is, [Some(0); 3]);
}

#[test]
fn the_places_are_said_once_for_each_start_of_the_driver() {
    let mut room = vec![(0, 0); MOST];
    let mut keeper = Keeper::new(WANTS, Spans::over(&mut room));
    let mut model = Model::of(new(SECTORS, SHAPE, ROWS));
    model.away = true;
    assert_eq!(keeper.looks(&mut model), None);
    model.away = false;
    let is = table(Is::New, ID, Odd::Nothing).unwrap();
    assert_eq!(keeper.looks(&mut model), Some(News::Said(is)));
    right(&model);
    let reads = model.image.reads;
    assert_eq!(keeper.looks(&mut model), None);
    assert_eq!((model.said, model.image.reads), (3, reads));
    model.begins_anew();
    assert_eq!(keeper.looks(&mut model), Some(News::Said(is)));
    right(&model);
    // A damaged second table is the same disk still.
    model.begins_anew();
    model.image.put(SECTORS - 1, 60, &[1]);
    let is = table(Is::New, ID, Odd::Second).unwrap();
    assert_eq!(keeper.looks(&mut model), Some(News::Said(is)));
    right(&model);
    // The next one of this program says the same again.
    let mut other = vec![(0, 0); MOST];
    let mut other = Keeper::new(WANTS, Spans::over(&mut other));
    assert_eq!(other.looks(&mut model), Some(News::Said(is)));
    right(&model);
    // And one that wants something else is told.
    let wants = [Want {
        writable: false,
        ..WANTS[0]
    }];
    let mut other = vec![(0, 0); MOST];
    let mut other = Keeper::new(&wants, Spans::over(&mut other));
    assert_eq!(other.looks(&mut model), Some(News::Otherwise));
    assert_eq!(other.looks(&mut model), None);
    right(&model);
}

#[test]
fn whenever_the_driver_begins_anew_nothing_wrong_is_said() {
    let mut whole = 0;
    for ends in 0..80 {
        let mut room = vec![(0, 0); MOST];
        let mut keeper = Keeper::new(WANTS, Spans::over(&mut room));
        let mut model = Model::of(new(SECTORS, SHAPE, ROWS));
        model.ends = Some(ends);
        let mut looks = 0;
        while model.ends.is_some() || !keeper.has_said() {
            let _ = keeper.looks(&mut model);
            looks += 1;
            assert!(looks < 100, "{ends}");
        }
        right(&model);
        whole += u32::from(looks > 2);
    }
    assert!(whole > 10);
}

/// Half of a table from the one disk and half from the next is nobody's.
#[test]
fn a_disk_that_changes_while_it_is_read_is_read_again() {
    let mut anew = 0;
    for ends in 1..30 {
        let mut room = vec![(0, 0); MOST];
        let mut keeper = Keeper::new(WANTS, Spans::over(&mut room));
        let mut model = Model::of(new(SECTORS, SHAPE, ROWS));
        model.ends = Some(ends);
        let news = keeper.looks(&mut model);
        // It began anew while the table was read or the places were said.
        if model.ends.is_none() {
            assert_eq!(news, None, "{ends}");
            assert!(!keeper.has_said());
            anew += u32::from(model.said == 0);
        }
    }
    assert!(anew > 10);
}

#[test]
fn another_disk_has_no_places() {
    let good = new(SECTORS, SHAPE, ROWS);
    let changes: [fn(&mut Image); 6] = [
        // Another identity, another size, another place, another right, none
        // at all, and damage.
        |image| {
            for here in [1, SECTORS - 1] {
                image.put(here, 56, b"that");
                seal(image, here);
            }
        },
        |image| image.sectors += 1,
        |image| {
            for (here, at) in [(1, 2), (SECTORS - 1, SECTORS - 33)] {
                image.put(at, 40, &98u64.to_le_bytes());
                seal_rows(image, here);
            }
        },
        |image| {
            for (here, at) in [(1, 2), (SECTORS - 1, SECTORS - 33)] {
                image.put(at, 3 * 128 + 48, &(1u64 << 60).to_le_bytes());
                seal_rows(image, here);
            }
        },
        |image| image.put(0, 510, &[0]),
        |image| {
            image.put(1, 0, &[0]);
            image.put(SECTORS - 1, 0, &[0]);
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let mut room = vec![(0, 0); MOST];
        let mut keeper = Keeper::new(WANTS, Spans::over(&mut room));
        let mut model = Model::of(good.clone());
        assert!(matches!(keeper.looks(&mut model), Some(News::Said(_))));
        model.begins_anew();
        change(&mut model.image);
        let is = keeper.looks(&mut model);
        let must = if n == 5 { News::Damaged } else { News::Another };
        assert_eq!(is, Some(must), "{n}");
        none_is(&model);
        assert_eq!(keeper.looks(&mut model), None);
        // The one from before is known again.
        model.image = good.clone();
        model.begins_anew();
        assert!(matches!(keeper.looks(&mut model), Some(News::Said(_))));
        right(&model);
    }
    // One that is damaged from the beginning, and is good later.
    let mut room = vec![(0, 0); MOST];
    let mut keeper = Keeper::new(WANTS, Spans::over(&mut room));
    let mut model = Model::of(good.clone());
    changes[5](&mut model.image);
    assert_eq!(keeper.looks(&mut model), Some(News::Damaged));
    none_is(&model);
    model.image = good;
    model.begins_anew();
    assert!(matches!(keeper.looks(&mut model), Some(News::Said(_))));
    right(&model);
}

#[test]
fn a_whole_disk_is_said_and_not_read_after_that() {
    let mut image = Image::of(SECTORS);
    image.put(0, 0, &[&[0xeb, 0x76, 0x90][..], b"EXFAT   "].concat());
    image.put(0, 510, &[0x55, 0xaa]);
    let wants = [Want {
        place: 1,
        which: Which::Number(1),
        writable: true,
    }];
    let mut model = Model::of(image);
    let mut room = vec![(0, 0); MOST];
    let mut keeper = Keeper::new(&wants, Spans::over(&mut room));
    assert!(matches!(keeper.looks(&mut model), Some(News::Said(_))));
    assert_eq!(model.areas.at(1), Some(area(0, SECTORS - 1, true)));
    // The next one of this program can't read it, and leaves it as it is,
    // until the driver begins anew.
    let mut room = vec![(0, 0); MOST];
    let mut keeper = Keeper::new(&wants, Spans::over(&mut room));
    assert_eq!(keeper.looks(&mut model), None);
    assert_eq!(model.areas.at(1), Some(area(0, SECTORS - 1, true)));
    model.begins_anew();
    assert!(matches!(keeper.looks(&mut model), Some(News::Said(_))));
    assert_eq!(model.areas.at(1), Some(area(0, SECTORS - 1, true)));
}

/// Another program's tables, where it is installed: `sfdisk`, which makes
/// them and says what is in them.
#[test]
fn the_tables_of_another_program_are_read_alike() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let path = std::env::temp_dir().join(std::format!("columen-parts-{}", std::process::id()));
    let scripts = [
        "label: gpt\nfirst-lba: 34\nstart=40, size=100, type=U\nstart=140, size=1000, type=L\nstart=2000, size=2000, type=S\n",
        "label: gpt\ntable-length: 256\nstart=2048, size=1000, type=L\n",
        "label: dos\nstart=63, size=937, type=c, bootable\nstart=1000, size=3000, type=5\nstart=1010, size=500, type=83\nstart=1600, size=1, type=7\nstart=1700, size=2300, type=83\n",
        "label: dos\nstart=1, size=4095, type=83\n",
    ];
    for script in scripts {
        std::fs::write(&path, vec![0; SECTORS as usize * SECTOR]).unwrap();
        let run = |arguments: &[&str], input: &str| {
            let mut command = Command::new("sfdisk");
            let command = command.args(arguments).arg(&path);
            let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
            let mut child = command.stderr(Stdio::null()).spawn().ok()?;
            child.stdin.take()?.write_all(input.as_bytes()).ok()?;
            let output = child.wait_with_output().ok()?;
            assert!(output.status.success(), "{script}");
            Some(std::string::String::from_utf8(output.stdout).unwrap())
        };
        if run(&["--quiet", "--no-reread"], script).is_none() {
            std::fs::remove_file(&path).unwrap();
            std::println!("LEFT OUT: sfdisk is not installed");
            return;
        }
        let says = run(&["--dump"], "").unwrap();
        // One line each: "PATHn : start= N, size= N, type=...".
        let number = |line: &str, name: &str| {
            let rest = line.split_once(name)?.1.trim_start();
            rest.split(',').next()?.trim().parse::<u64>().ok()
        };
        let prefix = path.to_str().unwrap();
        let mut must = Vec::new();
        for line in says.lines().filter_map(|line| line.strip_prefix(prefix)) {
            let n: u32 = line.split(':').next().unwrap().trim().parse().unwrap();
            let (first, count) = (
                number(line, "start=").unwrap(),
                number(line, "size=").unwrap(),
            );
            if !line.contains("type=5") || script.contains("gpt") {
                must.push((n, area(first, first + count - 1, true)));
            }
        }
        assert!(!must.is_empty(), "{says}");
        let mut disk = Image::of(SECTORS);
        for (n, block) in (0..).zip(std::fs::read(&path).unwrap().as_chunks::<SECTOR>().0) {
            if block.iter().any(|byte| *byte != 0) {
                disk.put(n, 0, block);
            }
        }
        let (is, found) = all(&mut disk);
        assert_eq!((is.unwrap().odd, found), (Odd::Nothing, must), "{script}");
    }
    std::fs::remove_file(&path).unwrap();
}
