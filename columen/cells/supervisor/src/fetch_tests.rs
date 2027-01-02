//! Programs from the store: whoever fetches is played, as it should be and
//! as it should not.
use super::*;
use crate::calls::{NEXT, NONE, PART, WANTED};
use crate::events::Wrong;
use crate::fetch::NoFile;
use loader::calls::MOST_PART;

/// The app and the honest one are in the store, and the namer fetches them.
const STORED: [usize; 2] = [0, 1];
const FETCHES: usize = NAMER;

/// A bench with that plan, and the files that are not in it.
struct Shop {
    b: Bench,
    files: Vec<&'static [u8]>,
    /// What whoever fetches was told: its number, and the words.
    wanted: Option<(u64, [u64; 6])>,
}

/// The plan of the other tests with these in the store, and their files.
fn stored(stored: &[usize]) -> (&'static Plan, Vec<&'static [u8]>) {
    let mut entries = plan().entries().to_vec();
    let files = entries.iter().map(|e| e.file.bytes.unwrap()).collect();
    for n in stored {
        entries[*n].file.bytes = None;
    }
    entries[FETCHES].fetches = true;
    let machine = Machine { spoken: &[23, 17] };
    (leak(Plan::new(entries.leak(), &machine).unwrap()), files)
}

/// The words of a part of a file.
fn part(file: &[u8], from: usize) -> Vec<u64> {
    let words = file[from..].chunks(8).take(MOST_PART);
    let word = |bytes: &[u8]| {
        // What is beyond the end is anything.
        let mut word = [0xee; 8];
        word[..bytes.len()].copy_from_slice(bytes);
        u64::from_le_bytes(word)
    };
    words.map(word).collect()
}

impl Shop {
    fn new(seed: u64) -> Shop {
        let (plan, files) = stored(&STORED);
        Shop {
            b: Bench::with(seed, plan),
            files,
            wanted: None,
        }
    }

    /// The instance that fetches, if it is ready and is not held.
    fn free(&mut self) -> Option<Runs> {
        self.b.threads_gone();
        let cell = self.b.cell(FETCHES)?;
        let ready = self.b.supervisor.rows[FETCHES].stage == Stage::Ready;
        let held = self
            .b
            .world
            .held
            .borrow()
            .values()
            .any(|w| *w == cell.thread);
        if let Some((who, words)) = self.b.world.wanted.take() {
            if who == cell.thread {
                self.wanted = Some((cell.number, words));
            }
        }
        (ready && !held).then_some(cell)
    }

    /// It says this.
    fn say(&mut self, said: Said) -> Do {
        let cell = self.free().unwrap();
        self.wanted = None;
        let done = self.b.say(cell.thread, cell.number, said);
        if let Do::Tell(told) = done {
            assert_eq!(told.label, WANTED);
            self.wanted = Some((cell.number, told.words));
        }
        done
    }

    /// What it was told, if it was: which entry's file that is, and the byte.
    fn wants(&mut self) -> Option<(usize, usize)> {
        let cell = self.free()?;
        let (number, [from, length, hash @ ..]) = self.wanted?;
        let is = |n: &usize| {
            let named = self.b.plan.entries()[*n].file.named;
            let words = named.hash.as_chunks::<8>().0;
            let words = words.iter().map(|w| u64::from_le_bytes(*w));
            named.length as u64 == length && words.eq(hash)
        };
        let n = (0..self.files.len()).find(is).expect("a file of the plan");
        assert!(STORED.contains(&n) && from < length);
        (number == cell.number).then_some((n, from as usize))
    }

    /// It does the one thing it should, if there is one.
    fn turn(&mut self) {
        if let Some((n, from)) = self.wants() {
            let part = part(self.files[n], from);
            self.say(Said::Part(&part));
        } else if self.free().is_some() {
            self.say(Said::Call(NEXT, 0, 0));
        }
    }

