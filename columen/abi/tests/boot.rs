//! The boot information: what is written is what is read, and no
//! words make the reader look outside them.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions
)]

use columen_abi::boot::{
    Config, Contents, Device, Entry, Error, Firmware, Function, Group, Header, Identity, Info,
    Memory, Object, Processor, Table, Taken, What, Why, HEADER_WORDS, MAGIC, MOST_TABLES,
    MOST_WORDS, VERSION,
};

const HEADER: Header = Header {
    root_slot_bits: 7,
    boot_core: 2,
    free_first: 0x21,
    free_end: 0x7c,
    time_hz: 3_800_000_123,
    lost: 0x1234_5000,
};

const MEMORY: [Memory; 3] = [
    Memory {
        base: 0x1_0000_0000,
        bits: 32,
        slot: 2,
    },
    Memory {
        base: 0x4000_0000,
        bits: 30,
        slot: 3,
    },
    Memory {
        base: 0xffff_f000,
        bits: 12,
        slot: u32::MAX,
    },
];

const DEVICES: [Device; 2] = [
    Device {
        base: 0xfed0_0000,
        bits: 12,
        slot: 0x70,
        of: Identity::Platform,
    },
    Device {
        base: 0xe000_0000,
        bits: 24,
        slot: 0x71,
        of: Identity::Pci {
            segment: 0xfffe,
            bus: 0xfd,
            device: 31,
            function: 7,
            bar: 5,
        },
    },
];

const CONFIG: [Config; 1] = [Config {
    base: 0xb030_0000,
    bits: 20,
    slot: 0x72,
    segment: 0x8001,
    first: 0x0300,
}];

const FUNCTIONS: [Function; 2] = [
    Function {
        segment: 0x8001,
        number: 0x0310,
        group: Some(0x0102),
    },
    Function {
        segment: 0x8001,
        number: 0x0002,
        group: None,
    },
];

const GROUPS: [Group; 2] = [
    Group {
        number: 0x0102,
        entries: 16,
        lines: 3,
        first: 0x8001_0030,
        address: 0xfee0_0000_1234,
    },
    Group {
        number: 0xffff,
        entries: 0,
        lines: 32,
        first: 0,
        address: 0,
    },
];

const PROCESSORS: [Processor; 3] = [
    Processor {
        apic: 4,
        boot: false,
        left: 0,
    },
    Processor {
        apic: u32::MAX,
        boot: false,
        left: columen_abi::boot::left::NOT_GIVEN,
    },
    Processor {
        apic: 0,
        boot: true,
        left: 0,
    },
];

const TAKEN: [Taken; 2] = [
    Taken {
        base: 0x20_0000,
        bytes: 0x9000,
        why: 3,
    },
    Taken {
        base: 0x30_0000,
        bytes: u64::MAX,
        why: 0xffff_ffff,
    },
];

const OBJECTS: [Object; 2] = [
    Object {
        what: 1,
        slot: 1,
        value: 0,
    },
    Object {
        what: 0x8000_0001,
        slot: 0x7f,
        value: 0x7fff_ffff_f000 | 3,
    },
];

const FIRMWARE: [Firmware; 1] = [Firmware {
    base: 0x7ff0_0000,
    bytes: 0x10_0000,
    kind: 10,
}];

fn contents() -> Contents<'static> {
    Contents {
        header: HEADER,
        memory: &MEMORY,
        devices: &DEVICES,
        config: &CONFIG,
        processors: &PROCESSORS,
        taken: &TAKEN,
        objects: &OBJECTS,
        firmware: &FIRMWARE,
        functions: &FUNCTIONS,
        groups: &GROUPS,
    }
}

/// The words of `c`, with every place written once and in order.
fn written(c: &Contents) -> Vec<u64> {
    let mut words = Vec::new();
    let n = c
        .write(|at, word| {
            assert_eq!(at, words.len() as u64, "places rise by one");
            words.push(word);
            Some(())
        })
        .unwrap();
    assert_eq!(n, words.len() as u64);
    assert_eq!(Some(n), c.words());
    words
}

