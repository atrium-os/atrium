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

use columen_core::{Order, Whose};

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

/// Which translations are forgotten, on every core, of one address
/// space's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forget {
    /// One page's: `TLBI VAE1IS` with this operand (the number in bits
    /// 63:48, the address's bits 55 to 12 below), every level of its
    /// walk (never `VALE1IS`).
    Page(u64),
    /// The number's whole: `TLBI ASIDE1IS` with this operand.
    Number(u64),
}

/// One instruction of a [`Forget`], in the order it is run: each is
/// run by the architecture crate as one instruction of its own
/// (`Direct::order`), so that what is checked here is what is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// `DSB` over a domain, of the stores alone (`ST`) or of everything.
    Dsb(Domain, Kind),
    /// `TLBI` of this form with this operand.
    Tlbi(Tlbi, u64),
    /// `ISB`.
    Isb,
}

/// Which cores a barrier waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    /// Every core's (`ISH`).
    Inner,
    /// This core's (`NSH`).
    Local,
}

/// What a barrier waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Stores (`ST`).
    Stores,
    /// Everything before it, `TLBI`s included.
    All,
}

/// The forms of `TLBI` a forgetting can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tlbi {
    /// `VAE1IS`: one page of one number, every level, every core.
    Vae1is,
    /// `ASIDE1IS`: one number's whole, every core.
    Aside1is,
    /// `VAE1`: this core's alone (a plant's).
    Vae1,
    /// `ASIDE1`: this core's alone (a plant's).
    Aside1,
}

/// What a [`Forget`] is run as.
pub type Steps = [Step; 4];

/// The instructions of `what`: `DSB ISHST` so that every walker sees
/// the noughts, the broadcast `TLBI`, `DSB ISH`, which waits until every
/// core has forgotten, and `ISB` (review of 817188c87: under HVF the
/// host broadcasts every `TLBI`, so the broadcast is checked here, and
/// at boot by [`wrong`], and not by what a test program sees).
///
/// A test image's plants: each core's alone (`plant-local-forget`), or
/// the last barrier this core's alone (`plant-nsh`), which the boot
/// check must stop.
#[must_use]
pub const fn steps(what: Forget) -> Steps {
    let local = cfg!(feature = "plant-local-forget");
    let (form, operand) = match (what, local) {
        (Forget::Page(o), false) => (Tlbi::Vae1is, o),
        (Forget::Number(o), false) => (Tlbi::Aside1is, o),
        (Forget::Page(o), true) => (Tlbi::Vae1, o),
        (Forget::Number(o), true) => (Tlbi::Aside1, o),
    };
    let (first, last) = if local {
        (Domain::Local, Domain::Local)
    } else if cfg!(feature = "plant-nsh") {
        (Domain::Inner, Domain::Local)
    } else {
        (Domain::Inner, Domain::Inner)
    };
    [
        Step::Dsb(first, Kind::Stores),
        Step::Tlbi(form, operand),
        Step::Dsb(last, Kind::All),
        Step::Isb,
    ]
}

/// What is wrong with `steps` as the forgetting of `what`, if anything:
/// the noughts not seen by every walker first, a `TLBI` that is not
/// broadcast or not of `what`'s form and operand, a last barrier that
/// does not wait for every core, or no `ISB` after it.
#[must_use]
pub fn wrong_steps(what: Forget, steps: &Steps) -> Option<&'static str> {
    let want = match what {
        Forget::Page(o) => Step::Tlbi(Tlbi::Vae1is, o),
        Forget::Number(o) => Step::Tlbi(Tlbi::Aside1is, o),
    };
    let [first, tlbi, last, isb] = *steps;
    if matches!(tlbi, Step::Tlbi(Tlbi::Vae1 | Tlbi::Aside1, _)) {
        Some("a TLBI that is this core's alone")
    } else if tlbi != want {
        Some("not the TLBI of the order")
    } else if first != Step::Dsb(Domain::Inner, Kind::Stores) {
        Some("the noughts not seen by every walker before the TLBI")
    } else if matches!(last, Step::Dsb(Domain::Local, _)) {
        Some("a last barrier that waits for this core alone")
    } else if last != Step::Dsb(Domain::Inner, Kind::All) {
        Some("no DSB ISH after the TLBI")
    } else if isb != Step::Isb {
        Some("no ISB after the DSB")
    } else {
        None
    }
}