    /// Everything goes on until this is so.
    fn until(&mut self, so: impl Fn(&mut Shop) -> bool) {
        for _ in 0..3_000 {
            if so(self) {
                return;
            }
            let until = self.b.settle();
            self.b.all_ready();
            if so(self) {
                return;
            }
            if self.free().is_some() {
                self.turn();
            } else if until != FOREVER {
                let now = self.b.now();
                self.b.world.now.set(now.max(until.min(now + 500 * MILLI)));
            }
        }
        panic!("it never is: {:?}", self.b.supervisor.rows);
    }

    fn all_up(&mut self) {
        self.until(|shop| {
            let is = |row: &Row| matches!(row.stage, Stage::Ready | Stage::Down(_)) && !row.early;
            shop.b.supervisor.rows.iter().all(is)
        });
    }

    fn stage(&self, n: usize) -> Stage {
        self.b.supervisor.rows[n].stage
    }

    fn failures(&self, n: usize) -> usize {
        let now = self.b.now();
        self.b.supervisor.rows[n].failures.0.since(now, u64::MAX)
    }

    /// What was put down to an entry.
    fn wrongs(&self, n: usize) -> Vec<Wrong> {
        let events = &self.b.supervisor.events;
        let mut at = 0;
        let mut wrongs = vec![];
        while let Some(event) = events.from(at) {
            at = event.number + 1;
            if let (true, What::Wrong(wrong)) = ((event.instance % 32) as usize == n, event.what) {
                wrongs.push(wrong);
            }
        }
        wrongs
    }

    fn waits(&self, n: usize) -> usize {
        let events = &self.b.supervisor.events;
        let mut at = 0;
        let mut waits = 0;
        while let Some(event) = events.from(at) {
            at = event.number + 1;
            let its = (event.instance % 32) as usize == n;
            waits += usize::from(its && event.what == What::Waits);
        }
        waits
    }
}

#[test]
fn programs_come_from_the_store() {
    let mut shop = Shop::new(1);
    shop.b.settle();
    // Whoever fetches is not there yet, and nothing is with the loader.
    for n in STORED {
        assert_eq!(shop.stage(n), Stage::Starting(Part::Begin));
        assert_ne!(shop.b.supervisor.rows[n].waits.since, 0);
    }
    shop.b.all_ready();
    // It asks before there is anything, and is held.
    assert_eq!(shop.say(Said::Call(NEXT, 0, 0)), Do::Hold);
    assert_eq!(shop.wants(), None);
    shop.b.world.now.set(shop.b.now() + 100 * MILLI);
    shop.b.settle();
    // One file to its end, and then the other; each part once.
    let mut parts = vec![];
    while let Some(part) = shop.wants() {
        parts.push(part);
        shop.turn();
        shop.b.settle();
    }
    let size = MOST_PART * 8;
    assert_eq!(parts, [(0, 0), (0, size), (1, 0), (1, size)]);
    shop.all_up();
    assert_eq!(shop.b.cells().len(), 5);
    for n in 0..5 {
        assert_eq!((shop.failures(n), shop.waits(n)), (0, 0));
        assert_eq!(shop.b.supervisor.rows[n].waits, Waits::NOT);
    }
    // One that stops is read again, and is there again.
    let before = shop.b.cell(0).unwrap().number;
    shop.b.fault(0, None);
    shop.all_up();
    assert_ne!(shop.b.cell(0).unwrap().number, before);
    shop.b.down();
}

/// Whatever comes in a file's place, it is refused, the event says so, and
/// it is given up after a few times. The rest goes on.
#[test]
fn another_file_never_runs() {
    let (_, files) = stored(&STORED);
    let mut one_bit = files[1].to_vec();
    *one_bit.last_mut().unwrap() ^= 1;
    let mut first = files[1].to_vec();
    first[0] ^= 1;
    // As long, and another of the list: what the loader has of the store's
    // is one of the odd one's length.
    let mut others = files[4].to_vec();
    others.resize(files[1].len(), 0);
    for bad in [one_bit, first, others] {
        let mut shop = Shop::new(2);
        shop.files[1] = bad.leak();
        shop.all_up();
        assert_eq!(shop.stage(1), Stage::Down(Why::Failed));
        let changed = Wrong::File(NoFile::Changed);
        assert_eq!(shop.wrongs(1), [changed; FREE + 1]);
        assert!(!shop.b.seen.values().any(|number| number % 32 == 1));
        for n in [0, 2, 3, 4] {
            assert_eq!((shop.stage(n), shop.failures(n)), (Stage::Ready, 0));
        }
        shop.b.down();
    }
}

