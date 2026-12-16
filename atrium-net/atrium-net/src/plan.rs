//! From a checked lease to host changes, and back. Pure: `main` executes
//! the actions and reports failures.

use net_proto::{LeaseV4, Route};
use std::net::Ipv4Addr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    AddAddr { addr: Ipv4Addr, prefix: u8 },
    DelAddr { addr: Ipv4Addr },
    /// `gw` unspecified: on-link through our own address.
    AddRoute(Route),
    DelRoute(Route),
    SetMtu(u16),
    /// Back to the port's own MTU ([`DEFAULT_MTU`]): a network's MTU does
    /// not follow the port to the next network. Done only if it differs.
    ResetMtu,
    SetDns(Vec<Ipv4Addr>),
}

/// A port's MTU when no network says otherwise (Ethernet and Wi-Fi).
pub const DEFAULT_MTU: u16 = 1500;

/// What this interface currently has applied.
#[derive(Clone, Debug, Default)]
pub struct Applied {
    pub lease: Option<LeaseV4>,
}

/// The lease's own routes. The default route through its router is not
/// here: which interface carries it is the egress policy's (egress.rs).
fn routes_of(l: &LeaseV4) -> Vec<Route> {
    l.routes.clone()
}

impl Applied {
    /// Changes to go from what is applied to `new`. Unchanged parts are
    /// left alone, so a renewal with the same values does nothing.
    pub fn bind(&mut self, new: LeaseV4) -> Vec<Action> {
        let mut a = Vec::new();
        let old = self.lease.take();
        let same_addr = old.as_ref().is_some_and(|o| o.addr == new.addr && o.prefix == new.prefix);
        let old_routes = old.as_ref().map(routes_of).unwrap_or_default();
        let new_routes = routes_of(&new);
        for r in old_routes.iter().filter(|r| !same_addr || !new_routes.contains(r)) {
            a.push(Action::DelRoute(*r));
        }
        if let Some(o) = &old {
            if !same_addr {
                a.push(Action::DelAddr { addr: o.addr });
            }
        }
        if !same_addr {
            a.push(Action::AddAddr { addr: new.addr, prefix: new.prefix });
        }
        // Specific routes before the default, so nothing leaks through the
        // default while they are missing.
        let mut add: Vec<Route> = new_routes.into_iter().filter(|r| !same_addr || !old_routes.contains(r)).collect();
        add.sort_by_key(|r| std::cmp::Reverse(r.prefix));
        a.extend(add.into_iter().map(Action::AddRoute));
        if new.mtu.is_some() && old.as_ref().map(|o| o.mtu) != Some(new.mtu) {
            a.push(Action::SetMtu(new.mtu.unwrap()));
        }
        if old.as_ref().map(|o| &o.dns) != Some(&new.dns) && !new.dns.is_empty() {
            a.push(Action::SetDns(new.dns.clone()));
        }
        // No MTU now, but one before (or unknown: the first lease, maybe
        // after a restart that left an earlier network's MTU on the port).
        if new.mtu.is_none() && old.as_ref().map_or(true, |o| o.mtu.is_some()) {
            a.push(Action::ResetMtu);
        }
        self.lease = Some(new);
        a
    }

    pub fn lose(&mut self) -> Vec<Action> {
        let Some(o) = self.lease.take() else { return vec![] };
        let mut a: Vec<Action> = routes_of(&o).into_iter().map(Action::DelRoute).collect();
        a.push(Action::DelAddr { addr: o.addr });
        if o.mtu.is_some() {
            a.push(Action::ResetMtu);
        }
        a
    }
}