/// What is wrong with the plan of an order that cleared entries of
/// `space`'s tables over `range` (none: a cut table), if anything: one
/// page alone is forgotten by its page; anything more, by the whole
/// number, as one `VAE1IS` clears only the walk of its own address.
#[must_use]
pub fn wrong_plan(range: Option<(u64, u8)>, space: u8, plan: Plan) -> Option<&'static str> {
    let tag = u64::from(crate::aarch64::asid::forgotten(space)) << 48;
    match (range, plan) {
        (Some((address, 12)), Plan::Forget(Forget::Page(o)))
            if o == tag | (address >> 12) & OPERAND =>
        {
            None
        }
        (Some((_, 12)), _) => Some("one page not forgotten by its page and number"),
        (_, Plan::Forget(Forget::Number(o))) if o == tag => None,
        (None, _) => Some("a cut table not forgotten by its whole number"),
        (Some(_), _) => Some("more than a page not forgotten by its whole number"),
    }
}

/// The boot check (review of 817188c87): the plans of a page, a block
/// and a cut table of a program's space, and the instructions each is
/// run as, as the kernel will run them. `Err` says what is wrong.
///
/// # Errors
/// The first thing wrong.
pub fn wrong() -> Result<(), &'static str> {
    let at = columen_core::Phys::new(0x4000_0000).ok_or("no address")?;
    for range in [Some((0x8000_3000, 12)), Some((0x8000_0000, 21)), None] {
        let p = plan(Order::Cleared {
            at,
            count: 1,
            range,
            whose: Whose::Space(1),
        });
        if let Some(why) = wrong_plan(range, 1, p) {
            return Err(why);
        }
        let Plan::Forget(f) = p else {
            return Err("nothing forgotten");
        };
        if let Some(why) = wrong_steps(f, &steps(f)) {
            return Err(why);
        }
    }
    Ok(())
}

