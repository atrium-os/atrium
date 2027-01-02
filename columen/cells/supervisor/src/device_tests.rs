//! The same bench with a cell that manages the devices and drivers for
//! them (docs/spec/columen-devices.md): the root task and the manager are
//! played, and hold every call against what they know.
use super::*;
use crate::calls::{BOX_DONE, GIVE_BOX, TAKE_BOX};
use crate::devices::{
    ABSENT, DONE as LET, EXPECT, HAD_IT, INTERRUPTS, LATER, LEAVE, PCI, REACHES,
    REFUSED as REFUSES, STOPS_IT, SUPERVISOR,
};
use crate::events::Wrong as Did;

/// The entries of [`with_devices`]. The drivers come first.
const DISK: usize = 0;
const LOST: usize = 1;
const NETWORK: usize = 2;
const MANAGER: usize = 3;

/// What the manager is told of the disk's driver each time.
const MINE: u64 = STOPS_IT | REACHES | 2 << INTERRUPTS;
const THE_DISK: Description = disk(0);

const fn disk(which: u32) -> Description {
    Description::Pci {
        vendor: 0x1af4,
        device: 0x1042,
        which,
    }
}
/// The same again.
const THE_NETWORK: Description = disk(1);
/// It is not in the machine.
const NOT_THERE: Description = Description::Pci {
    vendor: 0xbeef,
    device: 0xdead,
    which: 0,
};

/// The root task and whoever manages the devices, as the supervisor meets
/// them.
pub struct Others {
    above: Id,
    manager: Option<Id>,
    /// What each cell has to do with devices, by its number with the
    /// loader less one.
    what: Vec<plan::Devices>,
    /// The number of each cell's account, by its number with the loader.
    accounts: RefCell<BTreeMap<u64, u64>>,
    /// Which cell has the box, and with which account.
    out: Cell<Option<(u64, u64)>>,
    /// What the manager that has it knows: which device is which
    /// instance's.
    known: RefCell<BTreeMap<u64, Description>>,
    /// Whether that one can hear.
    hears: Cell<bool>,
    /// Who has not been told yet that it was heard to be ready, so that it
    /// hears nobody.
    waits: Cell<Option<Id>>,
    /// It gives no answer.
    silent: Cell<bool>,
    /// The device that is not there has come.
    came: Cell<bool>,
    /// How often it says that a device is not ready yet.
    later: Cell<u32>,
    /// Every disk is the one at this place.
    moved: Cell<Option<u64>>,
    /// What it was told of each entry the last time: whether it had one.
    had: RefCell<BTreeMap<u64, u64>>,
    /// How often the box was given.
    given: Cell<u32>,
    /// What the next device that is given back was refused: how many
    /// times, and where.
    strays: Cell<[u64; 2]>,
}

impl Others {
    pub fn new(above: Id, plan: &Plan, names: &[Id]) -> Others {
        Others {
            above,
            manager: plan.manager().map(|m| names[m]),
            what: plan.entries().iter().map(|e| e.devices).collect(),
            accounts: RefCell::default(),
            out: Cell::new(None),
            known: RefCell::default(),
            hears: Cell::new(false),
            waits: Cell::new(None),
            silent: Cell::new(false),
            came: Cell::new(false),
            later: Cell::new(0),
            moved: Cell::new(None),
            had: RefCell::default(),
            given: Cell::new(0),
            strays: Cell::default(),
        }
    }

    /// The loader is asked this of that cell.
    pub fn see(&self, label: u16, name: u64) {
        if label != loader::calls::END {
            return;
        }
        match self.what.get(name as usize - 1) {
            Some(plan::Devices::Manages) => {
                assert_eq!(self.out.get(), None, "it ends with the box");
            }
            Some(plan::Devices::Drives(device)) => {
                let known = self.known.borrow();
                assert!(
                    known.values().all(|d| d != device),
                    "it ends with its device"
                );
            }
            _ => {}
        }
    }

