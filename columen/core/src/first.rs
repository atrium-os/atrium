//! What only the boot does, and what a thread's registers are to the
//! kernel proper (hardware layer design §5b, H3-5 and H3-6).
//!
//! The first cell is built by the kernel's own calls, the same ones
//! any later cell is built with, but for one thing: the bytes of its
//! image have to get into frames, and no thread runs yet that could
//! map them and write. [`Kernel::write_frame`] does that. It is not
//! a call: it needs a [`First`], of which a kernel gives out one,
//! once, and which cannot be copied; whoever builds the first cell
//! drops it when the cell is built. After that nothing writes a
//! frame's memory but what a mapping lets through, and every
//! mapping is counted (review finding C4-4).
//!
//! A thread's registers are words the kernel proper keeps and never
//! reads: what they mean, and which values a thread may have, is the
//! hardware layer's to say, before they are written and again on
//! every way out of the kernel.

use crate::cores::Hardware;
use crate::handle::Header;
use crate::kernel::{has, Kernel, SlotName, Stop, THREAD_EXTENDED, THREAD_REGISTERS};
use crate::mem::{Fault, Mem, Phys};
use crate::wait::Answered;
use columen_abi::{Access, Error, ObjectType, Rights};

/// The words of a thread's body that are for its general registers.
pub const REGISTER_WORDS: usize = 256;
const _: () = assert!(THREAD_REGISTERS + 256 * 8 == THREAD_EXTENDED);

/// The right to write into frames while the first cell is built. A
/// kernel gives one, once ([`Kernel::first_cell`]).
#[derive(Debug)]
pub struct First(());

impl<M: Mem> Kernel<M> {
    /// The right to build the first cell: once, and never again.
    pub fn first_cell(&mut self) -> Option<First> {
        core::mem::take(&mut self.first).then_some(First(()))
    }

    /// Write `value` to word `word` of the frame named by the
    /// capability in `frame`, as a thread could that mapped it
    /// writable: the capability carries the read and write rights,
    /// the frame is not sealed and is no device's. And nothing has it
    /// mapped or had until a core forgets: the capability is the only
    /// one to the frame and records no mapping. What is written is
    /// seen by nobody until it is mapped.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (also for a device
    /// frame), `NoRights`, `Sealed`; `AlreadyMapped` also where
    /// another capability to the frame exists; `BadArgument` for a
    /// word beyond the frame.
    pub fn write_frame(
        &mut self,
        _first: &First,
        frame: SlotName,
        word: u64,
        value: u64,
    ) -> Result<(), Stop> {
        let at = self.validate(frame)?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if cap.kind != ObjectType::Frame || cap.device.is_some() {
            return Err(Error::WrongKind.into());
        }
        // The page the kernel publishes is written by the kernel's
        // own step and by nothing a caller names, this included.
        if cap.object.is_published(&self.mem)? {
            return Err(Error::WrongKind.into());
        }
        if !has(cap.rights, Rights::READ.union(Rights::WRITE)) {
            return Err(Error::NoRights.into());
        }
        let f = cap.object;
        if f.is_sealed(&self.mem)? {
            return Err(Error::Sealed.into());
        }
        // A mapping belongs to a capability, so with this the only
        // one and nothing mapped by it there is none; one that was
        // removed counts until every core has forgotten it.
        if f.caps(&self.mem)? != 1
            || at.mapping(&self.mem)?.is_some()
            || self.lingers(&cap, Access::Read)?
            || self.lingers(&cap, Access::Write)?
            || self.lingers(&cap, Access::Exec)?
        {
            return Err(Error::AlreadyMapped.into());
        }
        let words = 1u64
            .checked_shl(u32::from(f.bits(&self.mem)?))
            .map_or(0, |bytes| bytes >> 3);
        if word >= words {
            return Err(Error::BadArgument.into());
        }
        let place = f
            .body(&self.mem)?
            .word(word)
            .ok_or(Fault::Corrupt(f.at()))?;
        Ok(self.mem.store(place, value)?)
    }