fn all<E: Entry>(info: &Info) -> Vec<E> {
    info.entries::<E>().collect()
}

#[test]
fn what_is_written_is_what_is_read() {
    let words = written(&contents());
    // 16 of header, 18 of directory, then 3*2 + 2*3 + 1*3 + 3*1 + 2*3
    // + 2*2 + 1*3 + 2*1 + 2*2 words of entries.
    assert_eq!(words.len(), 16 + 18 + 6 + 6 + 3 + 3 + 6 + 4 + 3 + 2 + 4);
    assert_eq!(words[0].to_le_bytes(), *b"COLUMEN\0");
    assert_eq!(words[0], MAGIC);
    // The words of the header nothing uses yet are zero.
    assert_eq!(words[7..16], [0; 9]);
    // Read with the rest of a frame behind it.
    let mut frame = words.clone();
    frame.resize(512, 0xdead_beef);
    for words in [&words, &frame] {
        let info = Info::read(words).unwrap();
        assert_eq!(info.words(), 71);
        assert_eq!(info.header(), HEADER);
        assert_eq!(all::<Memory>(&info), MEMORY);
        assert_eq!(all::<Device>(&info), DEVICES);
        assert_eq!(all::<Config>(&info), CONFIG);
        assert_eq!(all::<Processor>(&info), PROCESSORS);
        assert_eq!(all::<Taken>(&info), TAKEN);
        assert_eq!(all::<Object>(&info), OBJECTS);
        assert_eq!(all::<Firmware>(&info), FIRMWARE);
        assert_eq!(all::<Function>(&info), FUNCTIONS);
        assert_eq!(all::<Group>(&info), GROUPS);
        assert_eq!(info.count::<Memory>(), 3);
        assert_eq!(info.count::<Processor>(), 3);
    }
    // What a program asks first, with only the header mapped for
    // sure: how many words there are.
    assert_eq!(Info::length(&words[..16]), Some(71));
    assert_eq!(Info::length(&frame), Some(71));
    assert_eq!(Info::length(&words[..15]), None);
    let mut other = words.clone();
    other[0] ^= 1;
    assert_eq!(Info::length(&other), None);
    let mut long = words.clone();
    long[2] = (1 << 18) + 1;
    assert_eq!(Info::length(&long), None);
    long[2] = 15;
    assert_eq!(Info::length(&long), None);
    let info = Info::read(&words).unwrap();
    let taken = all::<Taken>(&info);
    assert_eq!(taken[0].why(), Some(Why::Stacks));
    assert_eq!(taken[1].why(), None);
    let objects = all::<Object>(&info);
    assert_eq!(objects[0].what(), Some(What::Root));
    assert_eq!(objects[1].what(), None);
}

