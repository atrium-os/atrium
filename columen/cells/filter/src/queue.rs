//! What waits, in the order in which it came.

/// Up to `N` of them.
#[derive(Clone, Copy, Debug)]
pub struct Queue<T, const N: usize> {
    items: [Option<T>; N],
    first: usize,
    count: usize,
}

impl<T: Copy, const N: usize> Queue<T, N> {
    /// Nothing waits.
    pub const NONE: Queue<T, N> = Queue {
        items: [None; N],
        first: 0,
        count: 0,
    };

    /// How many wait.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Whether nothing waits.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// This one waits too.
    #[must_use = "there may be no room"]
    pub fn put(&mut self, item: T) -> Option<()> {
        if self.count >= N {
            return None;
        }
        let at = self.first.checked_add(self.count)?.checked_rem(N)?;
        *self.items.get_mut(at)? = Some(item);
        self.count = self.count.saturating_add(1);
        Some(())
    }

    /// All of them, in no order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter().flatten().take(self.count)
    }

    /// The one that waited the longest.
    #[must_use]
    pub fn first(&self) -> Option<T> {
        if self.count == 0 {
            return None;
        }
        self.items.get(self.first).copied().flatten()
    }

    /// The same, and it doesn't wait any more.
    pub fn take(&mut self) -> Option<T> {
        let item = self.first()?;
        *self.items.get_mut(self.first)? = None;
        self.first = self.first.saturating_add(1).checked_rem(N)?;
        self.count = self.count.saturating_sub(1);
        Some(item)
    }
}
