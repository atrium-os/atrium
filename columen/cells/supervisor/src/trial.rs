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
/// No cell: under this number [`WRITES`], which asks for a time of its own,
/// tells what came of it.
pub const HOLDS: u32 = 6;
/// Says more lines to the log than that keeps, tries to read them, asks for
/// what [`HOLDS`] and [`LOOKS`] tell of, and is done.
pub const WRITES: u32 = 7;
/// Asks for its device, reads of it, and stays.
pub const DRIVES: u32 = 8;
/// No cell: under this number [`WRITES`], which may ask for a device and has
/// none, tells what it heard.
pub const LOOKS: u32 = 9;
/// Its device is not in the machine, or another entry's: it is never
/// started.
pub const LACKS: u32 = 10;
/// Reads and writes the disk's sectors for ever.
pub const BLOCKS: u32 = 11;
/// No cell: under this number [`BLOCKS`] tells what calls to the disk cost.
/// One that the driver answers by itself, a read of one sector and of
/// three, and a write of three, each as [`cost`].
pub const COSTS: u32 = 12;
/// Likewise, for what it shares with the disk's driver: what it found in
/// the last word there, and what reads of so many sectors into it cost
/// ([`WIDE_READS`]).
pub const WIDE: u32 = 13;
/// Reads the files on a volume for ever.
pub const READS: u32 = 14;
/// Changes files there for ever.
pub const CHANGES: u32 = 15;
/// Has the store free what nobody needs any more, for ever.
pub const TIDIES: u32 = 16;
/// Its program is in the store alone. It tells its epoch, and stays.
pub const STORED: u32 = 17;
/// The program of this one is in the store with one byte changed, which
/// would do no harm; and of another one it is not there. Neither ever runs.
pub const SPOILED: u32 = 18;
/// Has two places on the disk with partitions, and looks at both for ever;
/// and changes files on the two volumes that are in others there.
pub const PLACED: u32 = 19;
/// Has the network, and a peer at the other end of the cable.
pub const CARRIES: u32 = 20;
/// In the second part: has a lane of the network, asks for an echo now and
/// then, and tries each time what it may not. It may have the internet.
pub const QUIET: u32 = 21;
/// Has the other lane, and sends without a pause. It may also have what is
/// around here.
pub const FLOODS: u32 = 22;
/// Of the two with a lane each tells the witness more by another number:
/// its own and this.
pub const MORE_OF: u32 = 3;
/// How many there are in both.
pub const ROLES: usize = 30;
/// Of the second part too: an app with a network stack. It may have the
/// internet, what is around here, and echoes.
pub const CHATS: u32 = 26;
/// Another with the same stack, which has the internet alone.
pub const PLAIN: u32 = 27;
/// As [`CHATS`], with another stack.
pub const APART: u32 = 28;
/// Asks for names, by the cell that has the same stack as [`CHATS`]. It may
/// have the internet, and no stack itself.
pub const SEEKS: u32 = 29;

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
pub const PLACES: [Description; 2] = [at(0x40), at(0x48)];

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

