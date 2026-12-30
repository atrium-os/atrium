//! What a cell's making takes of its memory, over a kernel that keeps
//! the books of untyped memory as the real one does and says yes to
//! the rest.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use crate::devices::DeviceBox;
use crate::grants::Grants;
use crate::memory::{bytes_for, MANAGER, STACK_BITS};
use crate::scheduler::Control;
use crate::starting::{Plan, Time};
use crate::{Own, Root, KEPT_BITS, MOST_CELLS};
use columen_abi::{Access, Error as Status, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_place::{Image, Segment};
use columen_rt::arch::own::Seed;
use columen_rt::buffer::{self, Buffer};
use columen_rt::cap::{Cap, Frame, Kernel};
use columen_rt::ipc::Nobody;
use columen_rt::memory::{Space, Untypeds};
use columen_rt::record::{self, Given, Places, Record, MOST_GIVEN};
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::{Error, Gate, Registers};
use core::sync::atomic::AtomicU64;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::vec::Vec;

/// An untyped object: its size, what is handed out from its start,
/// and the headers at its end.
#[derive(Clone, Copy)]
struct Memory {
    size: u64,
    mark: u64,
    headers: u64,
}

struct Books {
    /// The root task's message buffer.
    buffer: [AtomicU64; buffer::WORDS],
    memory: RefCell<BTreeMap<u64, Memory>>,
    /// The tables of each address space: level and first address.
    tables: RefCell<BTreeSet<(u64, u64, u64)>>,
}

/// The sizes the kernel gives what has one size
/// (`columen_core::kernel`), as powers of two of bytes.
fn bits_of(kind: ObjectType, bits: u64) -> u64 {
    match kind {
        ObjectType::Untyped | ObjectType::Frame => bits,
        ObjectType::CNode => bits + 7,
        ObjectType::Thread | ObjectType::PageTable => 13,
        ObjectType::AddressSpace => 12,
        ObjectType::Endpoint => 8,
        ObjectType::SchedContext => 7,
        ObjectType::Reply => 6,
        other => panic!("{other:?}"),
    }
}

impl Books {
    fn retype(&self, from: u64, r: &Registers) -> Result<(), Status> {
        let kind = ObjectType::from_raw(u8::try_from(r.words[0]).unwrap()).unwrap();
        let size = 1u64 << bits_of(kind, r.words[1]);
        let mut all = self.memory.borrow_mut();
        let memory = all.get_mut(&from).unwrap();
        let start = memory.mark.next_multiple_of(size);
        if start + size + memory.headers + 64 > memory.size {
            return Err(Status::NoMemory);
        }
        memory.mark = start + size;
        memory.headers += 64;
        if kind == ObjectType::Untyped {
            let made = Memory {
                size,
                mark: 0,
                headers: 0,
            };
            all.insert(r.words[2], made);
        }
        Ok(())
    }

    fn map(&self, space: u64, address: u64) -> Result<(), Status> {
        let tables = self.tables.borrow();
        let there = |(level, bits): (u64, u32)| {
            let from = u64::MAX.checked_shl(bits).unwrap_or(0) & address;
            tables.contains(&(space, level, from))
        };
        if [(1, 64), (2, 39), (3, 30), (4, 21)].into_iter().all(there) {
            Ok(())
        } else {
            Err(Status::NotConfigured)
        }
    }
}

impl Gate for Books {
    fn enter(&self, r: &mut Registers) {
        assert_eq!(r.trap, Trap::Call.raw());
        let method = Method::from_raw(MessageInfo::from_raw(r.info).unwrap().label()).unwrap();
        let done = match method {
            Method::UntypedRetype => self.retype(r.capability, r),
            Method::FrameMap => self.map(r.words[0], r.words[1] & !0xfff),
            Method::AddressSpaceMapTable => {
                let table = (r.capability, r.words[2], r.words[1]);
                if self.tables.borrow_mut().insert(table) {
                    Ok(())
                } else {
                    Err(Status::AlreadyMapped)
                }
            }
            _ => Ok(()),
        };
        r.trap = done.err().map_or(0, |e| u64::from(e.raw()));
        r.info = MessageInfo::new(0, 0, 0).unwrap().raw();
    }
}

/// Makes the frame and writes nowhere.
struct Nowhere<'a>(&'a Books);

