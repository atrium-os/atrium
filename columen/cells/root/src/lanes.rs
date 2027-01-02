//! The second part of the supervisor's boot test
//! (docs/spec/columen-network-filter.md §9): another supervisor with another
//! plan, whose cells share the network card.

use crate::supervisor::{Supervisor, SUPERVISOR_NETWORK_IMAGE};
use crate::tour::{Noted, Said};
use crate::trial::{becomes, entry_of, look, who_is_late, Told, AT_MOST};
use crate::Root;
use columen_abi::Rights;
use columen_log::calls::MAY_READ;
use columen_log::client::Reads;
use columen_rt::badge::InstanceBadge;
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::log::Line;
use columen_rt::start::Service;
use columen_rt::{Error, Gate};
use columen_supervisor::calls::MANAGER;
use columen_supervisor::client::Manager;
use columen_supervisor::manage::How;
use columen_supervisor::trial::{FLOODS, MORE_OF, QUIET, TELLS};

/// The first and the second of that plan's entries that serve.
const LOG: usize = 0;
const WITNESS: usize = 1;
/// How many entries it has.
const ENTRIES: u64 = 8;

const CHECKS: [&str; 8] = [
    "another-plan-is-started",
    "each-lane-has-its-own-ports",
    "each-lane-has-its-own-packets",
    "a-flood-leaves-the-other-its-turn",
    "lanes-go-on-over-another-driver",
    "another-filter-gives-the-same-ports",
    "another-in-a-lane-has-its-ports",
    "what-was-refused-is-in-the-log",
];

/// What one with a lane has told.
#[derive(Clone, Copy)]
struct Lane {
    number: u64,
    epoch: u64,
    good: u64,
    wrong: u64,
    blocks: u64,
    worst: u64,
    flooded: u64,
    refused: u64,
}

struct Sees<'a, G: Gate> {
    k: Kernel<'a, G>,
    witness: Cap<Endpoint>,
    by: Manager,
    until: u64,
}

impl<G: Gate> Sees<'_, G> {
    fn told(&self, role: u32) -> Told {
        look(&self.k, self.witness, role, self.until)
    }

    fn lane(&self, role: u32) -> Lane {
        let [number, _, epoch, good, wrong, blocks] = self.told(role);
        let [_, _, worst, flooded, refused, _] = self.told(role.saturating_add(MORE_OF));
        Lane {
            number,
            epoch,
            good,
            wrong,
            blocks,
            worst,
            flooded,
            refused,
        }
    }

    fn lanes(&self) -> [Lane; 2] {
        [self.lane(QUIET), self.lane(FLOODS)]
    }

    fn entry(&self, name: &[u8]) -> u64 {
        entry_of(&self.k, self.by, name, self.until).unwrap_or(u64::MAX)
    }

    /// Whether this entry runs in this epoch, and never failed.
    fn runs(&self, name: &[u8], epoch: u64) -> bool {
        let state = self.by.state(&self.k, self.entry(name), self.until);
        state.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, epoch, 0))
    }
}

/// How many more answers each of them is to have.
const MORE: u64 = 12;

/// Wait until both lanes have gone on for a while with the filter of this
/// epoch: how they are then, if nothing is wrong. An instance that is another
/// one than before begins at nought.
fn go_on<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    sees: &Sees<'_, Noted<G>>,
    epoch: u64,
) -> Option<[Lane; 2]> {
    let before = sees.lanes();
    let goes = |was: &Lane, is: &Lane| {
        let from = if was.number == is.number { was.good } else { 0 };
        is.epoch == epoch && is.good >= from.saturating_add(MORE)
    };
    let so = || {
        let is = sees.lanes();
        before.iter().zip(&is).all(|(was, is)| goes(was, is)) || is.iter().any(|l| l.wrong != 0)
    };
    let gone = becomes(root, sees.until, so);
    let is = sees.lanes();
    for lane in &is {
        // Two lines: one that is too long loses its end.
        let line = Line::new().text("root lane").hex(lane.number);
        let line = line.hex(lane.epoch).hex(lane.good).hex(lane.wrong);
        line.say(root.k.gate);
        let line = Line::new().text("root lane worst").hex(lane.worst);
        let line = line.text(" flooded").hex(lane.flooded);
        line.text(" refused").hex(lane.refused).say(root.k.gate);
    }
    if !gone {
        who_is_late(&root.k, sees.by, sees.until);
    }
    (gone && is.iter().all(|lane| lane.wrong == 0)).then_some(is)
}

