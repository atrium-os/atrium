//! Sheets, written and read through a window, over a gate that does
//! what a mapping does: what the window's place holds is the frame's
//! from the `Map` to the `Unmap`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use columen_abi::{Access, Error as Status, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_rt::cap::{Cap, Kernel};
use columen_rt::memory::{Space, Untypeds};
use columen_rt::sheets::{Paper, Sheets, SHEET};
use columen_rt::slots::Slots;
use columen_rt::window::Window;
use columen_rt::{Error, Gate, Registers};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

#[repr(align(65536))]
struct Place([Cell<u8>; SHEET]);

struct Machine<'a> {
    place: &'a Place,
    frames: RefCell<BTreeMap<u64, Vec<u8>>>,
    /// Which frame is there, and for what.
    mapped: Cell<Option<(u64, Access)>>,
    maps: Cell<usize>,
}

impl Machine<'_> {
    fn there(&self) -> Vec<u8> {
        self.place.0.iter().map(Cell::get).collect()
    }

    fn method(&self, method: Method, r: &Registers) -> Result<(), Status> {
        match method {
            Method::UntypedRetype => {
                if r.words[0] == u64::from(ObjectType::Frame.raw()) {
                    assert_eq!(1 << r.words[1], SHEET);
                    let new = self.frames.borrow_mut().insert(r.words[2], vec![0; SHEET]);
                    assert!(new.is_none());
                }
            }
            Method::FrameMap => {
                assert_eq!(self.mapped.get(), None);
                let access = Access::from_raw((r.words[1] & 0xfff) as u8).unwrap();
                assert_eq!(
                    (r.words[1] & !0xfff) as usize,
                    self.place.0.as_ptr() as usize
                );
                for (to, from) in self
                    .place
                    .0
                    .iter()
                    .zip(&self.frames.borrow()[&r.capability])
                {
                    to.set(*from);
                }
                self.mapped.set(Some((r.capability, access)));
                self.maps.set(self.maps.get() + 1);
            }
            Method::FrameUnmap => {
                let (frame, access) = self.mapped.take().expect("nothing is mapped");
                assert_eq!(frame, r.capability);
                let there = self.there();
                let mut frames = self.frames.borrow_mut();
                if access == Access::Read {
                    assert!(frames[&frame] == there, "written where it is only read");
                }
                frames.insert(frame, there);
                for byte in &self.place.0 {
                    byte.set(0xaa);
                }
            }
            other => panic!("{}", other.name()),
        }
        Ok(())
    }
}

impl Gate for Machine<'_> {
    fn enter(&self, r: &mut Registers) {
        assert_eq!(r.trap, Trap::Call.raw());
        let method = Method::from_raw(MessageInfo::from_raw(r.info).unwrap().label()).unwrap();
        r.trap = self
            .method(method, r)
            .err()
            .map_or(0, |e| u64::from(e.raw()));
        r.info = MessageInfo::new(0, 0, 0).unwrap().raw();
    }
}

#[test]
fn what_is_written_is_read_wherever_the_sheets_meet() {
    let place = Box::new(Place([const { Cell::new(0xaa) }; SHEET]));
    let gate = Machine {
        place: &place,
        frames: RefCell::default(),
        mapped: Cell::new(None),
        maps: Cell::new(0),
    };
    let k = Kernel::new(&gate);
    let mut memory: Untypeds<2> = Untypeds::none();
    let block = |n| Cap::at(SlotAddr::root(n));
    let none = Error::Kernel(Status::NoMemory);
    let made = Sheets::begin(&k, &memory, 9, 2);
    assert_eq!(made.err(), Some(none), "from no memory");
    assert!(memory.add(block(6), 22) && memory.add(block(5), 21));
    assert!(!memory.add(block(7), 21));
    // Smallest first, however they came.
    let bits: Vec<u8> = memory.blocks().map(|(_, bits)| bits).collect();
    assert_eq!(bits, [21, 22]);

    let mut sheets = Sheets::begin(&k, &memory, 9, 2).unwrap();
    assert_eq!(
        (sheets.bytes(), sheets.frame_on_a_host(0).is_none()),
        (0, true)
    );
    for n in 1..=3 {
        sheets.add(&k, &memory).unwrap();
        assert_eq!(sheets.bytes(), n * SHEET);
        let slot = SlotAddr::within(9, n as u32).unwrap();
        assert_eq!(sheets.frame_on_a_host(n - 1).unwrap().slot(), slot);
    }
    assert_eq!(sheets.add(&k, &memory), Err(Error::NoSlot));
    assert!(sheets.frame_on_a_host(3).is_none());

    let mut space = Space::new(Cap::at(SlotAddr::root(1)));
    let mut slots: Slots = Slots::of_cnode(3, 4).unwrap();
    let address = place.0.as_ptr().expose_provenance() as u64;
    // SAFETY: the gate does what the kernel does as far as the window
    // can tell: the place is ordinary memory that holds the frame's
    // bytes from a `Map` to the `Unmap`, and nothing else uses it in
    // between.
    let window = unsafe { Window::over(k, address, &mut space, &memory, &mut slots) };
    let mut window = window.unwrap();

    let mut want = vec![0u8; 3 * SHEET];
    let mut byte = 0u8;
    let end = 3 * SHEET;
    for (at, length, sheets_met) in [
        (0, 1, 1),
        (SHEET - 1, 1, 1),
        (SHEET, 9, 1),
        (SHEET - 3, 6, 2),
        (100, 2 * SHEET, 3),
        (end - 5, 5, 1),
        (0, end, 3),
        (SHEET, SHEET, 1),
    ] {
        let bytes: Vec<u8> = (0..length)
            .map(|_| {
                byte = byte.wrapping_mul(5).wrapping_add(17);
                byte
            })
            .collect();
        let before = gate.maps.get();
        window.write(&sheets, at as u64, &bytes).unwrap();
        assert_eq!(gate.maps.get() - before, sheets_met, "{at} {length}");
        want[at..at + length].copy_from_slice(&bytes);
        for (at, length) in [(at, length), (0, end), (at / 2, length)] {
            let mut found = vec![0; length];
            window.read(&sheets, at as u64, &mut found).unwrap();
            assert!(found == want[at..at + length], "{at} {length}");
        }
        assert_eq!(gate.mapped.get(), None);
    }
    // Beyond the end nothing is mapped, and nothing is done in part.
    let bad = Err(Error::Kernel(Status::BadArgument));
    let before = gate.maps.get();
    for (at, length) in [(end, 1), (end - 4, 5), (usize::MAX, 1), (0, end + 1)] {
        assert_eq!(window.write(&sheets, at as u64, &vec![1; length]), bad);
        assert_eq!(window.read(&sheets, at as u64, &mut vec![0; length]), bad);
    }
    assert_eq!(gate.maps.get(), before);
}
