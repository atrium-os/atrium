//! What one of several may still cost in its turn: so much is added for each
//! turn, and who has less than the next one costs waits for the turn after.

/// What is left of the turns so far.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Credit(usize);

impl Credit {
    /// Nothing.
    pub const NONE: Credit = Credit(0);

    /// A turn begins, with this share.
    pub fn gets(&mut self, share: usize) {
        self.0 = self.0.saturating_add(share);
    }

    /// What `cost` leaves, if there is so much.
    #[must_use]
    pub fn after(self, cost: usize) -> Option<Credit> {
        self.0.checked_sub(cost).map(Credit)
    }
}
