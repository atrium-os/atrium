//! Whether a deadline can be kept (docs/spec/columen-scheduler.md
//! §16): how long a thread takes at most from the moment it is ready
//! until its budget is used, beside what else has a deadline on its
//! core.

/// What a deadline has of its core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Load {
    /// How many counts of every period.
    pub budget: u64,
    /// The period, as the kernel is told it.
    pub period: u64,
    /// The level of its thread.
    pub level: u8,
}

impl Load {
    /// The heavier of the two in every way: what counts for a time
    /// whose words were changed, until the old period is over.
    #[must_use]
    pub fn or(self, other: Load) -> Load {
        Load {
            budget: self.budget.max(other.budget),
            period: self.period.min(other.period),
            level: self.level.max(other.level),
        }
    }

    /// How many counts it runs at most within `span` of them, once it
    /// is ready in them: one budget at the very end of a period, the next
    /// ones as their periods begin, and what one of them is overrun
    /// by, which the kernel takes back later. `None` if that is more
    /// than can be counted.
    fn within(self, span: u64, late: u64) -> Option<u64> {
        let seam = self.period.checked_sub(self.budget)?;
        let budgets = span.checked_add(seam)?.div_ceil(self.period);
        budgets.checked_mul(self.budget)?.checked_add(late)
    }
}

/// Whether `of` is done within its period, from when it is ready.
/// `others` are the other deadlines of its core; those below its level
/// do not count, and those at its level do, since they may have their
/// turn first. `late` is the longest that the kernel can keep a thread
/// from its core, or leave it there beyond its budget.
///
/// Each look at one of the others is one of `steps`. Without any left
/// the answer is no.
#[must_use]
pub fn is_kept(
    of: Load,
    others: impl Iterator<Item = Load> + Clone,
    late: u64,
    steps: &mut u32,
) -> bool {
    response(of, others, late, steps).is_some()
}

/// The longest time that [`is_kept`] holds against the period.
pub(crate) fn response(
    of: Load,
    others: impl Iterator<Item = Load> + Clone,
    late: u64,
    steps: &mut u32,
) -> Option<u64> {
    if of.budget == 0 || of.budget > of.period {
        return None;
    }
    let own = of.budget.checked_add(late)?;
    let above = others.filter(|other| other.level >= of.level);
    let mut time = own;
    // It only grows, by the smallest budget at least, and ends at the
    // period or where it stands still.
    loop {
        if time > of.period {
            return None;
        }
        let mut next = own;
        for other in above.clone() {
            *steps = steps.checked_sub(1)?;
            next = next.checked_add(other.within(time, late)?)?;
        }
        if next <= time {
            return Some(time);
        }
        time = next;
    }
}
