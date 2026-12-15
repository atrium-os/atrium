//! What a jailed `atrium-lease` may ask of `atrium-net`, and the checks
//! `atrium-net` runs before it touches the host (docs/spec/atrium-net.md §5.2).
//!
//! atrium-lease parses DHCP and router advertisements; a compromised one can
//! send any proposal it likes. Everything here assumes that: a proposal is
//! applied only if [`check_v4`] accepts it, and the interface otherwise keeps
//! its last good state.

pub mod tunnel;

use aura_ipc::Line;
use std::net::Ipv4Addr;

/// The app address range (network.md §0). Nothing from the wire may claim it.
pub const APP_NET: (Ipv4Addr, u8) = (Ipv4Addr::new(100, 64, 0, 0), 16);
pub const MAX_ROUTES: usize = 16;
pub const MAX_DNS: usize = 3;
pub const MIN_LEASE_S: u32 = 60;
pub const MAX_LEASE_S: u32 = 7 * 24 * 3600;
pub const MTU_MIN: u16 = 1280;
pub const MTU_MAX: u16 = 9000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub dst: Ipv4Addr,
    pub prefix: u8,
    pub gw: Ipv4Addr,
}

/// An IPv4 lease as atrium-lease proposes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseV4 {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    /// Classless static routes (RFC 3442); when present they replace `router`.
    pub routes: Vec<Route>,
    pub dns: Vec<Ipv4Addr>,
    pub mtu: Option<u16>,
    pub lease_s: u32,
    pub server: Ipv4Addr,
    /// The server says the uplink is metered (Android's hotspot marker).
    /// Advisory only: it changes no routing, it is reported to apps.
    pub metered: bool,
}

/// What the rest of the host already uses, so a lease cannot overlap it.
#[derive(Clone, Debug, Default)]
pub struct HostView {
    /// (address, prefix) of every other interface.
    pub others: Vec<(Ipv4Addr, u8)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Prefix,
    Address,
    Overlap,
    Router,
    Routes,
    Dns,
    Lease,
    Mtu,
}

pub fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else if prefix >= 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix as u32)
    }
}

pub fn in_net(a: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    (u32::from(a) & mask(prefix)) == (u32::from(net) & mask(prefix))
}

fn nets_overlap(a: Ipv4Addr, ap: u8, b: Ipv4Addr, bp: u8) -> bool {
    let p = ap.min(bp);
    in_net(a, b, p)
}

/// Unicast and none of the special ranges a DHCP server has no business
/// handing out (§5.2).
pub fn ordinary_unicast(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_unspecified()
        || o[0] == 0
        || a.is_loopback()
        || a.is_link_local()
        || a.is_multicast()
        || a.is_broadcast()
        || o[0] >= 240
        || in_net(a, APP_NET.0, APP_NET.1))
}

/// An IPv6 DNS server from an RA is usable if it is a global (2000::/3),
/// unique-local (fc00::/7) or link-local unicast address: not loopback,
/// multicast, unspecified, or an IPv4 address in IPv6 clothing.
pub fn ordinary_unicast6(a: std::net::Ipv6Addr) -> bool {
    let s = a.segments();
    let global = s[0] & 0xe000 == 0x2000;
    let ula = s[0] & 0xfe00 == 0xfc00;
    let ll = s[0] & 0xffc0 == 0xfe80 && s[1..4] == [0, 0, 0];
    // 2002::/16 (6to4) and 2001:0::/32 (Teredo) embed IPv4 addresses.
    let tunnel = s[0] == 0x2002 || (s[0] == 0x2001 && s[1] == 0);
    (global && !tunnel) || ula || ll
}

/// A DHCPv6 address proposed by atrium-lease: global or unique-local
/// unicast, lifetimes at most a week, preferred within valid, and not an
/// address another interface of this host has.
pub fn check_lease6(a: std::net::Ipv6Addr, pref: u32, valid: u32, others: &[std::net::Ipv6Addr]) -> Result<(), Refused> {
    if !ordinary_unicast6(a) || a.segments()[0] & 0xffc0 == 0xfe80 || others.contains(&a) {
        return Err(Refused::Address);
    }
    if valid == 0 || valid > 7 * 86400 || pref > valid {
        return Err(Refused::Lease);
    }
    Ok(())
}

