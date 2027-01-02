//! Whoever reads tables of partitions: see the library.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_disk::areas::Area;
    use columen_disk::client::{No, Sectors};
    use columen_disk::SECTOR_WORDS;
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_parts::keep::{Driver, Keeper, News, Said};
    use columen_parts::plan::{DISKS, TO_DISKS, TO_LOG};
    use columen_parts::table::Odd;
    use columen_parts::{Block, Missed, Spans, MOST};
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Notification};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Service, Started};
    use columen_supervisor::calls::{HEARD, READY};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of:
    /// the next one says the same places again.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// How long it waits before it asks again, in milliseconds: after the
    /// places were said, and before, the first time.
    const LATER: u64 = 2_000;
    const SOON: u64 = 50;

    static ROOM: Rows<(u64, u64), MOST> = Rows::new();

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    struct Way<'a> {
        k: Kernel<'a, TrapPage>,
        disk: Sectors,
    }

    impl Driver for Way<'_> {
        fn asks(&mut self) -> Option<(u64, u64)> {
            let size = self.disk.size(&self.k, counter()).ok()?;
            Some((size.epoch, size.sectors))
        }

        fn read(&mut self, sector: u64, into: &mut Block) -> Result<u64, Missed> {
            let mut words = [0; SECTOR_WORDS];
            let done = self.disk.read(&self.k, sector, &mut words, counter());
            let epoch = done.map_err(|no| match no {
                No::Failed(_) => Missed::Failed,
                _ => Missed::Gone,
            })?;
            for (to, word) in into.as_chunks_mut().0.iter_mut().zip(words) {
                *to = word.to_le_bytes();
            }
            Ok(epoch)
        }

        fn says(&mut self, place: u8, area: Area, epoch: u64) -> Said {
            match self.disk.place(&self.k, place, area, epoch, counter()) {
                Ok(epoch) => Said::In(epoch),
                Err(No::Refused) => Said::Otherwise,
                Err(_) => Said::Gone,
            }
        }
    }

    /// What there is for the log.
    const fn what(news: News) -> (Severity, &'static str) {
        let warns = Severity::Warning;
        match news {
            News::Said(table) => match table.odd {
                Odd::Nothing => (Severity::Note, "the partitions are known"),
                Odd::Chain => (warns, "the chain of partitions breaks off"),
                Odd::First => (warns, "the first table is damaged, the second is used"),
                Odd::Second => (warns, "the second table is damaged"),
                Odd::Unlike => (warns, "the two tables differ, the first is used"),
            },
            News::Damaged => (Severity::Error, "the table of partitions is damaged"),
            News::Another => (Severity::Error, "this is another disk than before"),
            News::Otherwise => (Severity::Error, "other places were said before"),
        }
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);
        // The disk by whose number it was started.
        let (disk, wants) = (TO_DISKS..)
            .zip(DISKS)
            .find_map(|(number, wants)| Some((Service::of_record(record, number)?, *wants)))?;
        let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;

        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [_, hz, ..] = answer.first;
        if answer.label != HEARD {
            return None;
        }
        let millis = |n: u64| hz.checked_div(1_000).unwrap_or(0).saturating_mul(n);
        let mut way = Way {
            k,
            disk: Sectors(disk),
        };
        let mut keeper = Keeper::new(wants, Spans::over(ROOM.take((0, 0))?));
        let mut pause = SOON;
        loop {
            let news = keeper.looks(&mut way);
            if let Some(news) = news {
                let (severity, text) = what(news);
                let sectors = match news {
                    News::Said(table) => table.sectors,
                    _ => 0,
                };
                says.say(&k, counter, (severity, sectors), text);
            }
            let wait = if keeper.has_said() {
                pause = SOON;
                LATER
            } else {
                // Longer each time.
                let wait = pause;
                pause = pause.saturating_mul(2).min(LATER);
                wait
            };
            let until = counter().saturating_add(millis(wait));
            let _ = ipc::wait(&k, nobody, until);
        }
    }
}