/// A file that is not there has failed; one that nobody knows of just now
/// has not, and is asked for again.
#[test]
fn what_can_not_be_had_is_told() {
    for not in NoFile::SAID {
        assert_eq!(NoFile::from_raw(not.raw()), Some(not));
        let what = What::Wrong(Wrong::File(not));
        assert_eq!(What::from_raw(what.raw()), Some(what));
        let mut shop = Shop::new(3);
        shop.until(|shop| shop.wants().is_some_and(|(n, _)| n == 1));
        let before = shop.b.now();
        shop.say(Said::NoFile(not));
        let later = not == NoFile::Later;
        assert_eq!(shop.failures(1), usize::from(!later), "{not:?}");
        shop.until(|shop| shop.wants().is_some_and(|(n, _)| n == 1));
        if later {
            assert!(shop.b.now() >= before + 1000 * MILLI);
            assert_eq!(shop.wrongs(1), []);
        } else {
            assert_eq!(shop.wrongs(1), [Wrong::File(not)]);
        }
        shop.all_up();
        assert_eq!(shop.stage(1), Stage::Ready);
        shop.b.down();
    }
}

/// One entry's file that can't be had now keeps nobody else's, and a file
/// that is begun comes to its end first.
#[test]
fn everybodys_turn_comes() {
    let mut shop = Shop::new(4);
    shop.until(|shop| shop.wants() == Some((0, 0)));
    shop.say(Said::NoFile(NoFile::Later));
    shop.until(|shop| shop.wants() == Some((1, 0)));
    let parts = shop.files[1].len().div_ceil(MOST_PART * 8);
    assert!(parts > 1);
    for n in 0..parts {
        // The first one can be asked for again by now.
        shop.b.world.now.set(shop.b.now() + 2_000 * MILLI);
        assert_eq!(shop.wants(), Some((1, n * MOST_PART * 8)));
        shop.turn();
    }
    assert_eq!(shop.wants(), Some((0, 0)));
    for _ in 0..5 {
        shop.until(|shop| shop.wants().is_some_and(|(n, _)| n == 0));
        let done = shop.say(Said::NoFile(NoFile::Later));
        if shop.stage(1) != Stage::Ready {
            shop.until(|shop| shop.stage(1) == Stage::Ready);
        } else {
            assert_eq!(done, Do::Hold);
        }
    }
    assert_eq!(shop.stage(0), Stage::Starting(Part::File(0)));
    shop.all_up();
    shop.b.down();
}

/// What holds the supervisor up is not on whoever fetches either: it has
/// all but a second of that longer, and is silent after it.
#[test]
fn a_long_step_is_not_on_whoever_fetches() {
    let mut shop = Shop::new(5);
    shop.until(|shop| shop.wants().is_some());
    let until = shop.b.supervisor.fetch.until();
    let from = shop.b.now();
    shop.b.world.now.set(from + 10_000 * MILLI);
    shop.b.supervisor.was_held_up(from);
    let longer = until + 9_000 * MILLI;
    assert_eq!(shop.b.supervisor.fetch.until(), longer);
    shop.b.world.now.set(longer - 1);
    let now = shop.b.now();
    shop.b.supervisor.is_silent(now);
    assert_eq!(shop.stage(FETCHES), Stage::Ready);
    shop.b.supervisor.is_silent(longer);
    assert_ne!(shop.stage(FETCHES), Stage::Ready);
}

