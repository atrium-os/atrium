//! What the cells of the boot test say to each other. They are started
//! by a supervisor whose plan is theirs (`src/trial_plan.rs`), and one
//! of them, the witness, is told how it went by the others and tells
//! the root task's tour. Never in a system to run.

use crate::devices::Description;

/// A cell knows the witness by this number and, added to it, which of
/// the cells it is itself.
pub const WITNESS: u32 = 0x100;
/// Asks the store for ever.
pub const ASKS: u32 = 0;
/// Makes the store stop, over and over, until it is cut off from it.
pub const BREAKS: u32 = 1;
/// How many times that goes well (note §5a).
pub const BROKEN: u64 = 3;
/// The service.
pub const STORE: u32 = 2;
/// Another, which stops each time it is started.
pub const NEVER: u32 = 3;
/// Asks that one until there is nobody to ask.
pub const HOPES: u32 = 4;
/// Says that it is ready twice.
pub const LOUD: u32 = 5;
/// Asks for a time of its own, and is done.
pub const HOLDS: u32 = 6;
/// Says more lines to the log than that keeps, tries to read them, and
/// is done.
pub const WRITES: u32 = 7;
/// Asks for its device, reads of it, and stays.
pub const DRIVES: u32 = 8;
/// May ask for a device, and none is its: it asks, and is done.
pub const LOOKS: u32 = 9;
/// Its device is not in the machine, or another entry's: it is never
/// started.
pub const LACKS: u32 = 10;
/// How many there are.
pub const ROLES: usize = 11;

/// How many interrupts the driver may have of it.
pub const INTERRUPTS: u8 = 2;

/// The device that the driver has: the emulator's device for lessons.
pub const DEVICE: Description = Description::Pci {
    vendor: 0x1234,
    device: 0x11e8,
    which: 0,
};
/// The places it is at in the machines this is tried on: what says so is
/// the same device to everybody but the plan.
pub const PLACES: [Description; 2] = [at(0x20), at(0x28)];

const fn at(number: u16) -> Description {
    Description::PciAt {
        vendor: 0x1234,
        device: 0x11e8,
        segment: 0,
        number,
    }
}

/// Where nothing is for the device, and it writes there at the end: whoever
/// ends the driver finds that.
pub const STRAYS_TO: u64 = 0x0f00_0000;

/// What the driver has the device compute: the product of the numbers up
/// to this one.
pub const PRODUCT_OF: u32 = 12;

/// The one that is not there: of nobody's.
pub const NO_DEVICE: Description = Description::Pci {
    vendor: 0xfffe,
    device: 0xfffe,
    which: 0,
};

/// How many lines that one says, each as long as a line can be.
pub const LINES: u64 = 1000;
/// How long a cell waits at most for the log to keep a line, in
/// milliseconds.
pub const TO_LOG_PATIENCE: u32 = 500;
/// What the store says before it stops.
pub const LAST_WORDS: &str = "somebody told me to stop";

/// How long each waits for an answer at most, in milliseconds: longer
/// than a service takes to be there again on a slow machine.
pub const PATIENCE: u32 = 15_000;
/// How many slices of 2 milliseconds that is.
pub const PATIENCE_SLICES: u64 = 7_500;

/// The numbers a cell knows the services by.
pub const TO_STORE: u32 = 1;
/// See [`TO_STORE`].
pub const TO_NEVER: u32 = 2;

/// See [`TO_STORE`].
pub const TO_LOG: u32 = 3;
/// See [`TO_STORE`].
pub const TO_DEVICES: u32 = 4;

/// To a service. The answer: its epoch.
pub const ASK: u16 = 1;
/// To a service: that it stop. There is no answer.
pub const STOP: u16 = 2;

/// To the witness: who tells it, and four words. They are in place of
/// what that one told it before.
pub const TELL: u16 = 1;
/// To the witness. Word: who. Answer: the number of the instance that
/// told it last, how often it was told, and the four words.
pub const LOOK: u16 = 2;
