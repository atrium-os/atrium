//! The manager over functions that do what real ones may: they are
//! dirty after a driver, forget where their registers are in a reset, and
//! say nothing for a while. Every write is held against what may be
//! written then.
use super::*;
use crate::calls::REGISTERS;
use std::boxed::Box;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const DISK: u32 = 0x1042_1af4;
const NEAR: u32 = 0x9999_1234;
const HZ: u64 = 1_000_000;
const MILLI: u64 = HZ / 1000;

const FIRST: u16 = 0x40;
const FAR: u16 = 0x100;
/// It has more registers than there can be pieces of.
const LARGE: u16 = 0x30;
const WIDE: u32 = 0x5555_1234;
const DISKS: [u16; 2] = [0x10, 0x11];

/// A function as it is.
#[derive(Clone)]
struct Fun {
    page: Page,
    command: u32,
    /// Where its registers are, and where they were at the start.
    bases: [u32; 6],
    firmware: [u32; 6],
    rom: u32,
    reset: Option<Reset>,
    /// How long it is away for a reset, and until when it is.
    long: u64,
    away: u64,
    /// A driver has used it since its last reset.
    dirty: bool,
    /// It does not let go of memory; of its first base address only so
    /// many bits can be written.
    stubborn: bool,
    bits: u32,
    /// Its ROM can't be turned off.
    keeps_rom: bool,
}

impl Fun {
    /// Its base addresses after a reset: which kind each is, stays.
    fn forgot(&self) -> [u32; 6] {
        let mut all = self.firmware.map(|base| base & 0xf);
        for n in 1..6 {
            if all[n - 1] & 7 == 4 {
                all[n] = 0;
            }
        }
        all
    }

    /// Those that anything ever answers at.
    fn but_ports(&self, bases: [u32; 6]) -> [u32; 6] {
        let kinds = self.forgot();
        core::array::from_fn(|n| if kinds[n] & 1 != 0 { 0 } else { bases[n] })
    }

    fn new(page: Page, bases: [u32; 6]) -> Fun {
        Fun {
            page,
            command: 7,
            bases,
            firmware: bases,
            rom: 0xfff0_0001,
            reset: None,
            long: 0,
            away: 0,
            dirty: true,
            stubborn: false,
            bits: u32::MAX,
            keeps_rom: false,
        }
    }
}

#[derive(Default)]
struct World {
    now: u64,
    all: BTreeMap<u16, Fun>,
    /// Of each range's slot, how much of it is made.
    made: BTreeMap<u32, u64>,
    /// The frames there are: the slot of the range, from where, how large.
    frames: Vec<(u32, u64, u8)>,
    /// Those that a driver has a copy of.
    out: BTreeSet<u32>,
    /// Frames can't be taken back.
    stuck: bool,
}

#[derive(Clone)]
struct Model(Rc<RefCell<World>>);

/// The slots of the ranges in the box, by hand: whose each is.
const SLOTS: [(u32, u16, u8, u64, u8); 6] = [
    (5, FIRST, 0, 0xfe00_0000, 16),
    (6, FIRST, 2, 0x40_0000_0000, 22),
    (7, FAR, 1, 0xfd00_0000, 12),
    (8, DISKS[0], 0, 0xfc00_0000, 14),
    (9, 0x41, 0, 0xfb00_0000, 14),
    (10, LARGE, 0, 0xa000_0000, 27),
];

impl Space for Model {
    fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32> {
        assert!(at < pci::SPACE && at % 4 == 0);
        let world = self.0.borrow();
        let fun = world.all.get(&number).filter(|_| segment == 0)?;
        Some(match at {
            // It has been back for a while before it is ready.
            0 if world.now < fun.away && world.now + 100 * MILLI >= fun.away => 0xffff_0001,
            _ if world.now < fun.away => u32::MAX,
            0x04 => fun.page.0[1] | fun.command,
            0x10..0x28 => fun.bases[usize::from(at - 0x10) / 4],
            0x30 => fun.rom,
            _ => fun.page.0[usize::from(at / 4)],
        })
    }

    fn write(&mut self, segment: u16, number: u16, at: u16, word: u32) -> Option<()> {
        let mut world = self.0.borrow_mut();
        let now = world.now;
        let out = world.out.iter().any(|f| owner(&world, *f) == number);
        let fun = world.all.get_mut(&number).filter(|_| segment == 0)?;
        assert_eq!(fun.command, 0, "it is not off");
        assert!(now >= fun.away, "it is away");
        match at {
            0x10..0x28 => {
                let n = usize::from(at - 0x10) / 4;
                let ports = fun.forgot()[n] & 1 != 0;
                assert!(word == fun.firmware[n] || ports, "it is put somewhere else");
                fun.bases[n] = if n == 0 { word & fun.bits } else { word };
            }
            0x30 => {
                assert_eq!(word, 0);
                fun.rom = if fun.keeps_rom { fun.rom } else { word };
            }
            _ => {
                assert_eq!(Some(Reset { at, word }), fun.reset);
                assert!(!out, "somebody has its registers");
                (fun.dirty, fun.rom) = (false, 1);
                fun.bases = fun.forgot();
                fun.away = now + fun.long;
            }
        }
        Some(())
    }