/// Whoever fetches stops at any part, or says nothing any more, or what it
/// has not to: the next one is told the byte where that was.
#[test]
fn the_next_one_goes_on_where_the_last_one_stopped() {
    for part in 0..3 {
        for how in 0..9 {
            let mut shop = Shop::new(5);
            for _ in 0..part {
                shop.until(|shop| shop.wants().is_some());
                shop.turn();
            }
            shop.until(|shop| shop.wants().is_some());
            let at = shop.wants().unwrap();
            let before = shop.b.cell(FETCHES).unwrap();
            let words = [0; MOST_PART + 1];
            let label = |label| vec![Wrong::Said(label)];
            let good = super::fetch_tests::part(shop.files[at.0], at.1);
            let mut long = good.clone();
            long.push(0);
            let wrong = match how {
                0 => {
                    shop.b.fault(FETCHES, None);
                    vec![]
                }
                1 => {
                    // Everybody else is there.
                    shop.b.settle();
                    shop.b.all_ready();
                    let until = shop.b.settle();
                    assert!(until <= shop.b.now() + 30_000 * MILLI);
                    shop.b.world.now.set(shop.b.now() + 29_000 * MILLI);
                    shop.b.settle();
                    assert_eq!(shop.stage(FETCHES), Stage::Ready);
                    shop.b.world.now.set(shop.b.now() + 1_001 * MILLI);
                    shop.b.step();
                    vec![Wrong::Silent]
                }
                2 => {
                    assert_eq!(shop.say(Said::Call(NEXT, 0, 0)), Do::Hold);
                    label(NEXT)
                }
                3 => {
                    assert_eq!(shop.say(Said::Part(&words[..1])), Do::Hold);
                    label(PART)
                }
                4 => {
                    assert_eq!(shop.say(Said::Part(&words)), Do::Hold);
                    label(PART)
                }
                5 => {
                    assert_eq!(shop.say(Said::Part(&good[1..])), Do::Hold);
                    label(PART)
                }
                6 => {
                    assert_eq!(shop.say(Said::Part(&long)), Do::Hold);
                    label(PART)
                }
                7 => {
                    assert_eq!(shop.say(Said::Call(NONE, 2, 0)), Do::Hold);
                    label(NONE)
                }
                _ => {
                    assert_eq!(shop.say(Said::Call(PART, 9, 1)), Do::Hold);
                    label(PART)
                }
            };
            // A call of it that was in the queue still.
            let done = shop.b.supervisor.hear(before.number, Said::Part(&good));
            assert!(matches!(done, Do::Answer(REFUSED, 0) | Do::Hold));
            assert_eq!(shop.wrongs(FETCHES), wrong, "{how}");
            assert_ne!(shop.stage(FETCHES), Stage::Ready);
            shop.until(|shop| shop.wants().is_some());
            assert_eq!(shop.wants(), Some(at), "{how}");
            assert_ne!(shop.b.cell(FETCHES).unwrap().number, before.number);
            // And one that is heard as late as this ends nobody either.
            let done = shop.b.supervisor.hear(before.number, Said::Part(&good));
            assert_eq!(done, Do::Answer(REFUSED, 0));
            assert_eq!(shop.wants(), Some(at), "{how}");
            shop.all_up();
            for n in [0, 1] {
                assert_eq!((shop.stage(n), shop.failures(n)), (Stage::Ready, 0));
            }
            shop.b.down();
        }
    }
}