    /// That was its answer.
    pub fn begun(&self, label: u16, name: u64, answer: &loader::Answer) {
        if (label, answer.label) == (loader::calls::BEGIN, loader::calls::DONE) {
            self.accounts.borrow_mut().insert(name, answer.words()[0]);
        }
    }

    /// Whether the call was for one of these two.
    pub fn are_asked(&self, to: &Capability, r: &mut Registers) -> bool {
        let info = MessageInfo::from_raw(r.info).unwrap();
        let words = &r.words[..info.words().into()];
        assert_eq!(info.caps(), 0);
        let (mut word, mut other) = (0, 0);
        let label = if to.object == self.above {
            match (info.label(), words) {
                (GIVE_BOX, &[cell, account]) => {
                    assert_eq!(self.what[cell as usize - 1], plan::Devices::Manages);
                    assert_eq!(self.accounts.borrow().get(&cell), Some(&account));
                    self.taken();
                    self.out.set(Some((cell, account)));
                    self.given.set(self.given.get() + 1);
                }
                (TAKE_BOX, &[]) => self.taken(),
                other => panic!("{other:?}"),
            }
            BOX_DONE
        } else if Some(to.object) == self.manager {
            assert_eq!(to.badge, SUPERVISOR);
            assert!(self.hears.get(), "nobody hears that");
            assert_eq!(self.waits.get(), None, "it waits for its answer");
            if self.silent.get() {
                Small::answer(r, Some(Status::TimedOut), 0, &[], 0);
                return true;
            }
            let mut known = self.known.borrow_mut();
            match (info.label(), words) {
                (EXPECT, &[number, PCI, ids, which, had]) => {
                    let device = Description::Pci {
                        vendor: ids as u16,
                        device: (ids >> 16) as u16,
                        which: which as u32,
                    };
                    let has = known.iter().any(|(n, d)| *n != number && *d == device);
                    let there = u64::from(device == NOT_THERE);
                    let place = 0x100 + which + 0x800 * there;
                    word = self.moved.get().unwrap_or(place);
                    self.had.borrow_mut().insert(number, had);
                    if self.later.get() != 0 {
                        self.later.set(self.later.get() - 1);
                        LATER
                    } else if device == NOT_THERE && !self.came.get() {
                        ABSENT
                    } else if has {
                        REFUSES
                    } else {
                        known.insert(number, device);
                        LET
                    }
                }
                (LEAVE, &[number]) => {
                    known.remove(&number);
                    [word, other] = self.strays.take();
                    LET
                }
                other => panic!("{other:?}"),
            }
        } else {
            return false;
        };
        Small::answer(r, None, label, &[word, other], 0);
        true
    }

    /// This thread was answered.
    pub fn answered(&self, thread: Option<Id>) {
        if thread == self.waits.get() {
            self.waits.set(None);
        }
    }

    fn taken(&self) {
        self.out.set(None);
        self.hears.set(false);
        self.known.borrow_mut().clear();
    }

    /// A cell that runs and is not being ended has its device or the box.
    pub fn holds(&self, b: &Bench, cell: &Runs, row: &Row) {
        match b.plan.entries()[cell.n].devices {
            plan::Devices::None => {}
            plan::Devices::Manages => {
                let name = cell.n as u64 + 1;
                let account = self.accounts.borrow()[&name];
                assert_eq!(self.out.get(), Some((name, account)));
                self.hears.set(row.stage == Stage::Ready);
            }
            plan::Devices::Drives(device) => {
                assert_eq!(self.known.borrow().get(&cell.number), Some(&device));
            }
        }
    }
}

