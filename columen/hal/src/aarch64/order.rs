//! What an arm64 core must be told of the order of what the kernel
//! writes (`columen_core::Order`), decided here and done by the
//! architecture crate's `Direct` (`columen_arch_aarch64`), one
//! [`Plan`] for each.
//!
//! The table walker reads through the inner-shareable caches
//! (`TCR_EL1`'s walks are write-back, inner shareable: `tables::tcr`),
//! so a store is seen by it once a `DSB ISHST` has made it visible to
//! every core; no cache is cleaned for it. A translation the cores
//! remember goes only by `TLBI`, broadcast (`IS`), then `DSB ISH` that
//! waits for every core, then `ISB`. Code is cleaned to the point of
//! unification and the instruction caches forget it.

use columen_core::Order;

/// One way an [`Order`] is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// `DSB ISHST`: the noughts written before are seen before an
    /// entry written after.
    Stores,
    /// `DSB ISHST`, `ISB`: new entries are seen by every walker, and
    /// this core's next instructions go through them.
    Entries,
    /// `DSB ISHST`, the `TLBI`, `DSB ISH`, `ISB`: no core keeps a
    /// translation by entries made nought.
    Forget(Forget),
    /// `DMB ISH`: whoever sees a later store sees the earlier ones.
    InTurn,
    /// `DC CVAU` over the bytes, `DSB ISH`, `IC IALLUIS` (every core's
    /// instruction caches, which is never wrong and bounds the work),
    /// `DSB ISH`, `ISB`: what was written there is what is run.
    Code {
        /// The physical address of the first byte.
        at: u64,
        /// How many.
        bytes: u64,
    },
}

/// Which translations are forgotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forget {
    /// One page's, in every address space: `TLBI VAAE1IS` with this
    /// operand (the address's bits 55 to 12).
    Page(u64),
    /// Every one: `TLBI VMALLE1IS`.
    All,
}

/// How `what` is kept on arm64. Entries made nought for one known page
/// forget that page; for any wider or unknown range, everything (a
/// range by pages could be any size, and one broadcast is the bound).
#[must_use]
pub const fn plan(what: Order) -> Plan {
    match what {
        Order::BeforeEntries => Plan::Stores,
        Order::Stored { .. } => Plan::Entries,
        Order::Cleared { range, .. } => match range {
            Some((address, 12)) => Plan::Forget(Forget::Page((address >> 12) & OPERAND)),
            _ => Plan::Forget(Forget::All),
        },
        Order::InTurn => Plan::InTurn,
        Order::Code { at, bytes } => Plan::Code {
            at: at.raw(),
            bytes,
        },
    }
}

/// The bits of a `TLBI` operand that carry the address: 43 to 0, the
/// address's 55 to 12. The ASID field (63 to 48 of the operand) is 0;
/// `VAAE1IS` ignores it.
const OPERAND: u64 = (1 << 44) - 1;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use columen_core::Phys;

    #[test]
    fn each_order_has_its_plan() {
        let at = Phys::new(0x4010_0000).unwrap();
        assert_eq!(plan(Order::BeforeEntries), Plan::Stores);
        assert_eq!(plan(Order::Stored { at, count: 3 }), Plan::Entries);
        assert_eq!(plan(Order::InTurn), Plan::InTurn);
        assert_eq!(
            plan(Order::Code { at, bytes: 4096 }),
            Plan::Code {
                at: 0x4010_0000,
                bytes: 4096
            }
        );
    }

    #[test]
    fn one_page_is_forgotten_alone_and_anything_more_as_all() {
        let at = Phys::new(0x4010_0000).unwrap();
        let cleared = |range| Order::Cleared {
            at,
            count: 1,
            range,
        };
        assert_eq!(
            plan(cleared(Some((0x8000_3000, 12)))),
            Plan::Forget(Forget::Page(0x8_0003))
        );
        // A kernel address in the upper half: bits 55 to 12, no more.
        assert_eq!(
            plan(cleared(Some((0xffff_8000_0000_1000, 12)))),
            Plan::Forget(Forget::Page(0xff8_0000_0001))
        );
        assert_eq!(
            plan(cleared(Some((0x8000_0000, 21)))),
            Plan::Forget(Forget::All)
        );
        assert_eq!(plan(cleared(None)), Plan::Forget(Forget::All));
    }
}