/// A part, or a no, for an instance that was ended meanwhile is nobody's,
/// also when the next instance wants that very byte.
#[test]
fn a_late_part_is_nobodys() {
    for at in [0, MOST_PART * 8] {
        for late in 0..3 {
            let mut shop = Shop::new(6);
            shop.until(|shop| shop.wants() == Some((0, at)));
            assert!(shop.b.managed(STOP, 0).is_some());
            if late != 0 {
                assert!(shop.b.managed(START, 0).is_some());
            }
            if late == 2 {
                // It wants its file already.
                for _ in 0..200 {
                    shop.b.settle();
                    if shop.stage(0) == Stage::Starting(Part::File(0)) {
                        break;
                    }
                    shop.b.world.now.set(shop.b.now() + 10 * MILLI);
                }
                assert_eq!(shop.stage(0), Stage::Starting(Part::File(0)));
            }
            let before = shop.stage(0);
            let file = shop.files[0];
            let done = if at == 0 {
                shop.say(Said::Part(&part(file, at)))
            } else {
                shop.say(Said::NoFile(NoFile::Absent))
            };
            assert!(matches!(done, Do::Tell(_) | Do::Hold));
            assert_eq!(shop.stage(0), before);
            assert_eq!(shop.stage(FETCHES), Stage::Ready);
            if late == 2 {
                assert_eq!(shop.wants(), Some((0, 0)), "from the start");
            }
            if late == 0 {
                assert!(shop.b.managed(START, 0).is_some());
            }
            shop.all_up();
            assert_eq!(shop.stage(0), Stage::Ready);
            assert_eq!((shop.failures(0), shop.failures(FETCHES)), (0, 0));
            shop.b.down();
        }
    }
}

/// An entry whose file does not come says so in its state, and once in an
/// event; that is no failure.
#[test]
fn nobody_waits_unseen() {
    // Whoever fetches is stopped by hand, before the file or in it.
    for in_it in [false, true] {
        let mut shop = Shop::new(7);
        if in_it {
            shop.until(|shop| shop.wants() == Some((0, MOST_PART * 8)));
        } else {
            shop.b.settle();
        }
        assert!(shop.b.managed(STOP, FETCHES).is_some());
        let since = shop.b.managed(STATE, 0).unwrap()[4];
        assert!(since != 0 && since < shop.b.now());
        for _ in 0..80 {
            let until = shop.b.settle();
            shop.b.all_ready();
            let soon = shop.b.now() + 500 * MILLI;
            assert!(until == FOREVER || until <= shop.b.now() + 30_000 * MILLI);
            let early = shop.b.now() < since + 30_000 * MILLI;
            assert_eq!(shop.waits(0), usize::from(!early));
            shop.b.world.now.set(soon);
        }
        assert_eq!(shop.b.managed(STATE, 0).unwrap()[4], since);
        assert!(matches!(shop.stage(0), Stage::Starting(_)));
        // One that is stopped does not wait.
        assert!(shop.b.managed(STOP, 1).is_some());
        shop.b.settle();
        assert_eq!(shop.b.managed(STATE, 1).unwrap()[4], 0);
        assert!(shop.b.managed(START, 1).is_some());
        assert!(shop.b.managed(START, FETCHES).is_some());
        shop.all_up();
        assert_eq!(shop.b.managed(STATE, 0).unwrap()[4], 0);
        for n in STORED {
            assert_eq!((shop.stage(n), shop.failures(n)), (Stage::Ready, 0));
        }
        shop.b.down();
    }
}

/// With whoever fetches given up, so is who needs it, and who runs already
/// goes on.
#[test]
fn without_anybody_who_fetches_they_are_down() {
    let mut shop = Shop::new(8);
    shop.until(|shop| shop.stage(0) == Stage::Ready && shop.wants().is_some());
    let runs = shop.b.cell(0).unwrap();
    for _ in 0..=FREE {
        shop.until(|shop| shop.free().is_some());
        shop.b.fault(FETCHES, None);
    }
    for _ in 0..100 {
        let until = shop.b.settle();
        shop.b.all_ready();
        if until != FOREVER {
            shop.b.world.now.set(shop.b.now().max(until));
        }
    }
    assert_eq!(shop.stage(FETCHES), Stage::Down(Why::Failed));
    assert_eq!(shop.stage(1), Stage::Down(Why::Failed));
    assert_eq!(shop.b.cell(0), Some(runs));
    shop.b.fault(0, None);
    for _ in 0..100 {
        shop.b.settle();
        shop.b.world.now.set(shop.b.now() + 100 * MILLI);
    }
    assert_eq!(shop.stage(0), Stage::Down(Why::Failed));
    // Both come back by hand.
    for n in [FETCHES, 0, 1] {
        assert!(shop.b.managed(START, n).is_some());
    }
    shop.all_up();
    assert_eq!(shop.b.cells().len(), 5);
    shop.b.down();
}

