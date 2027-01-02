//! The plan of the boot test's second part
//! (docs/spec/columen-network-filter.md §9, columen-stack.md §8): two lanes,
//! the uplink, which finds out what the network is, two stacks with their
//! apps, a cell for names on one of them, and the filter between these and the driver. The first part's plan
//! is full.

use columen_abi::Taking;
use columen_scheduler::{Class, Manifest};
use columen_supervisor::devices::{self, MAY_CLAIM};
use columen_supervisor::plan::{
    Again, Devices, Entry, Machine, Plan, Serves, Time, Uses, EVERYBODY,
};
use columen_supervisor::trial::{self as cell, packets};

use crate::files::{DEVICES, FILTER, LOG, NAMES, NET, STACK, TRIAL, UPLINK as UPLINKS};

/// Nothing is taken with a message.
#[allow(clippy::panic, reason = "a wrong plan is no program")]
const NOTHING: Taking = match Taking::new(0, false, false, 0) {
    Some(taking) => taking,
    None => panic!("no such filter"),
};

const NO_TIMES: Manifest = Manifest {
    window: false,
    deadlines: 0,
    most: 0,
};

const fn serves(name: &'static str, patience: u32, most: u32) -> Option<Serves> {
    Some(Serves {
        name,
        takes: NOTHING,
        patience,
        most,
    })
}

const fn uses(name: &'static str, number: u32, rights: u32, shares: u8) -> Uses {
    Uses {
        name,
        number,
        rights,
        shares,
    }
}

const fn witness(role: u32) -> Uses {
    uses("witness", cell::WITNESS.saturating_add(role), 0, 0)
}

const RIGHTS: (u32, u32, u32, u32) = {
    let [lane, uplink, internet, around] = cell::FILTERS_RIGHTS;
    (lane, uplink, internet, around)
};
const LANE: u32 = RIGHTS.0;
const UPLINK: u32 = RIGHTS.1;
const INTERNET: u32 = RIGHTS.2;
const AROUND: u32 = RIGHTS.3;

/// Who has a lane, with these rights besides.
const fn lane(rights: u32) -> Uses {
    uses("filter", cell::TO_FILTER, LANE | rights, packets::SHARES)
}

/// Who has a stack, with these rights besides.
const fn stack(name: &'static str, rights: u32) -> Uses {
    let [app, ..] = cell::STACKS_RIGHTS;
    uses(name, cell::TO_STACK, app | rights, packets::APPS_SHARE)
}

const ALL: u32 = {
    let [_, echoes, internet, around, _] = cell::STACKS_RIGHTS;
    echoes | internet | around
};
const PLAIN: u32 = {
    let [_, _, internet, _, _] = cell::STACKS_RIGHTS;
    internet
};

/// Of the cell for names with its stack.
const MAY_ASK: u32 = {
    let [app, _, _, _, names] = cell::STACKS_RIGHTS;
    app | names
};

const APP: Entry = Entry {
    name: "quiet",
    file: TRIAL,
    limit: 3,
    slot_bits: 5,
    stack_bits: 14,
    account: false,
    memory: true,
    time: Time {
        class: Class::Shared,
        budget: 4_000,
        period: 4_000,
    },
    asks: Manifest {
        window: false,
        deadlines: 0,
        most: 1,
    },
    serves: None,
    uses: &[lane(INTERNET), witness(cell::QUIET)],
    again: Again::Mostly,
    fetches: false,
    devices: Devices::None,
    stops: false,
    interrupts: 0,
    transfers: false,
    listens: None,
    secret: false,
};

/// On its clients' time.
const SERVER: Entry = Entry {
    time: Time {
        class: Class::Reserve,
        budget: 380,
        period: 20_000,
    },
    asks: NO_TIMES,
    uses: &[],
    ..APP
};

/// On its persona's time.
const STACKS: Entry = Entry {
    file: STACK,
    slot_bits: 7,
    stack_bits: 15,
    uses: &[
        uses(
            "filter",
            cell::STACKS_FILTER,
            LANE | INTERNET | AROUND,
            packets::SHARES,
        ),
        uses("log", cell::STACKS_LOG, 0, 0),
    ],
    again: Again::Always,
    listens: Some("filter"),
    secret: true,
    ..APP
};

