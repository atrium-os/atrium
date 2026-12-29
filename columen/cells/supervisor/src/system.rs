//! The plan of a system to run: nothing yet. The first services and
//! drivers come here, each with what it may reach.

use columen_supervisor::plan::{Entry, Machine, Plan};

const ENTRIES: &[Entry] = &[];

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