/// Every field of the header and of every entry has words of its
/// own: changing one field changes the words, and nothing else reads
/// differently.
#[test]
fn every_field_is_carried_apart_from_the_others() {
    let base = written(&contents());
    let mut seen = vec![base.clone()];
    let mut check = |c: Contents, what: &str| {
        let words = written(&c);
        assert!(!seen.contains(&words), "{what} changed no word");
        let info = Info::read(&words).unwrap();
        assert_eq!(info.header(), c.header, "{what}");
        assert_eq!(all::<Memory>(&info), c.memory, "{what}");
        assert_eq!(all::<Device>(&info), c.devices, "{what}");
        assert_eq!(all::<Config>(&info), c.config, "{what}");
        assert_eq!(all::<Processor>(&info), c.processors, "{what}");
        assert_eq!(all::<Taken>(&info), c.taken, "{what}");
        assert_eq!(all::<Object>(&info), c.objects, "{what}");
        assert_eq!(all::<Firmware>(&info), c.firmware, "{what}");
        assert_eq!(all::<Function>(&info), c.functions, "{what}");
        assert_eq!(all::<Group>(&info), c.groups, "{what}");
        seen.push(words);
    };
    macro_rules! header {
        ($($field:ident = $value:expr),+) => {$(
            let mut c = contents();
            c.header.$field = $value;
            check(c, stringify!($field));
        )+};
    }
    header!(
        root_slot_bits = 14,
        boot_core = 0,
        free_first = 0x22,
        free_end = 0x7d,
        time_hz = 0,
        lost = 0
    );
    macro_rules! entry {
        ($list:ident, $table:ident, $($field:ident = $value:expr),+) => {$(
            let mut list = $table;
            list[0].$field = $value;
            let mut c = contents();
            c.$list = &list;
            check(c, concat!(stringify!($list), ".", stringify!($field)));
        )+};
    }
    entry!(memory, MEMORY, base = 0x2_0000_0000, bits = 33, slot = 9);
    entry!(
        devices,
        DEVICES,
        base = 0xfed1_0000,
        bits = 13,
        slot = 0x6f,
        of = Identity::Pci {
            segment: 0,
            bus: 0,
            device: 0,
            function: 0,
            bar: 0
        }
    );
    for (n, pci) in [
        (0xfffe, 0xfd, 31, 7, 4),
        (0xfffe, 0xfd, 31, 6, 5),
        (0xfffe, 0xfd, 30, 7, 5),
        (0xfffe, 0xfc, 31, 7, 5),
        (0xffff, 0xfd, 31, 7, 5),
    ]
    .into_iter()
    .enumerate()
    {
        let mut list = DEVICES;
        list[1].of = Identity::Pci {
            segment: pci.0,
            bus: pci.1,
            device: pci.2,
            function: pci.3,
            bar: pci.4,
        };
        let mut c = contents();
        c.devices = &list;
        check(c, &format!("pci {n}"));
    }
    entry!(
        config,
        CONFIG,
        base = 0xc000_0000,
        bits = 12,
        slot = 0x73,
        segment = 0x8000,
        first = 0x0301
    );
    entry!(processors, PROCESSORS, apic = 5, boot = true);
    entry!(taken, TAKEN, base = 0x21_0000, bytes = 0x8000, why = 4);
    entry!(objects, OBJECTS, what = 2, slot = 2, value = 1);
    entry!(firmware, FIRMWARE, base = 0x7fe0_0000, bytes = 1, kind = 9);
    entry!(
        functions,
        FUNCTIONS,
        segment = 0x8000,
        number = 0x0311,
        group = Some(0x0103)
    );
    entry!(
        groups,
        GROUPS,
        number = 0x0103,
        entries = 8,
        lines = 4,
        first = 0x8001_0040,
        address = 0xfee0_0000_1235
    );
    let mut list = FUNCTIONS;
    list[0].group = None;
    let mut c = contents();
    c.functions = &list;
    check(c, "a function with no group");
}

#[test]
fn nothing_at_all_is_a_header_and_a_directory() {
    let c = Contents {
        header: HEADER,
        memory: &[],
        devices: &[],
        config: &[],
        processors: &[],
        taken: &[],
        objects: &[],
        firmware: &[],
        functions: &[],
        groups: &[],
    };
    let words = written(&c);
    assert_eq!(words.len(), 34);
    let info = Info::read(&words).unwrap();
    assert_eq!(info.header(), HEADER);
    assert_eq!(info.entries::<Memory>().count(), 0);
    assert_eq!(info.count::<Firmware>(), 0);
}

#[test]
fn a_writer_that_is_refused_stops_there() {
    let c = contents();
    for refuse in 0..60u64 {
        let mut most = 0;
        assert_eq!(
            c.write(|at, _| {
                most = most.max(at);
                (at != refuse).then_some(())
            }),
            None
        );
        assert_eq!(most, refuse, "nothing is written after a refusal");
    }
}