/// Also one that has waited so long in the middle of its file that it is
/// not looked at any more by time.
#[test]
fn who_waits_already_is_down_with_whoever_fetches() {
    let mut shop = Shop::new(8);
    shop.until(|shop| shop.wants() == Some((0, MOST_PART * 8)));
    assert!(shop.b.managed(STOP, FETCHES).is_some());
    for _ in 0..80 {
        shop.b.settle();
        shop.b.all_ready();
        shop.b.world.now.set(shop.b.now() + 500 * MILLI);
    }
    assert_eq!(shop.waits(0), 1);
    assert!(matches!(shop.stage(0), Stage::Starting(_)));
    assert!(shop.b.managed(START, FETCHES).is_some());
    for _ in 0..=FREE {
        shop.until(|shop| shop.free().is_some());
        shop.b.fault(FETCHES, None);
    }
    let now = shop.b.now();
    shop.b.settle();
    assert!(shop.b.now() < now + MILLI);
    assert_eq!(shop.stage(FETCHES), Stage::Down(Why::Failed));
    assert_eq!(shop.stage(0), Stage::Down(Why::Failed));
    // Nor does its state say that it waits.
    assert_eq!(shop.b.managed(STATE, 0).unwrap()[4], 0);
    shop.b.down();
}

/// Nobody else has a file to bring, and it itself has none before it is
/// ready.
#[test]
fn only_whoever_fetches_is_heard_about_files() {
    let words = [1; 3];
    for said in [
        Said::Call(NEXT, 0, 0),
        Said::Part(&words),
        Said::NoFile(NoFile::Later),
    ] {
        let mut shop = Shop::new(9);
        shop.all_up();
        assert_eq!(shop.b.says(STORE, said), Do::Hold);
        assert_eq!(shop.wrongs(STORE), [Wrong::Said(said.label())]);
        shop.all_up();
        shop.b.down();

        let mut shop = Shop::new(9);
        shop.b.settle();
        assert_eq!(shop.b.says(FETCHES, said), Do::Hold);
        assert_eq!(shop.wrongs(FETCHES), [Wrong::Said(said.label())]);
        shop.all_up();
        shop.b.down();

        // The first thing it says is a question.
        if said != Said::Call(NEXT, 0, 0) {
            let mut shop = Shop::new(9);
            shop.b.settle();
            shop.b.all_ready();
            assert_eq!(shop.say(said), Do::Hold);
            assert_eq!(shop.wrongs(FETCHES), [Wrong::Said(said.label())]);
            shop.all_up();
            shop.b.down();
        }
    }
}

/// What a message is that comes from it.
#[test]
fn a_message_about_a_file_is_nothing_beside() {
    let of = Supervisor::<World>::of_file;
    let words = [2, 1];
    assert_eq!(of(PART, &words, 0), Some(Said::Part(&words)));
    assert_eq!(of(PART, &words, 1), None);
    assert_eq!(of(PART, &[], 0), None);
    let damaged = Some(Said::NoFile(NoFile::Damaged));
    assert_eq!(of(NONE, &words[..1], 0), damaged);
    assert_eq!(of(NONE, &words[..1], 1), None);
    assert_eq!(of(NONE, &words, 0), None);
    // That is the loader's to say.
    assert_eq!(of(NONE, &[NoFile::Changed.raw()], 0), None);
    assert_eq!(of(NONE, &[0], 0), None);
    assert_eq!(of(NEXT, &[], 0), None);
}

