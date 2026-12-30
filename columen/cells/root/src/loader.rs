//! The start of the loader, which starts every cell that comes from a
//! file (docs/spec/columen-loader.md §6).

use crate::memory::{bytes_for, Memory, STACK_BITS, START};
use crate::starting::Plan;
use crate::{Root, KEPT_BITS};
use columen_abi::{Error as Status, Rights};
use columen_loader::calls::READY;
use columen_loader::client::Asker;
use columen_loader::{CELLS, SLOTS_EACH};
use columen_memory::calls::OPENER;
use columen_place::Image;
use columen_rt::cap::{Cap, Endpoint, Untyped};
use columen_rt::record::Given;
use columen_rt::{Error, Gate};

include!(concat!(env!("OUT_DIR"), "/LOADER_IMAGE.rs"));

/// The loader's number among the cells.
pub const LOADER: u64 = 2;
/// The badge the root task asks the loader with.
pub const ASKER: u64 = columen_loader::calls::ABOVE;
/// The badge the loader has an opener's way to the memory manager
/// with.
const OPENS: u64 = OPENER | LOADER;

/// The slots of its CNode for what it is started with; from [`FIRST`]
/// on they are empty.
const ROOT: u32 = 2;
const OWN: u32 = 3;
const SERVES: u32 = 4;
const MANAGER: u32 = 5;
const SPACE: u32 = 6;
const EXEC: u32 = 7;
const TRAP_PAGE: u32 = 8;
const FIRST: u32 = 9;
/// How many slots there are: for each cell it has room for its own,
/// and as many again for the rest.
const SLOT_BITS: u8 = 11;
const _: () = assert!(CELLS * 32 == 1 << SLOT_BITS && SLOTS_EACH == 16);
/// The memory for what it makes itself: who it serves, and tables for
/// its window.
const OWN_BITS: u8 = 16;
/// Its time once it is ready, for what nobody lends it any, in
/// microseconds: an eighth, and at once enough for the longest step
/// whose caller takes its time back in the middle, which is 0.9
/// milliseconds on a real processor (docs/spec/columen-scheduler.md
/// §15).
pub(crate) const RESERVE: (u64, u64) = (2000, 16_000);
/// How long it waits for an answer of the memory manager's, in
/// nanoseconds, and in counts if the clock's rate is not known.
const PATIENCE: (u64, u64) = (1_000_000_000, 1 << 32);

/// The loader, as the root task has it.
#[derive(Clone, Copy, Debug)]
pub struct Loader {
    /// The way to it.
    pub asker: Asker,
    /// Its endpoint, without a badge and with the owner's right: other
    /// askers' ways are made from it.
    pub endpoint: Cap<Endpoint>,
    /// For how many cells it has room.
    pub cells: u64,
}

impl<G: Gate> Root<'_, G> {
    /// Start the loader, and wait until it is ready. After the memory
    /// manager and before any other cell: nothing else can be heard of
    /// meanwhile.
    ///
    /// # Errors
    /// `NoMemory` if what the root task keeps is not enough, before
    /// anything is made; as [`Root::make_cell`]; `PeerGone` if it
    /// stopped, or [`Error::BadAnswer`] with what it said if it was
    /// not that it is ready.
    pub fn start_loader(&mut self, memory: &Memory) -> Result<Loader, Error> {
        let k = self.k;
        let short = Error::Kernel(Status::NoMemory);
        let bytes = bytes_for(&LOADER_IMAGE, SLOT_BITS, STACK_BITS).ok_or(short)?;
        let bytes = bytes.checked_add(1 << OWN_BITS).ok_or(short)?;
        let whole = bytes.checked_next_power_of_two().ok_or(short)?;
        if whole > 1 << (KEPT_BITS - 3) {
            return Err(short);
        }
        let memory_bits = u8::try_from(whole.trailing_zeros()).map_err(|_| short)?;
        let (nanoseconds, counts) = PATIENCE;
        let clock = self.clock.as_ref();
        let patience = clock.and_then(|c| c.after(0, nanoseconds));
        let patience = patience.unwrap_or(counts);

        let endpoint: Cap<Endpoint> = self.memory.make(&k, &mut self.slots, 0)?;
        let (way, way_at) = self.slots.take().ok_or(Error::NoSlot)?;
        let ask = Rights::WRITE.union(Rights::GRANT);
        self.own.root.mint(&k, endpoint.slot(), way, ask, ASKER)?;

        let (own, slots) = (self.own, 1u64 << SLOT_BITS);
        self.make_cell(LOADER, memory_bits, SLOT_BITS, |root, new| {
            let cnode = new.cnode;
            let change = Rights::READ.union(Rights::WRITE);
            cnode.copy(&k, cnode.slot(), ROOT, change)?;
            let block: Cap<Untyped> = new.memory.make(&k, &mut new.slots, OWN_BITS)?;
            cnode.copy_owner(&k, block.slot(), OWN, Rights::ALL)?;
            cnode.copy(&k, new.space.cap().slot(), SPACE, change)?;
            // Everything else is the root task's: a row in the ledger.
            let grants = &mut root.grants;
            let serves = grants.give(&k, LOADER, endpoint, Rights::ALL)?;
            cnode.copy_owner(&k, serves.slot(), SERVES, Rights::ALL)?;
            let opens = grants.give(&k, LOADER, memory.endpoint, ask)?;
            cnode.mint(&k, opens.slot(), MANAGER, ask, OPENS)?;
            let exec = grants.give(&k, LOADER, own.exec, Rights::READ)?;
            cnode.copy(&k, exec.slot(), EXEC, Rights::READ)?;
            let page = grants.give(&k, LOADER, own.trap_page, Rights::READ)?;
            cnode.copy(&k, page.slot(), TRAP_PAGE, Rights::READ)?;
            let plan = Plan {
                number: LOADER,
                image: &LOADER_IMAGE,
                memory_bits,
                stack_bits: STACK_BITS,
                slot_bits: SLOT_BITS,
                time: root.reserve(START),
                given: &[
                    (Given::Root, ROOT, 0),
                    (Given::Memory, OWN, u64::from(OWN_BITS)),
                    (Given::Serves, SERVES, 0),
                    (Given::Service, MANAGER, 0),
                    (Given::Patience, MANAGER, patience),
                    (Given::Space, SPACE, 0),
                    (Given::Exec, EXEC, 0),
                    (Given::TrapPage, TRAP_PAGE, 0),
                    (Given::Free, FIRST, slots),
                ],
            };
            root.fill(new, &plan)
        })?;
        let [cells, ..] = self.ready(LOADER, (READY, 1), RESERVE)?;
        let asker = Asker(Cap::at(way_at));
        self.devices.loader = Some(asker);
        Ok(Loader {
            asker,
            endpoint,
            cells,
        })
    }
}