#[test]
fn too_much_is_not_written() {
    // One table as long as everything may be.
    let many = vec![PROCESSORS[0]; MOST_WORDS as usize];
    let mut c = contents();
    c.processors = &many;
    assert_eq!(c.words(), None);
    let mut calls = 0;
    assert_eq!(
        c.write(|_, _| {
            calls += 1;
            Some(())
        }),
        None
    );
    assert_eq!(calls, 0);
    // The most that fits.
    let room = (MOST_WORDS as usize) - (71 - 3);
    c.processors = &many[..room];
    assert_eq!(c.words(), Some(MOST_WORDS));
    let words = written(&c);
    assert_eq!(Info::read(&words).unwrap().count::<Processor>(), room);
}

#[test]
fn words_that_are_no_boot_information_are_refused() {
    let good = written(&contents());
    assert_eq!(Info::read(&[]).unwrap_err(), Error::Short);
    assert_eq!(Info::read(&good[..15]).unwrap_err(), Error::Short);
    // Fewer words than the header counts.
    assert_eq!(Info::read(&good[..70]).unwrap_err(), Error::Short);
    let with = |at: usize, word: u64| {
        let mut w = good.clone();
        w[at] = word;
        Info::read(&w).map(|_| ()).unwrap_err()
    };
    assert_eq!(with(0, MAGIC ^ 1), Error::Magic);
    assert_eq!(with(0, 0), Error::Magic);
    let version = good[1];
    assert_eq!(version, u64::from(VERSION) | 16 << 32 | 9 << 48);
    assert_eq!(with(1, version + 1), Error::Version(VERSION + 1));
    assert_eq!(with(1, version - 1), Error::Version(0));
    // A header shorter than this crate's.
    assert_eq!(with(1, version - (1 << 32)), Error::Header);
    // More tables than a reader looks through, and more than fit.
    assert_eq!(
        with(
            1,
            u64::from(VERSION) | 16 << 32 | (u64::from(MOST_TABLES) + 1) << 48
        ),
        Error::Header
    );
    assert_eq!(
        with(1, u64::from(VERSION) | 16 << 32 | 28 << 48),
        Error::Header
    );
    assert_eq!(
        with(1, u64::from(VERSION) | 70 << 32 | 1 << 48),
        Error::Header
    );
    // One table more than a reader looks through, in words that
    // have room for its directory.
    for (tables, expected) in [
        (MOST_TABLES, None),
        (MOST_TABLES + 1, Some(Error::Header)),
        (u16::MAX, Some(Error::Header)),
    ] {
        let mut w = vec![0u64; 1 << 18];
        w[..16].copy_from_slice(&good[..16]);
        w[1] = u64::from(VERSION) | 16 << 32 | u64::from(tables) << 48;
        w[2] = 1 << 18;
        for line in 0..usize::from(tables) {
            w[17 + 2 * line] = 16 + 2 * u64::from(tables);
        }
        assert_eq!(Info::read(&w).err(), expected, "{tables}");
    }
    // More words than there may be, and more than there are.
    assert_eq!(with(2, MOST_WORDS + 1), Error::Header);
    assert_eq!(with(2, u64::MAX), Error::Header);
    assert_eq!(with(2, 72), Error::Short);
    // Fewer words than the header and directory take.
    assert_eq!(with(2, 33), Error::Header);
}

