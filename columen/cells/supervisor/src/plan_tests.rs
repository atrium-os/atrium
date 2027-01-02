//! The plan's check against plans with one thing wrong each.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
extern crate std;

use crate::devices::Description;
use crate::plan::*;
use columen_abi::{ObjectType, Taking};
use columen_loader::client::Named;
use columen_rt::badge::ALL_RIGHTS;
use columen_scheduler::{words, Bounds, Class, Manifest};
use std::boxed::Box;
use std::vec::Vec;
use std::{assert, assert_eq, vec};

const TAKES: Taking = match Taking::new(1, false, false, 1 << ObjectType::Frame.raw()) {
    Some(taking) => taking,
    None => panic!(),
};
const MACHINE: Machine = Machine { spoken: &[13, 7] };

const fn serves(name: &'static str) -> Option<Serves> {
    Some(Serves {
        name,
        takes: TAKES,
        patience: 500,
        most: EVERYBODY,
    })
}

const FILE: Program = Program {
    named: Named {
        length: 6,
        hash: [7; 32],
    },
    bytes: Some(b"a file"),
};

const SERVER: Entry = Entry {
    name: "files",
    file: FILE,
    limit: 4,
    slot_bits: 5,
    stack_bits: 14,
    account: true,
    memory: true,
    time: Time {
        class: Class::Reserve,
        budget: 1_000,
        period: 10_000,
    },
    asks: Manifest {
        window: false,
        deadlines: 0,
        most: 0,
    },
    serves: serves("files"),
    uses: &[],
    again: Again::Mostly,
    fetches: false,
    devices: Devices::None,
    stops: false,
    interrupts: 0,
    transfers: false,
    listens: None,
    secret: false,
};
const APP: Entry = Entry {
    name: "app",
    time: Time {
        class: Class::Shared,
        budget: 4_000,
        period: 4_000,
    },
    asks: Manifest {
        window: true,
        deadlines: 0,
        most: 4,
    },
    serves: None,
    uses: &[Uses {
        name: "files",
        number: 1,
        rights: 0,
        shares: 0,
    }],
    ..SERVER
};
/// In front of the files: the same through another.
const NAMES: Entry = Entry {
    name: "names",
    serves: serves("names"),
    uses: APP.uses,
    ..SERVER
};
/// A good one is a program.
const GOOD: Plan = match Plan::new(&[APP, NAMES, SERVER], &MACHINE) {
    Ok(plan) => plan,
    Err(_) => panic!(),
};

fn wrong(entries: Vec<Entry>) -> Option<Wrong> {
    Plan::new(Box::leak(entries.into_boxed_slice()), &MACHINE).err()
}

#[test]
fn a_plan_says_who_is_reached() {
    assert_eq!(GOOD.server(0, 0), Some(2));
    assert_eq!((GOOD.server(0, 1), GOOD.server(2, 0)), (None, None));
    let uses: &[Uses] = &[
        Uses {
            name: "files",
            number: 7,
            rights: 0,
            shares: 0,
        },
        Uses {
            name: "names",
            number: 8,
            rights: 0,
            shares: 0,
        },
    ];
    let both = Entry { uses, ..APP };
    let one = Entry {
        uses: &uses[1..],
        ..APP
    };
    let plan = Plan::new(
        Box::leak(Box::new([both, one, NAMES, SERVER, APP])),
        &MACHINE,
    );
    let plan = plan.unwrap();
    // Itself, or through the names: both ways lead to the files.
    let ways: Vec<u32> = (0..5).map(|n| plan.ways(n, 3)).collect();
    assert_eq!(ways, [0b11, 1, 1, 0, 1]);
    let ways: Vec<u32> = (0..5).map(|n| plan.ways(n, 2)).collect();
    assert_eq!(ways, [0b10, 1, 0, 0, 0]);
    assert!(plan.leads(1, 3) && !plan.leads(3, 1) && !plan.leads(4, 2));
    assert_eq!((plan.harm(3), plan.harm(2), plan.harm(0)), (12, 6, 0));
    assert_eq!((plan.ways(9, 3), plan.ways(40, 40)), (0, 0));
}

