//! The orders of memory that the kernel's own words among cores
//! promise ([the list](../../../docs/spec/columen-orders.md)), tried
//! in every way a weakly ordered machine may take them.
//!
//! Each run gives every word a history of the values written to it.
//! A load may see any that is not older than what its core has seen
//! already, so a core reads old words for as long as nothing makes it
//! read newer ones; a load that acquires a value takes over what the
//! core that released it had seen. All runs are gone through, one
//! after the other: who goes next and what each load sees are the
//! choices. What is not tried: stores that become visible before the
//! core comes to them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic,
    clippy::missing_panics_doc
)]

use columen_abi::rate::Rate;
use columen_hal::lock::{Counter, Ticket};
use std::sync::{Arc, Condvar, Mutex};

/// How new each word is that a core has seen.
type Seen = Vec<usize>;

fn join(to: &mut Seen, from: &Seen) {
    for (a, b) in to.iter_mut().zip(from) {
        *a = (*a).max(*b);
    }
}

/// The choices of one run: those made before are made again, the rest
/// are the first of each, and `next` is the run after it.
#[derive(Default)]
struct Choices {
    made: Vec<(usize, usize)>,
    at: usize,
}

impl Choices {
    fn choose(&mut self, of: usize) -> usize {
        if of < 2 {
            return 0;
        }
        if self.at == self.made.len() {
            self.made.push((0, of));
        }
        let (this, had) = self.made[self.at];
        assert_eq!(had, of, "a run did not go as it went before");
        self.at += 1;
        this
    }

    fn next(&mut self) -> bool {
        self.at = 0;
        while let Some((this, of)) = self.made.pop() {
            if this + 1 < of {
                self.made.push((this + 1, of));
                return true;
            }
        }
        false
    }
}

struct State {
    /// For each word, what was written: the value, and what whoever
    /// acquires it has seen then.
    words: Vec<Vec<(u64, Seen)>>,
    seen: Vec<Seen>,
    /// What each core's stores carry since it last said that what it
    /// stores next is seen later.
    fenced: Vec<Seen>,
    done: Vec<bool>,
    turn: usize,
    choices: Choices,
}

impl State {
    fn pass(&mut self) {
        let left: Vec<usize> = (0..self.done.len()).filter(|n| !self.done[*n]).collect();
        if !left.is_empty() {
            self.turn = left[self.choices.choose(left.len())];
        }
    }
}

struct Machine {
    state: Mutex<State>,
    moved: Condvar,
}

/// One core of a [`Machine`].
#[derive(Clone)]
struct Core {
    machine: Arc<Machine>,
    me: usize,
}

impl Core {
    fn step<T>(&self, act: impl FnOnce(&mut State, usize) -> T) -> T {
        let state = self.machine.state.lock().unwrap();
        let mut state = self
            .machine
            .moved
            .wait_while(state, |s| s.turn != self.me)
            .unwrap();
        let made = act(&mut state, self.me);
        state.pass();
        drop(state);
        self.machine.moved.notify_all();
        made
    }

    fn load(&self, word: usize, acquire: bool) -> u64 {
        self.step(|s, me| {
            let from = s.seen[me][word];
            // The newest first: a run in which nothing is old ends
            // soonest.
            let newest = s.words[word].len() - 1;
            let n = newest - s.choices.choose(newest - from + 1);
            s.seen[me][word] = n;
            let (value, carries) = s.words[word][n].clone();
            if acquire {
                join(&mut s.seen[me], &carries);
            }
            value
        })
    }

    fn put(s: &mut State, me: usize, word: usize, value: u64, release: bool, more: Option<Seen>) {
        let n = s.words[word].len();
        s.seen[me][word] = n;
        let mut carries = if release {
            s.seen[me].clone()
        } else {
            s.fenced[me].clone()
        };
        carries[word] = n;
        if let Some(more) = more {
            join(&mut carries, &more);
        }
        s.words[word].push((value, carries));
    }