/// The directory: a table that lies anywhere but inside the words
/// after the directory is refused, whatever table it says it is.
#[test]
fn a_table_outside_the_words_is_refused() {
    let good = written(&contents());
    let with = |line: usize, word: u64, at: u64| {
        let mut w = good.clone();
        w[16 + 2 * line] = word;
        w[17 + 2 * line] = at;
        Info::read(&w).map(|_| ())
    };
    let line = |table: u64, each: u64, count: u64| table | each << 16 | count << 32;
    for table in [1, 4, 7, 0, 99, 0xffff] {
        for l in 0..9 {
            // Inside: fine, also when it is a table nobody knows.
            assert_eq!(with(l, line(table, 2, 3), 34), Ok(()));
            assert_eq!(with(l, line(table, 37, 1), 34), Ok(()));
            assert_eq!(with(l, line(table, 1, 0), 71), Ok(()));
            // An empty table may say its entries have no words.
            assert_eq!(with(l, line(table, 0, 0), 34), Ok(()));
            let bad = Err(Error::Table(l as u16));
            assert_eq!(with(l, line(table, 38, 1), 34), bad, "past the end");
            assert_eq!(with(l, line(table, 1, 1), 71), bad);
            assert_eq!(with(l, line(table, 1, 0), 72), bad);
            assert_eq!(with(l, line(table, 2, 3), 33), bad, "over the directory");
            assert_eq!(with(l, line(table, 2, 3), 0), bad, "over the header");
            assert_eq!(with(l, line(table, 0, 5), 34), bad, "entries of no words");
            assert_eq!(with(l, line(table, 0xffff, 0xffff_ffff), 34), bad);
            assert_eq!(with(l, line(table, 1, 1), u64::MAX), bad);
            assert_eq!(with(l, line(table, 2, 3), u64::MAX - 5), bad);
        }
    }
}

/// A newer kernel: a table this reader does not know before the
/// others, entries with a word more at their end, a header with a
/// word more. What this reader knows reads the same.
#[test]
fn what_a_newer_kernel_adds_is_skipped() {
    let old = written(&contents());
    let mut new = Vec::new();
    // Header of 17 words, 8 tables.
    new.extend_from_slice(&old[..16]);
    new.push(0x0add_ed00);
    new[1] = u64::from(VERSION) | 17 << 32 | 8 << 48;
    let dir = new.len();
    new.resize(dir + 16, 0);
    let put = |new: &mut Vec<u64>, n: usize, table: u64, each: u64, entries: &[Vec<u64>]| {
        new[dir + 2 * n] = table | each << 16 | (entries.len() as u64) << 32;
        new[dir + 2 * n + 1] = new.len() as u64;
        for e in entries {
            assert_eq!(e.len() as u64, each);
            new.extend_from_slice(e);
        }
    };
    // A table of a known kind with entries shorter than this reader
    // knows them is not read as that table (there are words after
    // it that a reader could take for the missing one).
    put(&mut new, 3, 5, 2, &[vec![1, 2]]);
    put(&mut new, 0, 99, 5, &[vec![7; 5], vec![8; 5]]);
    // Memory with a third word, processors with a second.
    let memory: Vec<Vec<u64>> = MEMORY
        .iter()
        .map(|m| {
            let w = m.put();
            vec![w[0], w[1], 0xaaaa]
        })
        .collect();
    put(&mut new, 1, 1, 3, &memory);
    let processors: Vec<Vec<u64>> = PROCESSORS
        .iter()
        .map(|p| vec![p.put()[0], 0xbbbb])
        .collect();
    put(&mut new, 2, 4, 2, &processors);
    for n in 4..8 {
        put(&mut new, n, 100 + n as u64, 1, &[]);
    }
    new[2] = new.len() as u64;
    let info = Info::read(&new).unwrap();
    assert_eq!(info.header(), HEADER);
    assert_eq!(all::<Memory>(&info), MEMORY);
    assert_eq!(all::<Processor>(&info), PROCESSORS);
    assert_eq!(all::<Taken>(&info), []);
    assert_eq!(info.count::<Taken>(), 0);
    assert_eq!(all::<Device>(&info), []);
}

