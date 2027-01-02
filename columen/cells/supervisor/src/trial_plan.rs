//! The plan of the boot test: the log, and cells of one file, each of
//! which finds in what it was given which it is
//! (`columen_supervisor::trial`). The log comes first, as in the system's plan;
//! else clients come before what they call, so that they are started
//! first.

use columen_abi::Taking;
use columen_rt::badge::ALL_RIGHTS;
use columen_scheduler::{Class, Manifest};
use columen_supervisor::devices::{self, MAY_CLAIM};
use columen_supervisor::plan::{
    Again, Devices, Entry, Machine, Plan, Serves, Time, Uses, EVERYBODY,
};
use columen_supervisor::trial::{self as cell, parted};

use crate::files::{
    ABSENT, DEVICES, DISK, FAT, FETCH, LOG, NET, PARTS, SPOILED, STORE, STORED, TRIAL,
};

const SHARED: Time = Time {
    class: Class::Shared,
    budget: 4_000,
    period: 4_000,
};
const RESERVE: Time = Time {
    class: Class::Reserve,
    budget: 380,
    period: 20_000,
};
/// Half of that, for those that have next to nothing to do on their own time:
/// one core has room for no more of the others.
const SMALLER: Time = Time {
    period: 40_000,
    ..RESERVE
};

/// Nothing is taken with a message.
#[allow(clippy::panic, reason = "a wrong plan is no program")]
const NOTHING: Taking = match Taking::new(0, false, false, 0) {
    Some(taking) => taking,
    None => panic!("no such filter"),
};

const fn witness(role: u32) -> Uses {
    Uses {
        name: "witness",
        number: cell::WITNESS.saturating_add(role),
        rights: 0,
        shares: 0,
    }
}

const TO_STORE: Uses = Uses {
    name: "store",
    number: cell::TO_STORE,
    rights: 0,
    shares: 0,
};

const TO_LOG: Uses = Uses {
    name: "log",
    number: cell::TO_LOG,
    rights: 0,
    shares: 0,
};

const TO_DEVICES: Uses = Uses {
    name: "devices",
    number: cell::TO_DEVICES,
    rights: MAY_CLAIM,
    shares: 0,
};

const fn to_disk(number: u32, rights: u32) -> Uses {
    Uses {
        name: "disk",
        number,
        rights,
        shares: 0,
    }
}

const APP: Entry = Entry {
    name: "asks",
    file: TRIAL,
    limit: 2,
    slot_bits: 5,
    stack_bits: 14,
    account: false,
    memory: false,
    time: SHARED,
    asks: Manifest {
        window: false,
        deadlines: 0,
        most: 1,
    },
    serves: None,
    uses: &[TO_STORE, TO_LOG, witness(cell::ASKS)],
    again: Again::Mostly,
    fetches: false,
    devices: Devices::None,
    stops: false,
    interrupts: 0,
    transfers: false,
    listens: None,
    secret: false,
};

const fn serves(name: &'static str) -> Option<Serves> {
    Some(Serves {
        name,
        takes: NOTHING,
        patience: cell::PATIENCE,
        most: EVERYBODY,
    })
}

/// The driver of a disk, for so many clients.
const fn disk_as(name: &'static str, most: u32) -> Option<Serves> {
    Some(Serves {
        name,
        takes: NOTHING,
        // Longer than it waits itself for its device.
        patience: 2 * cell::PATIENCE,
        most,
    })
}

const THE_DISK: Entry = Entry {
    name: "disk",
    file: DISK,
    slot_bits: 6,
    time: RESERVE,
    asks: NO_TIMES,
    memory: true,
    limit: 3,
    serves: disk_as("disk", 1),
    uses: &[
        Uses {
            number: cell::DISKS_DEVICES,
            ..TO_DEVICES
        },
        Uses {
            number: cell::DISKS_LOG,
            ..TO_LOG
        },
    ],
    devices: Devices::Drives(cell::DISK),
    interrupts: 1,
    transfers: true,
    ..APP
};

/// One of the places on the disk with partitions.
const fn to_place(place: u8, shares: u8) -> Uses {
    // Widening: there is no `From` in a `const`.
    #[allow(clippy::as_conversions)]
    let after = (place as u32).saturating_sub(1);
    Uses {
        name: "disk-with-parts",
        number: cell::TO_PLACES.saturating_add(after),
        rights: parted::rights(place),
        shares,
    }
}

/// The files on the volume in one of those.
const fn to_volume(name: &'static str, number: u32) -> Uses {
    Uses {
        name,
        number,
        rights: cell::FILES_ALL,
        shares: cell::FILES_SHARE,
    }
}