/// The disk made for the test: the second of its kind, since the machine
/// starts from the first. By its place it can't be said, which is another
/// on each machine this is tried on; so whoever writes there looks first
/// whether it is that one.
pub const DISK: Description = Description::Pci {
    vendor: 0x1af4,
    device: 0x1042,
    which: 1,
};
/// The disk after that, on which is a volume of files that the script
/// (`scripts/columen-cells-volume.py`) made. One cell changes what is in
/// one directory of it.
pub const FILES_DISK: Description = Description::Pci {
    vendor: 0x1af4,
    device: 0x1042,
    which: 2,
};
/// The disk after that, which has partitions ([`parted`]).
pub const PARTED_DISK: Description = Description::Pci {
    vendor: 0x1af4,
    device: 0x1042,
    which: 3,
};
/// What is on that one. The script that makes it knows it too
/// (`scripts/columen-cells-parts.py`), and damages its first table.
pub mod parted {
    /// The first sector and how many, of the partition for the firmware and
    /// of the other one, which begins where that ends. Some of their
    /// sectors, the first and the last of each among them, have the words
    /// of [`super::sector_word`] by their numbers on the disk.
    pub const PARTS: [(u64, u64); 2] = [(2048, 69632), (71680, 16384)];
    /// From here on in each, whoever has them writes the one of each epoch
    /// of the driver.
    pub const WRITTEN: u64 = 200;
    /// Which places the two volumes with files are in: FAT32 and exFAT, on
    /// both of which the script has made what [`super::changes`] says after
    /// so many rounds.
    pub const VOLUMES: [u8; 2] = [5, 6];
    /// See [`VOLUMES`].
    pub const ROUNDS: u64 = 2;
    /// What it shares with the driver: bytes as a power of two.
    pub const SHARES: u8 = 12;
    /// Its rights by the place that it has: 1 and 2 are those above, 3 is
    /// not on the disk, and nobody says anything of 4.
    #[must_use]
    pub const fn rights(place: u8) -> u32 {
        super::DISK_READS | super::DISK_WRITES | super::place(place)
    }
}
/// The network card.
pub const CARD: Description = Description::Pci {
    vendor: 0x1af4,
    device: 0x1041,
    which: 0,
};
/// The numbers by which its driver knows the device manager and the log, and
/// the right it knows (`columen_net::calls`).
pub const NETWORKS_DEVICES: u32 = 1;
/// See [`NETWORKS_DEVICES`].
pub const NETWORKS_LOG: u32 = 2;
/// See [`NETWORKS_DEVICES`].
pub const NETWORK_ALL: u32 = 1;
/// The number by which [`CARRIES`] knows the driver.
pub const TO_NETWORK: u32 = 15;
/// What is on the cable. The peer knows it too
/// (`scripts/columen-cells-peer.py`).
pub mod network {
    /// How much is shared with the driver: bytes as a power of two.
    pub const SHARES: u8 = 16;
    /// The card's address, and the peer's.
    pub const ADDRESS: [u8; 6] = [0x02, 0x43, 0x4f, 0x4c, 0x00, 0x01];
    /// See [`ADDRESS`].
    pub const PEER: [u8; 6] = [0x02, 0x43, 0x4f, 0x4c, 0x00, 0x02];
    /// The kind of protocol that is for trials.
    pub const PROTOCOL: [u8; 2] = [0x88, 0xb5];
    /// The byte after that: what frame it is. A nought follows, and a
    /// number of eight bytes, the lowest first.
    pub const KIND: u16 = 14;
    /// To be answered by the peer, with the addresses changed about, and
    /// every bit after the number the other way.
    pub const ASK: u8 = 1;
    /// See [`ASK`].
    pub const ANSWER: u8 = 2;
    /// Of the peer's own. It also sends some of 14 bytes, which have none
    /// of this, and some that are longer than a card may bring.
    pub const OWN: u8 = 3;
    /// Where the bytes after the number begin.
    pub const FIRST: u16 = 24;