    fn write_command(&mut self, segment: u16, number: u16, command: u16) -> Option<()> {
        let mut world = self.0.borrow_mut();
        let fun = world.all.get_mut(&number).filter(|_| segment == 0)?;
        let command = u32::from(command);
        assert!(
            [0, 2, fun.command & !4].contains(&command),
            "{command:#x} is written"
        );
        assert_eq!(command & 4, 0);
        if command & 2 != 0 && fun.command & 2 == 0 {
            assert_eq!(
                (fun.but_ports(fun.bases), fun.rom & 1),
                (fun.but_ports(fun.firmware), 0),
                "it is elsewhere"
            );
        }
        fun.command = command | if fun.stubborn { fun.command & 4 } else { 0 };
        Some(())
    }
}

fn owner(world: &World, frame: u32) -> u16 {
    let slot = world.frames[frame as usize].0;
    SLOTS.iter().find(|s| s.0 == slot).unwrap().1
}

impl Ranges for Model {
    fn make(&mut self, (range, size): (u32, u8), bits: u8) -> Option<u32> {
        let mut world = self.0.borrow_mut();
        assert_eq!(SLOTS.iter().find(|s| s.0 == range).unwrap().4, size);
        let size = 1u64 << size;
        let from = world.made.entry(range).or_default();
        // As the kernel does it.
        let at = from.next_multiple_of(1 << bits);
        *from = at + (1 << bits);
        assert!(*from <= size);
        world.frames.push((range, at, bits));
        Some(world.frames.len() as u32 - 1)
    }

    fn take_back(&mut self, frame: u32) -> Option<()> {
        let mut world = self.0.borrow_mut();
        if world.stuck {
            return None;
        }
        world.out.remove(&frame);
        Some(())
    }
}

fn express(ids: u32, more: &[(u16, u32)]) -> Page {
    let mut all = vec![(0x40, 0x10)];
    all.extend_from_slice(more);
    let mut page = Page::plain(ids).chain(&all);
    page.put(0x44, 1 << 28);
    page
}

/// Two of one kind, of which one shares its group with a function that
/// can't be made out; a disk with two functions in one group and no
/// reset; a bridge alone and one before a device.
fn functions() -> (Vec<Function>, World) {
    let mut bad = Page::plain(0x0001_8086);
    bad.put(0x0c, 5 << 16);
    let mut bridge = Page::plain(0x0002_8086);
    bridge.put(0x0c, 1 << 16);
    // Its table is in the fourth page of its first range, and the bits of
    // those that wait in the ninth.
    let mut first = express(EDU, &[(0x80, 99 << 16 | 0x11)]);
    first.put(0x84, 0x3800);
    first.put(0x88, 0x8000);
    first.put(0xff0, 0x7777);
    let mut first = Fun::new(first, [0xfe00_0000, 0x1001, 0x0000_000c, 0x40, 0, 0]);
    let mut far = Page::plain(NEAR).chain(&[(0x60, 3 << 24 | 0x13)]);
    far.put(0x64, 0);
    let mut far = Fun::new(far, [0, 0xfd00_0000, 0, 0, 0, 0]);
    (first.reset, first.long) = (
        Some(Reset {
            at: 0x48,
            word: 1 << 15,
        }),
        20 * MILLI,
    );
    (far.reset, far.long) = (Some(Reset { at: 0x64, word: 1 }), 250 * MILLI);
    let disk = |base| Fun::new(Page::plain(DISK), [base, 0, 0, 0, 0, 0]);
    let plain = |page| Fun::new(page, [0; 6]);
    let all = [
        (FIRST, 9, first),
        (0x08, 1, plain(Page::plain(EDU))),
        (0x09, 1, plain(bad)),
        (DISKS[0], 2, disk(0xfc00_0000)),
        (DISKS[1], 2, disk(0)),
        (0x18, 3, plain(bridge.clone())),
        (0x20, 4, plain(bridge)),
        (
            LARGE,
            12,
            Fun::new(Page::plain(WIDE), [0xa000_0000, 0, 0, 0, 0, 0]),
        ),
        (FAR, 4, far),
    ];
    let functions = all.iter().map(|(n, group, _)| function(0, *n, *group));
    let functions = functions.collect();
    let all = all.into_iter().map(|(n, _, fun)| (n, fun)).collect();
    let world = World {
        all,
        now: 5000,
        ..World::default()
    };
    (functions, world)
}