/// Two drivers of one kind of device, one whose device is not there, and
/// who manages them.
fn with_devices() -> &'static Plan {
    let [app, .., store, _] = plan().entries() else {
        panic!();
    };
    let to_manager: &[Uses] = &[Uses {
        name: "devices",
        number: 9,
        rights: 1,
        shares: 0,
    }];
    let driver = |name, device| Entry {
        name,
        uses: to_manager,
        devices: plan::Devices::Drives(device),
        ..*app
    };
    let entries = [
        Entry {
            stops: true,
            interrupts: 2,
            transfers: true,
            memory: true,
            limit: 3,
            ..driver("disk", THE_DISK)
        },
        driver("lost", NOT_THERE),
        driver("network", THE_NETWORK),
        Entry {
            name: "devices",
            serves: Some(Serves {
                name: "devices",
                ..store.serves.unwrap()
            }),
            devices: plan::Devices::Manages,
            ..*store
        },
    ];
    let machine = Machine { spoken: &[23, 17] };
    leak(Plan::new(leak(entries), &machine).unwrap())
}

fn bench(seed: u64) -> Bench {
    Bench::with(seed, with_devices())
}

impl Bench {
    fn stage(&self, n: usize) -> Stage {
        self.supervisor.rows[n].stage
    }

    fn known(&self) -> BTreeMap<u64, Description> {
        self.world.others.known.borrow().clone()
    }

    /// Both drivers run, each with its device, and nobody else has one.
    fn drives(&self) {
        let [disk, network] = [DISK, NETWORK].map(|n| self.cell(n).unwrap().number);
        let both = BTreeMap::from([(disk, THE_DISK), (network, THE_NETWORK)]);
        assert_eq!(self.known(), both);
    }

    fn whys(&self, n: usize) -> Vec<Did> {
        let mut from = 0;
        let mut all = Vec::new();
        while let Some(event) = self.supervisor.events.from(from) {
            from = event.number + 1;
            if let (What::Wrong(did), true) = (event.what, event.instance % 32 == n as u64) {
                all.push(did);
            }
        }
        all
    }
}

#[test]
fn a_driver_waits_for_whoever_manages_and_is_told_to_it() {
    let mut b = bench(70);
    b.settle();
    // Only that one runs so far: the drivers are tried again, not ended.
    assert_eq!(b.cells().iter().map(|c| c.n).collect::<Vec<_>>(), [MANAGER]);
    assert_eq!(b.world.others.given.get(), 1);
    b.all_up();
    b.drives();
    assert_eq!(b.world.others.given.get(), 1);
    assert!(b
        .supervisor
        .rows
        .iter()
        .all(|r| r.failures == Failures::NONE));
    // Its address space came before the box, which is no matter of the
    // loader's client.
    let asked = b.world.asked.borrow().clone();
    let space = (
        loader::calls::GIVE,
        vec![MANAGER as u64 + 1, Given::Space.raw().into(), 0],
    );
    assert_eq!(asked.iter().filter(|one| **one == space).count(), 1);
    b.down();
    assert_eq!(b.world.others.out.get(), None);
}

#[test]
fn a_device_that_is_not_there_is_no_failure() {
    let mut b = bench(71);
    b.all_up();
    assert_eq!(b.stage(LOST), Stage::Down(Why::Absent));
    let [how, _, _, failures, ..] = b.managed(STATE, LOST).unwrap();
    assert_eq!((how, failures), (How::Absent.raw(), 0));
    assert_eq!(b.settle(), FOREVER);
    // Whoever manages may have it looked for once more.
    b.world.others.came.set(true);
    b.managed(START, LOST).unwrap();
    b.all_up();
    let lost = b.cell(LOST).unwrap().number;
    assert_eq!(b.known().get(&lost), Some(&NOT_THERE));
    b.down();
}

