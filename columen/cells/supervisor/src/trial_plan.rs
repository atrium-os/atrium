//! The plan of the boot test: the log, and cells of one file, each of
//! which finds in what it was given which it is
//! (`columen_supervisor::trial`). The log comes first, as in the system's plan;
//! else clients come before what they call, so that they are started
//! first.

use columen_abi::Taking;
use columen_rt::badge::ALL_RIGHTS;
use columen_scheduler::{Class, Manifest};
use columen_supervisor::plan::{Entry, Machine, Plan, Serves, Time, Uses};
use columen_supervisor::trial as cell;

use crate::files::{LOG, TRIAL};

const SHARED: Time = Time {
    class: Class::Shared,
    budget: 4_000,
    period: 4_000,
};
const RESERVE: Time = Time {
    class: Class::Reserve,
    budget: 1_000,
    period: 20_000,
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
    }
}

const TO_STORE: Uses = Uses {
    name: "store",
    number: cell::TO_STORE,
    rights: 0,
};

const TO_LOG: Uses = Uses {
    name: "log",
    number: cell::TO_LOG,
    rights: 0,
};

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
    again: true,
};

const fn serves(name: &'static str) -> Option<Serves> {
    Some(Serves {
        name,
        takes: NOTHING,
        patience: cell::PATIENCE,
    })
}

const ENTRIES: &[Entry] = &[
    // As in the system's plan, but for how long its clients wait: a slow
    // machine is to lose no line.
    Entry {
        name: "log",
        file: LOG,
        time: Time {
            budget: 300,
            ..RESERVE
        },
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: Some(Serves {
            name: "log",
            takes: NOTHING,
            patience: cell::TO_LOG_PATIENCE,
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
        again: false,
        ..APP
    },
    Entry {
        name: "hopes",
        uses: &[
            Uses {
                name: "never",
                number: cell::TO_NEVER,
                rights: 0,
            },
            witness(cell::HOPES),
        ],
        again: false,
        ..APP
    },
    Entry {
        name: "loud",
        uses: &[witness(cell::LOUD)],
        ..APP
    },
    Entry {
        name: "holds",
        uses: &[witness(cell::HOLDS)],
        asks: Manifest {
            window: false,
            deadlines: 0,
            most: 2,
        },
        again: false,
        ..APP
    },
    Entry {
        name: "writes",
        uses: &[TO_LOG, witness(cell::WRITES)],
        again: false,
        ..APP
    },
    Entry {
        name: "store",
        time: RESERVE,
        asks: NO_TIMES,
        memory: true,
        limit: 3,
        serves: serves("store"),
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