fn devices() -> impl Iterator<Item = Device> {
    SLOTS
        .into_iter()
        .map(|(slot, number, bar, base, bits)| Device {
            slot,
            base,
            bits,
            ..range(number, bar)
        })
}

struct Bench {
    functions: Vec<Function>,
    model: Model,
    manager: Manager<'static, Model>,
}

impl Bench {
    fn new() -> Bench {
        Bench::with(|_| ())
    }

    /// Of a machine that is changed first.
    fn with(change: impl FnOnce(&mut World)) -> Bench {
        let (mut functions, mut world) = functions();
        change(&mut world);
        // One the kernel keeps is not looked at.
        functions.push(Function {
            group: None,
            ..function(0, 0x1ff, 0)
        });
        let model = Model(Rc::new(RefCell::new(world)));
        let manager = Bench::manager(&functions, &model, true);
        Bench {
            functions,
            model,
            manager,
        }
    }

    fn manager(functions: &[Function], model: &Model, first: bool) -> Manager<'static, Model> {
        let rooms = Rooms {
            functions: Box::leak(vec![Found::NONE; ROWS].into_boxed_slice()),
            pieces: Box::leak(vec![Piece::NONE; ALL_PIECES].into_boxed_slice()),
        };
        // As the program does.
        let all = functions.iter().copied();
        for _ in 0..BACK_MILLIS {
            if Manager::are_back(model, all.clone()) {
                break;
            }
            model.0.borrow_mut().now += MILLI;
        }
        let manager = Manager::over(model.clone(), (HZ, first), all, devices, rooms);
        let manager = manager.ok().unwrap();
        let world = model.0.borrow();
        for (n, fun) in &world.all {
            let bridge = [0x18, 0x20].contains(n);
            assert_eq!(fun.command & 4 != 0, bridge || fun.stubborn, "{n:#x}");
        }
        manager
    }

    /// The box is taken back, and the next manager has it.
    fn next(&mut self) {
        let mut world = self.model.0.borrow_mut();
        world.out.clear();
        world.made.clear();
        world.frames.clear();
        drop(world);
        self.manager = Bench::manager(&self.functions, &self.model, false);
    }

    fn ask(&mut self, badge: u64, label: u16, words: &[u64]) -> (u16, Vec<u64>) {
        let answer = self.asked(badge, label, words);
        (answer.label, answer.words().to_vec())
    }

    fn asked(&mut self, badge: u64, label: u16, words: &[u64]) -> Answer {
        let mut all = [0; 6];
        all[..words.len()].copy_from_slice(words);
        let request = Request {
            badge,
            label,
            count: words.len() as u8,
            words: all,
        };
        let now = self.model.0.borrow().now;
        let answer = self.manager.handle(&request, now);
        if let Some(frame) = answer.frame {
            self.model.0.borrow_mut().out.insert(frame);
        }
        answer
    }

    fn now(&self) -> u64 {
        self.model.0.borrow().now
    }

    fn sleep(&mut self, millis: u64) {
        self.model.0.borrow_mut().now += millis * MILLI;
    }

    fn once(&mut self, number: u64, of: (u64, u32, u64), had: u64) -> (u16, Vec<u64>) {
        let words = [number, of.0, of.1.into(), of.2, had];
        self.ask(SUPERVISOR, EXPECT, &words)
    }

    /// As the supervisor asks: until it is no longer to come later.
    fn expect_as(&mut self, number: u64, of: (u64, u32, u64), had: u64) -> u16 {
        for _ in 0..12 {
            let (label, words) = self.once(number, of, had);
            if label == DONE {
                self.is_given(words[0] as u16, had);
            }
            if label != LATER {
                return label;
            }
            self.sleep(100);
        }
        panic!("it never comes");
    }

    fn expect(&mut self, number: u64, ids: u32, which: u64) -> u16 {
        self.expect_as(number, (PCI, ids, which), 0)
    }

    /// Whoever is given it now finds it as it was at the beginning, or
    /// stops it.
    fn is_given(&self, number: u16, had: u64) {
        let mut world = self.model.0.borrow_mut();
        let fun = world.all.get_mut(&number).unwrap();
        assert!(fun.now_quiet() || had == HAD_IT | STOPS_IT, "{number:#x}");
        assert_eq!(
            (fun.command, fun.but_ports(fun.bases)),
            (2, fun.but_ports(fun.firmware))
        );
        fun.dirty = true;
    }

    fn change(&self, number: u16, change: impl FnOnce(&mut Fun)) {
        change(self.model.0.borrow_mut().all.get_mut(&number).unwrap());
    }
}

