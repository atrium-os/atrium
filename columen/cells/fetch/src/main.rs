//! The program that fetches: see the library.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, FOREVER};
    use columen_fetch::{Fetches, Shop, Wanted, PATIENCE, TO_LOG, TO_STORE};
    use columen_files::client::{File, Files, No, HERE};
    use columen_files::Facts;
    use columen_loader::calls::MOST_PART;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, Service, Shared, Started, With};
    use columen_supervisor::calls::{HEARD, NEXT, NONE, PART, READY, WANTED};
    use columen_supervisor::fetch::NoFile;

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of:
    /// the next one goes on where this one was.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    /// The store, as the plan has it.
    struct Store<'a> {
        k: Kernel<'a, TrapPage>,
        files: Files,
        shared: Mapped,
        room: u64,
        /// Nobody ever rings there.
        nobody: Cap<Notification>,
        /// How long it waits before it asks once more, and for how long it
        /// asks at all; and until when now.
        pause: u64,
        patience: u64,
        until: u64,
    }

    impl Shop for Store<'_> {
        type File = File;

        fn room(&self) -> u64 {
            self.room
        }

        fn find(&mut self, name: &[u8]) -> Result<(File, Facts), No> {
            self.files.find(&self.k, HERE, name, counter())
        }

        fn read(&mut self, file: File, (from, count): (u64, u64), at: u64) -> Result<u64, No> {
            let count = usize::try_from(count).map_err(|_| No::Refused)?;
            let part = (from, count);
            let done = self.files.read_to(&self.k, file, part, at, counter())?;
            u64::try_from(done).map_err(|_| No::Refused)
        }

        fn word(&self, at: u64) -> Option<u64> {
            let at = usize::try_from(at).ok()?;
            let low = self.shared.read32(at)?;
            let high = self.shared.read32(at.checked_add(4)?)?;
            Some(u64::from(high) << 32 | u64::from(low))
        }

        fn close(&mut self, file: File) {
            // One that a store before this one gave is no more.
            let _ = self.files.close(&self.k, file, counter());
        }

        fn pause(&mut self) -> bool {
            let until = counter().saturating_add(self.pause);
            let _ = ipc::wait(&self.k, self.nobody, until);
            counter() < self.until
        }

        fn begins(&mut self) {
            self.until = counter().saturating_add(self.patience);
        }
    }

    /// Why there is no such program, for whoever reads the log.
    const fn why(not: NoFile) -> &'static str {
        match not {
            NoFile::Absent => "a program is not in the store",
            NoFile::Damaged => "a program is damaged in the store",
            NoFile::Length => "a program in the store has another length",
            NoFile::Gone => "the store can't be asked any more",
            NoFile::Later => "the store does not answer now",
            NoFile::Changed => "a program in the store is another",
        }
    }

    /// Nothing if it was not given what it needs, or is not heard; else for
    /// ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);
        let store = Service::of_record(record, TO_STORE)?;
        let shared = Shared::of_record(record, With::Service(TO_STORE))?;
        let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
        let mut space = started.own_space()?;
        let (frame, bits) = (shared.frame, shared.bits);
        // It writes nothing there.
        let mapped = space.map(&memory, &mut slots, frame, bits, Access::Read);
        let mapped = mapped.ok()?;

        let nothing = Message::empty(READY);
        let answer = ipc::call(&k, parent, &nothing, FOREVER).ok()?;
        let [_, hz, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        let millis = |n: u64| hz.checked_div(1_000).unwrap_or(0).saturating_mul(n);
        let patience = millis(PATIENCE);
        let mut fetches = Fetches::new(Store {
            k,
            files: Files(Service {
                patience: store.patience.min(patience),
                ..store
            }),
            shared: mapped,
            room: 1u64.checked_shl(bits.into())?,
            nobody,
            pause: millis(100),
            patience,
            until: 0,
        });
        let mut part = [0; MOST_PART];
        let mut answer = ipc::call(&k, parent, &Message::empty(NEXT), FOREVER).ok()?;
        loop {
            if answer.label != WANTED {
                return None;
            }
            let wanted = Wanted::read(answer.first)?;
            let mut why_not = [0];
            let (label, words) = match fetches.bring(&wanted, &mut part) {
                Ok(count) => (PART, part.get(..count)?),
                Err(not) => {
                    let [first, ..] = wanted.hash;
                    let what = (Severity::Error, first.swap_bytes());
                    says.say(&k, counter, what, why(not));
                    why_not = [not.raw()];
                    (NONE, &why_not[..])
                }
            };
            let caps = &[];
            let said = Message { label, words, caps };
            answer = ipc::call(&k, parent, &said, FOREVER).ok()?;
        }
    }
}