#[test]
fn a_drivers_device_is_taken_back_before_it_ends() {
    let mut b = bench(72);
    b.all_up();
    let before = b.cells();
    for _ in 0..3 {
        // `see` looks at the order.
        b.fault(DISK, None);
        b.all_up();
        b.drives();
    }
    let same = |b: &Bench, n| b.cell(n) == before.iter().copied().find(|c| c.n == n);
    assert!(same(&b, NETWORK) && same(&b, MANAGER) && !same(&b, DISK));
    assert_eq!(b.world.others.given.get(), 1);
    // Down for good it has none, and the manager no worry.
    b.managed(STOP, DISK).unwrap();
    b.all_up();
    assert_eq!(b.known().len(), 1);
    assert!(same(&b, NETWORK) && same(&b, MANAGER));
    b.down();
}

#[test]
fn what_a_device_was_refused_is_kept() {
    let mut b = bench(79);
    b.all_up();
    let before = b.cell(DISK).unwrap().number;
    let strayed = |b: &Bench| {
        let mut all = Vec::new();
        let mut from = 0;
        while let Some(event) = b.supervisor.events.from(from) {
            from = event.number + 1;
            if let What::Strayed(count, address) = event.what {
                all.push((event.instance, count, address));
            }
        }
        all
    };
    b.world.others.strays.set([3, 0xabc_d000]);
    b.fault(DISK, None);
    b.all_up();
    b.drives();
    assert_eq!(strayed(&b), [(before, 3, 0xabc_d000)]);
    // One that did nothing wrong is not spoken of.
    b.fault(DISK, None);
    b.all_up();
    assert_eq!(strayed(&b).len(), 1);
    assert!(b
        .supervisor
        .rows
        .iter()
        .all(|row| row.epoch < 2 || row.number != before));
    b.down();
}

#[test]
fn a_driver_waits_for_a_device_that_is_not_at_rest() {
    let mut b = bench(77);
    b.world.others.later.set(7);
    let from = b.now();
    b.all_up();
    assert_eq!(b.world.others.later.get(), 0);
    b.drives();
    assert!(b.now() - from < 1000 * MILLI);
    assert_eq!(b.supervisor.rows[DISK].failures, Failures::NONE);
    b.down();
}

#[test]
fn a_device_is_whose_it_was_first() {
    let mut b = bench(78);
    b.all_up();
    let had = |b: &Bench, n| b.world.others.had.borrow()[&b.cell(n).unwrap().number];
    assert_eq!((had(&b, DISK), had(&b, NETWORK)), (MINE, 0));
    // Also after another manager: this one outlives them.
    b.fault(MANAGER, None);
    b.all_up();
    b.drives();
    let stops = b.supervisor.plan.entries()[DISK].stops;
    assert!(stops && !b.supervisor.plan.entries()[NETWORK].stops);
    assert_eq!((had(&b, DISK), had(&b, NETWORK)), (HAD_IT | MINE, HAD_IT));
    // What was the second is gone, so that its description leads to the
    // first one, or to one that nobody had.
    for place in [0x100, 0x777] {
        b.world.others.moved.set(Some(place));
        b.fault(NETWORK, None);
        b.settle();
        for _ in 0..50 {
            b.step();
        }
        assert_eq!(b.stage(NETWORK), Stage::Down(Why::Absent));
        assert_eq!(b.known().len(), 1, "it is left with the device");
        b.world.others.moved.set(None);
        b.managed(START, NETWORK).unwrap();
        b.all_up();
        b.drives();
    }
    b.down();
}

#[test]
fn of_two_that_lead_to_one_device_the_first_in_the_plan_has_it() {
    for later in [0, 1, 2, 7] {
        let mut b = bench(83);
        // Both are one, which is not at rest for a while.
        b.world.others.moved.set(Some(0x100));
        b.world.others.later.set(later);
        b.all_up();
        assert_eq!(b.world.others.later.get(), 0);
        assert_eq!(b.stage(DISK), Stage::Ready);
        assert_eq!(b.stage(NETWORK), Stage::Down(Why::Absent));
        b.down();
    }
    // Whoever is stopped before it has its answer is waited for no longer.
    let mut b = bench(84);
    b.world.others.moved.set(Some(0x100));
    b.world.others.later.set(u32::MAX);
    b.settle();
    b.all_ready();
    b.settle();
    assert_ne!(b.stage(NETWORK), Stage::Ready);
    b.managed(STOP, DISK).unwrap();
    b.world.others.later.set(0);
    b.all_up();
    assert_eq!(b.stage(DISK), Stage::Down(Why::Stopped));
    assert_eq!(b.stage(NETWORK), Stage::Ready);
    b.down();
}

