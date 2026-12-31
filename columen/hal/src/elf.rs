//! The kernel's image as the loader finds it: `columen_elf` with the
//! kernel's room for it.

pub use columen_elf::{Error, File, Image, Machine, Segment, Use, MAX_SEGMENTS};

use crate::x86_64::paging::{IMAGE, IMAGE_END, PAGE};

const _: () = assert!(PAGE == columen_elf::PAGE);

/// Read the kernel's image: every segment in the room for it.
///
/// # Errors
/// Every [`Error`]; nothing of the image is then to be used.
pub fn kernel(file: &[u8]) -> Result<Image, Error> {
    Image::read_within(file, IMAGE, IMAGE_END)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// One segment of a page that is run, at `at`.
    fn file(at: u64) -> [u8; 128] {
        let mut f = [0u8; 128];
        f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        f[16..18].copy_from_slice(&2u16.to_le_bytes());
        f[18..20].copy_from_slice(&62u16.to_le_bytes());
        f[24..32].copy_from_slice(&at.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&1u16.to_le_bytes());
        f[64..68].copy_from_slice(&1u32.to_le_bytes());
        f[68..72].copy_from_slice(&5u32.to_le_bytes());
        f[80..88].copy_from_slice(&at.to_le_bytes());
        f[96..104].copy_from_slice(&8u64.to_le_bytes());
        f[104..112].copy_from_slice(&PAGE.to_le_bytes());
        f
    }

    #[test]
    fn the_kernels_image_is_in_the_room_for_it_and_nowhere_else() {
        let last = IMAGE_END.checked_sub(PAGE).unwrap();
        for at in [IMAGE, last] {
            assert_eq!(kernel(&file(at)).unwrap().entry, at);
        }
        for at in [IMAGE.checked_sub(PAGE).unwrap(), IMAGE_END, 0x20_0000] {
            assert_eq!(kernel(&file(at)), Err(Error::BadSegment(0)));
        }
    }
}
