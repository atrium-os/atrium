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
use columen_supervisor::trial::{APART, CHATS, FLOODS, MORE_OF, PLAIN, QUIET, SEEKS};

/// The first and the second of that plan's entries that serve.
const LOG: usize = 0;
const WITNESS: usize = 1;
/// How many entries it has.
const ENTRIES: u64 = 15;

const CHECKS: [&str; 17] = [
    "another-plan-is-started",
    "each-lane-has-its-own-ports",
    "each-lane-has-its-own-packets",
    "a-neighbour-is-found",
    "a-flood-leaves-the-other-its-turn",
    "lanes-go-on-over-another-driver",
    "another-filter-gives-the-same-ports",
    "nobody-notices-another-uplink",
    "another-in-a-lane-has-its-ports",
    "what-was-refused-is-in-the-log",
    "apps-ask-by-a-stack",
    "apps-go-on-over-another-filter",
    "another-stack-is-begun-with-anew",
    "another-app-has-sockets-of-its-own",
    "a-name-has-its-addresses",
    "names-go-on-over-another-stack",
    "another-cell-for-names-is-asked-anew",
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
    /// Answers of a neighbour.
    near: u64,
}

/// What an app with a stack has told.
#[derive(Clone, Copy, Default)]
struct App {
    number: u64,
    /// The stack's.
    epoch: u64,
    good: u64,
    wrong: u64,
    refused: u64,
    /// How often it heard that nobody is at a port.
    closed: u64,
    echoes: u64,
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
        let [_, _, worst, flooded, refused, near] = self.told(role.saturating_add(MORE_OF));
        Lane {
            number,
            epoch,
            good,
            wrong,
            blocks,
            worst,
            flooded,
            refused,
            near,
        }
    }

    fn lanes(&self) -> [Lane; 2] {
        [self.lane(QUIET), self.lane(FLOODS)]
    }

    /// The first two have one stack, and the third another.
    fn apps(&self) -> [App; 3] {
        [CHATS, PLAIN, APART].map(|role| {
            let [number, _, epoch, good, wrong, more] = self.told(role);
            App {
                number,
                epoch,
                good,
                wrong,
                refused: more >> 32,
                closed: more >> 16 & 0xffff,
                echoes: more & 0xffff,
            }
        })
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

/// The same for the apps, with their stacks in these epochs.
fn apps_go_on<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    sees: &Sees<'_, Noted<G>>,
    epochs: [u64; 3],
) -> Option<[App; 3]> {
    let before = sees.apps();
    let goes = |was: &App, is: &App, epoch: u64| {
        let from = if was.number == is.number {
            *was
        } else {
            App::default()
        };
        is.epoch == epoch
            && is.good >= from.good.saturating_add(MORE)
            && is.refused > from.refused
            && is.closed > from.closed
    };
    let so = || {
        let is = sees.apps();
        let all = before.iter().zip(&is).zip(epochs);
        let mut all = all.map(|((was, is), epoch)| goes(was, is, epoch));
        all.all(|so| so) || is.iter().any(|app| app.wrong != 0)
    };
    let gone = becomes(root, sees.until, so);
    let is = sees.apps();
    for app in &is {
        let line = Line::new().text("root app").hex(app.number);
        let line = line.hex(app.epoch).hex(app.good).hex(app.wrong);
        line.say(root.k.gate);
        let line = Line::new().text("root app refused").hex(app.refused);
        let line = line.text(" closed").hex(app.closed);
        line.text(" echo").hex(app.echoes).say(root.k.gate);
    }
    if !gone {
        who_is_late(&root.k, sees.by, sees.until);
    }
    (gone && is.iter().all(|app| app.wrong == 0)).then_some(is)
}

