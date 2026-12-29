//! A start record is read as it was written, and nothing else is one.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use columen_abi::SlotAddr;
use columen_rt::memory::Untypeds;
use columen_rt::record::{write, Given, Places, Record, MOST_GIVEN, MOST_WORDS};
use columen_rt::slots::Slots;

const PLACES: Places = Places {
    trap_page: 0x4000,
    buffer: 0x6000,
    stack: 0x8000,
    stack_end: 0xc000,
};

fn words(bytes: &[u8]) -> Vec<u64> {
    let words = bytes.chunks(8);
    words
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

#[test]
fn a_record_is_read_as_it_was_written() {
    let page = words(&write(&PLACES, &[(Given::Parent, 9, 77)]).unwrap());
    assert_eq!(page.len(), MOST_WORDS);
    let record = Record::read(&page).unwrap();
    assert_eq!((record.trap_page(), record.buffer()), (0x4000, 0x6000));
    assert_eq!(record.stack(), (0x8000, 0xc000));
    assert_eq!(record.given(Given::Parent), Some((SlotAddr::root(9), 77)));

    // Nothing given, and as much as there can be: the first counts.
    let page = words(&write(&PLACES, &[]).unwrap());
    assert_eq!(Record::read(&page).unwrap().given(Given::Parent), None);
    let most: Vec<_> = (1..=MOST_GIVEN)
        .map(|n| (Given::Parent, u32::try_from(n).unwrap(), 5))
        .collect();
    let page = words(&write(&PLACES, &most).unwrap());
    let record = Record::read(&page).unwrap();
    assert_eq!(record.given(Given::Parent), Some((SlotAddr::root(1), 5)));
}

#[test]
fn everything_of_a_kind_is_found() {
    let given = [
        (Given::Block, 9, 24),
        (Given::Parent, 1, 7),
        (Given::Block, 5, 21),
        (Given::Free, 30, 64),
    ];
    let page = words(&write(&PLACES, &given).unwrap());
    let record = Record::read(&page).unwrap();
    let blocks: Vec<_> = record.all(Given::Block).collect();
    assert_eq!(blocks, [(SlotAddr::root(9), 24), (SlotAddr::root(5), 21)]);
    assert_eq!(record.all(Given::Account).count(), 0);

    // Smallest first, whatever the record's order; none is nothing.
    let sorted: Untypeds<2> = Untypeds::of_record(&record, Given::Block).unwrap();
    let sorted: Vec<_> = sorted
        .blocks()
        .map(|(c, b)| (c.slot().index(), b))
        .collect();
    assert_eq!(sorted, [(5, 21), (9, 24)]);
    assert!(Untypeds::<1>::of_record(&record, Given::Block).is_none());
    assert!(Untypeds::<1>::of_record(&record, Given::Memory).is_none());

    let mut slots: Slots = Slots::of_record(&record).unwrap();
    let mut all = Vec::new();
    while let Some((slot, _)) = slots.take() {
        all.push(slot);
    }
    assert_eq!(all, (30..64).collect::<Vec<u32>>());
}

#[test]
fn what_is_no_record_is_not_written_and_not_read() {
    let parent = (Given::Parent, 1, 0);
    assert!(write(&PLACES, &[parent; MOST_GIVEN + 1]).is_none());
    assert!(write(&PLACES, &[(Given::Parent, 0, 0)]).is_none());
    for wrong in [
        Places {
            trap_page: 0,
            ..PLACES
        },
        Places {
            buffer: 0x6008,
            ..PLACES
        },
        Places {
            stack: 0x8010,
            ..PLACES
        },
        Places {
            stack: 0xc000,
            ..PLACES
        },
        Places {
            stack_end: 0xbff0,
            ..PLACES
        },
    ] {
        assert!(write(&wrong, &[]).is_none(), "{wrong:?}");
    }

    // Each word of the head as it is, and then changed.
    let page = words(&write(&PLACES, &[parent]).unwrap());
    assert!(Record::read(&page).is_some());
    for (n, value) in [
        (0, 0),
        (1, 2),
        (2, 0),
        (3, 1),
        (4, 0xd000),
        (6, u64::try_from(MOST_GIVEN).unwrap() + 1),
        (6, u64::MAX),
        (7, 1),
    ] {
        let mut page = page.clone();
        page[n] = value;
        assert!(Record::read(&page).is_none(), "word {n}");
    }
    // Cut short: a head alone, and entries beyond the end.
    assert!(Record::read(&page[..7]).is_none());
    assert!(Record::read(&page[..9]).is_none());
    assert!(Record::read(&[]).is_none());
}

/// What the supervisor says of a server and of its clients
/// (docs/spec/columen-supervisor.md §3) is what they go by.
#[test]
fn a_server_takes_what_it_was_told_to() {
    use columen_abi::{buffer as at, ObjectType, Taking};
    use columen_rt::buffer::{Buffer, WORDS};
    use columen_rt::cap::Cap;
    use columen_rt::start::Serving;
    use core::sync::atomic::{AtomicU64, Ordering};

    let of = |slots: u8, free: u32| {
        let taking = Taking::new(slots, false, false, 1 << ObjectType::Frame.raw()).unwrap();
        let given = [
            (Given::Serves, 9, taking.raw()),
            (Given::Free, 12, 12 + u64::from(free)),
        ];
        (taking, words(&write(&PLACES, &given).unwrap()))
    };
    for (count, free, is) in [(0, 0, true), (2, 2, true), (2, 1, false), (3, 4, true)] {
        let (taking, page) = of(count, free.max(1));
        let record = Record::read(&page).unwrap();
        let mut slots: Slots<1> = Slots::of_record(&record).unwrap();
        let serving = Serving::of_record(&record, &mut slots);
        assert_eq!(serving.is_some(), is, "{count} of {free}");
        let Some(serving) = serving else { continue };
        assert_eq!(serving.endpoint, Cap::at(SlotAddr::root(9)));
        let buffer = [const { AtomicU64::new(7) }; WORDS];
        serving.say(Buffer::over(&buffer)).unwrap();
        let word = |n: usize| buffer[n].load(Ordering::Relaxed);
        assert_eq!(word(usize::from(at::TAKING)), taking.raw());
        for n in 0..3 {
            let slot = u32::try_from(n).unwrap() + 12;
            let there = n < usize::from(count);
            let landing = there.then(|| SlotAddr::root(slot));
            assert_eq!(serving.landing(n), landing);
            let said = landing.map_or(7, SlotAddr::raw);
            assert_eq!(word(usize::from(at::TAKEN) + n), said);
        }
    }
    // No server, and a word that is no filter.
    for given in [(Given::Parent, 9, 0), (Given::Serves, 9, 0x10)] {
        let page = words(&write(&PLACES, &[given, (Given::Free, 12, 20)]).unwrap());
        let record = Record::read(&page).unwrap();
        let mut slots: Slots<1> = Slots::of_record(&record).unwrap();
        assert_eq!(Serving::of_record(&record, &mut slots), None);
    }
}

#[test]
fn a_service_is_waited_for_as_long_as_it_says() {
    use columen_rt::cap::Cap;
    use columen_rt::start::{service_number, Service};
    for (patience, at_least) in [
        (0, 0),
        (1, 1 << 16),
        (1 << 16, 1 << 16),
        (12_000_000_001, 12_000_034_816),
        (u64::MAX, 0xffff_ffff << 16),
    ] {
        let given = [
            (Given::Service, 5, service_number(7, 99)),
            (Given::Service, 6, service_number(u32::MAX, patience)),
        ];
        let page = words(&write(&PLACES, &given).unwrap());
        let record = Record::read(&page).unwrap();
        let service = Service::of_record(&record, u32::MAX).unwrap();
        assert_eq!(service.way, Cap::at(SlotAddr::root(6)));
        assert_eq!(service.patience, at_least);
        assert_eq!(Service::of_record(&record, 8), None);
        // The whole number counts.
        assert_eq!(Service::of_record(&record, 0xff), None);
        assert_eq!(Service::of_record(&record, 0x107), None);
    }
}
