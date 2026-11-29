//! Broker-owned renderer tickets. A renderer never sees the link's ticket
//! namespace; resetting its two slots also retires the old slot credits.
use std::collections::HashMap;

pub(super) const MAX_TICKETS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub global: u32,
    pub ticket: u32,
}

struct Want {
    local: u32,
    route: Option<Route>,
}

#[derive(Default)]
pub(super) struct Tickets {
    issued: u32,
    drained: u32,
    retired: u32,
    pending: HashMap<u32, Want>,
}

impl Tickets {
    pub fn start(&mut self, local: u32, route: Route) -> Result<Option<u32>, &'static str> {
        if self.pending.len() >= MAX_TICKETS {
            return Ok(None);
        }
        // Never recycle a renderer ticket, even across links or slot resets.
        self.issued = self
            .issued
            .checked_add(1)
            .ok_or("renderer stream ticket space exhausted")?;
        self.pending.insert(
            self.issued,
            Want {
                local,
                route: Some(route),
            },
        );
        Ok(Some(self.issued))
    }

    /// A nonzero retired ticket used the old slots. A None route used these
    /// slots but lost its window, so its Data still needs a slot credit.
    pub fn old_slots(&self, ticket: u32) -> bool {
        self.drained < ticket && ticket <= self.retired
    }

    pub fn route(&mut self, ticket: u32, local: u32) -> Result<Option<Route>, String> {
        let route = self
            .pending
            .get(&ticket)
            .filter(|w| w.local == local)
            .map(|w| w.route)
            .ok_or_else(|| format!("unexpected stream ticket {ticket} for window {local}"))?;
        // Ordered renderer channel: once an answer using the new slots has
        // arrived, no old-slot answers can still be in flight.
        self.drained = self.retired;
        Ok(route)
    }

    pub fn finish(&mut self, ticket: u32, local: u32) -> Result<Option<Route>, String> {
        let route = self.route(ticket, local)?;
        self.pending.remove(&ticket);
        Ok(route)
    }

    /// Keep a tombstone until that renderer's End: in-flight chunks for a
    /// destroyed window remain valid and cannot go to its replacement.
    pub fn cancel_window(&mut self, global: u32) -> impl Iterator<Item = Route> + '_ {
        self.pending.values_mut().filter_map(move |w| {
            if w.route.is_some_and(|r| r.global == global) {
                w.route.take()
            } else {
                None
            }
        })
    }

    pub fn reset_slots(&mut self) -> impl Iterator<Item = Route> + '_ {
        if self.drained == self.retired {
            self.drained = self.pending.keys().min().map_or(self.issued, |id| id - 1);
        }
        self.retired = self.issued;
        self.pending.drain().filter_map(|(_, w)| w.route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_and_reused_local_and_external_ticket_have_distinct_routes() {
        let mut t = Tickets::default();
        let first = Route {
            global: 801,
            ticket: 1,
        };
        let second = Route {
            global: 999,
            ticket: 1,
        };
        let i = t.start(7, first).unwrap().unwrap();
        assert_eq!(t.cancel_window(801).collect::<Vec<_>>(), [first]);
        let j = t.start(7, second).unwrap().unwrap();
        assert_eq!(t.route(i, 7).unwrap(), None); // credit old slot, discard bytes
        assert!(t.finish(j, 8).is_err()); // a different window cannot retire j
        assert_eq!(t.finish(i, 7).unwrap(), None);
        assert!(t.finish(i, 7).is_err());
        assert_eq!(t.reset_slots().collect::<Vec<_>>(), [second]);
        let k = t.start(7, second).unwrap().unwrap();
        assert!(t.old_slots(j) && !t.old_slots(0) && !t.old_slots(k));
        assert_eq!(t.finish(k, 7).unwrap(), Some(second));
        assert!(!t.old_slots(j));
    }

    #[test]
    fn bounded_tombstones_and_explicit_ticket_exhaustion() {
        let mut t = Tickets::default();
        for ticket in 0..MAX_TICKETS as u32 {
            let route = Route { global: 9, ticket };
            assert!(t.start(2, route).unwrap().is_some());
            assert_eq!(t.cancel_window(9).count(), 1);
        }
        let route = Route {
            global: 10,
            ticket: 22,
        };
        assert_eq!(t.start(8, route).unwrap(), None);
        assert_eq!(t.reset_slots().count(), 0);
        t.issued = u32::MAX - 1;
        assert_eq!(t.start(8, route).unwrap(), Some(u32::MAX));
        assert!(t.start(9, route).is_err());
    }
}
