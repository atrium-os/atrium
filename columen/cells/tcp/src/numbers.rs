//! TCP counts its bytes by 32 bits, which go round after 4 GiB. In here
//! everything is counted by 64, from the connection's beginning: these two
//! functions are the only ones that know better.

/// The number with which one direction of a connection begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Start(pub u32);

impl Start {
    /// What a segment has for this count. The beginning itself has nought,
    /// and the first byte one.
    #[must_use]
    pub fn number(self, count: u64) -> u32 {
        let low = u32::try_from(count & 0xffff_ffff).unwrap_or(0);
        self.0.wrapping_add(low)
    }

    /// The count that is meant by this number, of all those that it may be the
    /// one nearest to `near`. Nothing if that is before the beginning, or
    /// beyond all counts.
    #[must_use]
    pub fn count(self, number: u32, near: u64) -> Option<u64> {
        let ahead = number.wrapping_sub(self.number(near));
        near.checked_add_signed(i64::from(ahead.cast_signed()))
    }
}
