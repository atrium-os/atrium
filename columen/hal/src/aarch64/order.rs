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

/// What a [`Plan::Code`] does on a core whose cache type is `ctr`
/// (`CTR_EL0`), through a mapping that puts physical `at` at `at +
/// offset` below physical `end` (review of 0538375d5, A64-8): the
/// virtual range whose lines are cleaned, none where `CTR_EL0.IDC` says
/// the data cache need not be cleaned for instructions to see it or for
/// no bytes; and whether the instruction caches must forget, which
/// `CTR_EL0.DIC` says they need not.
///
/// # Errors
/// Bytes to clean that are not all under the mapping: never skipped,
/// as stale instructions would run (review of 76da7eff4, A64-10); the
/// caller stops.
pub const fn code(ctr: u64, at: u64, bytes: u64, offset: u64, end: u64) -> Result<Code, Outside> {
    let idc = ctr & (1 << 28) != 0;
    let dic = ctr & (1 << 29) != 0;
    let clean = if idc || bytes == 0 {
        None
    } else {
        match (at.checked_add(bytes), at.checked_add(offset)) {
            (Some(last), Some(from)) if last <= end => match from.checked_add(bytes) {
                Some(to) => Some((from, to)),
                None => return Err(Outside),
            },
            _ => return Err(Outside),
        }
    };
    Ok(Code {
        clean,
        forget: !dic,
    })
}

/// Code to clean that is not under the mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outside;

/// How code is made what is run: see [`code`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    /// The virtual addresses whose data cache lines are cleaned to the
    /// point of unification, from and to.
    pub clean: Option<(u64, u64)>,
    /// Whether every core's instruction caches forget (`IC IALLUIS`).
    pub forget: bool,
}

/// The bits of a `TLBI` operand that carry the address: 43 to 0, the
/// address's 55 to 12. The ASID field (63 to 48 of the operand) is 0;
/// `VAAE1IS` ignores it.
const OPERAND: u64 = (1 << 44) - 1;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use columen_core::{Phys, Whose};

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
    fn code_is_cleaned_at_its_virtual_address() {
        // A direct map high in the space: the lines cleaned are the
        // map's, never the physical address taken as virtual.
        let offset = 0xffff_8000_0000_0000;
        let c = code(0, 0x4010_0000, 0x1000, offset, 0x8000_0000).unwrap();
        assert_eq!(
            c,
            Code {
                clean: Some((0xffff_8000_4010_0000, 0xffff_8000_4010_1000)),
                forget: true
            }
        );
        // Not all under the map: refused, never skipped.
        assert_eq!(
            code(0, 0x7fff_f000, 0x2000, offset, 0x8000_0000),
            Err(Outside)
        );
        // Unless no cleaning is needed at all.
        assert!(code(1 << 28, 0x7fff_f000, 0x2000, offset, 0x8000_0000).is_ok());
        // No bytes: no line, not even the one at the map's end.
        assert_eq!(
            code(0, 0x8000_0000, 0, offset, 0x8000_0000).unwrap().clean,
            None
        );
        // IDC: no cleaning needed; DIC: no forgetting.
        assert_eq!(
            code(1 << 28 | 1 << 29, 0x4010_0000, 0x1000, offset, 0x8000_0000).unwrap(),
            Code {
                clean: None,
                forget: false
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
            whose: Whose::Space(1),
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