#[test]
fn a_plan_with_a_fault_is_none() {
    assert_eq!(wrong(vec![SERVER, NAMES, APP]), None);
    assert_eq!(wrong(vec![]), None);
    let alone = Entry { uses: &[], ..APP };
    assert_eq!(wrong(vec![alone; 32]), None);
    assert_eq!(wrong(vec![alone; 33]), Some(Wrong::Entries));
    assert_eq!(wrong(vec![SERVER, SERVER]), Some(Wrong::Twice(1)));
    assert_eq!(wrong(vec![NAMES, APP]), Some(Wrong::Nobody(0)));
    for uses in [
        &[Uses {
            name: "names",
            number: 1,
            rights: 0,
            shares: 0,
        }][..],
        &[Uses {
            name: "filed",
            number: 1,
            rights: 0,
            shares: 0,
        }],
        &[Uses {
            name: "file",
            number: 1,
            rights: 0,
            shares: 0,
        }],
        &[Uses {
            name: "",
            number: 1,
            rights: 0,
            shares: 0,
        }],
    ] {
        let app = Entry { uses, ..APP };
        assert_eq!(wrong(vec![SERVER, app]), Some(Wrong::Nobody(1)));
    }
    let twice = |a, b| -> &'static [Uses] {
        let uses = |number| Uses {
            name: "files",
            number,
            rights: 0,
            shares: 0,
        };
        Box::leak(Box::new([uses(a), uses(b)]))
    };
    for (uses, is) in [
        (twice(1, 2), None),
        (twice(3, 3), Some(Wrong::Number(1))),
        (twice(1, TO_SCHEDULER), Some(Wrong::Number(1))),
    ] {
        assert_eq!(wrong(vec![SERVER, Entry { uses, ..APP }]), is);
    }
    for (rights, is) in [
        (ALL_RIGHTS, None),
        (ALL_RIGHTS + 1, Some(Wrong::Rights(1))),
        (u32::MAX, Some(Wrong::Rights(1))),
    ] {
        let uses = Uses {
            rights,
            ..APP.uses[0]
        };
        let uses = Box::leak(Box::new([uses]));
        assert_eq!(wrong(vec![SERVER, Entry { uses, ..APP }]), is);
    }
    let silent = Entry {
        serves: SERVER.serves.map(|s| Serves { patience: 0, ..s }),
        ..SERVER
    };
    assert_eq!(wrong(vec![silent]), Some(Wrong::Patience(0)));
}

#[test]
fn who_serves_so_many_has_no_more_clients() {
    let most = |most| Entry {
        serves: SERVER.serves.map(|s| Serves { most, ..s }),
        ..SERVER
    };
    // By two names of one entry it is still one.
    let first = APP.uses[0];
    let twice = Uses {
        number: 77,
        ..first
    };
    let uses = Box::leak(Box::new([first, twice]));
    let app = Entry { uses, ..APP };
    assert_eq!(wrong(vec![most(1), app]), None);
    assert_eq!(wrong(vec![app, most(1)]), None);
    assert_eq!(wrong(vec![most(0), app]), Some(Wrong::Most(1)));
    let other = Entry {
        name: "other",
        ..APP
    };
    let third = Entry {
        name: "third",
        ..APP
    };
    assert_eq!(wrong(vec![most(EVERYBODY), app, other, third]), None);
    assert_eq!(wrong(vec![most(1), app, other]), Some(Wrong::Most(2)));
    assert_eq!(wrong(vec![other, app, most(1)]), Some(Wrong::Most(1)));
    assert_eq!(wrong(vec![most(2), app, other]), None);
    assert_eq!(wrong(vec![other, most(3), app, third]), None);
    let is = Some(Wrong::Most(3));
    assert_eq!(wrong(vec![most(2), app, other, third]), is);
}

#[test]
fn nobody_waits_for_itself() {
    let name = |uses: &'static [Uses], name| Entry {
        serves: serves(name),
        uses,
        ..SERVER
    };
    let to = |name| -> &'static [Uses] {
        Box::leak(Box::new([Uses {
            name,
            number: 1,
            rights: 0,
            shares: 0,
        }]))
    };
    let circle = |last| vec![name(to("b"), "a"), name(to("c"), "b"), name(to(last), "c")];
    assert_eq!(wrong(circle("a")), Some(Wrong::Circle(0)));
    // Who only leads to one is in none.
    assert_eq!(wrong(circle("b")), Some(Wrong::Circle(1)));
    assert_eq!(wrong(circle("c")), Some(Wrong::Circle(2)));
    let mut open = circle("d");
    open.push(name(&[], "d"));
    assert_eq!(wrong(open.clone()), None);
    // In any order.
    open.reverse();
    assert_eq!(wrong(open.clone()), None);
    open[0].uses = to("a");
    assert_eq!(wrong(open), Some(Wrong::Circle(0)));
}