impl Fun {
    /// One without a reset is so only for its first driver: nothing else
    /// here sees whether it had one.
    fn now_quiet(&self) -> bool {
        !self.dirty || self.reset.is_none()
    }
}

fn badge(number: u64, rights: u32) -> u64 {
    InstanceBadge::new(number, rights).unwrap().raw()
}

/// The `start`th instance of an entry.
fn instance(start: u64, entry: u64) -> u64 {
    start << ENTRY_BITS | entry
}

const REFUSES: (u16, Vec<u64>) = (REFUSED, Vec::new());

#[test]
fn a_driver_has_its_own_device_and_no_other() {
    let mut b = Bench::new();
    let counts = b.manager.counts();
    assert_eq!((counts.functions, counts.bad, counts.given), (9, 1, 5));
    let (one, two) = (instance(1, 3), instance(2, 4));
    // Before it is said, it has nothing.
    assert_eq!(b.ask(badge(one, MAY_CLAIM), CLAIM, &[]), REFUSES);
    // The first of the two is in a group with one that says nonsense, and
    // the second is the second still.
    assert_eq!(b.expect(one, EDU, 0), ABSENT);
    assert_eq!(b.expect(one, EDU, 1), DONE);
    assert_eq!(b.expect(one, EDU, 2), ABSENT);
    // On something that is no PCI this one knows nothing.
    assert_eq!(b.once(one, (PCI_AT + 1, EDU, 1), 0).0, ABSENT);
    let claimed = b.ask(badge(one, MAY_CLAIM), CLAIM, &[]);
    assert_eq!(
        claimed,
        (
            DONE,
            vec![EDU.into(), CLASS.into(), 0b101, 100, FIRST.into()]
        )
    );
    let config = |at: u64| [at];
    assert_eq!(
        b.ask(badge(one, MAY_CLAIM), CONFIG, &config(0xff0)),
        (DONE, vec![0x7777])
    );
    for at in [1, 2, 0xffe, 0x1000, 1 << 16, u64::MAX] {
        assert_eq!(b.ask(badge(one, MAY_CLAIM), CONFIG, &config(at)), REFUSES);
    }
    // Neither without the right, nor another, nor the next of the same
    // entry, nor whoever is nobody.
    for who in [
        badge(one, 0),
        badge(one, !MAY_CLAIM & 0xf_ffff),
        badge(two, MAY_CLAIM),
        badge(instance(2, 3), MAY_CLAIM),
        0,
    ] {
        assert_eq!(b.ask(who, CLAIM, &[]), REFUSES);
        assert_eq!(b.ask(who, CONFIG, &config(0)), REFUSES);
        assert_eq!(b.ask(who, REGISTERS, &[0]), REFUSES);
        assert_eq!(b.ask(who, EXPECT, &[two, PCI, DISK.into(), 0, 0]), REFUSES);
        assert_eq!(b.ask(who, LEAVE, &[one]), REFUSES);
    }
    // A second for the same, one after the other in the same group, and a
    // bridge.
    assert_eq!(b.expect(two, EDU, 1), ABSENT);
    assert_eq!(b.expect(two, DISK, 0), DONE);
    assert_eq!(b.expect(two, DISK, 0), DONE, "said again");
    assert_eq!(b.expect(instance(3, 5), DISK, 1), ABSENT);
    assert_eq!(b.expect(instance(3, 5), 0x0002_8086, 0), ABSENT);
    // Behind a bridge is a device like any other.
    assert_eq!(b.expect(instance(3, 5), NEAR, 0), DONE);
    // One with too many pieces is nobody's.
    assert_eq!(b.expect(instance(1, 9), WIDE, 0), ABSENT);
    assert_eq!(b.manager.counts().bad, 2);
    // The next of an entry has it once the one before has left.
    assert_eq!(b.expect(instance(4, 3), EDU, 1), REFUSED);
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, DONE);
    assert_eq!(b.ask(badge(one, MAY_CLAIM), CLAIM, &[]), REFUSES);
    assert_eq!(b.expect(instance(4, 3), EDU, 1), DONE);
    assert_eq!(b.ask(badge(instance(4, 3), MAY_CLAIM), CLAIM, &[]).0, DONE);
    // Numbers no instance has.
    assert_eq!(b.expect(3, DISK, 1), REFUSED);
    assert_eq!(b.expect(1 << 44, DISK, 1), REFUSED);
}

