//! What the loader is asked, and what it answers: the labels of its
//! messages (docs/spec/columen-loader.md §4, §10).
//!
//! Who asks is told by the badge of the endpoint capability alone,
//! which is not nought. An asker names its cells with numbers of its
//! own choice: another asker's cell with the same number is another
//! cell. So an asker always knows what to end, also when it did not
//! hear an answer.

/// A new cell. Words: its number, how many bytes its file has, the
/// limit of its account in chunks of the memory manager's, the slots
/// of its CNode and the bytes of its stack, each as a power of two,
/// and whether it gets a way to its account (1 or 0); and the hash its
/// file must have, in four words, the first byte the lowest. With one that
/// is not on the list the answer is [`NOT_ALLOWED`], and there is no cell.
/// Answer: the
/// numbers of the two accounts with the memory manager that it is
/// made from, its own and that of its file's copy, for whoever has a
/// way there that reaches every account: to end the cell when the
/// loader is gone.
pub const BEGIN: u16 = 1;
/// The next part of its file. Words: the cell, how many bytes went
/// before, and the bytes, eight to a word with the first the lowest,
/// at most [`MOST_PART`] words of them; what the last word has beyond
/// the file's end is not looked at. Answer: how many bytes are still
/// to come. With the last part the file is looked up.
pub const FILE: u16 = 2;
/// Something for the cell to start with. Words: the cell, what it is
/// for ([`columen_rt::record::Given`]), and the number that is to go
/// with it in the start record. With a capability to an endpoint or a
/// notification for `Serves` and `Service`, to a frame for `Shared`, and to
/// a notification for `Rings` and, once, `Listens`, which the cell's thread
/// is bound to (so that the cell needs no capability to its thread):
/// that it is one is for whoever gives it to see to. With none for `Memory`,
/// which is a chunk of the cell's own account, whatever the number; for
/// `Space`, its own address space: not for a cell that has a way to
/// its account, whose space is the memory manager's to map in; and for
/// `Secret`, which is the number.
pub const GIVE: u16 = 3;
/// Start it. Words: the cell, and whether its time is only a reserve
/// (1 or 0). With two capabilities: a `SchedContext` that is
/// configured, and the endpoint that the cell calls its parent
/// through and that hears of its faults. Answer: how much is left to
/// do at least; [`STEP`] does it.
pub const START: u16 = 4;
/// Go on with that. Word: the cell. Answer: how much is left at
/// least, nought when it runs.
pub const STEP: u16 = 5;
/// End the cell, whatever it is doing. Word: the cell. Answer: how
/// much is left at least; to be called again until it is nought.
/// Then its number can be used again. Nought too for a cell that is not
/// there: whoever did not hear the last answer asks once more.
pub const END: u16 = 6;
/// What there is. Answer: how many cells the asker has, how many more
/// there can be in all, and how many of the asker's failed or are
/// being ended.
pub const STATE: u16 = 7;
/// Other time for a cell that runs, in place of what it has or had: a
/// reserve if that was one, or as a second word says (1 or 0). A reserve
/// goes beside a time to run on: a server starts on one, and has only
/// the reserve once whoever gave it that time has ended it.
/// Word: the cell. With one capability, as the
/// first of [`START`]. The cell runs on whatever the answer is, but
/// after [`FAILED`] it may have no time: this can be asked again. It
/// fails while the cell still has a time that the loader's capability to
/// was revoked: whoever has that one unbinds it first.
pub const RETIME: u16 = 8;

/// At whose work a cell is that runs, which is for one that stopped:
/// what the kernel says of its thread. Word: the cell. Answer: the badge
/// of the call it took last (nought for none), the number of whoever that
/// was for in the first place, by the time it ran on, and 1 if the call
/// was answered already.
pub const AT_WORK: u16 = 9;

/// The badge of whoever started the loader, which alone may ask for
/// [`OPEN`].
pub const ABOVE: u64 = 1;
/// A way into a cell of another asker's that does not run yet, to put
/// something there that no asker is to have in its hands. Words: the
/// asker, the cell, the number of its account as [`BEGIN`] told it, what
/// is to be put there ([`columen_rt::record::Given`]), and the hash of its
/// file in four words, the first byte the lowest. Refused unless that
/// very cell has all of that very file. Answer: the slot, which the start
/// record names from now on, and with it a capability to the cell's CNode,
/// to be written to. The same slot when it is asked for again.
pub const OPEN: u16 = 10;

/// The most words of a file in one message.
pub const MOST_PART: usize = columen_rt::buffer::MOST_WORDS + 6 - 2;

/// What the loader says to whoever started it, once, in a call: it is
/// there and serves when that is answered. Word: for how many cells
/// it has room.
pub const READY: u16 = 1;

/// The answer: done, with the words above.
pub const DONE: u16 = 0;
/// The answer to what is no call, or not one to make now: a number
/// that is out of range, a cell that is not there, a part of the file
/// that is not the next, no room for another cell. Nothing changed,
/// but for what every call does first: a cell of the asker's that
/// failed, and is not the one it names, is ended by a step.
pub const REFUSED: u16 = 1;
/// The answer when the cell's limit, or what the memory manager has,
/// is not enough. The cell can only be ended now.
pub const LIMIT: u16 = 2;
/// The answer to [`BEGIN`] with a hash that is not on the list; or to the
/// last part of a file that has not the hash which was named there, or has
/// it and is no program: then the cell can only be ended.
pub const NOT_ALLOWED: u16 = 3;
/// The answer when something failed that must not fail. Word: why, as
/// [`columen_rt::Error::word`] has it. The cell can only be ended
/// now, if it did not run yet.
pub const FAILED: u16 = 4;
