//! What the supervisor is told, and what it answers
//! (docs/spec/columen-supervisor.md §6). A cell calls it through the
//! way to its parent, and who it is, the badge says.

/// It is there and serves. Once. Answer: its epoch, which is how
/// manieth instance of its entry it is, and how many counts of the time
/// counter a second has.
pub const READY: u16 = 1;
/// It has nothing more to do. There is no answer: it is ended.
pub const DONE: u16 = 2;

/// From whoever fetches files for others, and from nobody else
/// (docs/spec/columen-store-programs.md §5): what is wanted? Once, first of
/// all. Answer, as to the next two: [`WANTED`], once something is.
pub const NEXT: u16 = 3;
/// Likewise: the next part of what was wanted last, its bytes eight to a
/// word with the first the lowest: [`columen_loader::calls::MOST_PART`]
/// words, or all that are left, of which the last may have more bytes than
/// the file.
pub const PART: u16 = 4;
/// Likewise: that can't be had. Word: [`crate::fetch::NoFile`].
pub const NONE: u16 = 5;
/// The answer to those: from which byte on, how many bytes the whole file
/// has, and its hash in four words, the first byte the lowest.
pub const WANTED: u16 = 2;

/// The answer to [`READY`].
pub const HEARD: u16 = 0;
/// The answer to whoever is nobody that runs.
pub const REFUSED: u16 = 1;

/// The badge of whoever may manage: no instance ever has it, and no
/// entry of a plan gives it by itself.
pub const MANAGER: u64 = 1;

/// Which entry this is. Word: from nought on, in the plan's order.
/// Answer: how many there are, the length of its name and that name's
/// bytes, eight in a word, the first one lowest
/// ([`crate::manage::MOST_NAME`] at most).
pub const LIST: u16 = 1;
/// How an entry is. Word: which. Answer: [`crate::manage::How`], its
/// epoch, the number of its last instance, how often it failed within
/// the last minute, and since when it waits for its file from the store, or
/// nought.
pub const STATE: u16 = 2;
/// Whom the supervisor cut off from a service. Word: which, from the
/// latest on; refused behind the last. Answer: the client's and the
/// service's instance, a bit for each of the client's names that lead
/// there, who made the call and for whom it was, and when.
pub const CUT_OFFS: u16 = 3;
/// End what runs of an entry, and start it no more. Word: which. The
/// answer comes at once, and [`STATE`] says when it is so.
pub const STOP: u16 = 4;
/// Start an entry that is down, with nothing held against it. Word:
/// which. As for [`STOP`]; one that runs goes on. Its word says who runs
/// and has lost its way to this one, a bit for each entry, which it does
/// when this one is down: they have it again when they are started again.
pub const START: u16 = 5;
/// What happened of late. Word: the number of an event. Answer: the first
/// from that one on, or refused if there is none yet: its number, when,
/// the instance, and [`crate::events::What`] in three words.
pub const EVENTS: u16 = 6;
/// End an entry that runs and start it again, with nothing held against it:
/// [`STOP`] and [`START`] as one request. Word and answer as for `START`,
/// and to one that does not run or is being started it is the same. Whoever uses its name keeps its way to it and waits, as when it
/// stops by itself; between two requests it can be down, and they lose it.
pub const RESTART: u16 = 7;
/// The answer to one of these that was done. [`REFUSED`] to an entry that
/// is not there and to what is no request, and to a second that comes
/// while one waits for its turn ([`crate::manage::RATE`]).
pub const DONE_SO: u16 = 0;

/// What the supervisor itself says to the root task, once and first of
/// all: it is there and serves when that is answered. Word:
/// how many entries its plan has. Answer: how many starts there can have
/// been before it ([`crate::Own::starts`]), how many counts of the
/// time counter a second has, and the two halves of a secret that no cell
/// of the plan is told ([`crate::Own::secret`]).
pub const SERVES: u16 = 1;

/// To the root task: that this cell of the supervisor's have the device
/// box, and nobody else any more. Words: its number with the loader, and
/// the number of its account as the loader told it. Refused unless its
/// file is the device manager's and it does not run yet.
pub const GIVE_BOX: u16 = 2;
/// To the root task: that nobody have the box. Answered when nothing is
/// left that was made of what is in it.
pub const TAKE_BOX: u16 = 3;
/// The root task's answer to these two: done.
pub const BOX_DONE: u16 = 0;
/// Or not.
pub const BOX_REFUSED: u16 = 1;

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
