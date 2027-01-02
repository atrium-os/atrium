//! Which bytes are there, if not all: what came too early, and what the other
//! end says that it has.

/// From the first count to the one after the last.
pub type Piece = (u64, u64);

/// Up to `N` pieces, in their order, none empty, and none that touches the
/// next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pieces<const N: usize> {
    all: [Piece; N],
    count: usize,
}

/// There are as many pieces as may be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Full;

impl<const N: usize> Pieces<N> {
    /// Nothing.
    pub const NONE: Pieces<N> = Pieces {
        all: [(0, 0); N],
        count: 0,
    };

    /// Each of them.
    #[must_use]
    pub fn all(&self) -> &[Piece] {
        self.all.get(..self.count).unwrap_or(&[])
    }

    /// The one that has this count.
    #[must_use]
    pub fn with(&self, count: u64) -> Option<Piece> {
        let mut all = self.all().iter();
        all.find(|(from, end)| (*from..*end).contains(&count))
            .copied()
    }

    /// The first part of this one that isn't there.
    #[must_use]
    pub fn lacks(&self, (from, end): Piece) -> Option<Piece> {
        let from = self.with(from).map_or(from, |(_, end)| end);
        let next = self.all().iter().map(|(next, _)| *next);
        let end = next
            .filter(|next| *next > from)
            .min()
            .map_or(end, |n| n.min(end));
        (from < end).then_some((from, end))
    }

    /// This one is there too. Those that it touches become one with it. How
    /// many of its counts are new.
    ///
    /// # Errors
    /// It would be one too many. Nothing has changed.
    pub fn put(&mut self, (from, end): Piece) -> Result<u64, Full> {
        if from >= end {
            return Ok(0);
        }
        let touches = |piece: &Piece| piece.0 <= end && from <= piece.1;
        let mut new = Pieces::<N>::NONE;
        let (mut one, mut had) = ((from, end), 0u64);
        // Those before it, it, and those after it.
        for piece in self.all().iter().filter(|piece| piece.1 < from) {
            new.push(*piece)?;
        }
        for piece in self.all().iter().filter(|piece| touches(piece)) {
            one = (one.0.min(piece.0), one.1.max(piece.1));
            let both = piece.1.min(end).saturating_sub(piece.0.max(from));
            had = had.saturating_add(both);
        }
        new.push(one)?;
        for piece in self.all().iter().filter(|piece| piece.0 > end) {
            new.push(*piece)?;
        }
        *self = new;
        Ok(end.saturating_sub(from).saturating_sub(had))
    }

    fn push(&mut self, piece: Piece) -> Result<(), Full> {
        *self.all.get_mut(self.count).ok_or(Full)? = piece;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    /// All before this count is of no interest any more. If a piece goes on
    /// from there, up to where: that one goes too.
    pub fn up_to(&mut self, count: u64) -> u64 {
        let reached = self.all().iter().find(|piece| piece.1 >= count);
        let reached = reached.filter(|piece| piece.0 <= count);
        let reached = reached.map_or(count, |piece| piece.1);
        let mut new = Pieces::<N>::NONE;
        for piece in self.all().iter().filter(|piece| piece.1 > reached) {
            // It has as many places as this.
            let _ = new.push(*piece);
        }
        *self = new;
        reached
    }

    /// What is before this count isn't there any more.
    pub fn drops(&mut self, count: u64) {
        let mut new = Pieces::<N>::NONE;
        for (from, end) in self.all().iter().filter(|(_, end)| *end > count) {
            // It has as many places as this.
            let _ = new.push(((*from).max(count), *end));
        }
        *self = new;
    }

    /// How many counts are there.
    #[must_use]
    pub fn sum(&self) -> u64 {
        let each = self
            .all()
            .iter()
            .map(|(from, end)| end.saturating_sub(*from));
        each.fold(0, u64::saturating_add)
    }
}
