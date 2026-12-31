//! A program in an ELF file, read as any input from outside: the
//! kernel's image by its loader, the first cell's by the kernel, every
//! other cell's by the loader cell.
//!
//! Whoever loads one takes only what this crate hands it: for each
//! segment where it goes, how many bytes come from the file and how
//! many are zero, and what may be done there. An image that asks for
//! more is refused whole: a segment that is writable and executable,
//! one outside the room given for the image,
//! one that is no whole number of pages from its neighbours, two that
//! overlap, an entry point outside executable bytes.
//!
//! Layout: System V ABI, ELF-64 object file format, version 1.5.
//!
//! Nothing is allocated, and the crate depends on no other: a cell that
//! reads files strangers wrote has nothing of the kernel's in it for
//! that.
#![no_std]

/// The size of a page: every segment begins at a multiple of it.
pub const PAGE: u64 = 1 << 12;

/// What may be done through a page of an image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Use {
    /// Read.
    Read,
    /// Read and written.
    Write,
    /// Read and executed.
    Run,
}

/// The machine an image is for, as the file's header numbers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Machine {
    /// x86-64.
    X86_64,
    /// arm64.
    Aarch64,
}

impl Machine {
    const fn number(self) -> u16 {
        match self {
            Machine::X86_64 => 62,
            Machine::Aarch64 => 183,
        }
    }
}

/// Why an image is refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// Not an ELF file for the 64-bit little-endian machine asked for
    /// that is linked to run at fixed addresses.
    NotOurs,
    /// A header or a table runs beyond the file.
    Truncated,
    /// More segments than [`MAX_SEGMENTS`].
    TooMany,
    /// The segment with this number is not as it must be.
    BadSegment(usize),
    /// The entry point is not in a segment that is executed.
    BadEntry,
}

/// The most segments an image may have.
pub const MAX_SEGMENTS: usize = 8;

/// One part of the image to put into memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Segment {
    /// The address it is linked for: a multiple of the page size.
    pub at: u64,
    /// Where its bytes begin in the file.
    pub offset: usize,
    /// How many bytes come from the file.
    pub filled: usize,
    /// How many bytes it has in memory; those beyond `filled` are
    /// zero.
    pub bytes: u64,
    /// What may be done there.
    pub to: Use,
}

impl Segment {
    /// How many pages it takes.
    #[must_use]
    pub const fn pages(&self) -> u64 {
        self.bytes.saturating_add(PAGE.saturating_sub(1)) / PAGE
    }
}

/// An image that may be loaded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Image {
    /// Where execution begins.
    pub entry: u64,
    segments: [Option<Segment>; MAX_SEGMENTS],
}

/// The bytes of a file, wherever they are: a slice in a loader,
/// physical memory read word by word in the kernel.
pub trait File {
    /// How many bytes it has.
    fn bytes(&self) -> usize;
    /// Fill `into` with the bytes from `at` on, or do nothing and
    /// say so if any of them is beyond the file.
    fn read(&self, at: usize, into: &mut [u8]) -> Option<()>;
}

impl File for [u8] {
    fn bytes(&self) -> usize {
        self.len()
    }
    fn read(&self, at: usize, into: &mut [u8]) -> Option<()> {
        let end = at.checked_add(into.len())?;
        into.copy_from_slice(self.get(at..end)?);
        Some(())
    }
}

fn bytes<const N: usize, F: File + ?Sized>(file: &F, at: usize) -> Result<[u8; N], Error> {
    let mut found = [0u8; N];
    let end = at.checked_add(N).ok_or(Error::Truncated)?;
    if end > file.bytes() {
        return Err(Error::Truncated);
    }
    file.read(at, &mut found).ok_or(Error::Truncated)?;
    Ok(found)
}

fn u16_at<F: File + ?Sized>(file: &F, at: usize) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(bytes(file, at)?))
}

fn u32_at<F: File + ?Sized>(file: &F, at: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(bytes(file, at)?))
}

fn u64_at<F: File + ?Sized>(file: &F, at: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(bytes(file, at)?))
}

const LOAD: u32 = 1;
const EXECUTE: u32 = 1;
const WRITE: u32 = 2;
const READ: u32 = 4;

impl Image {
    /// Read an image for x86-64 whose every segment must lie from
    /// `low` up to `high` ([`Image::read_for`]).
    ///
    /// # Errors
    /// Every [`Error`]; nothing of the image is then to be used.
    pub fn read_within<F: File + ?Sized>(file: &F, low: u64, high: u64) -> Result<Image, Error> {
        Image::read_for(Machine::X86_64, file, low, high)
    }

