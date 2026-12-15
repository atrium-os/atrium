#![deny(clippy::undocumented_unsafe_blocks)]

//! Network settings on Aqueduct (`CLASS_NETCONF`, docs/spec/atrium-net.md §7.1).
//!
//! atrium-net runs as root and takes requests only as lines on its own
//! control socket. Apps reach it through `atrium-netconf`, an unprivileged
//! front (its own uid, capability mode) that serves one socket per
//! capability and translates. The socket a connection came in on is the
//! grant: Portcullis mounts a socket's directory only into the jail of an
//! app whose manifest asks for that capability and that the user approved.
//!
//! | capability (socket dir) | ops |
//! |---|---|
//! | `network-read` | `STATUS`, `SUBSCRIBE` (no addresses, no network names) |
//! | `network-details` | those, `INTERFACES`, `ROUTES` |
//! | `network-wifi` | those of `network-read` with the network's name, `WIFI_PROFILES`, `WIFI_JOIN`, `WIFI_LEAVE`, `WIFI_FORGET`, `WIFI_SET_PROFILE` |
//! | `wifi-nearby` | those of `network-read`, `WIFI_NEARBY` (SSID, security, signal bars; never BSSIDs). Nearby networks tell where you are, so it is its own capability with its own consent line |
//! | `network-configure` | those of `network-read`, `SET_COUNTRY`, `SET_STATIC`, `SET_DNS`, `SET_DNS_TLS`. Restricted to the settings app |
//! | `network-portal` | `PORTAL_INFO`, `PORTAL_WATCH`: what a captive-portal sign-in window needs (atrium-net.md §8.1). Root only (the portal launcher in portcullisd), never granted to an app |
//! | `print-discovery` | `PRINT_DISCOVERY`: printer discovery's two mDNS sockets on the active interface (printing.md §7.1). Root only (prelumd), never granted to an app |
//!
//! Every reply (`IS_RESPONSE`) is `u8 status`, then on `OK` the postcard
//! value, otherwise a postcard `String` saying why. `SUBSCRIBE` answers
//! `OK`, then sends `EV` (`ASYNC_EVENT`) with a [`Status`] now and on every
//! change.

pub mod route_domain;

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};

pub use aqueduct::classes::CLASS_NETCONF as CLASS;

pub mod op {
    pub const STATUS: u16 = 0x00;
    pub const SUBSCRIBE: u16 = 0x01;
    pub const INTERFACES: u16 = 0x10;
    pub const ROUTES: u16 = 0x11;
    pub const WIFI_PROFILES: u16 = 0x20;
    pub const WIFI_JOIN: u16 = 0x21;
    pub const WIFI_LEAVE: u16 = 0x22;
    pub const WIFI_FORGET: u16 = 0x23;
    pub const WIFI_SET_PROFILE: u16 = 0x24;
    /// [`Enterprise`]: remember an 802.1X network (wifi.md §7.4) and join
    /// it. `FAILED` "eap-trust" when a first join with no CA stopped at
    /// the server's certificate: `WIFI_SERVER_SEEN` shows it.
    pub const WIFI_JOIN_ENTERPRISE: u16 = 0x25;
    /// SSID → [`ServerSeen`]: the certificate that first join stopped at.
    pub const WIFI_SERVER_SEEN: u16 = 0x26;
    /// SSID: "Trust this server" (pin what was seen, for that network
    /// only), then join; answers like `WIFI_JOIN`.
    pub const WIFI_TRUST_SERVER: u16 = 0x27;
    /// [`CertRequest`] → [`KeyRequest`]: a new EAP-TLS key for the
    /// network, made and kept in Arca, and a certificate request for it
    /// (DER) to give the network's IT team.
    pub const WIFI_CERT_REQUEST: u16 = 0x28;
    /// Wired 802.1X (wifi.md §7.5), the machine's one wired profile, used
    /// on whichever Ethernet port asks (network-configure):
    /// [`Enterprise`] with an empty SSID: set it up (or change it); the
    /// port signs in again. Progress shows in [`Iface::dot1x`].
    pub const WIRED_SIGN_IN: u16 = 0x29;
    /// → [`ServerSeen`]: the certificate a wired sign-in stopped at.
    pub const WIRED_SERVER_SEEN: u16 = 0x2a;
    /// "Trust this server" for the wired profile, then sign in again.
    pub const WIRED_TRUST_SERVER: u16 = 0x2b;
    /// Name → [`KeyRequest`]: a new EAP-TLS key for the wired profile.
    pub const WIRED_CERT_REQUEST: u16 = 0x2c;
    pub const WIRED_FORGET: u16 = 0x2d;
    pub const WIFI_NEARBY: u16 = 0x30;
    pub const SET_COUNTRY: u16 = 0x40;
    pub const SET_STATIC: u16 = 0x41;
    pub const SET_DNS: u16 = 0x42;
    /// [`DnsTls`]: the machine's own DNS servers, asked only over TLS
    /// (port 853) and only if their certificate is valid for `name`.
    /// `SET_DNS` turns it off. `FAILED` "no-tls-bundle" when unbound has
    /// no certificates to check with.
    pub const SET_DNS_TLS: u16 = 0x43;
    /// Reply `Ok(interface name)` with two fds, in this order: receive
    /// (bound 0.0.0.0:5353, joined to 224.0.0.251 on that interface,
    /// sending side shut) and send (bound 5353, multicast out of that
    /// interface with TTL 255, no loopback, connected to 224.0.0.251:5353).
    /// `FAILED` "no-network" when no interface has an IPv4 address.
    pub const PRINT_DISCOVERY: u16 = 0x50;
    /// [`PortalInfo`] for the egress interface; `FAILED` "no-network"
    /// without one.
    pub const PORTAL_INFO: u16 = 0x60;
    /// `bool`: while on (10 minutes at most), the egress interface is
    /// re-probed every 5 s, so a sign-in shows as `online` at once.
    pub const PORTAL_WATCH: u16 = 0x61;
    pub const EV: u16 = 0x80;
}

