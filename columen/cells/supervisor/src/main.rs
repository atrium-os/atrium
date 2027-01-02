//! The supervisor's program. It says that it is there to the root task
//! that started it, starts what its plan names, and looks after it for
//! ever, on a time of its own.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

/// The files of the plan's cells, taken in by the build.
mod files {
    include!(concat!(env!("OUT_DIR"), "/FILES.rs"));
}
#[cfg(not(any(feature = "trial", feature = "trial-network")))]
mod system;
#[cfg(feature = "trial-network")]
mod trial_network_plan;
#[cfg(feature = "trial")]
mod trial_plan;

#[cfg(not(target_os = "none"))]
fn main() {
    // The plan is checked when this is built.
    #[cfg(not(any(feature = "trial", feature = "trial-network")))]
    let _ = system::PLAN;
    #[cfg(feature = "trial-network")]
    let _ = trial_network_plan::PLAN;
    #[cfg(feature = "trial")]
    let _ = trial_plan::PLAN;
}

#[cfg(target_os = "none")]
mod program {
    #[cfg(not(any(feature = "trial", feature = "trial-network")))]
    use crate::system::PLAN;
    #[cfg(all(feature = "trial-network", not(feature = "trial")))]
    use crate::trial_network_plan::PLAN;
    #[cfg(feature = "trial")]
    use crate::trial_plan::PLAN;
    use columen_abi::{Rights, SlotAddr, FOREVER};
    use columen_loader::client::Asker;
    use columen_rt::arch::own::{counter, stop};
    use columen_rt::cap::{CNode, Cap, Endpoint, Frame, Kernel, Notification, Reply};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message, Nobody};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::{Given, Record};
    use columen_rt::rows::Rows;
    use columen_rt::secret::Secret;
    use columen_rt::slots::Slots;
    use columen_rt::start::Started;
    use columen_scheduler::client::Way;
    use columen_supervisor::calls::{MOST_NAMES, NAMES_FROM, SERVES, TO_LOADER, TO_SCHEDULER};
    use columen_supervisor::devices::{Above, Devices, SUPERVISOR};
    use columen_supervisor::events::Ring;
    use columen_supervisor::plan::{BELL, MOST_ENTRIES, REGIONS_BITS};
    use columen_supervisor::{Own, Row, Supervisor, SLOTS_EACH, SLOTS_EACH_REGION};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the root task hears
    /// of: it starts the supervisor again, and that everything else.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static THE_PLAN: columen_supervisor::plan::Plan = PLAN;
    static ROWS: Rows<Row, MOST_ENTRIES> = Rows::new();
    static EVENTS: Rows<Ring, MOST_ENTRIES> = Rows::new();

    /// The words that account for its root CNode's slots.
    const WORDS: usize = 16;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// `count` slots in a row, the first of them.
    fn row_of(slots: &mut Slots<WORDS>, count: u32) -> Option<u32> {
        let (first, _) = slots.take()?;
        for n in 1..count {
            if slots.take()?.0.checked_sub(first) != Some(n) {
                return None;
            }
        }
        Some(first)
    }

    /// The endpoint for each entry that serves, in the slot for that
    /// entry.
    fn names<G: columen_rt::Gate>(
        k: &Kernel<'_, G>,
        record: &Record<'_>,
        root: Cap<CNode>,
        first: u32,
    ) -> Option<()> {
        let entries = (first..).zip(THE_PLAN.entries());
        let serving = entries.filter(|(_, entry)| entry.serves.is_some());
        for (number, (to, _)) in (NAMES_FROM..).zip(serving) {
            let mut services = record.all(Given::Service);
            let (from, _) = services.find(|(_, named)| *named == number)?;
            root.move_in(k, from, to).ok()?;
        }
        Some(())
    }

    /// The way to whoever manages the devices, if there is one: from its
    /// endpoint, with the badge that nobody else has.
    fn devices<G: columen_rt::Gate>(
        k: &Kernel<'_, G>,
        root: Cap<CNode>,
        names: u32,
        slots: &mut Slots<WORDS>,
    ) -> Option<Option<Devices>> {
        let Some(manager) = THE_PLAN.manager() else {
            return Some(None);
        };
        let from = names.checked_add(u32::try_from(manager).ok()?)?;
        let (to, way) = slots.take()?;
        root.mint(k, SlotAddr::root(from), to, Rights::WRITE, SUPERVISOR)
            .ok()?;
        Some(Some(Devices(Cap::at(way))))
    }

    /// The frames and bells for what the plan's cells share, in slots in a row, all
    /// nought: the first of the slots. The memory is there for nothing else.
    /// This program never maps one of them.
    fn regions<G: columen_rt::Gate>(
        k: &Kernel<'_, G>,
        record: &Record<'_>,
        slots: &mut Slots<WORDS>,
    ) -> Option<u32> {
        let (_, bits) = record.given(Given::Block)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Block)?;
        let count = u32::try_from(THE_PLAN.regions().count()).ok()?;
        let first = row_of(slots, count.checked_mul(SLOTS_EACH_REGION)?.max(1))?;
        let each = usize::try_from(SLOTS_EACH_REGION).ok()?;
        for (at, region) in (first..).step_by(each).zip(THE_PLAN.regions()) {
            let at = SlotAddr::root(at);
            if region.bits == BELL {
                let _: Cap<Notification> = memory.make_at(k, at, 0).ok()?;
            } else {
                let _: Cap<Frame> = memory.make_at(k, at, region.bits).ok()?;
            }
        }
        (bits == u64::from(REGIONS_BITS)).then_some(first)
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let given = |what| record.given(what).map(|(slot, _)| slot);
        let service = |number| {
            let mut services = record.all(Given::Service);
            services
                .find(|(_, named)| *named == number)
                .map(|(at, _)| at)
        };
        let parent: Cap<Endpoint> = Cap::at(given(Given::Parent)?);
        let root: Cap<CNode> = Cap::at(given(Given::Root)?);
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;

        let entries = u32::try_from(THE_PLAN.entries().len()).ok()?;
        let first = row_of(&mut slots, entries.checked_mul(SLOTS_EACH)?.max(1))?;
        let to_names = row_of(&mut slots, entries.max(1))?;
        names(&k, record, root, to_names)?;
        // Its own: when it is started again, whoever these hold is let
        // go, and heard once more as nobody that runs.
        let replies = row_of(&mut slots, entries.checked_add(2)?)?;
        for n in 0..=entries.checked_add(1)? {
            let at = SlotAddr::root(replies.checked_add(n)?);
            let _: Cap<Reply> = memory.make_at(&k, at, 0).ok()?;
        }
        let nobody = Nobody::make(&k, &memory, &mut slots).ok()?;
        let regions = regions(&k, record, &mut slots)?;

        let here = Message {
            label: SERVES,
            words: &[u64::from(entries)],
            caps: &[],
        };
        // The root task never calls it, so it can call that one.
        let answer = ipc::call(&k, parent, &here, FOREVER).ok()?;
        let [starts, hz, first_half, last_half, ..] = answer.first;
        if answer.label != SERVES || hz == 0 {
            return None;
        }
        let own = Own {
            root,
            above: Above(parent),
            devices: devices(&k, root, to_names, &mut slots)?,
            loader: Asker(Cap::at(service(TO_LOADER)?)),
            scheduler: Way(Cap::at(service(TO_SCHEDULER)?)),
            endpoint: Cap::at(given(Given::Serves)?),
            names: to_names,
            replies,
            regions,
            nobody: &nobody,
            first,
            starts,
            hz,
            secret: Secret([first_half, last_half]),
            now: &counter,
        };
        let rows = ROWS.take(Row::NEW)?;
        let rows = rows.get_mut(..THE_PLAN.entries().len())?;
        let events = EVENTS.take(Ring::NEW)?;
        let events = events.get_mut(..THE_PLAN.entries().len())?;
        let mut supervisor = Supervisor::over(k, own, &THE_PLAN, rows, events)?;
        supervisor.serve();
        None
    }

    const _: () = {
        let (mut n, mut names) = (0, 0);
        let entries = PLAN.entries();
        #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
        while n < entries.len() {
            if entries[n].serves.is_some() {
                names += 1;
            }
            n += 1;
        }
        assert!(
            names <= MOST_NAMES,
            "more names than there are endpoints for"
        );
    };
}