#[test]
fn one_can_be_named_by_its_place() {
    let mut b = Bench::new();
    let one = instance(1, 0);
    let at = |ids: u32, number: u16| (PCI_AT, ids, place_of(0, number));
    // One of the kind that is somewhere else, and what is there but says
    // that it is another.
    assert_eq!(b.expect_as(one, at(EDU, FAR), 0), ABSENT);
    assert_eq!(b.expect_as(one, at(DISK, FIRST), 0), ABSENT);
    let elsewhere = (PCI_AT, EDU, place_of(1, FIRST));
    assert_eq!(b.expect_as(one, elsewhere, 0), ABSENT);
    assert_eq!(b.expect_as(one, at(EDU, FIRST), 0), DONE);
    // The same as by its numbers.
    assert_eq!(b.expect(instance(1, 1), EDU, 1), ABSENT);
}

#[test]
fn a_function_named_twice_is_no_machine() {
    let over = |mut functions: Vec<Function>, more: &[Function], room: usize| {
        functions.extend_from_slice(more);
        let model = Model(Rc::new(RefCell::new(self::functions().1)));
        let rooms = Rooms {
            functions: &mut vec![Found::NONE; room],
            pieces: &mut [],
        };
        Manager::over(model, (HZ, true), functions.into_iter(), devices, rooms).is_ok()
    };
    let all = || functions().0;
    assert!(over(all(), &[], 9));
    assert!(!over(all(), &[function(0, FIRST, 77)], 10));
    // Nor one with more than there are rows.
    assert!(!over(all(), &[], 8));
}

#[test]
fn registers_come_without_what_no_driver_may_have() {
    let mut b = Bench::new();
    let one = instance(1, 3);
    assert_eq!(b.expect(one, EDU, 1), DONE);
    let me = badge(one, MAY_CLAIM);
    let mut all = Vec::new();
    while let (DONE, words) = b.ask(me, REGISTERS, &[all.len() as u64]) {
        all.push((words[0], words[1], words[2]));
    }
    // The table is 1600 bytes in the fourth page, and the bits 16 in the
    // ninth.
    let pages = [
        (0, 0x0000, 13),
        (0, 0x2000, 12),
        (0, 0x4000, 14),
        (0, 0x9000, 12),
        (0, 0xa000, 13),
        (0, 0xc000, 14),
        (2, 0x0000, 21),
        (2, 0x20_0000, 21),
    ];
    assert_eq!(all, pages);
    // And each frame is what is said of it.
    for (n, (range, from, bits)) in pages.into_iter().enumerate() {
        let frame = b.asked(me, REGISTERS, &[n as u64]).frame.unwrap();
        let slot = if range == 0 { 5 } else { 6 };
        let world = b.model.0.borrow();
        assert_eq!(world.frames[frame as usize], (slot, from, bits as u8));
    }
    for n in [8, u64::MAX] {
        assert_eq!(b.ask(me, REGISTERS, &[n]), REFUSES);
    }
    // They are made once.
    let made = b.model.0.borrow().frames.len();
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, DONE);
    assert!(b.model.0.borrow().out.is_empty());
    assert_eq!(b.expect(instance(2, 3), EDU, 1), DONE);
    assert_eq!(b.model.0.borrow().frames.len(), made);
}

#[test]
fn a_range_is_cut_into_all_its_pages() {
    let mut random = Random(0x3141_5926_5358_9793);
    for _ in 0..20_000 {
        let bits = 8 + random.below(18) as u8;
        let size = 1u64 << bits;
        let mut place = || Place {
            range: random.below(2) as u8,
            offset: random.below(size) as u32 & !7,
        };
        let (table, waiting) = (place(), place());
        let count = 1 + random.below(2048) as u16;
        let interrupts = Interrupts::Table {
            count,
            table,
            waiting,
        };
        let bytes = [
            (table, u64::from(count) * 16),
            (waiting, u64::from(count).div_ceil(64) * 8),
        ];
        let mine = |(place, _): &&(Place, u64)| place.range == 0;
        let may_not = |from: u64, end: u64| {
            let mut all = bytes.iter().filter(mine);
            all.any(|(p, long)| u64::from(p.offset) < end && from < u64::from(p.offset) + long)
        };
        let mut end = 0;
        for cut in crate::cut::cuts(interrupts, 0, bits) {
            let long = 1u64 << cut.bits;
            assert_eq!((cut.from, cut.from % long), (end, 0));
            assert!((12..=21).contains(&cut.bits));
            end += long;
            assert_eq!(cut.free, !may_not(cut.from, end), "{interrupts:?} {cut:?}");
            assert!(cut.free || cut.bits == 12);
            // No larger one would have been right.
            let larger = cut.from..cut.from + 2 * long;
            let could = cut.free
                && cut.bits < 21
                && cut.from % (2 * long) == 0
                && larger.end <= size
                && !may_not(larger.start, larger.end);
            assert!(!could, "{interrupts:?} {cut:?}");
        }
        assert_eq!(end, if bits < 12 { 0 } else { size });
        // Whether it fits in at all.
        let ends = |(p, long): &(Place, u64)| u64::from(p.offset) + long;
        let fits = bytes.iter().all(|b| b.0.range == 0 && ends(b) <= size);
        let there = |n: u8| (n == 0).then_some(size);
        assert_eq!(interrupts.lies_in(there), fits);
    }
}

