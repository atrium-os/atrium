//! The memory manager's program. It says that it is there to whoever
//! started it, and serves. It has no time of its own but a reserve:
//! it runs on that of whoever calls it.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::FOREVER;
    use columen_memory::calls::READY;
    use columen_memory::{Account, Chunk, Manager, MOST_ACCOUNTS, MOST_CHUNKS};
    use columen_rt::arch::x86_64::stop;
    use columen_rt::cap::{Cap, Kernel};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::Started;

    cell_entry!(main);

    /// A panic is a fault of this program's, which whoever started it
    /// hears of.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    static CHUNKS: Rows<Chunk, MOST_CHUNKS> = Rows::new();
    static ACCOUNTS: Rows<Account, MOST_ACCOUNTS> = Rows::new();

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let (parent, _) = record.given(Given::Parent)?;
        let (root, _) = record.given(Given::Root)?;
        let (endpoint, _) = record.given(Given::Serves)?;
        let begun = Manager::begin(
            k,
            Cap::at(root),
            Cap::at(endpoint),
            &Untypeds::of_record(record, Given::Memory)?,
            Slots::of_record(record)?,
            &Untypeds::of_record(record, Given::Block)?,
            CHUNKS.take(Chunk::EMPTY)?,
            ACCOUNTS.take(Account::EMPTY)?,
        );
        let (mut manager, nobody, beyond) = begun.ok()?;
        let ready = Message {
            label: READY,
            words: &[u64::from(manager.state().all), beyond],
            caps: &[],
        };
        // Its one call to the root task, which from then on is its
        // client: were each to wait for the other, neither would go
        // on. The way stays, because its faults go there; the manager
        // itself is not told of it.
        ipc::call(&k, Cap::at(parent), &ready, FOREVER).ok()?;
        manager.serve(&nobody);
        None
    }
}