pub(crate) fn is_port_bytes(name: &[u8]) -> bool {
    const VIRTUAL: [&[u8]; 13] = [
        b"lo", b"bridge", b"tap", b"tun", b"epair", b"vlan", b"gif",
        b"gre", b"pflog", b"pfsync", b"wg", b"lagg", b"enc",
    ];
    if name.is_empty() {
        return false;
    }
    let mut k = 0usize;
    while k < VIRTUAL.len() {
        let p = VIRTUAL[k];
        if name.len() >= p.len() {
            let mut matched = true;
            let mut j = 0usize;
            while j < p.len() {
                if name[j] != p[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched && (name.len() == p.len() || name[p.len()].is_ascii_digit()) {
                return false;
            }
        }
        k += 1;
    }
    true
}

/// An interface atrium-net could manage when it arrives: not loopback, a
/// tunnel, a bridge, or a jail's or VPN's own virtual interface.
pub fn is_port(name: &str) -> bool {
    is_port_bytes(name.as_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ports_and_virtual_interfaces() {
        for p in ["wlan0", "em0", "ue0", "vtnet1", "igc0", "re0", "tapir0"] {
            assert!(super::is_port(p), "{p}");
        }
        for v in ["lo0", "bridge0", "tap3", "tun0", "epair0a", "epair12b", "vlan100", "wg0", "pflog0", "enc0", ""] {
            assert!(!super::is_port(v), "{v}");
        }
    }

    use super::*;

    fn l(addr: [u8; 4], dns: u8) -> LeaseV4 {
        LeaseV4 {
            addr: addr.into(),
            prefix: 24,
            router: Some(Ipv4Addr::new(addr[0], addr[1], addr[2], 1)),
            routes: vec![Route { dst: Ipv4Addr::new(10, 9, 0, 0), prefix: 16, gw: Ipv4Addr::new(addr[0], addr[1], addr[2], 2) }],
            dns: vec![Ipv4Addr::new(addr[0], addr[1], addr[2], dns)],
            mtu: None,
            lease_s: 600,
            server: Ipv4Addr::new(addr[0], addr[1], addr[2], 1),
            metered: false,
        }
    }

    #[test]
    fn first_bind_renewal_change_loss() {
        let mut a = Applied::default();
        let first = a.bind(l([10, 77, 0, 5], 1));
        assert_eq!(first[0], Action::AddAddr { addr: Ipv4Addr::new(10, 77, 0, 5), prefix: 24 });
        assert!(matches!(first[1], Action::AddRoute(Route { prefix: 16, .. })));
        assert!(matches!(first[2], Action::SetDns(_)));
        assert_eq!(first[3], Action::ResetMtu, "the first lease: whatever MTU the port had goes");
        assert_eq!(first.len(), 4, "no default route: egress.rs places it");
        // Renewal with identical values: nothing.
        assert!(a.bind(l([10, 77, 0, 5], 1)).is_empty());
        // New DNS only.
        assert_eq!(a.bind(l([10, 77, 0, 5], 3)), vec![Action::SetDns(vec![Ipv4Addr::new(10, 77, 0, 3)])]);
        // New network: routes out, address swapped, routes in.
        let moved = a.bind(l([192, 168, 7, 9], 1));
        assert!(matches!(moved[0], Action::DelRoute(_)));
        assert_eq!(moved[1], Action::DelAddr { addr: Ipv4Addr::new(10, 77, 0, 5) });
        assert_eq!(moved[2], Action::AddAddr { addr: Ipv4Addr::new(192, 168, 7, 9), prefix: 24 });
        let lost = a.lose();
        assert_eq!(lost.last(), Some(&Action::DelAddr { addr: Ipv4Addr::new(192, 168, 7, 9) }));
        assert!(a.lose().is_empty());
    }

    #[test]
    fn a_networks_mtu_stays_with_it() {
        let mut a = Applied::default();
        let with = |m| LeaseV4 { mtu: m, ..l([10, 77, 0, 5], 1) };
        assert!(a.bind(with(Some(1400))).contains(&Action::SetMtu(1400)));
        assert!(a.bind(with(Some(1400))).is_empty(), "renewal: nothing");
        assert_eq!(a.bind(with(None)), vec![Action::ResetMtu], "the network stopped saying");
        assert!(a.bind(with(None)).is_empty());
        a.bind(with(Some(9000)));
        assert_eq!(a.lose().last(), Some(&Action::ResetMtu), "left: not onto the next network");
        assert!(!a.bind(with(None)).contains(&Action::SetMtu(9000)));
    }
}