    /// Read an image for `machine` whose every segment must lie from
    /// `low` up to `high`.
    ///
    /// # Errors
    /// Every [`Error`]; nothing of the image is then to be used.
    pub fn read_for<F: File + ?Sized>(
        machine: Machine,
        file: &F,
        low: u64,
        high: u64,
    ) -> Result<Image, Error> {
        // The magic number, 64-bit, little-endian, version 1.
        if bytes::<7, F>(file, 0)? != [0x7f, b'E', b'L', b'F', 2, 1, 1] {
            return Err(Error::NotOurs);
        }
        // An executable at fixed addresses, for that machine.
        if u16_at(file, 16)? != 2 || u16_at(file, 18)? != machine.number() {
            return Err(Error::NotOurs);
        }
        let entry = u64_at(file, 24)?;
        let table = usize::try_from(u64_at(file, 32)?).map_err(|_| Error::Truncated)?;
        let size = usize::from(u16_at(file, 54)?);
        let count = usize::from(u16_at(file, 56)?);
        if size < 56 {
            return Err(Error::NotOurs);
        }
        let mut segments: [Option<Segment>; MAX_SEGMENTS] = [None; MAX_SEGMENTS];
        let mut found = 0usize;
        for n in 0..count {
            let at = n
                .checked_mul(size)
                .and_then(|o| o.checked_add(table))
                .ok_or(Error::Truncated)?;
            if u32_at(file, at)? != LOAD {
                // Whatever else is described must still be in the file.
                bytes::<56, F>(file, at)?;
                continue;
            }
            let flags = u32_at(file, at.saturating_add(4))?;
            let offset = u64_at(file, at.saturating_add(8))?;
            let virt = u64_at(file, at.saturating_add(16))?;
            let filled = u64_at(file, at.saturating_add(32))?;
            let in_memory = u64_at(file, at.saturating_add(40))?;
            let bad = Error::BadSegment(n);
            if in_memory == 0 {
                continue;
            }
            let to = match (flags & READ != 0, flags & WRITE != 0, flags & EXECUTE != 0) {
                (_, true, true) => return Err(bad),
                (_, false, true) => Use::Run,
                (_, true, false) => Use::Write,
                (true, false, false) => Use::Read,
                (false, false, false) => return Err(bad),
            };
            let end = virt.checked_add(in_memory).ok_or(bad)?;
            let offset = usize::try_from(offset).map_err(|_| bad)?;
            let filled = usize::try_from(filled).map_err(|_| bad)?;
            let file_end = offset.checked_add(filled).ok_or(bad)?;
            if !virt.is_multiple_of(PAGE)
                || virt < low
                || end > high
                || u64::try_from(filled).map_err(|_| bad)? > in_memory
                || file_end > file.bytes()
            {
                return Err(bad);
            }
            let new = Segment {
                at: virt,
                offset,
                filled,
                bytes: in_memory,
                to,
            };
            // No page is in two segments.
            let new_end = virt.saturating_add(new.pages().saturating_mul(PAGE));
            for old in segments.iter().flatten() {
                let old_end = old.at.saturating_add(old.pages().saturating_mul(PAGE));
                if virt < old_end && old.at < new_end {
                    return Err(bad);
                }
            }
            *segments.get_mut(found).ok_or(Error::TooMany)? = Some(new);
            found = found.saturating_add(1);
        }
        let image = Image { entry, segments };
        let runs = image.segments().any(|s| {
            s.to == Use::Run
                && entry >= s.at
                && entry
                    .checked_sub(s.at)
                    .and_then(|o| usize::try_from(o).ok())
                    .is_some_and(|o| o < s.filled)
        });
        if !runs {
            return Err(Error::BadEntry);
        }
        Ok(image)
    }

    /// The segments, in the order of the file.
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.segments.iter().flatten().copied()
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// The room for an image in these tests: a gigabyte in the upper
    /// half, as the kernel's.
    const IMAGE: u64 = 0xffff_ffff_8000_0000;
    const IMAGE_END: u64 = IMAGE + (1 << 30);

    fn read(file: &[u8]) -> Result<Image, Error> {
        Image::read_within(file, IMAGE, IMAGE_END)
    }

    /// (type, flags, offset, address, bytes in the file, in memory)
    type Header = (u32, u32, u64, u64, u64, u64);

    fn file(entry: u64, headers: &[Header], len: usize) -> Vec<u8> {
        let mut f = vec![0u8; len.max(64 + 56 * headers.len())];
        f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        f[16..18].copy_from_slice(&2u16.to_le_bytes());
        f[18..20].copy_from_slice(&62u16.to_le_bytes());
        f[24..32].copy_from_slice(&entry.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&(headers.len() as u16).to_le_bytes());
        for (n, h) in headers.iter().enumerate() {
            let at = 64 + 56 * n;
            f[at..at + 4].copy_from_slice(&h.0.to_le_bytes());
            f[at + 4..at + 8].copy_from_slice(&h.1.to_le_bytes());
            f[at + 8..at + 16].copy_from_slice(&h.2.to_le_bytes());
            f[at + 16..at + 24].copy_from_slice(&h.3.to_le_bytes());
            f[at + 32..at + 40].copy_from_slice(&h.4.to_le_bytes());
            f[at + 40..at + 48].copy_from_slice(&h.5.to_le_bytes());
        }
        f
    }