#[test]
fn every_driver_starts_again_with_whoever_manages() {
    let mut b = bench(73);
    b.all_up();
    for n in 1..4 {
        let before = b.cells();
        b.fault(MANAGER, None);
        b.all_up();
        b.drives();
        assert!(b.cells().iter().all(|c| !before.contains(c)));
        assert_eq!(b.world.others.given.get(), 1 + n);
    }
    // That was none of theirs.
    for n in [DISK, NETWORK] {
        assert_eq!(b.supervisor.rows[n].failures, Failures::NONE);
    }
    assert_eq!(b.whys(DISK), []);
    b.down();
}

#[test]
fn drivers_wait_for_one_that_was_stopped_and_not_for_a_failed_one() {
    let mut b = bench(74);
    b.all_up();
    b.managed(STOP, MANAGER).unwrap();
    for _ in 0..50 {
        b.settle();
        b.all_ready();
        b.world.now.set(b.now() + 100 * MILLI);
    }
    assert_eq!(b.cells(), []);
    assert_eq!(b.stage(MANAGER), Stage::Down(Why::Stopped));
    assert_eq!(b.world.others.out.get(), None);
    b.managed(START, MANAGER).unwrap();
    b.all_up();
    b.drives();
    for _ in 0..6 {
        b.fault(MANAGER, None);
        b.all_up();
    }
    for n in [MANAGER, DISK, NETWORK] {
        assert_eq!(b.stage(n), Stage::Down(Why::Failed));
    }
    assert_eq!((b.settle(), b.cells()), (FOREVER, vec![]));
    b.down();
}

#[test]
fn who_manages_without_an_answer_is_ended() {
    // To the question at a driver's start, and to the one at its end.
    for at_the_end in [false, true] {
        let mut b = bench(75);
        b.all_up();
        let first = b.cell(MANAGER).unwrap();
        if at_the_end {
            b.world.others.silent.set(true);
            b.fault(DISK, None);
        } else {
            b.managed(STOP, DISK).unwrap();
            b.all_up();
            b.world.others.silent.set(true);
            b.managed(START, DISK).unwrap();
        }
        for _ in 0..200 {
            if b.cell(MANAGER) != Some(first) {
                break;
            }
            b.step();
        }
        assert_ne!(b.cell(MANAGER), Some(first));
        assert_eq!(b.whys(MANAGER), [Did::Silent]);
        b.world.others.silent.set(false);
        b.all_up();
        b.drives();
        b.down();
    }
}

#[test]
fn one_trap_fails_or_one_answer_is_lost_beside_devices() {
    let run = |trouble| {
        let mut b = bench(76);
        b.world.trouble.set(trouble);
        b.all_up();
        b.fault(DISK, None);
        b.all_up();
        b.fault(MANAGER, None);
        b.all_up();
        b.drives();
        let traps = b.world.traps.get();
        b.down();
        traps
    };
    for n in 0..run(None) {
        for how in [Trouble::Not, Trouble::Lost] {
            run(Some((n, how)));
        }
    }
}

#[test]
fn anything_at_any_time_with_devices() {
    let up: usize = (500..515).map(|seed| random_on(bench(seed))).sum();
    assert!(up > 8_000, "hardly anything ran: {up}");
}