/// RDNSS servers proposed by atrium-lease.
pub fn check_dns6(d: &[std::net::Ipv6Addr]) -> Result<(), Refused> {
    if d.len() > MAX_DNS || d.iter().any(|&a| !ordinary_unicast6(a)) {
        return Err(Refused::Dns);
    }
    for (i, a) in d.iter().enumerate() {
        if d[..i].contains(a) {
            return Err(Refused::Dns);
        }
    }
    Ok(())
}

pub fn check_v4(l: &LeaseV4, host: &HostView) -> Result<(), Refused> {
    if !(8..=30).contains(&l.prefix) {
        return Err(Refused::Prefix);
    }
    let m = mask(l.prefix);
    let a = u32::from(l.addr);
    // Not the network or broadcast address of its own subnet.
    if !ordinary_unicast(l.addr) || a & !m == 0 || a & !m == !m {
        return Err(Refused::Address);
    }
    if nets_overlap(l.addr, l.prefix, APP_NET.0, APP_NET.1) {
        return Err(Refused::Overlap);
    }
    if host.others.iter().any(|&(o, p)| nets_overlap(l.addr, l.prefix, o, p)) {
        return Err(Refused::Overlap);
    }
    if let Some(r) = l.router {
        if !ordinary_unicast(r) || r == l.addr || !in_net(r, l.addr, l.prefix) {
            return Err(Refused::Router);
        }
    }
    if l.routes.len() > MAX_ROUTES {
        return Err(Refused::Routes);
    }
    for r in &l.routes {
        if r.prefix > 32 || u32::from(r.dst) & !mask(r.prefix) != 0 {
            return Err(Refused::Routes);
        }
        // A route may never cover the app range or loopback.
        if nets_overlap(r.dst, r.prefix, APP_NET.0, APP_NET.1)
            || nets_overlap(r.dst, r.prefix, Ipv4Addr::new(127, 0, 0, 0), 8)
        {
            return Err(Refused::Routes);
        }
        // Gateway 0.0.0.0 means on-link (RFC 3442); otherwise on our subnet.
        if !r.gw.is_unspecified() && (!ordinary_unicast(r.gw) || r.gw == l.addr || !in_net(r.gw, l.addr, l.prefix)) {
            return Err(Refused::Routes);
        }
    }
    if l.dns.len() > MAX_DNS || l.dns.iter().any(|&d| !ordinary_unicast(d)) {
        return Err(Refused::Dns);
    }
    if l.lease_s < MIN_LEASE_S {
        return Err(Refused::Lease);
    }
    if let Some(mtu) = l.mtu {
        if !(MTU_MIN..=MTU_MAX).contains(&mtu) {
            return Err(Refused::Mtu);
        }
    }
    Ok(())
}

impl LeaseV4 {
    /// `lease4 addr=A/P router=R routes=D/P@G,.. dns=A,B mtu=N secs=S server=S`
    pub fn to_line(&self) -> Line {
        let mut l = Line::new("lease4")
            .with("addr", format!("{}/{}", self.addr, self.prefix))
            .with("secs", self.lease_s.min(MAX_LEASE_S))
            .with("server", self.server);
        if let Some(r) = self.router {
            l = l.with("router", r);
        }
        if !self.routes.is_empty() {
            let v: Vec<String> = self.routes.iter().map(|r| format!("{}/{}@{}", r.dst, r.prefix, r.gw)).collect();
            l = l.with("routes", v.join(","));
        }
        if !self.dns.is_empty() {
            let v: Vec<String> = self.dns.iter().map(|d| d.to_string()).collect();
            l = l.with("dns", v.join(","));
        }
        if let Some(m) = self.mtu {
            l = l.with("mtu", m);
        }
        if self.metered {
            l = l.with("metered", 1);
        }
        l
    }

    pub fn from_line(l: &Line) -> Option<LeaseV4> {
        if l.verb != "lease4" {
            return None;
        }
        let (addr, prefix) = cidr(l.get("addr")?)?;
        let routes = match l.get("routes") {
            None => Vec::new(),
            Some(s) => s
                .split(',')
                .map(|r| {
                    let (net, gw) = r.split_once('@')?;
                    let (dst, prefix) = cidr(net)?;
                    Some(Route { dst, prefix, gw: gw.parse().ok()? })
                })
                .collect::<Option<Vec<_>>>()?,
        };
        let dns = match l.get("dns") {
            None => Vec::new(),
            Some(s) => s.split(',').map(|d| d.parse().ok()).collect::<Option<Vec<_>>>()?,
        };
        Some(LeaseV4 {
            addr,
            prefix,
            router: match l.get("router") { Some(r) => Some(r.parse().ok()?), None => None },
            routes,
            dns,
            mtu: match l.get("mtu") { Some(m) => Some(m.parse().ok()?), None => None },
            lease_s: l.num("secs")?,
            server: l.get("server")?.parse().ok()?,
            metered: l.get("metered") == Some("1"),
        })
    }
}