#[test]
fn a_device_is_reset_between_two_drivers() {
    let mut b = Bench::new();
    // Nothing but what reaches memory was touched before somebody wants
    // it.
    assert!(b.model.0.borrow().all[&FIRST].dirty);
    assert_eq!(b.model.0.borrow().all[&FIRST].command, 3);
    let of = (PCI, EDU, 1);
    let one = instance(1, 0);
    assert_eq!(b.once(one, of, 0).0, LATER);
    b.sleep(99);
    assert_eq!(b.once(one, of, 0).0, LATER, "too early");
    b.sleep(1);
    assert_eq!(b.once(one, of, 0), (DONE, vec![FIRST.into()]));
    b.is_given(FIRST, 0);
    assert_eq!(b.ask(badge(one, MAY_CLAIM), REGISTERS, &[0]).0, DONE);
    // Off as soon as it has left.
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, DONE);
    assert_eq!(b.model.0.borrow().all[&FIRST].command, 0);
    assert_eq!(b.expect(instance(2, 0), EDU, 1), DONE);
    // A new manager resets it too, whoever has it.
    b.next();
    assert_eq!(b.expect(instance(3, 0), EDU, 1), DONE);
    // Whoever comes while it is being reset for another has to look
    // elsewhere, and not when that one never came back for it.
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[instance(3, 0)]).0, DONE);
    assert_eq!(b.once(instance(4, 0), of, 0).0, LATER);
    b.sleep(500);
    assert_eq!(b.once(instance(1, 2), of, 0).0, ABSENT);
    b.sleep(500);
    assert_eq!(b.once(instance(1, 2), of, 0).0, DONE);
    b.is_given(FIRST, 0);
    // One that comes while a function is away waits for it.
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[instance(1, 2)]).0, DONE);
    assert_eq!(b.once(instance(5, 0), of, 0).0, LATER);
    let from = b.now();
    b.next();
    // It waited for that one, and for no longer.
    assert!((20 * MILLI..30 * MILLI).contains(&(b.now() - from)));
    assert_eq!(b.manager.counts().bad, 1);
    assert_eq!(b.expect(instance(5, 0), EDU, 1), DONE);
    // The slow one: away for a quarter of a second, and then for longer
    // than anybody waits.
    let slow = instance(1, 1);
    assert_eq!(b.expect(slow, NEAR, 0), DONE);
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[slow]).0, DONE);
    b.change(FAR, |fun| fun.long = 1100 * MILLI);
    assert_eq!(b.expect(slow, NEAR, 0), ABSENT);
    b.sleep(10_000);
    assert_eq!(b.expect(slow, NEAR, 0), ABSENT, "it is given up");
}

#[test]
fn one_without_a_reset_is_only_whose_it_was() {
    let mut b = Bench::new();
    let of = (PCI, DISK, 0);
    let stops = HAD_IT | STOPS_IT;
    // The first time whoever wants it has it.
    assert_eq!(b.once(instance(1, 0), of, 0).0, DONE);
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[instance(1, 0)]).0, DONE);
    for had in [0, HAD_IT, STOPS_IT] {
        assert_eq!(b.once(instance(2, 0), of, had).0, ABSENT);
    }
    assert_eq!(b.once(instance(2, 0), of, stops).0, DONE);
    // To a manager that is not the first every one had a driver.
    b.next();
    assert_eq!(b.once(instance(3, 0), of, STOPS_IT).0, ABSENT);
    assert_eq!(b.once(instance(3, 0), of, stops).0, DONE);
}