impl Fill for Nowhere<'_> {
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        _: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        memory.make(&Kernel::new(self.0), slots, bits)
    }
}

/// A root task that has one block of memory.
fn root(books: &Books, bits: u8) -> Root<'_, Books> {
    const BLOCK: SlotAddr = SlotAddr::root(1);
    let at = |n| SlotAddr::root(n);
    let size = 1 << bits;
    books.memory.borrow_mut().insert(
        BLOCK.raw(),
        Memory {
            size,
            mark: 0,
            headers: 0,
        },
    );
    let k = Kernel::new(books).with(Buffer::over(&books.buffer));
    let mut slots: Slots = Slots::of_cnode(2, 9).unwrap();
    let memory = Untypeds::of(Cap::at(BLOCK), bits);
    let nobody = Nobody::make(&k, &memory, &mut slots).unwrap();
    // The way to a list of blocks that a host has: a start record.
    let places = Places {
        trap_page: 0x4000,
        buffer: 0x6000,
        stack: 0x8000,
        stack_end: 0xc000,
    };
    let page = record::write(&places, &[(Given::Memory, 1, u64::from(bits))]).unwrap();
    let words: Vec<u64> = page
        .chunks(8)
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect();
    Root {
        k,
        own: Own {
            root: Cap::at(at(10)),
            thread: Cap::at(at(11)),
            exec: Cap::at(at(13)),
            iommu: Cap::at(at(14)),
            irq: Cap::at(at(15)),
            ports: None,
            trap_page: Cap::at(at(16)),
            core: 0,
        },
        slots,
        memory: Untypeds::of_record(&Record::read(&words).unwrap(), Given::Memory).unwrap(),
        rest: None,
        control: Some(Control::of(Cap::at(at(12)))),
        cores: crate::Cores { count: 1, left: 0 },
        space: Space::new(Cap::at(at(17))),
        grants: Grants::over(18).unwrap(),
        endpoint: Cap::at(at(19)),
        nobody,
        reply: Cap::at(at(20)),
        seed: Seed::of([0; 4]),
        clock: None,
        unsettled: 0,
        devices: DeviceBox::nowhere(),
        cells: [None; MOST_CELLS],
    }
}

/// How many bytes of its memory a cell with this program takes.
fn takes(image: &Image<'_>, slot_bits: u8, memory_bits: u8) -> Result<u64, Error> {
    let books = Books {
        buffer: [const { AtomicU64::new(0) }; buffer::WORDS],
        memory: RefCell::default(),
        tables: RefCell::default(),
    };
    let mut root = root(&books, KEPT_BITS.max(memory_bits + 2));
    let given = [(Given::Block, 9, 24); MOST_GIVEN - 1];
    let plan = Plan {
        number: MANAGER,
        image,
        memory_bits,
        stack_bits: STACK_BITS,
        slot_bits,
        time: Time::Reserve(1, 2),
        given: &given,
    };
    // The other thing the start takes, as large as it can be.
    let (k, memory) = (root.k, &root.memory);
    root.grants
        .give_memory(&k, MANAGER, memory, KEPT_BITS - 2)?;
    let mut block = 0;
    root.make_cell(MANAGER, memory_bits, slot_bits, |root, new| {
        block = new.memory.blocks().next().unwrap().0.slot().raw();
        let (k, page, program) = (root.k, root.own.trap_page, plan.program());
        let mut ledger = root.ledger(MANAGER);
        new.images(&k, &mut ledger, &mut Nowhere(&books), &program)?;
        let ready = new.beside(&k, &mut ledger, page, &program)?;
        Ok((ready, plan.time))
    })?;
    let memory = books.memory.borrow()[&block];
    Ok(memory.mark + memory.headers)
}

