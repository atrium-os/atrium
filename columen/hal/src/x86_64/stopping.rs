//! Stopping the machine when more than one core runs (hardware layer
//! design §5c, H4-9; review finding C-H3a-2).
//!
//! One stop is one report. The core that stops claims a word; if it
//! gets it, it sends every other core that runs the interrupt
//! nothing holds back, and then says why. A core that takes that
//! interrupt while the word is claimed halts without a line, and so
//! does a core that would stop and finds the word claimed. The
//! serial line, otherwise written a line at a time by the core that has its turn
//! ([`Stopping::speak`]), is
//! written without it by the one core that has the word.
//!
//! A core that begins to run while another claims the stop must
//! either be told or see the claim. It sets its bit and then reads
//! the word; the claimer writes the word and then reads the bits.
//! That holds only if neither read can come before the other side's
//! write is seen by all, so every access here is sequentially
//! consistent (on x86 the two writes are locked instructions): with
//! anything weaker each side may read the old value, and the core
//! runs on, never told (review finding C-H4-14).
//!
//! Only a core that said it runs is sent the interrupt: one that is
//! still being started may not have its interrupt table loaded, and
//! the interrupt would reset the machine instead of halting the core
//! (quirks register, Q-30).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The most cores that can say they run.
pub const MOST: usize = 64;

/// The word, and who is told. A page of zeros holds one in which
/// nothing stops and nothing runs, which is how the kernel makes it
/// (`crate::x86_64::paging::STOPPING`).
#[derive(Debug)]
#[repr(C)]
pub struct Stopping {
    /// 0, or one more than the number of the core that stops the
    /// machine; all ones for one that does not know its number.
    by: AtomicU32,
    /// A bit for each core that said it runs.
    running: AtomicU64,
    /// Each such core's number at its interrupt controller.
    ids: [AtomicU32; MOST],
    /// 0, or one more than the number of the core whose turn it is
    /// to write a line to the serial line.
    speaks: AtomicU32,
}

/// What the core that has the word does next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// It has the word: say so, shortly.
    Had,
    /// Send the core with this number at its interrupt controller
    /// the interrupt nothing holds back.
    Tell(u32),
}

impl Default for Stopping {
    fn default() -> Self {
        Self::new()
    }
}

impl Stopping {
    /// Nothing stops and nothing runs.
    #[must_use]
    pub const fn new() -> Stopping {
        Stopping {
            by: AtomicU32::new(0),
            running: AtomicU64::new(0),
            ids: [const { AtomicU32::new(0) }; MOST],
            speaks: AtomicU32::new(0),
        }
    }

    /// The core `core`, with the number `id` at its interrupt
    /// controller, runs: its interrupt table is loaded, and from now
    /// on it is told of a stop. Whether it was noted; a number of
    /// [`MOST`] or more is not.
    pub fn runs(&self, core: u32, id: u32) -> bool {
        let place = usize::try_from(core).ok().and_then(|n| self.ids.get(n));
        let (Some(place), Some(bit)) = (place, 1u64.checked_shl(core)) else {
            return false;
        };
        // The number first: whoever sees the bit finds it there.
        place.store(id, Ordering::SeqCst);
        self.running.fetch_or(bit, Ordering::SeqCst);
        true
    }

    /// Take the turn to write the serial line, for one line or a
    /// few: every core that writes while others run takes it,
    /// whether or not it has the kernel's lock, so that lines come
    /// out whole. Nothing else is done with the turn, and no lock is
    /// taken with it. `wait` is asked between tries whether to try
    /// again.
    ///
    /// Whether the turn was had. A core that did not get it writes
    /// all the same: a line that falls into another is better than
    /// a core that hangs because one died with the turn.
    pub fn speak(&self, core: u32, mut wait: impl FnMut() -> bool) -> bool {
        let Some(word) = core.checked_add(1) else {
            return false;
        };
        loop {
            match self
                .speaks
                .compare_exchange(0, word, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                // A core that comes again has it still.
                Err(has) if has == word => return true,
                Err(_) => {}
            }
            if !wait() {
                return false;
            }
        }
    }

