//! What a badge says of whoever calls: which instance of which entry of
//! the supervisor's plan, and what it may do at that service
//! (design: `docs/spec/columen-log.md` §5).
//!
//! The supervisor makes every such badge, and a service is told it by
//! the kernel. With its rights in front it is not the instance's number,
//! so nobody compares or takes apart the word itself: that is done here
//! and nowhere else.

/// How many bits say which entry.
pub const ENTRY_BITS: u32 = 5;
/// Where the rights begin: the number has the bits below.
const RIGHTS_AT: u32 = 44;
/// All rights there can be.
pub const ALL_RIGHTS: u32 = (1 << (u64::BITS - RIGHTS_AT)) - 1;
/// The highest number.
pub const LAST_NUMBER: u64 = (1 << RIGHTS_AT) - 1;

/// The badge an instance has at a service.
///
/// Two of them have no `==`: it would say that one instance with
/// different rights is two.
#[derive(Clone, Copy, Debug)]
pub struct InstanceBadge(u64);

impl InstanceBadge {
    /// The badge of the instance with this number and these rights.
    /// Nothing for a number or rights too large.
    #[must_use]
    pub fn new(number: u64, rights: u32) -> Option<InstanceBadge> {
        let fits = number <= LAST_NUMBER && rights <= ALL_RIGHTS;
        fits.then_some(InstanceBadge(u64::from(rights) << RIGHTS_AT | number))
    }

    /// What the kernel says a message came with.
    #[must_use]
    pub const fn from_raw(raw: u64) -> InstanceBadge {
        InstanceBadge(raw)
    }

    /// The word, for the kernel.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The instance's number, whatever it may do.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0 & LAST_NUMBER
    }

    /// Whether both are of the same instance, whatever each may do.
    #[must_use]
    pub const fn same_instance(self, other: InstanceBadge) -> bool {
        self.number() == other.number()
    }

    /// Which entry of the plan it is an instance of.
    #[must_use]
    pub fn entry(self) -> usize {
        let entry = self.0 & ((1 << ENTRY_BITS) - 1);
        usize::try_from(entry).unwrap_or(usize::MAX)
    }

    /// All its rights.
    #[must_use]
    pub fn rights(self) -> u32 {
        u32::try_from(self.0 >> RIGHTS_AT).unwrap_or(0)
    }

    /// Whether it may do all of this. What the bits mean is the
    /// service's to say.
    #[must_use]
    pub const fn may(self, rights: u32) -> bool {
        let has = self.0 >> RIGHTS_AT;
        // Widening: there is no `From` in a `const`.
        #[allow(clippy::as_conversions)]
        let asked = rights as u64;
        has & asked == asked
    }
}