    const CODE: Header = (1, 5, 0x1000, IMAGE, 0x800, 0x800);
    const TEXT: Header = (1, 4, 0x2000, IMAGE + 0x1000, 0x100, 0x100);
    const DATA: Header = (1, 6, 0x3000, IMAGE + 0x2000, 0x10, 0x3000);

    fn good() -> Vec<u8> {
        file(
            IMAGE + 0x40,
            &[CODE, TEXT, (4, 4, 0, 0, 0, 0), DATA],
            0x4000,
        )
    }

    #[test]
    fn an_image_is_its_segments_and_where_it_begins() {
        let image = read(&good()).unwrap();
        assert_eq!(image.entry, IMAGE + 0x40);
        let s: Vec<Segment> = image.segments().collect();
        assert_eq!(s.len(), 3);
        assert_eq!(
            s[0],
            Segment {
                at: IMAGE,
                offset: 0x1000,
                filled: 0x800,
                bytes: 0x800,
                to: Use::Run
            }
        );
        assert_eq!((s[1].to, s[2].to), (Use::Read, Use::Write));
        assert_eq!((s[0].pages(), s[2].pages()), (1, 3));
        assert_eq!((s[2].filled, s[2].bytes), (0x10, 0x3000));
    }

    fn refused(entry: u64, headers: &[Header]) -> Error {
        read(&file(entry, headers, 0x4000)).unwrap_err()
    }

    #[test]
    fn a_segment_that_is_not_as_the_kernel_must_be_refuses_the_image() {
        let e = IMAGE + 0x40;
        let with = |h: Header| refused(e, &[CODE, h]);
        let at = IMAGE + 0x2000;
        // Writable and executable; no rights at all.
        assert_eq!(with((1, 7, 0x3000, at, 8, 8)), Error::BadSegment(1));
        assert_eq!(with((1, 3, 0x3000, at, 8, 8)), Error::BadSegment(1));
        assert_eq!(with((1, 0, 0x3000, at, 8, 8)), Error::BadSegment(1));
        // Not at a page; below the room for the image, above it, and
        // across its end; an end no number can say.
        assert_eq!(with((1, 4, 0x3000, at + 8, 8, 8)), Error::BadSegment(1));
        assert_eq!(with((1, 4, 0x3000, 0x40_0000, 8, 8)), Error::BadSegment(1));
        assert_eq!(
            with((1, 4, 0x3000, IMAGE - 0x1000, 8, 8)),
            Error::BadSegment(1)
        );
        assert_eq!(with((1, 4, 0x3000, IMAGE_END, 8, 8)), Error::BadSegment(1));
        let last = IMAGE_END - 0x1000;
        assert_eq!(with((1, 4, 0x3000, last, 8, 0x1001)), Error::BadSegment(1));
        assert_eq!(with((1, 4, 0x3000, at, 8, u64::MAX)), Error::BadSegment(1));
        assert!(read(&file(e, &[CODE, (1, 4, 0x3000, last, 8, 0x1000)], 0x4000)).is_ok());
        // More from the file than it has in memory, or than the file
        // has.
        assert_eq!(with((1, 4, 0x3000, at, 9, 8)), Error::BadSegment(1));
        assert_eq!(with((1, 4, 0x3ff9, at, 8, 8)), Error::BadSegment(1));
        assert_eq!(with((1, 4, u64::MAX, at, 8, 8)), Error::BadSegment(1));
        assert!(read(&file(e, &[CODE, (1, 4, 0x3ff8, at, 8, 8)], 0x4000)).is_ok());
        // A page in two segments, by a whole segment or by the rest
        // of its last page.
        assert_eq!(with((1, 4, 0x3000, IMAGE, 8, 8)), Error::BadSegment(1));
        assert_eq!(
            refused(e, &[DATA, CODE, (1, 4, 0x3000, IMAGE + 0x4000, 8, 8)]),
            Error::BadSegment(2)
        );
        // A segment of nothing is no segment.
        assert!(read(&file(e, &[CODE, (1, 7, 0, 0, 0, 0)], 0x4000)).is_ok());
    }