    /// The thread, and where its registers are kept, for the
    /// capability in `thread` with the owner's right and `more`: a
    /// thread that is not started, or one that waits for its fault
    /// to be answered (kernel spec §4.3a), which no end of that wait
    /// gives an answer, so that what is written here is what it runs
    /// with.
    fn registers_of_stopped<H: Hardware>(
        &mut self,
        hw: &mut H,
        thread: SlotName,
        more: Rights,
    ) -> Result<(Header, Phys), Stop> {
        let at = self.validate(thread)?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if cap.kind != ObjectType::Thread {
            return Err(Error::WrongKind.into());
        }
        if !has(cap.rights, Rights::REVOKE.union(more)) {
            return Err(Error::NoRights.into());
        }
        let t = cap.object;
        // A thread that may run has its registers on a core, or will
        // before the caller looks again: what is kept here is not
        // what it has, and what is written here would be lost.
        if t.is_started(&self.mem)? && !self.fault_wait(t)? {
            return Err(Error::NotReady.into());
        }
        // A thread that ran may still have them on the core it ran
        // on: they come home first.
        self.bring_home(hw, t)?;
        Ok((t, self.registers_at(t)?))
    }

    /// Where a thread's general registers are kept: for the hardware
    /// layer, which saves them there when the thread leaves a core
    /// and loads them when it enters one.
    ///
    /// # Errors
    /// A `Fault` if the thread does not read as one.
    pub fn registers_at(&self, thread: Header) -> Result<Phys, Fault> {
        let bad = Fault::Corrupt(thread.at());
        if thread.kind(&self.mem)? != ObjectType::Thread {
            return Err(bad);
        }
        thread
            .body(&self.mem)?
            .raw()
            .checked_add(THREAD_REGISTERS)
            .and_then(Phys::new)
            .ok_or(bad)
    }

    /// `Thread.WriteRegisters`: the thread named by the capability in
    /// `thread` has these registers when it next runs. Needs the
    /// write right and the owner's right, and a thread that has not
    /// been resumed, or has been suspended. The words are kept as
    /// given, if the machine `H` says a thread may have them
    /// ([`Hardware::registers_ok`]): no caller can leave that out.
    /// They are checked again on the way out of the kernel.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `NotReady` for a thread that may run and does not wait for its
    /// fault to be answered; `BadArgument` for more
    /// than [`REGISTER_WORDS`] words, or words the machine refuses;
    /// `Busy` while another core still has the thread's registers.
    pub fn write_registers<H: Hardware>(
        &mut self,
        hw: &mut H,
        thread: SlotName,
        words: &[u64],
    ) -> Result<(), Stop> {
        if words.len() > REGISTER_WORDS || !H::registers_ok(words) {
            return Err(Error::BadArgument.into());
        }
        let (t, area) = self.registers_of_stopped(hw, thread, Rights::WRITE)?;
        for (i, word) in (0u64..).zip(words) {
            let place = area.word(i).ok_or(Fault::BadAddress(area.raw()))?;
            self.mem.store(place, *word)?;
        }
        // The owner's write wins over an answer the thread has not
        // had yet, which would be written over these when it runs
        // (rule S-1f). A fault's wait has none, and the message it
        // carries is the fault's, which its handler is still to
        // read.
        if !t.is_started(&self.mem)? {
            t.set_answer(&mut self.mem, None)?;
            t.set_message(&mut self.mem, None)?;
            // Nor is it told, with a later answer, of what the
            // program it was had yet to hear (review finding
            // C-IPC-6).
            t.set_untold(&mut self.mem, Answered::Whole)?;
        }
        Ok(())
    }