fn cidr(s: &str) -> Option<(Ipv4Addr, u8)> {
    let (a, p) = s.split_once('/')?;
    if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let p: u8 = p.parse().ok()?;
    (p <= 32).then_some(())?;
    Some((a.parse().ok()?, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> LeaseV4 {
        LeaseV4 {
            addr: Ipv4Addr::new(192, 168, 1, 50),
            prefix: 24,
            router: Some(Ipv4Addr::new(192, 168, 1, 1)),
            routes: vec![],
            dns: vec![Ipv4Addr::new(192, 168, 1, 1)],
            mtu: Some(1500),
            lease_s: 3600,
            server: Ipv4Addr::new(192, 168, 1, 1),
            metered: false,
        }
    }

    #[test]
    fn accepts_ordinary_lease_and_roundtrips() {
        let l = good();
        assert_eq!(check_v4(&l, &HostView::default()), Ok(()));
        let line = Line::parse(std::str::from_utf8(&l.to_line().encode().unwrap()).unwrap().trim_end()).unwrap();
        assert_eq!(LeaseV4::from_line(&line), Some(l));
    }

    #[test]
    fn refuses_hostile_leases() {
        let h = HostView { others: vec![(Ipv4Addr::new(10, 0, 2, 15), 24)] };
        let cases: Vec<(Box<dyn Fn(&mut LeaseV4)>, Refused)> = vec![
            (Box::new(|l| l.prefix = 31), Refused::Prefix),
            (Box::new(|l| l.prefix = 4), Refused::Prefix),
            (Box::new(|l| l.addr = Ipv4Addr::new(127, 0, 0, 2)), Refused::Address),
            (Box::new(|l| l.addr = Ipv4Addr::new(224, 0, 0, 5)), Refused::Address),
            (Box::new(|l| l.addr = Ipv4Addr::new(192, 168, 1, 255)), Refused::Address),
            (Box::new(|l| l.addr = Ipv4Addr::new(192, 168, 1, 0)), Refused::Address),
            (Box::new(|l| { l.addr = Ipv4Addr::new(100, 64, 3, 2); l.router = None }), Refused::Address),
            (Box::new(|l| { l.addr = Ipv4Addr::new(100, 0, 0, 5); l.prefix = 8; l.router = None }), Refused::Overlap),
            (Box::new(|l| { l.addr = Ipv4Addr::new(10, 0, 2, 99); l.router = None }), Refused::Overlap),
            (Box::new(|l| l.router = Some(Ipv4Addr::new(8, 8, 8, 8))), Refused::Router),
            (Box::new(|l| l.router = Some(l.addr)), Refused::Router),
            (Box::new(|l| l.routes = vec![Route { dst: Ipv4Addr::new(100, 64, 0, 0), prefix: 10, gw: Ipv4Addr::new(192, 168, 1, 1) }]), Refused::Routes),
            (Box::new(|l| l.routes = vec![Route { dst: Ipv4Addr::new(0, 0, 0, 0), prefix: 1, gw: Ipv4Addr::new(192, 168, 1, 1) }]), Refused::Routes),
            (Box::new(|l| l.routes = vec![Route { dst: Ipv4Addr::new(10, 1, 0, 0), prefix: 16, gw: Ipv4Addr::new(10, 9, 9, 9) }]), Refused::Routes),
            (Box::new(|l| l.routes = vec![Route { dst: Ipv4Addr::new(10, 1, 0, 1), prefix: 16, gw: Ipv4Addr::new(192, 168, 1, 1) }]), Refused::Routes),
            (Box::new(|l| l.routes = vec![Route { dst: Ipv4Addr::new(10, 1, 0, 0), prefix: 16, gw: Ipv4Addr::new(192, 168, 1, 1) }; 17]), Refused::Routes),
            (Box::new(|l| l.dns = vec![Ipv4Addr::new(127, 0, 0, 1)]), Refused::Dns),
            (Box::new(|l| l.dns = vec![Ipv4Addr::new(1, 1, 1, 1); 4]), Refused::Dns),
            (Box::new(|l| l.lease_s = 5), Refused::Lease),
            (Box::new(|l| l.mtu = Some(576)), Refused::Mtu),
        ];
        for (i, (f, want)) in cases.into_iter().enumerate() {
            let mut l = good();
            f(&mut l);
            assert_eq!(check_v4(&l, &h), Err(want), "case {i}: {l:?}");
        }
        // The 0/1 route case above covers half the internet; that is fine on
        // its own (VPN-style), so it is refused only because it covers 100.64.
        let mut l = good();
        l.routes = vec![Route { dst: Ipv4Addr::new(128, 0, 0, 0), prefix: 1, gw: Ipv4Addr::new(192, 168, 1, 1) }];
        assert_eq!(check_v4(&l, &h), Ok(()));
    }

    #[test]
    fn hostile_lines_do_not_parse() {
        for s in ["lease4 addr=1.2.3.4/33 secs=60 server=1.1.1.1", "lease4 addr=1.2.3.4 secs=60 server=1.1.1.1", "lease4 addr=1.2.3.4/24 secs=x server=1.1.1.1", "lease4 addr=1.2.3.4/24 secs=60 server=1.1.1.1 routes=1.0.0.0/8"] {
            assert_eq!(LeaseV4::from_line(&Line::parse(s).unwrap()), None, "{s}");
        }
    }

    #[test]
    fn mask_above_32_does_not_panic() {
        assert_eq!(mask(32), u32::MAX);
        assert_eq!(mask(33), u32::MAX);
        assert_eq!(mask(255), u32::MAX);
        assert!(!in_net(Ipv4Addr::new(10, 0, 0, 1), Ipv4Addr::new(10, 0, 0, 2), 33));
    }

    #[test]
    fn valid_host_name_rejects_trailing_hyphen_and_cidr_rejects_plus() {
        assert!(!valid_host_name("bad-.example"));
        assert!(!valid_host_name("a-."));
        assert!(valid_host_name("good-1.example"));
        assert!(cidr("192.168.1.50/+24").is_none());
    }
}

/// A host name the connectivity probe may put on the wire: LDH labels of
/// 1-63 bytes (spec §4.2).
pub fn valid_host_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 253
        && n.as_bytes().split(|&b| b == b'.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
                && l[0] != b'-'
                && l[l.len() - 1] != b'-'
        })
}