const THE_FILES: Entry = Entry {
    name: "files",
    file: STORE,
    stack_bits: 16,
    time: RESERVE,
    asks: NO_TIMES,
    memory: true,
    limit: 7,
    // Longer than it waits itself for its disk, twice.
    serves: files_as("files", EVERYBODY),
    uses: &[
        Uses {
            name: "disk-of-files",
            number: cell::FILES_TO_DISK,
            rights: cell::DISK_READS | cell::DISK_WRITES,
            shares: cell::FILES_DISK_SHARES,
        },
        FILES_TO_LOG,
    ],
    ..APP
};

const FILES_TO_LOG: Uses = Uses {
    number: cell::FILES_LOG,
    ..TO_LOG
};

const fn files_as(name: &'static str, most: u32) -> Option<Serves> {
    Some(Serves {
        name,
        takes: NOTHING,
        patience: 5 * cell::PATIENCE,
        most,
    })
}

/// The disk of a volume that is in this place.
const fn disk_in(place: u8) -> Uses {
    Uses {
        name: "disk-with-parts",
        number: cell::FILES_TO_DISK,
        rights: parted::rights(place),
        shares: cell::FILES_DISK_SHARES,
    }
}

/// A cell whose program is brought from the store.
const FROM_STORE: Entry = Entry {
    name: "stored",
    file: STORED,
    memory: true,
    limit: 3,
    uses: &[witness(cell::STORED)],
    ..APP
};