#[test]
fn what_is_given_fits() {
    let sized = |change: fn(&mut Entry)| {
        let mut entry = SERVER;
        change(&mut entry);
        wrong(vec![entry])
    };
    let faults: [fn(&mut Entry); 7] = [
        |e| e.slot_bits = 3,
        |e| e.slot_bits = 14,
        |e| e.stack_bits = 11,
        |e| e.stack_bits = 17,
        |e| e.limit = 0,
        |e| e.file.named.length = 0,
        |e| e.file.named.length = 5,
    ];
    for fault in faults {
        assert_eq!(sized(fault), Some(Wrong::Size(0)));
    }
    let many: Vec<Uses> = (1..=9)
        .map(|number| Uses {
            name: "files",
            number,
            rights: 0,
            shares: 0,
        })
        .collect();
    let many: &'static [Uses] = many.leak();
    let with = |count: usize| Entry {
        uses: &many[..count],
        slot_bits: 4,
        ..APP
    };
    // Eight names, the scheduler, memory, the account: eleven of
    // fourteen.
    assert_eq!(wrong(vec![SERVER, with(8)]), None);
    assert_eq!(wrong(vec![SERVER, with(9)]), Some(Wrong::TooMuch(1)));
}

#[test]
fn who_receives_has_memory() {
    let without = Entry {
        memory: false,
        ..SERVER
    };
    assert_eq!(wrong(vec![APP, SERVER]), None);
    assert_eq!(wrong(vec![APP, without]), Some(Wrong::Memory(1)));
    let app = Entry {
        memory: false,
        ..APP
    };
    assert_eq!(wrong(vec![app, SERVER]), None);
}

/// The scheduler's own rule for the words, and the plan's: whoever takes
/// one of them that the other refuses is found here.
#[test]
fn a_time_is_one_the_scheduler_gives() {
    let bounds = Bounds::of(1_000_000);
    let mut given = 0;
    for class in Class::ALL.into_iter().chain([Class::Reserve]) {
        for budget in [0, 1, 379, 380, 381, 2_000, 2_001, 4_000, 4_001, 20_000] {
            for period in [
                0, 379, 380, 570, 2_000, 2_001, 4_000, 4_001, 20_000, 100_000, 100_001,
            ] {
                let entry = Entry {
                    time: Time {
                        class,
                        budget,
                        period,
                    },
                    asks: Manifest {
                        window: true,
                        deadlines: 75,
                        most: 2,
                    },
                    serves: None,
                    uses: &[],
                    ..SERVER
                };
                let words = (u64::from(budget), u64::from(period));
                let parts = bounds.parts_of(class, words);
                let is = match parts {
                    Some(parts) if parts <= 68 => None,
                    // A deadline is more than its badge says before it
                    // is more than there is.
                    Some(parts) if parts > 75 && class == Class::Deadline => Some(Wrong::Time(0)),
                    Some(_) => Some(Wrong::Full(0)),
                    None => Some(Wrong::Time(0)),
                };
                assert_eq!(wrong(vec![entry]), is, "{class:?} {budget} in {period}");
                given += u32::from(is.is_none());
            }
        }
    }
    assert!(given > 50, "{given}");
}

/// What a plan says holds at every rate of the counter, and takes as much
/// of a core. (Under KVM on a machine at 4,400,018,000 the least reserve was
/// one count under the least budget, and no service could start.)
#[test]
fn a_time_is_one_at_every_rate() {
    let some = [
        19_200_000,
        24_000_000,
        1_000_000_000,
        2_999_999_999,
        4_400_018_000,
    ];
    let more = (1..300).map(|n| 19_200_000 + n * 16_661_113);
    let budgets = [
        379, 380, 381, 500, 1_000, 2_000, 2_001, 4_000, 4_001, 20_000,
    ];
    let periods = [
        379, 380, 570, 571, 2_000, 2_001, 4_000, 4_001, 10_000, 20_000, 40_000, 100_000, 100_001,
    ];
    for rate in some.into_iter().chain(more) {
        let (as_said, there) = (Bounds::of(1_000_000), Bounds::of(rate));
        for class in Class::ALL.into_iter().chain([Class::Reserve]) {
            for budget in budgets {
                for period in periods {
                    let parts = there.parts_of(class, words(rate, (budget, period)));
                    let is = as_said.parts_of(class, (budget, period));
                    assert_eq!(parts, is, "{class:?} {budget} in {period} at {rate}");
                }
            }
        }
    }
}