const ENTRIES: &[Entry] = &[
    Entry {
        name: "log",
        file: LOG,
        serves: serves("log", cell::TO_LOG_PATIENCE, EVERYBODY),
        ..SERVER
    },
    APP,
    Entry {
        name: "floods",
        uses: &[lane(INTERNET | AROUND), witness(cell::FLOODS)],
        ..APP
    },
    Entry {
        name: "uplink",
        file: UPLINKS,
        slot_bits: 6,
        stack_bits: 15,
        uses: &[
            uses(
                "filter",
                cell::UPLINKS_FILTER,
                LANE | UPLINK,
                packets::SHARES,
            ),
            uses("log", cell::UPLINKS_LOG, 0, 0),
        ],
        // A stranger's frame may be what ended it.
        again: Again::Always,
        secret: true,
        ..APP
    },
    Entry {
        name: "witness",
        serves: serves("witness", cell::PATIENCE, EVERYBODY),
        ..SERVER
    },
    // It calls the driver, which runs on that time too. It is all that one
    // core has left beside the servers, in short periods: nobody waits for
    // longer than one of them.
    Entry {
        name: "filter",
        file: FILTER,
        slot_bits: 7,
        stack_bits: 15,
        time: Time {
            class: Class::Deadline,
            budget: 600,
            period: 5_000,
        },
        asks: Manifest {
            window: false,
            deadlines: 13,
            most: 1,
        },
        serves: serves("filter", cell::PATIENCE, 5),
        uses: &[
            uses(
                "network",
                cell::FILTERS_NETWORK,
                cell::NETWORK_ALL,
                packets::CARD_SHARES,
            ),
            uses("log", cell::FILTERS_LOG, 0, 0),
        ],
        // A stranger's packet may be what ended it.
        again: Again::Always,
        listens: Some("network"),
        secret: true,
        ..APP
    },
    Entry {
        name: "network",
        file: NET,
        slot_bits: 6,
        serves: serves("network", 2 * cell::PATIENCE, 1),
        uses: &[
            uses("devices", cell::NETWORKS_DEVICES, MAY_CLAIM, 0),
            uses("log", cell::NETWORKS_LOG, 0, 0),
        ],
        again: Again::Always,
        devices: Devices::Drives(cell::CARD),
        interrupts: 1,
        transfers: true,
        ..SERVER
    },
    Entry {
        name: "devices",
        file: DEVICES,
        slot_bits: 10,
        serves: serves("devices", cell::PATIENCE, EVERYBODY),
        uses: &[uses("log", devices::TO_LOG, 0, 0)],
        devices: Devices::Manages,
        ..SERVER
    },
    Entry {
        name: "home",
        serves: serves("home", cell::PATIENCE, 3),
        ..STACKS
    },
    Entry {
        name: "away",
        serves: serves("away", cell::PATIENCE, 2),
        ..STACKS
    },
    Entry {
        name: "chats",
        uses: &[stack("home", ALL), witness(cell::CHATS)],
        ..APP
    },
    Entry {
        name: "plain",
        uses: &[stack("home", PLAIN), witness(cell::PLAIN)],
        ..APP
    },
    Entry {
        name: "apart",
        uses: &[stack("away", ALL), witness(cell::APART)],
        ..APP
    },
    Entry {
        name: "names",
        file: NAMES,
        slot_bits: 6,
        serves: serves("names", cell::PATIENCE, 1),
        uses: &[
            uses("home", cell::NAMES_STACK, MAY_ASK, packets::APPS_SHARE),
            uses("log", cell::NAMES_LOG, 0, 0),
        ],
        listens: Some("home"),
        ..STACKS
    },
    Entry {
        name: "asks",
        uses: &[
            uses("names", cell::TO_NAMES, PLAIN, 0),
            witness(cell::SEEKS),
        ],
        ..APP
    },
];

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