/// The estimate the memory manager's memory is chosen by is never
/// less than what its making takes, whatever its program is like, and
/// not so much more that it costs a small machine a size.
#[test]
fn what_a_cell_is_given_is_enough() {
    // Code, constants and data: as built, and other sizes.
    let sizes = [
        [0xa59f, 0x1a10, 0x14_11c0],
        [0x1, 0x1, 0x1],
        [0x2_ffff, 0x1_f001, 0x1f_ffff],
        [0x1_1000, 0xf000, 0x20_1000],
        [0x4_0000, 0x4_0000, 0x4_0000],
    ];
    let mut most = 0;
    for size in sizes {
        // Each part begins at the page after the last, as the linker
        // puts it, so at any page of the largest frame there is.
        for first in 0..16u64 {
            let mut at = 0x20_0000 + (first << 12);
            let segments: Vec<Segment<'_>> = [Access::Exec, Access::Read, Access::Write]
                .into_iter()
                .zip(size)
                .map(|(access, size)| {
                    let segment = Segment {
                        at,
                        size,
                        bytes: &[],
                        access,
                    };
                    at = (at + size).next_multiple_of(0x1000);
                    segment
                })
                .collect();
            let image = Image {
                entry: 0x20_0000,
                segments: &segments,
            };
            for slot_bits in 7..=14 {
                let said = bytes_for(&image, slot_bits, STACK_BITS).unwrap();
                let bits = u8::try_from(said.next_power_of_two().trailing_zeros()).unwrap();
                if size == sizes[0] {
                    // What it is now, on any machine.
                    assert!(bits <= KEPT_BITS - 2, "{slot_bits}: {said:#x}");
                }
                let took = takes(&image, slot_bits, bits);
                let took = took.unwrap_or_else(|e| panic!("{size:x?} {slot_bits}: {e:?}"));
                assert!(
                    took <= said,
                    "{size:x?} {slot_bits}: {took:#x} of {said:#x}"
                );
                most = most.max(took * 100 / said);
            }
        }
    }
    // The books do count: something came near to it.
    assert!(most > 50, "{most}");
}

/// Each server's reserve is on a core that runs, on as many as there
/// are, and the parts that are told the scheduler are where they are.
#[test]
fn reserves_are_on_different_cores() {
    use crate::{loader::LOADER, memory::MANAGER, scheduler::SCHEDULER};
    let books = Books {
        buffer: [const { AtomicU64::new(0) }; buffer::WORDS],
        memory: RefCell::default(),
        tables: RefCell::default(),
    };
    let mut root = root(&books, 20);
    for count in 1..=6u32 {
        for (own, left) in (0..count).flat_map(|own| (0..1u64 << count).map(move |l| (own, l))) {
            if left >> own & 1 == 1 {
                continue;
            }
            root.own.core = own;
            root.cores = crate::Cores { count, left };
            let running = count - left.count_ones();
            let on = [SCHEDULER, MANAGER, LOADER].map(|server| root.reserve_core(server));
            assert_eq!(on[0], own);
            assert!(on.iter().all(|core| *core < count && left >> core & 1 == 0));
            let mut different = on.to_vec();
            different.sort_unstable();
            different.dedup();
            assert_eq!(
                different.len(),
                usize::try_from(running.min(3)).unwrap(),
                "{count} {left:b} {own}"
            );
            // 7 for the scheduler and 13 for each of the others.
            for core in 0..count {
                let parts = [7, 13, 13];
                let there = on.iter().zip(parts).filter(|(at, _)| **at == core);
                let there: u32 = there.map(|(_, parts)| parts).sum();
                let whole = left >> core & 1 == 1;
                assert_eq!(root.out_on(core), if whole { 100 } else { there });
            }
        }
    }
}