const ENTRIES: &[Entry] = &[
    // As in the system's plan, but for how long its clients wait: a slow
    // machine is to lose no line.
    Entry {
        name: "log",
        file: LOG,
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: Some(Serves {
            name: "log",
            takes: NOTHING,
            patience: cell::TO_LOG_PATIENCE,
            most: EVERYBODY,
        }),
        uses: &[],
        ..APP
    },
    APP,
    Entry {
        name: "breaks",
        // Every right there can be, of which the store knows none: it is
        // blamed all the same.
        uses: &[
            Uses {
                rights: ALL_RIGHTS,
                ..TO_STORE
            },
            witness(cell::BREAKS),
        ],
        again: Again::Never,
        ..APP
    },
    Entry {
        name: "hopes",
        uses: &[
            Uses {
                name: "never",
                number: cell::TO_NEVER,
                rights: 0,
                shares: 0,
            },
            witness(cell::HOPES),
        ],
        again: Again::Never,
        ..APP
    },
    Entry {
        name: "loud",
        uses: &[witness(cell::LOUD)],
        ..APP
    },
    Entry {
        name: "writes",
        uses: &[TO_LOG, TO_DEVICES, witness(cell::WRITES)],
        asks: Manifest {
            window: false,
            deadlines: 0,
            most: 2,
        },
        again: Again::Never,
        ..APP
    },
    Entry {
        name: "drives",
        memory: true,
        limit: 3,
        uses: &[TO_DEVICES, witness(cell::DRIVES)],
        devices: Devices::Drives(cell::DEVICE),
        interrupts: cell::INTERRUPTS,
        transfers: true,
        slot_bits: 6,
        ..APP
    },
    Entry {
        name: "lacks",
        uses: &[TO_DEVICES, witness(cell::LACKS)],
        devices: Devices::Drives(cell::NO_DEVICE),
        ..APP
    },
    Entry {
        name: "place-a",
        uses: &[TO_DEVICES, witness(cell::LACKS)],
        devices: Devices::Drives(cell::PLACES[0]),
        ..APP
    },
    Entry {
        name: "place-b",
        uses: &[TO_DEVICES, witness(cell::LACKS)],
        devices: Devices::Drives(cell::PLACES[1]),
        ..APP
    },
    Entry {
        name: "blocks",
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                shares: cell::SHARES,
                ..to_disk(cell::TO_DISK, cell::DISK_READS | cell::DISK_WRITES)
            },
            to_disk(cell::TO_DISK_TO_READ, cell::DISK_READS),
            to_disk(cell::TO_DISK_FOR_NOTHING, 0),
            witness(cell::BLOCKS),
        ],
        ..APP
    },
    Entry {
        name: "reads",
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                name: "files",
                number: cell::TO_FILES,
                rights: cell::FILES_READS,
                shares: cell::FILES_SHARE,
            },
            witness(cell::READS),
        ],
        ..APP
    },
    Entry {
        name: "changes",
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                name: "files",
                number: cell::TO_FILES,
                rights: cell::FILES_CHANGES,
                shares: cell::FILES_SHARE,
            },
            witness(cell::CHANGES),
        ],
        ..APP
    },
    Entry {
        name: "tidies",
        memory: true,
        limit: 3,
        // Beside one that never stops writing. At the background level it
        // had no time for minutes, and the volume was full of what nobody
        // needed any more.
        time: Time {
            class: Class::Shared,
            budget: 1_000,
            period: 1_000,
        },
        uses: &[
            Uses {
                name: "files",
                number: cell::TO_FILES,
                rights: cell::FILES_TIDIES,
                shares: 0,
            },
            witness(cell::TIDIES),
        ],
        ..APP
    },
    FROM_STORE,
    Entry {
        name: "spoiled",
        file: SPOILED,
        uses: &[witness(cell::SPOILED)],
        ..FROM_STORE
    },
    Entry {
        name: "absent",
        file: ABSENT,
        uses: &[witness(cell::SPOILED)],
        ..FROM_STORE
    },
    Entry {
        name: "fetch",
        file: FETCH,
        fetches: true,
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                name: "files",
                number: cell::FETCH_TO_STORE,
                rights: cell::FILES_PROGRAMS,
                shares: cell::FILES_SHARE,
            },
            Uses {
                number: cell::FETCH_LOG,
                ..TO_LOG
            },
        ],
        ..APP
    },
    Entry {
        name: "store",
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        // It is made to stop three times, and each time a call may stand
        // behind the next that does it: longer than all of these together,
        // which were 102 seconds on a slow machine.
        serves: Some(Serves {
            name: "store",
            takes: NOTHING,
            patience: 20 * cell::PATIENCE,
            most: EVERYBODY,
        }),
        uses: &[TO_LOG, witness(cell::STORE)],
        ..APP
    },
    Entry {
        name: "never",
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: serves("never"),
        uses: &[witness(cell::NEVER)],
        ..APP
    },
    Entry {
        name: "witness",
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: serves("witness"),
        uses: &[],
        ..APP
    },
    // Its tables take four chunks, and more than others use of
    // their stacks.
    THE_FILES,
    Entry {
        name: "disk-of-files",
        devices: Devices::Drives(cell::FILES_DISK),
        serves: disk_as("disk-of-files", 1),
        ..THE_DISK
    },
    THE_DISK,
    Entry {
        name: "placed",
        memory: true,
        limit: 3,
        uses: &[
            to_place(1, parted::SHARES),
            to_place(2, 0),
            to_place(3, 0),
            to_place(4, 0),
            to_volume("fat", cell::TO_VOLUMES[0]),
            to_volume("exfat", cell::TO_VOLUMES[1]),
            witness(cell::PLACED),
        ],
        ..APP
    },
    Entry {
        name: "fat",
        file: FAT,
        time: SMALLER,
        serves: files_as("fat", 1),
        uses: &[disk_in(parted::VOLUMES[0]), FILES_TO_LOG],
        ..THE_FILES
    },
    Entry {
        name: "exfat",
        file: FAT,
        time: SMALLER,
        serves: files_as("exfat", 1),
        uses: &[disk_in(parted::VOLUMES[1]), FILES_TO_LOG],
        ..THE_FILES
    },
    Entry {
        name: "parts",
        file: PARTS,
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                name: "disk-with-parts",
                number: cell::PARTS_TO_DISK,
                rights: cell::DISK_READS | cell::DISK_PLACES,
                shares: 0,
            },
            Uses {
                number: cell::PARTS_LOG,
                ..TO_LOG
            },
        ],
        ..APP
    },
    Entry {
        name: "disk-with-parts",
        devices: Devices::Drives(cell::PARTED_DISK),
        serves: disk_as("disk-with-parts", 4),
        ..THE_DISK
    },
    Entry {
        name: "carries",
        memory: true,
        limit: 3,
        uses: &[
            Uses {
                name: "network",
                number: cell::TO_NETWORK,
                rights: cell::NETWORK_ALL,
                shares: cell::network::SHARES,
            },
            witness(cell::CARRIES),
        ],
        ..APP
    },
    // Whoever sends frames may be able to make the card fail.
    Entry {
        name: "network",
        file: NET,
        time: SMALLER,
        devices: Devices::Drives(cell::CARD),
        serves: disk_as("network", 1),
        uses: &[
            Uses {
                number: cell::NETWORKS_DEVICES,
                ..TO_DEVICES
            },
            Uses {
                number: cell::NETWORKS_LOG,
                ..TO_LOG
            },
        ],
        again: Again::Always,
        ..THE_DISK
    },
    // Whoever manages the devices comes after whoever drives them: they
    // wait for it.
    Entry {
        name: "devices",
        file: DEVICES,
        slot_bits: 10,
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: serves("devices"),
        uses: &[Uses {
            number: devices::TO_LOG,
            ..TO_LOG
        }],
        devices: Devices::Manages,
        ..APP
    },
];

const NO_TIMES: Manifest = Manifest {
    window: false,
    deadlines: 0,
    most: 0,
};

/// As the system's.
const MACHINE: Machine = Machine {
    spoken: &[13 + 13 + 7 + 11 + 10],
};

/// The plan.
#[allow(clippy::panic, reason = "a wrong plan is no program")]
pub const PLAN: Plan = match Plan::new(ENTRIES, &MACHINE) {
    Ok(plan) => plan,
    Err(_) => panic!("the plan is wrong"),
};