    /// The byte at `at` of the frame with this number.
    #[must_use]
    pub fn byte(number: u64, at: usize) -> u8 {
        let at = u64::try_from(at).unwrap_or(0);
        let all = number.wrapping_mul(31).wrapping_add(at.wrapping_mul(7));
        let [low, ..] = (all ^ at >> 8).to_le_bytes();
        low
    }
}
/// The numbers by which the filter knows the driver and the log, and the
/// rights that it knows (`columen_filter::calls`).
pub const FILTERS_NETWORK: u32 = 1;
/// See [`FILTERS_NETWORK`].
pub const FILTERS_LOG: u32 = 2;
/// See [`FILTERS_NETWORK`]. A lane, the uplink, the internet, and what is
/// around here.
pub const FILTERS_RIGHTS: [u32; 4] = [1, 2, 4, 8];
/// The numbers by which the uplink knows the filter and the log
/// (`columen_uplink::calls`).
pub const UPLINKS_FILTER: u32 = 1;
/// See [`UPLINKS_FILTER`].
pub const UPLINKS_LOG: u32 = 2;
/// The number by which the second part's cells know the filter.
pub const TO_FILTER: u32 = 17;
/// The numbers by which a stack knows the filter and the log, and the rights
/// that it knows (`columen_stack::calls`): to ask at all, echoes, the
/// internet, what is around here, and the servers that know names.
pub const STACKS_FILTER: u32 = 1;
/// See [`STACKS_FILTER`].
pub const STACKS_LOG: u32 = 2;
/// See [`STACKS_FILTER`].
pub const STACKS_RIGHTS: [u32; 5] = [1, 2, 4, 8, 16];
/// The numbers by which the cell for names knows its stack and the log
/// (`columen_names::calls`). Its rights are the stack's.
pub const NAMES_STACK: u32 = 1;
/// See [`NAMES_STACK`].
pub const NAMES_LOG: u32 = 2;
/// The number by which an app knows its stack.
pub const TO_STACK: u32 = 18;
/// And the cell for names.
pub const TO_NAMES: u32 = 19;
/// What the second part has on the cable: packets of IPv4 with UDP in them.
/// The peer knows it too (`scripts/columen-cells-peer.py`).
pub mod packets {
    /// How much a lane shares with the filter: bytes as a power of two.
    pub const SHARES: u8 = 16;
    /// And the filter with the driver.
    pub const CARD_SHARES: u8 = 18;
    /// And an app with its stack.
    pub const APPS_SHARE: u8 = 15;
    /// The address that the peer gives to the machine, in a network of 24
    /// bits.
    pub const OWN: [u8; 4] = [10, 67, 0, 2];
    /// The router's, who has the peer's hardware address, and answers itself.
    pub const ROUTER: [u8; 4] = [10, 67, 0, 1];
    /// Somebody else there, who has another card and answers too.
    pub const NEIGHBOUR: [u8; 4] = [10, 67, 0, 9];
    /// Nobody has this one.
    pub const NOBODY: [u8; 4] = [10, 67, 0, 8];
    /// Somebody in the internet, for whom the peer answers.
    pub const FAR: [u8; 4] = [198, 51, 100, 7];
    /// Names: the first part of each is one of these, and a number after it.
    /// The router knows all, and this is what it does with them. It has the
    /// address [`FAR`], but for the last byte, which is the number's rest by
    /// 200, and one.
    pub const GOOD: &str = "good";
    /// It is another name for one that has such an address.
    pub const OTHER: &str = "other";
    /// Before the answer comes one that is for another question.
    pub const LIES: &str = "lies";
    /// The router says that it can't help. The neighbour answers, and makes
    /// all letters small.
    pub const PASSED: &str = "passed";
    /// The router is silent, and the neighbour likewise.
    pub const SILENT: &str = "silent";
    /// It has [`NEIGHBOUR`]'s address, the machine's own, and one that is of
    /// no machine.
    pub const HOME: &str = "home";
    /// There is none.
    pub const NONE: &str = "none";
    /// Nothing comes but guesses.
    pub const GUESSED: &str = "guessed";
    /// What they all end in.
    pub const BELOW: &str = ".Example.com";
    /// The port that answers.
    pub const ECHO: u16 = 7;
    /// The port that takes everything and says nothing.
    pub const DISCARD: u16 = 9;
    /// The port at which nobody is, and the peer says so.
    pub const CLOSED: u16 = 10;
    /// The port that sends as many of the longest as the second byte says.
    pub const STREAM: u16 = 19;
    /// The first byte of what is in a packet: to be answered.
    pub const ASK: u8 = 1;
    /// The answer: every bit after the number the other way.
    pub const ANSWER: u8 = 2;
    /// This one is to reach nobody. The peer sends such ones, and the cells.
    pub const NEVER: u8 = 3;
    /// A nought follows, and a number of eight bytes, the lowest first; then
    /// come those of [`super::network::byte`], from the byte after it on.
    pub const FIRST: usize = 10;
}
/// The names there in the reader's own directory, and in which it may not
/// look.
pub mod volume {
    /// A file: its name, how many bytes it has, and which chunks of 4 KiB
    /// of it are a hole. Its `n`th eight bytes are those of
    /// [`super::sector_word`] of the file's number, which is its place in
    /// the row.
    pub type File = (&'static [u8], usize, core::ops::Range<usize>);

    /// Within its manifest, a list of chunks, a tree of chunks, and one
    /// with the largest chunk there is.
    pub const FILES: [File; 5] = [
        (b"small", 100, 0..0),
        (b"list", 40_001, 0..0),
        (b"tree", 130_000, 5..8),
        (b"large", 270_000, 0..0),
        (b"in/two/steps", 5_000, 0..0),
    ];
    /// The first is a program.
    pub const PROGRAM: usize = 0;
    /// As long as this, of which the script spoiled the chunk that begins
    /// there. Its number is the next one.
    pub const HURT: (&[u8], usize, usize) = (b"hurt", 20_000, 8192);
    /// A file with nothing in it.
    pub const EMPTY: &[u8] = b"empty";
    /// A link, and to where: out of the directory.
    pub const LINK: (&[u8], &[u8]) = (b"link", b"../secret");
    /// A directory with so many names, which are the numbers up to that.
    pub const MANY: (&[u8], u64) = (b"many", 100);
    /// When everything there was changed, in nanoseconds since 1970.
    pub const CHANGED: u64 = 1_700_000_000_000_000_000;
}
/// What whoever changes files does in its own directory, round by round,
/// and what is there after so many of them. The script knows it too.
pub mod changes {
    /// How many files there are at most, but for [`COUNT`]. A round's is
    /// the one of the rest.
    pub const FILES: u64 = 5;
    /// A file with the numbers of all rounds that are done, each in eight
    /// bytes, the lowest first. It gets one more at the end of each.
    pub const COUNT: &[u8] = b"count";
    /// Where a file is until it gets its name.
    pub const NEW: &[u8] = b"new";