/// Make every check of it. What is left at the end is the caller's to take
/// down.
pub(crate) fn run<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    it: &mut Supervisor,
) -> Result<(), Error> {
    if !said.devices {
        said.left_out(&CHECKS);
        return Ok(());
    }
    let [started, ports, packets, flood, driver, filter, another, log] = CHECKS;
    let k = root.k;
    let other = it.becomes(root, &SUPERVISOR_NETWORK_IMAGE);
    if let Err(e) = &other {
        said.why(e);
    }
    let good = other == Ok(()) && it.entries == ENTRIES;
    said.check(started, good);
    if !good {
        return Ok(());
    }

    let mut made = [0u32; 3];
    let badge = InstanceBadge::new(1, MAY_READ).ok_or(Error::TooLong)?;
    let name = |n: usize| it.names.get(n).ok_or(Error::NoSlot);
    let all = [
        (name(WITNESS)?.slot(), 1),
        (it.endpoint.slot(), MANAGER),
        (name(LOG)?.slot(), badge.raw()),
    ];
    let mut ways = [*name(LOG)?; 3];
    for ((from, badge), (at, way)) in all.into_iter().zip(made.iter_mut().zip(&mut ways)) {
        let (index, slot) = root.slots.take().ok_or(Error::NoSlot)?;
        root.own.root.mint(&k, from, index, Rights::WRITE, badge)?;
        (*at, *way) = (index, Cap::at(slot));
    }
    let [witness, by, reads] = ways;
    let sees = Sees {
        k,
        witness,
        by: Manager(by),
        until: root.within(AT_MOST),
    };

    let first = go_on(root, &sees, 1);
    // All but the lowest 1024, which are for who may serve there.
    let own = |lanes: [Lane; 2]| {
        let [a, b] = lanes.map(|lane| lane.blocks);
        (a & b, a | b) == (0, !1) && a.count_ones().abs_diff(b.count_ones()) <= 1
    };
    said.check(ports, first.is_some_and(own));
    // Each kind of packet that it may not send was refused, for the right
    // reason: else something would be wrong.
    let refused = |lanes: [Lane; 2]| lanes.iter().all(|lane| lane.refused >= MORE);
    said.check(
        packets,
        first.is_some_and(refused) && sees.runs(b"filter", 1),
    );

    let then = go_on(root, &sees, 1);
    let good = first.zip(then).is_some_and(|([quiet, floods], [q, f])| {
        let went = f.flooded.saturating_sub(floods.flooded);
        // The one sends some for each of the other's all the while.
        went > q.good.saturating_sub(quiet.good).saturating_mul(4)
    });
    said.check(flood, good);

    let same = |lanes: Option<[Lane; 2]>, whose: [bool; 2]| {
        first.zip(lanes).is_some_and(|(first, lanes)| {
            let all = first.iter().zip(&lanes).zip(whose);
            let mut all = all.map(|((was, is), same)| {
                is.blocks == was.blocks && (is.number == was.number) == same
            });
            all.all(|so| so)
        })
    };
    // Nobody notices it but by what is lost on the way.
    let again = sees.by.restart(&k, sees.entry(b"network"), sees.until);
    let then = go_on(root, &sees, 1);
    let good = again == Ok(0) && same(then, [true; 2]);
    said.check(
        driver,
        good && sees.runs(b"network", 2) && sees.runs(b"filter", 1),
    );

    // The flood goes on meanwhile, and whoever says what the network is says
    // it to the next one.
    let again = sees.by.restart(&k, sees.entry(b"filter"), sees.until);
    let then = go_on(root, &sees, 2);
    let good = again == Ok(0) && same(then, [true; 2]) && sees.runs(b"filter", 2);
    let [_, _, epoch, _, wrong, _] = sees.told(TELLS);
    said.check(
        filter,
        good && (epoch, wrong) == (2, 0) && sees.runs(b"network", 2),
    );

    let again = sees.by.restart(&k, sees.entry(b"quiet"), sees.until);
    let then = go_on(root, &sees, 2);
    let good = again == Ok(0) && same(then, [false, true]);
    said.check(another, good && sees.runs(b"filter", 2));

    let lines = Reads(Service {
        way: reads,
        patience: 0,
    });
    let has = |text: &str| {
        let (who, mut from) = (sees.entry(b"filter"), 0);
        // A ring holds no more than 512.
        for _ in 0..600u32 {
            let Ok(Some((number, line))) = lines.read(&k, (who, from), sees.until) else {
                return false;
            };
            let bytes = line.text.iter().flat_map(|word| word.to_le_bytes());
            if bytes.take(line.about.length.into()).eq(text.bytes()) {
                return line.code != 0;
            }
            from = number.saturating_add(1);
        }
        false
    };
    let good = has("refused packets of lane 0")
        && has("refused packets of lane 1")
        && has("frames that were for nobody here");
    said.check(log, good);

    for slot in made {
        root.own.root.delete(&k, slot)?;
        root.slots.give_back(slot);
    }
    Ok(())
}
