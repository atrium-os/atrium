//! What the supervisor is told, and what it answers
//! (docs/spec/columen-supervisor.md §6). A cell calls it through the
//! way to its parent, and who it is, the badge says.

/// It is there and serves. Once. Answer: its epoch, which is how
/// manieth instance of its entry it is.
pub const READY: u16 = 1;
/// It has nothing more to do. There is no answer: it is ended.
pub const DONE: u16 = 2;

/// The answer to [`READY`].
pub const HEARD: u16 = 0;
/// The answer to whoever is nobody that runs.
pub const REFUSED: u16 = 1;

/// What the supervisor itself says to the root task, in the one call it
/// ever makes there: it is there and serves when that is answered. Word:
/// how many entries its plan has. Answer: how many starts there can have
/// been before it ([`crate::Own::starts`]) and how many counts of the
/// time counter a second has.
pub const SERVES: u16 = 1;

/// What the numbers of its `Service`s stand for in its start record: the
/// loader, the scheduler (without a badge), and from here on the
/// endpoints of the names its plan has, in the order of the entries that
/// serve them. The last two are with the owner's right.
pub const TO_LOADER: u64 = 1;
/// See [`TO_LOADER`].
pub const TO_SCHEDULER: u64 = 2;
/// See [`TO_LOADER`].
pub const NAMES_FROM: u64 = 16;
/// How many names there are endpoints for.
pub const MOST_NAMES: usize = 16;