pub mod status {
    pub const OK: u8 = 0;
    pub const MALFORMED: u8 = 1;
    /// This socket's capability does not cover the op.
    pub const NOT_ALLOWED: u8 = 2;
    /// Not built yet (static addresses, own DNS servers).
    pub const UNSUPPORTED: u8 = 3;
    /// Tried and did not work (a join refused, a wrong passphrase).
    pub const FAILED: u8 = 4;
    /// The machine has no Wi-Fi.
    pub const NO_WIFI: u8 = 5;
    /// atrium-net did not answer.
    pub const UNAVAILABLE: u8 = 6;
}

/// Which capability a socket stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    Read,
    Details,
    Wifi,
    Nearby,
    Configure,
    /// Root only: its socket is mode 0600 and the front checks the peer.
    PrintDiscovery,
    /// Root only, like `PrintDiscovery`: the portal launcher.
    Portal,
}

impl Grant {
    pub const ALL: [Grant; 7] = [Grant::Read, Grant::Details, Grant::Wifi, Grant::Nearby, Grant::Configure, Grant::PrintDiscovery, Grant::Portal];

    /// Root's alone: no jail is ever given the socket's directory.
    pub fn root_only(self) -> bool {
        matches!(self, Grant::PrintDiscovery | Grant::Portal)
    }

    /// The capability's name, which is also its socket directory and file
    /// (`/atrium/sockets/<name>/<name>.sock`).
    pub fn name(self) -> &'static str {
        match self {
            Grant::Read => "network-read",
            Grant::Details => "network-details",
            Grant::Wifi => "network-wifi",
            Grant::Nearby => "wifi-nearby",
            Grant::Configure => "network-configure",
            Grant::PrintDiscovery => "print-discovery",
            Grant::Portal => "network-portal",
        }
    }

    pub fn allows(self, o: u16) -> bool {
        use op::*;
        match o {
            STATUS | SUBSCRIBE => true,
            INTERFACES | ROUTES => self == Grant::Details,
            WIFI_PROFILES | WIFI_JOIN | WIFI_LEAVE | WIFI_FORGET | WIFI_SET_PROFILE | WIFI_JOIN_ENTERPRISE | WIFI_SERVER_SEEN | WIFI_TRUST_SERVER | WIFI_CERT_REQUEST => self == Grant::Wifi,
            WIFI_NEARBY => self == Grant::Nearby,
            SET_COUNTRY | SET_STATIC | SET_DNS | SET_DNS_TLS | WIRED_SIGN_IN | WIRED_SERVER_SEEN | WIRED_TRUST_SERVER | WIRED_CERT_REQUEST | WIRED_FORGET => self == Grant::Configure,
            PRINT_DISCOVERY => self == Grant::PrintDiscovery,
            PORTAL_INFO | PORTAL_WATCH => self == Grant::Portal,
            _ => false,
        }
    }

    /// Status carries the network's name and a captive portal's page only
    /// for an app that may manage Wi-Fi or see what is around.
    pub fn sees_names(self) -> bool {
        matches!(self, Grant::Wifi | Grant::Nearby)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Online {
    /// Not probed (probing is off until Atrium runs its own endpoint).
    Unknown,
    Yes,
    No,
    /// A sign-in page is in the way.
    Captive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Link {
    None,
    Wired,
    Wifi,
}

/// What the bar shows: how the machine reaches the network now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub link: Link,
    pub online: Online,
    pub metered: bool,
    /// Wi-Fi signal, 0 to 4 bars.
    pub bars: Option<u8>,
    /// The Wi-Fi network's name ([`Grant::sees_names`] only).
    pub ssid: Option<Vec<u8>>,
    /// A captive portal's sign-in page ([`Grant::sees_names`] only).
    pub portal: Option<String>,
}

impl Status {
    pub fn offline() -> Status {
        Status { link: Link::None, online: Online::No, metered: false, bars: None, ssid: None, portal: None }
    }

    pub fn for_grant(mut self, g: Grant) -> Status {
        if !g.sees_names() {
            self.ssid = None;
            self.portal = None;
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Iface {
    pub name: String,
    pub mac: String,
    pub wifi: bool,
    /// `up`, `down`, or `lost` (Wi-Fi gone, address kept a little longer).
    pub link: String,
    /// `a.b.c.d/prefix`.
    pub addr: Option<String>,
    pub router: Option<String>,
    pub dns: Vec<String>,
    pub addrs6: Vec<String>,
    pub dns6: Vec<String>,
    pub online: Online,
    pub metered: bool,
    /// Carries the default route.
    pub egress: bool,
    /// A fixed IPv4 setting in use instead of DHCP (a wired port's own,
    /// or the Wi-Fi network's).
    pub manual: Option<Manual>,
    /// Wired 802.1X on this port: `needed` (the switch asks, nothing set
    /// up), `running`, `authorized`, `failed`; None: not asked.
    pub dot1x: Option<String>,
    /// Why it failed (`eap-trust`: waiting for "Trust this server").
    pub dot1x_why: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routes {
    /// The IPv4 default route: interface and router.
    pub default4: Option<(String, String)>,
    /// The DNS servers set for the whole machine (`SET_DNS`); empty: each
    /// network's own.
    pub own_dns: Vec<String>,
    /// Set by `SET_DNS_TLS`: `own_dns` are asked only over TLS, checked
    /// against this name.
    pub dns_tls: Option<String>,
}

/// What a captive-portal sign-in window needs (`PORTAL_INFO`): where to
/// start, and the network's own DNS servers to ask instead of unbound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalInfo {
    pub iface: String,
    /// The Wi-Fi network's name; None on Ethernet.
    pub ssid: Option<Vec<u8>>,
    pub online: Online,
    /// The probe's `Location`, if it saw one.
    pub portal: Option<String>,
    pub router: Option<String>,
    /// The network's DHCP and RA DNS servers (not link-local ones, which
    /// need a zone), never the machine's own (`SET_DNS`).
    pub dns: Vec<String>,
    /// `PORTAL_WATCH` is on.
    pub watching: bool,
}

impl PortalInfo {
    /// Where the window starts: the portal's page, else plain HTTP to the
    /// router (a portal catches any plain-HTTP request; no third party
    /// learns of it).
    pub fn start_url(&self) -> Option<String> {
        self.portal.clone().or_else(|| self.router.as_ref().map(|r| format!("http://{r}/")))
    }
}

/// `SET_DNS_TLS`: DNS over TLS (RFC 7858) to these servers, which must
/// show a certificate for `name` (strict: never plain DNS instead).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsTls {
    pub servers: Vec<IpAddr>,
    pub name: String,
}

impl DnsTls {
    pub fn check(&self) -> Res<()> {
        check_dns(&self.servers)?;
        if self.servers.is_empty() {
            return Err(Fail::new(status::MALFORMED, "at least one DNS server"));
        }
        if !tls_name_ok(&self.name) {
            return Err(Fail::new(status::MALFORMED, "the servers' name: a host name like dns.example.net"));
        }
        Ok(())
    }
}

/// A host name a DNS-over-TLS certificate can be checked against: two or
/// more labels of letters, digits and '-', at most 253 bytes, not all digits
/// at the end (that is an address).
pub fn tls_name_ok(n: &str) -> bool {
    let b = n.as_bytes();
    if b.len() > 253 || b.is_empty() {
        return false;
    }
    let mut labels = 0usize;
    let mut i = 0usize;
    let mut last_all_digits = false;
    while i <= b.len() {
        let start = i;
        let mut all_digits = true;
        while i < b.len() && b[i] != b'.' {
            let c = b[i];
            if !(c.is_ascii_alphanumeric() || c == b'-') {
                return false;
            }
            if !c.is_ascii_digit() {
                all_digits = false;
            }
            i += 1;
        }
        let len = i - start;
        if len == 0 || len > 63 || b[start] == b'-' || b[i - 1] == b'-' {
            return false;
        }
        labels += 1;
        last_all_digits = all_digits;
        i += 1;
    }
    labels >= 2 && !last_all_digits
}

/// A fixed IPv4 setting, used instead of DHCP.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manual {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    /// At most 3; empty: none from this setting.
    pub dns: Vec<Ipv4Addr>,
}

fn unicast4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_unspecified() || a.is_loopback() || a.is_multicast() || a.is_broadcast() || a.is_link_local() || o[0] == 0 || o[0] >= 240)
}

