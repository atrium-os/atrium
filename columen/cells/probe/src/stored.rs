//! The program of the supervisor's boot test that is in no image: only its
//! hash is. It is brought from the store, says that it runs, and stays.
//! That there is one for each of the three entries that it is the file of,
//! or nearly (`columen_supervisor::trial::STORED`), the root task's checks
//! see.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_rt::arch::own::{counter, stop};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Service, Started};
    use columen_supervisor::calls::{HEARD, READY};
    use columen_supervisor::trial::{ROLES, STORED, TELL, WITNESS};

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    fn main(started: Started) -> ! {
        let _ = run(&started);
        stop()
    }

    fn run(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let (role, witness) = (STORED..).take(ROLES).find_map(|role| {
            let witness = Service::of_record(record, WITNESS.saturating_add(role))?;
            Some((role, witness))
        })?;
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [epoch, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        let tell = Message {
            label: TELL,
            words: &[u64::from(role), epoch, 0, 0, 0],
            caps: &[],
        };
        let until = counter().saturating_add(witness.patience);
        ipc::call(&k, witness.way, &tell, until).ok()?;
        // Nobody ever rings there.
        while ipc::wait(&k, nobody, FOREVER).is_ok() {}
        None
    }
}