    /// How many bytes the file of a round has. Its `n`th eight are those of
    /// [`super::sector_word`] of the round.
    #[must_use]
    pub const fn size(round: u64) -> u64 {
        round.wrapping_mul(37_813) % 180_000
    }
}
/// How much the reader shares with the store, and the store with the disk:
/// bytes as a power of two.
pub const FILES_SHARE: u8 = 16;
/// See [`FILES_SHARE`].
pub const FILES_DISK_SHARES: u8 = 18;
/// The numbers by which the store knows its disk and the log
/// (`columen_tessera`).
pub const FILES_TO_DISK: u32 = 1;
/// See [`FILES_TO_DISK`].
pub const FILES_LOG: u32 = 2;
/// The reader's rights there: to read, in the place of
/// [`crate::places::TRIAL`] (`columen_files::calls::reads`).
pub const FILES_READS: u32 = 1;
/// To read and write in that of [`crate::places::TRIAL_CHANGES`].
pub const FILES_CHANGES: u32 = 1 << PLACE | 3;
/// To have what nobody needs freed, and nothing else.
pub const FILES_TIDIES: u32 = 4;
/// Both, on a volume that one client alone has.
pub const FILES_ALL: u32 = FILES_CHANGES | FILES_TIDIES;
/// To read in that of [`crate::places::PROGRAMS`], for whoever brings
/// programs from there.
pub const FILES_PROGRAMS: u32 = 2 << PLACE | 1;
const PLACE: u32 = 8;

/// The numbers by which whoever brings programs knows the store and the
/// log (`columen_fetch`).
pub const FETCH_TO_STORE: u32 = 1;
/// See [`FETCH_TO_STORE`].
pub const FETCH_LOG: u32 = 2;

/// The numbers by which the disk driver knows the device manager and the
/// log, and the rights it knows (`columen_disk::calls`).
pub const DISKS_DEVICES: u32 = 1;
/// See [`DISKS_DEVICES`].
pub const DISKS_LOG: u32 = 2;
/// See [`DISKS_DEVICES`].
pub const DISK_READS: u32 = 1;
/// See [`DISKS_DEVICES`].
pub const DISK_WRITES: u32 = 2;
/// See [`DISKS_DEVICES`]. To say where places are.
pub const DISK_PLACES: u32 = 4;
/// See [`DISKS_DEVICES`]. The part of the rights that names a place.
#[must_use]
pub const fn place(number: u8) -> u32 {
    // Widening: there is no `From` in a `const`.
    #[allow(clippy::as_conversions)]
    let number = number as u32;
    number << 8
}
/// The numbers by which whoever reads the table of partitions knows that
/// disk and the log (`columen_parts::plan`).
pub const PARTS_TO_DISK: u32 = 16;
/// See [`PARTS_TO_DISK`].
pub const PARTS_LOG: u32 = 1;
/// How many sectors the disk has. Those from [`WRITTEN`] on, three of
/// them, and the last one are written once, and of those from [`EPOCHS`]
/// on the one of each epoch. Nobody writes any other, and when the machine
/// is off the script looks (`scripts/columen-cells-disk.py`).
pub const SECTORS: u64 = 2048;
/// See [`SECTORS`].
pub const WRITTEN: u64 = 100;
/// See [`SECTORS`].
pub const EPOCHS: u64 = 200;

/// How much it shares with the driver: bytes as a power of two.
pub const SHARES: u8 = 16;
/// How many sectors those reads are of. The most that there is room for is
/// the last.
pub const WIDE_READS: [u64; 3] = [3, 8, 128];
/// From here on so many are as the script made them.
pub const MADE: u64 = 300;

/// The `n`th eight bytes of a sector, the first byte lowest, as the script
/// makes them; and with every bit the other way once it is written.
#[must_use]
pub const fn sector_word(sector: u64, n: u64) -> u64 {
    (sector << 32 | n) ^ 0x434f_4c55_4d45_4e21
}

/// How many times each is done to see what it costs.
pub const COSTED: usize = 101;

/// In one word, of so many counts of the time counter each in order: the
/// middle one, and above bit 32 the least.
#[must_use]
pub fn cost(counts: &mut [u64; COSTED]) -> u64 {
    counts.sort_unstable();
    let [least, ..] = *counts;
    let middle = counts.get(COSTED / 2).copied().unwrap_or(0);
    let most = u64::from(u32::MAX);
    least.min(most) << 32 | middle.min(most)
}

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
/// See [`TO_STORE`]. To read and write.
pub const TO_DISK: u32 = 5;
/// See [`TO_STORE`]. The same, and it may only read there.
pub const TO_DISK_TO_READ: u32 = 6;
/// See [`TO_STORE`]. The same, and it may do nothing there.
pub const TO_DISK_FOR_NOTHING: u32 = 7;

/// See [`TO_STORE`]. The files.
pub const TO_FILES: u32 = 8;

/// See [`TO_STORE`]. The four places on the disk with partitions, from this
/// number on.
pub const TO_PLACES: u32 = 9;
/// See [`TO_STORE`]. The files on the FAT volume and on the exFAT one.
pub const TO_VOLUMES: [u32; 2] = [13, 14];

/// To a service. The answer: its epoch.
pub const ASK: u16 = 1;
/// To a service: that it stop. There is no answer.
pub const STOP: u16 = 2;

/// How often a cell that stops each time is started, if that is all within
/// a minute.
pub const STARTS: u64 = 6;

/// To the witness: who tells it, and four words. They are in place of
/// what that one told it before.
pub const TELL: u16 = 1;
/// To the witness. Word: who. Answer: the number of the instance that
/// told it last, how often it was told, and the four words.
pub const LOOK: u16 = 2;
