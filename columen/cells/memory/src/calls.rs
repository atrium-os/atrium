//! What the memory manager is asked, and what it answers: the labels
//! of its messages (docs/spec/columen-memory-manager.md §4, §11).
//!
//! Who asks is told by the badge of the endpoint capability alone. A
//! badge with [`OPENER`] set is an opener's, any other but nought an
//! account's number. Nothing in a message can say otherwise.

/// Set in the badge of a capability that may open accounts.
pub const OPENER: u64 = 1 << 63;
/// The badge of the opener that reaches every account and not only
/// those it opened: the root task's, for what an opener that is gone
/// left.
pub const MASTER: u64 = OPENER | 1;

/// An opener: open an account. Word: its limit, in chunks. Answer:
/// its number and a chunk's size as a power of two, with a capability
/// for the cell to call with.
pub const OPEN: u16 = 1;
/// An opener: the address space an account's pages go into. Word: the
/// account; with a copy of the capability to the address space.
pub const SPACE: u16 = 2;
/// An opener: a chunk for the cell's own objects. Word: the account.
/// Answer: a chunk's size as a power of two, with the owner's
/// capability to the chunk, which is untyped memory.
pub const ALLOW: u16 = 3;
/// An opener: end an account. Word: the account. Answer: how many
/// steps are left at least; to be called again until it is nought.
pub const CLOSE: u16 = 4;
/// An opener: what there is. Answer: chunks in all, chunks in no
/// account, chunks promised to accounts, a chunk's size as a power of
/// two; then chunks lost and chunks stuck, which must be nought
/// ([`crate::State`]).
pub const STATE: u16 = 5;

/// A cell: memory. Word: how many pages, from 1 to [`MOST_PAGES`].
/// Answer: the address and how many pages are there, which can be
/// fewer: they are mapped to be read and written, and nought.
pub const GET: u16 = 16;
/// A cell: give back what one [`GET`] gave. Word: its address.
pub const LET_GO: u16 = 17;
/// A cell: its own account. Answer: chunks held, the limit, a chunk's
/// size as a power of two.
pub const HELD: u16 = 18;

/// The most pages one [`GET`] is for.
pub const MOST_PAGES: u64 = 256;

/// The answer: done, with the words above.
pub const DONE: u16 = 0;
/// The answer to what is no call of the caller's: the label, a number
/// that is out of range, an account that is not there or not the
/// caller's. It says no more.
pub const REFUSED: u16 = 1;
/// The answer when the account's limit, or for [`OPEN`] what is left
/// unpromised in the machine, is not enough.
pub const LIMIT: u16 = 2;
/// The answer when it can be done and not yet: to be asked again.
pub const LATER: u16 = 3;
/// The answer when the kernel refused what must not be refused. Word:
/// its error, or nought for one of the runtime's.
pub const FAILED: u16 = 4;

/// What the manager says to whoever started it, once, in a call: it
/// is there and serves when that is answered. Words: chunks in all,
/// and chunks there are beyond what it can look after.
pub const READY: u16 = 1;