#[test]
fn what_it_starts_on_is_within_what_it_may_have() {
    let asks = |class, window, deadlines, most| {
        let (budget, period) = match class {
            Class::Deadline | Class::Reserve => (1_000, 10_190),
            _ => (2_000, 2_000),
        };
        let entry = Entry {
            time: Time {
                class,
                budget,
                period,
            },
            asks: Manifest {
                window,
                deadlines,
                most,
            },
            ..SERVER
        };
        (wrong(vec![entry]).is_none(), entry.has_scheduler())
    };
    assert_eq!(asks(Class::Reserve, false, 0, 0), (true, false));
    assert_eq!(asks(Class::Reserve, false, 0, 1), (true, true));
    assert_eq!(asks(Class::Shared, false, 0, 0), (false, false));
    assert_eq!(asks(Class::Shared, false, 0, 1), (true, false));
    assert_eq!(asks(Class::Background, false, 0, 2), (true, true));
    assert_eq!(asks(Class::Front, true, 0, 1), (false, false));
    assert_eq!(asks(Class::Front, true, 0, 2), (true, false));
    assert_eq!(asks(Class::Front, false, 0, 3), (false, true));
    assert_eq!(asks(Class::Deadline, false, 9, 1), (false, false));
    assert_eq!(asks(Class::Deadline, false, 10, 1), (true, false));
}

#[test]
fn all_times_have_their_place() {
    let part = |budget| Entry {
        time: Time {
            class: Class::Reserve,
            budget,
            period: 10_000,
        },
        serves: None,
        ..SERVER
    };
    // 13 and 7 are out: 62 and 68 are left, and the most room is first.
    assert_eq!(wrong(vec![part(6_800), part(6_200)]), None);
    assert_eq!(wrong(vec![part(6_801)]), Some(Wrong::Full(0)));
    assert_eq!(wrong(vec![part(6_200), part(6_300)]), Some(Wrong::Full(1)));
    assert_eq!(wrong(vec![part(6_200), part(6_200), part(600)]), None);
    // Who shares takes no part.
    let app = Entry { uses: &[], ..APP };
    assert_eq!(wrong(vec![part(6_800), part(6_200), app]), None);
    let none = Machine { spoken: &[] };
    assert_eq!(Plan::new(&[SERVER], &none).err(), Some(Wrong::Cores));
    let more = Machine { spoken: &[0; 9] };
    assert_eq!(Plan::new(&[SERVER], &more).err(), Some(Wrong::Cores));
}