#[test]
fn one_that_does_not_do_as_it_is_told_is_nobodys() {
    let one = instance(1, 0);
    type Change = fn(&mut Fun);
    let wrong: [(Change, u16); 7] = [
        // Its registers are not where the kernel says, in either half.
        (|f| f.bases[0] += 0x1_0000, FIRST),
        (|f| f.bases[3] += 1, FIRST),
        // It is no memory at all.
        (|f| f.bases[1] |= 1, FAR),
        // One among memory that the kernel knows nothing of.
        (|f| f.bases[4] = 0xfa00_0000, FIRST),
        (|f| f.stubborn = true, FIRST),
        // The table ends beyond the range, or is in one there is none of.
        (|f| f.page.put(0x84, 0xfa00), FIRST),
        (|f| f.page.put(0x88, 1), FIRST),
    ];
    for (n, (change, number)) in wrong.into_iter().enumerate() {
        let mut b = Bench::with(|world| change(world.all.get_mut(&number).unwrap()));
        assert_eq!(b.manager.counts().bad, 2, "{n}");
        let (ids, which) = if number == FIRST { (EDU, 1) } else { (NEAR, 0) };
        assert_eq!(b.expect(one, ids, which), ABSENT, "{n}");
    }
    // What becomes of it later: before the reset, and after it.
    let later: [fn(&mut Fun); 5] = [
        |f| f.page.put(0x08, 1),
        |f| f.page.put(0x48, 1),
        |f| f.bits = !0x80_0000,
        |f| f.stubborn = true,
        |f| (f.keeps_rom, f.rom) = (true, 1),
    ];
    for (n, change) in later.into_iter().enumerate() {
        for after in [false, true] {
            // The reset's own word may say what it likes.
            let harmless = n == 1;
            let mut b = Bench::new();
            if after {
                assert_eq!(b.once(one, (PCI, EDU, 1), 0).0, LATER);
            }
            b.change(FIRST, |fun| {
                change(fun);
                if n == 3 {
                    fun.command |= 4;
                }
            });
            if n == 2 {
                b.change(FIRST, |fun| fun.bits = !0x0200_0000);
            }
            let is = b.expect(one, EDU, 1);
            assert_eq!(is == DONE, harmless, "{n} {after}");
            if !harmless {
                assert_eq!(b.expect(one, EDU, 1), ABSENT);
                assert_eq!(b.manager.counts().bad, 2);
            }
        }
    }
}

#[test]
fn base_addresses_are_where_the_kernel_says() {
    let is = |read: Bases, places: [Option<u64>; 6]| {
        crate::writes::wanted(&read, |n| places[usize::from(n)])
    };
    const A: Option<u64> = Some(0xfe00_0000);
    const HIGH: Option<u64> = Some(0x40_fe00_0000);
    const NO: Option<u64> = None;
    // Of every kind, one that knows where it is and one that does not.
    let places = [A, NO, HIGH, NO, NO, A];
    let all = [0xfe00_0008, 0x1001, 0xfe00_000c, 0x40, 0, 0xfe00_0000];
    assert_eq!(is(all, places), Some(all));
    assert_eq!(is([8, 0x1001, 0xc, 0, 0, 0], places), Some(all));
    assert_eq!(is([0; 6], [NO; 6]), Some([0; 6]));
    // The upper half looks like whatever it likes.
    let odd = Some(0x7_0000_0000);
    let all = [4, 7, 0, 0, 0, 0];
    assert_eq!(is(all, [odd, NO, NO, NO, NO, NO]), Some(all));
    for (read, places) in [
        // Ports with registers, four bytes for what lies above, the upper
        // half with a range of its own, and one with no upper half.
        ([1, 0, 0, 0, 0, 0], [A, NO, NO, NO, NO, NO]),
        ([0; 6], [HIGH, NO, NO, NO, NO, NO]),
        ([4, 0, 0, 0, 0, 0], [HIGH, A, NO, NO, NO, NO]),
        ([0, 0, 0, 0, 0, 4], [NO, NO, NO, NO, NO, HIGH]),
        // Kinds that there are none of.
        ([2, 0, 0, 0, 0, 0], [NO; 6]),
        ([6, 0, 0, 0, 0, 0], [A, NO, NO, NO, NO, NO]),
        // Memory of nobody's, in either half.
        ([0x10, 0, 0, 0, 0, 0], [NO; 6]),
        ([4, 1, 0, 0, 0, 0], [NO; 6]),
    ] {
        assert_eq!(is(read, places), None, "{read:x?}");
    }
}

#[test]
fn whoever_keeps_registers_keeps_the_device() {
    let mut b = Bench::new();
    let one = instance(1, 0);
    assert_eq!(b.expect(one, EDU, 1), DONE);
    assert_eq!(b.ask(badge(one, MAY_CLAIM), REGISTERS, &[3]).0, DONE);
    b.model.0.borrow_mut().stuck = true;
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, REFUSED);
    assert_eq!(b.expect(instance(1, 1), EDU, 1), ABSENT);
    b.model.0.borrow_mut().stuck = false;
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, DONE);
    assert!(b.model.0.borrow().out.is_empty());
    assert_eq!(b.expect(instance(1, 1), EDU, 1), DONE);
}