#[test]
fn the_next_supervisor_begins_without_devices() {
    for steps in (0..200).step_by(9) {
        let mut b = bench(77);
        for _ in 0..steps {
            b.step();
        }
        let before = b.cells();
        b.next_supervisor();
        // The root task takes the box back before it starts the next.
        b.world.others.taken();
        while b.supervisor.step() == NO_WAIT {}
        assert!(b.cells().iter().all(|c| !before.contains(c)));
        b.all_up();
        b.drives();
        b.down();
    }
}

/// Whoever says that it is ready is answered before anything else is
/// done: the next thing may be a call to it.
#[test]
fn who_is_ready_is_answered_before_it_is_asked() {
    let mut b = bench(78);
    for _ in 0..5_000 {
        if b.supervisor
            .rows
            .iter()
            .all(|row| matches!(row.stage, Stage::Ready | Stage::Down(_)))
        {
            break;
        }
        let cells = b.cells();
        let mut waiting = cells
            .iter()
            .filter(|c| matches!(b.supervisor.rows[c.n].stage, Stage::Waiting(_)));
        if let Some(cell) = waiting.next() {
            b.world.says.set(Some((cell.thread, cell.number)));
            if cell.n == MANAGER {
                b.world.others.waits.set(Some(cell.thread));
            }
        }
        let _ = b.supervisor.turn();
        b.world.others.hears.set(b.stage(MANAGER) == Stage::Ready);
    }
    assert_eq!(b.stage(MANAGER), Stage::Ready);
    assert_eq!(b.supervisor.rows[MANAGER].epoch, 1);
    b.drives();
}

/// A driver, who hears its device beside it, and one who has a secret.
fn with_a_bell() -> &'static Plan {
    let [disk, .., manager] = with_devices().entries() else {
        panic!();
    };
    let entries = [
        Entry {
            name: "hears",
            uses: leak([Uses {
                name: "disk",
                number: 6,
                rights: 2,
                shares: 13,
            }]),
            account: false,
            listens: Some("disk"),
            secret: true,
            devices: plan::Devices::None,
            stops: false,
            interrupts: 0,
            transfers: false,
            ..*disk
        },
        Entry {
            serves: Some(Serves {
                name: "disk",
                ..manager.serves.unwrap()
            }),
            account: false,
            ..*disk
        },
        *manager,
        Entry {
            name: "other",
            secret: true,
            uses: &[],
            devices: plan::Devices::None,
            stops: false,
            interrupts: 0,
            transfers: false,
            ..*disk
        },
    ];
    let machine = Machine { spoken: &[23, 17] };
    leak(Plan::new(leak(entries), &machine).unwrap())
}

/// Either of the two is started again while the other runs, and has the same
/// notification: `see` looks that it is bound, and to whom.
#[test]
fn who_hears_a_device_hears_it_again() {
    let mut b = Bench::with(83, with_a_bell());
    b.all_up();
    let given = |b: &Bench, name: u64, what: Given| -> Vec<u64> {
        let asked = b.world.asked.borrow();
        let its = asked.iter().filter(|(label, words)| {
            *label == loader::calls::GIVE && words[..2] == [name, what.raw().into()]
        });
        its.map(|(_, words)| words[2]).collect()
    };
    // By the number that it knows its service by, and that one by its entry.
    assert_eq!(given(&b, 1, Given::Listens), [6]);
    assert_eq!(given(&b, 2, Given::Rings), [0]);
    let (one, other) = (given(&b, 1, Given::Secret), given(&b, 4, Given::Secret));
    assert_eq!(one, SECRET.for_one(1).0);
    assert_eq!(other, SECRET.for_one(4).0);
    assert_eq!(given(&b, 2, Given::Secret), []);
    for times in 2..5 {
        for n in [0, 1] {
            let before = b.cell(1 - n).unwrap();
            b.fault(n, None);
            b.all_up();
            assert_eq!(b.cell(1 - n), Some(before));
        }
        assert_eq!(given(&b, 1, Given::Listens).len(), times);
        // The same as ever.
        assert_eq!(given(&b, 1, Given::Secret), one.repeat(times));
    }
    b.down();
}