/// Entries whose words are none of their kind are left out and the
/// rest are read.
#[test]
fn an_entry_that_cannot_be_is_left_out() {
    let good = written(&contents());
    let info = Info::read(&good).unwrap();
    assert_eq!(info.count::<Device>(), 2);
    // The devices begin after 6 words of memory; the identity is the
    // third word of each.
    let pci = 34 + 6 + 3 + 2;
    assert_eq!(good[pci], DEVICES[1].put()[2]);
    for bad in [
        1,                      // neither platform nor PCI
        good[pci] & !(1 << 63), // the same without the mark
        good[pci] | 1 << 62,    // a bit nobody defined
        good[pci] | 1 << 48,
        (good[pci] & !0xff) | 6,        // a seventh base register
        (good[pci] & !0xff00) | 8 << 8, // a ninth function
        (good[pci] & !0xff_0000) | 32 << 16,
    ] {
        let mut w = good.clone();
        w[pci] = bad;
        let info = Info::read(&w).unwrap();
        assert_eq!(all::<Device>(&info), [DEVICES[0]], "{bad:#x}");
        assert_eq!(info.count::<Device>(), 2);
    }
    // A piece of configuration space smaller than a page, one that
    // does not begin at a multiple of its size, and one that runs
    // past the segment's last function.
    let config = 34 + 6 + 6;
    assert_eq!(good[config + 1], CONFIG[0].put()[1]);
    for (at, bad) in [
        (config + 1, (good[config + 1] & !0xff) | 11),
        (config + 1, (good[config + 1] & !0xff) | 21),
        (config + 2, good[config + 2] | 0xff80 << 16),
        (config + 2, good[config + 2] | 1 << 32),
    ] {
        let mut w = good.clone();
        w[at] = bad;
        assert_eq!(all::<Config>(&Info::read(&w).unwrap()), [], "{bad:#x}");
    }
    // A function with a group and no mark of one, and a bit nobody
    // defined.
    let function = good.len() - 6;
    assert_eq!(good[function], FUNCTIONS[0].put()[0]);
    for bad in [good[function] & !(1 << 48), good[function] | 1 << 49] {
        let mut w = good.clone();
        w[function] = bad;
        let info = Info::read(&w).unwrap();
        assert_eq!(all::<Function>(&info), [FUNCTIONS[1]], "{bad:#x}");
    }
    // A group with a count that is no power of two or too large, a
    // number that is no multiple of it, too many lines, and an address
    // with no entries.
    let group = good.len() - 4;
    assert_eq!(good[group], GROUPS[0].put()[0]);
    let with =
        |entries: u64, lines: u64, first: u64| 0x0102 | entries << 16 | lines << 24 | first << 32;
    assert_eq!(good[group], with(16, 3, 0x8001_0030));
    for bad in [
        with(15, 3, 0),
        with(128, 3, 0x8001_0080),
        with(16, 3, 0x8001_0038),
        with(16, 33, 0x8001_0030),
        with(0, 3, 0),
        with(0, 3, 0x30),
    ] {
        let mut w = good.clone();
        w[group] = bad;
        let info = Info::read(&w).unwrap();
        assert_eq!(all::<Group>(&info), [GROUPS[1]], "{bad:#x}");
    }
}

#[test]
fn every_table_and_reason_has_its_number() {
    assert_eq!(
        Table::ALL.iter().map(|t| t.raw()).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7, 8, 9]
    );
    assert_eq!(
        Why::ALL.iter().map(|t| t.raw()).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7, 8]
    );
    assert_eq!(
        What::ALL.iter().map(|t| t.raw()).collect::<Vec<_>>(),
        (1..=17).collect::<Vec<u32>>()
    );
    assert_eq!(HEADER_WORDS, 16);
    assert_eq!(Memory::TABLE, Table::Memory);
    assert_eq!(
        [
            Memory::WORDS,
            Device::WORDS,
            Config::WORDS,
            Processor::WORDS,
            Taken::WORDS,
            Object::WORDS,
            Firmware::WORDS,
            Function::WORDS,
            Group::WORDS
        ],
        [2, 3, 3, 1, 3, 2, 3, 1, 2]
    );
}
