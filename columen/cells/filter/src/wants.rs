//! Whom the lanes want to reach and nobody knows yet
//! (docs/spec/columen-uplink.md §2): a question for the uplink each, which
//! has a second for the answer.

use crate::address::Address;

/// How many there can be.
pub const MOST_WANTS: usize = 32;
/// How many a lane can begin.
pub const EACH_LANE: usize = 4;

#[derive(Clone, Copy, Debug)]
struct Want {
    address: Address,
    /// Who began it.
    lane: u8,
    /// Until when the answer is waited for.
    until: u64,
    /// The uplink knows of it.
    said: bool,
}

/// All of them.
#[derive(Clone, Copy, Debug)]
pub struct Wants {
    rows: [Option<Want>; MOST_WANTS],
}

impl Wants {
    /// Nobody is wanted.
    pub const NONE: Wants = Wants {
        rows: [None; MOST_WANTS],
    };

    /// This lane wants this one: until when it may wait for it, and whether
    /// the uplink has to hear of it. Nothing if it has too many, or all have.
    pub fn want(
        &mut self,
        address: Address,
        lane: u8,
        (now, second): (u64, u64),
    ) -> Option<(u64, bool)> {
        for row in &mut self.rows {
            *row = row.filter(|want| now < want.until);
        }
        let mut all = self.rows.iter().flatten();
        if let Some(want) = all.find(|want| want.address == address) {
            return Some((want.until, false));
        }
        let all = self.rows.iter().flatten();
        if all.filter(|want| want.lane == lane).count() >= EACH_LANE {
            return None;
        }
        let until = now.saturating_add(second);
        *self.rows.iter_mut().find(|row| row.is_none())? = Some(Want {
            address,
            lane,
            until,
            said: false,
        });
        Some((until, true))
    }

    /// Whether this one is still waited for.
    #[must_use]
    pub fn has(&self, address: Address, now: u64) -> bool {
        let mut all = self.rows.iter().flatten();
        all.any(|want| want.address == address && now < want.until)
    }

    /// It is known, or nobody is there.
    pub fn is_over(&mut self, address: Address) {
        for row in &mut self.rows {
            *row = row.filter(|want| want.address != address);
        }
    }

    /// One that the uplink has not heard of, which it does now.
    pub fn say(&mut self) -> Option<Address> {
        let mut all = self.rows.iter_mut().flatten();
        let want = all.find(|want| !want.said)?;
        want.said = true;
        Some(want.address)
    }

    /// Another uplink is there, which has heard of none.
    pub fn again(&mut self) {
        for want in self.rows.iter_mut().flatten() {
            want.said = false;
        }
    }
}