    fn store(&self, word: usize, value: u64, release: bool) {
        self.step(|s, me| Self::put(s, me, word, value, release, None));
    }

    /// Add one, in one step no other core comes between, with no
    /// promise about any other word.
    fn add(&self, word: usize) -> u64 {
        self.step(|s, me| {
            let (value, carries) = s.words[word].last().unwrap().clone();
            Self::put(s, me, word, value + 1, false, Some(carries));
            value
        })
    }

    /// What was stored is seen before what is stored next.
    fn in_turn(&self) {
        self.step(|s, me| s.fenced[me] = s.seen[me].clone());
    }
}

/// What one core does.
type Program<'a> = dyn Fn(&Core) -> Result<(), String> + Sync + 'a;

/// Every run of `cores` over words that begin as `words`; then each
/// core's newest view of the words is `ends`'s to judge. How many runs
/// there were, or the first that went wrong.
fn every_run(
    words: &[u64],
    cores: &[&Program<'_>],
    ends: impl Fn(&[u64]) -> Result<(), String>,
) -> Result<u64, String> {
    let mut choices = Choices::default();
    let mut runs = 0;
    loop {
        let nought = vec![0; words.len()];
        let mut state = State {
            words: words.iter().map(|w| vec![(*w, nought.clone())]).collect(),
            seen: vec![nought.clone(); cores.len()],
            fenced: vec![nought; cores.len()],
            done: vec![false; cores.len()],
            turn: 0,
            choices,
        };
        state.pass();
        let machine = Arc::new(Machine {
            state: Mutex::new(state),
            moved: Condvar::new(),
        });
        let went: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let started: Vec<_> = cores
                .iter()
                .enumerate()
                .map(|(me, run)| {
                    let core = Core {
                        machine: machine.clone(),
                        me,
                    };
                    scope.spawn(move || {
                        let went = run(&core);
                        core.step(|s, me| s.done[me] = true);
                        went
                    })
                })
                .collect();
            started.into_iter().map(|t| t.join().unwrap()).collect()
        });
        runs += 1;
        let mut state = machine.state.lock().unwrap();
        let last: Vec<u64> = state.words.iter().map(|w| w.last().unwrap().0).collect();
        went.into_iter()
            .collect::<Result<(), String>>()
            .and_then(|()| ends(&last))
            .map_err(|why| format!("run {runs}: {why}"))?;
        choices = std::mem::take(&mut state.choices);
        if !choices.next() {
            return Ok(runs);
        }
    }
}

/// A word of the lock on such a machine, with the promises of
/// [`Counter`] or without one of them.
struct Word<'a> {
    core: &'a Core,
    word: usize,
    release: bool,
    acquire: bool,
}

impl Counter for Word<'_> {
    fn add(&self) -> u32 {
        self.core.add(self.word) as u32
    }
    fn put(&self, word: u32) {
        self.core.store(self.word, word.into(), self.release);
    }
    fn now(&self) -> u32 {
        self.core.load(self.word, self.acquire) as u32
    }
}

const COUNT: usize = 3;

/// Two cores take the lock and add one to a word that is no atomic:
/// each loads it and stores it, and promises nothing.
fn locked(release: bool, acquire: bool) -> Result<u64, String> {
    let had = std::sync::atomic::AtomicU64::new(0);
    let run = |core: &Core| {
        let word = |word| Word {
            core,
            word,
            release,
            acquire,
        };
        let lock = Ticket::new(word(0), word(1), word(2));
        let mut looks = 2;
        let held = lock.take(core.me as u32, || {
            looks -= 1;
            looks > 0
        });
        // One that gave up tried for long enough: it took nothing.
        if let Ok(held) = held {
            had.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let was = core.load(COUNT, false);
            core.store(COUNT, was + 1, false);
            if !lock.give(held) {
                return Err("the lock was not the holder's to give".into());
            }
        }
        Ok(())
    };
    every_run(&[0; 4], &[&run, &run], |last| {
        let takes = had.swap(0, std::sync::atomic::Ordering::SeqCst);
        if last[COUNT] == takes {
            Ok(())
        } else {
            Err(format!("{takes} took it and it counts {}", last[COUNT]))
        }
    })
}