/// How `what` is kept on arm64. Entries made nought of a program's
/// space forget, on every core, what that space's number held: one
/// known page by its address; a cut table (no range), or anything wider
/// than a page, by the whole number, since one `VAE1IS` clears the walk
/// of its own address alone, and what the walk caches hold for the rest
/// of a table's range would stay (review, 2026-12-31). Entries that
/// nobody's tables lead to any more, or a device's, which no processor
/// translates by, need only be seen (`DSB ISHST`). The kernel's own
/// tables are never cleared by this order.
///
/// A test image's plants: the number after the space's
/// (`plant-wrong-number`), or a wide range forgotten by its first page
/// alone (`plant-table-by-page`), which the second thread's windows
/// must see.
#[must_use]
pub fn plan(what: Order) -> Plan {
    match what {
        Order::BeforeEntries => Plan::Stores,
        Order::Stored { .. } => Plan::Entries,
        Order::Cleared {
            whose: Whose::Nobody | Whose::Device,
            ..
        } => Plan::Stores,
        Order::Cleared {
            range,
            whose: Whose::Space(number),
            ..
        } => {
            let number = crate::aarch64::asid::forgotten(number);
            let tag = u64::from(number) << 48;
            match range {
                Some((address, 12)) => Plan::Forget(Forget::Page(tag | (address >> 12) & OPERAND)),
                // The range's last page, so as never to be its first.
                Some((address, bits)) if cfg!(feature = "plant-table-by-page") => {
                    let last = address
                        .wrapping_add(1u64.checked_shl(u32::from(bits)).unwrap_or(0))
                        .wrapping_sub(0x1000);
                    Plan::Forget(Forget::Page(tag | (last >> 12) & OPERAND))
                }
                None if cfg!(feature = "plant-table-by-page") => Plan::Forget(Forget::Page(tag)),
                _ => Plan::Forget(Forget::Number(tag)),
            }
        }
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
    fn every_forgetting_is_broadcast_and_waited_for() {
        let page = Forget::Page(0x0001_0000_0008_0003);
        let whole = Forget::Number(0x0001_0000_0000_0000);
        assert_eq!(
            steps(page),
            [
                Step::Dsb(Domain::Inner, Kind::Stores),
                Step::Tlbi(Tlbi::Vae1is, 0x0001_0000_0008_0003),
                Step::Dsb(Domain::Inner, Kind::All),
                Step::Isb
            ]
        );
        assert_eq!(
            steps(whole)[1],
            Step::Tlbi(Tlbi::Aside1is, 0x0001_0000_0000_0000)
        );
        for f in [page, whole] {
            assert_eq!(wrong_steps(f, &steps(f)), None);
        }
        assert_eq!(wrong(), Ok(()));
        // Every plan of a space's entries is a broadcast form.
        let at = Phys::new(0x4010_0000).unwrap();
        for space in [0u8, 1, 255] {
            for range in [
                Some((0x8000_3000, 12)),
                Some((0x8000_0000, 21)),
                Some((0, 30)),
                None,
            ] {
                let p = plan(Order::Cleared {
                    at,
                    count: 1,
                    range,
                    whose: Whose::Space(space),
                });
                assert_eq!(wrong_plan(range, space, p), None);
                assert!(matches!(p, Plan::Forget(_)));
                if let Plan::Forget(f) = p {
                    assert!(matches!(
                        steps(f)[1],
                        Step::Tlbi(Tlbi::Vae1is | Tlbi::Aside1is, _)
                    ));
                    if range.is_none_or(|(_, bits)| bits > 12) {
                        assert!(matches!(f, Forget::Number(_)));
                    }
                }
            }
        }
    }

    #[test]
    fn the_checks_refuse_each_plant() {
        let page = Forget::Page(0x0001_0000_0008_0003);
        let good = steps(page);
        // A local form.
        let mut local = good;
        local[1] = Step::Tlbi(Tlbi::Vae1, 0x0001_0000_0008_0003);
        assert_eq!(
            wrong_steps(page, &local),
            Some("a TLBI that is this core's alone")
        );
        let mut local = good;
        local[1] = Step::Tlbi(Tlbi::Aside1, 0x0001_0000_0000_0000);
        assert!(wrong_steps(Forget::Number(0x0001_0000_0000_0000), &local).is_some());
        // DSB NSH in place of ISH.
        let mut nsh = good;
        nsh[2] = Step::Dsb(Domain::Local, Kind::All);
        assert_eq!(
            wrong_steps(page, &nsh),
            Some("a last barrier that waits for this core alone")
        );
        // No ISB, a store barrier last, the first barrier local, the
        // wrong operand or form.
        let mut no_isb = good;
        no_isb[3] = Step::Dsb(Domain::Inner, Kind::All);
        assert!(wrong_steps(page, &no_isb).is_some());
        let mut stores = good;
        stores[2] = Step::Dsb(Domain::Inner, Kind::Stores);
        assert!(wrong_steps(page, &stores).is_some());
        let mut first = good;
        first[0] = Step::Dsb(Domain::Local, Kind::Stores);
        assert!(wrong_steps(page, &first).is_some());
        assert!(wrong_steps(Forget::Page(0x0002_0000_0008_0003), &good).is_some());
        assert!(wrong_steps(Forget::Number(0x0001_0000_0000_0000), &good).is_some());
        // VAE1IS on a cut table, or on a block; a page by the number's
        // whole (never wrong for memory, but not the plan), or of the
        // wrong number.
        let by_page = Plan::Forget(page);
        assert_eq!(
            wrong_plan(None, 1, by_page),
            Some("a cut table not forgotten by its whole number")
        );
        assert!(wrong_plan(Some((0x8000_0000, 21)), 1, by_page).is_some());
        assert!(wrong_plan(
            Some((0x8000_3000, 12)),
            1,
            Plan::Forget(Forget::Number(1 << 48))
        )
        .is_some());
        assert!(wrong_plan(Some((0x8000_3000, 12)), 2, by_page).is_some());
        assert!(wrong_plan(None, 1, Plan::Stores).is_some());
    }

    #[test]
    fn one_page_is_forgotten_alone_and_anything_more_as_the_number() {
        let at = Phys::new(0x4010_0000).unwrap();
        let cleared = |range, whose| Order::Cleared {
            at,
            count: 1,
            range,
            whose,
        };
        let one = Whose::Space(1);
        assert_eq!(
            plan(cleared(Some((0x8000_3000, 12)), one)),
            Plan::Forget(Forget::Page(0x0001_0000_0008_0003))
        );
        // Bits 55 to 12 of the address, no more.
        assert_eq!(
            plan(cleared(Some((0xffff_8000_0000_1000, 12)), one)),
            Plan::Forget(Forget::Page(0x0001_0ff8_0000_0001))
        );
        // A block, or a cut table: the whole number, never one page.
        assert_eq!(
            plan(cleared(Some((0x8000_0000, 21)), one)),
            Plan::Forget(Forget::Number(0x0001_0000_0000_0000))
        );
        assert_eq!(
            plan(cleared(None, one)),
            Plan::Forget(Forget::Number(0x0001_0000_0000_0000))
        );
        // The shared number too.
        assert_eq!(
            plan(cleared(Some((0x8000_3000, 12)), Whose::Space(0))),
            Plan::Forget(Forget::Page(0x8_0003))
        );
        assert_eq!(
            plan(cleared(None, Whose::Space(0))),
            Plan::Forget(Forget::Number(0))
        );
        // Nobody's, and a device's: only seen.
        assert_eq!(plan(cleared(None, Whose::Nobody)), Plan::Stores);
        assert_eq!(
            plan(cleared(Some((0x8000_3000, 12)), Whose::Device)),
            Plan::Stores
        );
    }
}
