//! The machine's I/O ports: a range is only ever narrowed, by whatever
//! call a capability is made with (kernel spec §7.4).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Accept, Error, Give, Kind, Progress, Rights, SlotRef, State, EVERY_PORT};

type S = State<20, 16>;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
/// The owner's copy, a driver's eight ports, and two free slots.
const OWNER: SlotRef = SlotRef {
    cnode: S::ROOT_CNODE,
    index: 2,
};
const COM: u16 = 3;
const FREE: u16 = 4;
const SPARE: u16 = 5;
const VIA: u16 = 6;

fn ports(first: u64, count: u64) -> u64 {
    first | count << 16
}

fn world() -> S {
    let mut s = S::boot_full(20).unwrap().with_io_ports().unwrap();
    let every = s.io_ports_slot().unwrap();
    assert_eq!(s.cap(every).unwrap().unwrap().badge, EVERY_PORT);
    s.copy_owner(every, OWNER, Rights::ALL).unwrap();
    s.mint(OWNER, root(COM), Rights::ALL, ports(0x3f8, 8))
        .unwrap();
    s.check().unwrap();
    s
}

#[test]
fn no_call_that_makes_a_capability_widens_a_range() {
    let mut s = world();
    let held = |s: &S, at: u16| s.cap(root(at)).unwrap().map(|c| c.badge);
    // Mint: wider at the front, at the back, on both sides, beside it,
    // all of them, one that wraps, and words that say no range.
    for wide in [
        ports(0x3f7, 9),
        ports(0x3f8, 9),
        ports(0x3f7, 1),
        ports(0x400, 1),
        ports(0x3f0, 0x20),
        EVERY_PORT,
        ports(0xffff, 2),
        ports(0x3f8, 0),
        ports(0x3f8, 8) | 1 << 40,
        ports(0x3f8, 1 << 47),
        u64::MAX,
        0,
    ] {
        let before = s.clone();
        assert_eq!(
            s.mint(root(COM), root(FREE), Rights::ALL, wide),
            Err(Error::BadArgument),
            "{wide:#x}"
        );
        assert_eq!(s, before);
    }
    // One inside it, or it again, is made, and never the owner's.
    for narrow in [ports(0x3f8, 8), ports(0x3ff, 1), ports(0x3f9, 3)] {
        s.mint(root(COM), root(FREE), Rights::ALL, narrow).unwrap();
        s.check().unwrap();
        let made = s.cap(root(FREE)).unwrap().unwrap();
        assert_eq!(made.badge, narrow);
        assert!(!made.rights.contains(Rights::REVOKE));
        // And what is made from that is inside that.
        assert_eq!(
            s.mint(root(FREE), root(SPARE), Rights::ALL, EVERY_PORT),
            Err(Error::BadArgument)
        );
        if narrow != ports(0x3f8, 8) {
            assert_eq!(
                s.mint(root(FREE), root(SPARE), Rights::ALL, ports(0x3f8, 8)),
                Err(Error::BadArgument)
            );
        }
        assert_eq!(s.delete(root(FREE), 9), Ok(Progress::Done));
    }
    // Copy, an owner's copy and Move keep the range.
    s.copy(root(COM), root(FREE), Rights::READ).unwrap();
    assert_eq!(held(&s, FREE), Some(ports(0x3f8, 8)));
    s.move_cap(root(FREE), root(SPARE)).unwrap();
    assert_eq!(held(&s, SPARE), Some(ports(0x3f8, 8)));
    assert_eq!(s.delete(root(SPARE), 9), Ok(Progress::Done));
    s.copy_owner(OWNER, root(FREE), Rights::ALL).unwrap();
    assert_eq!(held(&s, FREE), Some(EVERY_PORT));
    assert_eq!(s.delete(root(FREE), 9), Ok(Progress::Done));
    // So does a message, which copies or moves.
    s.retype(U, Kind::Endpoint, 0, &[root(VIA)]).unwrap();
    let copied = Give::Copy(Rights::READ);
    for (give, kept) in [(copied, true), (Give::Move, false)] {
        s.send(
            root(VIA),
            &[(root(COM), give)],
            root(VIA),
            &[root(FREE)],
            Accept::ANY,
        )
        .unwrap();
        s.check().unwrap();
        assert_eq!(held(&s, FREE), Some(ports(0x3f8, 8)));
        assert_eq!(held(&s, COM).is_some(), kept);
        if kept {
            assert_eq!(s.delete(root(FREE), 9), Ok(Progress::Done));
        }
    }
    // Nobody makes the object itself.
    assert_eq!(
        s.retype(U, Kind::IoPorts, 0, &[root(SPARE)]),
        Err(Error::WrongKind)
    );
    // And what was handed out goes with the owner's revoke.
    assert_eq!(s.revoke(OWNER, 99), Ok(Progress::Done));
    assert_eq!(held(&s, FREE), None);
    s.check().unwrap();
}

#[test]
fn an_access_needs_every_port_it_touches_and_the_right() {
    let mut s = world();
    let read = |s: &S, at: u16, port, width| s.may_reach_ports(root(at), (port, width), false);
    for port in 0x3f0..0x410u64 {
        for width in 0..9 {
            let inside = (port..port + width).all(|p| (0x3f8..0x400).contains(&p));
            let fits = matches!(width, 1 | 2 | 4) && inside;
            assert_eq!(
                read(&s, COM, port, width).is_ok(),
                fits,
                "{port:#x} {width}"
            );
        }
    }
    assert_eq!(read(&s, OWNER.index, 0xffff, 1), Ok(()));
    assert_eq!(read(&s, OWNER.index, 0xffff, 2), Err(Error::BadArgument));
    assert_eq!(read(&s, OWNER.index, u64::MAX, 1), Err(Error::BadArgument));
    s.copy(root(COM), root(FREE), Rights::READ).unwrap();
    s.copy(root(COM), root(SPARE), Rights::WRITE).unwrap();
    let at = (0x3f8, 1);
    assert_eq!(s.may_reach_ports(root(FREE), at, false), Ok(()));
    assert_eq!(
        s.may_reach_ports(root(FREE), at, true),
        Err(Error::NoRights)
    );
    assert_eq!(s.may_reach_ports(root(SPARE), at, true), Ok(()));
    assert_eq!(
        s.may_reach_ports(root(SPARE), at, false),
        Err(Error::NoRights)
    );
    assert_eq!(s.may_reach_ports(U, at, false), Err(Error::WrongKind));
}
