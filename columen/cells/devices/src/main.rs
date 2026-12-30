//! The device manager's program: it opens the device box, looks at what
//! is there, and serves the supervisor and the drivers for ever, on their
//! time.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::boot::{Config, Function};
    use columen_abi::{Access, Rights, SlotAddr, Transfer, FOREVER};
    use columen_devices::calls::{LOST, SILENT, WROTE};
    use columen_devices::contents::{Contents, CONTENTS, FRESH, IOMMU, IRQ, PAGES_BITS};
    use columen_devices::Strays;
    use columen_devices::{
        pieces, Bells, Counts, Found, Manager, Piece, Ranges, Request, Rooms, Space,
    };
    use columen_devices::{ALL_PIECES, MOST_MESSAGES, PAGE_BITS, ROWS};
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{CNode, Cap, Device, DmaDomain, Endpoint, Frame, Handler, IommuControl};
    use columen_rt::cap::{IrqControl, IrqHandler, Kernel, Kind, Notification, Reply, Untyped};
    use columen_rt::ipc::{self, yield_now, Heard, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::rows::Rows;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, OwnSpace, Service, Serving, Started};
    use columen_rt::{again, cell_entry};
    use columen_supervisor::calls::{HEARD, READY};
    use columen_supervisor::devices::TO_LOG;
    use columen_supervisor::plan::MOST_INTERRUPTS;

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears
    /// of: the box is taken back, and the next one has it.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// The slots for what is handed on, as a power of two: the pieces, what
    /// lies between them, the groups' devices and the handlers.
    const HANDED_BITS: u8 = 10;
    const _: () = assert!(ALL_PIECES * 2 + GROUPS * 5 + HANDLERS < 1 << HANDED_BITS);

    /// How many groups can have interrupts at a time, and how many
    /// interrupts there can be: the plan allows no more ([`Plan`]).
    ///
    /// [`Plan`]: columen_supervisor::plan::Plan
    const GROUPS: usize = 32;
    const HANDLERS: usize = MOST_INTERRUPTS as usize;
    /// The memory for a group's handlers and its domain, as a power of two.
    const BELLS_BITS: u8 = 15;
    /// What a handler takes of it, its header with it.
    const HANDLER: usize = 512 + 64;
    const _: () = assert!((MOST_MESSAGES as usize + 1) * HANDLER + DOMAIN <= 1 << BELLS_BITS);
    /// A domain with its header, the gap before it, and a notification.
    const DOMAIN: usize = 4 * 4096;
    /// The entry of a group's table that is none: it rings when the group is
    /// refused something (kernel spec §7.5).
    const REFUSALS: u64 = 64;
    /// The core that the interrupts come to: the kernel's first.
    const CORE: u32 = 0;

    /// A group's interrupts.
    #[derive(Clone, Copy)]
    struct Group {
        /// Which it is.
        group: u16,
        /// The memory for its handlers: it stays when they go.
        block: u32,
        /// Whether anything may be left of its interrupts: else the row is
        /// free.
        used: bool,
        /// Its device.
        device: Option<u32>,
        /// Its domain, which its devices are behind once `reaches`; with a
        /// notification that nobody listens to and the handler that rings
        /// it, since the kernel counts refusals only while there is one.
        domain: Option<u32>,
        bell: Option<u32>,
        strays: Option<u32>,
        reaches: bool,
    }

    /// A handler: of which group, which one, and where.
    #[derive(Clone, Copy)]
    struct Bell {
        group: u16,
        n: u8,
        slot: u32,
    }

    /// A page of registers that is the manager's alone.
    #[derive(Clone, Copy)]
    struct Kept {
        frame: u32,
        at: Mapped,
    }

    /// The pages with tables for interrupts, of all devices together: most
    /// have one, and nine is the most.
    const KEPT_ROWS: usize = 4 * GROUPS;

    /// The words that account for its CNode's slots, 1024 at most.
    const WORDS: usize = 16;

    static FOUND: Rows<Found, ROWS> = Rows::new();
    static BUSES: Rows<Option<Bus>, ROWS> = Rows::new();
    static FUNCTIONS: Rows<Function, ROWS> = Rows::new();
    static GROUP: Rows<Option<Group>, GROUPS> = Rows::new();
    static BELLS: Rows<Option<Bell>, HANDLERS> = Rows::new();
    static KEPT: Rows<Option<Kept>, KEPT_ROWS> = Rows::new();
    static PIECES: Rows<Piece, ALL_PIECES> = Rows::new();

    /// How often in a row its receive may fail before that is its end.
    const TRIES: u32 = 10_000;

    /// The pages of some functions in a row.
    #[derive(Clone, Copy)]
    struct Bus {
        segment: u16,
        first: u16,
        at: Mapped,
    }

    /// What the manager reaches of the machine: every piece of
    /// configuration space that has a function in it, and the box.
    struct Machine<'a> {
        buses: &'static [Option<Bus>],
        groups: &'static mut [Option<Group>],
        bells: &'static mut [Option<Bell>],
        kept: &'static mut [Option<Kept>],
        own: Own<'a>,
    }

    impl Machine<'_> {
        /// Do this in the piece that a function's page is in, with where
        /// `at` in that page is. Beyond the piece's end there is nothing.
        fn at<T>(
            &self,
            (segment, number, at): (u16, u16, u16),
            mut does: impl FnMut(&Mapped, usize) -> Option<T>,
        ) -> Option<T> {
            let mut buses = self.buses.iter().flatten();
            buses.find_map(|bus| {
                let n = number.checked_sub(bus.first)?;
                let here = usize::from(n).checked_shl(PAGE_BITS.into())?;
                let is = bus.segment == segment;
                is.then(|| does(&bus.at, here.checked_add(at.into())?))?
            })
        }
    }

    impl Machine<'_> {
        /// Wait until every function is back from a reset that the manager
        /// before this one began, and not for longer than that may take.
        fn wait(&mut self, functions: &[Function], reply: Cap<Reply>, hz: u64) -> Option<()> {
            /// How often it looks in a second.
            const LOOKS: u64 = 100;
            let every = hz.checked_div(LOOKS)?;
            let own = &mut self.own;
            let nobody: Cap<Endpoint> = own.memory.make(&own.k, &mut own.slots, 0).ok()?;
            for _ in 0..LOOKS {
                if Manager::are_back(self, functions.iter().copied()) {
                    break;
                }
                let _ = ipc::recv(&self.own.k, nobody, reply, counter().saturating_add(every));
            }
            Some(())
        }
    }

    impl Space for Machine<'_> {
        fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32> {
            self.at((segment, number, at), |bus, at| bus.read32(at))
        }

        fn write(&mut self, segment: u16, number: u16, at: u16, word: u32) -> Option<()> {
            self.at((segment, number, at), |bus, at| bus.write32(at, word))
        }

        fn write_command(&mut self, segment: u16, number: u16, command: u16) -> Option<()> {
            self.at((segment, number, 4), |bus, at| bus.write16(at, command))
        }
    }

    impl Ranges for Machine<'_> {
        fn make(&mut self, (range, size): (u32, u8), bits: u8) -> Option<u32> {
            let own = &mut self.own;
            let from: Cap<Untyped> = Cap::at(own.in_box(range)?);
            let from = Untypeds::of(from, size);
            let frame: Cap<Frame> = from.make(&own.k, &mut own.inside, bits).ok()?;
            Some(frame.slot().index())
        }

        fn take_back(&mut self, frame: u32) -> Option<()> {
            let own = &self.own;
            let revoke = || own.frames.revoke(&own.k, frame);
            again(TRIES, revoke, || yield_now(&own.k)).ok()
        }
    }

    impl Machine<'_> {
        /// The row of a group, with its device.
        fn group(&mut self, group: u16) -> Option<(Cap<Untyped>, Cap<Device>)> {
            let is = |row: &Option<Group>| row.is_some_and(|row| row.group == group);
            let free = |row: &Option<Group>| row.is_none_or(|row| !row.used);
            let n = self.groups.iter().position(is);
            let row = match n.or_else(|| self.groups.iter().position(free)) {
                Some(n) => self.groups.get_mut(n)?,
                None => return None,
            };
            let own = &mut self.own;
            let block = match row {
                Some(row) => row.block,
                None => {
                    let made = own.memory.make(&own.k, &mut own.inside, BELLS_BITS);
                    let made: Cap<Untyped> = made.ok()?;
                    made.slot().index()
                }
            };
            // Of a row that is not used all of these are none.
            let new = Group {
                group,
                block,
                used: true,
                device: None,
                domain: None,
                bell: None,
                strays: None,
                reaches: false,
            };
            let row = row.insert(row.filter(|row| row.used).unwrap_or(new));
            let slot = if let Some(slot) = row.device {
                slot
            } else {
                let iommu: Cap<IommuControl> = Cap::at(own.in_box(IOMMU)?);
                let (slot, at) = own.inside.take()?;
                if iommu.issue_device(&own.k, group, at).is_err() {
                    own.inside.give_back(slot);
                    return None;
                }
                row.device = Some(slot);
                slot
            };
            Some((Cap::at(own.inside(block)?), Cap::at(own.inside(slot)?)))
        }
    }

    impl Bells for Machine<'_> {
        fn handler(&mut self, group: u16, n: u8) -> Option<u32> {
            let is = |bell: &&Bell| bell.group == group && bell.n == n;
            if let Some(bell) = self.bells.iter().flatten().find(is) {
                return Some(bell.slot);
            }
            let room = self.bells.iter().position(Option::is_none)?;
            let (memory, device) = self.group(group)?;
            let own = &mut self.own;
            let irq: Cap<IrqControl> = Cap::at(own.in_box(IRQ)?);
            let what = Handler {
                memory,
                device,
                first: n.into(),
                count: 1,
                core: CORE,
            };
            let (slot, at) = own.inside.take()?;
            let issue = || irq.issue_handler(&own.k, what, at);
            if again(TRIES, issue, || yield_now(&own.k)).is_err() {
                own.inside.give_back(slot);
                return None;
            }
            *self.bells.get_mut(room)? = Some(Bell { group, n, slot });
            Some(slot)
        }

        fn silence(&mut self, group: u16) -> Option<()> {
            let is = |row: &&mut Group| row.group == group;
            let Some(row) = self.groups.iter_mut().flatten().find(is) else {
                return Some(());
            };
            let own = &mut self.own;
            let k = &own.k;
            // First the device: with it the unit's table says nothing for
            // the group any more. A second try finds what the first left.
            if let Some(slot) = row.device {
                again(TRIES, || own.frames.revoke(k, slot), || yield_now(k)).ok()?;
                again(TRIES, || own.frames.delete(k, slot), || yield_now(k)).ok()?;
                own.inside.give_back(slot);
                row.device = None;
            }
            // Then the handlers, with every copy that a driver has.
            again(TRIES, || own.frames.revoke(k, row.block), || yield_now(k)).ok()?;
            for bell in self.bells.iter_mut() {
                if let Some(bell) = bell.take_if(|bell| bell.group == group) {
                    own.inside.give_back(bell.slot);
                }
            }
            for slot in [&mut row.domain, &mut row.bell, &mut row.strays] {
                if let Some(slot) = slot.take() {
                    own.inside.give_back(slot);
                }
            }
            (row.used, row.reaches) = (false, false);
            Some(())
        }

        fn domain(&mut self, group: u16) -> Option<u32> {
            let (memory, device) = self.group(group)?;
            let is = |row: &&mut Group| row.group == group;
            let row = self.groups.iter_mut().flatten().find(is)?;
            let own = &mut self.own;
            let iommu: Cap<IommuControl> = Cap::at(own.in_box(IOMMU)?);
            let irq: Cap<IrqControl> = Cap::at(own.in_box(IRQ)?);
            let k = &own.k;
            // What is there already was made when this failed before.
            let inside = &mut own.inside;
            let domain: Cap<DmaDomain> = one(inside, own.frames, &mut row.domain, |at| {
                let make = || iommu.make_domain(k, memory, at);
                again(TRIES, make, || yield_now(k)).is_ok()
            })?;
            if !row.reaches {
                let bell: Cap<Notification> = one(inside, own.frames, &mut row.bell, |at| {
                    let from = Untypeds::of(memory, BELLS_BITS);
                    from.make_at::<Notification, _>(k, at, 0).is_ok()
                })?;
                let what = Handler {
                    memory,
                    device,
                    first: REFUSALS,
                    count: 1,
                    core: CORE,
                };
                let strays: Cap<IrqHandler> = one(inside, own.frames, &mut row.strays, |at| {
                    let issue = || irq.issue_handler(k, what, at);
                    again(TRIES, issue, || yield_now(k)).is_ok()
                })?;
                strays.set_notification(k, bell).ok()?;
                let attach = || domain.attach(k, device);
                again(TRIES, attach, || yield_now(k)).ok()?;
                row.reaches = true;
            }
            row.domain
        }

        fn strays(&mut self, group: u16) -> Option<Strays> {
            let mut rows = self.groups.iter().flatten();
            let row = rows.find(|row| row.group == group && row.reaches)?;
            let device: Cap<Device> = Cap::at(self.own.inside(row.device?)?);
            let said = device.refusals(&self.own.k).ok()?;
            // After a few that nobody acknowledged it says no more.
            if let Some(strays) = row.strays.and_then(|slot| self.own.inside(slot)) {
                let _ = Cap::<IrqHandler>::at(strays).ack(&self.own.k);
            }
            let bit = |is: bool, bit: u64| if is { bit } else { 0 };
            Some(Strays {
                count: said.count.into(),
                address: said.address,
                how: bit(said.write, WROTE) | bit(said.lost, LOST) | bit(said.silent, SILENT),
            })
        }

        fn store(&mut self, frame: u32, at: u32, word: u32) -> Option<()> {
            let is = |kept: &&Kept| kept.frame == frame;
            let at = usize::try_from(at).ok()?;
            let page = if let Some(kept) = self.kept.iter().flatten().find(is) {
                kept.at
            } else {
                let room = self.kept.iter_mut().find(|kept| kept.is_none())?;
                let own = &mut self.own;
                let cap = Cap::at(own.inside(frame)?);
                let page = own.map(cap, PAGE_BITS, Access::Write)?;
                room.insert(Kept { frame, at: page }).at
            };
            page.write32(at, word)?;
            // What it says is not believed, but the write is there first.
            let _ = page.read32(at)?;
            Some(())
        }
    }

    /// What is in this slot, or else what `make` puts into one that is
    /// empty, if it does.
    fn one<K: Kind>(
        inside: &mut Slots<WORDS>,
        cnode: Cap<CNode>,
        slot: &mut Option<u32>,
        make: impl FnOnce(SlotAddr) -> bool,
    ) -> Option<Cap<K>> {
        let at = if let Some(slot) = *slot {
            SlotAddr::within(cnode.slot().index(), slot)?
        } else {
            let (index, at) = inside.take()?;
            if !make(at) {
                inside.give_back(index);
                return None;
            }
            *slot = Some(index);
            at
        };
        Some(Cap::at(at))
    }

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        // It is not to come to an end: that is a fault of its too.
        stop()
    }

    /// The functions there are, the pieces with their configuration space,
    /// and the pages that say what else is in the box.
    type Opened = (&'static [Function], &'static [Option<Bus>], Mapped);

    /// A word of the box's pages: nought beyond them.
    fn word(pages: &Mapped, n: usize) -> u64 {
        let half = |more: usize| {
            let at = n.checked_mul(8)?.checked_add(more)?;
            pages.read32(at).map(u64::from)
        };
        half(4)
            .zip(half(0))
            .map_or(0, |(high, low)| high << 32 | low)
    }

    /// What it makes objects from, and where it maps.
    struct Own<'a> {
        k: Kernel<'a, TrapPage>,
        /// What the frames of registers are in, and its free slots.
        frames: Cap<CNode>,
        inside: Slots<WORDS>,
        memory: Untypeds,
        slots: Slots<WORDS>,
        space: OwnSpace<'a>,
        opened: SlotAddr,
    }

    impl Own<'_> {
        fn inside(&self, slot: u32) -> Option<SlotAddr> {
            SlotAddr::within(self.frames.slot().index(), slot)
        }

        fn in_box(&self, slot: u32) -> Option<SlotAddr> {
            SlotAddr::within(self.opened.index(), slot)
        }

        fn map(&mut self, frame: Cap<Frame>, bits: u8, access: Access) -> Option<Mapped> {
            let (memory, slots) = (&self.memory, &mut self.slots);
            let mapped = self.space.map(memory, slots, frame, bits, access);
            mapped.ok()
        }

        /// Map the configuration space of these functions.
        fn buses(
            &mut self,
            configs: impl Iterator<Item = Config>,
            functions: &[Function],
            into: &mut [Option<Bus>],
        ) -> Option<()> {
            let mut places = into.iter_mut();
            for config in configs {
                let from: Cap<Untyped> = Cap::at(self.in_box(config.slot)?);
                let from = Untypeds::of(from, config.bits);
                let (bits, all) = pieces(&config, functions);
                for piece in all {
                    let frame = from.make(&self.k, &mut self.slots, bits).ok()?;
                    if piece.used {
                        *places.next()? = Some(Bus {
                            segment: config.segment,
                            first: piece.first,
                            at: self.map(frame, bits, Access::Write)?,
                        });
                    }
                }
            }
            Some(())
        }

        /// Look at what is in the box. Nothing if there is more than can
        /// be looked after, or it can't be reached.
        fn open(&mut self) -> Option<Opened> {
            let pages = Cap::at(self.in_box(CONTENTS)?);
            let pages = self.map(pages, PAGES_BITS, Access::Read)?;
            let contents = Contents::read(|n| word(&pages, n))?;
            let nobody = Function {
                segment: 0,
                number: 0,
                group: None,
            };
            let functions = FUNCTIONS.take(nobody)?;
            let mut count = 0usize;
            for (to, from) in functions.iter_mut().zip(contents.functions()) {
                *to = from;
                count = count.saturating_add(1);
            }
            let functions = functions.get(..count)?;
            let buses = BUSES.take(None)?;
            self.buses(contents.configs(), functions, buses)?;
            Some((functions, buses, pages))
        }

        /// Whether the box was with nobody before: then no function had a
        /// driver since the machine began.
        fn is_first(&mut self) -> bool {
            let fresh = self.in_box(FRESH).map(Cap::at);
            // They stay mapped: a place is all that they take.
            fresh.is_some_and(|pages| self.map(pages, PAGES_BITS, Access::Read).is_some())
        }
    }

    /// Say what there is: it is the one that knows.
    fn say(k: &Kernel<'_, TrapPage>, says: &mut Says, counts: Option<Counts>) {
        let Some(Counts {
            functions,
            bad,
            given,
        }) = counts
        else {
            let what = (Severity::Error, 0);
            return says.say(k, counter, what, "no device can be looked after");
        };
        let what = (Severity::Note, functions);
        says.say(k, counter, what, "functions there are");
        says.say(k, counter, (Severity::Note, given), "of them for drivers");
        if bad != 0 {
            let what = (Severity::Error, bad);
            says.say(k, counter, what, "of them can't be made out");
        }
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<WORDS> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let reply: Cap<Reply> = memory.make(&k, &mut slots, 0).ok()?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let serving = Serving::of_record(record, &mut slots)?;
        // Only in a CNode of its own can it take something back.
        let frames: Cap<CNode> = memory.make(&k, &mut slots, HANDED_BITS).ok()?;
        let mut own = Own {
            k,
            frames,
            inside: Slots::of_cnode(frames.slot().index(), HANDED_BITS)?,
            memory,
            slots,
            space: started.own_space()?,
            opened: record.given(Given::DeviceBox)?.0,
        };
        let first = own.is_first();
        let opened = own.open();
        let (functions, buses): (&[Function], &[Option<Bus>]) =
            opened.map_or((&[], &[]), |(functions, buses, _)| (functions, buses));
        let contents = opened.and_then(|(.., pages)| Contents::read(move |n| word(&pages, n)));
        let devices = || contents.iter().flat_map(Contents::devices);
        let mut machine = Machine {
            buses,
            groups: GROUP.take(None)?,
            bells: BELLS.take(None)?,
            kept: KEPT.take(None)?,
            own,
        };
        let rooms = Rooms {
            functions: FOUND.take(Found::NONE)?,
            pieces: PIECES.take(Piece::NONE)?,
        };
        let all = functions.iter().copied();
        let hz = contents.as_ref().map_or(0, Contents::hz);
        if !first && hz != 0 {
            machine.wait(functions, reply, hz)?;
        }
        // Without one every device is one that is not there.
        let mut manager = match Manager::over(machine, (hz, first), all, devices, rooms) {
            Ok(manager) => manager,
            Err(machine) => Manager::none(machine),
        };
        let mut says = Says::new(Service::of_record(record, TO_LOG), None);
        let counts = opened.is_some().then(|| manager.counts());
        say(&k, &mut says, counts);

        // Its last call: from here on it has time only from who asks.
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        if answer.label != HEARD {
            return None;
        }
        serving.say(started.buffer).ok()?;

        let mut served = ipc::recv(&k, serving.endpoint, reply, FOREVER);
        let mut failed = 0u32;
        loop {
            let Ok(Heard::Message(m)) = served.heard else {
                failed = failed.saturating_add(1);
                if failed > TRIES {
                    return None;
                }
                served = ipc::recv(&k, serving.endpoint, reply, FOREVER);
                continue;
            };
            failed = 0;
            let request = Request {
                badge: m.badge,
                label: m.label,
                count: m.words,
                words: m.first,
            };
            let answer = manager.handle(&request, counter());
            // To map, to read and to write, or to set and to answer; not to
            // hand on.
            let rights = Rights::READ.union(Rights::WRITE);
            let inside = |slot| SlotAddr::within(frames.slot().index(), slot);
            let brings = answer.brings.and_then(inside);
            let brings = brings.map(|slot| [(slot, Transfer::Copy(rights))]);
            let answer = Message {
                label: answer.label,
                words: answer.words(),
                caps: brings.as_ref().map_or(&[], |b| b.as_slice()),
            };
            served = ipc::reply_recv(&k, reply, serving.endpoint, &answer, FOREVER).ok()?;
        }
    }
}