/// A path for the probe's request line: printable ASCII, no spaces, from '/'.
pub fn valid_http_path(p: &str) -> bool {
    p.starts_with('/') && p.len() <= 256 && p.bytes().all(|b| (0x21..0x7f).contains(&b))
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use std::net::Ipv6Addr;

    #[kani::proof]
    fn mask_total_for_all_u8() {
        let p: u8 = kani::any();
        let m = mask(p);
        if p == 0 {
            assert_eq!(m, 0);
        } else if p >= 32 {
            assert_eq!(m, u32::MAX);
        } else {
            assert_eq!(m.leading_ones(), p as u32);
            assert_eq!(m.trailing_zeros(), 32 - p as u32);
        }
    }

    #[kani::proof]
    fn ordinary_unicast_rejects_special_ranges() {
        let o: [u8; 4] = kani::any();
        let a = Ipv4Addr::from(o);
        if ordinary_unicast(a) {
            assert_ne!(o[0], 0);
            assert_ne!(o[0], 127);
            assert!(!(o[0] == 169 && o[1] == 254));
            assert!(o[0] < 224);
            assert!(!(o[0] == 100 && o[1] == 64));
        }
    }

    #[kani::proof]
    fn ordinary_unicast6_rejects_special_ranges() {
        let s: [u16; 8] = kani::any();
        let a = Ipv6Addr::from(s);
        if ordinary_unicast6(a) {
            assert!(!a.is_unspecified());
            assert!(!a.is_loopback());
            assert!(!a.is_multicast());
            assert_ne!(s[0], 0x2002);
            assert!(!(s[0] == 0x2001 && s[1] == 0));
            assert!(!(s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0xffff));
            if s[0] & 0xffc0 == 0xfe80 {
                assert_eq!(&s[1..4], &[0, 0, 0]);
            }
        }
    }

    #[kani::proof]
    fn check_v4_fail_closed_and_bounds() {
        let addr = Ipv4Addr::from(kani::any::<[u8; 4]>());
        let prefix: u8 = kani::any();
        let router = if kani::any() { Some(Ipv4Addr::from(kani::any::<[u8; 4]>())) } else { None };
        let mtu = if kani::any() { Some(kani::any()) } else { None };
        let lease_s: u32 = kani::any();
        let other = (Ipv4Addr::from(kani::any::<[u8; 4]>()), kani::any::<u8>() % 33);
        let l = LeaseV4 {
            addr,
            prefix,
            router,
            routes: Vec::new(),
            dns: Vec::new(),
            mtu,
            lease_s,
            server: Ipv4Addr::from(kani::any::<[u8; 4]>()),
            metered: kani::any(),
        };
        let host = HostView { others: vec![other] };
        if check_v4(&l, &host).is_ok() {
            assert!((8..=30).contains(&prefix));
            assert!(ordinary_unicast(addr));
            assert!(!nets_overlap(addr, prefix, APP_NET.0, APP_NET.1));
            assert!(!nets_overlap(addr, prefix, other.0, other.1));
            assert!(lease_s >= MIN_LEASE_S);
            if let Some(r) = router {
                assert!(ordinary_unicast(r) && r != addr && in_net(r, addr, prefix));
            }
            if let Some(m) = mtu {
                assert!((MTU_MIN..=MTU_MAX).contains(&m));
            }
        }
    }

    #[kani::proof]
    fn check_v4_routes_and_dns_bounds() {
        let r = Route {
            dst: Ipv4Addr::from(kani::any::<[u8; 4]>()),
            prefix: kani::any(),
            gw: Ipv4Addr::from(kani::any::<[u8; 4]>()),
        };
        let d = Ipv4Addr::from(kani::any::<[u8; 4]>());
        let l = LeaseV4 {
            addr: Ipv4Addr::new(192, 168, 1, 50),
            prefix: 24,
            router: Some(Ipv4Addr::new(192, 168, 1, 1)),
            routes: vec![r],
            dns: vec![d],
            mtu: Some(1500),
            lease_s: 3600,
            server: Ipv4Addr::new(192, 168, 1, 1),
            metered: false,
        };
        if check_v4(&l, &HostView::default()).is_ok() {
            assert!(r.prefix <= 32);
            assert_eq!(u32::from(r.dst) & !mask(r.prefix), 0);
            assert!(!nets_overlap(r.dst, r.prefix, APP_NET.0, APP_NET.1));
            assert!(!nets_overlap(r.dst, r.prefix, Ipv4Addr::new(127, 0, 0, 0), 8));
            assert!(r.gw.is_unspecified() || (ordinary_unicast(r.gw) && r.gw != l.addr && in_net(r.gw, l.addr, l.prefix)));
            assert!(ordinary_unicast(d));
        }
    }

    #[kani::proof]
    fn check_lease6_and_dns6_invariants() {
        let a = Ipv6Addr::from(kani::any::<[u16; 8]>());
        let o = Ipv6Addr::from(kani::any::<[u16; 8]>());
        let pref: u32 = kani::any();
        let valid: u32 = kani::any();
        if check_lease6(a, pref, valid, &[o]).is_ok() {
            assert!(ordinary_unicast6(a));
            assert_ne!(a.segments()[0] & 0xffc0, 0xfe80);
            assert_ne!(a, o);
            assert!(valid > 0 && valid <= 7 * 86400 && pref <= valid);
        }
        if check_dns6(&[a, o]).is_ok() {
            assert!(ordinary_unicast6(a) && ordinary_unicast6(o));
            assert_ne!(a, o);
        }
        assert_eq!(check_dns6(&[a, a, a, a]), Err(Refused::Dns));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn valid_host_name_and_http_path_sanitized() {
        let mut buf: [u8; 4] = [b'/', b'a', b'b', b'c'];
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        kani::assume(b1 < 0x80 && b2 < 0x80);
        buf[1] = b1;
        buf[2] = b2;
        // SAFETY: every byte in buf is ASCII (< 0x80).
        let p = unsafe { std::str::from_utf8_unchecked(&buf) };
        if valid_http_path(p) {
            assert!(p.starts_with('/'));
            assert!(p.bytes().all(|b| (0x21..0x7f).contains(&b)));
        }
        let hbuf = [b1, b'.', b2];
        // SAFETY: every byte in hbuf is ASCII (< 0x80).
        let h = unsafe { std::str::from_utf8_unchecked(&hbuf) };
        if valid_host_name(h) {
            assert!(b1 != b'-' && b2 != b'-');
            assert!((b1.is_ascii_alphanumeric() || b1 == b'-') && (b2.is_ascii_alphanumeric() || b2 == b'-'));
        }
        assert!(!valid_host_name(""));
        assert!(!valid_host_name("a..b"));
        assert!(!valid_http_path("no-slash"));
    }
}
