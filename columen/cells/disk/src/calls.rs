//! What a client and the disk driver say to each other
//! (docs/spec/columen-disk.md §2). Bytes are eight in a word, the first
//! one lowest.

/// The most sectors in one call.
pub const MOST_SECTORS: usize = 3;
/// The words those are.
pub const MOST_WORDS: usize = MOST_SECTORS * crate::SECTOR_WORDS;

// A client whose badge names a place (see [`place`]) has the sectors of that
// place and no others, and they begin at nought: every number below is one
// of those.

/// What disk it is. Answer: the epoch, how many sectors it has, and
/// [`READ_ONLY`]. With either right.
pub const SIZE: u16 = 1;
/// Read. Words: the first sector, how many. Answer: the epoch, the bytes.
pub const READ: u16 = 2;
/// Write. Words: the first sector, how many, the bytes. Answer: the epoch.
/// It is on the disk for certain once a [`FLUSH`] after it was answered
/// with the same epoch.
pub const WRITE: u16 = 3;
/// All that was written before, by anybody, is to be on the disk for
/// certain. Answer: the epoch. With the right to write.
pub const FLUSH: u16 = 4;

/// As [`READ`], into the memory that the client shares with the driver.
/// Words: the first sector, how many, at which byte of that memory they
/// begin, a multiple of a sector's. Answer: the epoch. As many as that
/// memory has room for. After any other answer nobody knows what is there.
///
/// An instance asks for something else first, and waits for the answer:
/// the driver may still be at work for the one before it, whose memory it
/// was.
pub const READ_TO: u16 = 5;
/// As [`WRITE`], from there, with the words of [`READ_TO`]. What is changed
/// there before the answer may or may not be written.
pub const WRITE_FROM: u16 = 6;

/// There is this place on the disk (docs/spec/columen-partitions.md §2).
/// Words: its number, 1 to [`crate::areas::LAST`], its first sector, how many,
/// 1 if it may be written, else 0, and the epoch in which this was found out.
/// None: there is no such partition. Answer: the epoch; if it is another one,
/// nothing was done. A place is said once, the same again is fine, and it
/// is forgotten when the driver ends. With the right for it.
pub const PLACE: u16 = 7;

/// Of [`SIZE`]: it can't be written.
pub const READ_ONLY: u64 = 1;

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, not for whoever asks, or not all on the disk.
/// Nothing was done.
pub const REFUSED: u16 = 1;
/// The disk could not do it. An unknown part of a write may be done.
/// Word: the epoch.
pub const FAILED: u16 = 2;

/// Nobody has said yet where the place is that the client has. It may ask
/// again after a moment.
pub const WAITS: u16 = 3;

/// The numbers by which the driver knows whoever manages the devices, and
/// the log.
pub const TO_DEVICES: u32 = 1;
/// See [`TO_DEVICES`].
pub const TO_LOG: u32 = 2;

/// The right in a badge to read.
pub const MAY_READ: u32 = 1;
/// The right to write.
pub const MAY_WRITE: u32 = 2;
/// The right to say where places are. Whoever has it has the whole disk, but
/// never writes, and reads nothing that lies in a place that was said.
pub const MAY_PLACE: u32 = 4;
/// Where the number of the client's place is among its rights. Nought is the
/// whole disk.
const PLACE_AT: u32 = 8;

/// The part of a client's rights that says which place it has.
#[must_use]
pub const fn place(number: u8) -> u32 {
    // Widening: there is no `From` in a `const`.
    #[allow(clippy::as_conversions)]
    let number = number as u32;
    number << PLACE_AT
}

/// Which place these rights name.
#[must_use]
pub const fn place_of(rights: u32) -> u32 {
    rights >> PLACE_AT
}
