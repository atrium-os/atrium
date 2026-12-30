//! What a client and a store say to each other (docs/spec/columen-store.md
//! §3). Bytes are eight in a word, the first one lowest. The first word of
//! every request but [`FIND`]'s and [`LIST`]'s of the directory [`OWN`] is
//! the epoch in which its file's number was given; that of every answer but
//! [`REFUSED`] is the store's.

/// Find what has this path. Words: the epoch, the directory where the path
/// begins, its length, the path. Answer: the epoch, a file's number, and
/// what [`IS`] answers.
pub const FIND: u16 = 1;
/// What it is. Words: the epoch, the file. Answer: the epoch, the kind,
/// the size, the time of the last change in nanoseconds since 1970, and
/// [`RUNS`].
pub const IS: u16 = 2;
/// Read. Words: the epoch, the file, from which byte, how many. Answer: the
/// epoch, how many, the bytes. They may be fewer than were asked for, and
/// are none at the end alone.
pub const READ: u16 = 3;
/// As [`READ`], into the memory that the client shares with the store. One
/// word more: at which byte of that memory they begin. The answer has no
/// bytes.
pub const READ_TO: u16 = 4;
/// The names in a directory. Words: the epoch, the directory, and from
/// where on, in two words: [`BEGINNING`], or what the last answer said.
/// Answer: the epoch, from where to go on ([`END`] if there are no more),
/// how many names, and for each a byte that is its length, and the name.
pub const LIST: u16 = 5;
/// The file's number is not needed any more. Words: the epoch, the file.
/// Answer: the epoch.
pub const CLOSE: u16 = 6;
/// Begin a draft: a file that has no name yet. It is open as a file is, can
/// be read as one, and is gone when it is closed. Words: the epoch, the
/// file that it begins as, or [`OWN`] for an empty one. Answer: the epoch,
/// the draft's number.
pub const DRAFT: u16 = 7;
/// Write into a draft. Words: the epoch, the draft, at which byte, how
/// many, the bytes. Behind its end there are noughts up to them. Answer:
/// the epoch, how many were written, one at least.
pub const WRITE: u16 = 8;
/// As [`WRITE`], from the memory that the client shares with the store. In
/// place of the bytes: at which byte of that memory they begin.
pub const WRITE_FROM: u16 = 9;
/// Have a draft end here. Words: the epoch, the draft, its new size.
/// Answer: the epoch.
pub const CUT: u16 = 10;
/// Have a file of this name be what the draft is, in one step that is on
/// the disk for certain when this is answered. Words: the epoch, the draft,
/// the directory where the path begins, [`NEW`], [`ANY`] or [`SAME`], the
/// time, [`RUNS`] or nought, the path's length, the path. Answer: the epoch
/// and what [`IS`] answers. The draft goes on, as one of that file.
pub const KEEP: u16 = 11;
/// Make a directory. Words: the epoch, the directory where the path
/// begins, the time, the path's length, the path. Answer: the epoch.
pub const MAKE_DIRECTORY: u16 = 12;
/// Remove a file, a link, or a directory with nothing in it. Words and
/// answer as of [`MAKE_DIRECTORY`].
pub const REMOVE: u16 = 13;
/// Give something another name. Words: the epoch, the directory where the
/// first path begins, the same of the second, [`NEW`] or [`ANY`], the time,
/// the length of the first path, that of the second, the first path, and
/// from a new word on the second. Answer: the epoch.
pub const MOVE: u16 = 14;
/// Go on for one step with freeing what nobody needs any more. No words.
/// Answer: the epoch, and 1 if there is more to do at once, else 0.
pub const TEND: u16 = 15;

/// There may be nothing of the new name yet.
pub const NEW: u64 = 0;
/// A file of that name is replaced, if there is one.
pub const ANY: u64 = 1;
/// There has to be one, with the content that the draft began with.
pub const SAME: u64 = 2;

/// The number of the client's own directory, which is always open.
pub const OWN: u64 = 0;