/// Every trap of the supervisor's fails once, or its answer is lost, while
/// files come and one that came from the store is started again.
fn once_with_files(how: Trouble) {
    let play = |trouble: Option<u32>| {
        let mut shop = Shop::new(10);
        shop.b.world.trouble.set(trouble.map(|n| (n, how)));
        shop.all_up();
        shop.b.fault(0, None);
        shop.all_up();
        for n in 0..4 {
            assert_eq!(shop.stage(n), Stage::Ready, "{how:?} at {trouble:?}");
        }
        let traps = shop.b.world.traps.get();
        shop.b.down();
        traps
    };
    let whole = play(None);
    for n in 0..whole {
        play(Some(n));
    }
}

#[test]
fn one_trap_fails_while_files_come() {
    once_with_files(Trouble::Not);
}
#[test]
fn one_answer_is_lost_while_files_come() {
    once_with_files(Trouble::Lost);
}

/// The next supervisor starts from the first byte.
#[test]
fn the_next_supervisor_asks_anew() {
    let mut shop = Shop::new(11);
    shop.until(|shop| shop.wants() == Some((0, MOST_PART * 8)));
    shop.b.next_supervisor();
    // Not `look`: the cells that run are the last one's still.
    for _ in 0..5_000 {
        if shop.b.supervisor.step() != NO_WAIT {
            break;
        }
    }
    shop.wanted = None;
    shop.until(|shop| shop.wants().is_some());
    assert_eq!(shop.wants().unwrap().1, 0);
    shop.all_up();
    shop.b.down();
}

/// As the random runs of the others, with whoever fetches good, bad, or
/// gone.
#[test]
fn anything_at_any_time_with_files() {
    let ran = Cell::new(0);
    for seed in 500..520 {
        let mut shop = Shop::new(seed);
        let small = shop.b.small;
        for _ in 0..3_000 {
            match small.random(100) {
                0..60 => {
                    shop.b.step();
                }
                60..68 => {
                    if shop.b.world.trouble.get().is_none() {
                        shop.b.all_ready();
                    }
                }
                68..92 => {
                    if shop.free().is_some() {
                        shop.turn();
                    }
                }
                92 => {
                    let cells = shop.b.cells();
                    let held = shop.b.world.held.borrow().clone();
                    let one = cells
                        .iter()
                        .find(|c| !held.values().any(|w| *w == c.thread));
                    let words = vec![7; small.random(300) as usize];
                    let not = NoFile::SAID[small.random(5) as usize];
                    let said = match small.random(4) {
                        0 if !words.is_empty() => Said::Part(&words),
                        1 | 2 => Said::NoFile(not),
                        _ => Said::Call(NEXT, 0, 0),
                    };
                    if let Some(cell) = one {
                        shop.b.say(cell.thread, cell.number, said);
                        shop.wanted = None;
                    }
                }
                93 => {
                    if let Some(cell) = shop.free() {
                        shop.b.fault(cell.n, None);
                    }
                }
                94 => {
                    let label = [STOP, RESTART, START, START][small.random(4) as usize];
                    shop.b.managed(label, small.random(5) as usize);
                }
                95 => {
                    let how = [Trouble::Not, Trouble::Lost][small.random(2) as usize];
                    let at = small.random(50) as u32;
                    shop.b.world.trouble.set(Some((at, how)));
                }
                _ => {
                    let now = shop.b.now();
                    shop.b.world.now.set(now + small.random(400 * MILLI));
                }
            }
            shop.b.threads_gone();
            let cells = shop.b.cells();
            let stored = cells.iter().filter(|c| STORED.contains(&c.n));
            ran.set(ran.get() + stored.count());
        }
        shop.b.world.trouble.set(None);
        // Whatever it was, all of them can be had again.
        for n in 0..5 {
            shop.b.managed(START, n);
        }
        shop.wanted = None;
        for n in [FETCHES, 0, 1] {
            shop.b.managed(STOP, n);
            shop.b.managed(START, n);
        }
        shop.all_up();
        for n in 0..5 {
            assert_eq!(shop.stage(n), Stage::Ready, "seed {seed}");
        }
        shop.b.down();
    }
    assert!(ran.get() > 20_000, "hardly any ran: {}", ran.get());
}
