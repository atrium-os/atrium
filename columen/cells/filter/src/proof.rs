//! Whether nobody else has our address, as far as this cell has seen itself
//! (docs/spec/columen-uplink.md §2). The uplink says which address is ours,
//! and one that was taken over could say the router's: then it may not speak
//! for it, as the router answers.

/// An address of IPv4.
type Four = [u8; 4];

/// How often it has to be asked who has it.
const TIMES: u32 = 3;
/// In how many seconds another card may speak for it once. Who does so twice
/// has it.
const TWICE: u64 = 10;

/// What was asked and heard of one address.
#[derive(Clone, Copy, Debug)]
pub struct Proof {
    second: u64,
    /// This one was asked for so many times, the last time then, and nobody
    /// has answered.
    asked: Option<(Four, u32, u64)>,
    /// Nobody else had this one.
    free: Option<Four>,
    /// When another card last spoke for it.
    claimed: Option<u64>,
}

impl Proof {
    /// Nothing yet, by a clock that counts so much in a second.
    #[must_use]
    pub const fn new(second: u64) -> Proof {
        Proof {
            second,
            asked: None,
            free: None,
            claimed: None,
        }
    }

    /// The card asks, as nobody, who has this address. While one is ours the
    /// others say nothing of it.
    pub fn asks(&mut self, now: u64, address: Four, ours: Option<Four>) {
        if ours.is_some_and(|ours| ours != address) {
            return;
        }
        let times = match self.asked {
            // Too soon after the last one: it would be lost with it.
            Some((same, _, last)) if same == address => {
                if now < last.saturating_add(self.second / 2) {
                    return;
                }
                self.asked.map_or(0, |(_, times, _)| times)
            }
            _ => 0,
        };
        self.asked = Some((address, times.saturating_add(1), now));
    }

    /// Another card said by ARP that it has this address.
    pub fn claims(&mut self, now: u64, address: Four) {
        self.asked = self.asked.filter(|(asked, ..)| *asked != address);
        if self.free != Some(address) {
            return;
        }
        let again = self.second.saturating_mul(TWICE);
        let before = self.claimed.replace(now);
        if before.is_some_and(|at| now < at.saturating_add(again)) {
            self.free = None;
        }
    }

    /// Whether the uplink may say that this one, which it says is ours, is
    /// our card's.
    pub fn may(&mut self, now: u64, ours: Four) -> bool {
        if self.free == Some(ours) {
            return true;
        }
        let asked = self.asked.filter(|(address, times, last)| {
            *address == ours && *times >= TIMES && now >= last.saturating_add(self.second)
        });
        if asked.is_some() {
            (self.asked, self.free, self.claimed) = (None, Some(ours), None);
        }
        asked.is_some()
    }

    /// This is ours from now on, or nothing is. What was ours before has to
    /// be asked for anew.
    pub fn is_ours(&mut self, ours: Option<Four>) {
        self.free = self.free.filter(|free| Some(*free) == ours);
    }

    /// The cable is another one, and the network may be.
    pub fn forgets(&mut self) {
        (self.asked, self.free) = (None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::{Four, Proof};

    const OURS: Four = [10, 0, 2, 15];
    const ROUTER: Four = [10, 0, 2, 2];

    /// Asked three times, the last time at 2000.
    fn asked(address: Four, ours: Option<Four>) -> Proof {
        let mut proof = Proof::new(1000);
        for now in [1_000, 1_500, 2_000] {
            assert!(!proof.may(9_000, address));
            proof.asks(now, address, ours);
        }
        proof
    }

    #[test]
    fn an_address_is_ours_when_nobody_answers_for_it() {
        for ours in [None, Some(OURS)] {
            let mut proof = asked(OURS, ours);
            assert!(!proof.may(2_999, OURS));
            assert!(!proof.may(3_000, ROUTER));
            assert!(proof.may(3_000, OURS) && proof.may(3_000, OURS));
        }
        // Three at once are one.
        let mut proof = Proof::new(1000);
        for now in [1_000, 1_499, 1_499, 1_499] {
            proof.asks(now, OURS, None);
        }
        assert!(!proof.may(9_000, OURS));
        // And what was asked of another counts for nothing, nor in between.
        let mut proof = asked(ROUTER, Some(OURS));
        assert!(!proof.may(9_000, ROUTER));
        proof = asked(OURS, None);
        proof.asks(2_500, ROUTER, None);
        assert!(!proof.may(9_000, OURS));
    }

    #[test]
    fn who_is_there_keeps_its_address() {
        for at in [500, 1_200, 1_700, 2_999] {
            let mut proof = Proof::new(1000);
            for now in [1_000, 1_500, 2_000] {
                if at < now && at + 500 >= now {
                    proof.claims(at, ROUTER);
                }
                proof.asks(now, ROUTER, Some(ROUTER));
            }
            if at > 2_000 {
                proof.claims(at, ROUTER);
            }
            // Before the first question it is for that to find out.
            assert_eq!(proof.may(3_000, ROUTER), at == 500, "{at}");
        }
        let mut proof = asked(OURS, None);
        proof.claims(2_100, ROUTER);
        assert!(proof.may(3_000, OURS));
    }

    #[test]
    fn one_who_comes_later_and_stays_has_it() {
        let mut proof = asked(OURS, None);
        assert!(proof.may(3_000, OURS));
        for now in [4_000, 14_000, 24_000] {
            proof.claims(now, OURS);
            assert!(proof.may(now, OURS));
        }
        proof.claims(33_999, OURS);
        assert!(!proof.may(99_000, OURS));
        // It can be shown anew, and then it counts from nothing.
        for now in [40_000, 41_000, 42_000] {
            proof.asks(now, OURS, Some(OURS));
        }
        assert!(proof.may(43_000, OURS));
        proof.claims(43_001, OURS);
        assert!(proof.may(43_001, OURS));
    }

    #[test]
    fn another_network_has_to_be_asked() {
        let mut first = asked(OURS, None);
        assert!(first.may(3_000, OURS));
        for how in 0..3 {
            let mut proof = first;
            match how {
                0 => proof.is_ours(Some(OURS)),
                1 => (proof.is_ours(None), proof.is_ours(Some(OURS))).0,
                _ => proof.forgets(),
            }
            assert_eq!(proof.may(9_000, OURS), how == 0, "{how}");
        }
        let mut proof = asked(OURS, None);
        proof.forgets();
        assert!(!proof.may(9_000, OURS));
        // What was asked for before it was ours counts.
        let mut proof = asked(OURS, None);
        proof.is_ours(Some(OURS));
        assert!(proof.may(3_000, OURS));
    }
}