/// Wait until who asks for names has had some more by the cell of this epoch:
/// whether it has, and nothing was wrong. It is the same one all the while, and
/// what it asked when something ended has an end all the same.
fn names_go_on<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    sees: &Sees<'_, Noted<G>>,
    epoch: u64,
) -> bool {
    let [number, _, _, before, _, _] = sees.told(SEEKS);
    let so = || {
        let [_, _, at, good, wrong, more] = sees.told(SEEKS);
        let all = more >> 16 & 0xffff != 0 && more & 0xffff != 0;
        wrong != 0 || at == epoch && good >= before.saturating_add(MORE) && all
    };
    let gone = becomes(root, sees.until, so);
    let [is, _, at, good, wrong, more] = sees.told(SEEKS);
    let line = Line::new().text("root names").hex(at);
    let line = line.hex(good).hex(wrong).hex(more);
    line.say(root.k.gate);
    if !gone {
        who_is_late(&root.k, sees.by, sees.until);
    }
    gone && wrong == 0 && is == number && sees.runs(b"names", epoch)
}

/// Say how many datagrams went, came, and went there and back in a second, and
/// how many calls that took, some times (`probe/src/speeds.rs`).
fn speeds<G: Gate>(root: &mut Root<'_, Noted<G>>, sees: &Sees<'_, Noted<G>>) {
    for round in 1..=8 {
        let so = || sees.told(PLAIN)[5] >= round;
        if !becomes(root, sees.until, so) {
            who_is_late(&root.k, sees.by, sees.until);
            return;
        }
        let [_, _, out, into, turns, _] = sees.told(PLAIN);
        let line = Line::new().text("root speeds").hex(out);
        line.hex(into).hex(turns).say(root.k.gate);
    }
}