#[test]
fn a_group_is_one_instances_or_nobodys() {
    // What each description is, by hand: the group, if anybody can have
    // it, and the function.
    type Row = ((u32, u64), Option<(u16, u16)>);
    let groups: [Row; 7] = [
        ((EDU, 0), None),
        ((EDU, 1), Some((9, FIRST))),
        ((DISK, 0), Some((2, DISKS[0]))),
        ((DISK, 1), Some((2, DISKS[1]))),
        ((0x0002_8086, 0), None),
        ((NEAR, 0), Some((4, FAR))),
        ((0x4242_4242, 0), None),
    ];
    let mut random = Random(0x7e57_ab1e_0000_0001);
    let mut b = Bench::new();
    // The instance that holds each group, with its description; and which
    // functions had a driver.
    let mut model: BTreeMap<u16, (u64, usize)> = BTreeMap::new();
    let mut used: BTreeSet<u16> = BTreeSet::new();
    // For which entry each function is being reset, and until when it
    // is that one's.
    let mut resets: BTreeMap<u16, (u64, u64)> = BTreeMap::new();
    let mut told = [0u32; 4];
    for step in 0..200_000u64 {
        let who = instance(1 + random.below(4), random.below(4));
        b.model.0.borrow_mut().now += random.below(60) * MILLI;
        match random.below(6) {
            0..=2 => {
                let n = random.below(7) as usize;
                let ((ids, which), group) = groups[n];
                let had = random.below(4);
                let entry = |number: u64| number & ((1 << ENTRY_BITS) - 1);
                let busy = model.values().any(|(h, _)| entry(*h) == entry(who));
                let (label, words) = b.once(who, (PCI, ids, which), had);
                told[usize::from(label)] += 1;
                let expected = match group {
                    None => ABSENT,
                    Some((group, _)) if model.get(&group) == Some(&(who, n)) => DONE,
                    Some(_) if busy => REFUSED,
                    Some((group, _)) if model.contains_key(&group) => ABSENT,
                    Some((_, f))
                        if resets
                            .get(&f)
                            .is_some_and(|r| r.0 != entry(who) && b.now() < r.1) =>
                    {
                        ABSENT
                    }
                    // It had one, has no reset, and is not stopped.
                    Some((2, f)) if used.contains(&f) && had != 3 => ABSENT,
                    // The time is held against the reset's below.
                    Some((_, f)) if label == LATER => {
                        let until = b.now() + 1000 * MILLI;
                        resets.entry(f).or_insert((entry(who), until));
                        LATER
                    }
                    Some((group, f)) => {
                        assert_eq!(words, [f.into()]);
                        b.is_given(f, had);
                        model.insert(group, (who, n));
                        used.insert(f);
                        resets.remove(&f);
                        DONE
                    }
                };
                assert_eq!(label, expected, "step {step}");
            }
            3 => {
                model.retain(|_, (holder, _)| *holder != who);
                assert_eq!(b.ask(SUPERVISOR, LEAVE, &[who]).0, DONE);
            }
            4 if step % 64 == 0 => {
                b.next();
                model.clear();
                resets.clear();
                used.extend(b.functions.iter().map(|f| f.number));
            }
            _ => {
                let mine = model.values().find(|(holder, _)| *holder == who);
                let mine = mine.map(|(_, n)| groups[*n]);
                let answer = b.ask(badge(who, MAY_CLAIM), CLAIM, &[]);
                let ids = mine.map(|m| u64::from(m.0 .0));
                assert_eq!(answer.1.first().copied(), ids, "step {step}");
                let one = b.asked(badge(who, MAY_CLAIM), REGISTERS, &[random.below(9)]);
                if let Some(frame) = one.frame {
                    let owner = owner(&b.model.0.borrow(), frame);
                    assert_eq!(Some(owner), mine.and_then(|m| m.1).map(|g| g.1));
                }
            }
        }
        // Nobody has registers of what is not theirs any more, and nothing
        // reaches memory.
        let world = b.model.0.borrow();
        for frame in &world.out {
            let owner = owner(&world, *frame);
            let held = |(_, n): &(u64, usize)| groups[*n].1.is_some_and(|g| g.1 == owner);
            assert!(model.values().any(held), "step {step}");
        }
        let bridge = |n: u16| [0x18, 0x20].contains(&n);
        let mut all = world.all.iter();
        assert!(all.all(|(n, f)| f.command & 4 == 0 || bridge(*n)));
    }
    assert!(told.iter().all(|n| *n > 1000), "{told:?}");
}
