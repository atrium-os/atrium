//! What the scheduler is asked, and what it answers: the labels of
//! its messages (docs/spec/columen-scheduler.md §5).
//!
//! Who asks is told by the badge of the endpoint capability alone,
//! which says as well what that one may ask for ([`crate::Asker`]).
//! An asker names its times with numbers of its own choice: another
//! asker's with the same number is another. So an asker always knows
//! what to end, also when it did not hear an answer.
//!
//! Whoever calls through the endpoint itself, without a badge, can make
//! an asker of any kind. So it may do what is for no asker: take a time
//! of the class [`crate::Class::Reserve`] and end it, and [`LEAVE`].

/// Time for a thread. Words: its number, a class
/// ([`crate::Class`]), the budget and the period in counts of the
/// time counter, and a core or [`ANY`]. Answer: the core, whether
/// there is a promise (1 or 0, and never one yet), and with it a copy
/// of the `SchedContext`, which its holder can bind and lend. An asker
/// has one of the class [`crate::Class::Front`] on a core at most.
pub const ASK: u16 = 1;
/// Other words for it, in its class and on its core. Words: the
/// number, the budget and the period. Answer: whether there is a
/// promise. Until the old period has gone by both count, since what
/// the thread used of the old budget is not taken from the new one.
pub const CHANGE: u16 = 2;
/// Take it back, from whatever thread has it. Word: the number.
/// Answer: how much is left at least; to be called again until it is
/// nought. Then the number can be used again. What it had of a core
/// is free for others when its period has gone by.
pub const END: u16 = 3;
/// What there is on one core. Word: the core. Answer: the parts of
/// it in 100 that are the asker's for deadlines, the parts free for
/// deadlines, how many times the asker has on all cores, how many
/// more there can be in all, how many cores there are, and how many
/// slices of shared times the kernel did not take since the start.
pub const STATE: u16 = 4;
/// Which asker is in front, so that its times of the class
/// [`crate::Class::Front`] are above the shared ones for a moment after
/// each wait, and nobody else's are. Only for whoever's badge says so
/// ([`crate::Asker::chooser`]). Word: the asker's badge, or nought for
/// nobody. Answer: 1 if it is so, and 0 if it will be: the one before
/// is no more in front, and this one is when a period has gone by. Of
/// several within that time the last counts.
pub const FRONT: u16 = 5;

/// End all times of an asker that is gone, whatever numbers it gave
/// them. Word: its badge, or nought for the reserves of whoever asks.
/// Answer: how much is left at least; to be called again until it is
/// nought. Only for whoever calls without a badge ([`crate::Asker`]).
/// The asker's ways to the scheduler are gone before, or it could ask
/// for another meanwhile.
///
/// With two words: of all askers with a number from the first to the
/// second, for whoever starts cells after one that did not come to say
/// which it had started.
pub const LEAVE: u16 = 6;

/// What the scheduler says to whoever started it, once, in a call: it
/// is there and serves when that is answered. Word: how many times
/// there can be.
pub const READY: u16 = 1;

/// Whatever core has the most room.
pub const ANY: u64 = u64::MAX;

/// The answer: done, with the words above.
pub const DONE: u16 = 0;
/// The answer to what is no call, or not one to make: a number that
/// is out of range, a class the asker has no right to, a time that is
/// not there or is there already. Nothing changed.
pub const REFUSED: u16 = 1;
/// The answer when there is not enough of a core left, or the asker
/// has all it may have. Nothing changed. It may fit later.
pub const LIMIT: u16 = 2;
/// The answer when something failed that must not fail. Word: why, as
/// [`columen_rt::Error::word`] has it. The time can only be ended
/// now.
pub const FAILED: u16 = 3;
