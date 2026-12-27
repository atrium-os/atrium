//! The loader's program. It says that it is there to whoever started
//! it, and serves. It has no time of its own but a reserve: it runs on
//! that of whoever calls it.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_loader::calls::READY;
    use columen_loader::{Loader, Own, Row, CELLS, ROOM_FOR_PIECE, SLOTS_EACH};
    use columen_memory::client::Opener;
    use columen_rt::arch::x86_64::{counter, stop};
    use columen_rt::cap::{Cap, Kernel};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::Started;

    include!(concat!(env!("OUT_DIR"), "/ALLOWED.rs"));

    cell_entry!(main);

    /// A panic is a fault of this program's, which whoever started it
    /// hears of.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static ROWS: Rows<Row, CELLS> = Rows::new();
    static PIECE: Rows<u8, ROOM_FOR_PIECE> = Rows::new();

    /// The words that account for its root CNode's slots.
    const WORDS: usize = 32;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// `count` slots in a row, the first of them.
    fn row_of(slots: &mut Slots<WORDS>, count: u32) -> Option<u32> {
        let (first, _) = slots.take()?;
        for n in 1..count {
            let (next, _) = slots.take()?;
            if next.checked_sub(first) != Some(n) {
                return None;
            }
        }
        Some(first)
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let given = |what| record.given(what).map(|(slot, _)| slot);
        let parent = given(Given::Parent)?;
        let manager = given(Given::Service)?;
        let (asked, patience) = record.given(Given::Patience)?;
        if asked != manager {
            return None;
        }
        let until = || counter().saturating_add(patience);

        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;
        let landing = row_of(&mut slots, 2)?;
        let cells = u32::try_from(CELLS).ok()?;
        let first = row_of(&mut slots, cells.checked_mul(SLOTS_EACH)?)?;
        let own = Own {
            root: Cap::at(given(Given::Root)?),
            manager: Opener(Cap::at(manager)),
            exec: Cap::at(given(Given::Exec)?),
            trap_page: Cap::at(given(Given::TrapPage)?),
            endpoint: Cap::at(given(Given::Serves)?),
            reply: memory.make(&k, &mut slots, 0).ok()?,
            landing,
            first,
            allowed: ALLOWED,
            until: &until,
        };
        let mut space = started.own_space()?;
        let window = space.window(&memory, &mut slots)?;
        let rows = ROWS.take_each(|| Row::EMPTY)?;
        let piece = PIECE.take(0)?.try_into().ok()?;
        let mut loader = Loader::over(k, own, window, rows, piece);

        let ready = Message {
            label: READY,
            words: &[u64::from(cells)],
            caps: &[],
        };
        // Its one call to the root task, which from then on is its
        // client: were each to wait for the other, neither would go
        // on. The way stays, because its faults go there; the loader
        // itself is not told of it.
        ipc::call(&k, Cap::at(parent), &ready, FOREVER).ok()?;
        loader.serve();
        None
    }
}