/// Where a directory begins, for [`LIST`].
pub const BEGINNING: [u64; 2] = [0, 0];
/// And where it has ended.
pub const END: [u64; 2] = [u64::MAX, u64::MAX];

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, or not for whoever asks.
pub const REFUSED: u16 = 1;
/// There is nothing of that name.
pub const NOTHING: u16 = 2;
/// What was named is not of the kind that this can be done with: something
/// on the way is no directory, or a directory is no file.
pub const NOT_THAT: u16 = 3;
/// The client has as many files open as it may.
pub const FULL: u16 = 4;
/// The store was started again since the number was given.
pub const STALE: u16 = 5;
/// What is on the disk is not what a file system leaves there.
pub const DAMAGED: u16 = 6;
/// The disk could not do it.
pub const FAILED: u16 = 7;
/// It would have needed more of the disk's time than one call, or one
/// client, may have. Later, or in smaller pieces, it may be done.
pub const TOO_MUCH: u16 = 8;

/// There is no room on the disk.
pub const NO_ROOM: u16 = 9;
/// This can't be changed here: by what it is, by what the disk is, or by
/// what has become of it.
pub const READ_ONLY: u16 = 10;
/// It is not done yet, but went on: the same is to be asked again.
pub const LATER: u16 = 11;
/// The name is there already.
pub const THERE: u16 = 12;
/// The file is not any more what the draft began with.
pub const CHANGED: u16 = 13;
/// The directory has names in it.
pub const NOT_EMPTY: u16 = 14;

/// The right in a badge to read.
pub const MAY_READ: u32 = 1;
/// And to change what is in the client's own directory.
pub const MAY_WRITE: u32 = 2;
/// To have the store free what nobody needs any more, and nothing else.
pub const MAY_TEND: u32 = 4;
/// The bits of a badge's rights that say which place of the store's table
/// is the client's own directory.
const PLACE_AT: u32 = 8;
const PLACE_BITS: u32 = 8;

/// The rights of a client that may read, whose directory is this place.
/// Nothing if there is no such place in any store.
#[must_use]
pub fn reads(place: usize) -> Option<u32> {
    let place = u8::try_from(place).ok()?;
    Some(MAY_READ | u32::from(place) << PLACE_AT)
}

/// The same, of one that may write too.
#[must_use]
pub fn writes(place: usize) -> Option<u32> {
    reads(place).map(|rights| rights | MAY_WRITE)
}

/// The place in these rights.
#[must_use]
pub fn place(rights: u32) -> usize {
    let place = rights >> PLACE_AT & ((1 << PLACE_BITS) - 1);
    usize::try_from(place).unwrap_or(usize::MAX)
}

/// Kinds of [`IS`].
pub const FILE: u64 = 1;
/// See [`FILE`].
pub const DIRECTORY: u64 = 2;
/// Its bytes are the path that it stands for. No store follows it.
pub const LINK: u64 = 3;
/// Something of a file system's own that has no bytes here.
pub const OTHER: u64 = 4;

/// Of [`IS`]: the file system says that it is a program.
pub const RUNS: u64 = 1;

/// The most words of a request, and of an answer.
pub const ROOM: usize = 240;
/// The most bytes that an answer to [`READ`] has room for.
pub const MOST_BYTES: usize = (ROOM - 2) * 8;
/// And a [`WRITE`].
pub const MOST_WRITTEN: usize = (ROOM - 4) * 8;
/// The most bytes of names, with their lengths, in an answer to [`LIST`].
pub const MOST_NAMES: usize = (ROOM - 4) * 8;
/// The longest name.
pub const MOST_NAME: usize = 255;
/// The longest path, and the most names in one.
pub const MOST_PATH: usize = 1024;
/// See [`MOST_PATH`].
pub const MOST_DEEP: usize = 32;

// Widening: there is no `From` in a `const`.
#[allow(clippy::as_conversions)]
const _: () = assert!(ROOM <= columen_abi::MAX_MESSAGE_WORDS as usize);