#[test]
fn a_device_has_one_driver_and_one_that_manages() {
    let device = |which| {
        let (vendor, device) = (0x1af4, 0x1042);
        Devices::Drives(Description::Pci {
            vendor,
            device,
            which,
        })
    };
    let manager = Entry {
        devices: Devices::Manages,
        ..SERVER
    };
    let driver = Entry {
        account: false,
        devices: device(0),
        ..APP
    };
    let manager = Entry {
        account: false,
        ..manager
    };
    let second = Entry {
        devices: device(1),
        ..driver
    };
    let good = vec![driver, second, manager];
    let plan = Plan::new(Box::leak(good.clone().into_boxed_slice()), &MACHINE);
    assert_eq!(plan.unwrap().manager(), Some(2));
    assert_eq!(GOOD.manager(), None);
    // The same device twice; nobody who manages; two.
    let twice = vec![driver, second, driver, manager];
    assert_eq!(wrong(twice), Some(Wrong::Devices(2)));
    assert_eq!(wrong(vec![driver, SERVER]), Some(Wrong::Devices(0)));
    let other = Entry {
        name: "others",
        serves: serves("others"),
        ..manager
    };
    let two = vec![driver, manager, other];
    assert_eq!(wrong(two), Some(Wrong::Devices(2)));
    // A driver that has no way there, or only to somebody else.
    for uses in [&[][..], NAMES_ALONE] {
        let without = Entry { uses, ..driver };
        let all = vec![manager, NAMES, without];
        assert_eq!(wrong(all), Some(Wrong::Devices(2)));
    }
    // Whoever's device reaches memory drives one, and has memory.
    let reaches = |of: Entry, memory| Entry {
        transfers: true,
        memory,
        ..of
    };
    assert_eq!(wrong(vec![reaches(driver, true), manager]), None);
    let all = vec![reaches(driver, false), manager];
    assert_eq!(wrong(all), Some(Wrong::Transfers(0)));
    let all = vec![driver, reaches(manager, true)];
    assert_eq!(wrong(all), Some(Wrong::Transfers(1)));
    // Two that may lead to one device wait for each other in the plan's
    // order: not if the first can't do without the second.
    let served = Entry {
        serves: serves("others"),
        memory: true,
        ..second
    };
    let asks = Entry {
        uses: BOTH,
        ..driver
    };
    assert_eq!(wrong(vec![served, asks, manager]), None);
    assert_eq!(wrong(vec![asks, served, manager]), Some(Wrong::Circle(0)));
    // One that manages for nobody, or whose space is another's to map in.
    for manager in [
        Entry {
            serves: None,
            ..manager
        },
        Entry {
            account: true,
            ..manager
        },
    ] {
        assert_eq!(wrong(vec![manager]), Some(Wrong::Devices(0)));
    }
    // Interrupts: as many as there are vectors for, and only for drivers.
    let has = |of: Entry, interrupts| Entry { interrupts, ..of };
    let both = |a, b| wrong(vec![has(driver, a), has(second, b), manager]);
    assert_eq!(both(16, 16), None);
    assert_eq!(both(17, 0), Some(Wrong::Interrupts(0)));
    let mut all: Vec<Entry> = (0..8)
        .map(|n| Entry {
            devices: device(n),
            ..has(driver, 16)
        })
        .collect();
    let ninth = Entry {
        devices: device(8),
        ..has(driver, 1)
    };
    all.push(manager);
    assert_eq!(wrong(all.clone()), None);
    all.insert(8, ninth);
    assert_eq!(wrong(all), Some(Wrong::Interrupts(8)));
    let all = vec![driver, has(manager, 1)];
    assert_eq!(wrong(all), Some(Wrong::Interrupts(1)));
}

const NAMES_ALONE: &[Uses] = &[Uses {
    name: "names",
    number: 1,
    rights: 0,
    shares: 0,
}];
const BOTH: &[Uses] = &[
    Uses {
        name: "files",
        number: 1,
        rights: 0,
        shares: 0,
    },
    Uses {
        name: "others",
        number: 2,
        rights: 0,
        shares: 0,
    },
];