    /// Give the turn back, if `core` has it.
    pub fn spoke(&self, core: u32) {
        if let Some(word) = core.checked_add(1) {
            let _ = self
                .speaks
                .compare_exchange(word, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    /// Whether a core has claimed the stop.
    #[must_use]
    pub fn claimed(&self) -> bool {
        self.by.load(Ordering::SeqCst) != 0
    }

    /// Which core claimed it, where that core knew its number.
    #[must_use]
    pub fn by(&self) -> Option<u32> {
        match self.by.load(Ordering::SeqCst) {
            0 | u32::MAX => None,
            more => more.checked_sub(1),
        }
    }

    /// Claim the stop for the core `core` (`None` for one that does
    /// not know its number). Whether it was had: then `tell` was
    /// given, for every other core that runs, its number at its
    /// interrupt controller, to send it the interrupt nothing holds
    /// back (`crate::x86_64::apic::command::nmi`), and the caller says why
    /// the machine stops. Where it was not had another core
    /// stops the machine already, or this one does and came here
    /// again, and the caller halts with nothing said.
    pub fn claim(&self, core: Option<u32>, mut tell: impl FnMut(u32)) -> bool {
        self.claim_saying(core, |step| {
            if let Step::Tell(id) = step {
                tell(id);
            }
        })
    }

    /// As [`Stopping::claim`], in steps: [`Step::Had`] once the word
    /// is had and before any core is told, for one short line, so
    /// that a core that hangs while it tells the others or says why
    /// has said at least that it stops the machine (review finding
    /// C-H4-13); then [`Step::Tell`] for each core to tell.
    pub fn claim_saying(&self, core: Option<u32>, mut step: impl FnMut(Step)) -> bool {
        let word = core.and_then(|n| n.checked_add(1)).unwrap_or(u32::MAX);
        if self
            .by
            .compare_exchange(0, word, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        step(Step::Had);
        let running = self.running.load(Ordering::SeqCst);
        for (number, id) in (0u32..).zip(self.ids.iter()) {
            let runs = 1u64
                .checked_shl(number)
                .is_some_and(|bit| running & bit != 0);
            if runs && core != Some(number) {
                step(Step::Tell(id.load(Ordering::SeqCst)));
            }
        }
        true
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Mutex;
    use std::vec::Vec;

    #[test]
    fn the_core_that_stops_tells_every_other_that_runs_and_no_other() {
        let s = Stopping::new();
        assert!(s.runs(0, 0));
        assert!(s.runs(1, 0x21));
        // Core 2 arrived and never said it runs; core 3 runs.
        assert!(s.runs(3, 0x23));
        assert!(!s.claimed());
        let mut told = Vec::new();
        assert!(s.claim(Some(1), |id| told.push(id)));
        assert_eq!(told, [0, 0x23]);
        assert!(s.claimed());
        assert_eq!(s.by(), Some(1));
    }

    /// The kernel never calls `new`: it maps a page of zeros, and
    /// every part of the type is an integer that `new` makes zero.
    /// Cores that write at once write one after another, and a core
    /// that does not get the turn in its bound is told so and holds
    /// nothing; only its holder gives a turn back.
    #[test]
    fn the_serial_lines_turn_is_one_cores_at_a_time() {
        use core::sync::atomic::AtomicU32;
        let s = Stopping::new();
        let inside = AtomicU32::new(0);
        let together = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for core in 0..4u32 {
                let (s, inside, together) = (&s, &inside, &together);
                scope.spawn(move || {
                    for _ in 0..20_000 {
                        assert!(s.speak(core, || {
                            std::hint::spin_loop();
                            true
                        }));
                        if inside.swap(1, Ordering::SeqCst) != 0 {
                            together.fetch_add(1, Ordering::SeqCst);
                        }
                        std::hint::spin_loop();
                        inside.store(0, Ordering::SeqCst);
                        s.spoke(core);
                    }
                });
            }
        });
        assert_eq!(together.load(Ordering::SeqCst), 0);
        // Free again; had, and had again by the same core; not by
        // another within its bound, which then cannot give it back.
        assert!(s.speak(2, || false));
        assert!(s.speak(2, || false));
        let mut asked = 0;
        assert!(!s.speak(3, || {
            asked += 1;
            asked < 5
        }));
        assert_eq!(asked, 5);
        s.spoke(3);
        assert!(!s.speak(3, || false));
        s.spoke(2);
        assert!(s.speak(3, || false));
        // The core with no number there is has no turn.
        assert!(!s.speak(u32::MAX, || true));
    }

    #[test]
    fn it_fits_the_page_the_kernel_maps_for_it() {
        assert!(core::mem::size_of::<Stopping>() <= 4096);
        assert!(core::mem::align_of::<Stopping>() <= 8);
        let fresh = Stopping::new();
        assert_eq!(fresh.by.load(Ordering::Relaxed), 0);
        assert_eq!(fresh.running.load(Ordering::Relaxed), 0);
        assert!(fresh.ids.iter().all(|id| id.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn a_second_stop_says_nothing_and_tells_nobody() {
        let s = Stopping::new();
        s.runs(0, 0);
        s.runs(1, 1);
        assert!(s.claim(Some(0), |_| {}));
        // Another core, and the same core once more (a fault while
        // it says why).
        for core in [Some(1), Some(0), None] {
            let mut told = 0;
            assert!(!s.claim(core, |_| told += 1));
            assert_eq!(told, 0);
        }
        assert_eq!(s.by(), Some(0));
    }

    #[test]
    fn a_core_with_no_number_stops_the_machine_and_tells_all() {
        let s = Stopping::new();
        s.runs(0, 7);
        s.runs(63, 9);
        assert!(!s.runs(64, 1));
        assert!(!s.runs(u32::MAX, 1));
        let mut told = Vec::new();
        assert!(s.claim(None, |id| told.push(id)));
        assert_eq!(told, [7, 9]);
        assert!(s.claimed());
        assert_eq!(s.by(), None);
    }

    /// Many cores stop at once: exactly one has the word, and each
    /// of the others was sent the interrupt once.
    #[test]
    fn of_many_cores_that_stop_at_once_one_reports() {
        for _ in 0..200 {
            let s = Stopping::new();
            for core in 0..8 {
                s.runs(core, 0x100 + core);
            }
            let told = Mutex::new(Vec::new());
            let won: Vec<bool> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8u32)
                    .map(|core| {
                        let (s, told) = (&s, &told);
                        scope.spawn(move || s.claim(Some(core), |id| told.lock().unwrap().push(id)))
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert_eq!(won.iter().filter(|w| **w).count(), 1);
            let winner = won.iter().position(|w| *w).unwrap() as u32;
            let mut told = told.into_inner().unwrap();
            told.sort_unstable();
            let expected: Vec<u32> = (0..8u32)
                .filter(|core| *core != winner)
                .map(|core| 0x100 + core)
                .collect();
            assert_eq!(told, expected);
            assert_eq!(s.by(), Some(winner));
        }
    }

    /// The short line comes after the word is had and before anyone
    /// is told, and not at all where the word is not had.
    #[test]
    fn the_first_line_is_said_before_any_core_is_told() {
        let s = Stopping::new();
        s.runs(0, 10);
        s.runs(1, 11);
        let mut did = Vec::new();
        assert!(s.claim_saying(Some(0), |step| did.push(step)));
        assert_eq!(did, [Step::Had, Step::Tell(11)]);
        assert!(!s.claim_saying(Some(1), |_| panic!("said or told")));
    }

    /// A core that begins to run while another claims the stop is
    /// told, or sees the claim: never neither (review finding
    /// C-H4-14). Two threads, many times, started together.
    #[test]
    fn a_core_that_begins_to_run_during_a_claim_is_told_or_sees_it() {
        use std::sync::Barrier;
        for round in 0..20_000u32 {
            let s = Stopping::new();
            s.runs(0, 100);
            let gate = Barrier::new(2);
            let (saw, told) = std::thread::scope(|scope| {
                let begins = scope.spawn(|| {
                    gate.wait();
                    s.runs(1, 101);
                    s.claimed()
                });
                let stops = scope.spawn(|| {
                    gate.wait();
                    let mut told = false;
                    assert!(s.claim(Some(0), |id| told |= id == 101));
                    told
                });
                (begins.join().unwrap(), stops.join().unwrap())
            });
            assert!(saw || told, "round {round}: neither told nor saw the claim");
        }
    }

    /// Cores that begin to run at the same moment are all noted:
    /// none writes over what another wrote. Four threads, many
    /// times, started together; a stop then tells every one.
    #[test]
    fn cores_that_begin_to_run_together_are_all_noted() {
        use std::sync::Barrier;
        for round in 0..5_000u32 {
            let s = Stopping::new();
            let gate = Barrier::new(4);
            std::thread::scope(|scope| {
                for core in 1..=4u32 {
                    let (s, gate) = (&s, &gate);
                    scope.spawn(move || {
                        gate.wait();
                        assert!(s.runs(core, 100 + core));
                    });
                }
            });
            let mut told = Vec::new();
            assert!(s.claim(Some(0), |id| told.push(id)));
            assert_eq!(told, [101, 102, 103, 104], "round {round}");
        }
    }
}
