//! The plan of a system to run: each service and driver, with what it may
//! reach.

use crate::files::LOG;
use columen_abi::Taking;
use columen_scheduler::{Class, Manifest};
use columen_supervisor::plan::{Again, Devices, Entry, Machine, Plan, Serves, Time, EVERYBODY};

/// Nothing is taken with a message.
#[allow(clippy::panic, reason = "a wrong plan is no program")]
const NOTHING: Taking = match Taking::new(0, false, false, 0) {
    Some(taking) => taking,
    None => panic!("no such filter"),
};

const ENTRIES: &[Entry] = &[
    // The last lines of every entry (`docs/spec/columen-log.md`). It runs
    // on its clients' time: its own is for what is left of calls that
    // were cut off, and the least there is.
    Entry {
        name: "log",
        file: LOG,
        // Its program with the lines, an object's memory, and its own.
        limit: 3,
        slot_bits: 5,
        stack_bits: 14,
        account: false,
        memory: true,
        time: Time {
            class: Class::Reserve,
            budget: 380,
            period: 20_000,
        },
        asks: Manifest {
            window: false,
            deadlines: 0,
            most: 0,
        },
        serves: Some(Serves {
            name: "log",
            takes: NOTHING,
            patience: 20,
            most: EVERYBODY,
        }),
        uses: &[],
        again: Again::Mostly,
        fetches: false,
        devices: Devices::None,
        stops: false,
        interrupts: 0,
        transfers: false,
        listens: None,
        secret: false,
    },
];

/// What is out on the core of a machine with one: the reserves of the
/// memory manager, the loader and the scheduler, the supervisor's own
/// time, and what is set aside for the front.
const MACHINE: Machine = Machine {
    spoken: &[13 + 13 + 7 + 11 + 10],
};

/// The plan.
#[allow(clippy::panic, reason = "a wrong plan is no program")]
pub const PLAN: Plan = match Plan::new(ENTRIES, &MACHINE) {
    Ok(plan) => plan,
    Err(_) => panic!("the plan is wrong"),
};