    #[test]
    fn the_entry_point_is_among_bytes_that_are_run() {
        assert_eq!(
            refused(IMAGE + 0x1000, &[CODE, TEXT, DATA]),
            Error::BadEntry
        );
        assert_eq!(
            refused(IMAGE + 0x2000, &[CODE, TEXT, DATA]),
            Error::BadEntry
        );
        assert_eq!(refused(IMAGE + 0x800, &[CODE, TEXT, DATA]), Error::BadEntry);
        assert_eq!(refused(IMAGE - 1, &[CODE, TEXT, DATA]), Error::BadEntry);
        assert_eq!(refused(0, &[CODE]), Error::BadEntry);
        assert_eq!(refused(IMAGE, &[TEXT, DATA]), Error::BadEntry);
        assert!(read(&file(IMAGE + 0x7ff, &[CODE], 0x4000)).is_ok());
        assert!(read(&file(IMAGE, &[CODE], 0x4000)).is_ok());
    }

    #[test]
    fn a_file_that_is_not_such_an_image_is_refused() {
        let good = good();
        assert!(read(&good).is_ok());
        // Each byte of the identification, the type and the machine.
        for at in [0, 1, 2, 3, 4, 5, 6, 16, 18] {
            let mut f = good.clone();
            f[at] ^= 0x10;
            assert_eq!(read(&f), Err(Error::NotOurs), "{at}");
        }
        let mut f = good.clone();
        f[54] = 48;
        assert_eq!(read(&f), Err(Error::NotOurs));
        // Cut anywhere in its headers.
        for len in 0..64 + 56 * 4 {
            // Refused for the header that is cut, or for the segment
            // whose bytes are then not in the file.
            assert!(
                matches!(
                    read(&good[..len]),
                    Err(Error::Truncated | Error::BadSegment(_))
                ),
                "{len}"
            );
            if len < 64 {
                assert_eq!(read(&good[..len]), Err(Error::Truncated));
            }
        }
        // A table said to be beyond the file, or beyond all numbers.
        let mut f = good.clone();
        f[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(read(&f), Err(Error::Truncated));
        let mut f = good.clone();
        f[56..58].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(read(&f), Err(Error::Truncated));
        // More segments than there is room for.
        let many: Vec<Header> = (0..9)
            .map(|i| (1, 5, 0x1000, IMAGE + i * 0x1000, 0x100, 0x100))
            .collect();
        assert_eq!(refused(IMAGE, &many), Error::TooMany);
        assert!(read(&file(IMAGE, &many[..8], 0x4000)).is_ok());
    }

    /// A file that is not a slice, and bounds of its own: the same image, and a segment is refused by the
    /// bounds given and no others.
    #[test]
    fn an_image_is_read_from_any_bytes_within_the_bounds_given() {
        struct Chunks(Vec<u8>, core::cell::Cell<usize>);
        impl File for Chunks {
            fn bytes(&self) -> usize {
                self.0.len()
            }
            fn read(&self, at: usize, into: &mut [u8]) -> Option<()> {
                self.1.set(self.1.get() + 1);
                let end = at.checked_add(into.len())?;
                into.copy_from_slice(self.0.get(at..end)?);
                Some(())
            }
        }
        const LOW: u64 = 0x20_0000;
        let headers = [
            (1, 5, 0x1000, LOW, 0x800, 0x800),
            (1, 6, 0x3000, LOW + 0x2000, 0x10, 0x3000),
        ];
        let bytes = file(LOW + 0x40, &headers, 0x4000);
        let chunks = Chunks(bytes.clone(), core::cell::Cell::new(0));
        let high = LOW + 0x5000;
        let image = Image::read_within(&chunks, LOW, high).unwrap();
        assert!(chunks.1.get() > 0);
        assert_eq!(Some(image), Image::read_within(&bytes[..], LOW, high).ok());
        assert_eq!(image.entry, LOW + 0x40);
        assert_eq!(image.segments().count(), 2);
        // The other tests' bounds refuse it, and so do bounds that
        // begin a page later or end a byte earlier.
        assert_eq!(read(&bytes), Err(Error::BadSegment(0)));
        assert_eq!(
            Image::read_within(&chunks, LOW + 0x1000, high),
            Err(Error::BadSegment(0))
        );
        assert_eq!(
            Image::read_within(&chunks, LOW, high - 1),
            Err(Error::BadSegment(1))
        );
        // A file that says it is shorter than a header it describes.
        let short = Chunks(bytes[..0x60].to_vec(), core::cell::Cell::new(0));
        assert_eq!(Image::read_within(&short, LOW, high), Err(Error::Truncated));
        // A source that refuses a read inside its length.
        struct Broken(Vec<u8>);
        impl File for Broken {
            fn bytes(&self) -> usize {
                self.0.len()
            }
            fn read(&self, at: usize, into: &mut [u8]) -> Option<()> {
                if at >= 0x40 {
                    return None;
                }
                into.copy_from_slice(self.0.get(at..at + into.len())?);
                Some(())
            }
        }
        assert_eq!(
            Image::read_within(&Broken(bytes), LOW, high),
            Err(Error::Truncated)
        );
    }
}