/// Whether each of them is the same instance as before, or not.
fn are(was: Option<[App; 3]>, is: Option<[App; 3]>, same: [bool; 3]) -> bool {
    was.zip(is).is_some_and(|(was, is)| {
        let all = was.iter().zip(&is).zip(same);
        let mut all = all.map(|((was, is), same)| (was.number == is.number) == same);
        all.all(|so| so)
    })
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
    let [started, ports, packets, neighbour, flood, driver, filter, uplink, another, log, asks, over, stack, app, name_is, name_over, name_anew] =
        CHECKS;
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

    if option_env!("COLUMEN_SPEEDS").is_some() {
        speeds(root, &sees);
        return Ok(());
    }

    let first = go_on(root, &sees, 1);
    // There is an address, and after a sixth of a minute the uplink asks for
    // more time.
    let longer = root.within(15_000_000_000);
    // None has the lowest 1024, which are for who may serve there, and the
    // stacks have as many.
    let own = |lanes: [Lane; 2]| {
        let [a, b] = lanes.map(|lane| lane.blocks);
        let [many, others] = [a, b].map(u64::count_ones);
        a & b == 0 && (a | b) & 1 == 0 && many.abs_diff(others) <= 1 && many >= 63 / 4
    };
    said.check(ports, first.is_some_and(own));
    // Each kind of packet that it may not send was refused, for the right
    // reason: else something would be wrong. One of them is waited for first.
    let refused = |lanes: [Lane; 2]| lanes.iter().all(|lane| lane.refused >= MORE / 2);
    said.check(
        packets,
        first.is_some_and(refused) && sees.runs(b"filter", 1),
    );

    let then = go_on(root, &sees, 1);
    // Who found out which card has that address, and the router's.
    let found = then.is_some_and(|[quiet, floods]| (quiet.near, floods.near >= 4) == (0, true));
    said.check(neighbour, found && sees.runs(b"uplink", 1));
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
    // Each asks what it may, and one that may not has no echo.
    let apps = apps_go_on(root, &sees, [1; 3]);
    let echoes = |[chats, plain, apart]: [App; 3]| {
        (chats.echoes > 0, plain.echoes, apart.echoes > 0) == (true, 0, true)
    };
    let stacks = |epochs: [u64; 2]| {
        let [home, away] = epochs;
        sees.runs(b"home", home) && sees.runs(b"away", away)
    };
    said.check(asks, apps.is_some_and(echoes) && stacks([1; 2]));
    // Some have other answers than they have, and some none.
    let good = names_go_on(root, &sees, 1);
    said.check(name_is, good);

    // Nobody notices it but by what is lost on the way.
    let again = sees.by.restart(&k, sees.entry(b"network"), sees.until);
    let then = go_on(root, &sees, 1);
    let good = again == Ok(0) && same(then, [true; 2]);
    said.check(
        driver,
        good && sees.runs(b"network", 2) && sees.runs(b"filter", 1),
    );

    // The flood goes on meanwhile, and the uplink says what the network is to
    // the next one.
    let again = sees.by.restart(&k, sees.entry(b"filter"), sees.until);
    let then = go_on(root, &sees, 2);
    let good = again == Ok(0) && same(then, [true; 2]) && sees.runs(b"filter", 2);
    said.check(
        filter,
        good && sees.runs(b"uplink", 1) && sees.runs(b"network", 2),
    );

    // A stack begins with the next filter, and its apps hear nothing of it.
    let then = apps_go_on(root, &sees, [1; 3]);
    said.check(over, are(apps, then, [true; 3]) && stacks([1; 2]));
    // The next stack knows nothing of them. The other's apps don't notice.
    let again = sees.by.restart(&k, sees.entry(b"home"), sees.until);
    let then = apps_go_on(root, &sees, [2, 2, 1]);
    let good = again == Ok(0) && are(apps, then, [true; 3]);
    said.check(stack, good && stacks([2, 1]) && sees.runs(b"filter", 2));
    // The cell for names has its sockets of the next one, and whoever asks
    // notices nothing.
    let good = names_go_on(root, &sees, 1);
    said.check(name_over, good && stacks([2, 1]));
    let again = sees.by.restart(&k, sees.entry(b"names"), sees.until);
    let good = names_go_on(root, &sees, 2);
    said.check(name_anew, again == Ok(0) && good && stacks([2, 1]));
    let again = sees.by.restart(&k, sees.entry(b"chats"), sees.until);
    let then = apps_go_on(root, &sees, [2, 2, 1]);
    let good = again == Ok(0) && are(apps, then, [false, true, true]);
    said.check(app, good && stacks([2, 1]));

    // It is told who the machine is by the filter, and the peer sees that it
    // asks for the same address again, after it asked for more time.
    let _ = root.pause(longer);
    let again = sees.by.restart(&k, sees.entry(b"uplink"), sees.until);
    // The lanes don't wait for it.
    let is_there = becomes(root, sees.until, || sees.runs(b"uplink", 2));
    let then = go_on(root, &sees, 2);
    let good = again == Ok(0) && is_there && same(then, [true; 2]);
    said.check(
        uplink,
        good && sees.runs(b"uplink", 2) && sees.runs(b"filter", 2),
    );

    let again = sees.by.restart(&k, sees.entry(b"quiet"), sees.until);
    let then = go_on(root, &sees, 2);
    let good = again == Ok(0) && same(then, [false, true]);
    said.check(another, good && sees.runs(b"filter", 2));

    let lines = Reads(Service {
        way: reads,
        patience: 0,
    });
    let has = |who: &[u8], text: &str| {
        let (who, mut from) = (sees.entry(who), 0);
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
    // The uplink has one of the three, and which one is as they came. It has
    // a line too if the filter kept a frame of its back, before it had seen
    // whose the address is.
    let lanes = [
        "refused packets of lane 0",
        "refused packets of lane 1",
        "refused packets of lane 2",
    ];
    let lanes = lanes.iter().filter(|text| has(b"filter", text)).count();
    let strange = has(b"filter", "frames that were for nobody here");
    let ours = has(b"uplink", "this is our address");
    let line = Line::new().text("root log of the lanes");
    let line = line.hex(u64::try_from(lanes).unwrap_or(0));
    line.hex(strange.into()).hex(ours.into()).say(k.gate);
    said.check(log, lanes >= 2 && strange && ours);

    for slot in made {
        root.own.root.delete(&k, slot)?;
        root.slots.give_back(slot);
    }
    Ok(())
}