impl Manual {
    /// Sane on its own (atrium-net checks it again against the host, as
    /// it does a DHCP lease).
    pub fn check(&self) -> Res<()> {
        let bad = |w: &str| Err(Fail::new(status::MALFORMED, w));
        if !(8..=30).contains(&self.prefix) {
            return bad("the prefix is 8 to 30");
        }
        if !unicast4(self.addr) {
            return bad("not a usable address");
        }
        let m = u32::MAX << (32 - self.prefix);
        let (a, net) = (u32::from(self.addr), u32::from(self.addr) & m);
        if a == net || a == net | !m {
            return bad("the address is the network's or its broadcast");
        }
        if let Some(r) = self.router {
            if !unicast4(r) || u32::from(r) & m != net || r == self.addr {
                return bad("the router must be another address in the same network");
            }
        }
        if self.dns.len() > 3 || !self.dns.iter().all(|d| unicast4(*d)) {
            return bad("at most 3 DNS servers, each a usable address");
        }
        Ok(())
    }
}

/// What a fixed setting is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    /// A saved Wi-Fi network (used whenever it is joined).
    Wifi(Vec<u8>),
    /// A wired port, by name.
    Wired(String),
}

/// `SET_STATIC`: a fixed setting, or None to go back to DHCP.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetStatic {
    pub target: Target,
    pub manual: Option<Manual>,
}

