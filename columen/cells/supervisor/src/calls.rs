//! What the supervisor is told, and what it answers
//! (docs/spec/columen-supervisor.md §6). A cell calls it through the
//! way to its parent, and who it is, the badge says.

/// It is there and serves. Once. Answer: its epoch, which how manieth
/// instance of its entry it is.
pub const READY: u16 = 1;
/// It has nothing more to do. There is no answer: it is ended.
pub const DONE: u16 = 2;

/// The answer to [`READY`].
pub const HEARD: u16 = 0;
/// The answer to whoever is nobody that runs.
pub const REFUSED: u16 = 1;