/// An app with room to map, which uses these.
fn shares(uses: &[(&'static str, u8)]) -> Entry {
    let one = |(number, (name, shares)): (u32, &(&'static str, u8))| Uses {
        name,
        number,
        rights: 0,
        shares: *shares,
    };
    let uses: Vec<Uses> = (1..).zip(uses).map(one).collect();
    Entry {
        account: false,
        uses: Box::leak(uses.into_boxed_slice()),
        ..APP
    }
}

const STORE: Entry = Entry {
    account: false,
    ..SERVER
};

#[test]
fn what_two_share_is_theirs() {
    let other = Entry {
        name: "names",
        serves: serves("names"),
        ..STORE
    };
    let entries = vec![
        shares(&[("files", 12), ("names", 0)]),
        shares(&[("names", 20), ("files", 13)]),
        APP,
        STORE,
        other,
        shares(&[("files", 13)]),
    ];
    let plan = Plan::new(Box::leak(entries.into_boxed_slice()), &MACHINE).unwrap();
    let all = plan.regions();
    let all: Vec<_> = all.map(|r| (r.bits, r.client, r.uses, r.server)).collect();
    assert_eq!(
        all,
        [(20, 1, 0, 4), (13, 1, 1, 3), (13, 5, 0, 3), (12, 0, 0, 3)]
    );
    let space: Vec<bool> = (0..8).map(|n| plan.has_space(n)).collect();
    assert_eq!(space, [true, true, false, true, true, true, false, false]);
    assert_eq!(GOOD.regions().count(), 0);
}

#[test]
fn what_can_not_be_shared_is_not() {
    let with = |app: Entry| wrong(vec![app, STORE]);
    for bits in 0..=255 {
        let good = bits == 0 || (12..=20).contains(&bits);
        let must = (!good).then_some(Wrong::Shares(0));
        assert_eq!(with(shares(&[("files", bits)])), must, "{bits}");
    }
    let app = shares(&[("files", 12)]);
    // Who could not map it.
    let account = Entry {
        account: true,
        ..app
    };
    assert_eq!(with(account), Some(Wrong::Shares(0)));
    let memory = Entry {
        memory: false,
        ..app
    };
    assert_eq!(with(memory), Some(Wrong::Shares(0)));
    assert_eq!(wrong(vec![app, SERVER]), Some(Wrong::Shares(1)));
    // Twice with one server, which could not tell which.
    let twice = shares(&[("files", 12), ("files", 13)]);
    assert_eq!(with(twice), Some(Wrong::Shares(0)));
    assert_eq!(with(shares(&[("files", 12), ("files", 0)])), None);
    // Too much: 2 MiB have no room for two of 1 MiB and what the kernel
    // keeps for them.
    let large = shares(&[("files", 20)]);
    let half = shares(&[("files", 19)]);
    assert_eq!(wrong(vec![large, STORE, large]), Some(Wrong::Shares(2)));
    assert_eq!(wrong(vec![large, STORE, half]), None);
    assert_eq!(
        wrong(vec![half, large, STORE, half]),
        Some(Wrong::Shares(3))
    );
    // Too many, and more than fits in the server's root CNode.
    let many = |count, slot_bits| {
        let store = Entry { slot_bits, ..STORE };
        let mut entries = vec![app; count];
        entries.push(store);
        wrong(entries)
    };
    // It has 14 slots, three of them for what else it is given.
    assert_eq!((many(11, 4), many(12, 4)), (None, Some(Wrong::TooMuch(12))));
    assert_eq!(many(16, 4), Some(Wrong::TooMuch(16)));
    assert_eq!((many(16, 5), many(17, 5)), (None, Some(Wrong::Shares(16))));
    let three = Entry {
        slot_bits: 3,
        ..app
    };
    assert_eq!(with(three), Some(Wrong::Size(0)));
}

#[test]
fn one_client_hears_a_driver() {
    let driver = Entry {
        name: "disk",
        serves: serves("files"),
        uses: NAMES_ALONE,
        devices: Devices::Drives(Description::Pci {
            vendor: 1,
            device: 2,
            which: 0,
        }),
        interrupts: 1,
        ..STORE
    };
    let manager = Entry {
        name: "names",
        serves: serves("names"),
        devices: Devices::Manages,
        ..STORE
    };
    let app = Entry {
        listens: Some("files"),
        ..shares(&[("names", 0), ("files", 12)])
    };
    let good = vec![app, driver, manager];
    let plan = Plan::new(Box::leak(good.into_boxed_slice()), &MACHINE).unwrap();
    let all = plan.regions();
    let all: Vec<_> = all.map(|r| (r.bits, r.client, r.uses, r.server)).collect();
    assert_eq!(all, [(12, 0, 1, 1), (BELL, 0, 1, 1)]);

    // Who shares nothing maps nothing, and may have its account.
    let bare = Entry {
        account: true,
        uses: shares(&[("files", 0)]).uses,
        ..app
    };
    let plan = vec![bare, driver, manager];
    let plan = Plan::new(Box::leak(plan.into_boxed_slice()), &MACHINE).unwrap();
    assert!(!plan.has_space(0));

    let hears = |name| Entry {
        listens: Some(name),
        ..app
    };
    // Nobody's, or not its to call, or without a device that rings and
    // without memory that is shared.
    let no = Some(Wrong::Listens(0));
    assert_eq!(wrong(vec![hears("nobody"), driver, manager]), no);
    assert_eq!(wrong(vec![hears("names"), driver, manager]), no);
    let quiet = Entry {
        interrupts: 0,
        ..driver
    };
    assert_eq!(wrong(vec![bare, quiet, manager]), no);
    // One that rings by itself does so for each that shares with it, and for
    // as many as listen.
    let third = Entry {
        name: "third",
        listens: None,
        ..app
    };
    let all = vec![app, quiet, manager, third, Entry { name: "4", ..app }];
    let plan = Plan::new(Box::leak(all.into_boxed_slice()), &MACHINE).unwrap();
    let bells = plan.regions().filter(|r| r.bits == BELL);
    let bells: Vec<_> = bells.map(|r| (r.client, r.server)).collect();
    assert_eq!(bells, [(0, 1), (4, 1)]);
    // Another client, before it or after.
    let other = shares(&[("files", 0)]);
    assert_eq!(wrong(vec![app, driver, manager, other]), no);
    let second = Some(Wrong::Listens(1));
    assert_eq!(wrong(vec![other, app, driver, manager]), second);
    // It has room for 14: eight ways and the scheduler's, its
    // memory, what it shares, its space, and a secret's halves.
    let names = ["1", "2", "3", "4", "5", "6"];
    let mut uses = vec![("files", 12), ("names", 0)];
    uses.extend(names.map(|name| (name, 0)));
    let full = Entry {
        name: "full",
        listens: None,
        secret: true,
        slot_bits: 4,
        ..shares(&uses)
    };
    let with = |full| {
        let mut all = vec![full, driver, manager];
        all.extend(names.map(|name| Entry {
            name,
            serves: serves(name),
            ..STORE
        }));
        wrong(all)
    };
    assert_eq!(with(full), None);
    let more = Entry {
        listens: Some("files"),
        ..full
    };
    assert_eq!(with(more), Some(Wrong::TooMuch(0)));
}

/// With slots for more, the start record has room for 30.
#[test]
fn a_record_names_no_more_than_it_can() {
    let names = ["1", "2", "3", "4", "5", "6", "7", "8"];
    // Eight ways, its service, the box, the scheduler's, its memory, its
    // space and a secret's halves: fifteen.
    let manager = Entry {
        serves: serves("files"),
        devices: Devices::Manages,
        secret: true,
        slot_bits: 6,
        ..shares(&names.map(|name| (name, 0)))
    };
    let with = |clients| {
        let mut all = vec![manager];
        all.extend(names.map(|name| Entry {
            name,
            serves: serves(name),
            uses: &[],
            ..APP
        }));
        all.extend(vec![shares(&[("files", 12)]); clients]);
        wrong(all)
    };
    assert_eq!((with(15), with(16)), (None, Some(Wrong::TooMuch(0))));
}

/// What all rests on: whoever has every piece of what others share does not
/// look into it.
#[test]
fn the_supervisor_maps_nothing() {
    for (name, source) in [
        ("lib.rs", include_str!("lib.rs")),
        ("main.rs", include_str!("main.rs")),
        ("manage.rs", include_str!("manage.rs")),
        ("devices.rs", include_str!("devices.rs")),
        ("events.rs", include_str!("events.rs")),
    ] {
        for word in [
            "OwnSpace",
            "own_space",
            "Space::",
            "AddressSpace",
            "Mapped",
            "Window",
        ] {
            assert!(!source.contains(word), "{name} has {word}");
        }
    }
}

/// A program in the store needs somebody who fetches it, and whoever that
/// one waits for, through whomever, is in the image.
#[test]
fn whoever_fetches_does_not_wait_for_itself() {
    let far = Program {
        bytes: None,
        ..FILE
    };
    let uses = |name: &'static str| -> &'static [Uses] {
        vec![Uses {
            name,
            number: 1,
            rights: 0,
            shares: 0,
        }]
        .leak()
    };
    let server = |name, to: &'static [Uses]| Entry {
        name,
        serves: serves(name),
        uses: to,
        ..SERVER
    };
    // The store calls the disk, which calls the log.
    let whole = || {
        vec![
            server("log", &[]),
            server("disk", uses("log")),
            server("files", uses("disk")),
            Entry {
                name: "fetch",
                uses: uses("files"),
                fetches: true,
                ..APP
            },
            Entry {
                name: "far",
                uses: uses("files"),
                file: far,
                ..APP
            },
        ]
    };
    assert_eq!(wrong(whole()), None);
    let plan = Plan::new(whole().leak(), &MACHINE).unwrap();
    assert_eq!(plan.fetcher(), Some(3));
    for n in 0..4 {
        let mut entries = whole();
        entries[n].file = far;
        assert_eq!(wrong(entries), Some(Wrong::Fetches(n)));
    }
    let mut entries = whole();
    entries[3].fetches = false;
    assert_eq!(wrong(entries), Some(Wrong::Fetches(4)));
    let mut entries = whole();
    entries[4].fetches = true;
    entries[4].file = FILE;
    assert_eq!(wrong(entries), Some(Wrong::Fetches(4)));
    // Its length is within bounds too.
    let mut entries = whole();
    entries[4].file.named.length = 0;
    assert_eq!(wrong(entries), Some(Wrong::Size(4)));
}