/// DNS servers for `SET_DNS`: at most 3, unicast, not loopback.
pub fn check_dns(v: &[IpAddr]) -> Res<()> {
    let ok = |a: &IpAddr| match a {
        IpAddr::V4(a) => unicast4(*a),
        IpAddr::V6(a) => !(a.is_unspecified() || a.is_loopback() || a.is_multicast()),
    };
    if v.len() > 3 || !v.iter().all(ok) {
        return Err(Fail::new(status::MALFORMED, "at most 3 DNS servers, each a usable address"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub ssid: Vec<u8>,
    pub open: bool,
    /// Set by the network (Transition Disable); never cleared.
    pub wpa3_only: bool,
    /// `network` (one address per network), `random` (new each join) or `device`.
    pub mac: String,
    pub auto: bool,
    pub prio: i32,
    pub metered: bool,
    /// A fixed IPv4 setting for this network (`SET_STATIC`); None: DHCP.
    /// Not changed by `WIFI_SET_PROFILE`.
    pub manual: Option<Manual>,
    /// An 802.1X network (work, campus): a username and password, not a
    /// passphrase. Not changed by `WIFI_SET_PROFILE`.
    pub enterprise: bool,
}

/// An 802.1X network to remember and join (wifi.md §7.4). A password is
/// what the user typed into Arca's field: only its handle passes here. A
/// certificate login (EAP-TLS) names the key Arca made for the network
/// (`WIFI_CERT_REQUEST`) and the certificate issued for it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enterprise {
    pub ssid: Vec<u8>,
    /// `peap`, `ttls-pap`, `ttls-mschapv2` or `tls`.
    pub method: String,
    pub identity: String,
    /// The name sent before the tunnel; None: `anonymous@<realm>`.
    pub anonymous: Option<String>,
    /// The server must be this domain or a name under it. Empty: the
    /// first join stops at the server's certificate for the user to trust.
    pub domain: String,
    /// The network's CA certificate (DER), or the system's roots.
    pub ca: Option<Vec<u8>>,
    pub system_roots: bool,
    pub handle: Option<[u8; 16]>,
    pub key: Option<[u8; 16]>,
    /// Our certificate (DER), issued for `key`.
    pub cert: Option<Vec<u8>>,
}

impl std::fmt::Debug for Enterprise {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Enterprise").field("ssid", &self.ssid).field("method", &self.method).field("identity", &self.identity).field("domain", &self.domain).finish_non_exhaustive()
    }
}

pub const ENTERPRISE_METHODS: [&str; 4] = ["peap", "ttls-pap", "ttls-mschapv2", "tls"];

/// The most a CA or client certificate may be (DER): an RSA-4096 one with
/// a few extensions fits.
pub const MAX_CERT: usize = 3000;

fn dns_name_ok(n: &str) -> bool {
    n.len() <= 253 && n.split('.').all(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
}

fn der_ok(c: &[u8]) -> bool {
    !c.is_empty() && c.len() <= MAX_CERT && c[0] == 0x30
}

impl Enterprise {
    pub fn check(&self) -> Res<()> {
        let bad = |s: &str| Err(Fail::new(status::MALFORMED, s));
        let text = |s: &str| !s.is_empty() && s.len() <= 253 && s.chars().all(|c| !c.is_control());
        if !ENTERPRISE_METHODS.contains(&self.method.as_str()) {
            return bad("method is peap, ttls-pap, ttls-mschapv2 or tls");
        }
        if !text(&self.identity) || self.anonymous.as_deref().is_some_and(|a| !text(a)) {
            return bad("a username is 1 to 253 characters");
        }
        if !self.domain.is_empty() && !dns_name_ok(&self.domain) {
            return bad("the server's domain is a DNS name");
        }
        if (self.ca.is_some() || self.system_roots) && self.domain.is_empty() {
            return bad("a CA needs the server's domain");
        }
        if self.ca.is_some() && self.system_roots {
            return bad("a CA or the system's roots, not both");
        }
        if self.ca.as_ref().is_some_and(|c| !der_ok(c)) || self.cert.as_ref().is_some_and(|c| !der_ok(c)) {
            return bad("a certificate is DER, at most 3000 bytes");
        }
        match (self.method == "tls", self.handle.is_some(), self.key.is_some() && self.cert.is_some()) {
            (true, false, true) | (false, true, false) => Ok(()),
            (true, _, _) => bad("a certificate login takes the key and its certificate, no password"),
            (false, _, _) => bad("a password login takes Arca's handle"),
        }
    }
}

/// `WIFI_CERT_REQUEST`: the network, and the name the request carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertRequest {
    pub ssid: Vec<u8>,
    pub name: String,
}

/// The new key's Arca id and the certificate request (DER).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRequest {
    pub key: [u8; 16],
    pub csr: Vec<u8>,
}

/// One PEM block (or DER as is) as DER: certificates picked from a file.
pub fn pem_to_der(b: &[u8]) -> Option<Vec<u8>> {
    if b.first() == Some(&0x30) {
        return Some(b.to_vec());
    }
    let s = std::str::from_utf8(b).ok()?;
    let start = s.find("-----BEGIN ")?;
    let body_start = start + s[start..].find('\n')? + 1;
    let end = body_start + s[body_start..].find("-----END ")?;
    let mut bits = 0u32;
    let mut n = 0;
    let mut out = Vec::new();
    for c in s[body_start..end].bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        bits = (bits << 6) | v as u32;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    (out.first() == Some(&0x30)).then_some(out)
}

