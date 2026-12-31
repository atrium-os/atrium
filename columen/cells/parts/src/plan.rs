//! Which partitions are which places, for each disk that the plan has a
//! table read of. A disk's row is the number by which its driver is known,
//! less [`TO_DISKS`].

use crate::wanted::{Want, Which};
use crate::Kind;

/// The number by which the first disk's driver is known, and the log.
pub const TO_DISKS: u32 = 16;
/// See [`TO_DISKS`].
pub const TO_LOG: u32 = 1;

/// What a partition of the usual kind has in it, as it is on the disk:
/// EBD0A0A2-B9E5-4433-87C0-68B6B72699C7.
pub const BASIC: Kind = Kind::New([
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
]);
/// What the one has from which the firmware starts a system:
/// C12A7328-F81F-11D2-BA4B-00A0C93EC93B.
pub const FIRMWARE: Kind = Kind::New([
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
]);

/// The disks.
pub const DISKS: &[&[Want]] = &[
    // The boot test's: what the firmware would start from, a stick's data,
    // one
    // that is not there, and two volumes with files.
    &[
        Want {
            place: 1,
            which: Which::First(FIRMWARE),
            writable: true,
        },
        Want {
            place: 2,
            which: Which::First(BASIC),
            writable: true,
        },
        Want {
            place: 3,
            which: Which::Unique([0xff; 16]),
            writable: true,
        },
        Want {
            place: 5,
            which: Which::Number(3),
            writable: true,
        },
        Want {
            place: 6,
            which: Which::Number(4),
            writable: true,
        },
    ],
];

/// Each place once, and each with a number that there is.
// An index beyond the end is an error of the compiler's here.
#[allow(clippy::indexing_slicing)]
const _: () = {
    let mut disk = 0;
    while disk < DISKS.len() {
        let wants = DISKS[disk];
        assert!(wants.len() <= columen_disk::areas::LAST);
        let mut said = 1u32;
        let mut n = 0;
        while n < wants.len() {
            let place = wants[n].place;
            assert!(place < 32 && said >> place & 1 == 0);
            said |= 1 << place;
            n += 1;
        }
        disk += 1;
    }
};