/// The lock's three uses promise enough (C-H4-3), and no less would
/// do: without either half of the pair a holder reads what the holder
/// before it had not yet shown.
#[test]
fn a_holder_sees_what_the_one_before_it_wrote_on_any_machine() {
    let runs = locked(true, true).unwrap();
    assert!(runs > 1_000, "{runs} runs");
    for (release, acquire) in [(false, true), (true, false)] {
        let found = locked(release, acquire);
        assert!(found.is_err(), "release {release}, acquire {acquire}");
    }
}

/// What the kernel leaves out of what it says about the rate page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Without {
    Nothing,
    First,
    Second,
    Acquire,
}

fn published(without: Without) -> Result<u64, String> {
    let old = Rate {
        version: 2,
        multiplier: 1,
        shift: 1,
        offset: 1,
        hz: 1,
    };
    // As `Kernel::publish` writes it.
    let writer = |core: &Core| {
        core.store(0, 3, false);
        if without != Without::First {
            core.in_turn();
        }
        core.store(1, 2, false);
        core.store(3, 2, false);
        if without != Without::Second {
            core.in_turn();
        }
        core.store(0, 4, false);
        Ok(())
    };
    let reader = |core: &Core| {
        let mut loads = 0;
        let read = Rate::read(|n| {
            loads += 1;
            // One reading of the page, and the start of a second, are enough.
            if loads > 7 {
                return 1;
            }
            core.load(n, without != Without::Acquire)
        });
        match read {
            Some(r) if (r.multiplier, r.offset) != (r.version / 2, r.version / 2) => {
                Err(format!("words of two writings: {r:?}"))
            }
            _ => Ok(()),
        }
    };
    let words = [old.version, 1, 1, 1, 1];
    every_run(&words, &[&writer, &reader], |_| Ok(()))
}

/// A reader of the page the kernel publishes never takes words of two
/// writings for one, on any machine; and each of the three things
/// that make it so is needed.
#[test]
fn words_of_two_writings_are_never_read_as_one_on_any_machine() {
    let runs = published(Without::Nothing).unwrap();
    assert!(runs > 100, "{runs} runs");
    for without in [Without::First, Without::Second, Without::Acquire] {
        assert!(published(without).is_err(), "{without:?}");
    }
}

/// Whoever writes a load or a store that promises nothing says beside
/// it why that is enough. (Tests and the cells' own crates are not
/// the kernel's.)
#[test]
fn every_relaxed_order_of_the_kernel_says_why() {
    let columen = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let mut places: Vec<_> = std::fs::read_dir(columen)
        .unwrap()
        .chain(std::fs::read_dir(columen.join("image")).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            ["core", "hal", "kernel", "boot"].contains(&name)
                || name.starts_with("arch-")
                || name.starts_with("kernel-")
        })
        .map(|path| path.join("src"))
        .collect();
    let (mut found, mut files) = (0, 0);
    while let Some(place) = places.pop() {
        if place.is_dir() {
            let more = std::fs::read_dir(&place).unwrap();
            places.extend(more.map(|entry| entry.unwrap().path()));
            continue;
        }
        if place.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        files += 1;
        let text = std::fs::read_to_string(&place).unwrap();
        let code = text.split("\nmod tests {").next().unwrap();
        let lines: Vec<&str> = code.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            if !line.split("//").next().unwrap().contains("Relaxed") {
                continue;
            }
            found += 1;
            let said = lines[n.saturating_sub(4)..n]
                .iter()
                .any(|l| l.contains("// Relaxed: "));
            assert!(said, "{}:{}: {line}", place.display(), n + 1);
        }
    }
    assert!(files > 50 && found >= 2, "{files} files, {found} found");
}