/// DER as a PEM block labelled `label` ("CERTIFICATE REQUEST").
pub fn der_to_pem(der: &[u8], label: &str) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for c in der.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            b64.push(if i <= c.len() { A[(v >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    let mut pem = format!("-----BEGIN {label}-----\n");
    for l in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(l).unwrap_or(""));
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

/// The certificate an 802.1X server showed on a first join, for "Trust
/// this server".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSeen {
    /// The DNS names the certificate is for.
    pub names: Vec<String>,
    pub subject: String,
    pub issuer: String,
    /// "YYYY-MM-DD".
    pub not_after: String,
    /// SHA-256 of the certificate that would be pinned (the chain's top).
    pub sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Join {
    pub ssid: Vec<u8>,
    /// Remember the network with this passphrase first (passed to aura-keys,
    /// kept nowhere else). None: join a network already remembered.
    pub passphrase: Option<String>,
    /// Or remember it with what the user typed into Arca's Wi-Fi passphrase
    /// field: the handle Arca gave the app, which only aura-keys can redeem
    /// (curia.md §4). The passphrase then passes through no one else.
    pub handle: Option<[u8; 16]>,
    pub open: bool,
}

impl std::fmt::Debug for Join {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Join").field("ssid", &self.ssid).field("passphrase", &self.passphrase.as_ref().map(|_| "..")).field("handle", &self.handle.map(|_| "..")).field("open", &self.open).finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nearby {
    pub ssid: Vec<u8>,
    /// `open`, `wpa2`, `wpa3`, `wpa2/wpa3`, ...
    pub security: String,
    pub bars: u8,
    /// Remembered already.
    pub known: bool,
}

/// Signal bars from dBm.
pub fn bars(rssi: i32) -> u8 {
    match rssi {
        r if r >= -55 => 4,
        r if r >= -67 => 3,
        r if r >= -75 => 2,
        r if r >= -85 => 1,
        _ => 0,
    }
}

/// A refusal: a status other than OK and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fail(pub u8, pub String);

impl Fail {
    pub fn new(st: u8, why: &str) -> Fail {
        Fail(st, why.to_string())
    }
}

pub type Res<T> = Result<T, Fail>;

fn enc<T: Serialize>(r: &Res<T>) -> Vec<u8> {
    match r {
        Ok(v) => {
            let mut p = vec![status::OK];
            p.extend(postcard::to_stdvec(v).unwrap_or_default());
            p
        }
        Err(Fail(st, why)) => {
            let mut p = vec![*st];
            p.extend(postcard::to_stdvec(why).unwrap_or_default());
            p
        }
    }
}

fn dec<T: for<'a> Deserialize<'a>>(p: &[u8]) -> Res<T> {
    match p.split_first() {
        Some((&status::OK, rest)) => postcard::from_bytes(rest).map_err(|e| Fail(status::MALFORMED, e.to_string())),
        Some((&st, rest)) => Err(Fail(st, postcard::from_bytes(rest).unwrap_or_default())),
        None => Err(Fail(status::MALFORMED, "empty reply".into())),
    }
}

pub mod server {
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    use aqueduct::{flag, Connection};

    use super::*;

    /// What the front does for each op (atrium-netconf talks to atrium-net;
    /// tests use a fake).
    pub trait Backend: Send + Sync {
        fn status(&self) -> Res<Status>;
        /// Status now and on every change, until the receiver is dropped.
        fn subscribe(&self) -> Res<mpsc::Receiver<Status>>;
        fn interfaces(&self) -> Res<Vec<Iface>>;
        fn routes(&self) -> Res<Routes>;
        fn profiles(&self) -> Res<Vec<Profile>>;
        fn join(&self, j: Join) -> Res<()>;
        fn join_enterprise(&self, _e: Enterprise) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no 802.1X here"))
        }
        fn server_seen(&self, _ssid: Vec<u8>) -> Res<ServerSeen> {
            Err(Fail::new(status::UNSUPPORTED, "no 802.1X here"))
        }
        fn trust_server(&self, _ssid: Vec<u8>) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no 802.1X here"))
        }
        fn cert_request(&self, _r: CertRequest) -> Res<KeyRequest> {
            Err(Fail::new(status::UNSUPPORTED, "no 802.1X here"))
        }
        fn wired_sign_in(&self, _e: Enterprise) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no wired 802.1X here"))
        }
        fn wired_server_seen(&self) -> Res<ServerSeen> {
            Err(Fail::new(status::UNSUPPORTED, "no wired 802.1X here"))
        }
        fn wired_trust_server(&self) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no wired 802.1X here"))
        }
        fn wired_cert_request(&self, _name: String) -> Res<KeyRequest> {
            Err(Fail::new(status::UNSUPPORTED, "no wired 802.1X here"))
        }
        fn wired_forget(&self) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no wired 802.1X here"))
        }
        fn leave(&self) -> Res<()>;
        fn forget(&self, ssid: Vec<u8>) -> Res<()>;
        fn set_profile(&self, p: Profile) -> Res<()>;
        fn nearby(&self) -> Res<Vec<Nearby>>;
        fn set_country(&self, cc: String) -> Res<()>;
        fn set_static(&self, s: SetStatic) -> Res<()>;
        fn set_dns(&self, servers: Vec<IpAddr>) -> Res<()>;
        fn set_dns_tls(&self, _t: DnsTls) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no DNS over TLS here"))
        }
        fn portal_info(&self) -> Res<PortalInfo> {
            Err(Fail::new(status::UNSUPPORTED, "no portal sign-in here"))
        }
        fn portal_watch(&self, _on: bool) -> Res<()> {
            Err(Fail::new(status::UNSUPPORTED, "no portal sign-in here"))
        }
        /// The active interface's name and the two mDNS sockets (receive, send).
        fn print_discovery(&self) -> Res<(String, [std::os::fd::OwnedFd; 2])> {
            Err(Fail::new(status::UNSUPPORTED, "no printer discovery here"))
        }
    }

    fn arg<T: for<'a> Deserialize<'a>>(p: &[u8]) -> Res<T> {
        postcard::from_bytes(p).map_err(|_| Fail::new(status::MALFORMED, "request does not parse"))
    }

    /// The name a certificate request carries.
    fn cert_name_ok(n: &str) -> bool {
        !n.is_empty() && n.len() <= 64 && !n.chars().any(|c| c.is_control())
    }

    fn valid_ssid(s: &[u8]) -> Res<()> {
        if s.is_empty() || s.len() > 32 {
            return Err(Fail::new(status::MALFORMED, "SSID is 1 to 32 bytes"));
        }
        Ok(())
    }

    /// Serve one connection that came in on `grant`'s socket.
    pub fn serve(mut conn: Connection, grant: Grant, b: &dyn Backend) -> io::Result<()> {
        loop {
            let m = conn.recv_message()?;
            if m.opcode_class != CLASS {
                continue;
            }
            let o = m.op;
            if !grant.allows(o) {
                let r: Res<()> = Err(Fail(status::NOT_ALLOWED, format!("not with {}", grant.name())));
                conn.send_message(CLASS, o, flag::IS_RESPONSE, &enc(&r))?;
                continue;
            }
            let p = &m.payload;
            let reply = match o {
                op::STATUS => enc(&b.status().map(|s| s.for_grant(grant))),
                op::SUBSCRIBE => match b.subscribe() {
                    Err(f) => enc::<()>(&Err(f)),
                    Ok(rx) => {
                        conn.send_message(CLASS, o, flag::IS_RESPONSE, &enc(&Ok(())))?;
                        let mut last: Option<Status> = None;
                        loop {
                            match rx.recv_timeout(Duration::from_secs(30)) {
                                Ok(s) => {
                                    let s = s.for_grant(grant);
                                    if last.as_ref() != Some(&s) {
                                        let ev = postcard::to_stdvec(&s).unwrap_or_default();
                                        conn.send_message(CLASS, op::EV, flag::ASYNC_EVENT, &ev)?;
                                        last = Some(s);
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                            }
                        }
                    }
                },
                op::INTERFACES => enc(&b.interfaces()),
                op::ROUTES => enc(&b.routes()),
                op::WIFI_PROFILES => enc(&b.profiles()),
                op::WIFI_JOIN => enc(&arg::<Join>(p).and_then(|j| {
                    valid_ssid(&j.ssid)?;
                    if j.handle.is_some() && (j.open || j.passphrase.is_some()) {
                        return Err(Fail::new(status::MALFORMED, "a passphrase or Arca's handle, not both"));
                    }
                    if let Some(pw) = &j.passphrase {
                        if j.open || !(8..=63).contains(&pw.len()) || !pw.bytes().all(|c| (0x20..0x7f).contains(&c)) {
                            return Err(Fail::new(status::MALFORMED, "a passphrase is 8 to 63 printable characters"));
                        }
                    }
                    b.join(j)
                })),
                op::WIFI_JOIN_ENTERPRISE => enc(&arg::<Enterprise>(p).and_then(|e| {
                    valid_ssid(&e.ssid)?;
                    e.check()?;
                    b.join_enterprise(e)
                })),
                op::WIFI_SERVER_SEEN => enc(&arg::<Vec<u8>>(p).and_then(|s| {
                    valid_ssid(&s)?;
                    b.server_seen(s)
                })),
                op::WIFI_TRUST_SERVER => enc(&arg::<Vec<u8>>(p).and_then(|s| {
                    valid_ssid(&s)?;
                    b.trust_server(s)
                })),
                op::WIFI_CERT_REQUEST => enc(&arg::<CertRequest>(p).and_then(|r| {
                    valid_ssid(&r.ssid)?;
                    if !cert_name_ok(&r.name) {
                        return Err(Fail::new(status::MALFORMED, "a name is 1 to 64 characters"));
                    }
                    b.cert_request(r)
                })),
                op::WIRED_SIGN_IN => enc(&arg::<Enterprise>(p).and_then(|e| {
                    if !e.ssid.is_empty() {
                        return Err(Fail::new(status::MALFORMED, "the wired profile has no SSID"));
                    }
                    e.check()?;
                    b.wired_sign_in(e)
                })),
                op::WIRED_SERVER_SEEN => enc(&b.wired_server_seen()),
                op::WIRED_TRUST_SERVER => enc(&b.wired_trust_server()),
                op::WIRED_CERT_REQUEST => enc(&arg::<String>(p).and_then(|name| {
                    if !cert_name_ok(&name) {
                        return Err(Fail::new(status::MALFORMED, "a name is 1 to 64 characters"));
                    }
                    b.wired_cert_request(name)
                })),
                op::WIRED_FORGET => enc(&b.wired_forget()),
                op::WIFI_LEAVE => enc(&b.leave()),
                op::WIFI_FORGET => enc(&arg::<Vec<u8>>(p).and_then(|s| {
                    valid_ssid(&s)?;
                    b.forget(s)
                })),
                op::WIFI_SET_PROFILE => enc(&arg::<Profile>(p).and_then(|x| {
                    valid_ssid(&x.ssid)?;
                    if !matches!(x.mac.as_str(), "network" | "random" | "device") {
                        return Err(Fail::new(status::MALFORMED, "mac is network, random or device"));
                    }
                    b.set_profile(x)
                })),
                op::WIFI_NEARBY => enc(&b.nearby()),
                op::PORTAL_INFO => enc(&b.portal_info()),
                op::PORTAL_WATCH => enc(&arg::<bool>(p).and_then(|on| b.portal_watch(on))),
                op::PRINT_DISCOVERY => match b.print_discovery() {
                    Ok((name, fds)) => {
                        use std::os::fd::AsRawFd;
                        let raw = [fds[0].as_raw_fd(), fds[1].as_raw_fd()];
                        conn.send_message_with_fds(CLASS, o, flag::IS_RESPONSE, &enc(&Ok(name)), &raw)?;
                        continue;
                    }
                    Err(f) => enc::<()>(&Err(f)),
                },
                op::SET_COUNTRY => enc(&arg::<String>(p).and_then(|cc| {
                    if cc.len() != 2 || !cc.bytes().all(|c| c.is_ascii_alphabetic()) {
                        return Err(Fail::new(status::MALFORMED, "a country is two letters"));
                    }
                    b.set_country(cc)
                })),
                op::SET_STATIC => enc(&arg::<SetStatic>(p).and_then(|s| {
                    match &s.target {
                        Target::Wifi(ssid) => valid_ssid(ssid)?,
                        Target::Wired(n) if n.is_empty() || n.len() > 15 || !n.bytes().all(|c| c.is_ascii_alphanumeric()) => {
                            return Err(Fail::new(status::MALFORMED, "not an interface name"));
                        }
                        Target::Wired(_) => {}
                    }
                    if let Some(m) = &s.manual {
                        m.check()?;
                    }
                    b.set_static(s)
                })),
                op::SET_DNS => enc(&arg::<Vec<IpAddr>>(p).and_then(|v| {
                    check_dns(&v)?;
                    b.set_dns(v)
                })),
                op::SET_DNS_TLS => enc(&arg::<DnsTls>(p).and_then(|t| {
                    t.check()?;
                    b.set_dns_tls(t)
                })),
                _ => enc::<()>(&Err(Fail::new(status::MALFORMED, "unknown op"))),
            };
            conn.send_message(CLASS, o, flag::IS_RESPONSE, &reply)?;
        }
    }
}

pub mod client {
    use std::io;
    use std::path::Path;

    use aqueduct::{flag, Connection};

    use super::*;

    /// A connection to one of the capability sockets.
    pub struct Client(Connection);

    impl Client {
        pub fn connect(sock: &Path) -> io::Result<Client> {
            Ok(Client(Connection::connect(sock)?))
        }

        /// The socket for `g` under `dir` (`/atrium/sockets` in a jail).
        pub fn path(dir: &Path, g: Grant) -> std::path::PathBuf {
            dir.join(g.name()).join(format!("{}.sock", g.name()))
        }

        /// How long an answer may take: a join waits for the handshake
        /// (atrium-netconf gives it 60 s), a list of networks for a scan;
        /// anything else is quick. A service that hangs is then "not
        /// answering", never a caller stuck for good.
        pub fn limit(o: u16) -> std::time::Duration {
            std::time::Duration::from_secs(match o {
                op::WIFI_JOIN => 90,
                // 802.1X: a TLS handshake and an exchange with the
                // network's RADIUS server before the 4-way handshake.
                op::WIFI_JOIN_ENTERPRISE | op::WIFI_TRUST_SERVER => 150,
                op::WIFI_NEARBY => 30,
                _ => 10,
            })
        }

        fn call<A: Serialize, T: for<'a> Deserialize<'a>>(&mut self, o: u16, a: &A) -> Res<T> {
            let p = postcard::to_stdvec(a).map_err(|e| Fail(status::MALFORMED, e.to_string()))?;
            let io = |e: io::Error| match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Fail(status::UNAVAILABLE, "not answering".into()),
                _ => Fail(status::UNAVAILABLE, e.to_string()),
            };
            self.0.set_read_timeout(Some(Self::limit(o))).map_err(io)?;
            self.0.send_message(CLASS, o, flag::RESPONSE_EXPECTED, &p).map_err(io)?;
            loop {
                let m = self.0.recv_message().map_err(io)?;
                if m.opcode_class == CLASS && m.op == o && m.flags & flag::IS_RESPONSE != 0 {
                    return dec(&m.payload);
                }
            }
        }

        pub fn status(&mut self) -> Res<Status> {
            self.call(op::STATUS, &())
        }
        /// Printer discovery (`print-discovery` only): the interface's name
        /// and (receive, send); see [`op::PRINT_DISCOVERY`].
        pub fn print_discovery(&mut self) -> Res<(String, std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
            let name: String = self.call(op::PRINT_DISCOVERY, &())?;
            let mut v = self.0.take_fds(2).ok_or_else(|| Fail::new(status::FAILED, "the sockets did not come"))?;
            let w = v.pop().unwrap();
            Ok((name, v.pop().unwrap(), w))
        }
        pub fn interfaces(&mut self) -> Res<Vec<Iface>> {
            self.call(op::INTERFACES, &())
        }
        /// `network-portal` only.
        pub fn portal_info(&mut self) -> Res<PortalInfo> {
            self.call(op::PORTAL_INFO, &())
        }
        pub fn portal_watch(&mut self, on: bool) -> Res<()> {
            self.call(op::PORTAL_WATCH, &on)
        }
        pub fn routes(&mut self) -> Res<Routes> {
            self.call(op::ROUTES, &())
        }
        pub fn profiles(&mut self) -> Res<Vec<Profile>> {
            self.call(op::WIFI_PROFILES, &())
        }
        pub fn join(&mut self, j: &Join) -> Res<()> {
            self.call(op::WIFI_JOIN, j)
        }
        pub fn join_enterprise(&mut self, e: &Enterprise) -> Res<()> {
            self.call(op::WIFI_JOIN_ENTERPRISE, e)
        }
        pub fn server_seen(&mut self, ssid: &[u8]) -> Res<ServerSeen> {
            self.call(op::WIFI_SERVER_SEEN, &ssid.to_vec())
        }
        pub fn trust_server(&mut self, ssid: &[u8]) -> Res<()> {
            self.call(op::WIFI_TRUST_SERVER, &ssid.to_vec())
        }
        pub fn cert_request(&mut self, r: &CertRequest) -> Res<KeyRequest> {
            self.call(op::WIFI_CERT_REQUEST, r)
        }
        pub fn wired_sign_in(&mut self, e: &Enterprise) -> Res<()> {
            self.call(op::WIRED_SIGN_IN, e)
        }
        pub fn wired_server_seen(&mut self) -> Res<ServerSeen> {
            self.call(op::WIRED_SERVER_SEEN, &())
        }
        pub fn wired_trust_server(&mut self) -> Res<()> {
            self.call(op::WIRED_TRUST_SERVER, &())
        }
        pub fn wired_cert_request(&mut self, name: &str) -> Res<KeyRequest> {
            self.call(op::WIRED_CERT_REQUEST, &name.to_string())
        }
        pub fn wired_forget(&mut self) -> Res<()> {
            self.call(op::WIRED_FORGET, &())
        }
        pub fn leave(&mut self) -> Res<()> {
            self.call(op::WIFI_LEAVE, &())
        }
        pub fn forget(&mut self, ssid: &[u8]) -> Res<()> {
            self.call(op::WIFI_FORGET, &ssid.to_vec())
        }
        pub fn set_profile(&mut self, p: &Profile) -> Res<()> {
            self.call(op::WIFI_SET_PROFILE, p)
        }
        pub fn nearby(&mut self) -> Res<Vec<Nearby>> {
            self.call(op::WIFI_NEARBY, &())
        }
        pub fn set_country(&mut self, cc: &str) -> Res<()> {
            self.call(op::SET_COUNTRY, &cc.to_string())
        }
        pub fn set_static(&mut self, s: &SetStatic) -> Res<()> {
            self.call(op::SET_STATIC, s)
        }
        pub fn set_dns(&mut self, servers: &[IpAddr]) -> Res<()> {
            self.call(op::SET_DNS, &servers.to_vec())
        }
        pub fn set_dns_tls(&mut self, t: &DnsTls) -> Res<()> {
            self.call(op::SET_DNS_TLS, t)
        }

        /// Subscribe: the connection then carries only status events.
        pub fn subscribe(mut self) -> Res<Changes> {
            self.call::<(), ()>(op::SUBSCRIBE, &())?;
            let _ = self.0.set_read_timeout(None);
            Ok(Changes(self.0))
        }
    }

    pub struct Changes(Connection);

    impl Changes {
        /// The next status (blocking).
        pub fn next(&mut self) -> io::Result<Status> {
            loop {
                let m = self.0.recv_message()?;
                if m.opcode_class == CLASS && m.op == op::EV {
                    return postcard::from_bytes(&m.payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                }
            }
        }

        /// Wait at most `t` for the next status.
        pub fn next_within(&mut self, t: std::time::Duration) -> io::Result<Option<Status>> {
            self.0.set_read_timeout(Some(t))?;
            let r = match self.next() {
                Ok(s) => Ok(Some(s)),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
                Err(e) => Err(e),
            };
            self.0.set_read_timeout(None)?;
            r
        }
    }
}

pub mod lines;

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs {
    use super::{bars, tls_name_ok};
    use crate::route_domain::{valid_tunnel_host, valid_vpn_name};

    fn ascii_sym<const N: usize>(len: usize) -> ([u8; N], usize) {
        let mut buf: [u8; N] = kani::any();
        kani::assume(len <= N);
        let mut i = 0;
        while i < len {
            buf[i] &= 0x7f;
            i += 1;
        }
        (buf, len)
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_tls_name_ok_bounds() {
        let len: usize = kani::any();
        let (buf, len) = ascii_sym::<8>(len);
        // SAFETY: `ascii_sym` clears bit 7 on `..len`, so the slice is valid ASCII UTF-8.
        let s = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
        if tls_name_ok(s) {
            assert!(len >= 3 && len <= 253);
            assert!(buf[0] != b'.' && buf[0] != b'-');
            assert!(buf[len - 1] != b'.' && buf[len - 1] != b'-');
            assert!(buf[..len].contains(&b'.'));
        }
        assert!(!tls_name_ok("127.0.0.1"));
        assert!(!tls_name_ok("-bad.net"));
        assert!(!tls_name_ok("single"));
        assert!(tls_name_ok("a.b"));
    }

    #[kani::proof]
    fn prove_bars_monotone_and_bounded() {
        let r1: i32 = kani::any();
        let r2: i32 = kani::any();
        let b1 = bars(r1);
        let b2 = bars(r2);
        assert!(b1 <= 4 && b2 <= 4);
        if r1 <= r2 {
            assert!(b1 <= b2);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_route_domain_validators_bounds() {
        let len: usize = kani::any();
        let (buf, len) = ascii_sym::<8>(len);
        // SAFETY: `ascii_sym` clears bit 7 on `..len`, so the slice is valid ASCII UTF-8.
        let s = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
        if valid_vpn_name(s) {
            assert!(len >= 1 && len <= 32);
            let mut i = 0;
            while i < len {
                let c = buf[i];
                assert!(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
                i += 1;
            }
        }
        if valid_tunnel_host(s) {
            assert!(len >= 1 && len <= 253);
            assert!(!buf[..len].contains(&b'\n') && !buf[..len].contains(&b' '));
        }
    }
}