    /// `Thread.ReadRegisters`: the registers the thread named by the
    /// capability in `thread` had when it last ran, or was last
    /// given. Needs the read right and the owner's right, and a
    /// thread that has not been resumed, or has been suspended.
    ///
    /// # Errors
    /// As [`Kernel::write_registers`].
    pub fn read_registers<H: Hardware>(
        &mut self,
        hw: &mut H,
        thread: SlotName,
        words: &mut [u64],
    ) -> Result<(), Stop> {
        if words.len() > REGISTER_WORDS {
            return Err(Error::BadArgument.into());
        }
        let (_, area) = self.registers_of_stopped(hw, thread, Rights::READ)?;
        for (i, word) in (0u64..).zip(words) {
            let place = area.word(i).ok_or(Fault::BadAddress(area.raw()))?;
            *word = self.mem.load(place)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    use super::REGISTER_WORDS;
    use crate::check::Keys;
    use crate::cores::Hardware;
    use crate::handle::Header;
    use crate::kernel::{Boot, Kernel, SlotName, Stop, BOOT_UNTYPED_INDEX};
    use crate::mem::{ArrayMem, Mem, Phys};
    use crate::wait::Answered;
    use columen_abi::{Access, Error, ObjectType, Rights};

    const BASE: u64 = 0x10_0000;
    const KEYS: Keys = Keys::new(0x1357_9bdf_0246_8ace, 0x0f1e_2d3c_4b5a_6978);
    const WORDS: usize = 0x2_2000 / 8;
    type M = ArrayMem<WORDS>;
    const FILL: u64 = 0x5a5a_5a5a_5a5a_5a5a;

    const FRAME: u32 = 3;
    const THREAD: u32 = 4;
    const SPACE: u32 = 5;
    const TABLES: u32 = 6;
    const COPY: u32 = 10;
    const SCHED: u32 = 13;
    const AT: u64 = 0x40_0000;

    /// A machine whose threads may have any registers but those
    /// that begin with `REFUSED`.
    struct Any;
    const REFUSED: u64 = 0xbad0_bad0_bad0_bad0;

    impl Hardware for Any {
        fn interrupt(&mut self, _: u64) {}
        fn forget<N: Mem>(&mut self, _: &N, _: u32, _: Header, _: u64, _: u8) {}
        fn forget_space<N: Mem>(&mut self, _: &N, _: u32, _: Header) {}
        fn device_forget<N: Mem>(&mut self, _: &N, _: Header, _: &crate::GroupSet, _: u64, _: u8) {}
        fn device_forget_domain<N: Mem>(&mut self, _: &N, _: Header, _: &crate::GroupSet) {}
        fn device_set<N: Mem>(&mut self, _: &N, _: u16, _: Option<(Header, Header)>) {}
        fn device_wait(&mut self, _: u64) {}
        fn load_root<N: Mem>(&mut self, _: &N, _: u32, _: Option<(Header, Header)>) {}
        fn load_registers<N: Mem>(&mut self, _: &N, _: u32, _: Header) {}
        fn unload_registers<N: Mem>(&mut self, _: &N, _: u32, _: Option<Header>) {}
        fn wake(&mut self, _: u64) {}
        fn timer(&mut self, _: u32, _: Option<u64>) {}
        fn retime(&mut self, _: u64) {}
        fn deliver<N: Mem>(&mut self, _: &N, _: u32, _: Header, _: Result<u64, Error>) {}
        fn registers_ok(words: &[u64]) -> bool {
            words.first() != Some(&REFUSED)
        }
        fn irq_set(&mut self, _: &crate::object::Irq, _: bool) {}
        fn irq_forget(&mut self, _: &crate::object::Irq) {}
    }

    struct World {
        k: Kernel<M>,
        root: Header,
    }

    impl World {
        fn name(&self, index: u32) -> SlotName {
            SlotName {
                cnode: self.root,
                index,
            }
        }

        fn object(&self, index: u32) -> Header {
            let at = self.k.slot(self.name(index)).unwrap();
            self.k.cap(at).unwrap().unwrap().object
        }

        fn refused<T: core::fmt::Debug>(r: Result<T, Stop>) -> Error {
            match r {
                Err(Stop::Refused(e)) => e,
                other => panic!("{other:?}"),
            }
        }
    }

    /// A frame, a thread, and an address space with tables down to
    /// where a page at `AT` goes.
    fn world() -> World {
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let boot = Boot {
            root_header: at(0x2_0800),
            root_body: at(0x2_0000),
            root_slot_bits: 4,
            untyped_header: at(0x2_0840),
            untyped_base: at(0),
            untyped_bits: 17,
            controls: None,
            sched_control: Some(at(0x2_0880)),
            devices: &[],
            cores: None,
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: Some(crate::Published {
                header: at(0x2_08c0),
                page: at(0x2_1000),
            }),
            groups: None,
            owned: &[],
            more: &[],
        };
        let control = boot.sched_control_index();
        let (k, root) = Kernel::boot(M::new(at(0), FILL), KEYS, boot).unwrap();
        let mut w = World { k, root };
        let untyped = w.name(BOOT_UNTYPED_INDEX);
        for (kind, index) in [
            (ObjectType::Frame, FRAME),
            (ObjectType::Thread, THREAD),
            (ObjectType::AddressSpace, SPACE),
            (ObjectType::PageTable, TABLES),
            (ObjectType::PageTable, TABLES + 1),
            (ObjectType::PageTable, TABLES + 2),
            (ObjectType::PageTable, TABLES + 3),
            (ObjectType::SchedContext, SCHED),
        ] {
            let dst = w.name(index);
            let bits = if kind == ObjectType::Frame { 12 } else { 0 };
            w.k.retype(untyped, kind, bits, &[dst]).unwrap();
        }
        let space = w.name(SPACE);
        for (level, vaddr) in [(1u8, 0), (2, 0), (3, 0), (4, AT)] {
            let table = w.name(TABLES + u32::from(level) - 1);
            w.k.map_table(table, space, vaddr, level).unwrap();
        }
        let (thread, sched) = (w.name(THREAD), w.name(SCHED));
        w.k.bind_sched(thread, sched).unwrap();
        w.k.configure_sched(w.name(control), sched, true).unwrap();
        w
    }

    /// An untyped object's two marks share a word. A pair that does
    /// not fit it is refused and nothing is written: no bit of one
    /// ever lands in the other.
    #[test]
    fn the_marks_of_an_untyped_object_are_stored_whole_or_not_at_all() {
        let mut w = world();
        let at = w.k.slot(w.name(BOOT_UNTYPED_INDEX)).unwrap();
        let u = w.k.cap(at).unwrap().unwrap().object;
        let was = (u.watermark(&w.k.mem).unwrap(), u.clean(&w.k.mem).unwrap());
        assert!(was.0 > 0 && was.1 == was.0);
        let most = (1u64 << 23) - 8;
        for bad in [
            // Clean below the watermark.
            (was.0, was.0 - 8),
            // Further ahead than the field holds, by one and by far.
            (was.0, was.0 + most + 8),
            (0, 1 << 40),
            // A watermark beyond any untyped object.
            (1 << 41, 1 << 41),
        ] {
            assert_eq!(
                u.set_marks(&mut w.k.mem, bad),
                Err(crate::Fault::Corrupt(u.at())),
                "{bad:?}"
            );
            let now = (u.watermark(&w.k.mem).unwrap(), u.clean(&w.k.mem).unwrap());
            assert_eq!(now, was, "after {bad:?}");
        }
        // The most that fits comes back as it went in.
        for good in [(was.0, was.0 + most), (1 << 40, 1 << 40), (0, 0), was] {
            u.set_marks(&mut w.k.mem, good).unwrap();
            let now = (u.watermark(&w.k.mem).unwrap(), u.clean(&w.k.mem).unwrap());
            assert_eq!(now, good);
        }
    }

    #[test]
    fn the_right_to_build_the_first_cell_is_given_once() {
        let mut w = world();
        assert!(w.k.first_cell().is_some());
        assert!(w.k.first_cell().is_none());
        assert!(w.k.first_cell().is_none());
        // A copy of the kernel's state made afterwards gives none
        // either.
        assert!(w.k.clone().first_cell().is_none());
    }

    #[test]
    fn a_frame_nobody_sees_is_written_word_by_word() {
        let mut w = world();
        let first = w.k.first_cell().unwrap();
        let frame = w.name(FRAME);
        let body = w.object(FRAME).body(w.k.mem()).unwrap();
        let before = w.k.mem().clone();
        for (word, value) in [(0, 0x1111), (1, 0x2222), (511, u64::MAX)] {
            w.k.write_frame(&first, frame, word, value).unwrap();
            assert_eq!(w.k.mem().load(body.word(word).unwrap()), Ok(value));
        }
        // Those three words and no other changed.
        let mut expected = before;
        for (word, value) in [(0, 0x1111), (1, 0x2222), (511, u64::MAX)] {
            expected.store(body.word(word).unwrap(), value).unwrap();
        }
        assert_eq!(*w.k.mem(), expected);
        // Beyond the frame: its next word is somebody else's.
        for word in [512, 513, 1 << 20, u64::MAX] {
            assert_eq!(
                World::refused(w.k.write_frame(&first, frame, word, 7)),
                Error::BadArgument
            );
        }
        assert_eq!(*w.k.mem(), expected);
    }

    #[test]
    fn a_frame_is_written_only_through_the_one_capability_that_could_map_it_writable() {
        let mut w = world();
        let first = w.k.first_cell().unwrap();
        let (frame, copy, space) = (w.name(FRAME), w.name(COPY), w.name(SPACE));
        let start = w.k.mem().clone();
        let refused = |w: &mut World, slot: SlotName, why: Error| {
            let before = w.k.mem().clone();
            assert_eq!(World::refused(w.k.write_frame(&first, slot, 0, 7)), why);
            assert_eq!(*w.k.mem(), before, "{why:?}");
        };
        // The page the kernel publishes: not this way either.
        let published = (1..16u32)
            .map(|index| w.name(index))
            .find(|name| {
                let at = w.k.slot(*name).unwrap();
                let cap = w.k.cap(at).unwrap();
                cap.is_some_and(|c| c.object.is_published(w.k.mem()) == Ok(true))
            })
            .unwrap();
        refused(&mut w, published, Error::WrongKind);
        // No capability, and capabilities to other things.
        refused(&mut w, copy, Error::EmptySlot);
        let none = SlotName {
            cnode: w.root,
            index: 16,
        };
        refused(&mut w, none, Error::InvalidSlot);
        for other in [THREAD, SPACE, TABLES, BOOT_UNTYPED_INDEX] {
            let other = w.name(other);
            refused(&mut w, other, Error::WrongKind);
        }
        // A capability that could not map it writable; and while it
        // is there, the full one is not the only one.
        for mask in [Rights::READ, Rights::WRITE, Rights::NONE] {
            w.k.copy(frame, copy, mask).unwrap();
            refused(&mut w, copy, Error::NoRights);
            refused(&mut w, frame, Error::AlreadyMapped);
            w.k.delete(copy, 100).unwrap();
        }
        w.k.copy(frame, copy, Rights::READ.union(Rights::WRITE))
            .unwrap();
        refused(&mut w, copy, Error::AlreadyMapped);
        refused(&mut w, frame, Error::AlreadyMapped);
        w.k.delete(copy, 100).unwrap();
        // Mapped, with whatever access.
        for access in [Access::Read, Access::Write] {
            w.k.map(frame, space, AT, access, None).unwrap();
            refused(&mut w, frame, Error::AlreadyMapped);
            w.k.unmap(frame).unwrap();
        }
        // After all of that it is written as before.
        assert_eq!(*w.k.mem(), start);
        w.k.write_frame(&first, frame, 5, 9).unwrap();
        // Sealed: for good.
        w.k.seal(frame).unwrap();
        refused(&mut w, frame, Error::Sealed);
    }

    /// What a fault for want of an entry is held against (review
    /// finding A64-9): the tables as they are at that moment, for that
    /// access and that page alone.
    #[test]
    fn a_program_reaches_what_is_mapped_now_and_as_it_is_mapped() {
        const ALL: [Access; 3] = [Access::Read, Access::Write, Access::Exec];
        let mut w = world();
        let (frame, space) = (w.name(FRAME), w.name(SPACE));
        let of = w.object(SPACE);
        let can = |w: &World, at: u64| ALL.map(|a| w.k.reached(of, at, a).unwrap());
        for (access, wanted) in [
            (Access::Read, [true, false, false]),
            (Access::Write, [true, true, false]),
        ] {
            // The tables are there and the page is not.
            assert_eq!(can(&w, AT), [false; 3]);
            w.k.map(frame, space, AT, access, None).unwrap();
            assert_eq!(can(&w, AT), wanted);
            assert_eq!(can(&w, AT + 0xfff), wanted);
            // The pages beside it, places without a table at each
            // level, and what is no program's.
            for other in [
                AT - 1,
                AT + 0x1000,
                AT + (1 << 21),
                AT + (1 << 30),
                AT + (1 << 39),
                AT + (1 << 47),
                AT + (1 << 48),
                u64::MAX,
            ] {
                assert_eq!(can(&w, other), [false; 3], "{other:#x}");
            }
            w.k.unmap(frame).unwrap();
        }
        assert_eq!(can(&w, AT), [false; 3]);
        // Nobody asks: no core runs anything.
        assert!(w.k.reaches_now(0, AT, Access::Read).is_err());
    }

    /// An entry in use is never made another, not even one with more
    /// rights to the same page (review of be9afe21c): that a fault for
    /// want of a right says so of the entry that is there now rests on
    /// it. It is taken out, or it stays.
    #[test]
    fn an_entry_in_use_never_becomes_another() {
        use crate::pte::{index, Format};
        use crate::Fault;
        type Arch = <M as Mem>::Arch;
        let mut w = world();
        let (frame, space) = (w.name(FRAME), w.name(SPACE));
        w.k.map(frame, space, AT, Access::Read, None).unwrap();
        let mut table = w.object(SPACE).top(w.k.mem(), w.k.keys).unwrap().unwrap();
        let mut last = index(AT, 1).unwrap();
        for level in 2..=4 {
            let raw = table.below(w.k.mem(), last).unwrap();
            table = Header::from_link(w.k.mem(), w.k.keys, raw).unwrap();
            last = index(AT, level).unwrap();
        }
        let reads = table.entry(w.k.mem(), last).unwrap();
        let page = w.object(FRAME).body(w.k.mem()).unwrap().raw();
        let writes = Format::Cpu.leaf_entry::<Arch>(page, 4, true, false, false);
        let corrupt = Err(Fault::Corrupt(table.at()));
        for entry in [writes, reads] {
            assert_eq!(table.set_entry(&mut w.k.mem, last, entry, 0), corrupt);
            assert_eq!(table.entry(w.k.mem(), last), Ok(reads));
        }
        assert_eq!(table.set_entry(&mut w.k.mem, last, 0, 0), Ok(()));
        assert_eq!(table.set_entry(&mut w.k.mem, last, writes, 0), Ok(()));
    }

    #[test]
    fn a_threads_registers_are_kept_where_only_they_are() {
        let mut w = world();
        let thread = w.name(THREAD);
        let body = w.object(THREAD).body(w.k.mem()).unwrap();
        assert_eq!(
            w.k.registers_at(w.object(THREAD)).unwrap().raw(),
            body.raw() + 2048
        );
        assert!(w.k.registers_at(w.object(FRAME)).is_err());
        let before = w.k.mem().clone();
        let given: [u64; REGISTER_WORDS] = core::array::from_fn(|i| 0xabc0_0000 + i as u64);
        w.k.write_registers(&mut Any, thread, &given).unwrap();
        let mut expected = before;
        for (i, word) in given.iter().enumerate() {
            let at = Phys::new(body.raw() + 2048 + 8 * i as u64).unwrap();
            assert!(at.raw() < body.raw() + 4096);
            expected.store(at, *word).unwrap();
        }
        assert_eq!(*w.k.mem(), expected);
        let mut got = [0u64; REGISTER_WORDS];
        w.k.read_registers(&mut Any, thread, &mut got).unwrap();
        assert_eq!(got, given);
        // Fewer words: the first ones, and the rest stay.
        w.k.write_registers(&mut Any, thread, &[1, 2, 3]).unwrap();
        // What the machine refuses is not kept, and nothing of it.
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, thread, &[REFUSED, 7, 7, 7])),
            Error::BadArgument
        );
        let mut got = [0u64; 5];
        w.k.read_registers(&mut Any, thread, &mut got).unwrap();
        assert_eq!(got, [1, 2, 3, 0xabc0_0003, 0xabc0_0004]);
        // One word more would be the first of the extended registers.
        let before = w.k.mem().clone();
        let many = [7u64; REGISTER_WORDS + 1];
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, thread, &many)),
            Error::BadArgument
        );
        let mut many = [7u64; REGISTER_WORDS + 1];
        assert_eq!(
            World::refused(w.k.read_registers(&mut Any, thread, &mut many)),
            Error::BadArgument
        );
        assert_eq!(*w.k.mem(), before);
    }

    #[test]
    fn registers_are_the_owners_to_read_and_write_and_only_of_a_stopped_thread() {
        let mut w = world();
        let (thread, copy) = (w.name(THREAD), w.name(COPY));
        w.k.write_registers(&mut Any, thread, &[1, 2]).unwrap();
        let mut out = [0u64; 2];
        // A copy is never the owner's.
        w.k.copy(thread, copy, Rights::ALL).unwrap();
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, copy, &[9, 9])),
            Error::NoRights
        );
        assert_eq!(
            World::refused(w.k.read_registers(&mut Any, copy, &mut out)),
            Error::NoRights
        );
        w.k.delete(copy, 100).unwrap();
        // The owner's with one of the two rights does the one thing.
        let owner_with = |w: &mut World, mask: Rights| {
            w.k.copy_owner(thread, copy, mask).unwrap();
        };
        owner_with(&mut w, Rights::REVOKE.union(Rights::READ));
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, copy, &[9, 9])),
            Error::NoRights
        );
        w.k.read_registers(&mut Any, copy, &mut out).unwrap();
        assert_eq!(out, [1, 2]);
        w.k.delete(copy, 100).unwrap();
        owner_with(&mut w, Rights::REVOKE.union(Rights::WRITE));
        let mut out = [0u64; 2];
        assert_eq!(
            World::refused(w.k.read_registers(&mut Any, copy, &mut out)),
            Error::NoRights
        );
        assert_eq!(out, [0, 0]);
        w.k.write_registers(&mut Any, copy, &[1, 2]).unwrap();
        w.k.delete(copy, 100).unwrap();
        // Other things, and nothing.
        for other in [FRAME, SPACE, SCHED] {
            let other = w.name(other);
            assert_eq!(
                World::refused(w.k.write_registers(&mut Any, other, &[9])),
                Error::WrongKind
            );
            assert_eq!(
                World::refused(w.k.read_registers(&mut Any, other, &mut out)),
                Error::WrongKind
            );
        }
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, copy, &[9])),
            Error::EmptySlot
        );
        // A thread that may run: neither, until it is suspended.
        w.k.resume(thread).unwrap();
        let running = w.k.mem().clone();
        assert_eq!(
            World::refused(w.k.write_registers(&mut Any, thread, &[9, 9])),
            Error::NotReady
        );
        assert_eq!(
            World::refused(w.k.read_registers(&mut Any, thread, &mut out)),
            Error::NotReady
        );
        assert_eq!(*w.k.mem(), running);
        w.k.suspend(thread).unwrap();
        w.k.read_registers(&mut Any, thread, &mut out).unwrap();
        assert_eq!(out, [1, 2]);
        // What the program it was had yet to be told with its next
        // answer goes with the owner's write: the program it is made
        // into is told nothing of it (review finding C-IPC-6).
        let t = w.object(THREAD);
        w.k.tell_later(t, Answered::Nobody).unwrap();
        w.k.read_registers(&mut Any, thread, &mut out).unwrap();
        assert_eq!(w.k.untold_of(t), Ok(Answered::Nobody));
        w.k.write_registers(&mut Any, thread, &[3, 4]).unwrap();
        assert_eq!(w.k.untold_of(t), Ok(Answered::Whole));
    }
}
