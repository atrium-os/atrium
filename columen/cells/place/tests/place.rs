//! A program is where it says, with its bytes, and nobody can write
//! what may be run or is only read.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use columen_abi::arguments::NO_SLOT;
use columen_abi::{Access, Error as Status, MessageInfo, Method, ObjectType, SlotAddr};
use columen_place::{place, Image, Into, Segment};
use columen_rt::cap::{Cap, ExecGrant, Frame, Kernel};
use columen_rt::memory::{Space, Untypeds};
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::{Error, Gate, Registers};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

const GRANT: u32 = 7;
const TICKETS: u32 = 1000;

#[derive(Clone, Default, Debug)]
struct Made {
    bits: u64,
    sealed: bool,
    bytes: Vec<u8>,
    ticket: Option<u64>,
    mapped: Option<(u64, u64)>,
}

/// A kernel of frames. The tables are always there.
#[derive(Default)]
struct Small {
    frames: RefCell<BTreeMap<u64, Made>>,
    /// How often a seal still says `Busy`.
    busy: Cell<u32>,
}

impl Gate for Small {
    fn enter(&self, r: &mut Registers) {
        let Some(method) = MessageInfo::from_raw(r.info).and_then(|i| Method::from_raw(i.label()))
        else {
            r.trap = 0;
            return;
        };
        let mut frames = self.frames.borrow_mut();
        r.trap = 0;
        match method {
            Method::UntypedRetype => {
                assert_eq!(r.words[0], u64::from(ObjectType::Frame.raw()));
                let made = Made {
                    bits: r.words[1],
                    ..Made::default()
                };
                assert!(frames.insert(r.words[2], made).is_none());
            }
            Method::FrameSeal if self.busy.get() != 0 => {
                self.busy.set(self.busy.get() - 1);
                r.trap = u64::from(Status::Busy.raw());
            }
            Method::FrameSeal => frames.get_mut(&r.capability).unwrap().sealed = true,
            Method::ExecGrantEndorse => {
                let frame = frames.get_mut(&r.words[0]).unwrap();
                assert!(frame.sealed && frame.ticket.is_none());
                frame.ticket = Some(r.words[1]);
            }
            Method::FrameMap => {
                let (address, access) = (r.words[1] & !0xfff, r.words[1] & 0xfff);
                let frame = frames.get_mut(&r.capability).unwrap();
                assert_eq!(address % (1 << frame.bits), 0, "not its size's multiple");
                assert_eq!(r.words[2], frame.ticket.unwrap_or(NO_SLOT));
                assert!(frame.mapped.replace((address, access)).is_none());
            }
            other => panic!("{}", other.name()),
        }
    }
}

/// Puts the bytes beside the frame, where a test can look at them.
struct Beside<'a>(&'a Small);

impl Fill for Beside<'_> {
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        let frame: Cap<Frame> = memory.make(&Kernel::new(self.0), slots, bits)?;
        let mut frames = self.0.frames.borrow_mut();
        let made = frames.get_mut(&frame.slot().raw()).unwrap();
        assert!(made.bits == u64::from(bits) && bytes.len() <= 1 << bits);
        made.bytes = bytes.to_vec();
        Ok(frame)
    }
}

fn run(gate: &Small, image: &Image<'_>) -> Result<(), Error> {
    let k = Kernel::new(gate);
    let memory = Untypeds::of(Cap::at(SlotAddr::root(5)), 24);
    let mut slots: Slots = Slots::of_cnode(6, 9).unwrap();
    let mut space = Space::new(Cap::at(SlotAddr::root(8)));
    let grant: Cap<ExecGrant> = Cap::at(SlotAddr::root(GRANT));
    let mut ticket = TICKETS;
    let mut into = Into {
        memory: &memory,
        slots: &mut slots,
        space: &mut space,
    };
    place(&k, image, &mut into, &mut Beside(gate), |_, frame| {
        ticket += 1;
        grant.endorse(&k, frame, SlotAddr::root(ticket))
    })
}

#[test]
fn a_program_is_where_it_says() {
    let bytes: Vec<u8> = (0..=250u8).cycle().take(0x2_3456).collect();
    let segment = |at, size, length: usize, access| Segment {
        at,
        size,
        bytes: &bytes[..length],
        access,
    };
    let segments = [
        // Up to a multiple of 64 KiB, one whole, and a rest.
        segment(0x20_e000, 0x1_5678, 0x1_5678, Access::Exec),
        segment(0x22_4000, 10, 10, Access::Read),
        // Written, and longer than its bytes; then all noughts.
        segment(0x23_0000, 0x2_9001, 0x2_3456, Access::Write),
        segment(0x26_0000, 0x3000, 0, Access::Write),
        // Nothing at all.
        segment(0x28_0000, 0, 0, Access::Read),
    ];
    let image = Image {
        entry: 0x20_e000,
        segments: &segments,
    };
    let gate = Small::default();
    gate.busy.set(3);
    run(&gate, &image).unwrap();

    let frames = gate.frames.borrow();
    let mut there: BTreeMap<u64, (u64, Vec<u8>)> = BTreeMap::new();
    for made in frames.values() {
        let (address, access) = made.mapped.expect("a frame for nothing");
        // What may be written is not sealed, and all else is; what
        // may be run has a ticket, and nothing else has.
        assert_eq!(made.sealed, access != u64::from(Access::Write.raw()));
        assert_eq!(
            made.ticket.is_some(),
            access == u64::from(Access::Exec.raw())
        );
        let mut whole = made.bytes.clone();
        whole.resize(1 << made.bits, 0);
        for (n, page) in whole.chunks(0x1000).enumerate() {
            let at = address + 0x1000 * u64::try_from(n).unwrap();
            assert!(there.insert(at, (access, page.to_vec())).is_none());
        }
    }
    let mut pages = 0;
    for s in &segments {
        let mut whole = s.bytes.to_vec();
        let size = usize::try_from(s.size).unwrap();
        whole.resize(size.next_multiple_of(0x1000), 0);
        for (n, page) in whole.chunks(0x1000).enumerate() {
            let at = s.at + 0x1000 * u64::try_from(n).unwrap();
            assert_eq!(there[&at], (u64::from(s.access.raw()), page.to_vec()));
            pages += 1;
        }
    }
    assert_eq!(there.len(), pages);
    // 8 KiB, 64 KiB, 16 KiB; one page; twice 64 KiB, 32, 8; 8 and 4.
    assert_eq!(frames.len(), 10);
}

#[test]
fn a_segment_that_cannot_be_is_refused() {
    let bad = Err(Error::Kernel(Status::BadArgument));
    let bytes = [1u8; 20];
    for (at, size) in [
        (0x20_0000, 19),
        (u64::MAX - 0xfff, 20),
        (0x20_0000, u64::MAX),
    ] {
        let gate = Small::default();
        let image = Image {
            entry: 0,
            segments: &[Segment {
                at,
                size,
                bytes: &bytes,
                access: Access::Read,
            }],
        };
        assert_eq!(run(&gate, &image), bad);
        assert!(gate.frames.borrow().is_empty());
    }
}
